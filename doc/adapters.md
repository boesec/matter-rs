# Writing an adapter

An adapter brings devices from somewhere else (an MQTT broker, a serial bus, a cloud API) into
the matter-rs bridge and carries the commands of Matter controllers back out. This guide explains
what an adapter is, the contract it implements, how it is wired into the configuration, how the
supervisor runs it and how to test it. Every code block compiles against the current crates.

The crates involved:

| Crate | What you use from it |
|---|---|
| `matter-rs-adapter-api` | The contract: `Adapter`, `AdapterContext`, `AdapterFactory`, `Health`, `Error`, `DeviceDefinition`, `NodeState`; the `Supervisor` and the mock adapter for tests |
| `matter-rs-bridge` | The typed device API: `DeviceSpec`, `DeviceKind`, `Attribute`, `InitialValues`, `DeviceHandle`, `DeviceCommand`, `DeviceEvent` |
| `matter-rs-engine` | Values and ids (`Value`, `ClusterId`), `Secret<T>` for anything that must not be logged, the fake engine for tests |

An adapter crate is named `matter-rs-adapter-<name>`, lives in `crates/adapter-<name>`, depends
on the three crates above and on nothing above them, and is compiled into the service by the
Cargo feature `adapter-<name>`. Adapters are never loaded at run time.

This guide is about adapters written in Rust. An adapter in another language is a program that
the process adapter starts and talks to over JSON lines; its contract is
[process-adapter.md](process-adapter.md).

## 1. The model

- **Instances.** One adapter kind can run several times, each with its own configuration: every
  `[adapters.<instance>]` table of the configuration file is one instance. The instance knows
  itself as an `AdapterId { kind, instance }`.
- **The adapter owns a task.** `Adapter::run` consumes the adapter and returns a future; the
  supervisor drives that future in a tokio task of its own. Inside, the adapter connects, adds
  its devices, loops over incoming values and commands, and returns when it is asked to stop.
- **Devices belong to the adapter that added them.** Commands for a device reach only that
  adapter; another adapter cannot touch it.
- **Failure is isolated.** An error, a panic or a hang in one adapter never delays another. A
  failed adapter's devices are marked unreachable at once; the adapter is rebuilt from its
  factory and restarted with exponential backoff (1 s, 2 s, 4 s, ... up to 5 min, reset after 10
  minutes of running). A configuration error is final: the supervisor shows the instance as
  failed and does not retry.

## 2. The trait and the context

```rust
use matter_rs_adapter_api::{Adapter, AdapterContext, BoxFuture, Error, Health};

struct Nothing;

impl Adapter for Nothing {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            // Connect, add devices, then serve until the host asks to stop.
            ctx.set_health(Health::Healthy);
            ctx.shutdown().await;
            Ok(())
        })
    }
}
```

`AdapterContext` is `Clone + Send + Sync`; hand clones to the tasks you spawn. It offers:

| Method | Purpose |
|---|---|
| `instance()` | The `AdapterId` of this instance, for log lines |
| `devices()` | The `DeviceRegistrar`: `add`, `remove`, `forget`, `get`, `keys`, `definitions()`, the devices the configuration defines for this instance, and `all_added()`, which says that you are through with them (section 4) |
| `node()` | The node: `identity()` (vendor and product id, when the host gives them) and `state()`, a `NodeStateWatch` on its commissioning state (section 4) |
| `commissioning()` | The `CommissioningControl`: `open(duration)` and `close()` pass a request for the node's commissioning window on to the host (section 4) |
| `controlled()` | With the feature `role-controller`: the devices a controller in the same service commissioned, `None` in a bridge (section 8) |
| `statistics()` | What the service counts about itself (`ServiceStatistics`): uptime, fabrics, endpoints and their limit, controlled devices, healthy adapters. Numbers only, so an adapter may publish them; a count that is not known is `None`. Counted anew at every call |
| `commands()` | The `CommandStream`: `next().await` yields the next `CommandEvent` for one of your devices, `None` after shutdown |
| `set_health(Health)` | Report `Starting`, `Healthy`, `Degraded(reason)` or `Failed(reason)` |
| `shutdown()` | A future that resolves when the host asks you to stop; `is_shutting_down()` is the same as a flag |

Logging goes through the `log` facade; the service installs the logger. Never log a password, a
token or a passcode: keep them in `Secret<T>` from `matter-rs-engine`, whose `Display` and
`Debug` print `[REDACTED]`, and the same holds for error messages you return.

### Rules

1. **Never block.** Your future shares an executor thread with the bridge's event pump and other
   adapters. Use asynchronous I/O; move a blocking library to `tokio::task::spawn_blocking` or a
   thread of your own.
2. **Honour shutdown.** When `ctx.shutdown()` resolves, close your connections and return
   `Ok(())` promptly. After the stop timeout (10 s by default) the supervisor aborts you.
