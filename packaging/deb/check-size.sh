#!/usr/bin/env bash
# Fails when a shipped binary is larger than 30,000,000 bytes, or than the limit given.
#
# Usage: packaging/deb/check-size.sh [--limit BYTES] FILE...
#   A FILE ending in .deb is unpacked (needs dpkg-deb) and every ELF file in it is checked; a
#   package without one is an error. Any other FILE is checked as it is.
set -euo pipefail

limit=30000000
if [ "${1:-}" = --limit ]; then
    limit="${2:?usage: check-size.sh [--limit BYTES] FILE...}"
    case "$limit" in
        '' | *[!0-9]*) echo "FAIL: the limit is a number of bytes" >&2; exit 1 ;;
    esac
    shift 2
fi

fail() {
    if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error::$*"; fi
    echo "FAIL: $*" >&2
    exit 1
}

check() { # FILE NAME
    local size
    size="$(wc -c <"$1")"
    size="${size// /}"
    if [ "$size" -gt "$limit" ]; then
        fail "$2 is $size bytes, over the limit of $limit bytes for a shipped binary"
    fi
    echo "OK: $2 is $size bytes (limit $limit)"
}

[ "$#" -gt 0 ] || fail "usage: check-size.sh [--limit BYTES] FILE..."
unpacked=
trap 'rm -rf "$unpacked"' EXIT
for file in "$@"; do
    [ -f "$file" ] || fail "$file does not exist"
    case "$file" in
        *.deb)
            unpacked="$(mktemp -d)"
            dpkg-deb --extract "$file" "$unpacked"
            found=0
            while IFS= read -r -d '' inside; do
                if [ "$(head -c 4 "$inside" | od -An -tx1 | tr -d ' \n')" = 7f454c46 ]; then
                    check "$inside" "$(basename "$file"):${inside#"$unpacked"}"
                    found=$((found + 1))
                fi
            done < <(find "$unpacked" -type f -print0)
            [ "$found" -gt 0 ] || fail "no binary found in $file"
            rm -rf "$unpacked"
            ;;
        *) check "$file" "$file" ;;
    esac
done
