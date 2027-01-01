#!/usr/bin/env bash
# Installs the amd64 .deb in a Debian container and checks what the binary contains, that the
# service starts as a bridge and as a controller, that the installed configuration opens no TCP
# port while a configured management API and lent radios work, that the support for a Thread
# radio stays idle without `[thread.radio]` (no agent, no further unit or package, nothing asked
# of the system), that polkit gives the service user the three rights in NetworkManager the rule
# of the package names and nobody anything else, that the system bus lets the service user make
# the calls to wpa_supplicant the policy of the package names and no others, and nobody else
# any, that the package leaves the settings of BlueZ alone while `matter-rs bluetooth` makes them
# and takes them back, that a devices file `matter-rs mqtt import-z2m` creates as root can be read
# by the service user and not by others, that the update helper is installed and switched off
# (no unit enabled, nothing created for it, no right given to it or to the service), that an
# upgrade from a package with the unit below /lib keeps the unit, and the install, upgrade,
# remove and purge behaviour.
# Runs the same way in CI and locally, from a checkout: it takes a device list from the tests.
#
# Usage: packaging/deb/test-install.sh DEB [IMAGE]
#   IMAGE defaults to debian:stable. The container engine is podman, or docker when there is no
#   podman; set CONTAINER_ENGINE to force one.
set -euo pipefail

deb="$(realpath "${1:?usage: test-install.sh DEB [IMAGE]}")"
image="${2:-debian:stable}"
devices="$(dirname "$(realpath "${BASH_SOURCE[0]}")")/../../crates/adapter-mqtt/tests/fixtures/z2m/devices.json"
devices="$(realpath -e "$devices")"
engine="${CONTAINER_ENGINE:-$(command -v podman >/dev/null 2>&1 && echo podman || echo docker)}"

"$engine" run --rm -i -v "$deb:/pkg/matter-rs.deb:ro" -v "$devices:/pkg/devices.json:ro" \
    "$image" bash -s <<'INNER'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo "== $*"; }
# Works without a running systemd: it reads the links below /etc/systemd/system.
enabled() { [ "$(systemctl is-enabled matter-rs.service 2>/dev/null)" = enabled ]; }
no_enablement_link() { [ -z "$(find /etc/systemd/system -name matter-rs.service)" ]; }

