#!/usr/bin/env bash
# The update helper on a real machine: a container with systemd, dpkg and a service unit, in
# which a helper built for tests installs stub packages of the service.
#
#   crates/updater/tests/container/run.sh
#
# It needs podman (rootless is enough; CONTAINER_ENGINE names another engine), cargo, and the
# Rust target x86_64-unknown-linux-musl. It changes nothing on the machine it is started on:
# every dpkg and systemctl call runs inside the container. It builds the image
# `matter-rs-updater-test` and leaves it for the next run (`podman rmi matter-rs-updater-test`
# removes it); its container and its files are removed when it ends.
#
# What it does:
#
# - makes three throw-away key pairs and builds the helper's program for tests (feature
#   `insecure-test-build`) so that it trusts the first one, and twice more for a change of the
#   key, into a target directory of its own;
# - builds stub packages of the service inside the container (stub-package.sh), with the real
#   maintainer scripts and the real units, and wraps them into signed images on the host;
# - installs the first package, starts the service, switches updates on, and then puts one
#   offer after the other where the service would put it, as the user of the service.
#
# A power loss is the container killed with SIGKILL and started again. That ends every
# process at once and boots the machine anew; what was written before stays, synced or not.
# Whether the helper syncs what it must is not what this test sees.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../../.." && pwd)"
engine="${CONTAINER_ENGINE:-podman}"
cargo="${CARGO:-cargo}"
image="matter-rs-updater-test"
name="matter-rs-updater-test-$$"
target="x86_64-unknown-linux-musl"
work="$(mktemp -d)"
out="$work/out"
keys="$work/keys"
home="/var/lib/matter-rs-update"
drop="/var/lib/matter-rs/self-update"

