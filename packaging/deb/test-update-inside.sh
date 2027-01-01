#!/usr/bin/env bash
# The part of test-update.sh that runs on the machine under test, as root: a container, or a
# machine made for tests. Never a machine that is in use: it installs and removes the package
# matter-rs, with its configuration and its state. `run` refuses a machine that has a
# matter-rs, and `clean` one that `run` did not set up.
#
#   test-update-inside.sh packages ARCH FIRST BROKEN SECOND
#   test-update-inside.sh run ARCH FIRST BROKEN SECOND
#   test-update-inside.sh clean
#
# REPO (default /repo) is the checkout, OUT (default /out) holds matter-rs-<version> for FIRST
# and SECOND and the helper under test as matter-rs-update. `packages` writes the three
# packages into OUT; `run` expects them there, and the images <version>.ota of BROKEN and
# SECOND beside them, and goes through the scenario that test-update.sh describes; `clean`
# takes away what `run` left on a machine that is kept.
set -euo pipefail

repo="${REPO:-/repo}"
out="${OUT:-/out}"
usage="usage: test-update-inside.sh packages|run ARCH FIRST BROKEN SECOND | clean"
step="${1:?$usage}"

helper=/usr/lib/matter-rs/matter-rs-update
home=/var/lib/matter-rs-update
state=/var/lib/matter-rs
config=/etc/matter-rs/config.toml
# The controller of the test: a second matter-rs, as a user of its own.
bench=/srv/matter-rs-update-test
controller_user=mrs-test-controller
controller_unit=matter-rs-update-test-controller
interface=mrs-test0

say() { printf '%s\n' "$*"; }

# What `run` writes before anything else, and `clean` asks for: nothing is taken away from a
# machine this test did not set up.
marker=/etc/matter-rs-update-test.env

clean() {
    if [ ! -e "$marker" ]; then
        say "test-update-inside.sh: this machine was not set up by the test; nothing is removed"
        exit 1
    fi
    systemctl stop "$controller_unit.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$controller_unit.service" >/dev/null 2>&1 || true
    if dpkg-query -W matter-rs >/dev/null 2>&1; then
        rm -f "$home/journal"
        dpkg --purge matter-rs >/dev/null 2>&1 || true
    fi
    rm -rf /etc/systemd/system/matter-rs-update.service.d "$bench" "$home" "$state" /etc/matter-rs
    systemctl daemon-reload
    if id "$controller_user" >/dev/null 2>&1; then userdel "$controller_user" >/dev/null 2>&1 || true; fi
    ip link delete "$interface" >/dev/null 2>&1 || true
    rm -f "$marker"
}

if [ "$step" = clean ]; then
    clean
    exit 0
fi

arch="${2:?$usage}"
first="${3:?$usage}"
broken="${4:?$usage}"
second="${5:?$usage}"

# ---- packages ----------------------------------------------------------------------------

if [ "$step" = packages ]; then
    for version in "$first" "$second"; do
        "$repo/packaging/deb/build-deb.sh" "$out/matter-rs-$version" "$arch" "$version" "$out" \
            "$out/matter-rs-update" >/dev/null
    done
    # A release that does not start: the package of FIRST under another version, with a
    # program that accepts the configuration and ends when it is to run.
    stage="$(mktemp -d)"
    dpkg-deb --raw-extract "$out/matter-rs_${first}_$arch.deb" "$stage/package"
    cat >"$stage/package/usr/bin/matter-rs" <<SCRIPT
#!/bin/sh
# A stand-in for a release that does not start.
case " \$* " in
*" --version "*) echo "matter-rs $broken" ;;
*" validate "*)
    # The new program must never be run as root, not for this check either.
    [ "\$(id -u)" != 0 ] || exit 9
    ;;
*) exit 1 ;;
esac
SCRIPT
    chmod 755 "$stage/package/usr/bin/matter-rs"
    sed -i "s/^Version: .*/Version: $broken/" "$stage/package/DEBIAN/control"
    dpkg-deb --root-owner-group --build "$stage/package" "$out/matter-rs_${broken}_$arch.deb" >/dev/null
    rm -rf "$stage"
    chmod a+r "$out"/matter-rs_*.deb
    exit 0
fi
[ "$step" = run ] || { say "$usage"; exit 2; }

