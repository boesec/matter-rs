#!/usr/bin/env bash
# Packs what compile.sh made into a .deb with dpkg-deb. Runs in the build container (build.sh).
#
# Usage: pack.sh COMPILED DEB_ARCH OUT_DIR
# Writes OUT_DIR/matter-rs-otbr_<version>_<arch>.deb. The same input gives the same bytes: owners,
# modes, order and compression are fixed, and every time stamp is that of the pinned commit.
set -euo pipefail

compiled="${1:?usage: pack.sh COMPILED DEB_ARCH OUT_DIR}"
arch="${2:?}"
out="${3:?}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=packaging/otbr/pin.env
. "$here/pin.env"

umask 022
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
chmod 0755 "$stage"
doc="$stage/usr/share/doc/matter-rs-otbr"

install -D -m 0755 "$compiled/otbr-agent" "$stage/usr/sbin/matter-rs-otbr-agent"
install -D -m 0644 "$here/matter-rs-otbr.service" \
    "$stage/usr/lib/systemd/system/matter-rs-otbr.service"
install -D -m 0644 "$here/matter-rs-otbr.conf" \
    "$stage/usr/share/dbus-1/system.d/matter-rs-otbr.conf"
install -D -m 0644 "$compiled/copyright" "$doc/copyright"
cp -r "$compiled/licenses" "$doc/licenses"
# What this very package was built from.
install -m 0644 "$here/pin.env" "$doc/sources"

size="$(du -k --apparent-size -s "$stage" | cut -f 1)"
install -d -m 0755 "$stage/DEBIAN"
sed -e "s/@VERSION@/$OTBR_PACKAGE_VERSION/" -e "s/@ARCH@/$arch/" -e "s/@SIZE@/$size/" \
    "$here/control.in" >"$stage/DEBIAN/control"
for script in postinst prerm postrm; do
    install -m 0755 "$here/$script" "$stage/DEBIAN/$script"
done

find "$stage" -exec touch --no-dereference --date="@$OTBR_COMMIT_TIME" {} +
mkdir -p "$out"
SOURCE_DATE_EPOCH="$OTBR_COMMIT_TIME" dpkg-deb --root-owner-group --uniform-compression \
    --threads-max=1 -Zxz -z6 --build "$stage" \
    "$out/matter-rs-otbr_${OTBR_PACKAGE_VERSION}_${arch}.deb"
