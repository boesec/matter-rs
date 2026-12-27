#!/usr/bin/env bash
# Checks a built matter-rs-otbr .deb without installing it: fields, contents, maintainer scripts, a
# static binary of the matching machine without the interfaces that are to stay out, and the
# licence text of every part that is linked in.
#
# Usage: packaging/otbr/check-package.sh DEB DEB_ARCH
# Needs dpkg-deb, file and python3 (3.11 or later).
set -euo pipefail

deb="${1:?usage: check-package.sh DEB DEB_ARCH}"
arch="${2:?usage: check-package.sh DEB DEB_ARCH}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=packaging/otbr/pin.env
. "$here/pin.env"

case "$arch" in
    amd64) machine="x86-64" ;;
    arm64) machine="ARM aarch64" ;;
    *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac

fail() { echo "FAIL: $*" >&2; exit 1; }
field() { dpkg-deb --field "$deb" "$1"; }

[ "$(field Package)" = matter-rs-otbr ] || fail "package name"
[ "$(field Architecture)" = "$arch" ] || fail "architecture is not $arch"
[ "$(field Version)" = "$OTBR_PACKAGE_VERSION" ] || fail "version is not the one of pin.env"

contents="$(dpkg-deb --contents "$deb")"
echo "$contents"
# Exactly these files, so that nothing can overwrite a file of OpenThread's own installation
# (otbr-agent, ot-ctl, otbr-agent.service, otbr-agent.conf, /var/lib/thread).
files="$(awk '$1 !~ /^d/ { print $6 }' <<<"$contents" | grep -v "^./usr/share/doc/matter-rs-otbr/licenses/")"
expected="./usr/lib/systemd/system/matter-rs-otbr.service
./usr/sbin/matter-rs-otbr-agent
./usr/share/dbus-1/system.d/matter-rs-otbr.conf
./usr/share/doc/matter-rs-otbr/copyright
./usr/share/doc/matter-rs-otbr/sources"
[ "$(sort <<<"$files")" = "$expected" ] || fail "unexpected or missing files"
if awk '{ print $2 }' <<<"$contents" | grep -vqx "root/root"; then fail "a file is not owned by root"; fi

control_files="$(dpkg-deb --ctrl-tarfile "$deb" | tar -t)"
for script in postinst prerm postrm; do
    grep -qx "\./$script" <<<"$control_files" || fail "missing $script"
done
if grep -q "conffiles" <<<"$control_files"; then fail "the package must not declare conffiles"; fi

tree="$(mktemp -d)"
trap 'rm -rf "$tree"' EXIT
dpkg-deb --extract "$deb" "$tree"

agent="$tree/usr/sbin/matter-rs-otbr-agent"
desc="$(file -b "$agent")"
echo "$desc"
grep -q "ELF 64-bit" <<<"$desc" || fail "not an ELF 64-bit binary"
grep -q "$machine" <<<"$desc" || fail "binary is not $machine"
grep -qE "statically linked|static-pie linked" <<<"$desc" || fail "binary is not static"
has() { grep -qaF -- "$1" "$agent"; }
has /var/lib/matter-rs-otbr || fail "the agent does not use a state directory of its own"
if has /var/lib/thread; then fail "the agent uses the state directory of OpenThread's package"; fi
if has /build/; then fail "a path of the build is in the binary"; fi
# A path each of the REST interface, and a symbol of readline, tcplp and libnftnl.
for text in /node/dataset/active /api/actions rl_callback_handler_install tcp_sack_init nftnl_; do
    if has "$text"; then fail "the binary contains $text"; fi
done

# The licence texts: every one of every part, unchanged, both alone and in `copyright`, no others.
python3 - "$here/components.toml" "$tree/usr/share/doc/matter-rs-otbr" <<'PYTHON'
import hashlib
import sys
import tomllib
from pathlib import Path

config = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
doc = Path(sys.argv[2])
copyright_file = (doc / "copyright").read_text(encoding="utf-8")
expected = {}
for component in config["component"]:
    for text, sha256 in component["texts"].items():
        expected[f"licenses/{component['name']}/{Path(text).name}"] = (component, sha256)
found = {str(p.relative_to(doc)) for p in (doc / "licenses").rglob("*") if p.is_file()}
if found != set(expected):
    sys.exit(f"FAIL: licence files differ from the list: {sorted(found ^ set(expected))}")
for name, (component, sha256) in sorted(expected.items()):
    content = (doc / name).read_bytes()
    if hashlib.sha256(content).hexdigest() != sha256:
        sys.exit(f"FAIL: {name} is not the recorded text")
    if content.decode("utf-8").rstrip() not in copyright_file:
        sys.exit(f"FAIL: {name} is not in the file copyright")
    print(f"{name}: {component['license']}")
PYTHON

echo "OK: $deb"
