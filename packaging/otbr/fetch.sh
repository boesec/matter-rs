#!/usr/bin/env bash
# Fetches the pinned sources and the pinned compiler into a directory. Runs in the build container
# (build.sh), the only step of the build that uses the network.
#
# Usage: fetch.sh DIR
# Files are checked against pin.env, also those of an earlier run; git checks the commits itself,
# because a commit's name is its hash.
set -euo pipefail

dir="${1:?usage: fetch.sh DIR}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=packaging/otbr/pin.env
. "$here/pin.env"

mkdir -p "$dir"

fetch() {
    local file="$dir/$1" url="$2" sha256="$3"
    if ! sha256sum --check --status <<<"$sha256  $file" 2>/dev/null; then
        curl -fsSL --retry 5 --retry-all-errors -o "$file.part" "$url"
        sha256sum --check --quiet <<<"$sha256  $file.part"
        mv "$file.part" "$file"
    fi
    echo "$sha256  $1"
}

fetch zig.whl "$ZIG_URL" "$ZIG_SHA256"
fetch dbus.tar.xz "$DBUS_URL" "$DBUS_SHA256"
fetch protobuf.tar.gz "$PROTOBUF_URL" "$PROTOBUF_SHA256"
fetch protoc.zip "$PROTOC_URL" "$PROTOC_SHA256"

# One commit without history. Only the submodules that are linked: cJSON and cpp-httplib belong to
# the REST interface, which is not built, and are not even fetched.
source="$dir/ot-br-posix-$OTBR_COMMIT"
if [ ! -e "$source/.complete" ]; then
    rm -rf "$source"
    git init -q "$source"
    git -C "$source" fetch -q --depth 1 "$OTBR_REPOSITORY" "$OTBR_COMMIT"
    git -C "$source" -c advice.detachedHead=false checkout -q FETCH_HEAD
    git -C "$source" remote add origin "$OTBR_REPOSITORY"
    git -C "$source" submodule -q update --init --depth 1 third_party/openthread/repo
    git -C "$source/third_party/openthread/repo" submodule -q update --init --depth 1 \
        third_party/mbedtls/repo
    git -C "$source/third_party/openthread/repo/third_party/mbedtls/repo" submodule -q update \
        --init --depth 1
    touch "$source/.complete"
fi
[ "$(git -C "$source" rev-parse HEAD)" = "$OTBR_COMMIT" ]
[ "$(git -C "$source" show -s --format=%ct HEAD)" = "$OTBR_COMMIT_TIME" ] || {
    echo "OTBR_COMMIT_TIME in pin.env is not the time of the commit" >&2
    exit 1
}
git -C "$source" submodule status --recursive
