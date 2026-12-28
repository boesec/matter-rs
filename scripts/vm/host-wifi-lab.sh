#!/bin/sh
# A Wi-Fi lab on one machine, for testing the Wi-Fi setup of the host against a real network
# service: simulated radios (mac80211_hwsim), one of them the Wi-Fi interface of the host, the
# others access points in a network namespace of their own, each with a DHCP server.
#
# Run it as root in a virtual machine that is there for tests, never on a machine whose
# network matters: it loads a kernel module and the tests that use it change the Wi-Fi
# connections of the network service. Needs hostapd, dnsmasq (the binary), iw and iproute2.
#
#   host-wifi-lab.sh up [RADIOS]         load the radios (default 5): the first is the host's,
#                                        the others become access points 1 .. RADIOS-1
#   host-wifi-lab.sh station             print the name of the host's Wi-Fi interface
#   host-wifi-lab.sh ap N SSID SECURITY [PASSWORD] [hidden] [power=DBM]
#                                        put access point N on the air; SECURITY is open, wpa2,
#                                        wpa3, mixed (WPA2 and WPA3) or wep; DBM is the
#                                        transmit power, 0 to 20 (the host hears the access
#                                        point 50 dB weaker)
#   host-wifi-lab.sh ap-off N            take access point N off the air
#   host-wifi-lab.sh dhcp-off N          let access point N hand out no addresses
#   host-wifi-lab.sh dhcp-on N           and hand them out again
#   host-wifi-lab.sh down                stop everything and unload the radios
set -eu

NS=mrs-ap
RUN=/run/mrs-wifi-lab

die() {
    echo "host-wifi-lab: $*" >&2
    exit 1
}

[ "$(id -u)" = 0 ] || die "must run as root"

in_ns() {
    ip netns exec "$NS" "$@"
}

# The interface of access point N.
ap_interface() {
    sed -n "${1}p" "$RUN/aps" | grep . || die "there is no access point $1"
}

stop_pid() {
    if [ -f "$1" ]; then
        kill "$(cat "$1")" 2>/dev/null || true
        rm -f "$1"
    fi
}

start_dhcp() {
    n=$1
    interface=$(ap_interface "$n")
    stop_pid "$RUN/dnsmasq-$n.pid"
    in_ns dnsmasq --conf-file=/dev/null --port=0 --interface="$interface" --bind-interfaces \
        --except-interface=lo --dhcp-range="10.41.$n.10,10.41.$n.100,255.255.255.0,10m" \
        --dhcp-leasefile="$RUN/leases-$n" --pid-file="$RUN/dnsmasq-$n.pid"
}

case "${1:-}" in
up)
    radios=${2:-5}
    [ -d "$RUN" ] && die "the lab is up already; run 'down' first"
    before=$(ls /sys/class/ieee80211 2>/dev/null || true)
    [ -z "$before" ] || die "this machine has a Wi-Fi radio already: $before"
    modprobe mac80211_hwsim radios="$radios"
    mkdir -p "$RUN"
    ip netns add "$NS"
    in_ns ip link set lo up
    first=1
    : > "$RUN/aps"
    for phy in $(ls /sys/class/ieee80211 | sort -V); do
        interface=$(ls "/sys/class/ieee80211/$phy/device/net" | head -1)
        if [ "$first" = 1 ]; then
            first=0
            echo "$interface" > "$RUN/station"
            continue
        fi
        iw phy "$phy" set netns name "$NS"
        echo "$interface" >> "$RUN/aps"
    done
    n=0
    while read -r interface; do
        n=$((n + 1))
        in_ns ip addr add "10.41.$n.1/24" dev "$interface"
    done < "$RUN/aps"
    cat "$RUN/station"
    ;;
station)
    cat "$RUN/station"
    ;;
ap)
    n=${2:?access point number}
    ssid=${3:?ssid}
    security=${4:?security}
    shift 4
    password=
    hidden=0
    power=20
    for word in "$@"; do
        case "$word" in
        hidden) hidden=1 ;;
        power=*) power=${word#power=} ;;
        *) password=$word ;;
        esac
    done
    interface=$(ap_interface "$n")
    stop_pid "$RUN/hostapd-$n.pid"
    conf="$RUN/hostapd-$n.conf"
    {
        echo "interface=$interface"
        echo "driver=nl80211"
        echo "ctrl_interface=$RUN/hostapd-$n"
        echo "ssid=$ssid"
        echo "hw_mode=g"
        echo "channel=$((1 + (n - 1) % 3 * 5))"
        echo "ignore_broadcast_ssid=$hidden"
        case "$security" in
        open) ;;
        wep)
            echo "wep_default_key=0"
            echo "wep_key0=\"$password\""
            ;;
        wpa2)
            echo "wpa=2"
            echo "wpa_key_mgmt=WPA-PSK"
            echo "rsn_pairwise=CCMP"
            echo "wpa_passphrase=$password"
            ;;
        wpa3)
            echo "wpa=2"
            echo "wpa_key_mgmt=SAE"
            echo "rsn_pairwise=CCMP"
            echo "ieee80211w=2"
            echo "sae_password=$password"
            ;;
        mixed)
            echo "wpa=2"
            echo "wpa_key_mgmt=WPA-PSK SAE"
            echo "rsn_pairwise=CCMP"
            echo "ieee80211w=1"
            echo "wpa_passphrase=$password"
            ;;
        *) die "unknown security $security" ;;
        esac
    } > "$conf"
    chmod 600 "$conf"
    in_ns hostapd -B -P "$RUN/hostapd-$n.pid" "$conf" > "$RUN/hostapd-$n.log" 2>&1 ||
        die "hostapd did not start: $(tail -3 "$RUN/hostapd-$n.log")"
    in_ns iw dev "$interface" set txpower fixed "$((power * 100))"
    start_dhcp "$n"
    ;;
ap-off)
    n=${2:?access point number}
    stop_pid "$RUN/hostapd-$n.pid"
    stop_pid "$RUN/dnsmasq-$n.pid"
    ;;
dhcp-off)
    stop_pid "$RUN/dnsmasq-${2:?access point number}.pid"
    ;;
dhcp-on)
    start_dhcp "${2:?access point number}"
    ;;
down)
    if [ -d "$RUN" ]; then
        for pid in "$RUN"/*.pid; do
            [ -f "$pid" ] && stop_pid "$pid"
        done
    fi
    sleep 1
    ip netns del "$NS" 2>/dev/null || true
    sleep 1
    modprobe -r mac80211_hwsim 2>/dev/null || true
    rm -rf "$RUN"
    ;;
*)
    sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
    ;;
esac
