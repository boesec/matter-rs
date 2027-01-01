# Builds

Cargo features decide what is compiled into the binary, so that it contains only what an
installation needs. `matter-rs features` lists what a binary has; a configuration that asks for
something the build does not contain is refused and names the missing feature. The features
themselves are described in [ARCHITECTURE.md](../ARCHITECTURE.md#9-cargo-features).

## The named builds

| Build | `cargo build --release` with | Contains | For |
|---|---|---|---|
| Full bridge | nothing (the default features) | The bridge with Matter groups, the MQTT adapter with TLS, the Zigbee2MQTT import, journal and JSON logging, schema export | Bringing the devices of an MQTT broker into Matter ecosystems |
| Minimal bridge | `--no-default-features --features role-bridge` | The bridge alone: no adapter | A base for small systems. As it stands it has no source of devices, see [below](#a-bridge-without-a-source-of-devices) |
| Bridge with programs | `--no-default-features --features role-bridge,adapter-process` | The bridge and the process adapter: no MQTT | Devices that a program of your own brings, in any language; see [process-adapter.md](process-adapter.md) |
| Controller | `--features role-controller` | The full bridge and the controller | A controller whose devices are also shown on MQTT |
| Minimal controller | `--no-default-features --features role-controller` | The bridge and the controller: no MQTT, no adapter, no journal or JSON logging, no schema export | A controller for devices on the IP network that needs no broker |

The management API (`mgmt-api`), the web UI (`ui`), Bluetooth (`ble`), the Wi-Fi of the
machine (`host-wifi`), a lent Bluetooth radio (`ble-proxy`), Thread networks (`thread`), a Thread radio of the machine (`thread-radio`) and
the process adapter (`adapter-process`) and updates of the service itself over Matter
(`self-update`, see [self-update.md](self-update.md))
are part of no other build; add them to the feature list of any build that needs them.
Bluetooth goes with either controller build (`--features role-controller,ble`): the controller
then also finds new Wi-Fi devices over the Bluetooth service of Linux and gives them their
network, see [Bluetooth](controller.md#bluetooth). It and the Thread radio are the only parts that bring D-Bus code,
1.0 to 1.3 MB of binary depending on the target; the [release packages](#release-packages) have
both, and a lent radio too. With Bluetooth the node can also advertise itself while its machine has no network
(`bluetooth.advertise`), and with `host-wifi` on top (`--features host-wifi`, which brings `ble`)
the commissioner that pairs it there sets up the Wi-Fi of the machine through NetworkManager or
`wpa_supplicant`, see
[A machine without a network](pairing-over-bluetooth.md). That feature brings
no dependency `ble` does not have; the release packages have it, and it does nothing without
`host_wifi` in the `[bluetooth]` section.
A controller that runs where there is no Bluetooth, in a container for example, borrows the
radio of a machine next to the new device instead (`--features role-controller,ble-proxy`,
see [A radio on another machine](controller.md#a-radio-on-another-machine)); that feature
brings the management API with WebSockets and no D-Bus code, and goes together with `ble`.
Thread networks go with a controller build that has Bluetooth
(`--features role-controller,ble,thread`): the controller then keeps the datasets of Thread
networks and gives them to devices that join one, see
[Thread networks](controller.md#thread-networks). The feature brings no radio, no Thread stack
and no dependency the controller does not have already; the release packages have it, as part
of the Thread radio below.
A Thread radio of the machine itself goes on top of that
(`--features role-controller,ble,thread-radio`, which brings `thread`): with a radio stick and
the border router agent of the package [`matter-rs-otbr`](otbr-package.md) beside the
service, the controller forms a Thread network of its own or joins one, see
[A Thread radio of this machine](controller.md#a-thread-radio-of-this-machine). It brings the
D-Bus client that `ble` brings and no further dependency; the release packages have it, and
it does nothing without a `[thread]` and a `[thread.radio]` table.
The process adapter is left out on purpose: with it, the configuration can name a program for the
service to start. The sizes of the builds are kept within the budgets
of [`footprint.toml`](../footprint.toml).

## Release packages

The `.deb`, the tarball and the [container image](../packaging/container/Dockerfile) are built
with the default features and `role-controller,ble,host-wifi,ble-proxy,thread-radio,self-update`:

```sh
cargo build --release --features role-controller,ble,host-wifi,ble-proxy,thread-radio,self-update
```

A release has them for three architectures, as the package manager names them: `amd64`
(x86_64), `arm64` (aarch64) and `armhf` (32-bit ARM with hard float, ARMv7 or newer; target
`armv7-unknown-linux-musleabihf`). ARMv6 boards (Raspberry Pi 1, Zero, Zero W) are not
supported, although their system calls itself `armhf` too: the `armhf` package refuses to
install there, before anything is unpacked. The tarball has no such check. The optional package
[`matter-rs-otbr`](otbr-package.md) exists for `amd64` and `arm64` only.

So a package contains the full bridge, the controller, Bluetooth, the setting up of the
machine's Wi-Fi by a commissioner, lent Bluetooth radios and the
management API they come in through, Thread networks and the support for a Thread radio of the
machine; it does not contain the web UI or the process adapter. An
installation runs as a bridge until its configuration says `mode = "controller"`, and Bluetooth
is used only with a `[bluetooth]` section; the network of the machine is looked at and changed
only with `host_wifi` in it. The management API is off until there is a
`[management]` section with `enabled = true` (see [mgmt-api.md](mgmt-api.md)), and no machine
can lend its radio without a `[bluetooth.proxy]` table and `matter-rs nodes radio open`
([A radio on another machine](controller.md#a-radio-on-another-machine)). Thread networks are
kept only with a `[thread]` section ([Thread networks](controller.md#thread-networks)), and the
service asks a border router agent only with a `[thread.radio]` table. Installing or updating a
package starts no agent, enables no further unit and needs no further package. The `.deb` and
the tarball also carry the update helper `matter-rs-update` and its two units, for
[updates of the service itself over Matter](self-update.md): the watch for images is not
enabled, and nothing is asked or installed until root runs `matter-rs-update enable` and the
configuration has `[self_update] enabled = true`. The container image has no helper; it is
replaced, not updated. They are built with the Cargo profile `release`, which prefers speed to size, and the
release workflow refuses a binary of more than 30,000,000 bytes, and an update helper of more
than 2,000,000.

What the system has to provide:

- **Root certificates** (`ca-certificates`): the controller fetches the attestation roots over
  HTTPS. The `.deb` recommends the package and the container image contains it.
- **Bluetooth**, only for commissioning over it: BlueZ (`apt install bluez`) and the D-Bus
  policy that lets the service user talk to it, which the `.deb` installs and the tarball
  carries. Inside a container no adapter is visible, see [Bluetooth](controller.md#bluetooth);
  the controller there uses a [lent radio](controller.md#a-radio-on-another-machine), which
  needs none of this.
- **NetworkManager and polkit**, only for a machine whose Wi-Fi a commissioner sets up
  (`bluetooth.host_wifi`): the `.deb` installs the polkit rule
  `/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules`, which lets the service user, and nobody
  else, scan for Wi-Fi networks and make and switch connections in NetworkManager; the tarball
  carries the file. The rule is on every machine the package is installed on, and the service
  uses it only where its configuration asks for it. How to take the rights away is described
  under [A machine without a network](pairing-over-bluetooth.md).
- **`wpa_supplicant` with its D-Bus interface**, for the same on a machine without
  NetworkManager: the `.deb` installs the bus policy
  `/usr/share/dbus-1/system.d/matter-rs-wifi.conf`, which lets the service user, and nobody
  else, make the seven calls to `wpa_supplicant` the service makes; the tarball carries the
  file, the example that takes the right away, and a drop-in that gives Debian's
  `wpa_supplicant@.service` its D-Bus interface. What the policy allows beyond what the
  service does is listed in the same place.
- **A Thread radio**, only for a radio stick of the machine itself: the package
  [`matter-rs-otbr`](otbr-package.md) with the border router agent, its unit and the D-Bus
  policy for it. It is installed by itself where it is wanted; `matter-rs` neither requires nor
  recommends it. See
  [A Thread radio of this machine](controller.md#a-thread-radio-of-this-machine).

**Not in the container: a Thread radio.** The image has the feature, but no border router agent,
no system D-Bus, no access to a serial device and none of the rights an agent needs, and it is
not given them. A configuration with `[thread.radio]` starts there as everywhere and reports
the radio as unusable (`bus-unreachable`); everything else runs. In a container, reach Thread
devices through a border router that is already there
([Thread networks](controller.md#thread-networks) keeps the dataset that new devices are
given), or install the packages on the machine that has the stick.

## Groups

The default build has the feature `groups`: the lights and plugs of the bridge serve the Groups
cluster, which the Matter device library makes mandatory for them, and a controller can put
them into a group and switch the group with one message. The two minimal builds leave it out;
add `--features groups` to have it there, or build the defaults without it by listing the
other default features. `matter-rs features` says whether a binary has it.

What to know before relying on it:

- **Port 5540.** A controller sends a message for a group to a multicast address and always to
  UDP port 5540, because it does not know the members and so not their ports. A node on another
  port (`[network] port`) serves the cluster and keeps its groups, but no group message reaches
  it; the service says so once in its log when the first group is joined.
- **128 devices of one bridge in a group.** The engine's group table holds at most 128
  endpoints of the node in one group, and 32 groups for each fabric. A controller that adds
  one more device to a group gets `ResourceExhausted` for it. Each fabric has room for 5 group
  key sets, or 32 in a build with `role-controller`, whose own controller gives every group a
  key of its own. The tables take about 200 KB of memory for the 16 fabrics a node can join,
  used or not, and about 230 KB with `role-controller`.
- **Messages with and without header privacy are read.** The controllers built on the
  connectedhomeip SDK and matter.js obfuscate the header of every group message; the bridge
  reads those and the ones sent in the clear. The bridge sends no group messages; the
  [controller](controller.md#groups) sends its own with header privacy.
- **An update announces the cluster.** A bridge that is updated from a build without groups
  comes back with the Groups cluster on its lights and plugs and a higher
  `ConfigurationVersion`; its fabrics, and everything stored for them, stay as they are.
- **Group keys are secrets.** They are stored with the fabric in the state directory and are
  never logged by the service; see the warning at `engine_level` in the configuration
  reference before raising the engine's own log level.

## The minimal controller

```sh
cargo build --release --no-default-features --features role-controller
```

It joins devices that are on the IP network. It holds a fabric of its own, commissions devices
into it, keeps their values, and bridges the parts that are switched on to the ecosystems the
node is paired with. It links no MQTT and no D-Bus library.

Set the mode in the configuration, before the first table header, and keep the `[bridge]`
section that `matter-rs init` writes: controller mode is the bridge and more.

```toml
mode = "controller"
```

It is operated with the command line, on the machine of the service, through a local socket in
the state directory (Unix only; on Windows use a build with `mgmt-api`):

```sh
matter-rs run --config config.toml
matter-rs nodes status
matter-rs nodes discover
matter-rs nodes commission --label "Hall light"   # asks for the pairing code
matter-rs nodes list
matter-rs nodes show 2
matter-rs nodes expose 2 --bridge all             # bridge it on to the paired ecosystems
matter-rs nodes remove 2
```

The options that concern MQTT (`--topic`, `--no-mirror`, `--read-only`) are kept with the node
but have no effect in this build. Every command is described in
[The controller](controller.md#operating-it-matter-rs-nodes).

## A bridge without a source of devices

A bridge takes its devices from adapters, and in controller mode from the controller. A bridge
with neither, because no adapter is configured or the build has none, starts and runs as usual
and says once at the start, as a warning in the log, that it has no source of devices.

An adapter need not be the MQTT adapter: the minimal bridge with the process adapter
(`--no-default-features --features role-bridge,adapter-process`) and an `[adapters.<id>]` table
of kind `process` is a bridge with a source, and says nothing of the kind.
