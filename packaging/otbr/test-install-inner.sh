#!/usr/bin/env bash
# The part of test-install.sh that runs inside the container.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

unit=matter-rs-otbr.service
agent=/usr/sbin/matter-rs-otbr-agent
state=/var/lib/matter-rs-otbr
# The unit as shipped starts the agent through matter-rs, which this test of the package alone
# does not have: it starts the agent with a drop-in instead. The unit as shipped, with matter-rs
# and its configuration, is tested with the service (tests/interop).
dropin=/etc/systemd/system/matter-rs-otbr.service.d
bus=io.openthread.BorderRouter.wpan0
object=/io/openthread/BorderRouter/wpan0
# Of the network this test forms, in no use anywhere.
key="00 11 22 33 44 55 66 77 88 99 aa bb cc dd ee ff"
pskc="f0 e1 d2 c3 b4 a5 96 87 78 69 5a 4b 3c 2d 1e 0f"

step() { echo "== $*"; }
fail() {
    echo "FAIL: $*" >&2
    journalctl --no-pager -u "$unit" | tail -n 60 >&2
    exit 1
}
# Waits up to 60 seconds for a command to succeed.
wait_for() {
    local what="$1" i
    shift
    for ((i = 0; i < 300; i++)); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.2
    done
    fail "timed out waiting for: $what"
}
property() { busctl get-property "$bus" "$object" io.openthread.BorderRouter "$1"; }
role() { property DeviceRole | tr -d '"' | cut -d ' ' -f 2; }
role_is() { [ "$(role)" = "$1" ]; }
dataset() { property ActiveDatasetTlvs; }
call() {
    local method="$1"
    shift
    busctl call --timeout=60 "$bus" "$object" io.openthread.BorderRouter "$method" "$@" >/dev/null
}
active() { systemctl is-active --quiet "$unit"; }
enabled() { [ "$(systemctl is-enabled "$unit" 2>/dev/null)" = enabled ]; }
no_enablement_link() { [ -z "$(find /etc/systemd/system -name "$unit")" ]; }
running() { pgrep -f "^$agent" >/dev/null; }
bytes() {
    # As D-Bus shows a byte array: its length, then the values as decimal numbers.
    local byte values=()
    for byte in $1; do values+=("$((16#$byte))"); done
    echo "${#values[@]} ${values[*]}"
}

step "wait for the system"
wait_for "the system bus" busctl status
[ -d /run/systemd/system ] || fail "systemd is not running"

step "files of an installed OpenThread border router, to be left alone"
mkdir -p /var/lib/thread /etc/dbus-1/system.d
for file in /usr/sbin/otbr-agent /usr/sbin/ot-ctl /etc/default/otbr-agent \
    /etc/dbus-1/system.d/otbr-agent.conf /usr/lib/systemd/system/otbr-agent.service \
    /var/lib/thread/0_0.data; do
    if [ "$file" = /etc/dbus-1/system.d/otbr-agent.conf ]; then
        echo "<busconfig></busconfig>" >"$file"
    else
        echo "of another package" >"$file"
    fi
