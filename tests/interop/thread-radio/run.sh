#!/usr/bin/env bash
# The Thread radio of the machine, end to end: the packages matter-rs and matter-rs-otbr as they
# are shipped, in a Debian container that runs systemd and D-Bus, with OpenThread's simulated
# radio as the stick and a simulated Thread node as the device. See README.md beside this file
# for what the scenario shows and what it does not.
#
# The container has no network but its own, so no Thread or multicast traffic leaves it, and
# nothing on the machine that runs it is changed: the interfaces, routes and kernel settings the
# scenario touches are those of the container.
#
# Usage: tests/interop/thread-radio/run.sh [--device DEVICE] MATTER_RS OTBR_DEB RCP FTD [IMAGE]
#   DEVICE     a Matter device with a simulated Thread radio (chip-device/build.sh): with it the
#              scenario also commissions that device over a Bluetooth without hardware and
#              switches it through the border router; MATTER_RS then needs the features `ble`
#              and `adapter-mqtt` too
#   MATTER_RS  a statically linked matter-rs with the Cargo feature `thread-radio`
#   OTBR_DEB   the package matter-rs-otbr (packaging/otbr/build.sh)
#   RCP        the simulated radio the same build wrote (ot-rcp-<arch>)
#   FTD        the simulated Thread node the same build wrote (ot-cli-ftd-<arch>)
#   IMAGE      defaults to debian:stable
# Needs podman, which runs systemd in a container without rights on the machine, and
# /dev/net/tun.
#
# Environment:
#   THREAD_RADIO_NAME  a name for the container and the images of this run; without it they
#                      have none and the images stay in the build cache of podman
#   THREAD_RADIO_KEEP  when not empty, the container is left as it is after a failure, to look
#                      into it (`podman exec -it <container> bash`); remove it afterwards
set -euo pipefail

usage="usage: run.sh [--device DEVICE] MATTER_RS OTBR_DEB RCP FTD [IMAGE]"
device=""
if [ "${1:-}" = --device ]; then
    device="$(realpath "${2:?$usage}")"
    shift 2
fi
binary="$(realpath "${1:?$usage}")"
deb="$(realpath "${2:?$usage}")"
rcp="$(realpath "${3:?$usage}")"
ftd="$(realpath "${4:?$usage}")"
base="${5:-docker.io/library/debian:stable}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../../.." && pwd)"

name="${THREAD_RADIO_NAME:-}"
tagged=()
named=()
if [ -n "$name" ]; then
    tagged=(-t "$name")
    named=(--name "$name")
fi

echo "== prepare: $base with systemd and D-Bus"
image="$(podman build -q ${tagged[@]+"${tagged[@]}"} --build-arg "BASE=$base" -f "$here/Containerfile" "$here")"
mounts=()
if [ -n "$device" ]; then
    echo "== prepare: the Bluetooth mock, a broker and what the device needs"
    # The mock in the version the harness beside this scenario pins.
    bluezoo="$(sed -n 's/^bluezoo==//p' "$here/../requirements.txt")"
    [ -n "$bluezoo" ] || { echo "requirements.txt pins no bluezoo" >&2; exit 1; }
    [ -z "$name" ] || tagged=(-t "$name-device")
    image="$(podman build -q ${tagged[@]+"${tagged[@]}"} --build-arg "BASE=$image" \
        --build-arg "BLUEZOO_VERSION=$bluezoo" -f "$here/Containerfile.device" "$here")"
    mounts=(-v "$device:/opt/chip-device:ro" -v "$here/device.sh:/opt/device.sh:ro")
fi

# Privileged inside its own user namespace only: the scenario makes a second network namespace
# for the local network, and the command that starts the agent writes kernel settings of the
# container's network namespace. The services under test are confined by their own units.
container="$(podman run -d --systemd=always --network=none --privileged \
    --security-opt label=disable --device /dev/net/tun \
    --sysctl net.ipv6.conf.all.disable_ipv6=0 --sysctl net.ipv6.conf.default.disable_ipv6=0 \
    ${named[@]+"${named[@]}"} ${mounts[@]+"${mounts[@]}"} \
    -v "$binary:/in/matter-rs:ro" -v "$deb:/in/matter-rs-otbr.deb:ro" \
    -v "$rcp:/opt/ot-rcp:ro" -v "$ftd:/opt/ot-cli-ftd:ro" \
    -v "$root/packaging:/src/packaging:ro" -v "$root/LICENSE:/src/LICENSE:ro" \
    -v "$root/README.md:/src/README.md:ro" \
    -v "$here/inner.sh:/opt/test.sh:ro" "$image")"
remove() { podman rm -f -t 0 "$container" >/dev/null; }
trap remove EXIT

if ! podman exec "$container" bash /opt/test.sh; then
    if [ -n "${THREAD_RADIO_KEEP:-}" ]; then
        trap - EXIT
        echo "the container $container is kept" >&2
    fi
    exit 1
fi
