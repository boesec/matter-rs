#!/usr/bin/env bash
# Checks that a program of a package is a static ELF file of the package's architecture: 64-bit
# for amd64 and arm64, 32-bit ARM with the hard-float calling convention for armhf.
#
# Usage: packaging/deb/check-elf.sh FILE DEB_ARCH NAME
#   NAME  what the file is, for the messages
# Needs file.
set -euo pipefail

path="${1:?usage: check-elf.sh FILE DEB_ARCH NAME}"
arch="${2:?}"
name="${3:?}"

fail() { echo "FAIL: $*" >&2; exit 1; }

case "$arch" in
    amd64) bits=64 machine=", x86-64," ;;
    arm64) bits=64 machine=", ARM aarch64," ;;
    armhf) bits=32 machine=", ARM, EABI5 " ;;
    *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac

desc="$(file -b "$path")"
echo "$desc"
grep -q "^ELF $bits-bit LSB " <<<"$desc" || fail "$name is not an ELF $bits-bit file"
grep -qF "$machine" <<<"$desc" || fail "$name is not built for $arch"
grep -qE "statically linked|static-pie linked" <<<"$desc" || fail "$name is not static"

# `file` does not tell the calling convention. It is in the flags of the ELF header, which
# begin at byte 36 of a 32-bit file: 0x400 (here 0x04 of the second byte) is hard float.
if [ "$arch" = armhf ]; then
    flags="$(od -An -tu1 -j37 -N1 "$path" | tr -d ' \n')"
    (((flags & 4) != 0)) || fail "$name does not use the hard-float ABI"
fi
