# The Thread radio of the machine, end to end

One scenario, apart from the pytest harness beside it: it needs a machine that runs systemd and
D-Bus, so it runs in one podman container and is a shell script.

```sh
packaging/otbr/build.sh amd64 dist
cargo zigbuild --release -p matter-rs --features role-controller,ble,ble-proxy,thread-radio \
    --target x86_64-unknown-linux-musl
tests/interop/thread-radio/run.sh target/x86_64-unknown-linux-musl/release/matter-rs \
    dist/matter-rs-otbr_*_amd64.deb dist/ot-rcp-amd64 dist/ot-cli-ftd-amd64
```

It needs podman and `/dev/net/tun`, and an x86_64 machine for the build of the agent. The container
has no network but its own: no Thread or multicast traffic leaves it, and no interface, route or
kernel setting of the machine that runs it is touched. The workflow *Interop* runs it in the job
`thread-radio`.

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

- **A Matter device on Thread that is commissioned and controlled.** The node is a Thread device
  without Matter. The reference device applications of the Matter SDK for Linux join Thread
  through a border router agent of their own, or need a build of their own with a simulated
  radio; neither is in the pinned image of the harness. What stands in for it: this scenario
  (a device joins the network the radio formed, with the dataset the controller keeps, and is
  reached from the local network through the agent), and the tests of the service on the
  simulated engine, where a Thread device is commissioned over Bluetooth and is handed exactly
  the dataset of the network the radio formed.
- **A real stick.** The simulated radio speaks the same protocol over a pseudo terminal; speed,
  flow control and the firmware of a stick are not part of it.
- **The packet filter** for traffic into the Thread network, which the package does not set up
  (`doc/otbr-package.md`).
