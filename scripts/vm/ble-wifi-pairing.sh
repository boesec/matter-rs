#!/usr/bin/env bash
# chip-tool pairs the installed service over Bluetooth and gives the machine its Wi-Fi:
# `pairing ble-wifi` against the real unit, the real network service (NetworkManager, or
# wpa_supplicant with SERVICE=wpa-supplicant) and the real polkit rule or bus policy
# of the package, with a simulated Wi-Fi (host-wifi-lab.sh) and a simulated Bluetooth
# (bluezoo, the mock of BlueZ, in place of the Bluetooth service on the system bus: the node
# is on its adapter hci0, chip-tool uses hci1 and hci2).
#
# Run it as root in a virtual machine that is there for tests, set up as README.md beside
# this script says, with the package matter-rs installed and never started. It changes the
# configuration and the state of the service, the networks of the network service and the
# Bluetooth service of the machine, and puts them back at the end.
#
#   ble-wifi-pairing.sh --lab [--before-reboot | --after-reboot] CHIP_TOOL...
#
#   --lab        says that this machine is a lab; without it nothing is done
#   --before-reboot, --after-reboot
#                what a reboot in the middle of a commissioning leaves, in two runs with a
#                reboot of the machine between them (see below)
#   CHIP_TOOL    the command that runs chip-tool, for example
#                `qemu-aarch64-static -L /opt/chip /opt/chip/root/chip-tool` for the arm64
#                build of the certification image on another architecture
#
# BLUEZOO names the mock when it is not on the path. A chip-tool that finds devices through
# Avahi (the one of the certification image does) needs avahi-daemon installed and not
# running: the script runs one beside the access point. KEEP=1 leaves the logs in /run/mrs-pairing.
#
# SERVICE=wpa-supplicant is for a machine whose Wi-Fi wpa_supplicant runs without
# NetworkManager: wpa_supplicant@INTERFACE.service with its D-Bus interface and the file
# /etc/wpa_supplicant/wpa_supplicant-INTERFACE.conf (update_config=1), and a DHCP client for
# the interface. The networks that file holds are somebody else's: the script checks that
# they are the same afterwards.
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
#
# With --before-reboot the script stops in the middle: chip-tool gives the node the right
# network but cannot find it there afterwards (no Avahi runs), so the machine stays on the
# Wi-Fi on trial. The script checks that, keeps the unit from starting by itself and ends
# without putting anything back. Reboot the machine then, at once and without a clean stop
# (`systemctl reboot --force`), and run the script with --after-reboot: nothing of the trial
# is left at the network service, the node believes in no network, advertises and offers
# the setup again, is in no fabric, and a pairing completes. That run puts the machine back.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
lab="$here/host-wifi-lab.sh"
run=/run/mrs-pairing
# What has to outlive the reboot of the two-run case.
kept=/var/tmp/mrs-pairing-reboot
service="${SERVICE:-network-manager}"
mark=matter-rs-wifi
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
phase=whole
case "${1:-}" in
--before-reboot)
    phase=before
    shift
    ;;
--after-reboot)
    phase=after
    shift
    ;;
esac
case "$service" in
network-manager) service_tools="nmcli pkcheck" ;;
wpa-supplicant) service_tools="wpa_cli busctl" ;;
*) fail "SERVICE is network-manager or wpa-supplicant" ;;
esac
[ "$#" -ge 1 ] || fail "name the command that runs chip-tool"
chip_tool=("$@")
[ "$(id -u)" = 0 ] || fail "must run as root"
bluezoo="${BLUEZOO:-$(command -v bluezoo || true)}"
[ -n "$bluezoo" ] || fail "bluezoo not found (BLUEZOO)"
# shellcheck disable=SC2086 # a list of names
for tool in $service_tools curl matter-rs systemctl ip python3; do
    command -v "$tool" >/dev/null || fail "$tool not found"
done
[ -f "$config" ] || fail "$config is missing: install the package first"
if systemctl is-active --quiet matter-rs; then fail "the service is running"; fi
if [ "$phase" = after ]; then
    [ -d "$kept" ] || fail "nothing is kept of a run with --before-reboot"
elif [ -e "$kept" ]; then
    fail "$kept is there: a run with --before-reboot waits for its --after-reboot"
elif [ -n "$(ls -A "$state" 2>/dev/null)" ]; then
    fail "$state is not empty: this is no fresh installation"
fi
if [ "$service" = network-manager ]; then
    if nmcli -t -f NAME connection show | grep -qx "$mark"; then
        fail "NetworkManager has a connection $mark already"
    fi
