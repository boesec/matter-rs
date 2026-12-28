#!/usr/bin/env bash
# Builds the .deb of a statically linked matter-rs binary from a staged tree with dpkg-deb.
#
# Usage: packaging/deb/build-deb.sh BINARY DEB_ARCH VERSION OUT_DIR
#   DEB_ARCH  amd64 or arm64
#   VERSION   the workspace version; a pre-release suffix "-rc1" becomes "~rc1" so that it sorts
#             before the release
# Writes OUT_DIR/matter-rs_<version>_<arch>.deb. Needs dpkg-deb (Debian, Ubuntu, or a container).
set -euo pipefail

binary="${1:?usage: build-deb.sh BINARY DEB_ARCH VERSION OUT_DIR}"
arch="${2:?}"
version="${3:?}"
out="${4:?}"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
# The tilde comes from a variable: written into the replacement, bash expands it to the home
# directory.
tilde='~'
deb_version="${version/-/$tilde}"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
chmod 0755 "$stage"

install -D -m 0755 "$binary" "$stage/usr/bin/matter-rs"
install -D -m 0644 "$root/packaging/systemd/matter-rs.service" \
    "$stage/lib/systemd/system/matter-rs.service"
# The drop-in that allows saving the configuration is an example only, never installed below /etc.
install -D -m 0644 "$root/packaging/systemd/config-write.conf.example" \
    "$stage/usr/share/doc/matter-rs/examples/config-write.conf.example"
# The service user may talk to the Bluetooth service of the system, and to nothing else there.
install -D -m 0644 "$root/packaging/dbus/matter-rs-bluetooth.conf" \
    "$stage/usr/share/dbus-1/system.d/matter-rs-bluetooth.conf"
# The service user may set up the Wi-Fi of the machine through NetworkManager, where the
# configuration asks for it (`bluetooth.host_wifi`): polkit reads the rule from here, and dpkg
# puts the file in place in one step, which is what polkit needs to notice it. How to take the
# rights away again is an example beside the others.
install -D -m 0644 "$root/packaging/polkit/49-matter-rs-wifi.rules" \
    "$stage/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules"
install -D -m 0644 "$root/packaging/polkit/48-matter-rs-wifi-off.rules.example" \
    "$stage/usr/share/doc/matter-rs/examples/48-matter-rs-wifi-off.rules.example"
# The same for a machine whose Wi-Fi wpa_supplicant runs without NetworkManager: there the
# system bus decides who may talk to wpa_supplicant, and this policy lets the service user make
# the calls the service makes. The example beside the others takes it away again.
install -D -m 0644 "$root/packaging/dbus/matter-rs-wifi.conf" \
    "$stage/usr/share/dbus-1/system.d/matter-rs-wifi.conf"
install -D -m 0644 "$root/packaging/dbus/matter-rs-wifi-off.conf.example" \
    "$stage/usr/share/doc/matter-rs/examples/matter-rs-wifi-off.conf.example"
# A drop-in for the unit of wpa_supplicant that gives it its D-Bus interface, as an example.
install -D -m 0644 "$root/packaging/systemd/wpa-supplicant-dbus.conf.example" \
    "$stage/usr/share/doc/matter-rs/examples/wpa-supplicant-dbus.conf.example"
install -D -m 0644 "$root/LICENSE" "$stage/usr/share/doc/matter-rs/copyright"
install -D -m 0644 "$root/README.md" "$stage/usr/share/doc/matter-rs/README.md"

install -d -m 0755 "$stage/DEBIAN"
sed -e "s/@VERSION@/$deb_version/" -e "s/@ARCH@/$arch/" "$here/control.in" >"$stage/DEBIAN/control"
for script in postinst prerm postrm; do
    install -m 0755 "$here/$script" "$stage/DEBIAN/$script"
done
# The configuration is generated on the target, so there is no conffile.

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$stage" "$out/matter-rs_${deb_version}_${arch}.deb"
