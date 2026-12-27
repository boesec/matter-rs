# Builds

Cargo features decide what is compiled into the binary, so that it contains only what an
installation needs. `matter-rs features` lists what a binary has; a configuration that asks for
something the build does not contain is refused and names the missing feature. The features
themselves are described in [ARCHITECTURE.md](../ARCHITECTURE.md#9-cargo-features).

## The named builds

| Build | `cargo build --release` with | Contains | For |
|---|---|---|---|
| Full bridge | nothing (the default features) | The bridge, the MQTT adapter with TLS, the Zigbee2MQTT import, journal and JSON logging, schema export | Bringing the devices of an MQTT broker into Matter ecosystems |
| Minimal bridge | `--no-default-features --features role-bridge` | The bridge alone: no adapter | A base for small systems. As it stands it has no source of devices, see [below](#a-bridge-without-a-source-of-devices) |
| Bridge with programs | `--no-default-features --features role-bridge,adapter-process` | The bridge and the process adapter: no MQTT | Devices that a program of your own brings, in any language; see [process-adapter.md](process-adapter.md) |
| Controller | `--features role-controller` | The full bridge and the controller | A controller whose devices are also shown on MQTT |
| Minimal controller | `--no-default-features --features role-controller` | The bridge and the controller: no MQTT, no adapter, no journal or JSON logging, no schema export | A controller for devices on the IP network that needs no broker |

The management API (`mgmt-api`), the web UI (`ui`), Bluetooth (`ble`) and the process adapter (`adapter-process`)
are part of no other build; add them to the feature list of any build that needs them.
Bluetooth goes with either controller build (`--features role-controller,ble`): the controller
then also finds new Wi-Fi devices over the Bluetooth service of Linux and gives them their
network, see [Bluetooth](controller.md#bluetooth). It is the only part that brings D-Bus code,
1.0 to 1.3 MB of binary depending on the target; the release packages are built without it. The
process adapter is left out on purpose: with it, the configuration can name a program for the
service to start. The sizes of the builds are kept within the budgets
of [`footprint.toml`](../footprint.toml).

## Groups

With the feature `groups` (`cargo build --release --features groups`) the lights and plugs of
the bridge serve the Groups cluster, which the Matter device library makes mandatory for them:
a controller can put them into a group, and a command for the group switches every member.
`matter-rs features` says whether a binary has it.

**It is off by default, and not ready for daily use.** The controllers of today (chip-tool and
everything built on the connectedhomeip SDK, and matter.js) send every group message with
header privacy, and the Matter engine does not read such messages yet. A bridge with the
feature takes groups from these controllers, keeps them over restarts and lists them, but a
command for a group does not reach it. A group message without header privacy switches the
group. The default will change when the engine reads both.

What else to know:

- **Port 5540.** A controller sends a message for a group to a multicast address and always to
  UDP port 5540, because it does not know the members and so not their ports. A node on another
  port (`[network] port`) serves the cluster and keeps its groups, but no group message reaches
  it; the service says so once in its log when the first group is joined.
- **Five devices of one bridge in a group.** The engine's group table holds at most 5 endpoints
  of the node in one group, 32 groups and 5 group key sets for each fabric. A controller that
  adds a sixth device to a group gets `ResourceExhausted` for it. A larger group has to be split
  on the controller's side until the engine's table grows.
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