cleanup() {
    "$engine" rm -f "$name" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

say() { printf '%s\n' "$*"; }
in_c() { "$engine" exec "$name" "$@"; }
as_service() { "$engine" exec --user matter-rs "$name" "$@"; }

fail() {
    say "FAILED: $*"
    say "--- status"
    in_c cat "$home/status.json" 2>/dev/null || say "(none)"
    say "--- package"
    # shellcheck disable=SC2016 # the format is dpkg-query's, not the shell's
    in_c dpkg-query -W -f '${db:Status-Abbrev}${Version}\n' matter-rs 2>&1 || true
    say "--- log of the helper"
    in_c journalctl -u matter-rs-update.service -n 60 --no-pager 2>&1 || true
    exit 1
}

# ---- keys, helper, container -----------------------------------------------------------

say "== keys and helper"
mkdir -p "$out" "$keys"
(cd "$root" && "$cargo" build --quiet --package matter-rs-xtask)
xtask() { (cd "$root" && "$cargo" run --quiet --package matter-rs-xtask -- "$@"); }
xtask update-key new "$keys/trusted" >/dev/null
xtask update-key new "$keys/other" >/dev/null
xtask update-key new "$keys/next" >/dev/null
public() { grep -v '^#' "$keys/$1"/*.public | head -n 1; }

# helper FILE KEY [KEY]: the helper's program for tests, built to trust those keys.
helper() {
    (cd "$root" && MATTER_RS_UPDATE_TEST_KEY="$(public "$2")" \
        MATTER_RS_UPDATE_TEST_KEY_2="${3:+$(public "$3")}" "$cargo" build --quiet --release \
        --package matter-rs-updater --features insecure-test-build \
        --bin matter-rs-update-test-build --target "$target" \
        --target-dir "$root/target/updater-test")
    install -m 755 "$root/target/updater-test/$target/release/matter-rs-update-test-build" \
        "$out/$1"
    "$out/$1" --version | grep -q 'TEST BUILD' || { say "not a test build"; exit 1; }
}
# The helper of most versions, and the two of a change of the key: the one of the release
# that brings the new key, and the one of the release that drops the old key.
helper matter-rs-update trusted
helper helper-both trusted next
helper helper-next next

say "== container"
"$engine" build --quiet --tag "$image" --file "$here/Containerfile" "$here" >/dev/null
"$engine" run --detach --name "$name" --systemd=always --network=none \
    --security-opt label=disable \
    --volume "$root:/repo:ro" --volume "$out:/out" "$image" >/dev/null

wait_boot() {
    for _ in $(seq 1 120); do
        if in_c systemctl is-system-running 2>/dev/null | grep -Eq 'running|degraded'; then
            return 0
        fi
        sleep 0.5
    done
    say "FAILED: the container did not come up"
    exit 1
}
wait_boot

# ---- packages and images ---------------------------------------------------------------

# package VERSION KIND [HELPER]
package() { in_c /repo/crates/updater/tests/container/stub-package.sh "$@"; }

# image VERSION [KEY [ARCH [FLOOR [SECOND KEY]]]]: the package of VERSION as a signed image
# VERSION.ota.
image() {
    local key="${2:-trusted}" arch="${3:-amd64}" floor="${4:-1.0.0}" second="${5:-}"
    # The private keys go through the environment, never through an argument.
    MATTER_RS_UPDATE_SIGNING_KEY="$(cat "$keys/$key"/*.secret)" \
        MATTER_RS_UPDATE_SIGNING_KEY_2="${second:+$(cat "$keys/$second"/*.secret)}" \
        xtask update-image build \
        --package "$out/matter-rs_$1_amd64.deb" --arch "$arch" --version "$1" \
        --rollback-floor "$floor" --out "$out/$1.ota" >/dev/null
    chmod a+r "$out/$1.ota"
}

# release VERSION KIND: package and image.
release() {
    package "$1" "$2"
    image "$1"
}

# ---- what the test looks at ------------------------------------------------------------

field() { in_c cat "$home/status.json" 2>/dev/null | sed -n "s/.*\"$1\":\"\\([^\"]*\\)\".*/\\1/p"; }
# shellcheck disable=SC2016 # the format is dpkg-query's, not the shell's
installed() { in_c dpkg-query -W -f '${db:Status-Abbrev}${Version}' matter-rs; }

# The service's hands: puts FILE where an offer goes, written beside and then renamed.
offer() {
    in_c rm -f "$home/status.json"
    as_service sh -c "mkdir -p $drop && cp /out/$1 $drop/offer.new && mv $drop/offer.new $drop/offer.ota"
}

# Until the helper has said how it ended and is no longer running.
wait_done() {
    for _ in $(seq 1 300); do
        if in_c sh -c "test ! -e $home/journal \
            && grep -q '\"phase\":null' $home/status.json 2>/dev/null \
            && grep -q '\"last\":{' $home/status.json \
            && systemctl show -p ActiveState --value matter-rs-update.service \
                | grep -Eq '^(inactive|failed)\$'"; then
            return 0
        fi
        sleep 1
    done
    fail "the helper did not finish"
}

# The machine is whole: the package consistent, the service running the installed version,
# the watch for offers alive, no offer left, state and configuration untouched.
healthy() {
    local version="$1" audit
    audit="$(in_c dpkg --audit)"
    [ -z "$audit" ] || fail "dpkg --audit: $audit"
    for _ in $(seq 1 30); do
        in_c systemctl -q is-active matter-rs.service && break
        sleep 1
    done
    in_c systemctl -q is-active matter-rs.service || fail "the service is not active"
    for _ in $(seq 1 10); do
        [ "$(in_c tail -n 1 /var/lib/matter-rs/runs.log)" = "$version" ] && break
        sleep 0.5
    done
    [ "$(in_c tail -n 1 /var/lib/matter-rs/runs.log)" = "$version" ] \
        || fail "the service runs $(in_c tail -n 1 /var/lib/matter-rs/runs.log), not $version"
    in_c systemctl -q is-active matter-rs-update.path || fail "the watch for offers is not active"
    [ "$(in_c systemctl show -p Result --value matter-rs-update.service)" = success ] \
        || fail "the unit of the helper failed"
    in_c test ! -e "$drop/offer.ota" || fail "an offer is left"
    in_c test ! -L "$drop/offer.ota" || fail "an offer is left"
    [ "$(in_c sha256sum /var/lib/matter-rs/fabrics.dat /etc/matter-rs/config.toml)" = "$sums" ] \
        || fail "the state or the configuration of the service changed"
}

# expect RESULT REASON VERSION: how the last attempt ended and what is installed.
expect() {
    local result reason
    result="$(field result)"
    reason="$(field reason)"
    [ "$result" = "$1" ] || fail "result '$result', expected '$1'"
    [ "$reason" = "$2" ] || fail "reason '$reason', expected '$2'"
    [ "$(installed)" = "ii $3" ] || fail "installed '$(installed)', expected '$3'"
    healthy "$3"
}

# update FILE RESULT REASON VERSION: one offer from the hands of the service to its end.
update() {
    offer "$1"
    wait_done
    expect "$2" "$3" "$4"
    say "ok: $1 -> $2${3:+ ($3)}, installed $4"
}

# hostile NAME SCRIPT: SCRIPT, run as the service in its directory of offers, puts something
# there that is no plain file. It must be refused and nothing may be installed.
hostile() {
    in_c rm -f "$home/status.json"
    as_service sh -c "mkdir -p $drop && cd $drop && $2"
    wait_done
    expect refused "unsafe file" "$current"
    say "ok: $1 -> refused (unsafe file)"
}

# timing BUSY_LIMIT: the waiting times of the helper, short enough for a test.
timing() {
    in_c sh -c "printf '%s\n' MATTER_RS_UPDATE_TEST_START_WINDOW=20 MATTER_RS_UPDATE_TEST_STABLE=6 \
        MATTER_RS_UPDATE_TEST_BUSY_RETRY=2 MATTER_RS_UPDATE_TEST_BUSY_LIMIT=$1 \
        >/etc/matter-rs-update-test.env"
}

# unit_addition NAME [LINE...]: an addition to the unit of the helper; without lines it is
# taken away again.
unit_addition() {
    local file="/etc/systemd/system/matter-rs-update.service.d/$1.conf"
    shift
    if [ $# -gt 0 ]; then
        in_c sh -c 'file="$1"; shift; printf "%s\n" "$@" >"$file"' sh "$file" "$@"
    else
        in_c rm -f "$file"
    fi
    in_c systemctl daemon-reload
}

# starts: how often the unit of the helper was started since the machine came up.
starts() {
    in_c journalctl -b -u matter-rs-update.service -o cat --no-pager \
        | grep -c '^Starting matter-rs-update.service' || true
}

# idle: until the unit of the helper does nothing and waits for nothing.
idle() {
    for _ in $(seq 1 60); do
        [ "$(in_c systemctl show -p ActiveState --value matter-rs-update.service)" = inactive ] \
            && return 0
        sleep 1
    done
    fail "the unit of the helper does not come to rest"
}

# hold_lock SECONDS: another program holds the lock of the package manager.
hold_lock() {
    # shellcheck disable=SC2016 # a Perl program, with the seconds put in
    "$engine" exec --detach "$name" perl -e 'use Fcntl;
        open(my $f, "+>>", "/var/lib/dpkg/lock-frontend") or die;
        my $lock = pack("s s q q i", F_WRLCK, 0, 0, 0, 0);
        fcntl($f, F_SETLK, $lock) or die "lock: $!";
        sleep '"$1"';' >/dev/null
    sleep 1
}

# power_loss: every process dies at once and the machine boots again.
power_loss() {
    "$engine" kill --signal KILL "$name" >/dev/null
    "$engine" start "$name" >/dev/null
    wait_boot
}

# power_loss_at PHASE FILE: the offer FILE, and a power loss when the journal reaches PHASE.
power_loss_at() {
    in_c sh -c "echo $1 >$home/test-pause-at"
    offer "$2"
    for _ in $(seq 1 180); do
        in_c test -e "$home/test-pause-at" || break
        sleep 1
    done
    in_c test ! -e "$home/test-pause-at" || fail "the helper never reached '$1'"
    [ "$(in_c sed -n 's/^phase=//p' "$home/journal")" = "$1" ] || fail "the journal is not at '$1'"
    sleep 1
    power_loss
    wait_done
}

# ---- the first installation ------------------------------------------------------------

say "== first installation"
# As minimal images of Debian and Ubuntu have it: the package manager installs no
# documentation, but still lists it among the files of a package.
in_c sh -c "echo 'path-exclude=/usr/share/doc/*' >/etc/dpkg/dpkg.cfg.d/no-documentation"
package 1.0.0 good
# The units are the ones of the package. A helper built for tests reads its waiting times
# from a file, which this addition to the unit gives it; a helper of a release reads none.
in_c sh -c "mkdir -p /etc/systemd/system/matter-rs-update.service.d \
    && printf '[Service]\nEnvironmentFile=-/etc/matter-rs-update-test.env\n' \
        >/etc/systemd/system/matter-rs-update.service.d/test.conf"
in_c dpkg --install /out/matter-rs_1.0.0_amd64.deb >/dev/null
[ "$(in_c systemctl is-enabled matter-rs-update.path)" = disabled ] \
    || { say "FAILED: updates are on after an installation"; exit 1; }
in_c systemctl start matter-rs.service
for _ in $(seq 1 20); do
    in_c test -e /var/lib/matter-rs/fabrics.dat && break
    sleep 0.5
done
sums="$(in_c sha256sum /var/lib/matter-rs/fabrics.dat /etc/matter-rs/config.toml)"
timing 600
in_c /usr/lib/matter-rs/matter-rs-update enable >/dev/null
in_c grep -q '"ready":true' "$home/status.json" || fail "the helper is not ready"
in_c grep -q '"test_build":true' "$home/status.json" || fail "the helper does not say it is a test build"
[ "$(in_c stat -c '%a %U' "$home")" = "711 root" ] || fail "the mode of the helper's directory"
[ "$(in_c stat -c '%a %U' "$home/status.json")" = "644 root" ] || fail "the mode of the status file"
current=1.0.0
dpkg_log_lines() { in_c sh -c 'wc -l </var/log/dpkg.log'; }

# ---- a good update ---------------------------------------------------------------------

say "== a good update"
release 1.0.1 good
update 1.0.1.ota installed "" 1.0.1
current=1.0.1
in_c test ! -e "$home/work/staged" || fail "the copy of the offer is left"
in_c test ! -e /usr/share/doc/matter-rs/README || fail "the documentation was installed"
in_c journalctl -u matter-rs-update.service --no-pager | grep 'way back is built without' >/dev/null \
    || fail "the way back was not built without the excluded documentation"

# ---- never installed -------------------------------------------------------------------

say "== offers that are never installed"
before="$(dpkg_log_lines)"

head -c 5000 /dev/urandom >"$out/garbage.ota"
chmod a+r "$out/garbage.ota"
update garbage.ota refused "not an image" "$current"

release 1.0.6 good
cp "$out/1.0.6.ota" "$out/tampered.ota"
# Its last byte, the last one of the package, becomes another one.
last="$(tail -c 1 "$out/tampered.ota" | od -An -tu1 | tr -d ' ')"
# shellcheck disable=SC2059 # the format is the byte, as an octal escape
printf "\\$(printf '%03o' $(((last + 1) % 256)))" | dd of="$out/tampered.ota" bs=1 \
    seek=$(($(stat -c %s "$out/tampered.ota") - 1)) conv=notrunc status=none
update tampered.ota refused "digest mismatch" "$current"

image 1.0.6 other
update 1.0.6.ota refused "unknown key" "$current"

image 1.0.6 trusted arm64
update 1.0.6.ota refused "wrong architecture" "$current"

# An image whose way back begins above the installed version.
image 1.0.6 trusted amd64 1.0.2
update 1.0.6.ota refused "no way back" "$current"

image 1.0.0
update 1.0.0.ota refused "not newer" "$current"
update 1.0.1.ota refused "not newer" "$current"

release 1.0.5 badconfig
update 1.0.5.ota refused "pre-flight failed" "$current"

say "== files that are no plain files"
image 1.0.6
hostile "a symbolic link to a good image" "ln -s /out/1.0.6.ota offer.ota"
hostile "a FIFO" "mkfifo offer.ota"
hostile "a directory with content" "mkdir offer.ota && touch offer.ota/inside"
as_service sh -c "rm -rf $drop/offer.ota.refused-*"
hostile "a hard link" "cp /out/1.0.6.ota kept && ln kept offer.ota"
as_service rm -f "$drop/kept"
hostile "a sparse file of a terabyte" "truncate -s 1T offer.ota"
hostile "an empty file" ": >offer.ota"

in_c rm -f "$home/status.json"
as_service sh -c "cd /var/lib/matter-rs && mkdir elsewhere && cp /out/1.0.6.ota elsewhere/offer.ota \
    && mv self-update moved-away && ln -s elsewhere self-update"
wait_done
expect refused "unsafe file" "$current"
in_c test ! -L /var/lib/matter-rs/self-update || fail "the link in place of the directory is left"
in_c test -e /var/lib/matter-rs/elsewhere/offer.ota || fail "the helper followed the link"
as_service rm -rf /var/lib/matter-rs/elsewhere /var/lib/matter-rs/moved-away
say "ok: a link in place of the directory of offers -> refused (unsafe file)"

[ "$(dpkg_log_lines)" = "$before" ] || fail "the package manager was run for an offer that was refused"

# ---- versions that do not start --------------------------------------------------------

say "== versions that do not start"
release 1.0.2 exits
update 1.0.2.ota "rolled back" "did not start" "$current"
in_c grep -qx 1.0.2 "$home/failed" || fail "the failed version is not remembered"
update 1.0.2.ota refused "failed before" "$current"
in_c /usr/lib/matter-rs/matter-rs-update forget-failed | grep 1.0.2 >/dev/null || fail "forget-failed"
in_c test ! -e "$home/failed" || fail "the list of failed versions is left"

release 1.0.3 silent
update 1.0.3.ota "rolled back" "did not report alive" "$current"

release 1.0.4 restarts
update 1.0.4.ota "rolled back" "did not stay up" "$current"

release 1.0.9 brokenhelper
update 1.0.9.ota "rolled back" "helper self-test failed" "$current"
in_c /usr/lib/matter-rs/matter-rs-update --self-test >/dev/null || fail "the helper of the version before is not back"

# ---- the helper stopped during the pre-flight ------------------------------------------

say "== the helper stopped while the new program checks the configuration"
preflight_units() {
    in_c systemctl list-units --no-legend --plain 'matter-rs-update-preflight-*' | awk '{print $1}'
}
# A helper that was killed is started again after a while; here soon enough to find the unit
# of the first check, which takes 20 seconds.
unit_addition soon '[Service]' RestartSec=2
release 1.2.0 slowcheck
offer 1.2.0.ota
for _ in $(seq 1 60); do
    [ -z "$(preflight_units)" ] || break
    sleep 0.5
done
first="$(preflight_units)"
[ -n "$first" ] || fail "the pre-flight never ran"
in_c systemctl kill --signal=KILL matter-rs-update.service
# The helper is started again while the unit of the first check still runs.
for _ in $(seq 1 30); do
    [ "$(preflight_units | grep -cv "^$first\$" || true)" -ge 1 ] && break
    sleep 0.5
done
preflight_units | grep "^$first\$" >/dev/null || fail "the first check ended too early for this test"
[ "$(preflight_units | wc -l)" -ge 2 ] || fail "the second check did not start beside the first"
wait_done
expect installed "" 1.2.0
current=1.2.0
unit_addition soon
say "ok: helper killed during the pre-flight -> installed 1.2.0"

# ---- a helper that cannot take the offer -----------------------------------------------

say "== a helper that cannot take the offer"
release 1.3.0 good

# No openat2, as on an old kernel: this restriction of systemd takes the call away. The
# helper can then neither read nor remove the offer.
unit_addition nosys '[Service]' RestrictSUIDSGID=yes
before="$(starts)"
offer 1.3.0.ota
for _ in $(seq 1 30); do
    [ "$(field result)" = refused ] && break
    sleep 1
done
[ "$(field result)/$(field reason)" = "refused/helper failed" ] \
    || fail "the helper does not say that it failed: $(field result)/$(field reason)"
sleep 20
in_c test -e "$drop/offer.ota" || fail "the offer is gone: this test shows nothing"
[ "$(starts)" -eq $((before + 1)) ] || fail "started $(($(starts) - before)) times for one offer"
# The service reads the refusal and takes the offer back.
as_service rm "$drop/offer.ota"
idle
healthy "$current"
unit_addition nosys
say "ok: no openat2 -> refused once, started once in 20 seconds"

# No helper that can be started at all: nobody reads anything.
in_c mv /usr/lib/matter-rs/matter-rs-update /usr/lib/matter-rs/moved-away
before="$(starts)"
offer 1.3.0.ota
sleep 40
tries=$(($(starts) - before))
{ [ "$tries" -ge 1 ] && [ "$tries" -le 2 ]; } || fail "started $tries times in 40 seconds"
in_c systemctl -q is-active matter-rs-update.path || fail "the watch for offers has ended"
# Switched off while its unit waits to try again: the offer is left alone.
in_c mv /usr/lib/matter-rs/moved-away /usr/lib/matter-rs/matter-rs-update
in_c /usr/lib/matter-rs/matter-rs-update disable >/dev/null
[ "$(in_c systemctl show -p ActiveState --value matter-rs-update.service)" != activating ] \
    || fail "switched off, the helper is still to be started"
# Switched on again it takes the offer that still lies there.
in_c rm -f "$home/status.json"
in_c /usr/lib/matter-rs/matter-rs-update enable >/dev/null
wait_done
expect installed "" 1.3.0
current=1.3.0
say "ok: a helper that cannot be started -> $tries starts in 40 seconds, then installed 1.3.0"

# ---- a busy package manager ------------------------------------------------------------

say "== a busy package manager"
release 1.3.1 good
hold_lock 8
update 1.3.1.ota installed "" 1.3.1
current=1.3.1
# Without -q: grep reads to the end, so that journalctl is not cut off (pipefail).
in_c journalctl -u matter-rs-update.service --no-pager | grep 'package manager is busy' >/dev/null \
    || fail "the helper did not wait for the lock"

release 1.3.2 good
timing 6
hold_lock 30
update 1.3.2.ota refused "package manager busy" "$current"
if in_c grep -qx 1.3.2 "$home/failed"; then
    fail "a busy package manager counted against the version"
fi
timing 600
sleep 25
update 1.3.2.ota installed "" 1.3.2
current=1.3.2

# ---- power loss ------------------------------------------------------------------------

say "== a power loss at every step"
minor=0
for phase in staged prepared installing watching committed; do
    version="1.5.$minor"
    minor=$((minor + 1))
    release "$version" good
    power_loss_at "$phase" "$version.ota"
    expect installed "" "$version"
    current="$version"
    say "ok: power loss at '$phase' -> installed $version"
done

for phase in rolling-back rolled-back; do
    version="1.6.$minor"
    minor=$((minor + 1))
    release "$version" exits
    power_loss_at "$phase" "$version.ota"
    expect "rolled back" "did not start" "$current"
    say "ok: power loss at '$phase' -> rolled back, installed $current"
done

say "== a power loss while the package manager installs"
release 1.7.0 slow
offer 1.7.0.ota
for _ in $(seq 1 120); do
    case "$(installed)" in
    "iF 1.7.0" | "iU 1.7.0") break ;;
    esac
    sleep 0.5
done
case "$(installed)" in
"iF 1.7.0" | "iU 1.7.0") ;;
*) fail "the package manager never was in the middle of the installation: $(installed)" ;;
esac
power_loss
wait_done
expect installed "" 1.7.0
current=1.7.0
say "ok: power loss in the middle of the installation -> installed 1.7.0"