# ---- what the test looks at --------------------------------------------------------------

fail() {
    say "FAILED: $*"
    say "--- status of the helper"
    cat "$home/status.json" 2>/dev/null || say "(none)"
    say
    say "--- what the service says"
    matter-rs self-update status 2>&1 || true
    say "--- package"
    # shellcheck disable=SC2016 # the format is dpkg-query's, not the shell's
    dpkg-query -W -f '${db:Status-Abbrev}${Version}\n' matter-rs 2>&1 || true
    say "--- log of the helper"
    journalctl -u matter-rs-update.service -n 40 --no-pager 2>&1 || true
    say "--- log of the service"
    journalctl -u matter-rs.service -n 60 --no-pager 2>&1 || true
    say "--- log of the controller"
    journalctl -u "$controller_unit.service" -n 60 --no-pager 2>&1 || true
    exit 1
}

# One member of a line of JSON, a text or a number or a word: enough for what is read here.
member() { grep -o "\"$1\":\"\\{0,1\\}[^\",}]*" | head -n 1 | sed 's/^[^:]*:"\{0,1\}//'; }
# shellcheck disable=SC2016 # the format is dpkg-query's, not the shell's
installed() { dpkg-query -W -f '${db:Status-Abbrev}${Version}' matter-rs; }
# What the running service says about updates of itself, as one line of JSON.
updates() { matter-rs self-update status --json; }
# What the helper wrote about its last attempt.
last() { sed -n "s/.*\"last\":{[^}]*\"$1\":\"\\([^\"]*\\)\".*/\\1/p" "$home/status.json"; }
# The number Matter compares for a version: millions, thousands, the patch, and one more.
number_of() {
    local major minor patch
    IFS=. read -r major minor patch <<<"$1"
    echo $((major * 1000000 + minor * 1000 + patch + 1))
}

# (Re)starts the service and waits until it answers.
restart_service() {
    systemctl restart matter-rs.service
    for _ in $(seq 1 60); do
        if updates >/dev/null 2>&1; then return 0; fi
        sleep 0.5
    done
    fail "the service does not answer"
}

# takes_none REASON: the running service takes no updates, for that reason.
takes_none() {
    local answer
    answer="$(updates)"
    [ "$(member enabled <<<"$answer")" = false ] || fail "the service takes updates: $answer"
    [ "$(member reason <<<"$answer")" = "$1" ] || fail "no updates, but not for '$1': $answer"
}

# When the helper last said how an attempt ended.
last_at() { sed -n 's/.*"last":{[^}]*"at":\([0-9]*\).*/\1/p' "$home/status.json" 2>/dev/null; }

# wait_done SINCE: until the helper has said how an attempt after SINCE (what last_at gave
# before the offer) ended, and is no longer running.
wait_done() {
    for _ in $(seq 1 300); do
        if [ ! -e "$home/journal" ] && grep -q '"phase":null' "$home/status.json" 2>/dev/null &&
            [ -n "$(last_at)" ] && [ "$(last_at)" != "$1" ] &&
            systemctl show -p ActiveState --value matter-rs-update.service | grep -Eq '^(inactive|failed)$'; then
            return 0
        fi
        sleep 1
    done
    fail "the helper did not finish; the controller: $(nodes update status "$node" 2>&1 || true)"
}

# The controller's command line, as its user.
nodes() {
    runuser -u "$controller_user" -- "$bench/matter-rs" nodes --state-dir "$bench/state" --json "$@"
}

# What does not change in an update: the configuration, and the fabric of the controller on
# the bridge (without its label, which the controller writes a moment after commissioning).
kept() { sha256sum "$config"; matter-rs fabrics list --json | sed 's/"label":"[^"]*"//g'; }

# ---- 1. installed and switched off -------------------------------------------------------

# Never on a machine that has a matter-rs: the test installs its own and removes it with
# its configuration and its state.
if dpkg-query -W matter-rs >/dev/null 2>&1 || [ -e /etc/matter-rs ] || [ -e "$state" ] || [ -e "$home" ] ||
    [ -e "$marker" ] || [ -e "$bench" ]; then
    say "FAILED: this machine has a matter-rs, or what an earlier run left; the test needs a machine of its own"
    exit 1