3. **Every value comes from the device.** The bridge invents no attribute value: `add` needs an
   initial value for every attribute the device kind requires, and you report changes with
   `DeviceHandle::set`. If the device is unreachable, say so with `set_reachable(false)`.
4. **Return errors you cannot recover from.** `Err(Error::Connection(..))` makes the supervisor
   mark your devices unreachable and restart you with backoff; `Err(Error::Config(..))` means the
   configuration is unusable and you are not retried. A connection you can restore yourself is
   better reported as `Health::Degraded` while you reconnect.
5. **State lives in `self` or in the device.** A restarted adapter is a new instance built by the
   factory; it adds its devices again (same keys, same endpoint numbers) and resyncs their values
   from the device.

## 3. Devices, values and commands

A device is a `DeviceSpec`: a stable `DeviceKey` (the id of its `[devices.<id>]` section, unique
across the configuration), a name and one or more parts, each a `DeviceKind`. The kinds of the
first release are lights (on/off, dimmable, colour temperature, extended colour), the on/off plug,
contact, temperature, humidity, pressure, light and occupancy sensors, the generic switch, the
window covering and the thermostat; the rustdoc of `DeviceKind` lists their clusters and the
attributes you must supply. A part may switch optional features of its kind on with
`PartSpec::with_feature` (a window covering that knows its position, or has a tilt; a thermostat
that heats, cools, has an auto mode, and the system modes a controller may write). A thermostat
must name at least heating or cooling, and supplies the limits of each setpoint it has: the
bridge refuses a write outside them and never invents them.

```rust
use matter_rs_bridge::{
    Attribute, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Layout, PartSpec,
};
use matter_rs_engine::Value;

// A dimmable light: on/off and level are required.
let lamp = DeviceSpec::single(DeviceKey::new("lamp").unwrap(), "Lamp", DeviceKind::DimmableLight);
let lamp_values = InitialValues::new()
    .value(Attribute::OnOff, false)
    .value(Attribute::CurrentLevel, Value::U8(10));

// A composed device: a power strip with two sockets and a temperature sensor. Part indexes are
// 0, 1, 2 in this order.
let strip = DeviceSpec {
    key: DeviceKey::new("strip").unwrap(),
    name: "Power strip".into(),
    parts: vec![
        PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Left"),
        PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Right"),
        PartSpec::new(DeviceKind::TemperatureSensor),
    ],
    layout: Layout::Composed,
};
let strip_values = InitialValues::new()
    .with(0, Attribute::OnOff, false)
    .with(1, Attribute::OnOff, true)
    .with(2, Attribute::Temperature, Value::I16(2150));
assert!(strip.is_composed());
assert_eq!(lamp_values.get(0, Attribute::CurrentLevel), Some(&Value::U8(10)));

// The same strip as one bridged device per part: no parent endpoint, each part named after the
// device and its label (or its own name) and with a unique id of its own.
let split = DeviceSpec { layout: Layout::Split, ..strip.clone() };
assert!(split.is_split());
assert_eq!(split.endpoint_count(), 3);
assert_eq!(split.part_name(0).as_deref(), Some("Power strip Left"));
```

The layout changes only what controllers see. The adapter adds, reports and receives commands
for a split device exactly as for a composed one: one key, part indexes, one `set_reachable`
that the bridge applies to every part. A controller's rename of one part arrives as
`Rename(label)` with that part's index in `CommandEvent::part`; a rename of a composed or single
device has no part.

`ctx.devices().add(spec, initial).await` returns a `DeviceHandle`. The bridge keeps the
specification for as long as the device is added. An adapter that keeps it as well passes an
`Arc<DeviceSpec>` and shares it with the bridge instead of handing over a copy; `add` takes
either. The handle:

- `set(part, attribute, value)` reports a new value; the bridge checks type and range and
  notifies subscribed controllers.
- `set_reachable(bool)` toggles the `Reachable` flag controllers show as "unavailable".
- `set_name(name)` gives the device another name while it stays on the node; see below.
- `emit(part, event)` reports switch presses (`DeviceEvent::InitialPress`, `ShortRelease`, ...)
  for a generic switch.
- `value(part, attribute)` reads what the bridge currently serves, for a resync after restart.
- `awaited()` lists the attributes added as unknown (see below) that still have no value.

A device that is only called differently from now on needs no second `add`: `set_name` changes
its `NodeLabel` in place and tells the subscribed controllers, without taking an endpoint off the
node. The name follows the rules of `DeviceSpec::name` (at most 32 characters); in the split
layout the parts without a `name` of their own are called after it. **A name a controller wrote
goes before the adapter's**, whether the adapter adds the device again with another name or calls
`set_name`: the controller's name stays, also over a restart, until the device is forgotten or
the node is reset. In the split layout that holds for each part on its own. The bridge does not
store the adapter's name; after a restart it is the one the device is added with.