step "prepare: systemd (for systemd-analyze and systemctl) in the container"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends systemd >/dev/null
# The configuration of BlueZ as an administrator may have it; the package has no business there.
bluez_conf=/etc/bluetooth/main.conf
install -d /etc/bluetooth
printf '[General]\n#ReverseServiceDiscovery = true\n\n[LE]\nConnectionSupervisionTimeout = 100\n' >"$bluez_conf"
chmod 0640 "$bluez_conf"
bluez_state() { stat -c '%n %i %a %u %g %Y' /etc/bluetooth/*; sha256sum "$bluez_conf"; }
bluez_before="$(bluez_state)"
bluez_untouched() { # AFTER-WHAT
    [ "$bluez_before" = "$(bluez_state)" ] || fail "the settings of BlueZ changed: $1"
}

step "install"
apt-get install -y -qq /pkg/matter-rs.deb
bluez_untouched install
matter-rs --version
getent passwd matter-rs >/dev/null || fail "user matter-rs missing"
getent group matter-rs >/dev/null || fail "group matter-rs missing"
cfg=/etc/matter-rs/config.toml
[ -f "$cfg" ] || fail "$cfg missing"
[ "$(stat -c '%a %U %G' "$cfg")" = "640 root matter-rs" ] || fail "config mode/owner: $(stat -c '%a %U %G' "$cfg")"
[ "$(stat -c '%a %U %G' /etc/matter-rs)" = "750 root matter-rs" ] || fail "config dir mode/owner"
matter-rs validate "$cfg" || fail "generated configuration does not validate"
enabled || fail "unit is not enabled"
systemd-analyze verify /usr/lib/systemd/system/matter-rs.service || fail "unit does not verify"
if systemctl is-active --quiet matter-rs 2>/dev/null; then fail "unit must not be started"; fi
dpkg-query -W -f='${Conffiles}' matter-rs | grep -q . && fail "package has conffiles"

step "the package contains the controller, Bluetooth and lent radios"
features="$(matter-rs features)"
echo "$features"
for feature in role-bridge role-controller ble host-wifi ble-proxy mgmt-api adapter-mqtt mqtt-tls \
    thread thread-radio self-update; do
    grep -qx "$feature" <<<"$features" || fail "the binary has no feature $feature"
done

step "the update helper is installed and switched off"
helper=/usr/lib/matter-rs/matter-rs-update
[ "$(stat -c '%a %U %G' "$helper")" = "755 root root" ] || fail "the update helper: $(stat -c '%a %U %G' "$helper")"
[ "$(command -v matter-rs-update)" = /usr/sbin/matter-rs-update ] || fail "matter-rs-update is not on the path of root"
matter-rs-update --version | tee /tmp/helper-version
grep -qx "matter-rs-update $(matter-rs --version | cut -d' ' -f2)" /tmp/helper-version ||
    fail "the update helper is not the program of this release"
for unit in matter-rs-update.path matter-rs-update.service; do
    systemd-analyze verify "/usr/lib/systemd/system/$unit" || fail "$unit does not verify"
done
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = disabled ] ||
    fail "the unit that starts the update helper is not disabled after the installation"
case "$(systemctl is-enabled matter-rs-update.service 2>/dev/null)" in
    static) ;;
    *) fail "the unit of the update helper can be enabled" ;;
esac
# Nothing was made for it: its directory comes with its first run, the directory of the images
# with the service, and neither with the package.
[ ! -e /var/lib/matter-rs-update ] || fail "the installation made the directory of the update helper"
[ ! -e /var/lib/matter-rs/self-update ] || fail "the installation made the directory of the update images"
# No right for it anywhere: no program of the package has a bit that gives root's rights, and
# there are no rules for sudo.
special="$(dpkg -L matter-rs | while read -r path; do [ -f "$path" ] && find "$path" -perm /7000; done)"
[ -z "$special" ] || fail "files with a setuid, setgid or sticky bit: $special"
[ -z "$(find /etc/sudoers /etc/sudoers.d -newer /pkg/matter-rs.deb 2>/dev/null)" ] || fail "the package changed the rules of sudo"
# Nobody but root switches updates on, and on a machine that systemd does not run (this
# container) it says why it cannot.
if runuser -u nobody -- matter-rs-update enable >/tmp/enable.log 2>&1; then fail "nobody switched updates on"; fi
grep -q "this needs root" /tmp/enable.log || { cat /tmp/enable.log >&2; fail "no reason for nobody"; }
[ ! -e /var/lib/matter-rs-update ] || fail "the update helper wrote something for nobody"
if matter-rs-update enable >/tmp/enable.log 2>&1; then fail "updates were switched on without systemd"; fi
grep -q "this installation takes no updates" /tmp/enable.log || { cat /tmp/enable.log >&2; fail "no reason from enable"; }
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = disabled ] ||
    fail "a refused 'enable' enabled the unit"
[ "$(stat -c '%a %U' /var/lib/matter-rs-update)" = "711 root" ] || fail "the mode of the helper's directory"
[ "$(stat -c '%a %U' /var/lib/matter-rs-update/status.json)" = "644 root" ] || fail "the mode of the status file"
runuser -u matter-rs -- cat /var/lib/matter-rs-update/status.json >/tmp/helper-status.json ||
    fail "the service user cannot read the status of the update helper"
grep -q '"ready":false' /tmp/helper-status.json || fail "the update helper says it is ready"
grep -q '"enabled":false' /tmp/helper-status.json || fail "the update helper says it is switched on"
grep -q '"test_build":false' /tmp/helper-status.json || fail "the update helper is a program for tests"
grep -q '"offers":"/var/lib/matter-rs/self-update"' /tmp/helper-status.json ||
    fail "the update helper does not say where it takes images from"
rm -rf /var/lib/matter-rs-update

step "matter-rs bluetooth makes the settings of BlueZ when it is run, and takes them back"
cp -p "$bluez_conf" /tmp/main.conf
matter-rs bluetooth show | grep -c "(not in place)" | grep -qx 2 || fail "settings are in place before the setup"
matter-rs bluetooth setup --dry-run >/dev/null || fail "the dry run failed"
if matter-rs bluetooth setup </dev/null >/dev/null 2>&1; then fail "changed without a yes"; fi
if runuser -u nobody -- matter-rs bluetooth setup --yes >/dev/null 2>&1; then fail "changed by nobody"; fi
bluez_untouched "without a yes of root"
# No systemd runs in the container, which the command has to say.
said="$(matter-rs bluetooth setup --yes)" || fail "the setup failed"
grep -q "left to do: restart" <<<"$said" || fail "the setup does not say what is left to do: $said"
matter-rs bluetooth show | grep -c "(in place, set by" | grep -qx 2 || fail "the settings are not in place"
matter-rs bluetooth undo --yes >/dev/null || fail "the undo failed"
cmp /tmp/main.conf "$bluez_conf" || fail "the undo did not give the file back"
[ "$(stat -c '%a %U %G' "$bluez_conf")" = "640 root root" ] || fail "the undo changed mode or owner"
[ "$(ls /etc/bluetooth)" = main.conf ] || fail "left over: $(ls /etc/bluetooth)"
bluez_before="$(bluez_state)"

step "the Thread radio support adds no package, unit or policy, and no agent"
depends="$(dpkg-query -W -f='${Depends}|${Recommends}|${Pre-Depends}' matter-rs)"
[ "$depends" = "procps|ca-certificates|" ] || fail "the package requires more than before: $depends"
if dpkg-query -W -f='${db:Status-Status}' matter-rs-otbr 2>/dev/null | grep -qx installed; then
    fail "installing matter-rs installed the agent's package"
fi
units="$(dpkg -L matter-rs | grep -E '\.(service|socket|timer|path)$' | sort | tr '\n' ' ')"
[ "$units" = "/usr/lib/systemd/system/matter-rs-update.path /usr/lib/systemd/system/matter-rs-update.service /usr/lib/systemd/system/matter-rs.service " ] ||
    fail "the package has other units: $units"
policies="$(dpkg -L matter-rs | grep '/dbus-1/.*\.conf$' | sort | tr '\n' ' ')"
[ "$policies" = "/usr/share/dbus-1/system.d/matter-rs-bluetooth.conf /usr/share/dbus-1/system.d/matter-rs-wifi.conf " ] ||
    fail "the package has other bus policies: $policies"
links="$(find /etc/systemd/system -name '*matter-rs*' -printf '%f\n')"
[ "$links" = matter-rs.service ] || fail "other units are enabled: $links"
status=0
matter-rs --config "$cfg" thread agent >/tmp/agent.log 2>&1 || status=$?
[ "$status" = 78 ] ||
    { cat /tmp/agent.log >&2; fail "without [thread.radio] 'thread agent' ended with $status, not 78"; }

# The service as its unit runs it, without systemd: the state directory is made by hand.
install -d -m 0700 -o matter-rs -g matter-rs /var/lib/matter-rs
as_service() {
    setpriv --reuid=matter-rs --regid=matter-rs --clear-groups \
        env XDG_STATE_HOME=/var/lib "$@"
}
running= # the process of the service
start_service() { # CONFIG
    : >/tmp/run.log
    # Not through as_service: $! has to be the service itself, which setpriv and env become.
    setpriv --reuid=matter-rs --regid=matter-rs --clear-groups \
        env XDG_STATE_HOME=/var/lib matter-rs run --config "$1" >/tmp/run.log 2>&1 &
    running=$!
    for _ in $(seq 600); do
        if grep -q "node is running" /tmp/run.log; then return 0; fi
        kill -0 "$running" 2>/dev/null || break
        sleep 0.1
    done
    cat /tmp/run.log >&2
    fail "the service did not start with $1"
}
stop_service() {
    kill -TERM "$running"
    wait "$running" || { cat /tmp/run.log >&2; fail "the service did not stop cleanly"; }
    running=
}

# The local addresses of the TCP sockets that listen in this container, as /proc/net prints
# them. The service's Matter and multicast DNS sockets are UDP.
tcp_listeners() { cat /proc/net/tcp /proc/net/tcp6 | awk '$4 == "0A" { print $2 }'; }
assert_no_tcp_listener() { # WHAT
    local listening
    listening="$(tcp_listeners)"
    [ -z "$listening" ] || fail "$1: something listens on TCP: $listening"
}

step "starts as a bridge with the configuration as installed"
start_service "$cfg"
assert_no_tcp_listener "a bridge with the configuration as installed"
[ ! -e /var/lib/matter-rs/control.sock ] || fail "a bridge has a control socket"
if as_service matter-rs nodes --config "$cfg" status >/dev/null 2>&1; then
    fail "a bridge answered as a controller"
fi
stop_service

step "starts as a controller with mode = \"controller\", with Bluetooth configured and no radio"
controller=/etc/matter-rs/controller-test.toml
# No request to the ledger from a test.
{
    echo 'mode = "controller"'
    cat "$cfg"
    printf '\n[controller.attestation.dcl]\nenabled = false\n\n[bluetooth]\n'
} >"$controller"
chgrp matter-rs "$controller"
chmod 0640 "$controller"
matter-rs validate "$controller" || fail "the controller configuration does not validate"
start_service "$controller"
status="$(as_service matter-rs nodes --config "$controller" status)" ||
    { cat /tmp/run.log >&2; fail "the controller does not answer"; }
echo "$status"
grep -q "service-unreachable" <<<"$status" || fail "Bluetooth is not reported as unreachable"
assert_no_tcp_listener "a controller without [management]"
if as_service matter-rs thread --config "$controller" radio >/tmp/radio.log 2>&1; then
    cat /tmp/radio.log >&2
    fail "a controller without [thread] answered about a Thread radio"
fi
stop_service

step "accepts lent radios when [management] and [bluetooth.proxy] are configured"
printf '\n[bluetooth.proxy]\n\n[management]\nenabled = true\nlisten = "127.0.0.1:8080"\n' >>"$controller"
matter-rs validate "$controller" || fail "the configuration with lent radios does not validate"
start_service "$controller"
# 127.0.0.1:8080: the check above can see a listener.
listening="$(tcp_listeners)"
[ "$listening" = "0100007F:1F90" ] || fail "the management API does not listen as configured: $listening"
# The answer holds the secret of the way in, so it is not printed.
way_in="$(as_service matter-rs nodes --config "$controller" radio open)" ||
    { cat /tmp/run.log >&2; fail "radio open failed"; }
grep -q "matter-ble-proxy --server ws://" <<<"$way_in" ||
    fail "radio open did not print how to start the lending machine"
stop_service
rm -rf "$controller" /var/lib/matter-rs

step "the service user may talk to the Bluetooth service on the system bus, and to nothing else there"
# A system bus as a strict distribution has it: only root may own and call org.bluez. A stand-in
# owns the name, so that the bus has somebody to deliver to; what is tested is the policy of the
# package, which the bus applies before anything arrives.
apt-get install -y -qq --no-install-recommends dbus python3-dbus python3-gi >/dev/null
[ -f /usr/share/dbus-1/system.d/matter-rs-bluetooth.conf ] || fail "the bus policy is not installed"
cat >/etc/dbus-1/system.d/test-strict-bluez.conf <<'POLICY'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy user="root">
    <allow own="org.bluez"/>
    <allow send_destination="org.bluez"/>
  </policy>
  <policy context="default">
    <deny send_destination="org.bluez"/>
  </policy>
</busconfig>
POLICY
mkdir -p /run/dbus
dbus-daemon --system --fork
python3 - <<'STANDIN' &
import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SystemBus()
name = dbus.service.BusName("org.bluez", bus)


class Root(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        return {}

    @dbus.service.method("org.bluez.AgentManager1", in_signature="os")
    def RegisterAgent(self, agent, capability):
        pass


Root(bus, "/")
GLib.MainLoop().run()
STANDIN
standin=$!
owned() {
    dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.NameHasOwner string:org.bluez 2>/dev/null | grep -q "boolean true"
}
for _ in $(seq 100); do
    if owned; then break; fi
    kill -0 "$standin" 2>/dev/null || fail "the stand-in for the Bluetooth service ended"
    sleep 0.1
done
owned || fail "the stand-in for the Bluetooth service did not appear on the bus"
ask() { # USER INTERFACE.METHOD [ARGUMENT...]
    local user="$1" method="$2"
    shift 2
    runuser -u "$user" -- dbus-send --system --print-reply --dest=org.bluez / "$method" "$@" 2>&1
}
ask matter-rs org.freedesktop.DBus.ObjectManager.GetManagedObjects >/dev/null ||
    fail "the service user may not ask the Bluetooth service: $(ask matter-rs org.freedesktop.DBus.ObjectManager.GetManagedObjects)"
# Root may, so the stand-in has the method; the service user may not.
ask root org.bluez.AgentManager1.RegisterAgent objpath:/agent string: >/dev/null ||
    fail "the stand-in does not answer root"
refused="$(ask matter-rs org.bluez.AgentManager1.RegisterAgent objpath:/agent string: || true)"
grep -q "AccessDenied" <<<"$refused" || fail "the service user may register an agent: $refused"
refused="$(ask nobody org.freedesktop.DBus.ObjectManager.GetManagedObjects || true)"
grep -q "AccessDenied" <<<"$refused" || fail "the test's bus lets every user in: $refused"
refused="$(runuser -u matter-rs -- dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
    org.freedesktop.DBus.RequestName string:org.bluez.other uint32:0 2>&1 || true)"
grep -q "AccessDenied" <<<"$refused" || fail "the service user may own a name: $refused"

step "without [thread.radio] the service asks for no agent and no unit on the system bus"
radio_cfg=/etc/matter-rs/radio-test.toml
install -d -m 0700 -o matter-rs -g matter-rs /var/lib/matter-rs
# The calls a controller with this configuration makes on the bus, until the radio's state was
# asked for once.
bus_calls() { # EXTRA-TABLES
    {
        echo 'mode = "controller"'
        cat "$cfg"
        printf '\n[controller.attestation.dcl]\nenabled = false\n\n[bluetooth]\n\n[thread]\n%b' "$1"
    } >"$radio_cfg"
    chgrp matter-rs "$radio_cfg"
    chmod 0640 "$radio_cfg"
    matter-rs validate "$radio_cfg" >/dev/null || fail "the configuration does not validate"
    dbus-monitor --system >/tmp/monitor.log &
    local monitor=$!
    sleep 1
    start_service "$radio_cfg"
    # The state of the controller includes the radio's, so this is where the agent is asked.
    as_service matter-rs nodes --config "$radio_cfg" --json status >/tmp/radio.log ||
        { cat /tmp/run.log >&2; fail "the controller does not answer"; }
    stop_service
    sleep 1
    kill "$monitor"
    wait "$monitor" 2>/dev/null || true
}
asked_for_radio() {
    grep -E "destination=(io\.openthread|org\.freedesktop\.systemd1)" /tmp/monitor.log
}
bus_calls ""
grep -Eq '"configured": ?false' /tmp/radio.log || fail "a radio without a table: $(cat /tmp/radio.log)"
grep -q "destination=org.bluez" /tmp/monitor.log || fail "the monitor saw no call of the service"
if asked_for_radio; then fail "the service asked for a Thread radio that is not configured"; fi
# The other way round, so that the check above can fail: with the table the service asks.
bus_calls '[thread.radio]\ndevice = "/dev/ttyACM-test"\n'
asked_for_radio >/dev/null || fail "with [thread.radio] the monitor saw no question for the agent"
grep -Eq '"configured": ?true' /tmp/radio.log || fail "a radio with a table: $(cat /tmp/radio.log)"
rm -rf "$radio_cfg" /var/lib/matter-rs

step "the service user, and nobody else, may set up Wi-Fi through NetworkManager"
# polkit as a Debian has it, with the actions of NetworkManager (its package is installed for
# their definitions only; it does not run). What is asked is polkit itself, for a process of
# each user, so what is tested is the rule of the package as the daemon reads it.
rule=/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules
[ "$(stat -c '%a %U %G' "$rule")" = "644 root root" ] || fail "the polkit rule: $(stat -c '%a %U %G' "$rule")"
rules="$(dpkg -L matter-rs | grep '/polkit-1/rules.d/.')"
[ "$rules" = "$rule" ] || fail "the package has other polkit rules: $rules"
if dpkg -L matter-rs | grep -q '/polkit-1/actions/'; then fail "the package defines polkit actions"; fi
apt-get install -y -qq --no-install-recommends polkitd network-manager >/dev/null
# The bus read the policies of the two packages before their users existed; it reads them again.
dbus-send --system --type=method_call --dest=org.freedesktop.DBus / \
    org.freedesktop.DBus.ReloadConfig
runuser -u polkitd -- /usr/lib/polkit-1/polkitd --no-debug >/tmp/polkitd.log 2>&1 &
polkitd=$!
for _ in $(seq 100); do
    if dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.NameHasOwner string:org.freedesktop.PolicyKit1 2>/dev/null |
        grep -q "boolean true"; then break; fi
    kill -0 "$polkitd" 2>/dev/null || { cat /tmp/polkitd.log >&2; fail "polkit ended"; }
    sleep 0.1
done
# Whether polkit lets a process of USER do ACTION without asking anybody.
may() { # USER ACTION
    # The group by its number: a user's group need not have the user's name.
    local user group process status=0
    user="$(id -u "$1")"
    group="$(id -g "$1")"
    setpriv --reuid "$user" --regid "$group" --clear-groups sleep 30 &
    process=$!
    # polkit judges a process by the user it runs as when it is asked: until setpriv has
    # changed the user and started the program, that is still root.
    for _ in $(seq 100); do
        if [ "$(cat "/proc/$process/comm" 2>/dev/null)" = sleep ] &&
            [ "$(stat -c %u "/proc/$process")" = "$user" ]; then break; fi
        sleep 0.05
    done
    [ "$(stat -c %u "/proc/$process" 2>/dev/null)" = "$user" ] ||
        fail "no process of the user $1 to ask polkit about"
    pkcheck --action-id "$2" --process "$process" >/dev/null 2>&1 || status=$?
    kill "$process"
    wait "$process" 2>/dev/null || true
    return "$status"
}
# polkit reads a rule when its file appears or goes; this waits until it has.
until_it() { # may|may_not USER ACTION
    for _ in $(seq 100); do
        if [ "$1" = may ] && may "$2" "$3"; then return 0; fi
        if [ "$1" = may_not ] && ! may "$2" "$3"; then return 0; fi
        sleep 0.1
    done
    return 1
}
wifi_rights="org.freedesktop.NetworkManager.wifi.scan
org.freedesktop.NetworkManager.settings.modify.system
org.freedesktop.NetworkManager.network-control"
for right in $wifi_rights; do
    grep -q "\"$right\"" "$rule" || fail "the rule does not name $right"
    until_it may matter-rs "$right" || fail "the service user may not: $right"
    if may nobody "$right"; then fail "another user may: $right"; fi
done
# Nothing beyond the three: neither another right in NetworkManager nor one elsewhere.
for right in org.freedesktop.NetworkManager.settings.modify.hostname \
    org.freedesktop.NetworkManager.settings.modify.global-dns \
    org.freedesktop.NetworkManager.reload \
    org.freedesktop.policykit.exec; do
    if may matter-rs "$right"; then fail "the service user may: $right"; fi
done
# The example that takes the rights away does, and gives them back when it is removed.
install -m 0644 /usr/share/doc/matter-rs/examples/48-matter-rs-wifi-off.rules.example \
    /etc/polkit-1/rules.d/48-matter-rs-wifi-off.rules
for right in $wifi_rights; do
    until_it may_not matter-rs "$right" || fail "the rule that takes the rights away leaves: $right"
done
rm /etc/polkit-1/rules.d/48-matter-rs-wifi-off.rules
for right in $wifi_rights; do
    until_it may matter-rs "$right" || fail "removing the rule that takes the rights away did not give back: $right"
done
# Without the rule of the package the user has none of them: this is what a removal leaves.
mv "$rule" /tmp/49-matter-rs-wifi.rules
for right in $wifi_rights; do
    until_it may_not matter-rs "$right" || fail "without the rule the service user may: $right"
done
install -m 0644 /tmp/49-matter-rs-wifi.rules "$rule.new"
mv "$rule.new" "$rule"
kill "$polkitd"
wait "$polkitd" 2>/dev/null || true

step "the service user, and nobody else, may ask wpa_supplicant for what the service asks of it"
# The bus as a Debian has it with wpa_supplicant installed (for its bus policy only; it does not
# run): root and the group netdev may talk to it, nobody else. A stand-in owns the name and has
# the methods; what is tested is the policy of the package as the bus applies it.
wifi_policy=/usr/share/dbus-1/system.d/matter-rs-wifi.conf
[ "$(stat -c '%a %U %G' "$wifi_policy")" = "644 root root" ] ||
    fail "the bus policy for wpa_supplicant: $(stat -c '%a %U %G' "$wifi_policy")"
apt-get install -y -qq --no-install-recommends wpasupplicant >/dev/null
[ -f /usr/share/dbus-1/system.d/wpa_supplicant.conf ] || fail "wpa_supplicant brought no bus policy"
if id -nG matter-rs | grep -qw netdev; then fail "the service user is in the group netdev"; fi
reload_bus() {
    dbus-send --system --type=method_call --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.ReloadConfig
}
reload_bus
python3 - <<'STANDIN' &
import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SystemBus()
name = dbus.service.BusName("fi.w1.wpa_supplicant1", bus)
ROOT = "fi.w1.wpa_supplicant1"
INTERFACE = "fi.w1.wpa_supplicant1.Interface"
PROPERTIES = "org.freedesktop.DBus.Properties"


class Supplicant(dbus.service.Object):
    @dbus.service.method(ROOT, in_signature="s", out_signature="o")
    def GetInterface(self, name):
        return dbus.ObjectPath("/fi/w1/wpa_supplicant1/Interfaces/0")

    @dbus.service.method(ROOT, in_signature="a{ss}", out_signature="o")
    def CreateInterface(self, arguments):
        return dbus.ObjectPath("/fi/w1/wpa_supplicant1/Interfaces/1")

    @dbus.service.method(ROOT, in_signature="o")
    def RemoveInterface(self, path):
        pass

    @dbus.service.method(PROPERTIES, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return "value"

    @dbus.service.method(PROPERTIES, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"name": "value"}

    @dbus.service.method(PROPERTIES, in_signature="ssv")
    def Set(self, interface, name, value):
        pass

    @dbus.service.method(INTERFACE, in_signature="a{ss}")
    def Scan(self, arguments):
        self.ScanDone(True)

    @dbus.service.signal(INTERFACE, signature="b")
    def ScanDone(self, success):
        pass

    @dbus.service.method(INTERFACE, in_signature="a{ss}", out_signature="o")
    def AddNetwork(self, arguments):
        return dbus.ObjectPath("/fi/w1/wpa_supplicant1/Interfaces/0/Networks/0")

    @dbus.service.method(INTERFACE, in_signature="o")
    def RemoveNetwork(self, path):
        pass

    @dbus.service.method(INTERFACE)
    def SaveConfig(self):
        pass

    @dbus.service.method(INTERFACE, in_signature="o")
    def SelectNetwork(self, path):
        pass

    @dbus.service.method(INTERFACE, in_signature="o")
    def EnableNetwork(self, path):
        pass

    @dbus.service.method(INTERFACE)
    def RemoveAllNetworks(self):
        pass

    @dbus.service.method(INTERFACE)
    def Disconnect(self):
        pass

    @dbus.service.method(INTERFACE, in_signature="sv")
    def AddBlob(self, name, data):
        pass


Supplicant(bus, "/fi/w1/wpa_supplicant1")
Supplicant(bus, "/fi/w1/wpa_supplicant1/Interfaces/0")
GLib.MainLoop().run()
STANDIN
supplicant=$!
supplicant_owned() {
    dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.NameHasOwner string:fi.w1.wpa_supplicant1 2>/dev/null |
        grep -q "boolean true"
}
for _ in $(seq 100); do
    if supplicant_owned; then break; fi
    kill -0 "$supplicant" 2>/dev/null || fail "the stand-in for wpa_supplicant ended"
    sleep 0.1
done
supplicant_owned || fail "the stand-in for wpa_supplicant did not appear on the bus"
wpa_root=/fi/w1/wpa_supplicant1
wpa_interface=/fi/w1/wpa_supplicant1/Interfaces/0
network=objpath:/fi/w1/wpa_supplicant1/Interfaces/0/Networks/0
ask_wpa() { # USER PATH INTERFACE.METHOD [ARGUMENT...]
    local user="$1" path="$2" method="$3"
    shift 3
    runuser -u "$user" -- dbus-send --system --print-reply --dest=fi.w1.wpa_supplicant1 \
        "$path" "$method" "$@" 2>&1
}
# Every call below, one a line: the path, the method and its arguments.
allowed_calls="$wpa_root fi.w1.wpa_supplicant1.GetInterface string:wlan0
$wpa_interface org.freedesktop.DBus.Properties.Get string:fi.w1.wpa_supplicant1.Interface string:State
$wpa_interface org.freedesktop.DBus.Properties.GetAll string:fi.w1.wpa_supplicant1.BSS
$wpa_interface fi.w1.wpa_supplicant1.Interface.Scan dict:string:string:Type,active
$wpa_interface fi.w1.wpa_supplicant1.Interface.AddNetwork dict:string:string:id_str,test
$wpa_interface fi.w1.wpa_supplicant1.Interface.RemoveNetwork $network
$wpa_interface fi.w1.wpa_supplicant1.Interface.SaveConfig"
refused_calls="$wpa_root fi.w1.wpa_supplicant1.CreateInterface dict:string:string:Ifname,wlan1
$wpa_root fi.w1.wpa_supplicant1.RemoveInterface objpath:$wpa_interface
$wpa_interface org.freedesktop.DBus.Properties.Set string:fi.w1.wpa_supplicant1.Interface string:Country variant:string:XX
$wpa_interface fi.w1.wpa_supplicant1.Interface.SelectNetwork $network
$wpa_interface fi.w1.wpa_supplicant1.Interface.EnableNetwork $network
$wpa_interface fi.w1.wpa_supplicant1.Interface.RemoveAllNetworks
$wpa_interface fi.w1.wpa_supplicant1.Interface.Disconnect
$wpa_interface fi.w1.wpa_supplicant1.Interface.AddBlob string:name variant:string:data
$wpa_root org.freedesktop.DBus.Introspectable.Introspect"
# Whether every call of the list is answered (may) or refused by the bus (may_not) for USER.
calls() { # may|may_not USER LIST
    local expected="$1" user="$2" call answer
    while IFS= read -r call; do
        # shellcheck disable=SC2086 # the words of a call are its arguments
        answer="$(ask_wpa "$user" $call || true)"
        if [ "$expected" = may ]; then
            if grep -q "Error" <<<"$answer"; then echo "$user may not: $call: $answer"; return 1; fi
        elif ! grep -q "AccessDenied" <<<"$answer"; then
            echo "$user may: $call: $answer"
            return 1
        fi
    done <<<"$3"
}
calls may root "$allowed_calls
$refused_calls" || fail "the stand-in does not answer root"
calls may matter-rs "$allowed_calls" || fail "the service user may not do what the service does"
calls may_not matter-rs "$refused_calls" || fail "the service user may do more than the service does"
calls may_not nobody "$allowed_calls" || fail "somebody else may talk to wpa_supplicant"
# The signals of the interface arrive at the service user, and at nobody else: a listener of
# each waits while root has the stand-in send one.
hears() { # USER
    runuser -u "$1" -- python3 - <<'LISTENER' &
import sys
import dbus
import dbus.mainloop.glib
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
loop = GLib.MainLoop()
heard = []
dbus.SystemBus().add_signal_receiver(
    lambda *arguments: (heard.append(True), loop.quit()),
    signal_name="ScanDone",
    dbus_interface="fi.w1.wpa_supplicant1.Interface",
)
GLib.timeout_add(3000, loop.quit)
loop.run()
sys.exit(0 if heard else 1)
LISTENER
    local listener=$! status=0
    for _ in 1 2 3 4 5; do
        sleep 0.5
        ask_wpa root "$wpa_interface" fi.w1.wpa_supplicant1.Interface.Scan \
            dict:string:string:Type,active >/dev/null
    done
    wait "$listener" || status=$?
    return "$status"
}
hears matter-rs || fail "the signals of wpa_supplicant do not reach the service user"
if hears nobody; then fail "the signals of wpa_supplicant reach somebody else"; fi
# The example that takes the right away does, and gives it back when it is removed.
install -m 0644 /usr/share/doc/matter-rs/examples/matter-rs-wifi-off.conf.example \
    /etc/dbus-1/system.d/matter-rs-wifi-off.conf
reload_bus
calls may_not matter-rs "$allowed_calls" || fail "the policy that takes the right away leaves some"
if hears matter-rs; then fail "the policy that takes the right away leaves the signals"; fi
rm /etc/dbus-1/system.d/matter-rs-wifi-off.conf
reload_bus
calls may matter-rs "$allowed_calls" || fail "removing the policy that takes the right away did not give it back"
# Without the policy of the package the user has none of it: this is what a removal leaves.
mv "$wifi_policy" /tmp/matter-rs-wifi.conf
reload_bus
calls may_not matter-rs "$allowed_calls" || fail "without the policy the service user may talk to wpa_supplicant"
install -m 0644 /tmp/matter-rs-wifi.conf "$wifi_policy"
reload_bus
calls may matter-rs "$allowed_calls" || fail "the policy of the package is not back"
kill "$supplicant"
wait "$supplicant" 2>/dev/null || true
kill "$standin"
wait "$standin" 2>/dev/null || true
kill "$(cat /run/dbus/pid)"
rm -f /etc/dbus-1/system.d/test-strict-bluez.conf /run/dbus/pid

step "a devices file the import creates as root is readable by the service, and by nobody else"
apt-get install -y -qq --no-install-recommends mosquitto mosquitto-clients >/dev/null
mosquitto -d -p 1883
for _ in $(seq 100); do
    if mosquitto_pub -r -q 1 -t zigbee2mqtt/bridge/devices -f /pkg/devices.json 2>/dev/null; then break; fi
    sleep 0.1
done
mosquitto_sub -C 1 -W 5 -t zigbee2mqtt/bridge/devices >/dev/null || fail "no broker with the device list"
# A copy of the configuration with an MQTT adapter, with the owner, group and mode of the original,
# which names a devices file in a directory that is not there yet.
import_config() { # TARGET DEVICES-FILE
    { echo "devices_file = \"$2\""; cat "$cfg"
        printf '\n[adapters.home]\nkind = "mqtt"\nurl = "mqtt://127.0.0.1:1883"\n'; } >"$1"
    chgrp matter-rs "$1"
    chmod 0640 "$1"
}
imported=/etc/matter-rs/imported
import_config /etc/matter-rs/import.toml imported/devices.toml
for mask in 022 077; do
    rm -rf "$imported"
    (umask "$mask" && matter-rs --config /etc/matter-rs/import.toml mqtt import-z2m) >/tmp/import.log 2>&1 ||
        { cat /tmp/import.log >&2; fail "the import failed with umask $mask"; }
    stat -c "umask $mask: %a %U %G %n" "$imported" "$imported/devices.toml"
    [ "$(stat -c '%a %U %G' "$imported")" = "750 root matter-rs" ] || fail "new directory, umask $mask"
    [ "$(stat -c '%a %U %G' "$imported/devices.toml")" = "640 root matter-rs" ] ||
        fail "new devices file, umask $mask"
    runuser -u matter-rs -- cat "$imported/devices.toml" >/dev/null ||
        fail "the service user cannot read the devices file, umask $mask"
    runuser -u matter-rs -- matter-rs validate /etc/matter-rs/import.toml >/dev/null ||
        fail "the service user cannot use the imported configuration, umask $mask"
    if runuser -u nobody -- cat "$imported/devices.toml" >/dev/null 2>&1; then
        fail "another user can read the devices file, umask $mask"
    fi
    if grep -q "cannot set the group" /tmp/import.log; then fail "root could not set the group"; fi
done
# A user who is not in the group of the configuration: nothing is opened to another group, and
# the command says which group is missing.
elsewhere="$(mktemp -d)"
chgrp matter-rs "$elsewhere"
chown nobody "$elsewhere"
chmod 0755 "$elsewhere"
import_config "$elsewhere/config.toml" new/devices.toml
chmod 0644 "$elsewhere/config.toml"
(umask 022 && runuser -u nobody -- matter-rs --config "$elsewhere/config.toml" mqtt import-z2m) \
    >/tmp/import.log 2>&1 || { cat /tmp/import.log >&2; fail "the import as nobody failed"; }
stat -c 'as nobody: %a %U %G %n' "$elsewhere/new" "$elsewhere/new/devices.toml"
[ "$(stat -c '%a %U %G' "$elsewhere/new")" = "705 nobody nogroup" ] || fail "new directory of nobody"
[ "$(stat -c '%a %U %G' "$elsewhere/new/devices.toml")" = "604 nobody nogroup" ] || fail "new file of nobody"
grep "cannot set the group" /tmp/import.log || { cat /tmp/import.log >&2; fail "no note about the group"; }
[ "$(grep -c "cannot set the group" /tmp/import.log)" = 1 ] || fail "more than one note"
rm -rf "$imported" /etc/matter-rs/import.toml "$elsewhere"
# The broker is of no use from here on. The container engine of the release workflow lets
# nobody end it (`Permission denied`, as root and as its own user); it ends with the
# container then, and nothing below depends on it.
pkill -x mosquitto 2>/dev/null || true

step "upgrade (second install of the same package) keeps the configuration"
before="$(sha256sum "$cfg")"
# As on a machine that runs systemd, with a stand-in that only notes what it is asked to do.
mkdir -p /run/systemd/system
printf '#!/bin/sh\necho "$*" >>/tmp/systemctl.log\n' >/usr/local/sbin/systemctl
chmod 0755 /usr/local/sbin/systemctl
: >/tmp/systemctl.log
dpkg -i /pkg/matter-rs.deb >/dev/null
rm -rf /usr/local/sbin/systemctl /run/systemd/system
[ "$before" = "$(sha256sum "$cfg")" ] || fail "configuration changed by the second install"
asked="$(cat /tmp/systemctl.log)"
[ "$asked" = "$(printf 'daemon-reload\ntry-restart matter-rs.service')" ] ||
    fail "the upgrade asked systemd for more than to restart the service: $asked"

step "upgrade and reinstall keep a configuration directory that was opened for saving"
chmod 0770 /etc/matter-rs
dpkg -i /pkg/matter-rs.deb >/dev/null
[ "$(stat -c '%a %U %G' /etc/matter-rs)" = "770 root matter-rs" ] ||
    fail "upgrade changed the config dir: $(stat -c '%a %U %G' /etc/matter-rs)"

step "a missing configuration is written again, a symbolic link in its place is left alone"
mv "$cfg" /root/config.toml.kept
dpkg -i /pkg/matter-rs.deb >/dev/null
[ "$(stat -c '%a %U %G' "$cfg")" = "640 root matter-rs" ] || fail "new config mode/owner"
matter-rs validate "$cfg" || fail "new configuration does not validate"
ln -sfn /root/does-not-exist "$cfg"
dpkg -i /pkg/matter-rs.deb >/dev/null
[ -L "$cfg" ] && [ ! -e /root/does-not-exist ] || fail "the link in place of the config was used"
rm "$cfg"
mv /root/config.toml.kept "$cfg"
[ -z "$(find /etc -maxdepth 1 -name 'matter-rs.new.*')" ] || fail "staging directory left behind"

step "an upgrade from a package with the unit below /lib keeps the unit"
# Packages before this one had the unit of the service below /lib, which is a link to /usr/lib
# here: the same file under another name. The package manager must not take the old name for
# a file that is gone from the package and remove it.
[ "$(readlink -f /lib)" = /usr/lib ] || fail "this image has no merged /usr; the test needs one"
old="$(mktemp -d)"
dpkg-deb -R /pkg/matter-rs.deb "$old/tree"
mkdir -p "$old/tree/lib/systemd/system"
mv "$old/tree/usr/lib/systemd/system/matter-rs.service" "$old/tree/lib/systemd/system/"
rm -rf "$old/tree/usr/lib/systemd" "$old/tree/usr/lib/matter-rs" "$old/tree/usr/sbin"
rmdir "$old/tree/usr/lib" 2>/dev/null || true
sed -i 's/^Version: .*/Version: 0~before/' "$old/tree/DEBIAN/control"
dpkg-deb --root-owner-group --build "$old/tree" "$old/matter-rs_before.deb" >/dev/null
dpkg -i --force-downgrade "$old/matter-rs_before.deb" >/dev/null 2>&1
[ "$(dpkg -L matter-rs | grep -E '\.(service|path)$')" = /lib/systemd/system/matter-rs.service ] ||
    fail "the package of before is not installed as it was"
[ -f /usr/lib/systemd/system/matter-rs.service ] || fail "the unit of the package of before is missing"
[ ! -e /usr/lib/matter-rs/matter-rs-update ] || fail "the package of before has an update helper"
enabled || fail "the unit is not enabled with the package of before"
dpkg -i /pkg/matter-rs.deb >/dev/null
[ -f /usr/lib/systemd/system/matter-rs.service ] || fail "the upgrade lost the unit of the service"
cmp -s /usr/lib/systemd/system/matter-rs.service <(dpkg-deb --fsys-tarfile /pkg/matter-rs.deb |
    tar -xO ./usr/lib/systemd/system/matter-rs.service) || fail "the unit is not the one of the new package"
enabled || fail "the upgrade disabled the unit of the service"
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = disabled ] ||
    fail "an upgrade from a package without the update helper switched updates on"
