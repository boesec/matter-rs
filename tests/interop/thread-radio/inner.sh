#!/usr/bin/env bash
# The part of run.sh that runs inside the container. Every wait is for the condition the step
# asserts, with a time limit; nothing waits for a fixed time.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

agent_unit=matter-rs-otbr.service
service_unit=matter-rs.service
agent=/usr/sbin/matter-rs-otbr-agent
config=/etc/matter-rs/config.toml
state=/var/lib/matter-rs
bus=io.openthread.BorderRouter.wpan0
object=/io/openthread/BorderRouter/wpan0
# Everything the command line of matter-rs says in this test, to look for keys in at the end.
said=/tmp/said
: >"$said"
# With a Matter device (run.sh --device) the steps of device.sh are part of the run.
device=no
[ ! -e /opt/chip-device ] || device=yes

step() { echo "== $*"; }
fail() {
    echo "FAIL: $*" >&2
    journalctl --no-pager -u "$agent_unit" -u "$service_unit" | tail -n 80 >&2
    exit 1
}
# Waits up to LIMIT seconds for a command to succeed.
wait_for() {
    local limit="$1" what="$2" i
    shift 2
    for ((i = 0; i < limit * 5; i++)); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.2
    done
    fail "timed out after $limit s waiting for: $what"
}

# The command line of matter-rs, as root. What it prints is kept.
cli() {
    local status=0
    matter-rs "$@" >/tmp/out 2>/tmp/err || status=$?
    cat /tmp/out /tmp/err >>"$said"
    cat /tmp/out
    return "$status"
}
thread() { cli thread --state-dir "$state" "$@"; }
# A member of the state of the radio as the service says it.
radio() { thread --json radio | jq -r "$1"; }
radio_is() { [ "$(radio "$1")" = "$2" ]; }
reason_is() { radio_is .reason "$1"; }
role_in() {
    local role
    role="$(radio .role)"
    [[ " $* " == *" $role "* ]]
}
has_neighbour() { [ "$(radio ".neighbours | length")" -ge 1 ]; }
controller_answers() { cli nodes --state-dir "$state" --json status | jq -e '.state == "running"' >/dev/null; }

