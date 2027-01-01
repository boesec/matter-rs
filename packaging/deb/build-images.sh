#!/usr/bin/env bash
# Wraps the packages of a release into signed update images, the files a matter-rs node takes
# over Matter to update itself (doc/self-update.md), and checks every image it wrote.
#
# Usage: packaging/deb/build-images.sh DIST_DIR VERSION [--dry-run KEY_DIR]
#   DIST_DIR  holds matter-rs_<version>_<arch>.deb; the images are written beside them as
#             matter-rs-<version>-<arch>.ota
#   VERSION   the workspace version the packages were built from
#
# The private key comes from the environment variable MATTER_RS_UPDATE_SIGNING_KEY (and a
# second one, while the key is being changed, from MATTER_RS_UPDATE_SIGNING_KEY_2), never from
# an argument or a file of the checkout, and it is never printed. Every image is then verified
# against the release keys in the source (crates/update-image/src/keys.rs): a key that is not
# one of them fails the run, because no installation would accept what it signed.
#
# Without a key nothing is written and the script ends with success: an image without a
# signature is no update image, and a release without images is still a release. The same for
# a pre-release: it has the software version of the release it leads to, so no installation
# could tell the two apart.
#
# --dry-run KEY_DIR makes a throw-away key in KEY_DIR (a new directory outside of every git
# repository), signs with it, names the images *.TEST-KEY.ota and verifies them against that
# key. No installation accepts such a file. The key in the environment is not used.
#
# Needs cargo and dpkg-deb.
set -euo pipefail

usage="usage: build-images.sh DIST_DIR VERSION [--dry-run KEY_DIR]"
dist="$(cd "${1:?$usage}" && pwd)"
version="${2:?$usage}"
dry_run=
if [ "${3:-}" = --dry-run ]; then
    dry_run="${4:?$usage}"
elif [ -n "${3:-}" ]; then
    echo "$usage" >&2
    exit 2
fi

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
cargo="${CARGO:-cargo}"

say() {
    if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::notice::$*"; fi
    echo "$*"
}
fail() {
    if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error::$*"; fi
    echo "FAIL: $*" >&2
    exit 1
}

# An image that was left by an earlier run is none of this one.
if compgen -G "$dist/*.ota" >/dev/null; then fail "$dist already holds update images"; fi

case "$version" in
*-*)
    say "pre-release $version: no update images (it has the software version of its release)"
    exit 0
    ;;
esac
if [ -z "$dry_run" ] && [ -z "${MATTER_RS_UPDATE_SIGNING_KEY:-}" ]; then
    say "no signing key: no update images"
    exit 0
fi

floor="$(grep -v '^#' "$here/rollback-floor" | tr -d '[:space:]')"
[ -n "$floor" ] || fail "packaging/deb/rollback-floor names no version"

# The tool is built first, so that its output is not mixed with the compiler's.
(cd "$root" && "$cargo" build --quiet --locked --package matter-rs-xtask)
xtask() { (cd "$root" && "$cargo" run --quiet --locked --package matter-rs-xtask -- "$@"); }

suffix=ota
verify=()
if [ -n "$dry_run" ]; then
    [ ! -e "$dry_run" ] || fail "$dry_run exists: a dry run makes its key in a new directory"
    xtask update-key new "$dry_run" >/dev/null
    # Out of its file into the environment of this script: never an argument.
    MATTER_RS_UPDATE_SIGNING_KEY="$(cat "$dry_run"/*.secret)"
    export MATTER_RS_UPDATE_SIGNING_KEY
    unset MATTER_RS_UPDATE_SIGNING_KEY_2
    suffix=TEST-KEY.ota
    verify=(--test-key "$(echo "$dry_run"/*.public)")
    say "dry run: signing with a key made for this run; no installation accepts these images"
fi

tilde='~'
deb_version="${version/-/$tilde}"
count=0
for deb in "$dist"/matter-rs_*.deb; do
    [ -f "$deb" ] || fail "no package matter-rs_*.deb in $dist"
    arch="$(dpkg-deb --field "$deb" Architecture)"
    # What the helper of an installation compares before it installs anything.
    [ "$(dpkg-deb --field "$deb" Package)" = matter-rs ] || fail "$deb is not the package matter-rs"
    [ "$(dpkg-deb --field "$deb" Version)" = "$deb_version" ] ||
        fail "$deb has version $(dpkg-deb --field "$deb" Version), the release is $deb_version"
    [ "$(basename "$deb")" = "matter-rs_${deb_version}_${arch}.deb" ] || fail "$deb is not named after its version and architecture"
    image="$dist/matter-rs-${version}-${arch}.${suffix}"
    xtask update-image build --package "$deb" --arch "$arch" --version "$version" \
        --rollback-floor "$floor" --out "$image"
    # Against the keys of the source (or the key of the dry run): what fails here would be
    # refused by every installation.
    if ! xtask update-image verify "$image" "${verify[@]}"; then
        rm -f "$image"
        fail "$(basename "$image") does not verify: it was signed with a key that is no release key of this source"
    fi
    count=$((count + 1))
done
say "wrote $count update image(s) for $version"