[ ! -e /var/lib/matter-rs-update ] || fail "the upgrade made the directory of the update helper"
[ -z "$(dpkg --audit)" ] || fail "dpkg --audit: $(dpkg --audit)"
rm -rf "$old"

step "a removal switches updates off, and waits for an update that is being installed"
# As after `matter-rs-update enable` on a machine with systemd: the unit enabled, and what the
# helper said about itself.
systemctl enable matter-rs-update.path >/dev/null 2>&1
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = enabled ] || fail "the unit could not be enabled for this test"
install -d -m 0711 /var/lib/matter-rs-update
echo '{"enabled":true,"ready":true}' >/var/lib/matter-rs-update/status.json
echo 1.2.3 >/var/lib/matter-rs-update/failed
# An upgrade leaves all of that alone.
dpkg -i /pkg/matter-rs.deb >/dev/null
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = enabled ] || fail "an upgrade switched updates off"
[ -f /var/lib/matter-rs-update/status.json ] || fail "an upgrade removed the status of the update helper"
# The helper is in the middle of an installation: the package stays.
: >/var/lib/matter-rs-update/journal
if apt-get remove -y -qq matter-rs >/tmp/remove.log 2>&1; then fail "the package was removed during an update"; fi
grep -q "an update of matter-rs is being installed" /tmp/remove.log || { cat /tmp/remove.log >&2; fail "no reason for the refused removal"; }
[ -x /usr/bin/matter-rs ] || fail "the refused removal removed the binary"
rm /var/lib/matter-rs-update/journal
dpkg --configure -a >/dev/null
[ "$(dpkg-query -W -f='${db:Status-Abbrev}' matter-rs)" = "ii " ] || fail "the package is not whole after the refused removal: $(dpkg-query -W -f='${db:Status-Abbrev}' matter-rs)"