A source does not always know a device's state when the adapter adds it (a broker that keeps no
retained state, for example). Supply such an attribute with
`InitialValues::unknown(part, attribute, stand_in)` instead of inventing a value. For an
attribute the kind requires, the bridge then serves null when the attribute may be null; else
the value your adapter reported last, which the bridge remembers in the state directory across
restarts for exactly these attributes; else `stand_in`, which is no value of the device. In the
last case the attribute is listed by `awaited()`, and your adapter keeps the device unreachable
until the list is empty, that is until it has reported a value with `set`.

Commands arrive on `ctx.commands()` as `CommandEvent { key, part, command, confirmation }`;
`confirmation` is `None` unless the device is in confirm mode (see below). The typed variants
of `DeviceCommand` carry *target values*: the bridge has already set the attributes and answered
the controller, and tells you what the device should do now: `SetOnOff { on }`, `SetLevel {
level, transition, on_off }`, `SetColorTemperature { mireds, transition }`, `SetHue`,
`SetSaturation`, `SetHueAndSaturation`, `SetColorXy`, `SetHeatingSetpoint { temperature }`,
`SetCoolingSetpoint { temperature }`, `SetSystemMode { mode }`, `Identify { duration }`,
`TriggerEffect`, `Rename(label)`, `Written { attribute, value }`. Two variants still wait for an
answer, because they concern clusters the bridge does not interpret (the `extra_clusters` of a
part): `Raw { cluster, command, payload, response }` and `Write { attribute, value, response }`.
Answer them through the `ResponseHandle` (`succeed()`, `fail(status)`, `respond(response)`);
an unanswered one is answered `Failure` by the bridge after its response timeout. The enum is
`#[non_exhaustive]`: always keep a `_ => {}` arm.

#### Commands for a group

A controller can put lights and plugs into a Matter group and switch the group with one
message (builds with the feature `groups`). Your adapter does nothing for it and cannot tell
the difference: the node keeps the membership, and a command for a group arrives as one
ordinary `CommandEvent` for each member device, all of them at once. Nobody waits for an answer
to a group message, so a device that is slow, or in confirm mode and never confirms, holds up
no other member; its own state changes when it confirms, as always.

#### Confirm mode: answering only what the device took

Answering first is fast, but a controller then hears `Success` for a command that never reached
the device: a dead source, a lost broker connection, a device that refuses. An adapter that can
tell when a device took a command may offer *confirm mode* per device: add the device with
`DeviceOptions::new().with_confirm_commands(true)` (`ctx.devices().add_with(spec, initial,
options)`). Its typed commands that ask the device to do something
(`DeviceCommand::confirmable()`, every typed variant except `Rename` and `Written`) then arrive
with `CommandEvent::confirmation: Some(Confirmation)`, and the bridge has neither answered nor
set anything yet. The controller waits until you:

- call `confirmation.confirm()` once the device showed that it took the command: the bridge
  sets the target values and answers `Success`. A request that became several commands (a
  setpoint that moves the other one with it) hands each its own confirmation; it succeeds when
  all of them are confirmed (`confirm()` returns `None` until the last).
- call `confirmation.fail(status)` when the device cannot take it: the controller gets `status`
  and nothing changes.

Dropping the confirmation, or letting the bridge's response timeout pass
(`confirmation.timeout()`, 3 seconds by default), answers `Failure` without any change; a late
`confirm()` returns an error. The supervisor answers `Failure` at once, without your adapter
seeing the command, when the device is unreachable or your adapter does not run. A command you
have no way to check should be confirmed at once, so that the device behaves as without the
mode.

The trade-off is yours to document for your users: confirm mode makes a controller wait for
every command as long as the device needs to show it, and turns a slow or silent source into
failed commands, in exchange for answers that say what happened. Keep the default off unless
your source reliably reports what it did. The MQTT adapter's rules are in `doc/mqtt.md`
(`confirm_commands`).

A controller needs the Operate privilege to write an attribute, or Manage where the Matter
specification asks for it (`SystemMode`, `StartUpOnOff`, the setpoint limits, `NodeLabel`, ...);
the node checks the privilege before a write reaches the bridge or your adapter. The bridge
declares Manage for the clusters it serves. For an extra cluster, list the attributes whose
writes need Manage in its `manage_writes`; the others are written with Operate.

A part may also carry further device types beside the one of its kind
(`PartSpec::with_device_type`), for a device that is two things on one endpoint, such as a plug
that is an Electrical Sensor too. The bridge lists them in the endpoint's Descriptor after the
kind's own; the clusters such a device type requires are extra clusters of the part, with
`Attribute::Raw` values and `DeviceEvent::Raw` events that you provide. The kind's own device
type and Bridged Node cannot be listed, nor one device type twice.

## 4. The factory and the configuration

Every adapter crate implements `AdapterFactory` once. The configuration crate composes one enum
of adapter sections, tagged by `kind`, with one variant per adapter compiled in; the variant
carries your `Config` type, so it needs serde's `Deserialize` and schemars' `JsonSchema`. The
service calls `build` for every `[adapters.<instance>]` table of your kind, at start and again
before every restart, so `build` must be cheap and must open no connection.