# The agent as root sees it on the bus, beside what the service says.
dataset() { busctl get-property "$bus" "$object" io.openthread.BorderRouter ActiveDatasetTlvs; }
# The value of the first TLV of a kind in the dataset, as hexadecimal text.
tlv() {
    local kind="$1" bytes i=0 j out=""
    read -r -a bytes <<<"$(dataset | cut -d ' ' -f 3-)"
    while ((i + 1 < ${#bytes[@]})); do
        if ((bytes[i] == kind)); then
            for ((j = 0; j < bytes[i + 1]; j++)); do
                out+="$(printf '%02x' "${bytes[i + 2 + j]}")"
            done
            echo "$out"
            return 0
        fi
        i=$((i + 2 + bytes[i + 1]))
    done
    return 1
}
dataset_hex() {
    local byte out=""
    for byte in $(dataset | cut -d ' ' -f 3-); do out+="$(printf '%02x' "$byte")"; done
    echo "$out"
}
main_pid() { systemctl show -P MainPID "$1"; }
arguments_of() { tr '\0' ' ' <"/proc/$1/cmdline"; }

# The simulated Thread node: OpenThread's command line on a simulated radio. Its radio and the
# radio of the agent hear each other inside this container only.
node_in=/run/node.in
node_out=/run/node.out
node() {
    : >"$node_out"
    echo "$*" >&9
    wait_for 20 "the node to answer" grep -qE "^(Done|Error)" "$node_out"
    if grep -q "^Error" "$node_out"; then fail "the node says: $(tr '\n' ' ' <"$node_out")"; fi
    # Without the command as the node repeats it, its prompt and its "Done".
    tr -d '\r' <"$node_out" | grep -vxF -e "$*" -e "> $*" | grep -vE "^(Done$|> ?$)" || true
}
node_state_in() {
    local seen
    seen="$(node state | tail -n 1)"
    [[ " $* " == *" $seen "* ]]
}

if [ "$device" = yes ]; then
    # shellcheck source=tests/interop/thread-radio/device.sh
    . /opt/device.sh
fi

step "wait for the system"
wait_for 60 "the system bus" busctl status
[ -d /run/systemd/system ] || fail "systemd is not running"

step "the local network: a second machine behind a cable"
ip netns add lan
ip link add infra0 type veth peer name lan0 netns lan
ip link set infra0 up
nsenter --net=/run/netns/lan ip link set lo up
nsenter --net=/run/netns/lan ip link set lan0 up
# A machine of the local network learns the route into the Thread network from the border
# router's announcements, as a current Linux, Windows or macOS does.
nsenter --net=/run/netns/lan sysctl -qw net.ipv6.conf.lan0.accept_ra_rt_info_max_plen=64

step "install matter-rs: controller mode, a radio configured, the agent not installed"
# The package also carries the update helper. This scenario is given none and takes no
# updates: a stand-in that does nothing is in its place.
printf '#!/bin/sh\nexit 1\n' >/tmp/no-update-helper
/src/packaging/deb/build-deb.sh /in/matter-rs "$(dpkg --print-architecture)" 0.0.0 /tmp/deb \
    /tmp/no-update-helper >/dev/null
apt-get install -y -qq /tmp/deb/matter-rs_*.deb >/dev/null
matter-rs features | grep -qx thread-radio || fail "this matter-rs has no Thread radio"
sed -i '1i mode = "controller"' "$config"
sed -i 's/^level = "info".*/level = "debug"/' "$config"
{
    echo
    echo "[controller]"
    echo "[controller.attestation.dcl]"
    echo "enabled = false"
    echo
    echo "[thread]"
    echo "[thread.radio]"
    echo 'device = "/dev/ttyRCP0"'
    echo 'backbone = "infra0"'
} >>"$config"
if [ "$device" = yes ]; then
    device_configure
    device_machine
fi
matter-rs validate "$config" >/dev/null || fail "the configuration is refused"
# The file as it is after the service saved it: its own, and no other user's to read. The unit of
# the agent must read it all the same.
chown matter-rs:matter-rs "$config"
forwarding_before="$(cat /proc/sys/net/ipv6/conf/all/forwarding)"
systemctl start "$service_unit"
wait_for 60 "the controller" controller_answers
wait_for 30 "the radio to be named as not installed" reason_is agent-not-installed
radio_is .state down || fail "state: $(radio .state)"
radio_is .role null || fail "a role is invented: $(radio .role)"
thread radio | grep -q "cannot be used" || fail "the text does not say that the radio cannot be used"
cli nodes --state-dir "$state" status | grep -q "thread radio: cannot be used" \
    || fail "the state of the controller does not name the radio"
# (Without -q: a grep that ends at its first match would end journalctl before it has written
# everything, and that counts as a failure of the pipeline.)
journalctl --no-pager -u "$service_unit" | grep "Thread radio: .*(agent-not-installed)" >/dev/null \
    || fail "the log does not name the missing agent"

step "matter-rs runs as its own user without any capability"
service_pid="$(main_pid "$service_unit")"
[ "$(stat -c %U "/proc/$service_pid")" = matter-rs ] || fail "the service runs as $(stat -c %U "/proc/$service_pid")"
for set in CapInh CapPrm CapEff CapBnd CapAmb; do
    grep -q "^$set:[[:space:]]*0000000000000000$" "/proc/$service_pid/status" \
        || fail "the service has capabilities: $(grep "^$set" "/proc/$service_pid/status")"
done

step "install the agent: nothing enabled, nothing started, the radio named as stopped"
apt-get install -y -qq /in/matter-rs-otbr.deb >/dev/null
if systemctl is-active --quiet "$agent_unit"; then fail "the install started the agent"; fi
wait_for 30 "the radio to be named as stopped" reason_is agent-stopped
controller_answers || fail "the controller does not answer"

step "the agent is started and the stick is not plugged in"
systemctl start "$agent_unit"
wait_for 30 "the radio to be named as missing" reason_is radio-missing
radio_is .exit_status 66 || fail "exit status: $(radio .exit_status)"
controller_answers || fail "the controller does not answer"
# Forming is refused with the reason, and nothing is kept.
if thread form --yes >/dev/null; then fail "a network was formed without a radio"; fi
tail -n 5 "$said" | grep -q "the radio is missing" || fail "the refusal does not name the radio"

step "a radio that does not answer, as with a wrong speed of the serial line"
systemd-run --quiet --unit=silent-radio socat pty,raw,echo=0,link=/dev/ttySILENT "exec:sleep infinity"
wait_for 10 "the silent serial device" test -e /dev/ttySILENT
sed -i 's|^device = .*|device = "/dev/ttySILENT"|' "$config"
systemctl restart "$agent_unit"
# The agent of the pinned version ends with its general error when nothing answers while it
# starts, so the state names a failed agent and the text says what to check.
wait_for 120 "the failing agent to be named" reason_is agent-failed
radio .message | grep -q "thread.radio.baudrate" || fail "the state does not name the speed: $(radio .message)"
controller_answers || fail "the controller does not answer"
sed -i 's|^device = .*|device = "/dev/ttyRCP0"|' "$config"
systemctl stop silent-radio

step "the stick is plugged in: the agent runs with what the configuration says"
systemd-run --quiet --unit=sim-radio socat pty,raw,echo=0,link=/dev/ttyRCP0 "exec:/opt/ot-rcp 1"
wait_for 10 "the serial device of the simulated radio" test -e /dev/ttyRCP0
systemctl restart "$agent_unit"
wait_for 60 "the radio to run" radio_is .state running
radio_is .role disabled || fail "role: $(radio .role)"
radio_is .network null || fail "a network without one being formed: $(radio .network)"
radio .radio_version | grep -q SIMULATION || fail "radio: $(radio .radio_version)"
agent_pid="$(main_pid "$agent_unit")"
expected="$agent -I wpan0 -B infra0 spinel+hdlc+uart:///dev/ttyRCP0?uart-baudrate=460800 "
[ "$(arguments_of "$agent_pid")" = "$expected" ] || fail "arguments: $(arguments_of "$agent_pid")"
ip link show wpan0 >/dev/null || fail "no Thread interface"

step "the agent has only the capabilities of its unit and no web or REST interface"
# CAP_NET_BIND_SERVICE (10), CAP_NET_ADMIN (12), CAP_NET_RAW (13).
grep -q "^CapBnd:[[:space:]]*0000000000003400$" "/proc/$agent_pid/status" \
    || fail "the agent: $(grep "^CapBnd" "/proc/$agent_pid/status")"
grep -q "^CapEff:[[:space:]]*0000000000003400$" "/proc/$agent_pid/status" \
    || fail "the agent: $(grep "^CapEff" "/proc/$agent_pid/status")"
ss -Hlunp | grep -qF '"matter-rs-otbr-"' || fail "the agent's sockets are not found"
listening="$(ss -Hltnp | grep -F '"matter-rs-otbr-"' || true)"
[ -z "$listening" ] || fail "the agent listens on TCP: $listening"

step "the command of the unit switched IPv6 forwarding on"
[ "$forwarding_before" = 0 ] || fail "forwarding was on before the agent started"
[ "$(cat /proc/sys/net/ipv6/conf/all/forwarding)" = 1 ] || fail "forwarding is off"
[ "$(cat /proc/sys/net/ipv6/conf/infra0/accept_ra)" = 2 ] || fail "accept_ra of the backbone"

step "nothing is formed without a confirmation"
if thread form </dev/null >/dev/null; then fail "formed without a confirmation"; fi
tail -n 5 "$said" | grep -q "needs a confirmation" || fail "the refusal does not ask for a confirmation"
# On a terminal the command shows what is around and asks; the answer is no.
# (The command ends with an error then, which is what a no is.)
shown="$(echo n | script -qec "matter-rs thread --state-dir $state form --channel 15" /dev/null || true)"
echo "$shown" >>"$said"
grep -q "the radio hears no IEEE 802.15.4 network" <<<"$shown" || fail "the networks around are not shown: $shown"
grep -q "border router" <<<"$shown" || fail "the border routers around are not shown: $shown"
grep -q "Form a new Thread network" <<<"$shown" || fail "no question: $shown"
grep -q "no network was formed" <<<"$shown" || fail "a no is not a no: $shown"
radio_is .role disabled || fail "role after a refused forming: $(radio .role)"
# The agent answers the question for a dataset it does not have with an error.
if dataset >/dev/null 2>&1; then fail "the agent has a dataset"; fi
[ "$(thread --json list | jq '.networks | length')" = 0 ] || fail "a network is known"

step "a network is formed on request, kept and made the default"
thread form --yes --name house --channel 15 >/dev/null || fail "the network was not formed"
wait_for 60 "the role leader" role_in leader
radio_is .network.known_as house || fail "known as $(radio .network.known_as)"
radio_is .network.channel 15 || fail "channel $(radio .network.channel)"
[ "$(thread --json list | jq -r .default)" = house ] || fail "the default network is not the formed one"
[ "$(thread --json show house | jq .has_network_key)" = true ] || fail "the kept network has no key"
network="$(dataset)"
key="$(tlv 5)"
pskc="$(tlv 4)"
[ "${#key}" = 32 ] || fail "the dataset has no network key"
[ "$(stat -c '%a %U' /var/lib/matter-rs-otbr)" = "700 root" ] || fail "state directory of the agent"

step "a radio whose dataset is in use forms no second network"
if thread form --yes --name second >/dev/null; then fail "a second network was formed"; fi
tail -n 5 "$said" | grep -q "nothing was changed" || fail "the refusal does not say that nothing changed"
[ "$(dataset)" = "$network" ] || fail "the dataset changed"
[ "$(thread --json list | jq '.networks | length')" = 1 ] || fail "a second network is known"

step "a simulated Thread node joins with the dataset of that network"
mkfifo "$node_in"
exec 9<>"$node_in"
: >"$node_out"
/opt/ot-cli-ftd 2 <&9 >>"$node_out" 2>&1 &
node_pid=$!
trap 'kill "$node_pid" 2>/dev/null || true' EXIT
node "dataset set active $(dataset_hex)" >/dev/null
node routerselectionjitter 1 >/dev/null
node ifconfig up >/dev/null
node thread start >/dev/null
wait_for 120 "the node to attach" node_state_in child router
wait_for 60 "the radio to list a neighbour" has_neighbour
thread radio | grep -q "neighbours: [1-9]" || fail "the text does not list the neighbour"

step "the node is reached from this machine and from the local network, through the agent"
omr_prefix() { ip -6 route show dev wpan0 | awk '$1 ~ /^fd.*\/64$/ { print $1 }' | grep -v "$mesh_local" | head -n 1; }
mesh_local="$(node ipaddr mleid | tail -n 1 | cut -d : -f 1-4)"
has_omr_prefix() { [ -n "$(omr_prefix)" ]; }
wait_for 180 "the border router to announce a prefix for the Thread network" has_omr_prefix
node_address() {
    local prefix
    prefix="$(omr_prefix | cut -d / -f 1 | sed 's/::$//')"
    node ipaddr | grep -i "^$prefix:" | head -n 1
}
has_address() { [ -n "$(node_address)" ]; }
lan_reaches_node() { nsenter --net=/run/netns/lan ping -6 -c 1 -W 2 "$(node_address)"; }
wait_for 120 "the node to take an address of that prefix" has_address
address="$(node_address)"
wait_for 60 "an answer of the node to this machine" ping -6 -c 1 -W 2 "$address"
wait_for 120 "an answer of the node to the local network" nsenter --net=/run/netns/lan ping -6 -c 1 -W 2 "$address"

[ "$device" = no ] || device_joins

step "after a restart of both services the radio is on the same network"
systemctl restart "$agent_unit" "$service_unit"
wait_for 60 "the controller" controller_answers
wait_for 120 "the radio to be attached again" role_in leader router child
[ "$(dataset)" = "$network" ] || fail "another network after the restart"
radio_is .network.known_as house || fail "known as $(radio .network.known_as) after the restart"
[ "$(thread --json list | jq '.networks | length')" = 1 ] || fail "networks after the restart"
wait_for 240 "an answer of the node to the local network after the restart" lan_reaches_node
[ "$device" = no ] || device_after_restart

step "an agent that crashes is named, the controller goes on, and the agent comes back"
kill -SEGV "$(main_pid "$agent_unit")"
wait_for 30 "the crash to be named" reason_is agent-failed
controller_answers || fail "the controller does not answer"
[ "$(thread --json list | jq -r .default)" = house ] || fail "the known networks are gone"
wait_for 120 "the radio to be attached again" role_in leader router child
[ "$(dataset)" = "$network" ] || fail "another network after the crash"

step "the radio leaves only with a confirmation, and joins the known network again"
if thread leave </dev/null >/dev/null; then fail "left without a confirmation"; fi
[ "$(dataset)" = "$network" ] || fail "the dataset changed without a confirmation"
thread leave --yes >/dev/null || fail "the radio did not leave"
on_no_network() { radio_is .state running && radio_is .role disabled; }
wait_for 120 "the radio to be on no network" on_no_network
if dataset >/dev/null 2>&1; then fail "the agent still has a dataset"; fi
[ "$(thread --json list | jq -r .default)" = house ] || fail "the controller forgot the network"
thread join house >/dev/null || fail "the radio did not join"
wait_for 240 "the radio to be attached" role_in leader router child
[ "$(tlv 5)" = "$key" ] || fail "joined another network"
radio_is .network.known_as house || fail "known as $(radio .network.known_as) after the join"
wait_for 240 "the radio and the node to hear each other again" has_neighbour

[ "$device" = no ] || device_secrets

step "no key in a log, an answer, an argument or the environment of a process"
journalctl --sync
journalctl --no-pager -o cat >/tmp/log
[ "$(grep -c . /tmp/log)" -gt 100 ] || fail "there is hardly any log to look at"
grep -q "Thread network formed" /tmp/log || fail "the log of the service is not in what is searched"
cat "$said" >>/tmp/log
for pid in /proc/[0-9]*; do
    # The simulated node was given the dataset by this test, on its standard input.
    tr '\0' '\n' <"$pid/cmdline" >>/tmp/log 2>/dev/null || true
done
for unit in "$agent_unit" "$service_unit"; do
    tr '\0' '\n' <"/proc/$(main_pid "$unit")/environ" >>/tmp/log
done
spaced() { sed 's/../& /g; s/ $//' <<<"$1"; }
decimal() {
    local byte out=()
    for byte in $(spaced "$1"); do out+=("$((16#$byte))"); done
    echo "${out[*]}"
}
for secret in "$key" "$pskc"; do
    # As hexadecimal text with any or no separator, and as a list of numbers.
    pattern="$(spaced "$secret")"
    pattern="${pattern// /[^0-9a-f]{0,3\}}"
    grep -qiE "$pattern" <<<"key: $secret" || fail "the search for keys does not work"
    if grep -qiE "$pattern" /tmp/log; then fail "a key is in a log, an answer or an argument"; fi
    if grep -qF "$(decimal "$secret")" /tmp/log; then fail "a key is in a log as numbers"; fi
    if grep -qF "$(decimal "$secret" | sed 's/ /, /g')" /tmp/log; then fail "a key is in a log as a list"; fi
done

step "for the record: the memory of the service with the radio in use"
grep -E "^(VmRSS|VmHWM)" "/proc/$(main_pid "$service_unit")/status"

echo "OK: the Thread radio scenario passed"
