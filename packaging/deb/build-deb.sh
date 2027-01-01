#!/usr/bin/env bash
# Builds the .deb of a statically linked matter-rs binary and its update helper from a staged
# tree with dpkg-deb.
#
# Usage: packaging/deb/build-deb.sh BINARY DEB_ARCH VERSION OUT_DIR HELPER
#   DEB_ARCH  amd64, arm64 or armhf (ARMv7 or newer, hard float)
#   VERSION   the workspace version, the one BINARY was built with: the update helper compares
#             the version of the package with what the running service says it is. A
#             pre-release suffix "-rc1" becomes "~rc1" so that it sorts before the release
#   HELPER    the program matter-rs-update of the same build (package matter-rs-updater)
# Writes OUT_DIR/matter-rs_<version>_<arch>.deb. Needs dpkg-deb (Debian, Ubuntu, or a container).
set -euo pipefail

binary="${1:?usage: build-deb.sh BINARY DEB_ARCH VERSION OUT_DIR HELPER}"
arch="${2:?}"
version="${3:?}"
out="${4:?}"
helper="${5:?usage: build-deb.sh BINARY DEB_ARCH VERSION OUT_DIR HELPER}"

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
# The units are below /usr/lib, where they are on every system this package is for. (Earlier
# packages had the unit of the service below /lib, which is a link to /usr/lib there: the same
# file, under a name that is not its own.)
install -D -m 0644 "$root/packaging/systemd/matter-rs.service" \
    "$stage/usr/lib/systemd/system/matter-rs.service"
# The update helper: a program of root that installs a signed update image the service was
# given (doc/self-update.md), the unit that runs it and the unit that starts it for an image.
# Neither unit is enabled by the package: nothing of this runs until root says
# `matter-rs-update enable`. The command on the path of root is a regular file, not a link:
# the helper rebuilds the installed package from its files before an update, and takes
# nothing but regular files for that.
install -D -m 0755 "$helper" "$stage/usr/lib/matter-rs/matter-rs-update"
install -D -m 0755 "$here/matter-rs-update" "$stage/usr/sbin/matter-rs-update"
install -D -m 0644 "$root/packaging/systemd/matter-rs-update.service" \
    "$stage/usr/lib/systemd/system/matter-rs-update.service"
install -D -m 0644 "$root/packaging/systemd/matter-rs-update.path" \
    "$stage/usr/lib/systemd/system/matter-rs-update.path"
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
# Systems on ARMv6 boards call their architecture armhf too, and would take this package; its
# programs are for ARMv7 and would only crash there.
if [ "$arch" = armhf ]; then
    install -m 0755 "$here/preinst-armhf" "$stage/DEBIAN/preinst"
fi
# The configuration is generated on the target, so there is no conffile.

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$stage" "$out/matter-rs_${deb_version}_${arch}.deb"