```rust
use matter_rs_adapter_api::{Adapter, AdapterContext, AdapterFactory, AdapterId, BoxFuture, Error, Health};

/// The keys of `[adapters.<instance>]` besides `kind`.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the devices come from.
    pub url: String,
    /// How often to poll, in seconds.
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    30
}

pub struct Poller {
    config: Config,
}

impl Adapter for Poller {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            log::info!("{} polls {} every {} s", ctx.instance(), self.config.url, self.config.interval);
            ctx.set_health(Health::Healthy);
            ctx.shutdown().await;
            Ok(())
        })
    }
}

pub struct PollerFactory;

impl AdapterFactory for PollerFactory {
    const KIND: &'static str = "poller";
    type Config = Config;

    fn build(_id: AdapterId, config: Config) -> Result<Box<dyn Adapter>, Error> {
        if config.interval == 0 {
            return Err(Error::Config("interval must be at least 1 second".into()));
        }
        Ok(Box::new(Poller { config }))
    }
}

let config: Config = toml::from_str("url = \"http://example.invalid\"").unwrap();
assert_eq!(config.interval, 30);
assert!(PollerFactory::build(AdapterId::new(PollerFactory::KIND, "main"), config).is_ok());
```

The matching section of the configuration file:

```toml
[adapters.main]
kind = "poller"
url = "http://example.invalid"
interval = 60
```

### Devices from the configuration, and the node

Some adapters define their devices themselves (a discovery protocol, a fixed device as in
section 7); others are told by the configuration which devices to serve. A `[devices.<id>]` table
names its adapter instance, a kind (or parts) and a label, plus a `mapping` that only that
adapter kind understands. The service hands these tables to the instance as a list of
`DeviceDefinition { key, name, parts, layout, settings }` with its context:
`ctx.devices().definitions()`. Key, label, parts (each with its kind, `label` and `name`) and
layout are typed; pass the layout and the part names on to the `DeviceSpec`. The mapping travels in
`DeviceSettings`, an opaque carrier the adapter reads back with its own type. `get::<T>()` gives
`Option<&T>`; `require::<T>(&key)` turns a missing or wrongly typed value into
`Error::Config` naming the device, so the supervisor marks the instance failed instead of
restarting it. Every restart gets the same list, until the configuration is reloaded.
The value lives in an `Arc` that the host, the supervisor and the adapter share:
`get_shared::<T>()` and `require_shared::<T>(&key)` give that `Arc<T>` to an adapter that keeps
the value while it runs, and a host that keeps the value itself builds the settings with
`DeviceSettings::shared(arc)`, so that a device's settings are on the heap once.
Definitions are only a description: the adapter still adds each device itself, so that it can
report its initial values.

**Say when you are through.** Call `ctx.devices().all_added()` as soon as every definition is
added or refused, before you wait for a connection or anything else. A node that starts
commissioned answers no controller until then: controllers know its devices from before the
restart, and one that is shown only some of them may take the others for removed, with their
rooms and names. So add your devices first, unreachable if you know nothing of them yet, and
connect afterwards. An adapter that has definitions and never makes the call delays every start
of the node by the time limit (section 5). The call is about the start only; devices come and go
at any time after it.

**Devices that change while the adapter runs.** The service can reload its configuration
(`SIGHUP`, or the management API). When the devices of an instance differ afterwards and its own
section does not, the supervisor has two ways to bring the new list to the adapter:

- By default it stops the adapter and starts a fresh one with the new list. That needs nothing
  from the adapter, but every device of the instance is unreachable until the new run has added
  it again, and controllers see the endpoints go and come back.
- An adapter that calls `ctx.devices().watch_definitions()` instead of `definitions()` says that
  it applies changes itself. The call returns the current list and a stream; `next().await` on
  the stream yields a `DeviceChange { added, changed, removed }` per reload, and `None` once the
  host asked the adapter to stop. Devices the change does not name are not touched, which is the
  point: no endpoint change, no report, no new subscription for them.

What to do with a change: add every device in `added`; add every device in `changed` again with
its new specification (`add` replaces a device of the same key and keeps its endpoint numbers),
or, where only the name differs, call `set_name` on the handle you have;
and drop what you keep for the keys in `removed` (subscriptions, timers). The supervisor has
forgotten the removed devices already: their endpoints, numbers and persisted values are gone
and they no longer belong to your instance, so a value you still report for one fails with
`UnknownDevice`, which you ignore. A device of the change that you cannot serve is reported
through your health, as at the start; keep serving the others.