fi
printf '%s\n' MATTER_RS_UPDATE_TEST_START_WINDOW=60 MATTER_RS_UPDATE_TEST_STABLE=10 \
    MATTER_RS_UPDATE_TEST_BUSY_RETRY=2 MATTER_RS_UPDATE_TEST_BUSY_LIMIT=600 >"$marker"

say "== a network of its own"
ip link add "$interface" type dummy
ip link set "$interface" multicast on up
ip address add 192.0.2.1/24 dev "$interface"
ip -6 address add 2001:db8:ffff::1/64 dev "$interface" nodad
for _ in $(seq 1 20); do
    case "$(ip -6 address show dev "$interface")" in
    *tentative*) sleep 0.5 ;;
    *) break ;;
    esac
done
case "$(ip -6 address show dev "$interface")" in
*tentative*) say "FAILED: an IPv6 address is not usable"; exit 1 ;;
*fe80::*) ;;
*) say "FAILED: the interface has no link-local address"; exit 1 ;;
esac

say "== $first is installed: nothing of the update runs"
# A helper built for tests reads its waiting times from a file (written above), which this
# addition to the unit of the package gives it; a helper of a release reads none.
mkdir -p /etc/systemd/system/matter-rs-update.service.d
printf '[Service]\nEnvironmentFile=-%s\n' "$marker" \
    >/etc/systemd/system/matter-rs-update.service.d/test.conf
dpkg --install "$out/matter-rs_${first}_$arch.deb" >/dev/null
[ "$(matter-rs --version)" = "matter-rs $first" ] || { say "FAILED: $(matter-rs --version) is installed"; exit 1; }
sed -i "s/^\\[network\\]\$/[network]\\ninterface = \"$interface\"/" "$config"
grep -q "^interface = \"$interface\"" "$config" || { say "FAILED: the interface is not in the configuration"; exit 1; }
matter-rs validate "$config" >/dev/null || { say "FAILED: the configuration does not validate"; exit 1; }

[ "$(systemctl is-enabled matter-rs-update.path)" = disabled ] || fail "the watch for images is enabled by the installation"
systemctl -q is-active matter-rs-update.path && fail "the watch for images runs after the installation"
[ ! -e "$home" ] || fail "the installation made $home"
restart_service
takes_none not-configured
[ ! -e "$state/self-update" ] || fail "a service that takes no updates made its directory for images"

say "== one switch of two: nothing is taken"
# The section, without the helper.
printf '\n[self_update]\nenabled = true\n' >>"$config"
restart_service
takes_none helper-not-installed
# The helper, without the section.
sed -i '/^\[self_update\]$/,$d' "$config"
"$helper" enable >/dev/null
[ "$(systemctl is-enabled matter-rs-update.path)" = enabled ] || fail "enable did not enable the watch for images"
systemctl -q is-active matter-rs-update.path || fail "enable did not start the watch for images"
grep -q '"ready":true' "$home/status.json" || fail "the helper is not ready"
grep -q '"test_build":true' "$home/status.json" || fail "the helper does not say it is a test build"
# `enable` leaves the service alone: it goes by the switch from its next start on.
takes_none helper-not-installed
restart_service
takes_none not-configured
# Switched off again, with the section: the helper says that it is off.
printf '\n[self_update]\nenabled = true\n' >>"$config"
"$helper" disable >/dev/null
restart_service
takes_none helper-not-enabled

say "== both switches: the service takes updates"
"$helper" enable >/dev/null
restart_service
answer="$(updates)"
[ "$(member enabled <<<"$answer")" = true ] || fail "the service takes no updates: $answer"
[ "$(stat -c '%a %U %G' "$state/self-update")" = "700 matter-rs matter-rs" ] ||
    fail "the directory for images: $(stat -c '%a %U %G' "$state/self-update")"
[ "$(stat -c '%a %U' "$home")" = "711 root" ] || fail "the directory of the helper: $(stat -c '%a %U' "$home")"
[ "$(stat -c '%a %U' "$home/status.json")" = "644 root" ] || fail "the status file: $(stat -c '%a %U' "$home/status.json")"
runuser -u matter-rs -- cat "$home/status.json" >/dev/null || fail "the user of the service cannot read the status of the helper"
if runuser -u matter-rs -- sh -c "{ ls $home || : >$home/x; } >/dev/null 2>&1"; then
    fail "the user of the service can list or write the directory of the helper"
