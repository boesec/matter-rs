#!/usr/bin/env bash
# Installs the package matter-rs-otbr in a Debian container that runs systemd and D-Bus, and checks
# the install, the agent with OpenThread's simulated radio, upgrade, remove, reinstall and purge.
# The container has no network but its own, so no Thread or multicast traffic leaves it.
#
# Usage: packaging/otbr/test-install.sh DEB RCP [IMAGE]
#   RCP     the simulated radio build.sh wrote (ot-rcp-<arch>), of the machine's architecture
#   IMAGE   defaults to debian:stable
# Needs podman, which runs systemd in a container without further rights, and /dev/net/tun.
set -euo pipefail

deb="$(realpath "${1:?usage: test-install.sh DEB RCP [IMAGE]}")"
rcp="$(realpath "${2:?usage: test-install.sh DEB RCP [IMAGE]}")"
base="${3:-docker.io/library/debian:stable}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "== prepare: $base with systemd and D-Bus"
image="$(podman build -q --build-arg "BASE=$base" -f - "$here" <<'CONTAINERFILE'
ARG BASE
FROM ${BASE}
RUN apt-get update -qq \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        dbus iproute2 procps systemd systemd-sysv \
    && rm -rf /var/lib/apt/lists/*
CMD ["/sbin/init"]
CONTAINERFILE
)"

container="$(podman run -d --systemd=always --network=none --security-opt label=disable \
    --cap-add NET_ADMIN,NET_RAW --device /dev/net/tun \
    --sysctl net.ipv6.conf.all.disable_ipv6=0 --sysctl net.ipv6.conf.default.disable_ipv6=0 \
    --sysctl net.ipv6.conf.all.forwarding=1 \
    -v "$deb:/pkg/matter-rs-otbr.deb:ro" -v "$rcp:/opt/ot-rcp:ro" \
    -v "$here/test-install-inner.sh:/opt/test.sh:ro" "$image")"
trap 'podman rm -f -t 0 "$container" >/dev/null' EXIT

podman exec "$container" bash /opt/test.sh
