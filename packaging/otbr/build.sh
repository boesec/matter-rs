#!/usr/bin/env bash
# Builds the package matter-rs-otbr: OpenThread's border router agent from the pinned sources
# (pin.env), cross-compiled in a container on x86_64. Runs the same way in CI and locally.
#
# Usage: packaging/otbr/build.sh DEB_ARCH OUT_DIR
#   DEB_ARCH  amd64 or arm64
# Writes OUT_DIR/matter-rs-otbr_<version>_<arch>.deb and, for the tests and not part of the package,
# OUT_DIR/ot-rcp-<arch>, OpenThread's simulated radio, and OUT_DIR/ot-cli-ftd-<arch>, OpenThread's
# command line node on such a radio.
#
# Environment:
#   CONTAINER_ENGINE   podman (default when installed) or docker
#   OTBR_SOURCES       directory that keeps the downloads (default target/otbr/sources)
#   OTBR_BASE_IMAGE    another Debian image for the build tools, to show that the binary does not
#                      depend on them
set -euo pipefail

arch="${1:?usage: build.sh DEB_ARCH OUT_DIR}"
out="${2:?usage: build.sh DEB_ARCH OUT_DIR}"
case "$arch" in
    amd64 | arm64) ;;
    *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
sources="${OTBR_SOURCES:-$root/target/otbr/sources}"
engine="${CONTAINER_ENGINE:-$(command -v podman >/dev/null 2>&1 && echo podman || echo docker)}"
mkdir -p "$out" "$sources"
out="$(realpath "$out")"
sources="$(realpath "$sources")"

build_args=()
[ -z "${OTBR_BASE_IMAGE:-}" ] || build_args=(--build-arg "BASE=$OTBR_BASE_IMAGE")
image="$("$engine" build -q ${build_args[@]+"${build_args[@]}"} -f "$here/Containerfile" "$here")"

# label=disable: on SELinux systems the directories are used as they are, not relabelled.
run=("$engine" run --rm --security-opt label=disable -v "$here:/packaging:ro")

"${run[@]}" -v "$sources:/sources" "$image" /packaging/fetch.sh /sources
# No network from here on: what is not pinned cannot get in.
# shellcheck disable=SC2016  # expanded in the container
"${run[@]}" --network=none -v "$sources:/sources:ro" -v "$out:/out" -e ARCH="$arch" "$image" \
    bash -euc '
        /packaging/compile.sh /sources "$ARCH" /tmp/compiled
        /packaging/pack.sh /tmp/compiled "$ARCH" /out
        install -m 0755 /tmp/compiled/ot-rcp "/out/ot-rcp-$ARCH"
        install -m 0755 /tmp/compiled/ot-cli-ftd "/out/ot-cli-ftd-$ARCH"
    '
