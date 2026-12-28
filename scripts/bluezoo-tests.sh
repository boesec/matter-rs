#!/usr/bin/env bash
# Runs the tests of the engine that a normal test run ignores because they need a Bluetooth
# service: the node on the air through BlueZ's D-Bus interface, against `bluezoo`, the mock
# of BlueZ, with two virtual adapters on a private bus. The system bus is never named, so the
# Bluetooth of this machine is not touched, and no privilege is needed.
#
# Usage: scripts/bluezoo-tests.sh [--long] [FILTER...]
#   --long    runs the two tests that only take long instead (a commissioning window that
#             times out, three minutes; twenty wrong passcodes, seven minutes); they need no
#             Bluetooth service and run side by side
#   FILTER    test names, as for `cargo test`; without one, every test of the module
#             `on_the_bluetooth_service_of_linux`
#
# Needs dbus-daemon, dbus-send and bluezoo in the version tests/interop/requirements.txt pins
# (`pip install -r tests/interop/requirements.txt`); BLUEZOO names the executable when it is
# not on the path. CARGO_TEST replaces `cargo test --release`.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
read -r -a cargo_test <<<"${CARGO_TEST:-cargo test --release}"
engine=("${cargo_test[@]}" --manifest-path "$root/Cargo.toml" -p matter-rs-engine-rsmatter
    --all-features --lib --)

if [ "${1:-}" = "--long" ]; then
    exec "${engine[@]}" --ignored --exact \
        advertise_on_rsmatter::a_window_that_times_out_takes_the_node_off_the_air \
        advertise_on_rsmatter::between_two_nodes::wrong_passcodes_over_bluetooth_and_the_network_add_up
fi

bluezoo="${BLUEZOO:-$(command -v bluezoo || true)}"
[ -n "$bluezoo" ] || { echo "bluezoo not found: pip install -r tests/interop/requirements.txt" >&2; exit 2; }
for tool in dbus-daemon dbus-send; do
    command -v "$tool" >/dev/null || { echo "$tool not found" >&2; exit 2; }
done

directory="$(mktemp -d)"
bus=""
mock=""
cleanup() {
    status=$?
    if [ "$status" != 0 ] && [ -f "$directory/bluezoo.log" ]; then
        echo "--- the last lines of the mock ---" >&2
        tail -n 40 "$directory/bluezoo.log" >&2
    fi
    for process in $mock $bus; do
        kill "$process" 2>/dev/null || true
        wait "$process" 2>/dev/null || true
    done
    rm -rf "$directory"
}
trap cleanup EXIT

address="unix:path=$directory/bus"
dbus-daemon --session --address="$address" --nofork &
bus=$!
for _ in $(seq 100); do
    [ -S "$directory/bus" ] && break
    kill -0 "$bus" 2>/dev/null || { echo "the private bus ended" >&2; exit 1; }
    sleep 0.1
done
[ -S "$directory/bus" ] || { echo "the private bus did not appear" >&2; exit 1; }

# The mock serves on what it takes for the system bus: the variable makes that the private one.
DBUS_SYSTEM_BUS_ADDRESS="$address" "$bluezoo" --verbose --auto-enable --scan-interval=1 \
    --adapter=00:00:00:11:11:11 --adapter=00:00:00:22:22:22 >"$directory/bluezoo.log" 2>&1 &
mock=$!
served() {
    dbus-send --bus="$address" --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.NameHasOwner string:org.bluez 2>/dev/null | grep -q "boolean true"
}
for _ in $(seq 300); do
    if served; then break; fi
    kill -0 "$mock" 2>/dev/null || { echo "bluezoo ended" >&2; exit 1; }
    sleep 0.1
done
served || { echo "bluezoo did not appear on the private bus" >&2; exit 1; }

if [ "$#" = 0 ]; then
    set -- ::on_the_bluetooth_service_of_linux::
fi
# One after the other: the tests share the two adapters.
MATTER_RS_TEST_BLUEZ_BUS="$address" "${engine[@]}" --ignored --test-threads=1 "$@"