```rust
use matter_rs_adapter_api::{AdapterContext, DeviceChange, Error};

async fn serve(ctx: AdapterContext) -> Result<(), Error> {
    let (definitions, mut changes) = ctx.devices().watch_definitions();
    for definition in definitions.iter() {
        // Add the device and whatever you need to follow it.
        let _ = definition;
    }
    ctx.devices().all_added();
    let mut shutdown = ctx.shutdown();
    loop {
        tokio::select! {
            () = &mut shutdown => return Ok(()),
            change = changes.next() => {
                let Some(DeviceChange { added, changed, removed }) = change else {
                    return Ok(());
                };
                // Stop following `removed`, add `added`, add `changed` again.
                let _ = (added, changed, removed);
            }
        }
    }
}
# fn main() {}
```

`ctx.node()` tells the adapter about the node it feeds: `identity()` and `state()`. The state is
`Option<NodeState { commissioned, window_open, fabric_count }>`, `None` while the node is not
running; `current()` reads it, `changed().await` waits for the next change. The supervisor reads
it from the bridge before the adapters start and again after every commissioning or fabric
event, so the adapter needs no wiring of its own.

```rust
use matter_rs_adapter_api::{Adapter, AdapterContext, BoxFuture, Error, Health};
use matter_rs_bridge::{Attribute, DeviceSpec, InitialValues, PartSpec};

/// The per-device part of this adapter's mapping: where the device sits on the bus.
pub struct BusAddress(pub u8);

pub struct Bus;

impl Adapter for Bus {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            for definition in ctx.devices().definitions().iter() {
                let BusAddress(address) = definition.settings.require::<BusAddress>(&definition.key)?;
                log::info!("{}: {} at bus address {address}", ctx.instance(), definition.key);
                let spec = DeviceSpec {
                    key: definition.key.clone(),
                    name: definition.name.clone(),
                    parts: definition.parts.iter().map(|part| PartSpec::new(part.kind)).collect(),
                    layout: definition.layout,
                };
                // Read the real value from the device here; this sketch assumes a light that is off.
                ctx.devices().add(spec, InitialValues::new().value(Attribute::OnOff, false)).await?;
            }
            ctx.devices().all_added();
            ctx.set_health(Health::Healthy);

            if let Some(identity) = ctx.node().identity() {
                log::info!("bridging for vendor {:#06x}", identity.vendor_id);
            }
            let mut node = ctx.node().state();
            let mut shutdown = ctx.shutdown();
            loop {
                tokio::select! {
                    () = &mut shutdown => return Ok(()),
                    state = node.changed() => match state {
                        Some(state) => log::info!("commissioned: {}", state.commissioned),
                        None => log::info!("the node is not running"),
                    },
                }
            }
        })
    }
}
```

**The commissioning window.** A node that is commissioned keeps its commissioning window
closed, and a further controller can only join while one is open. An adapter that receives a
request for that from the outside (a message on a broker, a button on a bus) passes it on with
`ctx.commissioning()`: `open(duration).await` opens a basic window, which uses the node's own
setup code, and `close().await` closes it. The duration is a `WindowDuration`, 180 to 900
seconds (`WindowDuration::from_seconds` refuses anything else, `WindowDuration::DEFAULT` is
900). The host decides: the service opens the window, replacing one that is open, and logs the
request with your instance; a host that offers no control answers
`Error::NoCommissioningControl`. The result reaches you like every other change, through
`ctx.node().state()`. Three rules: make this something the operator switches on in your
configuration, off by default, because it lets whoever can reach your adapter make the node
commissionable; take the duration from the request or use the default, never a longer one;
and never ask for, log or publish a setup code, which is not needed for any of this.

```rust
use matter_rs_adapter_api::{AdapterContext, Error, WindowDuration};

/// A request from the outside: the seconds to open the window for, or `None` to close it.
async fn on_window_request(ctx: &AdapterContext, seconds: Option<u64>) -> Result<(), Error> {
    let control = ctx.commissioning();
    match seconds {
        Some(seconds) => {
            let duration = WindowDuration::from_seconds(seconds)
                .map_err(|refused| Error::Internal(refused.to_string()))?;
            control.open(duration).await
        }
        None => control.close().await,
    }
}
# fn main() {}
```

A host gives the supervisor its control with `Supervisor::set_commissioning_host`; the test
host `testing::RecordingCommissioning` records what your adapter asks for.

The service builds the definitions for an adapter kind from its configuration and checks them
before the node starts, so that a mapping the adapter cannot serve is a start-up error. For a
new kind with configured devices that takes a conversion from the config crate's device tables
to `DeviceDefinition` (the MQTT adapter converts its own `DeviceDefinition` with `Into`) and a
call of `Supervisor::add_with_devices(id, definitions, factory)` instead of `add(id, factory)`.

