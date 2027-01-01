#!/usr/bin/env bash
# An update of the service over Matter from one end to the other, on a machine with systemd: a
# container in which the real package is installed, a second matter-rs as the controller that
# offers the update, and the update helper that installs it.
#
#   packaging/deb/test-update.sh [--keep | --on USER@HOST]
#
# What takes part is what a release has, with two exceptions that a test cannot do without:
# the helper is the program for tests (feature `insecure-test-build`), which trusts a key made
# for this run and waits seconds where the real one waits minutes, and the versions are
# invented (0.9.1, 0.9.2, 0.9.3), built from a copy of the source with that version in it.
# Everything else is the real thing: the service with the features of the release packages,
# statically linked, the package from build-deb.sh with its maintainer scripts and units, the
# images from `xtask update-image build`, the unit of the helper with all of its restrictions.
#
# The scenario (test-update-inside.sh, which runs in the container):
#
# 1. 0.9.1 is installed. Nothing of the update runs: the watch for images is not enabled, the
#    service says why it takes no updates, and it says so again when only one of the two
#    switches is on. With both on it takes updates; its directory for images is its own.
# 2. A controller commissions the bridge of the package, over a network that exists in the
#    container only.
# 3. The way back: the controller offers 0.9.2, whose program ends as soon as it is started.
#    The helper installs it, sees it fail and puts 0.9.1 back; the service of 0.9.1 shows
#    that, and the version is not taken again.
# 4. The controller offers 0.9.3. The helper installs it, the new service says that it is
#    alive, the helper makes the update final, the service tells the controller that it runs
#    0.9.3, and the fabric, the configuration and the pairing are what they were.
#
# It needs podman (rootless is enough; CONTAINER_ENGINE names another engine), cargo with
# cargo-zigbuild and the Rust target <arch>-unknown-linux-musl, as the release workflow. It
# changes nothing on the machine it is started on: every dpkg and systemctl call runs inside
# the container. It builds into target/update-test (two builds of the service: several
# minutes) and shares the image `matter-rs-updater-test` with the test of the helper; its
# container and its files are removed when it ends, unless --keep is given, which leaves
# both for a look and says where they are.
#
# --on root@HOST runs the scenario on a machine instead of a container, over ssh: a Debian
# with systemd that is there for tests and has no matter-rs, where the unit of the helper
# gets every restriction a container cannot give (a network namespace of its own, for one).
# The machine is given the packaging directory, the programs and the images, never a private
# key, and everything is removed from it at the end: the package with its configuration and
# state, the user of the test's controller, the test's interface and its directory.
set -euo pipefail

keep=
remote=
case "${1:-}" in
"") ;;
--keep) keep=yes ;;
--on) remote="${2:?usage: test-update.sh [--keep | --on USER@HOST]}" ;;
*) echo "usage: test-update.sh [--keep | --on USER@HOST]" >&2 && exit 2 ;;
esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
engine="${CONTAINER_ENGINE:-podman}"
cargo="${CARGO:-cargo}"
image="matter-rs-updater-test"
name="matter-rs-update-chain-test-$$"
case "$(uname -m)" in
x86_64) arch=amd64 ;;
aarch64) arch=arm64 ;;
*) echo "test-update.sh: no package for $(uname -m)" >&2 && exit 1 ;;
esac
target="$(uname -m)-unknown-linux-musl"
build="$root/target/update-test"
work="$(mktemp -d)"
out="$work/out"
keys="$work/keys"
first=0.9.1
broken=0.9.2
second=0.9.3

# Where the machine of --on keeps what it is given.
remote_dir=/root/matter-rs-update-test
remote_made=
on_remote() { ssh -o BatchMode=yes "$remote" "$@"; }

cleanup() {
    if [ -n "$remote" ]; then
        if [ -n "$remote_made" ]; then
            on_remote "REPO=$remote_dir/repo OUT=$remote_dir/out $remote_dir/repo/packaging/deb/test-update-inside.sh clean; rm -rf $remote_dir" || true
        fi
        rm -rf "$work"
    elif [ -n "$keep" ]; then
        echo "left for a look: the container ($engine exec -it $name bash) and $work"
        echo "remove them with: $engine rm -f $name; rm -rf $work"
    else
        "$engine" rm -f "$name" >/dev/null 2>&1 || true
        rm -rf "$work"
    fi
}
trap cleanup EXIT

say() { printf '%s\n' "$*"; }
in_c() { "$engine" exec "$name" "$@"; }

# ---- keys, helper, service ---------------------------------------------------------------

say "== key and helper"
mkdir -p "$out" "$keys" "$build"
(cd "$root" && "$cargo" build --quiet --locked --package matter-rs-xtask)
xtask() { (cd "$root" && "$cargo" run --quiet --locked --package matter-rs-xtask -- "$@"); }
xtask update-key new "$keys/trusted" >/dev/null
public_key="$(grep -v '^#' "$keys"/trusted/*.public | head -n 1)"
(cd "$root" && MATTER_RS_UPDATE_TEST_KEY="$public_key" MATTER_RS_UPDATE_TEST_KEY_2='' \
    "$cargo" build --quiet --release --locked \
    --package matter-rs-updater --features insecure-test-build \
    --bin matter-rs-update-test-build --target "$target" --target-dir "$build/helper")
