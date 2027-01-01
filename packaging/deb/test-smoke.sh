#!/usr/bin/env bash
# A short test of a .deb in a Debian container of the package's platform, for a package other
# than the amd64 one: it installs, the binary and the
# update helper name the same version, the features are those of a release, the generated
# configuration validates, and the service starts as a bridge and as a controller that answers
# on its control socket. What the package may do on a system is tested once, with the amd64
# package (test-install.sh).
#
# The machine has to run the platform's programs itself, as an arm64 machine with 32-bit support
# does for linux/arm/v7. Under QEMU user mode the service does not start: it lacks socket
# options of multicast.
#
# Usage: packaging/deb/test-smoke.sh DEB PLATFORM IMAGE
#   PLATFORM  of the container, for example linux/arm/v7
#   IMAGE     a Debian image that exists for that platform
# The container engine is podman, or docker when there is no podman; set CONTAINER_ENGINE to
# force one.
set -euo pipefail

usage="usage: test-smoke.sh DEB PLATFORM IMAGE"
deb="$(realpath "${1:?$usage}")"
platform="${2:?$usage}"
image="${3:?$usage}"
engine="${CONTAINER_ENGINE:-$(command -v podman >/dev/null 2>&1 && echo podman || echo docker)}"

"$engine" run --rm -i --platform "$platform" -v "$deb:/pkg/matter-rs.deb:ro" "$image" bash -s <<'INNER'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo "== $*"; }

step "install"
echo "dpkg: $(dpkg --print-architecture), kernel: $(uname -m)"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends /pkg/matter-rs.deb
[ "$(dpkg-query -W -f='${Architecture}' matter-rs)" = "$(dpkg --print-architecture)" ] ||
    fail "the package is not of the container's architecture"

step "the programs run"
version="$(matter-rs --version)"
echo "$version"
helper="$(matter-rs-update --version)"
echo "$helper"
[ "$helper" = "matter-rs-update ${version#* }" ] || fail "the update helper is not the program of this release"
features="$(matter-rs features)"
echo "$features"
for feature in role-bridge role-controller ble host-wifi ble-proxy mgmt-api adapter-mqtt mqtt-tls \
    thread thread-radio self-update; do
    grep -qx "$feature" <<<"$features" || fail "the binary has no feature $feature"
done
cfg=/etc/matter-rs/config.toml
matter-rs validate "$cfg" || fail "the generated configuration does not validate"

# The service as its unit runs it, without systemd: the state directory is made by hand.
install -d -m 0700 -o matter-rs -g matter-rs /var/lib/matter-rs
running= # the process of the service
start_service() { # CONFIG
    : >/tmp/run.log
    # $! has to be the service itself, which setpriv and env become.
    setpriv --reuid=matter-rs --regid=matter-rs --clear-groups \
        env XDG_STATE_HOME=/var/lib matter-rs run --config "$1" >/tmp/run.log 2>&1 &
    running=$!
    for _ in $(seq 600); do
        if grep -q "node is running" /tmp/run.log; then return 0; fi
        kill -0 "$running" 2>/dev/null || break
        sleep 0.1
    done
    cat /tmp/run.log >&2
    fail "the service did not start with $1"
}
stop_service() {
    kill -TERM "$running"
    wait "$running" || { cat /tmp/run.log >&2; fail "the service did not stop cleanly"; }
    running=
}

step "the service runs as a bridge"
start_service "$cfg"
sleep 2
kill -0 "$running" 2>/dev/null || { cat /tmp/run.log >&2; fail "the service did not stay up"; }
stop_service

step "the service runs as a controller and answers"
controller=/etc/matter-rs/controller-test.toml
# No request to the ledger from a test.
{
    echo 'mode = "controller"'
    cat "$cfg"
    printf '\n[controller.attestation.dcl]\nenabled = false\n'
} >"$controller"
chgrp matter-rs "$controller"
chmod 0640 "$controller"
start_service "$controller"
setpriv --reuid=matter-rs --regid=matter-rs --clear-groups \
    env XDG_STATE_HOME=/var/lib matter-rs nodes --config "$controller" status ||
    { cat /tmp/run.log >&2; fail "the controller does not answer"; }
stop_service

echo "OK: smoke test passed"
INNER