step "remove keeps state and configuration"
mkdir -p /var/lib/matter-rs
echo state >/var/lib/matter-rs/marker
apt-get remove -y -qq matter-rs >/dev/null
[ -z "$(find /etc/systemd/system -name 'matter-rs-update*')" ] || fail "the removal left updates switched on"
[ ! -e /var/lib/matter-rs-update/status.json ] || fail "the removal left the status of the update helper"
[ -f /var/lib/matter-rs-update/failed ] || fail "the removal threw away what the update helper remembers"
[ ! -e /usr/bin/matter-rs ] || fail "binary still there after remove"
[ ! -e /usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules ] || fail "the polkit rule is still there after remove"
[ ! -e /usr/share/dbus-1/system.d/matter-rs-wifi.conf ] || fail "the bus policy for wpa_supplicant is still there after remove"
[ -f "$cfg" ] || fail "configuration gone after remove"
[ -f /var/lib/matter-rs/marker ] || fail "state gone after remove"

step "reinstall keeps the configuration and the opened directory"
apt-get install -y -qq /pkg/matter-rs.deb
[ "$before" = "$(sha256sum "$cfg")" ] || fail "configuration changed by the reinstall"
[ "$(stat -c '%a %U %G' /etc/matter-rs)" = "770 root matter-rs" ] ||
    fail "reinstall changed the config dir: $(stat -c '%a %U %G' /etc/matter-rs)"
