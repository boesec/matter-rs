#!/usr/bin/env bash
# Installs the amd64 .deb in a Debian container and checks the install, upgrade, remove and purge
# behaviour. Runs the same way in CI and locally.
#
# Usage: packaging/deb/test-install.sh DEB [IMAGE]
#   IMAGE defaults to debian:stable. The container engine is podman, or docker when there is no
#   podman; set CONTAINER_ENGINE to force one.
set -euo pipefail

deb="$(realpath "${1:?usage: test-install.sh DEB [IMAGE]}")"
image="${2:-debian:stable}"
engine="${CONTAINER_ENGINE:-$(command -v podman >/dev/null 2>&1 && echo podman || echo docker)}"

"$engine" run --rm -i -v "$deb:/pkg/matter-rs.deb:ro" "$image" bash -s <<'INNER'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo "== $*"; }

step "prepare: systemd (for systemd-analyze and systemctl) in the container"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends systemd >/dev/null

step "install"
apt-get install -y -qq /pkg/matter-rs.deb
matter-rs --version
getent passwd matter-rs >/dev/null || fail "user matter-rs missing"
getent group matter-rs >/dev/null || fail "group matter-rs missing"
cfg=/etc/matter-rs/config.toml
[ -f "$cfg" ] || fail "$cfg missing"
[ "$(stat -c '%a %U %G' "$cfg")" = "640 root matter-rs" ] || fail "config mode/owner: $(stat -c '%a %U %G' "$cfg")"
[ "$(stat -c '%a %U %G' /etc/matter-rs)" = "750 root matter-rs" ] || fail "config dir mode/owner"
matter-rs validate "$cfg" || fail "generated configuration does not validate"
[ -L /etc/systemd/system/multi-user.target.wants/matter-rs.service ] || fail "unit is not enabled"
systemd-analyze verify /lib/systemd/system/matter-rs.service || fail "unit does not verify"
if systemctl is-active --quiet matter-rs 2>/dev/null; then fail "unit must not be started"; fi
dpkg-query -W -f='${Conffiles}' matter-rs | grep -q . && fail "package has conffiles"

step "upgrade (second install of the same package) keeps the configuration"
before="$(sha256sum "$cfg")"
dpkg -i /pkg/matter-rs.deb >/dev/null
[ "$before" = "$(sha256sum "$cfg")" ] || fail "configuration changed by the second install"

step "remove keeps state and configuration"
mkdir -p /var/lib/matter-rs
echo state >/var/lib/matter-rs/marker
apt-get remove -y -qq matter-rs >/dev/null
[ ! -e /usr/bin/matter-rs ] || fail "binary still there after remove"
[ -f "$cfg" ] || fail "configuration gone after remove"
[ -f /var/lib/matter-rs/marker ] || fail "state gone after remove"
[ ! -e /etc/systemd/system/multi-user.target.wants/matter-rs.service ] || fail "unit still enabled after remove"

step "reinstall keeps the configuration"
apt-get install -y -qq /pkg/matter-rs.deb
[ "$before" = "$(sha256sum "$cfg")" ] || fail "configuration changed by the reinstall"

step "purge keeps state and configuration, removes the user"
apt-get purge -y -qq matter-rs >/dev/null
[ -f "$cfg" ] || fail "configuration gone after purge"
[ -f /var/lib/matter-rs/marker ] || fail "state gone after purge"
if getent passwd matter-rs >/dev/null; then fail "user still exists after purge"; fi
if getent group matter-rs >/dev/null; then fail "group still exists after purge"; fi

echo "OK: install test passed"
INNER
