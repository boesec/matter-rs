# The steps of inner.sh with a Matter device on the Thread network: an example application of
# connectedhomeip with OpenThread and its simulated radio inside the program
# (chip-device/build.sh), commissioned over a Bluetooth without hardware and switched over MQTT.
# Sourced by inner.sh when run.sh was given the device; it uses the helpers of inner.sh.
# shellcheck shell=bash
# shellcheck disable=SC2154  # state and config are set by inner.sh

device_program=/opt/chip-device
device_unit=matter-device.service
device_directory=/var/lib/matter-device
device_log=/var/log/matter-device.log
bluetooth_unit=bluetooth-mock.service
# The two adapters of the Bluetooth mock: the device advertises on the first, the service uses
# the second. An adapter of the mock does not see what it advertises itself.
device_adapter=0
service_adapter=hci1
# The simulated radio of the agent is node 1, the Thread node of inner.sh is node 2.
device_radio=3
# The instance of the service on the broker, the name of the node there and the endpoint of the
# device that is an on/off light.
instance=matter
device_topic=lamp
device_endpoint=1
# The discriminator and the passcode connectedhomeip's examples have unless told otherwise. They
# are public; the pairing code is read from what the device prints.
device_discriminator=3840
device_passcode=20202021
# A Thread network no border router is on: the dataset of the chip-tool guide of connectedhomeip
# (docs/development_controllers/chip-tool/chip_tool_guide.md), on another channel and with
# another key than any network here. Its keys are public.
absent_network=elsewhere
absent_dataset=0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8

nodes() { cli nodes --state-dir "$state" --json "$@"; }
device_fail() {
    echo "--- the device" >&2
    tail -n 60 "$device_log" >&2 || true
    echo "--- the Bluetooth mock" >&2
    journalctl --no-pager -u "$bluetooth_unit" | tail -n 30 >&2
    fail "$@"
}
# Waits like wait_for, and shows the device when the time is over.
device_wait_for() {
    local limit="$1" what="$2" i
    shift 2
    for ((i = 0; i < limit * 5; i++)); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.2
    done
    device_fail "timed out after $limit s waiting for: $what"
}

# What the broker holds of an item of the device, and what the device itself logs.
item() { mosquitto_sub -h 127.0.0.1 -t "$instance/status/nodes/$device_topic/$1" -C 1 -W 2 | jq -c .val; }
item_is() { [ "$(item "$1")" = "$2" ]; }
item_is_connected() { [ "$(mosquitto_sub -h 127.0.0.1 -t "$instance/connected" -C 1 -W 2)" = 2 ]; }
set_item() { mosquitto_pub -h 127.0.0.1 -t "$instance/set/nodes/$device_topic/$1" -m "$2"; }
# The lines the device logged since the mark was taken.
device_mark() { wc -l <"$device_log"; }
# (Without -q: a grep that ends at its first match would end the tail before it has written
# everything, and that counts as a failure of the pipeline.)
device_logged_since() { tail -n "+$(($1 + 1))" "$device_log" | grep -aE "$2" >/dev/null; }
node_state_is() { [ "$(nodes list | jq -r --argjson node "$1" '.nodes[] | select(.node == $node) | .state')" = "$2" ]; }
# Whether the device with this radio address is on the Thread network of the radio: the radio
# hears it as a neighbour of that network (its child, or a router like itself once the device
# became one), or it is a child of the Thread node of inner.sh, which is a router of that
# network. A device chooses its parent among the routers it hears.
is_neighbour_of_radio() {
    radio ".neighbours[] | select(.extended_address == \"$1\") | .extended_address" | grep -qx "$1"
}
is_child_of_node() { node child table | grep -q "| $1 |"; }
is_on_network_of_radio() { is_neighbour_of_radio "$1" || is_child_of_node "$1"; }
# The address the device took from the prefix the border router announces for the Thread
# network, as the device logs its addresses: without the zeros left out.
device_address() {
    local prefix
    prefix="$(omr_prefix | cut -d / -f 1 | sed 's/::$//')"
    grep -ao "$prefix:[0-9a-f:]*/64 valid preferred" "$device_log" | tail -n 1 | cut -d / -f 1
}
device_has_address() { [ -n "$(device_address)" ]; }
bluetooth_gone() { [ "$(nodes status | jq -r .bluetooth.reason)" = service-unreachable ]; }
bluetooth_available() { [ "$(nodes status | jq -r .bluetooth.available)" = true ]; }

# Before the service starts: what the configuration needs for the device.
device_configure() {
    {
        echo
        echo "[controller.attestation]"
        # The device attests with the test credentials of the Matter SDK.
        echo 'accept = ["unknown-root", "certificate-expired", "test-declaration-signer", "unknown-declaration-signer"]'
        echo
        echo "[bluetooth]"
        echo "adapter = \"$service_adapter\""
        echo
        echo "[adapters.home]"
        echo 'kind = "mqtt"'
        echo 'url = "mqtt://127.0.0.1:1883"'
        echo "name = \"$instance\""
    } >>"$config"
}