enabled || fail "the unit was enabled before the remove but is not after the reinstall"
[ "$(systemctl is-enabled matter-rs-update.path 2>/dev/null)" = disabled ] ||
    fail "updates are switched on after a removal and a reinstall"

step "a unit the administrator disabled stays disabled over remove and reinstall"
systemctl disable matter-rs.service >/dev/null 2>&1
if enabled; then fail "the unit could not be disabled for this test"; fi
apt-get remove -y -qq matter-rs >/dev/null
apt-get install -y -qq /pkg/matter-rs.deb
if enabled; then fail "the reinstall enabled a unit the administrator had disabled"; fi
no_enablement_link || fail "enablement link of a disabled unit"
systemctl enable matter-rs.service >/dev/null 2>&1
enabled || fail "the unit could not be enabled again"

# What a purge and a reinstall can meet: the configuration as the service saved it (its own user
# and group), a file and a subdirectory of its group, a file of an account that stays, and links
# that lead out of the directory.
chown matter-rs:matter-rs "$cfg"
install -m 0640 -g matter-rs /dev/null /etc/matter-rs/secret
install -d -m 0750 -g matter-rs /etc/matter-rs/sub
install -m 0640 -o matter-rs /dev/null /etc/matter-rs/sub/nested
install -m 0600 -o nobody -g nogroup /dev/null /etc/matter-rs/foreign
install -d /srv/outside
install -m 0600 -o matter-rs -g matter-rs /dev/null /srv/outside/file
ln -s /srv/outside/file /etc/matter-rs/link-to-file
ln -s /srv/outside /etc/matter-rs/link-to-dir
chown -h matter-rs:matter-rs /etc/matter-rs/link-to-file /etc/matter-rs/link-to-dir
old_uid="$(id -u matter-rs)"
old_gid="$(id -g matter-rs)"

