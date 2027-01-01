#!/usr/bin/env bash
# Checks a built .deb without installing it: architecture, contents, maintainer scripts, that
# the packaged binary and the update helper are static ELF files of the matching machine, and
# that the update helper gets its rights from nothing but its unit and is the helper of a
# release.
#
# Usage: packaging/deb/check-package.sh DEB DEB_ARCH BINARY HELPER
# Needs dpkg-deb and file.
set -euo pipefail

deb="${1:?usage: check-package.sh DEB DEB_ARCH BINARY HELPER}"
arch="${2:?}"
binary="${3:?}"
helper="${4:?usage: check-package.sh DEB DEB_ARCH BINARY HELPER}"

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
for path in ./usr/bin/matter-rs ./usr/lib/systemd/system/matter-rs.service \
    ./usr/lib/matter-rs/matter-rs-update ./usr/sbin/matter-rs-update \
    ./usr/lib/systemd/system/matter-rs-update.service \
    ./usr/lib/systemd/system/matter-rs-update.path \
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
# Below /usr only: /lib, /bin and /sbin are links to it on the systems the package is for, and
# a file under a name that is not its own is lost when the update helper rebuilds the package.
if grep -qE " \./(lib|bin|sbin)(/|\$)" <<<"$contents"; then
    fail "the package ships something below /lib, /bin or /sbin"
fi
# Directories and regular files only: the update helper rebuilds the installed package from
# its files before an update and refuses anything else.
other="$(grep -vE "^[d-]" <<<"$contents" || true)"
[ -z "$other" ] || fail "the package ships something that is neither a file nor a directory: $other"
# The update helper is a program of root like any other: no bit that gives its rights to
# whoever starts it. It gets them from its unit, which only root and systemd start. Nothing
# else in the package gives a right for it: the one polkit rule and the two bus policies are
# counted above, and there are no rules for sudo.
special="$(grep -E "^.{3}[sStT]|^.{6}[sStT]|^.{9}[sStT]" <<<"$contents" || true)"
[ -z "$special" ] || fail "a file of the package has a setuid, setgid or sticky bit: $special"
grep -q "^-rwxr-xr-x root/root .* ./usr/lib/matter-rs/matter-rs-update\$" <<<"$contents" ||
    fail "the update helper is not a program of root with mode 0755"
if grep -qE " \./(etc|usr/share)/sudoers" <<<"$contents"; then fail "the package ships rules for sudo"; fi
for unit in matter-rs-update.service matter-rs-update.path; do
    grep -q "^-rw-r--r-- root/root .* ./usr/lib/systemd/system/$unit\$" <<<"$contents" ||
        fail "$unit is not a file of root that only root may write"
done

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

desc="$(file -b "$helper")"
echo "$desc"
grep -q "ELF 64-bit" <<<"$desc" || fail "the update helper is not an ELF 64-bit binary"
grep -q "$machine" <<<"$desc" || fail "the update helper is not $machine"
grep -qE "statically linked|static-pie linked" <<<"$desc" || fail "the update helper is not static"

# What is in the package is what was checked.
unpacked="$(mktemp -d)"
trap 'rm -rf "$unpacked"' EXIT
dpkg-deb --extract "$deb" "$unpacked"
cmp -s "$binary" "$unpacked/usr/bin/matter-rs" || fail "the packaged binary is not BINARY"
cmp -s "$helper" "$unpacked/usr/lib/matter-rs/matter-rs-update" ||
    fail "the packaged update helper is not HELPER"
# The helper of a release, never the program for tests: that one trusts a key given to its
# build and reads waiting times from its environment, under names only it has.
if grep -q "MATTER_RS_UPDATE_TEST_" "$helper"; then
    fail "the update helper is the program for tests (feature insecure-test-build)"
fi
# No maintainer script stops, starts or restarts the unit of the helper: the helper is what
# runs them during an update. Only a removal stops and disables the unit that watches for
# an image.
control="$unpacked/DEBIAN-control"
mkdir "$control"
dpkg-deb --control "$deb" "$control"
code() { grep -v '^[[:space:]]*#' "$control/$1"; }
for script in postinst prerm postrm; do
    if code "$script" | grep -q "matter-rs-update\.service"; then
        fail "$script names the unit of the update helper"
    fi
done
if code postinst | grep -q "matter-rs-update"; then
    fail "the installation touches the update helper or the unit that starts it"
fi

echo "OK: $deb"
