# The package matter-rs-otbr (Thread border router agent)

`matter-rs-otbr` is an optional Debian package that brings OpenThread's border router agent,
`otbr-agent`, for machines with a Thread radio stick of their own. matter-rs does not need it:
without it, Thread devices are reached through any border router that is already in the home.

Installing the package changes nothing on its own. The unit is neither enabled nor started, and the
agent never forms or joins a Thread network unless it is told to over D-Bus. matter-rs configures
and drives the agent in a build with the Cargo feature `thread-radio`, which the
[release packages](builds.md#release-packages) have: the radio is named in the
`[thread.radio]` table of matter-rs' configuration file and nowhere else, and
`matter-rs thread form`, `join` and `leave` tell the agent what to do. The
[controller guide](controller.md#a-thread-radio-of-this-machine) describes that side.

- [What is in it](#what-is-in-it)
- [Installing and removing](#installing-and-removing)
- [Starting the agent without matter-rs](#starting-the-agent-without-matter-rs)
- [Building and testing](#building-and-testing)
- [Licences](#licences)
- [Taking over a new OpenThread state](#taking-over-a-new-openthread-state)

## What is in it

| File | |
|---|---|
| `/usr/sbin/matter-rs-otbr-agent` | The agent, one static binary (musl), without dependencies on the system's libraries |
| `matter-rs-otbr.service` | Its systemd unit, disabled. It starts the agent through `matter-rs thread agent`, which turns `[thread.radio]` into the agent's arguments. Without `/usr/bin/matter-rs` or `/etc/matter-rs/config.toml` a start is skipped |
| `/usr/share/dbus-1/system.d/matter-rs-otbr.conf` | Who may talk to the agent, whose interface hands out the network key: root, and the service user `matter-rs` for five operations (below) |
| `/usr/share/doc/matter-rs-otbr/` | `copyright` and `licenses/` with every licence text, `sources` with the exact sources of this package |

The binary, the unit and the state directory `/var/lib/matter-rs-otbr` have names of their own, so
the package can be installed beside OpenThread's own border router and changes none of its files. The
two must not run at the same time with the same radio or the same Thread interface name: the names on
D-Bus and of the control socket in `/run` come from the interface name.

Not built in are the web interface, the REST interface (both are without authentication), readline
and the in-process nftables firewall (both would bring in the GPL). `ot-ctl` is not part of the
package.

**The unit.** `ExecStart` is `matter-rs --config /etc/matter-rs/config.toml thread agent`. The unit
runs it as a member of the group `matter-rs` (`SupplementaryGroups`), which the configuration file
belongs to whether root wrote it or the service saved it: so the command can read the file, and the
agent needs no capability to read other users' files. Without that group, on a machine where
matter-rs was not installed from its package, the start fails with status 216. The command reads
only the `[thread]` section, checks that the serial
device and the agent are there, switches IPv6 forwarding on (unless `forwarding = false`) and
becomes the agent. Its exit status says why the agent did not start: 66 the radio is not there (the
unit tries again every five seconds), 69 the agent is not installed, 78 no radio is configured and 2
a `matter-rs` without the feature `thread-radio` (the unit does not try again after these two, nor
after 216).
matter-rs shows them as the state of the radio. A configuration file in another place is named in a
drop-in:

```ini
# /etc/systemd/system/matter-rs-otbr.service.d/config.conf
[Unit]
ConditionPathExists=
ConditionPathExists=/usr/bin/matter-rs
ConditionPathExists=/srv/matter-rs/config.toml
[Service]
ExecStart=
ExecStart=/usr/bin/matter-rs --config /srv/matter-rs/config.toml thread agent
```

The unit runs as root with `CAP_NET_ADMIN`, `CAP_NET_RAW` and `CAP_NET_BIND_SERVICE` only, which
the agent needs for its network interface, its routes and its sockets. The service of matter-rs
gains nothing: it stays its own user without capabilities.

**Who may talk to the agent.** The system bus denies everyone by default. The package opens it for
root, and for the user `matter-rs` with exactly this, for the agent whose Thread interface is
`wpan0`: `Properties.Get`, `Properties.Set`, `Scan`, `Attach` and `LeaveNetwork`. The properties
include the active dataset with the network key, and the bus cannot tell properties apart: the
service user can read the key of the agent's network and replace that network. It cannot reset the
radio to factory state or use any other method. Before the user `matter-rs` exists the bus leaves
its rule out; the package `matter-rs` tells the bus to read the rules again once it has made the
user. With another interface name, copy the file to `/etc/dbus-1/system.d/` and put the name in (a
rule for every name with one prefix would cover it, but D-Bus before 1.14 refuses a file that has
one).

### What the package does not set up

**The packet filter for traffic into the Thread network.** OpenThread's border router expects a
filter in the kernel which it fills at run time: it puts the prefixes of the Thread network that
must not be reached or be a source from outside into `ipset` sets, and `ip6tables` rules use the
sets. The agent only fills the sets; the sets and the rules have to exist. They are
([OpenThread's own script](https://github.com/openthread/ot-br-posix/blob/main/script/otbr-firewall)
makes them when its package is installed):

| What | |
|---|---|
| Four sets of type `hash:net`, family `inet6` | `otbr-ingress-deny-src`, `otbr-ingress-deny-src-swap`, `otbr-ingress-allow-dst`, `otbr-ingress-allow-dst-swap` |
| A chain in the `filter` table | `OTBR_FORWARD_INGRESS`, entered from `FORWARD` for packets that leave through the Thread interface (`-o wpan0`) |
| Its rules, in this order | drop unicast packets that also came in through the Thread interface; drop packets whose source is in `otbr-ingress-deny-src`; accept packets whose destination is in `otbr-ingress-allow-dst`; drop all other unicast packets; accept the rest (multicast) |

Without them the agent works and devices are reached; it logs `failed to update ipsets`, and the
filter is missing: what it would drop is forwarded, where the machine has a route for it. The
package does not create them, for three reasons: they change the firewall of the
machine, which may have rules of its own in another tool (`nftables`, `firewalld`, `ufw`); they
need the programs `ipset` and `ip6tables` and the kernel's set module, which a container often does
not have; and the agent's own filter that needs neither (nftables, in-process) is not built in
because of its licence (below). Whoever wants the filter installs `ipset` and `iptables` (the
package suggests both) and creates the sets and the chain before the agent starts, for example
from a unit of their own ordered before `matter-rs-otbr.service`.

**IPv6 forwarding** is switched on by the command that starts the agent, unless
`[thread.radio] forwarding = false`; the
[controller guide](controller.md#routing-between-the-thread-network-and-the-local-network) lists
the three kernel settings and what they mean for the machine.

## Installing and removing

Every release has the package for `amd64` and `arm64`, beside the one of matter-rs (which also
exists for `armhf`; this one does not). Its version is that of the OpenThread state, not of
matter-rs.

```sh
sudo apt install ./matter-rs-otbr_OTBR_VERSION_amd64.deb
```

The radio is configured in matter-rs: write the `[thread.radio]` table into
`/etc/matter-rs/config.toml`, then `systemctl enable --now matter-rs-otbr`. The package only
recommends matter-rs, so it installs without it; the unit then skips its start. Up to version
`2026.12.0-1` the unit read the agent's arguments from `/etc/matter-rs-otbr/agent.env`; that file
is not read any more and can be deleted.

An upgrade restarts the agent if it is running. Removing the package stops it and leaves the unit
enabled or disabled as it was; purging disables it. Both keep `/var/lib/matter-rs-otbr`, which
holds the Thread network with its keys: without it, every device of that network has to be set up
again. Delete it by hand when the network is given up.

## Starting the agent without matter-rs

The agent can be run for something else than matter-rs, or with arguments the table does not
offer. A drop-in replaces the command of the unit and the conditions that go with it:

```ini
# /etc/systemd/system/matter-rs-otbr.service.d/own.conf
[Unit]
ConditionPathExists=
[Service]
SupplementaryGroups=
ExecStart=
ExecStart=/usr/sbin/matter-rs-otbr-agent -I wpan0 -B eth0 spinel+hdlc+uart:///dev/ttyACM0?uart-baudrate=460800
```

Never write a network key into the arguments: they are visible to every user of the machine. The
agent takes a network over D-Bus only.

## Building and testing

Everything is in [`packaging/otbr/`](../packaging/otbr/) and needs an x86_64 machine with podman (the
build alone also runs with docker):

```sh
packaging/otbr/build.sh amd64 dist          # or arm64, which is cross-compiled
packaging/otbr/test-install.sh dist/matter-rs-otbr_*_amd64.deb dist/ot-rcp-amd64
python3 packaging/otbr/test_licenses.py
```

The build also writes `ot-rcp-<arch>`, OpenThread's simulated radio, and `ot-cli-ftd-<arch>`, a
simulated Thread node, from the same sources. Neither is part of the package; the tests use them.

[`pin.env`](../packaging/otbr/pin.env) pins every source by hash: one commit of
[ot-br-posix](https://github.com/openthread/ot-br-posix), which fixes OpenThread and Mbed TLS through
its submodules, and the archives of libdbus, Protocol Buffers and the compiler (Zig, which brings
clang, musl and libc++). They are fetched and checked first; the build itself runs without network.

The build is reproducible: the same commit of this repository gives the same package, byte for byte.
The release workflow builds every architecture twice, on two machines, and compares. The build tools
around the compiler (CMake, Ninja, Meson) come from Debian at whatever version is current.

`check-package.sh` looks at the finished package: its files, the machine of the binary, that REST and
readline are not in it, and the licence texts. `test-install.sh` runs it in a Debian container with
systemd and D-Bus but without network, together with OpenThread's simulated radio (`ot-rcp`, built
from the same sources, not packaged): install, start, a network formed on request that survives
restart, upgrade and reinstall, no key in the log, what the service user may and may not send to the
agent, remove and purge. It starts the agent with a drop-in, because it tests the package alone.
The unit as it is shipped, started by matter-rs from `[thread.radio]`, is tested together with the
service in [`tests/interop/thread-radio/`](../tests/interop/thread-radio/README.md).

A push to a branch that changes `packaging/otbr/` runs these jobs in the workflow *Release* without
publishing anything.

## Licences

The agent is linked statically, so the package carries the licence of every part. The list is
[`components.toml`](../packaging/otbr/components.toml). [`licenses.py`](../packaging/otbr/licenses.py)
holds the build against it: it takes the list of all files the agent was compiled from, as the build
system recorded them, and stops the build when

- a file belongs to no listed part (third-party code inside a part has to be listed itself),
- a file's SPDX tag asks for a licence that is not permitted, or a file without a tag mentions the
  GPL or an advertising clause,
- a licence text is not the recorded one any more.

A new licence is a decision for the project owner. Do not extend `allowed` just to get a build
through.

| Part | Licence |
|---|---|
| ot-br-posix, OpenThread | BSD-3-Clause |
| Mbed TLS | Apache-2.0 (or GPL-2.0-or-later, not chosen) |
| libdbus | AFL-2.1 (or GPL-2.0-or-later, not chosen); single files AFL-2.0, MIT, TCL and a SHA-1 without conditions |
| Protocol Buffers (lite runtime) | BSD-3-Clause |
| musl, Zig's compiler-rt | MIT |
| libc++, libc++abi, libunwind | Apache-2.0 WITH LLVM-exception |

The kernel's interface headers (GPL-2.0 WITH Linux-syscall-note) are used by the compiler, as for
every Linux program; nothing of them is in the package. OpenThread's TCP stack TCPlp is always
compiled by OpenThread's build, but one of its files has an advertising clause. The agent does not
use it, and `compile.sh` puts an empty library in its place, so it cannot get in.

## Taking over a new OpenThread state

OpenThread is a network daemon that runs as root, so a new state is taken over at least when one
fixes a vulnerability in ot-br-posix, OpenThread or Mbed TLS. Because everything is linked
statically, the same goes for libdbus, Protocol Buffers and musl: an update of the distribution does
not reach the agent.

1. Pick the commit, normally the newest monthly tag of
   [ot-br-posix](https://github.com/openthread/ot-br-posix/tags), and read what changed since the
   pinned one, above all in `etc/cmake/options.cmake`, `src/agent/` and
   `third_party/openthread/CMakeLists.txt`. New options may switch on a new interface: check it
   against [What is in it](#what-is-in-it).
2. In `pin.env` set `OTBR_COMMIT`, `OTBR_COMMIT_TIME` (`git show -s --format=%ct COMMIT`) and
   `OTBR_PACKAGE_VERSION` (its comment says how). For a change that is only ours, count up the number
   after the hyphen: two different packages must never have the same version.
3. Look for newer versions of the other pins too, and take their hashes from the publisher.
4. Build both architectures. When the licence check stops the build, look at each finding: a changed
   copyright year only needs the new hash in `components.toml`, a new part needs an entry, and a
   licence that is not in `allowed` goes to the project owner first.
5. Run `test-install.sh`, then push the branch and wait for the *Release* workflow, which also tests
   the arm64 package on an arm64 machine.
6. Try the package with a real radio stick. The simulated radio is always of the same OpenThread
   state as the agent; a stick has the firmware it was flashed with.