step "purge keeps state and configuration, removes the user"
apt-get purge -y -qq matter-rs >/dev/null
no_enablement_link || fail "enablement link left after purge"
bluez_untouched purge
[ -f "$cfg" ] || fail "configuration gone after purge"
[ -f /var/lib/matter-rs/marker ] || fail "state gone after purge"
if getent passwd matter-rs >/dev/null; then fail "user still exists after purge"; fi
if getent group matter-rs >/dev/null; then fail "group still exists after purge"; fi
[ ! -e /var/lib/matter-rs-update ] || fail "the directory of the update helper is left after the purge"

step "reinstall after the purge with other user and group numbers"
# The numbers are made to differ by creating the group and the user beforehand with other ones
# (the package keeps what exists); the old numbers then belong to nobody.
new_uid=$((old_uid - 100))
new_gid=$((old_gid - 100))
if getent passwd "$old_uid" "$new_uid" >/dev/null || getent group "$old_gid" "$new_gid" >/dev/null; then
    fail "the numbers for this test are taken"
fi
groupadd --system --gid "$new_gid" matter-rs
useradd --system --uid "$new_uid" --gid matter-rs --home-dir /var/lib/matter-rs --no-create-home \
    --shell /usr/sbin/nologin matter-rs
apt-get install -y -qq /pkg/matter-rs.deb
owner() { stat -c '%u %g' "$1"; }
[ "$(stat -c '%a %U %G' /etc/matter-rs)" = "770 root matter-rs" ] ||
    fail "config dir: $(stat -c '%a %u %g' /etc/matter-rs)"