install -m 755 "$build/helper/$target/release/matter-rs-update-test-build" "$out/matter-rs-update"
"$out/matter-rs-update" --version | grep -q 'TEST BUILD' || { say "not a test build"; exit 1; }

# The features of the release packages, from where the release workflow has them.
features="$(sed -n 's/^  FEATURES: *//p' "$root/.github/workflows/release.yml")"
[ -n "$features" ] || { say "the release workflow names no features"; exit 1; }

# service VERSION: the service as a release of VERSION would be built, from a copy of the
# source whose version is VERSION. The copy keeps its place, so that a second build only
# compiles what the version changes.
service() {
    local source="$build/source"
    rm -rf "$source"
    mkdir -p "$source"
    (cd "$root" && git ls-files -z --cached --others --exclude-standard |
        while IFS= read -r -d '' file; do
            if [ -f "$file" ]; then printf '%s\0' "$file"; fi
        done | xargs -0 cp --parents --preserve=mode,timestamps --target-directory "$source")
    sed -i '/^\[workspace\.package\]/,/^\[/ s/^version = ".*"/version = "'"$1"'"/' "$source/Cargo.toml"
    grep -q "^version = \"$1\"" "$source/Cargo.toml" || { say "the version of the copy was not set"; exit 1; }
    # Without --locked: the lock file names the version of every crate of the workspace.
    (cd "$source" && "$cargo" zigbuild --quiet --release --package matter-rs \
        --features "$features" --target "$target" --target-dir "$build/service")
    install -m 755 "$build/service/$target/release/matter-rs" "$out/matter-rs-$1"
}

say "== the service, $first and $second ($features)"
service "$first"
service "$second"

# ---- the machine -------------------------------------------------------------------------

if [ -n "$remote" ]; then
    say "== the machine $remote"
    [ "$(on_remote uname -m)" = "$(uname -m)" ] || { say "FAILED: $remote is not a $(uname -m) machine"; exit 1; }
    on_remote "test ! -e $remote_dir" || { say "FAILED: $remote has $remote_dir of an earlier run"; exit 1; }
    on_remote "mkdir -p $remote_dir/repo $remote_dir/out"
    remote_made=yes
    # What build-deb.sh puts into a package.
    tar -C "$root" -cf - packaging LICENSE README.md | on_remote "tar -C $remote_dir/repo -xf -"
    tar -C "$out" -cf - . | on_remote "tar -C $remote_dir/out -xf -"
    inside() {
        on_remote "REPO=$remote_dir/repo OUT=$remote_dir/out $remote_dir/repo/packaging/deb/test-update-inside.sh $*"
    }
    # The packages come back to be signed here, and the images go over: the key stays.
    fetch_packages() { on_remote "cd $remote_dir/out && tar -cf - matter-rs_*.deb" | tar -C "$out" -xf -; }
    send_images() { tar -C "$out" -cf - "$broken.ota" "$second.ota" | on_remote "tar -C $remote_dir/out -xf -"; }
else
    say "== container"
    "$engine" build --quiet --tag "$image" --file "$root/crates/updater/tests/container/Containerfile" \
        "$root/crates/updater/tests/container" >/dev/null
    # A network of its own and nothing else: one interface that leads nowhere, which the
    # bridge and the controller find each other over. The right to make it is the only one
    # added.
    "$engine" run --detach --name "$name" --systemd=always --network=none --cap-add NET_ADMIN \
        --sysctl net.ipv6.conf.all.disable_ipv6=0 --sysctl net.ipv6.conf.default.disable_ipv6=0 \
        --security-opt label=disable \
        --volume "$root:/repo:ro" --volume "$out:/out" "$image" >/dev/null
    for _ in $(seq 1 120); do
        if in_c systemctl is-system-running 2>/dev/null | grep -Eq 'running|degraded'; then break; fi
        sleep 0.5
    done
    in_c systemctl is-system-running 2>/dev/null | grep -Eq 'running|degraded' ||
        { say "FAILED: the container did not come up"; exit 1; }
    inside() { in_c /repo/packaging/deb/test-update-inside.sh "$@"; }
    # The container and this script share the directory.
    fetch_packages() { :; }
    send_images() { :; }
fi

say "== packages and images"
inside packages "$arch" "$first" "$broken" "$second"
fetch_packages
# image VERSION: the package of VERSION as a signed image. The private key goes through the
# environment, never through an argument.
image() {
    MATTER_RS_UPDATE_SIGNING_KEY="$(cat "$keys"/trusted/*.secret)" xtask update-image build \
        --package "$out/matter-rs_$1_$arch.deb" --arch "$arch" --version "$1" \
        --rollback-floor "$first" --out "$out/$1.ota" >/dev/null
    chmod a+r "$out/$1.ota"
}
image "$broken"
image "$second"
send_images

inside run "$arch" "$first" "$broken" "$second"