elif grep -qs "id_str=\"$mark" /etc/wpa_supplicant/*.conf; then
    fail "a file of wpa_supplicant has a network of the service already"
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
if [ "$phase" = after ]; then
    cp -p "$kept/config.toml.before" "$run/config.toml.before"
    bluetooth_was="$(cat "$kept/bluetooth")"
else
    cp -p "$config" "$run/config.toml.before"
fi
station=""
wpa_file=""

# The networks of the service that wpa_supplicant has in memory, by their numbers.
wpa_own() {
    local id
    for id in $(wpa_cli -i "$station" list_networks 2>/dev/null | awk -F'\t' 'NR > 1 { print $1 }'); do
        if [ "$(wpa_cli -i "$station" get_network "$id" id_str 2>/dev/null)" = "\"$mark\"" ]; then
            echo "$id"
        fi
    done
}
# The file of wpa_supplicant without the networks of the service: what is somebody else's.
wpa_foreign() { # FILE
    python3 - "$1" "$mark" <<'FOREIGN'
import re
import sys

text = open(sys.argv[1], encoding="utf-8").read()
mark = 'id_str="%s"' % sys.argv[2]
blocks = re.split(r"(?m)^(?=network=\{)", text)
kept = [block.strip() for block in blocks if mark not in block]
print("\n".join(kept))
FOREIGN
}

cleanup() {
    status=$?
    set +e
    say "putting the machine back"
    systemctl stop matter-rs
    [ -n "$mock" ] && kill "$mock" 2>/dev/null && wait "$mock" 2>/dev/null
    [ -n "$avahi" ] && kill "$avahi" 2>/dev/null && wait "$avahi" 2>/dev/null
    if [ "$service" = network-manager ]; then
        nmcli -t -f NAME connection show | grep -qx "$mark" && nmcli connection delete "$mark" >/dev/null
    elif [ -n "$wpa_file" ]; then
        systemctl stop "wpa_supplicant@$station.service"
        [ -f "$run/wpa.conf.before" ] && cp -p "$run/wpa.conf.before" "$wpa_file"
    fi
    "$lab" down
    cp -p "$run/config.toml.before" "$config"
    find "$state" -mindepth 1 -delete 2>/dev/null
    if [ -f "$kept/enabled" ]; then systemctl enable matter-rs >/dev/null 2>&1; fi
    rm -rf "$kept"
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
if [ "$service" = wpa-supplicant ]; then
    wpa_file="/etc/wpa_supplicant/wpa_supplicant-$station.conf"
    [ -f "$wpa_file" ] || fail "$wpa_file is missing"
    if [ "$phase" = after ]; then
        cp -p "$kept/wpa.conf.before" "$run/wpa.conf.before"
    else
        cp -p "$wpa_file" "$run/wpa.conf.before"
    fi
    systemctl restart "wpa_supplicant@$station.service"
    # Asked without letting the bus start a wpa_supplicant of its own to answer: that one
    # would have no interface and would keep the name.
    for _ in $(seq 100); do
        if busctl --system --auto-start=no call fi.w1.wpa_supplicant1 /fi/w1/wpa_supplicant1 \
            fi.w1.wpa_supplicant1 GetInterface s "$station" >/dev/null 2>&1; then break; fi
        sleep 0.2
    done
    busctl --system --auto-start=no call fi.w1.wpa_supplicant1 /fi/w1/wpa_supplicant1 \
        fi.w1.wpa_supplicant1 GetInterface s "$station" >/dev/null 2>&1 ||
        fail "wpa_supplicant does not have $station on the system bus"
fi
"$lab" ap 1 "$ssid" wpa2 "$password"
# The chip-tool of the certification image looks for devices through Avahi: one that sees
# the network of the access point and nothing else, unless the machine runs one already.
# Before the reboot there is none: the commissioner must not find the node on the Wi-Fi.
if [ "$phase" != before ] && command -v avahi-daemon >/dev/null &&
    ! systemctl is-active --quiet avahi-daemon; then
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
# network; a machine out of its box names none. After the reboot the configuration is the
# one the run before it wrote.
[ "$phase" = after ] || {
    cat "$run/config.toml.before"
    printf '\n[bluetooth]\nadapter = "hci0"\nadvertise = true\nhost_wifi = "auto"\n'
    printf '\n[management]\nenabled = true\nlisten = "127.0.0.1:18080"\n'
} >"$config.new"
[ "$phase" = after ] || python3 - "$config.new" "$station" <<'EDIT'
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
if [ "$phase" != after ]; then
    chgrp matter-rs "$config.new"
    chmod 0640 "$config.new"
    mv "$config.new" "$config"
fi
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
# Whether the network service has a network of the service.
service_connection() {
    if [ "$service" = network-manager ]; then
        nmcli -t -f NAME connection show | grep -qx "$mark"
    else
        [ -n "$(wpa_own)" ]
    fi
}
# Whether that network is kept on disk.
saved() {
    if [ "$service" = network-manager ]; then
        compgen -G "/etc/NetworkManager/system-connections/$mark*" >/dev/null
    else
        grep -q "id_str=\"$mark\"" "$wpa_file"
    fi
}
# What the network service keeps of others is what it kept before.
others_untouched() {
    [ "$service" = network-manager ] && return 0
    [ "$(stat -c '%a %U' "$wpa_file")" = "$(stat -c '%a %U' "$run/wpa.conf.before")" ] ||
        fail "the mode of $wpa_file changed: $(stat -c '%a %U' "$wpa_file")"
    [ "$(wpa_foreign "$wpa_file")" = "$(wpa_foreign "$run/wpa.conf.before")" ] ||
        fail "the networks of others in $wpa_file changed"
}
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
if [ "$service" = network-manager ]; then
    for right in wifi.scan settings.modify.system network-control; do
        pkcheck --action-id "org.freedesktop.NetworkManager.$right" \
            --process "$(systemctl show -p MainPID --value matter-rs)" >/dev/null 2>&1 ||
            fail "polkit does not give the service org.freedesktop.NetworkManager.$right"
    done
else
    runuser -u matter-rs -- busctl --system --auto-start=no call fi.w1.wpa_supplicant1 /fi/w1/wpa_supplicant1 \
        fi.w1.wpa_supplicant1 GetInterface s "$station" >/dev/null 2>&1 ||
        fail "the bus does not let the service user ask wpa_supplicant"
    if id -nG matter-rs | grep -qw netdev; then fail "the service user is in the group netdev"; fi
fi
[ "$(systemctl show -p User --value matter-rs)" = matter-rs ] || fail "the service does not run as matter-rs"
if service_connection || saved; then fail "the network service has a network of the service already"; fi
[ "$(fabrics)" = 0 ] || fail "the node is in a fabric"

if [ "$phase" = before ]; then
    say "a pairing that stops in the middle: the machine is on the Wi-Fi on trial"
    chip trial.log pairing ble-wifi "$node" "$ssid" "$password" "$passcode" "$discriminator" \
        --ble-controller 1 --timeout 300 &
    wait_for_state host_wifi trial 120
    service_connection || fail "the network service has no network of the service"
    if saved; then fail "a trial is kept on disk"; fi
    others_untouched
    # What the run after the reboot needs, where a reboot leaves it; and the unit does not
    # start by itself there, where the Bluetooth service would be the real one.
    mkdir -p "$kept"
    cp -p "$run/config.toml.before" "$kept/config.toml.before"
    [ -z "$wpa_file" ] || cp -p "$run/wpa.conf.before" "$kept/wpa.conf.before"
    echo "$bluetooth_was" >"$kept/bluetooth"
    if systemctl is-enabled --quiet matter-rs; then
        : >"$kept/enabled"
        systemctl disable matter-rs >/dev/null 2>&1
    fi
    sync
    trap - EXIT
    echo "ON TRIAL: reboot the machine now (systemctl reboot --force), then run --after-reboot"
    exit 0
fi

if [ "$phase" = whole ]; then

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

fi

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
service_connection || fail "the network service has no network of the service"
saved || fail "the network of the service is not saved"
others_untouched
if [ "$service" = network-manager ]; then
    [ "$(nmcli -g GENERAL.STATE connection show "$mark")" = activated ] || fail "the connection is not active"
    others="$(nmcli -t -f NAME connection show | grep -vx "$mark" || true)"
    echo "   connections beside the service's: ${others:-none}"
else
    wpa_cli -i "$station" status | grep -qx "wpa_state=COMPLETED" || fail "wpa_supplicant is not on the network"
    echo "   networks of others in the file of wpa_supplicant: $(wpa_foreign "$wpa_file" | grep -c '^network={' || true), unchanged; mode $(stat -c '%a %U' "$wpa_file")"
fi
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

echo "OK: chip-tool paired the service over Bluetooth and set up its Wi-Fi ($service, $phase)"