[ "$(stat -c '%a %U %G' "$cfg")" = "640 matter-rs matter-rs" ] || fail "config: $(owner "$cfg")"
[ "$(stat -c '%U %G' /etc/matter-rs/secret)" = "root matter-rs" ] || fail "file of the old group"
[ "$(stat -c '%U %G' /etc/matter-rs/sub)" = "root matter-rs" ] || fail "subdirectory"
[ "$(stat -c '%U' /etc/matter-rs/sub/nested)" = "matter-rs" ] || fail "file of the old user"
[ "$(stat -c '%U %G' /etc/matter-rs/foreign)" = "nobody nogroup" ] || fail "foreign file changed"
[ "$(owner /etc/matter-rs/link-to-file)" = "$new_uid $new_gid" ] || fail "link itself not changed"
[ "$(owner /srv/outside/file)" = "$old_uid $old_gid" ] || fail "a link was followed out of the directory"
runuser -u matter-rs -- matter-rs validate "$cfg" || fail "the service user cannot read the configuration"
[ "$before" = "$(sha256sum "$cfg")" ] || fail "configuration changed by the reinstall"
enabled || fail "a fresh install after a purge did not enable the unit"

step "purge of an already removed package leaves no enablement link"
apt-get remove -y -qq matter-rs >/dev/null
apt-get purge -y -qq matter-rs >/dev/null
no_enablement_link || fail "enablement link left after remove and purge"

echo "OK: install test passed"
INNER
