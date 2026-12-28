#!/usr/bin/env bash
# chip-tool pairs the installed service over Bluetooth and gives the machine its Wi-Fi:
# `pairing ble-wifi` against the real unit, the real NetworkManager and the real polkit rule
# of the package, with a simulated Wi-Fi (host-wifi-lab.sh) and a simulated Bluetooth
# (bluezoo, the mock of BlueZ, in place of the Bluetooth service on the system bus: the node
# is on its adapter hci0, chip-tool uses hci1 and hci2).
#
# Run it as root in a virtual machine that is there for tests, set up as README.md beside
# this script says, with the package matter-rs installed and never started. It changes the
# configuration and the state of the service, the connections of NetworkManager and the
# Bluetooth service of the machine, and puts them back at the end.
#
#   ble-wifi-pairing.sh --lab CHIP_TOOL...
#
#   --lab        says that this machine is a lab; without it nothing is done
#   CHIP_TOOL    the command that runs chip-tool, for example
#                `qemu-aarch64-static -L /opt/chip /opt/chip/root/chip-tool` for the arm64
#                build of the certification image on another architecture
#
# BLUEZOO names the mock when it is not on the path. A chip-tool that finds devices through
# Avahi (the one of the certification image does) needs avahi-daemon installed and not
# running: the script runs one beside the access point. KEEP=1 leaves the logs in /run/mrs-pairing.
#
# What it shows, in this order:
#   1. the unit starts on a machine whose interface has no network, and the node advertises
#      and offers to set up the Wi-Fi;
#   2. a pairing with a wrong Wi-Fi password fails, and afterwards NetworkManager has no
#      connection of the service, the node advertises again and, once the fail-safe of the
#      failed attempt has run out, is in no fabric;
#   3. a pairing with the right password completes: the machine is on the Wi-Fi, the
#      connection is saved, the node answers the commissioner over the Wi-Fi and no longer
#      advertises;
#   4. after a restart of the service the node is still commissioned and on the Wi-Fi.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
lab="$here/host-wifi-lab.sh"
run=/run/mrs-pairing
config=/etc/matter-rs/config.toml
state=/var/lib/matter-rs
namespace=mrs-ap
ssid="mrs-pairing-lab"
password="lab-password-1618"
wrong_password="lab-password-0000"
api="http://127.0.0.1:18080/api/v1"
node=0x4d5253

say() { echo "== $*"; }
fail() {
    echo "FAIL: $*" >&2
    exit 1
}

[ "${1:-}" = "--lab" ] || fail "this changes the network and Bluetooth setup of the machine; see the header"
shift
[ "$#" -ge 1 ] || fail "name the command that runs chip-tool"
chip_tool=("$@")
[ "$(id -u)" = 0 ] || fail "must run as root"
bluezoo="${BLUEZOO:-$(command -v bluezoo || true)}"
[ -n "$bluezoo" ] || fail "bluezoo not found (BLUEZOO)"
for tool in nmcli curl matter-rs pkcheck systemctl ip; do
    command -v "$tool" >/dev/null || fail "$tool not found"
done
[ -f "$config" ] || fail "$config is missing: install the package first"
if systemctl is-active --quiet matter-rs; then fail "the service is running"; fi
if [ -n "$(ls -A "$state" 2>/dev/null)" ]; then fail "$state is not empty: this is no fresh installation"; fi
if nmcli -t -f NAME connection show | grep -qx matter-rs-wifi; then
    fail "NetworkManager has a connection matter-rs-wifi already"