# What the machine has beside the service: a Bluetooth service and a broker.
#
# The Bluetooth service is the mock, on the system bus under the name of the real one. It runs
# as the user of the service: the bus library the mock is built on lets only the mock's own
# user and an administrator write a property of it on a system bus, and the service switches its
# adapter on that way. The real Bluetooth service asks no such thing. So that user owns the
# name here and calls back into the device that registered with it; everybody may call it, as
# on a Debian with the real one.
device_machine() {
    cat >/etc/dbus-1/system.d/bluetooth-mock.conf <<'POLICY'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy user="matter-rs">
    <allow own="org.bluez"/>
    <allow send_interface="org.bluez.GattCharacteristic1"/>
    <allow send_interface="org.bluez.GattDescriptor1"/>
    <allow send_interface="org.bluez.LEAdvertisement1"/>
    <allow send_interface="org.freedesktop.DBus.ObjectManager"/>
    <allow send_interface="org.freedesktop.DBus.Properties"/>
  </policy>
  <policy context="default">
    <allow send_destination="org.bluez"/>
  </policy>
</busconfig>
POLICY
    busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig >/dev/null
    bluetooth_start
    # The broker of the machine: the package of the distribution, for this machine alone.
    wait_for 60 "the broker" mosquitto_pub -h 127.0.0.1 -t "$instance/probe" -n
}

bluetooth_start() {
    systemd-run --quiet --unit="$bluetooth_unit" --uid=matter-rs /opt/bluezoo/bin/bluezoo --verbose \
        --auto-enable --scan-interval=1 --adapter=00:00:00:11:11:11 --adapter=00:00:00:22:22:22
    wait_for 30 "the Bluetooth mock on the system bus" busctl status org.bluez
}

# A device as it comes out of its box: nothing kept from an earlier start. The mock keeps what
# it knew of a device it was connected to and mixes it with what the device registers next, so
# with a device before this one the Bluetooth service starts again as well, which the service
# follows without a restart of its own.
device_start() {
    if systemctl is-active --quiet "$device_unit"; then
        systemctl stop "$device_unit" "$bluetooth_unit"
        device_wait_for 60 "the service to see that Bluetooth is gone" bluetooth_gone
        bluetooth_start
        device_wait_for 60 "Bluetooth to be available to the service again" bluetooth_available
    fi
    rm -rf "$device_directory" /tmp/chip_*
    mkdir -p "$device_directory"
    : >"$device_log"
    systemd-run --quiet --unit="$device_unit" --working-directory="$device_directory" \
        -p StandardOutput="append:$device_log" -p StandardError="append:$device_log" \
        "$device_program" --thread-node-id "$device_radio" --ble-controller "$device_adapter" \
        --discriminator "$device_discriminator" --passcode "$device_passcode" \
        --KVS "$device_directory/kvs"
    device_wait_for 60 "the device to print its pairing code" \
        grep -aq "Manual pairing code: \[[0-9]*\]" "$device_log"
    device_code="$(grep -ao -m 1 "Manual pairing code: \[[0-9]*\]" "$device_log" | tr -dc 0-9)"
    [ -n "$device_code" ] || device_fail "the device printed no pairing code"
    device_wait_for 60 "the device to advertise over Bluetooth" \
        grep -aq "BLE advertisement started successfully" "$device_log"
}

# Commissions the device over Bluetooth; the answer is in /tmp/commissioned, the exit status is
# that of the command.
device_commission() {
    nodes commission --over bluetooth "$@" <<<"$device_code" >/tmp/commissioned
}