done
others() {
    sha256sum /usr/sbin/otbr-agent /usr/sbin/ot-ctl /etc/default/otbr-agent \
        /etc/dbus-1/system.d/otbr-agent.conf /usr/lib/systemd/system/otbr-agent.service \
        /var/lib/thread/*
}
others_before="$(others)"

step "install: nothing enabled, nothing started"
interfaces_before="$(ip -o link | cut -d : -f 2)"
apt-get install -y -qq /pkg/matter-rs-otbr.deb
"$agent" --version
[ "$("$agent" --version)" = "$(dpkg-query -W -f='${Version}' matter-rs-otbr)" ] || fail "version"
# The command of the unit has to exist for the check; it is not run.
ln -s /bin/true /usr/bin/matter-rs
systemd-analyze verify "/usr/lib/systemd/system/$unit" || fail "unit does not verify"
rm /usr/bin/matter-rs
if enabled; then fail "the install enabled the unit"; fi
no_enablement_link || fail "enablement link after the install"
if active || running; then fail "the install started the agent"; fi
[ ! -e "$state" ] || fail "state after the install"
[ ! -e /etc/matter-rs-otbr ] || fail "configuration after the install"
[ "$(ip -o link | cut -d : -f 2)" = "$interfaces_before" ] || fail "the install made an interface"
[ -s /usr/share/doc/matter-rs-otbr/copyright ] || fail "no licence texts installed"

step "without matter-rs and its configuration the unit does not start the agent"
systemctl start "$unit"
if active || running; then fail "the agent runs without a configuration"; fi
mkdir -p /etc/matter-rs
printf '[thread.radio]\ndevice = "/dev/null"\n' >/etc/matter-rs/config.toml
systemctl start "$unit"
if active || running; then fail "the agent runs without matter-rs"; fi
rm -r /etc/matter-rs

step "start with the simulated radio"
# Stands for the LAN side.
ip link add infra0 type dummy
ip link set infra0 up
mkdir "$dropin"
{
    echo "[Unit]"
    echo "ConditionPathExists="
    echo "[Service]"
    echo "SupplementaryGroups="
    echo "ExecStart="
    echo "ExecStart=$agent -I wpan0 -B infra0 spinel+hdlc+forkpty:///opt/ot-rcp?forkpty-arg=1"
} >"$dropin/test.conf"
systemctl daemon-reload
systemctl start "$unit"
wait_for "the agent on D-Bus" property DeviceRole
active || fail "the unit is not active"
ip link show wpan0 >/dev/null || fail "no Thread interface"
property OtRcpVersion | grep -q "SIMULATION" || fail "radio: $(property OtRcpVersion)"
[ "$(stat -c '%a %U' "$state")" = "700 root" ] || fail "state directory: $(stat -c '%a %U' "$state")"

step "the agent forms and joins nothing by itself"
sleep 10
role_is disabled || fail "role is $(role)"
[ "$(dataset 2>/dev/null || true)" = "" ] || [ "$(dataset)" = "ay 0" ] || fail "there is a dataset"

step "no web and no REST interface"
# The process name is cut to 15 characters. The agent has UDP sockets, so it is found this way.
ss -Hlunp | grep -qF '"matter-rs-otbr-"' || fail "the agent's sockets are not found"
listening="$(ss -Hltnp | grep -F '"matter-rs-otbr-"' || true)"
[ -z "$listening" ] || fail "listens on TCP: $listening"

step "an ordinary user may not talk to the agent"
if runuser -u nobody -- busctl get-property "$bus" "$object" io.openthread.BorderRouter \
    DeviceRole 2>/dev/null; then
    fail "an ordinary user can read from the agent"
fi

step "the service user of matter-rs may drive the radio, and nothing more"
# Before the user exists the bus leaves its rule out; the package matter-rs makes the user and
# tells the bus to read its rules again.
useradd --system --no-create-home --shell /usr/sbin/nologin matter-rs
busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig
as_service() { runuser -u matter-rs -- busctl --timeout=60 "$@"; }
denied() {
    local said
    if said="$(as_service "$@" 2>&1)"; then fail "the service user is allowed: $*"; fi
    grep -qi "access denied\|AccessDenied" <<<"$said" || fail "not refused by the bus: $said"
}
seen="$(as_service get-property "$bus" "$object" io.openthread.BorderRouter DeviceRole)" \
    || fail "the service user cannot read the role"
[ "$seen" = 's "disabled"' ] || fail "the service user reads the role as $seen"
as_service call "$bus" "$object" io.openthread.BorderRouter Scan >/dev/null \
    || fail "the service user cannot scan"
denied call "$bus" "$object" io.openthread.BorderRouter JoinerStop
denied call "$bus" "$object" io.openthread.BorderRouter FactoryReset
denied call "$bus" "$object" io.openthread.BorderRouter Reset
denied call "$bus" "$object" org.freedesktop.DBus.Properties GetAll s io.openthread.BorderRouter
denied introspect "$bus" "$object"
role_is disabled || fail "role is $(role) after the refused calls"

step "a network formed on request"
# shellcheck disable=SC2046  # the bytes are separate arguments
call Attach ayqstayu $(bytes "$key") 4660 matter-rs-test 1234605616436508552 $(bytes "$pskc") \
    $((1 << 15))
wait_for "the role leader" role_is leader
network="$(dataset)"
grep -qF "$(bytes "$key" | cut -d ' ' -f 2-)" <<<"$network" || fail "not the network asked for"

step "the same network after a restart, from the agent's own state directory"
systemctl restart "$unit"
wait_for "the role leader" role_is leader
[ "$(dataset)" = "$network" ] || fail "another network after the restart"
[ -n "$(ls -A "$state")" ] || fail "nothing in $state"

step "upgrade restarts a running agent and keeps the network"
pid="$(systemctl show -P MainPID "$unit")"
dpkg -i /pkg/matter-rs-otbr.deb >/dev/null
[ "$(systemctl show -P MainPID "$unit")" != "$pid" ] || fail "the upgrade did not restart the agent"
wait_for "the role leader" role_is leader
[ "$(dataset)" = "$network" ] || fail "another network after the upgrade"
if enabled; then fail "the upgrade enabled the unit"; fi

step "an upgrade does not start a stopped agent"
systemctl stop "$unit"
if running; then fail "the agent still runs after the stop"; fi
dpkg -i /pkg/matter-rs-otbr.deb >/dev/null
if active || running; then fail "the upgrade started the agent"; fi

step "no key in the log or in the arguments"
systemctl start "$unit"
wait_for "the role leader" role_is leader
journalctl --sync
journalctl --no-pager -o cat >/tmp/log
[ "$(grep -c . /tmp/log)" -gt 50 ] || fail "there is hardly any log to look at"
tr -d '\0' <"/proc/$(systemctl show -P MainPID "$unit")/cmdline" >>/tmp/log
for secret in "$key" "$pskc"; do
    # As hex, with any or no separator, and as D-Bus prints it.
    pattern="${secret// /[^0-9a-f]{0,3\}}"
    grep -qiE "$pattern" <<<"key: ${secret// /}" || fail "the search for keys does not work"
    if grep -qiE "$pattern" /tmp/log; then fail "a key is in the log"; fi
    if grep -qF "$(bytes "$secret" | cut -d ' ' -f 2-)" /tmp/log; then fail "a key is in the log"; fi
done

step "remove stops the agent and keeps its state"
systemctl enable "$unit" 2>/dev/null
apt-get remove -y -qq matter-rs-otbr >/dev/null
if running; then fail "the agent still runs after the removal"; fi
[ ! -e "$agent" ] || fail "binary still there"
[ ! -e /usr/share/dbus-1/system.d/matter-rs-otbr.conf ] || fail "D-Bus policy still there"
if ip link show wpan0 >/dev/null 2>&1; then fail "the Thread interface is still there"; fi
[ -n "$(ls -A "$state")" ] || fail "state gone after the removal"

step "a reinstall finds the unit as it was and does not start it"
apt-get install -y -qq /pkg/matter-rs-otbr.deb
enabled || fail "the unit was enabled before the removal but is not now"
if active || running; then fail "the reinstall started the agent"; fi

step "the network is still there after the reinstall"
systemctl start "$unit"
wait_for "the role leader" role_is leader
[ "$(dataset)" = "$network" ] || fail "another network after the reinstall"

step "purge disables the unit and keeps the network"
apt-get purge -y -qq matter-rs-otbr >/dev/null
if running; then fail "the agent still runs after the purge"; fi
no_enablement_link || fail "enablement link after the purge"
[ -n "$(ls -A "$state")" ] || fail "state gone after the purge"
[ ! -e /usr/share/doc/matter-rs-otbr ] || fail "documentation still there"
[ -z "$(dpkg-query -W -f='${Status}' matter-rs-otbr 2>/dev/null || true)" ] || fail "still known"

step "purge of an already removed package leaves no enablement link"
apt-get install -y -qq /pkg/matter-rs-otbr.deb
if enabled; then fail "an install after a purge enabled the unit"; fi
systemctl enable "$unit" 2>/dev/null
apt-get remove -y -qq matter-rs-otbr >/dev/null
apt-get purge -y -qq matter-rs-otbr >/dev/null
no_enablement_link || fail "enablement link after remove and purge"

step "the other border router's files are untouched"
[ "$(others)" = "$others_before" ] || fail "a file of the other package changed"

echo "OK: install test passed"