fi
# Every Wi-Fi radio of the machine must be a simulated one before and after the lab is up.
simulated_only() {
    local phy driver
    for phy in /sys/class/ieee80211/*; do
        [ -e "$phy" ] || continue
        driver="$(basename "$(readlink -f "$phy/device/driver")")"
        [ "$driver" = mac80211_hwsim ] || fail "$(basename "$phy") is a real Wi-Fi radio ($driver)"
    done
}
simulated_only

bluetooth_was=inactive
if systemctl is-active --quiet bluetooth; then bluetooth_was=active; fi
mock=""
avahi=""
mkdir -p "$run"
cp -p "$config" "$run/config.toml.before"

cleanup() {
    status=$?
    set +e
    say "putting the machine back"
    systemctl stop matter-rs
    [ -n "$mock" ] && kill "$mock" 2>/dev/null && wait "$mock" 2>/dev/null
    [ -n "$avahi" ] && kill "$avahi" 2>/dev/null && wait "$avahi" 2>/dev/null
    nmcli -t -f NAME connection show | grep -qx matter-rs-wifi && nmcli connection delete matter-rs-wifi >/dev/null
    "$lab" down
    cp -p "$run/config.toml.before" "$config"
    find "$state" -mindepth 1 -delete 2>/dev/null
    [ "$bluetooth_was" = active ] && systemctl start bluetooth
    if [ "$status" != 0 ]; then
        echo "--- the service's last lines ---" >&2
        journalctl -u matter-rs -n 40 --no-pager -o cat 2>/dev/null | cut -c1-240 >&2
    fi
    [ "${KEEP:-0}" = 1 ] || rm -rf "$run"
    exit "$status"
}
trap cleanup EXIT

say "a Wi-Fi with one access point, and a Bluetooth service with three adapters"
"$lab" up 2
simulated_only
station="$("$lab" station)"
"$lab" ap 1 "$ssid" wpa2 "$password"
# The chip-tool of the certification image looks for devices through Avahi: one that sees
# the network of the access point and nothing else, unless the machine runs one already.
if command -v avahi-daemon >/dev/null && ! systemctl is-active --quiet avahi-daemon; then
    ip netns exec "$namespace" avahi-daemon --no-chroot >"$run/avahi.log" 2>&1 &
    avahi=$!
fi
[ "$bluetooth_was" = active ] && systemctl stop bluetooth
"$bluezoo" --auto-enable --scan-interval=1 \
    --adapter=00:00:00:11:11:11 --adapter=00:00:00:22:22:22 --adapter=00:00:00:33:33:33 \
    >"$run/bluezoo.log" 2>&1 &
mock=$!
bluez_served() {
    dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.NameHasOwner string:org.bluez 2>/dev/null | grep -q "boolean true"
}
for _ in $(seq 300); do
    if bluez_served; then break; fi
    kill -0 "$mock" 2>/dev/null || fail "bluezoo ended: $(tail -n 5 "$run/bluezoo.log")"
    sleep 0.1
done
bluez_served || fail "bluezoo did not appear on the system bus"

say "the configuration: the node lives on $station, advertises and sets up the Wi-Fi"
# The interface is named because this machine is reached over another one, which is a
# network; a machine out of its box names none.
{
    cat "$run/config.toml.before"
    printf '\n[bluetooth]\nadapter = "hci0"\nadvertise = true\nhost_wifi = "auto"\n'
    printf '\n[management]\nenabled = true\nlisten = "127.0.0.1:18080"\n'
} >"$config.new"
python3 - "$config.new" "$station" <<'EDIT'
import re
import sys

path, station = sys.argv[1], sys.argv[2]
text = open(path, encoding="utf-8").read()
if re.search(r"(?m)^\[network\]$", text):
    text = re.sub(r"(?m)^\[network\]$", f'[network]\ninterface = "{station}"', text, count=1)
else:
    text += f'\n[network]\ninterface = "{station}"\n'
open(path, "w", encoding="utf-8").write(text)
EDIT
chgrp matter-rs "$config.new"
chmod 0640 "$config.new"
mv "$config.new" "$config"
matter-rs validate "$config" >"$run/validate.log" || fail "the configuration: $(cat "$run/validate.log")"
# The codes are read where nobody sees them, and go to chip-tool only.
passcode="$(sed -n 's/^passcode *= *\([0-9]*\).*/\1/p' "$config" | head -n 1)"
discriminator="$(sed -n 's/^discriminator *= *\([0-9]*\).*/\1/p' "$config" | head -n 1)"
[ -n "$passcode" ] && [ -n "$discriminator" ] || fail "the configuration names no passcode or discriminator"

# One key of `bluetooth_pairing` in the status of the service.
pairing_state() { # KEY
    curl -fsS --max-time 5 "$api/status" 2>/dev/null |
        python3 -c 'import json,sys; print(json.load(sys.stdin).get("bluetooth_pairing", {}).get(sys.argv[1]))' "$1" 2>/dev/null
}
# How many fabrics the node is in, the one of a commissioning under way included.
fabrics() {
    curl -fsS --max-time 5 "$api/status" 2>/dev/null |
        python3 -c 'import json,sys; print(json.load(sys.stdin)["node"]["fabric_count"])' 2>/dev/null
}
wait_for_state() { # KEY VALUE SECONDS
    local _
    for _ in $(seq "$3"); do
        [ "$(pairing_state "$1")" = "$2" ] && return 0
        sleep 1
    done
    fail "$1 is $(pairing_state "$1"), not $2, after $3 s"
}
service_connection() { nmcli -t -f NAME connection show | grep -qx matter-rs-wifi; }
chip() { # LOG ARGUMENT...
    local log="$1"
    shift
    ip netns exec "$namespace" "${chip_tool[@]}" "$@" --storage-directory "$run/chip" >"$run/$log" 2>&1
}

say "1. the unit starts without a network, and the node advertises"
mkdir -p "$run/chip"
started=$(date +%s%N)
systemctl start matter-rs
wait_for_state advertising advertising 60
echo "   on the air $((($(date +%s%N) - started) / 1000000)) ms after the start of the unit"
wait_for_state host_wifi offered 10
[ "$(pairing_state host_wifi_fault)" = None ] || fail "the Wi-Fi cannot be set up: $(pairing_state host_wifi_fault)"
for right in wifi.scan settings.modify.system network-control; do
    pkcheck --action-id "org.freedesktop.NetworkManager.$right" \
        --process "$(systemctl show -p MainPID --value matter-rs)" >/dev/null 2>&1 ||
        fail "polkit does not give the service org.freedesktop.NetworkManager.$right"
done
[ "$(systemctl show -p User --value matter-rs)" = matter-rs ] || fail "the service does not run as matter-rs"

say "2. a wrong Wi-Fi password: the pairing fails and nothing is left behind"
if chip wrong.log pairing ble-wifi "$node" "$ssid" "$wrong_password" "$passcode" "$discriminator" \
    --ble-controller 1 --timeout 120; then
    fail "chip-tool paired the node with a wrong Wi-Fi password"
fi
for _ in $(seq 180); do
    service_connection || break
    sleep 1
done
if service_connection; then fail "the connection of the failed pairing is still there"; fi
wait_for_state host_wifi offered 30
wait_for_state advertising advertising 200
echo "   the node said: $(pairing_state host_wifi_fault)"
# The commissioner went away without taking its fail-safe back, and the node keeps what was
# begun until that has run out: a commissioner that comes earlier is told that the node is
# busy. So the next attempt waits until the node is in no fabric again.
waited=$(date +%s)
for _ in $(seq 300); do
    [ "$(fabrics)" = 0 ] && break
    sleep 1
done
[ "$(fabrics)" = 0 ] || fail "the failed pairing is not taken back: the node is still in a fabric"
echo "   the node took the failed pairing back $(($(date +%s) - waited)) s after it advertised again"

say "3. the right password: the machine joins the Wi-Fi and the node is commissioned"
# With an adapter of its own: the mock does not connect an adapter to the same node twice.
chip right.log pairing ble-wifi "$node" "$ssid" "$password" "$passcode" "$discriminator" \
    --ble-controller 2 --timeout 180 ||
    fail "chip-tool did not pair the node: $(grep -a -i "error\|fail" "$run/right.log" | tail -n 5 | cut -c1-200)"
grep -a -q "Device commissioning completed with success" "$run/right.log" ||
    fail "chip-tool did not say that the commissioning completed"
wait_for_state host_wifi joined 30
# Commissioned, its window closed: the node has no reason to advertise any more.
wait_for_state advertising idle 30
service_connection || fail "NetworkManager has no connection matter-rs-wifi"
[ "$(nmcli -g GENERAL.STATE connection show matter-rs-wifi)" = activated ] || fail "the connection is not active"
compgen -G "/etc/NetworkManager/system-connections/matter-rs-wifi*" >/dev/null ||
    fail "the connection is not saved"
others="$(nmcli -t -f NAME connection show | grep -vx matter-rs-wifi || true)"
echo "   connections beside the service's: ${others:-none}"
chip read.log basicinformation read vendor-id "$node" 0 || fail "the node does not answer over the Wi-Fi"
grep -a -q "VendorID: 65521" "$run/read.log" || fail "the node did not say its vendor id"

say "4. after a restart the node is commissioned and on the Wi-Fi"
systemctl restart matter-rs
wait_for_state host_wifi joined 60
chip again.log basicinformation read vendor-id "$node" 0 || fail "the node does not answer after the restart"

say "the service never logged the network or its password"
journal="$(journalctl -u matter-rs --since "@$((started / 1000000000))" --no-pager -o cat)"
for secret in "$password" "$wrong_password" "$passcode"; do
    if grep -qF -- "$secret" <<<"$journal"; then fail "the log of the service contains a secret"; fi
done
if grep -F -- "$ssid" <<<"$journal" | grep -qv " DEBUG \| TRACE "; then
    fail "the log of the service names the network above the debug level"
fi

echo "OK: chip-tool paired the service over Bluetooth and set up its Wi-Fi"
