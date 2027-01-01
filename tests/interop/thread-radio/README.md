# The Thread radio of the machine, end to end

One scenario, apart from the pytest harness beside it: it needs a machine that runs systemd and
D-Bus, so it runs in one podman container and is a shell script.

```sh
packaging/otbr/build.sh amd64 dist
cargo zigbuild --release -p matter-rs --features role-controller,ble,host-wifi,ble-proxy,thread-radio,self-update \
    --target x86_64-unknown-linux-musl
tests/interop/thread-radio/run.sh target/x86_64-unknown-linux-musl/release/matter-rs \
    dist/matter-rs-otbr_*_amd64.deb dist/ot-rcp-amd64 dist/ot-cli-ftd-amd64
```

It needs podman and `/dev/net/tun`, and an x86_64 machine for the build of the agent. The container
has no network but its own: no Thread or multicast traffic leaves it, and no interface, route or
kernel setting of the machine that runs it is touched. The workflow *Interop* runs it in the job
`thread-radio`.

With a Matter device the same run also commissions that device onto the Thread network and
switches it through the border router ([below](#with-a-matter-device)):

```sh
tests/interop/thread-radio/chip-device/build.sh dist-device
tests/interop/thread-radio/run.sh --device dist-device/chip-all-clusters-app-amd64 \
    target/x86_64-unknown-linux-musl/release/matter-rs \
    dist/matter-rs-otbr_*_amd64.deb dist/ot-rcp-amd64 dist/ot-cli-ftd-amd64
```

The workflow *Thread device* runs that: weekly, by hand, and when the Thread or Bluetooth path
of the service or this directory changes.

## What is in the container

| Part | What it is |
|---|---|
| matter-rs | The `.deb` of the binary given, built in the container with `packaging/deb/build-deb.sh`: the unit, the service user and the bus policy as they are shipped. Controller mode, `[thread.radio]` with the simulated stick |
| The agent | The package `matter-rs-otbr` as it is shipped: its unit starts the agent through `matter-rs thread agent` |
| The stick | OpenThread's simulated radio (`ot-rcp`), behind a pseudo terminal that stands for the serial device. The agent drives it over the same serial protocol as a real stick |
| A Thread device | OpenThread's command line node on a second simulated radio (`ot-cli-ftd`). The two radios hear each other inside the container |
| The local network | A second network namespace behind a virtual cable: a machine that is not the border router |

## What it shows

In this order; every wait is for the condition the step asserts.

1. Without the agent's package the service runs, and the state, the text of the command line and
   the log name the radio as `agent-not-installed`. The service runs as its own user with no
   capability at all.
2. With the package installed and nothing started: `agent-stopped`.
3. Started without the stick: `radio-missing`, with the exit status of the unit's command. A
   request to form a network is refused with that reason. The controller answers throughout.
4. A serial device nothing answers on, as with a wrong speed: `agent-failed`, with the speed named as
   what to check.
5. With the stick: the agent runs with exactly the arguments `[thread.radio]` stands for, with the
   three capabilities of its unit and no others, and listens on no TCP port (no web, no REST).
   The command of the unit switched IPv6 forwarding on.
6. `matter-rs thread form` without a terminal and without `--yes` changes nothing. On a terminal
   it shows the networks and border routers around and asks; a "no" changes nothing.
7. `matter-rs thread form --yes` forms a network: the radio is leader, the network is known to
   the controller as its default, with its key.
8. A second `form` is refused, the dataset of the agent is the same and no second network is
   known.
9. The simulated node joins with the dataset of that network; the state of the radio lists it as
   a neighbour. The node answers a ping from the machine of the service and, through the agent,
   from the machine on the local network, which learnt its route from the border router's
   announcements.
10. After a restart of both services the radio is on the same network, known under the same name,
    and the node answers the local network again.
11. The agent is killed with a signal: the state names `agent-failed`, the controller answers
    and keeps its networks, the unit starts the agent again and it is on the same network.
12. `matter-rs thread leave` without a confirmation changes nothing; with `--yes` the radio is on
    no network and the controller still knows the network. `matter-rs thread join` brings the
    radio back onto it, where the node is.
13. The network key and the PSKc are in no line of the journal (the service logs at `debug`), in
    nothing the command line printed, in no argument of any process and not in the environment of
    the two services.

## What it does not show

- **A Matter device on Thread, in the run of the workflow *Interop*.** The node there is a
  Thread device without Matter. The run with a device ([below](#with-a-matter-device)) has one;
  it needs a build of connectedhomeip of its own and so runs in a workflow of its own.
- **A real stick.** The simulated radio speaks the same protocol over a pseudo terminal; speed,
  flow control and the firmware of a stick are not part of it.
- **The packet filter** for traffic into the Thread network, which the package does not set up
  (`doc/otbr-package.md`).

## With a Matter device

`run.sh --device` adds a Matter device to the same machine and the same Thread network, and the
steps below to the run. Nothing else changes: there is still one simulated radio network, the
agent is the only border router on it, and no radio hardware is involved.

| Part | What it is |
|---|---|
| The device | The example application of connectedhomeip with every cluster, built with OpenThread and its simulated radio inside the program (`--thread-node-id`), without Wi-Fi: its only way onto a network is its Thread radio, and its only IP stack is OpenThread's. It is the application connectedhomeip's own Bluetooth and Thread test uses |
| Bluetooth | [`bluezoo`](https://github.com/Samsung/BlueZoo), the mock of the Bluetooth service of Linux that the harness beside this scenario uses, in the version `../requirements.txt` pins, with two virtual adapters: the device advertises on `hci0`, the service uses `hci1`. Here it is on the system bus of the machine under the name of the real service, which everybody may call there as on a Debian with the real one |
| The broker | Mosquitto from Debian, for this machine alone: the service shows the device there, and a `set` message is how the device is switched |

**One radio network.** OpenThread's simulated radio sends every frame as a UDP datagram to a
multicast group of the loopback interface (`224.0.0.116`, port 9000 without a port offset), with
the channel in front of the frame, and hears every other program that does the same. The radio
of the agent (`ot-rcp`, node 1), the Thread node (`ot-cli-ftd`, node 2) and the device (node 3)
are three such programs in one network namespace, so they are in range of each other and of
nothing else: the container has no network. The device is built from another state of
OpenThread than the agent (the one connectedhomeip pins, some months older); the form of those
datagrams is the same in both.

What the steps show, in this order:

14. Before the service starts, its configuration gets a `[bluetooth]` section, an MQTT adapter
    and the attestation findings of development devices to accept. The service finds its
    Bluetooth adapter and the broker.
15. A Thread network no border router is on. The device takes any dataset; with one of a
    network that does not exist it ends up alone on a network of its own. The commissioning
    fails while the device is looked for, and the failure names the network, the hint
    `no-border-router` and the one border router of another network that answered. No node is
    left.
16. The device, started again as new, is commissioned over Bluetooth with the default network,
    which is the one the radio formed: the steps `connecting-bluetooth`, `configuring-network`
    and `joining-network` are reported.
17. The device is on the Thread network of the radio, by the address of the device's radio:
    the radio lists it as a neighbour, or the Thread node of step 9, a router of that network,
    lists it as its child (a device chooses its parent among the routers it hears). The device says that it attached and
    that it registered with the border router (SRP). The search for
    border routers finds exactly one, the agent of this machine, on the network the radio
    formed.
18. The node is subscribed. The address the device took from the prefix of the border router
    is reached over the Thread interface of this machine, and answers a ping from the machine
    on the local network, through the agent. The broker has the node as reachable with the
    state of its light.
19. A `set` message switches the light on and off: the device logs each change, and the broker
    follows what the device reports.
20. After the restart of both services (step 10) the node is subscribed again without a new
    commissioning, and the light is switched on and off again.
21. Before the search of step 13: the pairing code of the device and the dataset and key of the
    other network are in no line of the service's log and in nothing its command line printed.

The steps 11 to 13 run with the device on the network.

What this run does not show:

- **`network_refused` and `no-route`.** A device of connectedhomeip does not refuse a dataset
  of a network it does not find, so the first is only shown with the engine's test lamp
  (`../scenarios/test_service_controller_thread.py`). The second cannot arise here: the machine
  of the service is the border router, so it always has the route.
- **The policy of a real Bluetooth service.** The mock runs as the user of the service and not
  as root: the bus library it is built on lets only the mock's own user or an administrator
  write a property on a system bus, and the service switches its adapter on that way. The real
  service asks no such thing.

### The device: pins, build and cache

`chip-device/build.sh OUT_DIR` builds the device; `chip-device/pin.env` holds what it is built
from:

| What | Pin |
|---|---|
| connectedhomeip | the commit the certification image of the harness is pinned to (`../containers/images.toml`); it fixes its submodules (OpenThread among them), the build tools its bootstrap downloads and the Python packages of its build |
| The build image | `ghcr.io/project-chip/chip-build` by digest: the image connectedhomeip's own workflow builds that commit in |
| The target | `linux-x64-all-clusters-no-wifi-openthread-endpoint-no-shell-clang` of connectedhomeip's `build_examples.py` |

The build needs the network (sources, tools) and x86_64. Without a cache it took 47 minutes on
a workstation, limited to 8 processors: 17 of them to compile the 1158 steps of the example, the
rest to fetch the sources and to set up the build tools of connectedhomeip, most of that its
Python environment. The summary of a run of the workflow *Thread device* says what it took
there.

The build tree takes 7.8 GB and the build image 2.3 GB; neither is kept. What is kept is the one
stripped program, 7.5 MB: the workflow caches it under the hash of `chip-device/`, so it is
built again only when a pin or a build script changes, and a run with the cache builds nothing
of connectedhomeip and does not fetch the build image. The program needs `libglib2.0` and
`libssl` of the machine it runs on. GitHub drops a cache that was not used for seven days, so
after a week without a run the device is built again.

The scenario itself takes five to seven minutes with the device, one to two more than without.

The device is a test tool. It is not shipped, not linked into matter-rs, and its licences are
not part of any package.
