#!/usr/bin/env bash
# Builds the Matter device of the Thread scenario: an example application of connectedhomeip with
# OpenThread and its simulated radio inside the program, from the pinned sources (pin.env), in the
# pinned build image. Takes half an hour and more without a cache, so the workflow keeps the
# result by the hash of this directory. x86_64 only.
#
# Usage: tests/interop/thread-radio/chip-device/build.sh OUT_DIR
# Writes OUT_DIR/chip-all-clusters-app-amd64, the list of shared libraries it needs beside it
# and the commit it was built from.
#
# Environment:
#   CONTAINER_ENGINE   podman (default when installed) or docker
#   CHIP_DEVICE_WORK   directory that keeps the sources and the build (default
#                      target/chip-device; several GB)
#   CHIP_BUILD_CPUS    processors the build may use, as a limit of the container and as the
#                      number of build jobs (default: all, without a limit)
#   CHIP_BUILD_NAME    name of the build container (default matter-rs-chip-device-build)
set -euo pipefail

out="${1:?usage: build.sh OUT_DIR}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../../../.." && pwd)"
work="${CHIP_DEVICE_WORK:-$root/target/chip-device}"
engine="${CONTAINER_ENGINE:-$(command -v podman >/dev/null 2>&1 && echo podman || echo docker)}"
cpus="${CHIP_BUILD_CPUS:-}"
name="${CHIP_BUILD_NAME:-matter-rs-chip-device-build}"
mkdir -p "$out" "$work"
out="$(realpath "$out")"
work="$(realpath "$work")"

# shellcheck source=tests/interop/thread-radio/chip-device/pin.env
. "$here/pin.env"

# label=disable: on SELinux systems the directories are used as they are, not relabelled.
limit=()
[ -z "$cpus" ] || limit=(--cpus "$cpus")
"$engine" run --rm --name "$name" ${limit[@]+"${limit[@]}"} --security-opt label=disable \
    -v "$here:/build:ro" -v "$work:/work" -v "$out:/out" \
    -e CHIP_REPOSITORY="$CHIP_REPOSITORY" -e CHIP_COMMIT="$CHIP_COMMIT" \
    -e CHIP_TARGET="$CHIP_TARGET" -e CHIP_PROGRAM="$CHIP_PROGRAM" -e CHIP_BUILD_JOBS="$cpus" \
    "$CHIP_BUILD_IMAGE" bash /build/compile.sh /work /out