say "== after all that, an update still goes through"
release 1.8.0 good
update 1.8.0.ota installed "" 1.8.0
current=1.8.0

# ---- a change of the key ---------------------------------------------------------------

# Three releases: A trusts the old key (what is installed), B the old and the new one, C the
# new one only. An installation gets from A to C through B and in no other way.
say "== a change of the key"
# The keys the installed helper trusts, as it says itself. The status file is written by the
# helper that did the update, which is the one of the version before.
key_ids() { in_c /usr/lib/matter-rs/matter-rs-update --self-test | grep -v '^TEST BUILD$' | sort; }
# id_of KEY: the id of a key of this run.
id_of() { sed -n 's/^#.* key id \([0-9a-f]\{16\}\)\.$/\1/p' "$keys/$1"/*.public; }
# What a helper for tests trusts besides the keys of this run: the release keys of the source,
# in every one of them.
release_ids="$(key_ids | grep -vxF "$(id_of trusted)" || true)"
# trusts WHOSE KEY...: the installed helper trusts the release keys, these keys of the run
# and no other.
trusts() {
    local whose="$1" expected
    shift
    expected="$({ printf '%s\n' "$release_ids"; for key in "$@"; do id_of "$key"; done; } | sed '/^$/d' | sort)"
    [ "$(key_ids)" = "$expected" ] || fail "the helper of $whose trusts $(key_ids), not $expected"
}
for key in trusted other next; do
    [ -n "$(id_of "$key")" ] || fail "the key '$key' of this run has no id"
done
if printf '%s\n' "$release_ids" | grep -qxF -e "$(id_of other)" -e "$(id_of next)"; then
    fail "the helper of A trusts a key of this run it was not built with"
fi
trusts A trusted

# C straight after A: signed with a key that A has never heard of.
package 1.9.2 good helper-next
image 1.9.2 next
update 1.9.2.ota refused "unknown key" "$current"

# B does not start: the way back brings the helper of A with it, and the keys of A.
package 1.9.0 exits helper-both
image 1.9.0 trusted amd64 1.0.0 next
update 1.9.0.ota "rolled back" "did not start" "$current"
trusts "A, after the way back," trusted

# B, signed with both keys: A takes it for the old one.
package 1.9.1 good helper-both
image 1.9.1 trusted amd64 1.0.0 next
update 1.9.1.ota installed "" 1.9.1
current=1.9.1
trusts B trusted next

# C, signed with the new key only: B takes it.
update 1.9.2.ota installed "" 1.9.2
current=1.9.2
trusts C next

# From C on the old key signs nothing that is installed, and the new one does.
package 1.9.3 good helper-next
image 1.9.3 trusted
update 1.9.3.ota refused "unknown key" "$current"
image 1.9.3 next
update 1.9.3.ota installed "" 1.9.3

say "all scenarios passed"
