#!/usr/bin/env bash
# Smoke test of a built container image: the binary runs, writes a starter configuration that it
# accepts, it contains the controller, Bluetooth, lent radios and the Thread radio support, and the service starts on the
# starter configuration as a bridge and, with `mode = "controller"`, as a controller, and stops
# cleanly on SIGTERM. With the starter configuration nothing listens on a TCP port; with
# `[management]` and `[bluetooth.proxy]` the management API listens and the way in for a lent
# radio opens. A Thread radio does not work in a container: without `[thread.radio]` nothing is
# said of one, with it the radio is reported as unusable and the service runs.
#
# Usage: packaging/container/smoke.sh IMAGE
set -euo pipefail

image="${1:?usage: smoke.sh IMAGE}"
name="matter-rs-smoke-$$"

cleanup() {
    docker rm -f -v "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# The local addresses of the TCP sockets that listen in the container's network namespace, as
# /proc/net prints them. The service's Matter and multicast DNS sockets are UDP.
tcp_listeners() {
    docker exec "$name" sh -c 'cat /proc/net/tcp /proc/net/tcp6' | awk '$4 == "0A" { print $2 }'
}

assert_no_tcp_listener() { # WHAT
    local listening
    listening="$(tcp_listeners)"
    if [ -n "$listening" ]; then
        echo "$1: something listens on TCP: $listening" >&2
        exit 1
    fi
}

echo "== matter-rs --version"
docker run --rm "$image" --version

echo "== matter-rs init and validate"
docker run --rm --entrypoint sh "$image" -c \
    'matter-rs init --output /tmp/c.toml && matter-rs validate /tmp/c.toml'

echo "== matter-rs features"
features="$(docker run --rm "$image" features)"
echo "$features"
for feature in role-bridge role-controller ble ble-proxy mgmt-api thread thread-radio self-update; do
    if ! grep -qx "$feature" <<<"$features"; then
        echo "the image has no feature $feature" >&2
        exit 1
    fi
done

echo "== matter-rs run, stopped with SIGTERM"
# The configuration is written inside the container, so that it belongs to the service user;
# the state goes to the image's state volume. The bridge network is enough to start the node.
docker run -d --name "$name" --entrypoint sh "$image" -c \
    'matter-rs init --output /tmp/c.toml >/dev/null && exec matter-rs run --config /tmp/c.toml'
for _ in $(seq 1 60); do
    if docker logs "$name" 2>&1 | grep -q "node is running"; then
        break
    fi
    sleep 1
done
docker logs "$name" 2>&1 | grep "node is running"
assert_no_tcp_listener "a bridge with the starter configuration"
docker stop --time 20 "$name" >/dev/null
code=$(docker inspect --format '{{.State.ExitCode}}' "$name")
docker logs "$name" 2>&1 | tail -n 5
if [ "$code" != "0" ]; then
    echo "matter-rs run exited with code $code after SIGTERM" >&2
    exit 1
fi
docker logs "$name" 2>&1 | grep -q "matter-rs stopped"

echo "== matter-rs run as a controller"
docker rm -f -v "$name" >/dev/null
# No request to the ledger from a test.
docker run -d --name "$name" --entrypoint sh "$image" -c \
    'matter-rs init --output /tmp/i.toml >/dev/null
    { echo "mode = \"controller\""; cat /tmp/i.toml
      printf "\n[controller.attestation.dcl]\nenabled = false\n"; } >/tmp/c.toml
    exec matter-rs run --config /tmp/c.toml'
for _ in $(seq 1 60); do
    if docker logs "$name" 2>&1 | grep -q "node is running"; then
        break
    fi
    sleep 1
done
docker logs "$name" 2>&1 | grep "node is running"
docker exec "$name" matter-rs nodes --config /tmp/c.toml status
assert_no_tcp_listener "a controller with the starter configuration"
if docker exec "$name" matter-rs thread --config /tmp/c.toml radio >/dev/null 2>&1; then
    echo "a controller without [thread] answered about a Thread radio" >&2
    exit 1
fi
docker stop --time 20 "$name" >/dev/null
code=$(docker inspect --format '{{.State.ExitCode}}' "$name")
if [ "$code" != "0" ]; then
    echo "matter-rs run exited with code $code after SIGTERM" >&2
    exit 1
fi

echo "== matter-rs run as a controller that accepts lent radios"
docker rm -f -v "$name" >/dev/null
docker run -d --name "$name" --entrypoint sh "$image" -c \
    'matter-rs init --output /tmp/i.toml >/dev/null
    { echo "mode = \"controller\""; cat /tmp/i.toml
      printf "\n[controller.attestation.dcl]\nenabled = false\n"
      printf "\n[management]\nenabled = true\nlisten = \"127.0.0.1:8080\"\n"
      printf "\n[bluetooth]\n[bluetooth.proxy]\n"
      printf "\n[thread]\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n"; } >/tmp/c.toml
    matter-rs validate /tmp/c.toml && exec matter-rs run --config /tmp/c.toml'
for _ in $(seq 1 60); do
    if docker logs "$name" 2>&1 | grep -q "node is running"; then
        break
    fi
    sleep 1
done
docker logs "$name" 2>&1 | grep "node is running"
# 127.0.0.1:8080: the check above can see a listener.
listening="$(tcp_listeners)"
if [ "$listening" != "0100007F:1F90" ]; then
    echo "the management API does not listen where configured: $listening" >&2
    exit 1
fi
# The answer holds the secret of the way in, so it is not printed.
way_in="$(docker exec "$name" matter-rs nodes --config /tmp/c.toml radio open)"
if ! grep -q "matter-ble-proxy --server ws://" <<<"$way_in"; then
    echo "radio open did not print how to start the lending machine" >&2
    exit 1
fi
# The configured Thread radio cannot be used here, and that stops nothing else.
radio="$(docker exec "$name" matter-rs thread --config /tmp/c.toml radio)"
if ! grep -q "(bus-unreachable)" <<<"$radio"; then
    echo "the Thread radio is not reported as unusable for want of a bus: $radio" >&2
    exit 1
fi
docker stop --time 20 "$name" >/dev/null
code=$(docker inspect --format '{{.State.ExitCode}}' "$name")
if [ "$code" != "0" ]; then
    echo "matter-rs run exited with code $code after SIGTERM" >&2
    exit 1
fi
echo "smoke test passed"