# After the Thread node of inner.sh joined: the device is given a network without a border
# router and is not reached; then it joins the network of the radio, is commissioned and switched.
device_joins() {
    local node reported address failure

    step "the service has a Bluetooth adapter and the broker"
    device_wait_for 60 "Bluetooth to be available to the service" bluetooth_available
    device_wait_for 60 "the service on the broker" item_is_connected

    step "a Thread network without a border router: the failure names the network and the reason"
    thread import --name "$absent_network" <<<"$absent_dataset" >/dev/null || fail "the other network was not imported"
    [ "$(thread --json list | jq -r .default)" = house ] || fail "the default network changed"
    device_start
    # The device takes any dataset: with one of a network that is not there it is alone on a
    # network of its own, where the border router of this machine is not.
    if device_commission --thread-network "$absent_network"; then
        device_fail "a device was commissioned onto a network without a border router"
    fi
    failure="$(jq -c '.error | [.code, .step, .thread_network, .hint, .border_routers_seen]' /tmp/commissioned)"
    [ "$failure" = "[\"commissioning_failed\",\"finding-operational\",\"$absent_network\",\"no-border-router\",1]" ] \
        || device_fail "the failure: $(cat /tmp/commissioned)"
    jq -r .error.message /tmp/commissioned | grep -q "joined the Thread network \"$absent_network\"" \
        || device_fail "the text does not name the network: $(cat /tmp/commissioned)"
    [ "$(nodes list | jq '.nodes | length')" = 0 ] || device_fail "a node is left after the failure"
    thread forget "$absent_network" >/dev/null || fail "the other network was not forgotten"

    step "the device is commissioned over Bluetooth onto the network the radio formed"
    device_start
    device_commission --label "$device_topic" || device_fail "the commissioning: $(cat /tmp/commissioned)"
    node="$(jq -r .node /tmp/commissioned)"
    [[ "$node" =~ ^[0-9]+$ ]] || device_fail "no node: $(cat /tmp/commissioned)"
    device_node="$node"
    for reported in connecting-bluetooth configuring-network joining-network; do
        jq -e --arg step "$reported" '.steps | index($step)' /tmp/commissioned >/dev/null \
            || device_fail "the step $reported was not reported: $(cat /tmp/commissioned)"
    done

    step "the device is on the Thread network of the radio, and no other border router is around"
    # The address of the device's simulated radio, as its OpenThread logs it.
    address="$(sed -n 's/.*RadioExtAddress: \([0-9a-f]\{16\}\).*/\1/p' "$device_directory/thread.log" | tail -n 1)"
    [ -n "$address" ] || device_fail "the device does not say the address of its radio"
    device_wait_for 120 "the radio or the Thread node to list the device" is_on_network_of_radio "$address"
    if is_neighbour_of_radio "$address"; then echo "the device is a neighbour of the radio"; fi
    if is_child_of_node "$address"; then echo "the device is a child of the Thread node"; fi
    grep -aq "Device Role: CHILD" "$device_log" || device_fail "the device does not say that it attached"
    device_wait_for 60 "the device to register with the border router" \
        grep -aq "SRP update succeeded" "$device_log"
    [ "$(thread --json routers | jq '.border_routers | length')" = 1 ] \
        || device_fail "border routers: $(thread --json routers)"
    [ "$(thread --json routers | jq -r '.border_routers[0].extended_pan_id')" = "$(tlv 2)" ] \
        || device_fail "the border router is on another network: $(thread --json routers)"
    [ "$(thread --json routers | jq -r '.border_routers[0].known_as')" = house ] \
        || device_fail "the border router is not on the network the radio formed: $(thread --json routers)"

    step "the device is reached through the Thread interface, also from the local network"
    # The device has no network but its Thread radio: its only stack is OpenThread.
    device_wait_for 120 "the node to be subscribed" node_state_is "$node" subscribed
    device_wait_for 60 "the device to take an address of the border router's prefix" device_has_address
    address="$(device_address)"
    ip -6 route get "$address" | grep -q "dev wpan0" || device_fail "the way to $address: $(ip -6 route get "$address")"
    device_wait_for 60 "an answer of the device to this machine" ping -6 -c 1 -W 2 "$address"
    device_wait_for 120 "an answer of the device to the local network" \
        nsenter --net=/run/netns/lan ping -6 -c 1 -W 2 "$address"
    device_wait_for 60 "the device on the broker" item_is reachable true
    device_wait_for 60 "the state of the light on the broker" item_is "$device_endpoint/on_off" false

    device_switches "after the commissioning"
}

# Switches the light on and off again over the broker; the device says that it switched and the
# broker follows what the device reports.
device_switches() {
    local mark
    step "the device is switched through the border router, $1"
    mark="$(device_mark)"
    set_item "$device_endpoint/on_off" true
    device_wait_for 60 "the light to be on" item_is "$device_endpoint/on_off" true
    device_wait_for 20 "the device to log that it switched on" \
        device_logged_since "$mark" "Toggle ep$device_endpoint on/off from state 0 to 1"
    mark="$(device_mark)"
    set_item "$device_endpoint/on_off" false
    device_wait_for 60 "the light to be off" item_is "$device_endpoint/on_off" false
    device_wait_for 20 "the device to log that it switched off" \
        device_logged_since "$mark" "Toggle ep$device_endpoint on/off from state 1 to 0"
}

# After both services started again: the device is found and switched again, without a new
# commissioning.
device_after_restart() {
    step "after the restart the device is found again on the Thread network"
    device_wait_for 60 "the service on the broker" item_is_connected
    device_wait_for 240 "the node to be subscribed again" node_state_is "$device_node" subscribed
    device_wait_for 60 "the device on the broker" item_is reachable true
    systemctl is-active --quiet "$device_unit" || device_fail "the device does not run"
    device_switches "after the restart"
}

# Before inner.sh looks for the keys of the radio's network: what the device added to the
# secrets of this run is in no line of the service's log and in nothing its command line said.
device_secrets() {
    local secret
    step "the pairing code of the device and the key of the other network are in no log or answer"
    journalctl --sync
    journalctl --no-pager -o cat -u "$service_unit" >/tmp/device-log
    grep -q "commissioning succeeded" /tmp/device-log || fail "the log of the service is not in what is searched"
    cat "$said" >>/tmp/device-log
    # The pairing code, the dataset of the other network and the network key in it.
    for secret in "$device_code" "$absent_dataset" "${absent_dataset:90:32}"; do
        if grep -qiF "$secret" /tmp/device-log; then fail "a secret of the device is in a log or an answer"; fi
    done
}