fi

# ---- 2. a controller commissions the bridge ----------------------------------------------

say "== a controller commissions the bridge"
useradd --system --home-dir "$bench" --shell /usr/sbin/nologin "$controller_user"
mkdir -p "$bench/state" "$bench/updates"
install -m 755 "$out/matter-rs-$first" "$bench/matter-rs"
"$bench/matter-rs" init --output "$bench/config.toml" >/dev/null
sed -i -e "s/^\\[network\\]\$/[network]\\ninterface = \"$interface\"/" -e 's/^port = 5540$/port = 5541/' \
    "$bench/config.toml"
# The state directory, where the generated file has its `[state]` table.
sed -i "s|^\\[state\\]\$|[state]\\ndir = '$bench/state'|" "$bench/config.toml"
{
    printf 'mode = "controller"\n\n'
    cat "$bench/config.toml"
    # The bridge of the package has the test certificates every build of matter-rs has. The
    # ledger is never asked: there is no network to ask it over.
    printf '\n[controller]\n\n[controller.attestation]\naccept = ["unknown-root", "certificate-expired", "test-declaration-signer"]\n\n'
    printf '[controller.attestation.dcl]\nenabled = false\n\n'
    printf "[controller.updates]\ncheck = false\ndir = '%s'\n" "$bench/updates"
} >"$bench/controller.toml"
rm "$bench/config.toml"
chmod 600 "$bench/controller.toml"
chown -R "$controller_user:" "$bench"
"$bench/matter-rs" validate "$bench/controller.toml" >/dev/null || { "$bench/matter-rs" validate "$bench/controller.toml" || true; fail "the configuration of the controller does not validate"; }
systemd-run --quiet --unit "$controller_unit" --uid "$controller_user" \
    "$bench/matter-rs" --config "$bench/controller.toml" run
for _ in $(seq 1 60); do
    if nodes status >/dev/null 2>&1; then break; fi
    sleep 0.5
done
nodes status >/dev/null || fail "the controller does not answer"

# The code of the bridge goes from one program into the other and is never shown.
commissioned="$(matter-rs pairing-info "$config" | sed -n 's/^manual pairing code: //p' | nodes commission --label bridge)" ||
    fail "commissioning failed: $commissioned"
node="$(member node <<<"$commissioned")"
[ -n "$node" ] || fail "the controller names no node: $commissioned"
before="$(kept)"
say "ok: node $node"

