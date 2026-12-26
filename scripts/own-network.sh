#!/usr/bin/env bash
# Runs one command in a network of its own (Linux): a loopback and one interface that leads
# nowhere, with an IPv4 address, a link-local and a global IPv6 address, and multicast.
#
# The tests start real nodes, which talk DNS-SD over multicast. On the network of the host they
# hear every other responder of the LAN, and the tests of another checkout that run at the same
# time; both hear the tests. In a network of their own the tests of one binary hear only each
# other. scripts/check.sh uses this script as the runner of the test binaries.
#
# Usage: own-network.sh <command> [<argument>]...
#        own-network.sh --probe      exits with 0 when this system allows it, says nothing
#
# It needs no root: an unprivileged user namespace holds the network namespace. The user, the
# directory, the environment and the exit code (or the signal) of the command are those of a
# direct call, because every step replaces the process by the next one. The kernel removes the
# network with its last process, so nothing is left behind.

set -euo pipefail

if [ "$(uname -s)" != Linux ]; then
    echo "own-network.sh: needs Linux" >&2
    exit 1
fi

case "${1:-}" in
--inside)
    shift
    # The kernel first checks for a while that nobody else has an IPv6 address, which the
    # address is of no use in. Nobody else is here: without the check there is nothing to wait
    # for, every address is usable as soon as it is set.
    echo 0 >/proc/sys/net/ipv6/conf/all/accept_dad
    echo 0 >/proc/sys/net/ipv6/conf/default/accept_dad
    ip link set lo up
    ip link add test0 type dummy
    ip link set test0 multicast on up
    ip address add 192.0.2.1/24 dev test0
    ip -6 address add 2001:db8:ffff::1/64 dev test0 nodad
    ip route add default dev test0
    # What the tests rely on, checked rather than assumed.
    addresses=$(ip -6 address show dev test0)
    case "$addresses" in
    *tentative*) echo "own-network.sh: an IPv6 address is not usable yet" >&2 && exit 1 ;;
    *fe80::*) ;;
    *) echo "own-network.sh: the interface has no link-local address" >&2 && exit 1 ;;
    esac
    # An interface of the host that the environment names for the tests does not exist here.
    unset MATTER_RS_TEST_INTERFACE
    # The command gets none of the rights over the new namespaces that the lines above needed.
    exec setpriv --ambient-caps=-all --inh-caps=-all --bounding-set=-all -- "$@"
    ;;
--probe)
    "$0" true >/dev/null 2>&1
    ;;
"")
    echo "usage: own-network.sh <command> [<argument>]... | --probe" >&2
    exit 2
    ;;
*)
    exec unshare --user --map-current-user --net --keep-caps -- "$0" --inside "$@"
    ;;
esac
