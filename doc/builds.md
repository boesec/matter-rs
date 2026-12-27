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

The management API (`mgmt-api`), the web UI (`ui`) and the process adapter (`adapter-process`)
are part of no other build; add them to the feature list of any build that needs them. The
process adapter is left out on purpose: with it, the configuration can name a program for the
service to start. The sizes of the builds are kept within the budgets
of [`footprint.toml`](../footprint.toml).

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
