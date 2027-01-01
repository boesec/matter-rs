#!/usr/bin/env bash
# Builds the service as the release that follows this source: the same code with another
# version in it. The scenarios of the self-update need it, because a service tells its
# provider that it is updated only when it runs the version it was given, and the version of a
# build is the one of the workspace.
#
#   tests/interop/build-next-service.sh VERSION FEATURES OUT [TARGET_DIR]
#
# The source is copied to target/interop-next/source and the version is set in the copy; the
# program is written to OUT. FEATURES are the Cargo features on top of the default ones.
# TARGET_DIR is where Cargo builds (target/interop-next/build when it is not given). A target
# directory shared with the service itself saves the dependencies, but this build replaces the
# program in it: build the service afterwards.
set -euo pipefail

usage="usage: build-next-service.sh VERSION FEATURES OUT [TARGET_DIR]"
version="${1:?$usage}"
features="${2:?$usage}"
out="${3:?$usage}"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$root/target/interop-next"
source="$work/source"
target="${4:-$work/build}"
case "$target" in
/*) ;;
*) target="$PWD/$target" ;;
esac

rm -rf "$source"
mkdir -p "$source" "$(dirname "$out")"
(cd "$root" && git ls-files -z --cached --others --exclude-standard |
    while IFS= read -r -d '' file; do
        if [ -f "$file" ]; then printf '%s\0' "$file"; fi
    done | xargs -0 cp --parents --preserve=mode,timestamps --target-directory "$source")
sed -i '/^\[workspace\.package\]/,/^\[/ s/^version = ".*"/version = "'"$version"'"/' "$source/Cargo.toml"
grep -q "^version = \"$version\"" "$source/Cargo.toml" ||
    { echo "build-next-service.sh: the version of the copy was not set" >&2 && exit 1; }

# Without --locked: the lock file names the version of every crate of the workspace.
(cd "$source" && "${CARGO:-cargo}" build --release --package matter-rs --bin matter-rs \
    --features "$features" --target-dir "$target")
install -m 755 "$target/release/matter-rs" "$out"
"$out" --version
rm -rf "$source"