# offer VERSION: the image of VERSION in the folder of the controller, found there and offered
# to the node, as the owner of the controller would with its install command.
offer() {
    rm -f "$bench/updates"/*.ota
    install -m 644 -o "$controller_user" "$out/$1.ota" "$bench/updates/$1.ota"
    nodes update check "$node" >/dev/null || fail "the controller cannot look for updates"
    nodes update install "$node" --version "$(number_of "$1")" --no-wait >/dev/null ||
        fail "the controller does not offer $1: $(nodes update status "$node" 2>&1 || true)"
}

# ---- 3. the way back ---------------------------------------------------------------------

say "== $broken does not start: the way back"
since="$(last_at)"
offer "$broken"
wait_done "$since"
[ "$(last result)" = "rolled back" ] || fail "the helper: '$(last result)', expected 'rolled back'"
[ "$(last reason)" = "did not start" ] || fail "the helper: '$(last reason)', expected 'did not start'"
[ "$(installed)" = "ii $first" ] || fail "installed: $(installed)"
[ -z "$(dpkg --audit)" ] || fail "dpkg --audit: $(dpkg --audit)"
[ "$(matter-rs --version)" = "matter-rs $first" ] || fail "the program is $(matter-rs --version)"
"$helper" --self-test >/dev/null || fail "the helper of $first is not back"
grep -qx "$broken" "$home/failed" || fail "the failed version is not remembered"
# The service of the version before is started again, reads what the helper says and shows it.
for _ in $(seq 1 120); do
    answer="$(updates 2>/dev/null || true)"
    if grep -q '"state":"idle"' <<<"$answer"; then break; fi
    sleep 0.5
done
grep -q '"state":"idle".*"offer":null.*"last":{"result":"rolled back","reason":"did not start"' <<<"$answer" ||
    fail "the service does not show the way back: $answer"
after="$(kept 2>&1)" || true
[ "$after" = "$before" ] || fail "the configuration or the fabric changed on the way back: before: $before; after: $after"
# The controller sees that the device still runs what it ran.
for _ in $(seq 1 60); do
    shown="$(nodes update status "$node" 2>&1 || true)"
    if grep -q '"update":null' <<<"$shown"; then break; fi
    sleep 1
done
grep -q '"update":null.*"end":"not-applied"' <<<"$shown" || fail "the controller does not say that the update was not applied: $shown"
say "ok: $broken -> rolled back (did not start), installed $first"

say "== $broken is not taken again"
offer "$broken"
for _ in $(seq 1 60); do
    if grep -q '"reason":"failed before"' <<<"$(updates)"; then break; fi
    sleep 1
done
grep -q '"reason":"failed before"' <<<"$(updates)" || fail "the service took $broken again, or does not say why not: $(updates)"
[ ! -e "$state/self-update/offer.ota" ] || fail "the service handed over a version that failed before"
nodes update cancel "$node" >/dev/null 2>&1 || true
say "ok: $broken -> refused by the service (failed before)"

# ---- 4. an update ------------------------------------------------------------------------

say "== $second: installed, alive, final"
since="$(last_at)"
offer "$second"
wait_done "$since"
[ "$(last result)" = installed ] || fail "the helper: '$(last result)' ($(last reason)), expected 'installed'"
[ "$(installed)" = "ii $second" ] || fail "installed: $(installed)"
[ -z "$(dpkg --audit)" ] || fail "dpkg --audit: $(dpkg --audit)"
[ "$(matter-rs --version)" = "matter-rs $second" ] || fail "the program is $(matter-rs --version)"
systemctl -q is-active matter-rs.service || fail "the service is not active"
systemctl -q is-active matter-rs-update.path || fail "the watch for images is not active"
[ "$(systemctl show -p Result --value matter-rs-update.service)" = success ] || fail "the unit of the helper failed"
[ ! -e "$state/self-update/offer.ota" ] || fail "an image is left"
[ ! -e "$home/work/staged" ] || fail "the copy of the image is left"
answer="$(updates)"
[ "$(member enabled <<<"$answer")" = true ] || fail "the new service takes no updates: $answer"
grep -q "\"version_string\":\"$second\"" <<<"$answer" || fail "the service does not run $second: $answer"
after="$(kept 2>&1)" || true
[ "$after" = "$before" ] || fail "the configuration or the fabric changed in the update: before: $before; after: $after"
# The controller sees that the device runs the new version.
for _ in $(seq 1 90); do
    shown="$(nodes update status "$node" 2>&1 || true)"
    if grep -q '"update":null' <<<"$shown"; then break; fi
    sleep 1
done
grep -q "\"installed\":{\"version\":$(number_of "$second")," <<<"$shown" || fail "the controller does not see version $(number_of "$second"): $shown"
grep -q "\"update\":null.*\"version\":$(number_of "$second").*\"end\":\"updated\"" <<<"$shown" || fail "the controller does not say that the update was applied: $shown"
# The service knows that the helper made the update final, and is done with it. It tells its
# provider then. This provider ended its side when it saw the new version and does not take
# the late message, which the service tries three times, a minute apart: hence the patience.
for _ in $(seq 1 240); do
    answer="$(updates 2>/dev/null || true)"
    if grep -q '"state":"idle"' <<<"$answer"; then break; fi
    sleep 1
done
grep -q "\"state\":\"idle\".*\"last\":{\"result\":\"installed\",.*\"version_string\":\"$second\"" <<<"$answer" ||
    fail "the service is not done with the update: $answer"
[ ! -e "$state/self-update/pending.json" ] || fail "the record of the update is left"
say "ok: $second -> installed; the service runs it and the controller knows"

# For the record: what the service and the helper took.
service_pid="$(systemctl show -p MainPID --value matter-rs.service)"
say "memory of the service, commissioned and idle: $(sed -n 's/^VmRSS:[[:space:]]*//p' "/proc/$service_pid/status")"
say "the helper, as systemd counted its last run: $(journalctl -u matter-rs-update.service --no-pager | sed -n 's/.*matter-rs-update.service: Consumed //p' | tail -n 1)"

say "the whole chain passed"
