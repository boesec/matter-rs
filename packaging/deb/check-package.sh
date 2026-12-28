#!/usr/bin/env bash
# Checks a built .deb without installing it: architecture, contents, maintainer scripts, and
# that the packaged binary is a static ELF of the matching machine.
#
# Usage: packaging/deb/check-package.sh DEB DEB_ARCH BINARY
# Needs dpkg-deb and file.
set -euo pipefail

deb="${1:?usage: check-package.sh DEB DEB_ARCH BINARY}"
arch="${2:?}"
binary="${3:?}"

case "$arch" in
    amd64) machine="x86-64" ;;
    arm64) machine="ARM aarch64" ;;
    *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac

fail() { echo "FAIL: $*" >&2; exit 1; }

info="$(dpkg-deb --info "$deb")"
echo "$info"
grep -q "^ Architecture: $arch\$" <<<"$info" || fail "architecture is not $arch"
grep -q "^ Package: matter-rs\$" <<<"$info" || fail "package name"

contents="$(dpkg-deb --contents "$deb")"
echo "$contents"
for path in ./usr/bin/matter-rs ./lib/systemd/system/matter-rs.service \
    ./usr/share/doc/matter-rs/examples/config-write.conf.example \
    ./usr/share/dbus-1/system.d/matter-rs-bluetooth.conf \
    ./usr/share/dbus-1/system.d/matter-rs-wifi.conf \
    ./usr/share/doc/matter-rs/examples/matter-rs-wifi-off.conf.example \
    ./usr/share/doc/matter-rs/examples/wpa-supplicant-dbus.conf.example \
    ./usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules \
    ./usr/share/doc/matter-rs/examples/48-matter-rs-wifi-off.rules.example; do
    grep -q " $path\$" <<<"$contents" || fail "missing $path"
done
# The one rule for polkit, readable by its daemon, and no other.
rules="$(grep -c "/polkit-1/rules.d/." <<<"$contents" || true)"
[ "$rules" = 1 ] || fail "the package has $rules polkit rules, not one"
grep -q "^-rw-r--r-- root/root .* ./usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules\$" <<<"$contents" ||
    fail "the polkit rule is not a file of root that everybody may read"
# The two bus policies, readable by the bus, and no other.
policies="$(grep -c "/dbus-1/system.d/." <<<"$contents" || true)"
[ "$policies" = 2 ] || fail "the package has $policies bus policies, not two"
grep -q "^-rw-r--r-- root/root .* ./usr/share/dbus-1/system.d/matter-rs-wifi.conf\$" <<<"$contents" ||
    fail "the bus policy for wpa_supplicant is not a file of root that everybody may read"
if grep -q " ./etc/" <<<"$contents"; then fail "the package must not ship anything below /etc"; fi

control_files="$(dpkg-deb --ctrl-tarfile "$deb" | tar -t)"
for script in postinst prerm postrm; do
    grep -q "^\./$script\$" <<<"$control_files" || fail "missing $script"
done
if grep -q "conffiles" <<<"$control_files"; then fail "the package must not declare conffiles"; fi

desc="$(file -b "$binary")"
echo "$desc"
grep -q "ELF 64-bit" <<<"$desc" || fail "not an ELF 64-bit binary"
grep -q "$machine" <<<"$desc" || fail "binary is not $machine"
grep -qE "statically linked|static-pie linked" <<<"$desc" || fail "binary is not static"

echo "OK: $deb"