Wiring the kind into the product takes three small additions outside your crate, described in
the rustdoc of the configuration crate's `adapters` module: a variant `Poller(Config)` of the
adapter config enum behind `#[cfg(feature = "adapter-poller")]`, an entry in the list of known
kinds (so that a build without the feature reports "not compiled in" instead of "unknown
kind"), and the feature `adapter-poller` on the service binary that selects your crate and the
config variant.

## 5. The supervisor

The service runs every instance under one `Supervisor`, built on the bridge:

```rust
use std::sync::Arc;

use matter_rs_adapter_api::{AdapterId, Supervisor, SupervisorOptions, TokioTimer};
use matter_rs_adapter_api::testing::MockControl;
use matter_rs_bridge::{Bridge, Options};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, MemoryStorage, NetworkConfig, NodeIdentity, ProductId, Secret, VendorId,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let fake = FakeEngine::new();
    let identity = NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    };
    // The bridge's response timer must be the runtime's clock.
    let options = Options { timer: Some(Arc::new(TokioTimer)), ..Options::default() };
    let bridge = Bridge::start_with(
        Box::new(fake.clone()), identity, NetworkConfig::default(), Attestation::Test,
        Arc::new(MemoryStorage::new()), options,
    )
    .await
    .unwrap();

    let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
    // One factory closure per instance; a real service calls `YourFactory::build(id, config)`.
    let mock = MockControl::new();
    supervisor.add(AdapterId::new("mock", "demo"), mock.factory()).unwrap();

    let running = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    mock.wait_until_running().await;
    println!("{:?}", supervisor.health());

    supervisor.shutdown();
    running.await.unwrap().unwrap();
}
```

What the supervisor guarantees:

- **One task per adapter**, panics caught; a failed adapter's devices are unreachable before the
  restart timer starts.
- **Restart with backoff** as described in section 1; `health()` shows `Restarting { attempt,
  next_in }` meanwhile, `Failed(reason)` when it gives up on a configuration error, `Stopped`
  when the adapter returned on its own or after shutdown.
- **Routing by ownership**: a command for a device reaches the adapter that added it. While that
  adapter is down, raw commands and writes are answered `Failure`; when its queue is full,
  `Busy`. Typed commands were answered by the bridge already and are dropped, the device shows
  unreachable; those of a device in confirm mode are answered `Failure` (or `Busy`) like raw
  commands, and `Failure` at once when the device is unreachable.
- **Node events** that are not commands (commissioning changes, fabrics added or removed, the
  stop) are available on `events()`.
- **Node information** for every adapter: the identity the host sets with
  `set_node_identity`, and the commissioning state, refreshed from the bridge when the run
  starts and after every commissioning or fabric event (`ctx.node()`, `supervisor.node()`).
- **Device definitions** added with `add_with_devices(id, definitions, factory)` reach every
  run of that instance unchanged (`ctx.devices().definitions()`), until the host changes them.
- **Devices before answers**: a node that starts commissioned answers its controllers, and
  reports to its subscribers, once every adapter with device definitions has called
  `all_added()` or was given up (`Failed`, or returned on its own). An adapter that failed and
  waits for its restart is waited for. After `SupervisorOptions::devices_timeout`, 30 s by
  default, the node answers all the same, and the log names the adapters and the devices that
  are missing. A node that is not commissioned yet waits for nothing. An adapter that knows
  its devices from a source of its own instead of from definitions is added with
  `add_with_own_devices(id, factory)` and waited for in the same way; the adapter that
  bridges the devices of a controller on (section 8) is one.
- **Changes while it runs**, for a host that reloads its configuration. `start_adapter(id,
  definitions, factory)` adds an instance and starts it; `stop_adapter(id)` stops one (stop
  timeout, then abort) and forgets its devices; `restart_adapter(id, definitions, removed,
  factory)` stops one, forgets the devices in `removed` and starts it from the new factory;
  `update_devices(id, definitions, change)` changes the devices of an instance whose own
  configuration stays, live (`DeviceUpdate::Live`) for an adapter that watches its definitions
  and by a restart (`DeviceUpdate::Restarted`) for any other. None of the four touches another
  instance or its devices, a failure of one is the error of that call alone, and they do not
  interleave: a second call waits for the first.
- **Orderly shutdown**: `shutdown()` signals every adapter, waits up to the stop timeout, aborts
  what is left, then stops the bridge; `run()` returns afterwards.

`SupervisorOptions` holds the backoff bounds, the reset period, the stop timeout, the time limit
for the devices and the queue capacities, all with the defaults named above.

## 6. Testing

Test an adapter without a broker and without a Matter network: start a `Bridge` on the
`FakeEngine` of `matter-rs-engine` (feature `testing`), run your adapter under the `Supervisor`,
and play the controller with the fake's hooks: `invoke` sends a command and waits for the
response, `write` writes an attribute, `read` looks at the value the node serves, `add_fabric`
simulates commissioning, `attribute_log` and `event_log` record what the node reported.

The mock adapter (`MockControl`, feature `testing` of `matter-rs-adapter-api`) stands in for an
adapter when the thing under test is the wiring around it: it adds devices, sets values, reports
health, fails, panics or hangs on request, and forwards the commands it receives; it follows the
node's state (`wait_node_state`) and checks the type of its definitions' settings on request
(`require_settings::<T>()`). The supervisor's own tests use it, and so can a service test before
a real adapter exists.

```rust
use std::sync::Arc;

use matter_rs_adapter_api::testing::MockControl;
use matter_rs_adapter_api::{AdapterId, Health, Supervisor, SupervisorOptions, TokioTimer};
use matter_rs_bridge::{Attribute, Bridge, DeviceCommand, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Options};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, ClusterId, CommandId, EndpointId, MemoryStorage, NetworkConfig, NodeIdentity,
    ProductId, Secret, Status, Value, VendorId,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let fake = FakeEngine::new();
    let identity = NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    };
    let bridge = Bridge::start_with(
        Box::new(fake.clone()), identity, NetworkConfig::default(), Attestation::Test,
        Arc::new(MemoryStorage::new()),
        Options { timer: Some(Arc::new(TokioTimer)), ..Options::default() },
    )
    .await
    .unwrap();
    let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
    let mock = MockControl::new();
    supervisor.add(AdapterId::new("mock", "lights"), mock.factory()).unwrap();
    let running = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });

    // The adapter adds a light (endpoint 2) and reports healthy.
    mock.wait_until_running().await;
    let spec = DeviceSpec::single(DeviceKey::new("lamp").unwrap(), "Lamp", DeviceKind::OnOffLight);
    let lamp = mock
        .add_device(spec, InitialValues::new().value(Attribute::OnOff, false))
        .await
        .unwrap();
    mock.report(Health::Healthy);

    // A controller switches it on: the bridge answers, the adapter gets the typed command.
    let on_off = ClusterId::new(0x0006);
    let response = fake.invoke(EndpointId::new(2), on_off, CommandId::new(0x01), Value::Null).await.unwrap();
    assert_eq!(response.status, Status::Success);
    let command = mock.next_command().await.unwrap();
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
    assert_eq!(lamp.value(0, Attribute::OnOff), Some(Value::Bool(true)));

    // The adapter fails: its light is unreachable until the restarted instance adds it again.
    mock.fail(matter_rs_adapter_api::Error::Connection("lost".into()));
    mock.wait_for_ended(1).await;
    mock.wait_for_runs(2).await;
    assert!(!lamp.is_reachable());

    supervisor.shutdown();
    running.await.unwrap().unwrap();
}
```

Use `#[tokio::test(start_paused = true)]` in your tests: the clock advances automatically while
every task waits, so a 5-minute backoff or a 10-second stop timeout costs no real time.

## 7. A complete minimal adapter

A crate `matter-rs-adapter-clock` with one instance type: it adds one contact sensor whose state
flips every `period` seconds, and logs every rename a controller sends. Everything an adapter
needs is here: the config type, the factory, the device, values, commands, health and shutdown.

```rust
use std::time::Duration;

use matter_rs_adapter_api::{Adapter, AdapterContext, AdapterFactory, AdapterId, BoxFuture, Error, Health};
use matter_rs_bridge::{Attribute, DeviceCommand, DeviceKey, DeviceKind, DeviceSpec, InitialValues};

/// `[adapters.<instance>]` with `kind = "clock"`.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The key of the contact sensor the adapter adds.
    pub device: String,
    /// Seconds between two flips of the contact.
    #[serde(default = "default_period")]
    pub period: u64,
}

fn default_period() -> u64 {
    60
}

pub struct ClockFactory;

impl AdapterFactory for ClockFactory {
    const KIND: &'static str = "clock";
    type Config = Config;

    fn build(_id: AdapterId, config: Config) -> Result<Box<dyn Adapter>, Error> {
        let key = DeviceKey::new(config.device.as_str()).map_err(|e| Error::Config(e.to_string()))?;
        if config.period == 0 {
            return Err(Error::Config("period must be at least 1 second".into()));
        }
        Ok(Box::new(Clock {
            key,
            period: Duration::from_secs(config.period),
        }))
    }
}

pub struct Clock {
    key: DeviceKey,
    period: Duration,
}

impl Adapter for Clock {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let spec = DeviceSpec::single(self.key.clone(), "Clock contact", DeviceKind::ContactSensor);
            let contact = ctx
                .devices()
                .add(spec, InitialValues::new().value(Attribute::StateValue, false))
                .await?;
            ctx.set_health(Health::Healthy);

            let mut commands = ctx.commands();
            let mut shutdown = ctx.shutdown();
            let mut ticks = tokio::time::interval(self.period);
            let mut closed = false;
            loop {
                tokio::select! {
                    () = &mut shutdown => return Ok(()),
                    _ = ticks.tick() => {
                        closed = !closed;
                        contact.set(0, Attribute::StateValue, closed).await?;
                    }
                    command = commands.next() => {
                        let Some(command) = command else { return Ok(()) };
                        match command.command {
                            DeviceCommand::Rename(label) => {
                                log::info!("{}: controller renamed {} to {label}", ctx.instance(), command.key);
                            }
                            DeviceCommand::Identify { duration } => {
                                log::info!("{}: identify for {duration:?}", ctx.instance());
                            }
                            _ => {}
                        }
                    }
                }
            }
        })
    }
}

let config: Config = toml::from_str("device = \"clock\"\nperiod = 5").unwrap();
let adapter = ClockFactory::build(AdapterId::new(ClockFactory::KIND, "demo"), config);
assert!(adapter.is_ok());
```

To ship it: add the crate under `crates/adapter-clock`, the feature `adapter-clock` on the
service binary, the config enum variant and the kind entry in the configuration crate, and a test
along the lines of section 6. The architecture document in the repository root lists the layering
rules the dependency test enforces.

## 8. The devices of a controller

Everything above is one direction: an adapter brings devices in. In a service that runs a
controller there is a second one: the Matter devices the controller commissioned are offered
to every adapter, so that an adapter can show them on its side (the MQTT adapter publishes
them as topics). This part of the contract is the module `controlled`, compiled with the
feature `role-controller` of `matter-rs-adapter-api`; an adapter that has no use for it ignores
it and is not concerned.

`ctx.controlled()` is `None` when the host controls no devices, else a `ControlledDevices`
handle, cheap to clone:

| Call | What it gives |
|---|---|
| `is_ready()` | Whether the host has loaded its devices; before that a snapshot may lack devices that exist |
| `snapshot()`, `device(node)` | Every device, or one, as a `ControlledState`: the device, whether it is reachable, and its values by endpoint and attribute |
| `watch()` | The snapshot and a `ControlledChanges` stream, taken in one step: `next().await` yields `Device` (new, or what is fixed about it changed), `Removed`, `Values`, `Event` (a press of a button), `Reachable`, `Update` (its firmware), `Ready`, and `Lagged` when the watcher did not keep up and has to take a new snapshot |
| `set(node, endpoint, &ControlledSet)` | Asks a part for a value (`Value { attribute, value }`) or a window covering to `Open`, `Close` or `Stop`. The call queues the request; the future resolves when the device took it, or with a `SetError` that says why not |
| `install_update(node, version)` | Asks for the firmware `version` to be installed. The future resolves when the update has ended: with `Ok` when the device runs the version, else with a `SetError` |

A `ControlledDevice` has the node id, a `name` for people, a `topic` (one stable name without
`/`, unique among the devices, chosen by the operator or made from the label), the operator's
switches `mirrored` and `set_allowed`, and its `parts`. A part is an endpoint of the device
that maps to one of the bridge's device kinds: `endpoint`, `kind`, `features`, a `label`, and
the attributes of the kind the device serves there. The values are in the bridge's terms
(`Attribute`, `Value`), the same as for the devices an adapter adds, so one table of items
serves both directions. Endpoints that are no part are listed in `not_exposed` with the reason.

A part also says whether its endpoint is an Electrical Sensor (`electrical`): `None`, a
`Sensor` with the three clusters of the device type as the device lists them and the values
each of them needs to be served, or `LeftOut` with the reason the sensor cannot be said for
another node. The values of the sensor's clusters are among the device's values under
`Attribute::Raw(cluster, attribute)`, unchanged, and its events arrive as `Event` changes with
a `DeviceEvent::Raw`. A consumer that only knows the kinds' attributes skips the raw ones.
`ElectricalSensor::served` gives the clusters that can be served completely with the values
known at the moment.

**Firmware.** `ControlledState::update` is `None` for a device that takes no updates (or of which
that is not known), else a `FirmwareUpdate`: what is installed, what was found, what runs and
how the last update ended. `availability` says what is known; `NoInformation` and `Unknown` are not
"up to date" and must not be shown as that. `version_string`, `release_notes`, `reason`, `error` and
`message` are text from outside. An adapter that knows nothing of updates ignores the member and
the change and works as before.

Rules for a consumer:

1. **Honour the switches.** Show a device only when it is `mirrored`. `set` refuses with
   `SetError::ReadOnly` when `set_allowed` is off; do not work around it.
2. **Never echo a `set`.** The new value arrives as a `Values` change when the device reports
   it. What the device refuses never becomes a value.
3. **A value that is absent was never reported; `Value::Null` was reported as null.** Do not
   fill in defaults.
4. **Requests of one device keep their order** when you call `set` in that order; await the
   futures wherever you like. A device that does not answer does not hold up another; when too
   many requests wait for one device, `set` fails with `SetError::Busy`.
5. **Do not log values above `debug`.**
6. **An installation names the version**, the one the person saw. The host installs it only while
   it is the one found for the device. Never turn "install the newest" into a call, and take no
   address or file from your side: there is no way to hand one over.

For tests, a `ControlledHub` is the host's side: `ControlledHub::new()`, `put`, `values`,
`event`, `reachable`, `update`, `remove`, `set_ready`, and `set_host` with a `ControlledHost` that
takes the requests (`install_update` answers "not supported" unless the host implements it); `Supervisor::set_controlled(hub)` hands it to the adapters. The reverse mapping
is `controlled::reverse::describe(structure, lookup)`, which turns the structure of a node into
parts.
