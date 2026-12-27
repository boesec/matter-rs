//! The bridge against the fake engine: numbering, kinds, composed devices, Bridged Device Basic
//! Information, cluster semantics, the device API and isolation.
//!
//! Every test starts its own bridge on a fake engine. A product thread pulls commands with
//! `Bridge::next_command` and forwards them over a channel; the test plays the Matter client
//! with the fake engine's hooks.

use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use matter_rs_bridge::ids::{
    boolean_state, bridged_device_basic_information as bdbi, color_control as cc, identify,
    illuminance_measurement, level_control as lc, occupancy_sensing, on_off, pressure_measurement,
    switch, temperature_measurement, thermostat as th, window_covering as wc,
};
use matter_rs_bridge::numbering::{AGGREGATOR, MAP_KEY, NEXT_KEY};
use matter_rs_bridge::{
    Attribute, Bridge, CommandEvent, DeviceCommand, DeviceEvent, DeviceHandle, DeviceKey,
    DeviceKind, DeviceSpec, Error, InitialValues, Layout, Options, PartFeature, PartSpec,
    SemanticTag, SystemMode, Timer,
};
use matter_rs_engine::testing::{EmittedEvent, FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, AttributeId, BoxFuture, Capabilities, ClusterDescription, ClusterId, CommandId,
    EndpointDescription, EndpointId, MemoryStorage, NetworkConfig, NodeIdentity, ProductId,
    Response, Secret, Status, Storage, StorageError, Value, VendorId, bridged_device,
};

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "bridge-test".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

fn ep(id: u16) -> EndpointId {
    EndpointId::new(id)
}

fn fields(fields: &[(u64, Value)]) -> Value {
    Value::Struct(fields.to_vec())
}

/// A timer the test fires by hand.
#[derive(Clone, Default)]
struct ManualTimer {
    state: Arc<Mutex<(bool, Vec<Waker>)>>,
}

impl ManualTimer {
    fn fire(&self) {
        let wakers = {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            std::mem::take(&mut state.1)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

impl Timer for ManualTimer {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(core::future::poll_fn(move |cx| {
            let mut state = state.lock().unwrap();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1.push(cx.waker().clone());
                Poll::Pending
            }
        }))
    }
}

/// A bridge on a fake engine with a product thread.
struct Harness {
    fake: FakeEngine,
    bridge: Arc<Bridge>,
    storage: Arc<MemoryStorage>,
    commands: Receiver<CommandEvent>,
    product: Option<JoinHandle<()>>,
}

impl Harness {
    fn start() -> Self {
        Self::start_on(Arc::new(MemoryStorage::new()), Options::default())
    }

    fn start_on(storage: Arc<MemoryStorage>, options: Options) -> Self {
        let used = Arc::clone(&storage) as Arc<dyn Storage>;
        Self::start_through(used, storage, options)
    }

    /// Starts the bridge on `used`, which keeps what it is given in `storage`.
    fn start_through(
        used: Arc<dyn Storage>,
        storage: Arc<MemoryStorage>,
        options: Options,
    ) -> Self {
        Self::start_engine(FakeEngine::new(), used, storage, options)
    }

    /// Starts the bridge on the engine `fake`.
    fn start_engine(
        fake: FakeEngine,
        used: Arc<dyn Storage>,
        storage: Arc<MemoryStorage>,
        options: Options,
    ) -> Self {
        let bridge = block_on(Bridge::start_with(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            used,
            options,
        ))
        .expect("the bridge starts");
        let bridge = Arc::new(bridge);
        let (sender, commands) = channel();
        let product = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || {
                while let Ok(command) = block_on(bridge.next_command()) {
                    if sender.send(command).is_err() {
                        break;
                    }
                }
            })
        };
        Self {
            fake,
            bridge,
            storage,
            commands,
            product: Some(product),
        }
    }

    fn add(&self, spec: DeviceSpec, initial: InitialValues) -> DeviceHandle {
        block_on(self.bridge.add_device(spec, initial)).expect("the device is added")
    }

    fn on_off_light(&self, name: &str, on: bool) -> DeviceHandle {
        self.add(
            DeviceSpec::single(key(name), name, DeviceKind::OnOffLight),
            InitialValues::new().value(Attribute::OnOff, on),
        )
    }

    fn dimmable_light(&self, name: &str, on: bool, level: u8) -> DeviceHandle {
        self.add(
            DeviceSpec::single(key(name), name, DeviceKind::DimmableLight),
            InitialValues::new()
                .value(Attribute::OnOff, on)
                .value(Attribute::CurrentLevel, Value::U8(level)),
        )
    }

    fn invoke(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
    ) -> Status {
        block_on(self.fake.invoke(ep(endpoint), cluster, command, payload))
            .expect("the node runs")
            .status
    }

    fn write(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> Status {
        block_on(self.fake.write(ep(endpoint), cluster, attribute, value))
            .expect("the node runs")
            .status
    }

    fn read(&self, endpoint: u16, attribute: Attribute) -> Option<Value> {
        let (cluster, id) = attribute.path();
        self.fake.read(ep(endpoint), cluster, id)
    }

    fn next_command(&self) -> CommandEvent {
        self.commands
            .recv_timeout(Duration::from_secs(5))
            .expect("a command reaches the adapter")
    }

    fn no_command(&self) {
        assert!(
            self.commands
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "no command was expected"
        );
    }

    fn endpoint(&self, id: u16) -> EndpointDescription {
        self.fake
            .endpoints()
            .into_iter()
            .find(|e| e.id == ep(id))
            .unwrap_or_else(|| panic!("endpoint {id} exists"))
    }

    fn stop(mut self) {
        block_on(self.bridge.stop()).unwrap();
        if let Some(product) = self.product.take() {
            product.join().unwrap();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if self.fake.is_running() {
            let _ = block_on(self.bridge.stop());
        }
        if let Some(product) = self.product.take() {
            let _ = product.join();
        }
    }
}

fn required_values(kind: DeviceKind) -> InitialValues {
    let mut initial = InitialValues::new();
    for attribute in kind.required_attributes() {
        let value = match attribute {
            Attribute::OnOff => Value::Bool(false),
            Attribute::CurrentLevel => Value::U8(100),
            Attribute::ColorTemperatureMireds => Value::U16(300),
            Attribute::ColorTempPhysicalMinMireds => Value::U16(153),
            Attribute::ColorTempPhysicalMaxMireds => Value::U16(500),
            Attribute::StateValue => Value::Bool(true),
            Attribute::Temperature => Value::I16(2150),
            Attribute::Humidity => Value::U16(4500),
            Attribute::Pressure => Value::I16(1013),
            Attribute::Illuminance => Value::U16(20000),
            Attribute::Occupancy => Value::U8(0),
            other => panic!("no test value for required attribute {other:?}"),
        };
        initial = initial.value(attribute, value);
    }
    initial
}

fn composed_strip() -> (DeviceSpec, InitialValues) {
    let spec = DeviceSpec {
        layout: matter_rs_bridge::Layout::Composed,
        key: key("strip"),
        name: "Power strip".into(),
        parts: vec![
            PartSpec::new(DeviceKind::OnOffPlugInUnit),
            PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Lamp"),
            PartSpec::new(DeviceKind::TemperatureSensor),
        ],
    };
    let initial = InitialValues::new()
        .with(0, Attribute::OnOff, false)
        .with(1, Attribute::OnOff, true)
        .with(2, Attribute::Temperature, Value::I16(2000));
    (spec, initial)
}

// --- numbering -------------------------------------------------------------------------------

#[test]
fn numbering_is_stable_across_restart() {
    let storage = Arc::new(MemoryStorage::new());
    let first = Harness::start_on(Arc::clone(&storage), Options::default());
    let a = first.on_off_light("a", false);
    let (spec, initial) = composed_strip();
    let strip = first.add(spec, initial);
    let c = first.on_off_light("c", true);
    let numbers = |handle: &DeviceHandle| -> Vec<EndpointId> {
        handle
            .endpoints()
            .unwrap()
            .iter()
            .map(|e| e.endpoint)
            .collect()
    };
    assert_eq!(numbers(&a), vec![ep(2)]);
    assert_eq!(numbers(&strip), vec![ep(3), ep(4), ep(5), ep(6)]);
    // The rule a node is sized by counts what the bridge really adds.
    assert_eq!(numbers(&a).len(), matter_rs_bridge::endpoint_count(1));
    assert_eq!(numbers(&strip).len(), composed_strip().0.endpoint_count());
    assert_eq!(numbers(&c), vec![ep(7)]);
    block_on(first.bridge.remove_device(&key("a"))).unwrap();
    first.stop();

    // A new engine on the same storage: the devices come back in another order and get the
    // same numbers; a new device continues after the last assigned number.
    let second = Harness::start_on(Arc::clone(&storage), Options::default());
    let c = second.on_off_light("c", true);
    let (spec, initial) = composed_strip();
    let strip = second.add(spec, initial);
    let a = second.on_off_light("a", false);
    assert_eq!(numbers(&c), vec![ep(7)]);
    assert_eq!(numbers(&strip), vec![ep(3), ep(4), ep(5), ep(6)]);
    assert_eq!(numbers(&a), vec![ep(2)]);
    let d = second.on_off_light("d", false);
    assert_eq!(numbers(&d), vec![ep(8)]);
    // The aggregator is endpoint 1, which the engine created.
    assert_eq!(AGGREGATOR, ep(1));
    assert!(second.fake.endpoints().iter().all(|e| e.id != AGGREGATOR));
    second.stop();
}

#[test]
fn numbering_reserves_removed_devices() {
    let harness = Harness::start();
    let a = harness.on_off_light("a", false);
    assert_eq!(a.endpoints().unwrap()[0].endpoint, ep(2));
    block_on(harness.bridge.remove_device(&key("a"))).unwrap();
    assert!(harness.fake.endpoints().is_empty());
    assert_eq!(harness.bridge.reserved_endpoints(), vec![ep(2)]);
    // A new device does not take the reserved number.
    let b = harness.on_off_light("b", false);
    assert_eq!(b.endpoints().unwrap()[0].endpoint, ep(3));
    // The removed device comes back with its number.
    let a = harness.on_off_light("a", false);
    assert_eq!(a.endpoints().unwrap()[0].endpoint, ep(2));
    // A handle of a removed device fails, the re-added one works.
    block_on(harness.bridge.remove_device(&key("b"))).unwrap();
    assert_eq!(
        block_on(b.set(0, Attribute::OnOff, true)),
        Err(Error::UnknownDevice(key("b")))
    );
    assert_eq!(
        block_on(harness.bridge.remove_device(&key("b"))),
        Err(Error::UnknownDevice(key("b")))
    );
    harness.stop();
}

#[test]
fn numbering_forget_releases() {
    let harness = Harness::start();
    harness.on_off_light("a", false);
    let (spec, initial) = composed_strip();
    harness.add(spec, initial);
    assert_eq!(harness.bridge.reserved_endpoints().len(), 5);
    // Forgetting an added device removes it and releases its numbers.
    block_on(harness.bridge.forget_device(&key("strip"))).unwrap();
    assert_eq!(harness.bridge.reserved_endpoints(), vec![ep(2)]);
    assert_eq!(harness.fake.endpoints().len(), 1);
    assert_eq!(harness.bridge.devices(), vec![key("a")]);
    // Forgetting a removed device releases its numbers too; forgetting an unknown one is fine.
    block_on(harness.bridge.remove_device(&key("a"))).unwrap();
    block_on(harness.bridge.forget_device(&key("a"))).unwrap();
    block_on(harness.bridge.forget_device(&key("never"))).unwrap();
    assert!(harness.bridge.reserved_endpoints().is_empty());
    // The counter does not go back: a forgotten key is a new device with a new number.
    let a = harness.on_off_light("a", false);
    assert_eq!(a.endpoints().unwrap()[0].endpoint, ep(7));
    harness.stop();
}

#[test]
fn concurrent_adds_are_all_persisted() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    let adders: Vec<JoinHandle<EndpointId>> = (0..8)
        .map(|i| {
            let bridge = Arc::clone(&harness.bridge);
            thread::spawn(move || {
                let name = format!("lamp-{i}");
                let handle = block_on(bridge.add_device(
                    DeviceSpec::single(key(&name), &name, DeviceKind::OnOffLight),
                    InitialValues::new().value(Attribute::OnOff, false),
                ))
                .unwrap();
                handle.endpoints().unwrap()[0].endpoint
            })
        })
        .collect();
    let mut numbers: Vec<u16> = adders
        .into_iter()
        .map(|adder| adder.join().unwrap().raw())
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, (2..10).collect::<Vec<u16>>());
    harness.stop();
    // Every number is in the persisted map: a new bridge gives each key its number back.
    let second = Harness::start_on(storage, Options::default());
    assert_eq!(second.bridge.reserved_endpoints().len(), 8);
    for i in (0..8).rev() {
        let name = format!("lamp-{i}");
        let handle = second.on_off_light(&name, false);
        assert!(numbers.contains(&handle.endpoints().unwrap()[0].endpoint.raw()));
    }
    assert_eq!(second.bridge.reserved_endpoints().len(), 8);
    second.stop();
}

#[test]
fn numbering_lives_under_bridge_endpoints() {
    let harness = Harness::start();
    harness.on_off_light("a", false);
    let keys = harness.storage.keys();
    assert!(keys.contains(&MAP_KEY.to_owned()), "{keys:?}");
    assert!(keys.contains(&NEXT_KEY.to_owned()), "{keys:?}");
    assert!(MAP_KEY.starts_with("bridge/endpoints/"));
    assert!(NEXT_KEY.starts_with("bridge/endpoints/"));
    assert!(
        keys.iter()
            .all(|k| k.starts_with("bridge/") || k.starts_with("engine/")),
        "{keys:?}"
    );
    harness.stop();
}

// --- kinds -----------------------------------------------------------------------------------

#[test]
fn kinds_describe_their_endpoints() {
    let expected_clusters: &[(DeviceKind, &[ClusterId])] = &[
        (
            DeviceKind::OnOffLight,
            &[identify::CLUSTER, on_off::CLUSTER],
        ),
        (
            DeviceKind::DimmableLight,
            &[identify::CLUSTER, on_off::CLUSTER, lc::CLUSTER],
        ),
        (
            DeviceKind::ColorTemperatureLight,
            &[identify::CLUSTER, on_off::CLUSTER, lc::CLUSTER, cc::CLUSTER],
        ),
        (
            DeviceKind::ExtendedColorLight,
            &[identify::CLUSTER, on_off::CLUSTER, lc::CLUSTER, cc::CLUSTER],
        ),
        (
            DeviceKind::OnOffPlugInUnit,
            &[identify::CLUSTER, on_off::CLUSTER],
        ),
        (
            DeviceKind::ContactSensor,
            &[identify::CLUSTER, boolean_state::CLUSTER],
        ),
        (
            DeviceKind::TemperatureSensor,
            &[identify::CLUSTER, temperature_measurement::CLUSTER],
        ),
        (
            DeviceKind::HumiditySensor,
            &[identify::CLUSTER, ClusterId::new(0x0405)],
        ),
    ];
    let harness = Harness::start();
    for (index, (kind, clusters)) in expected_clusters.iter().enumerate() {
        let name = kind.name();
        let handle = harness.add(
            DeviceSpec::single(key(name), name, *kind),
            required_values(*kind),
        );
        let id = 2 + u16::try_from(index).unwrap();
        assert_eq!(handle.endpoints().unwrap()[0].endpoint, ep(id), "{name}");
        let description = harness.endpoint(id);
        assert_eq!(
            description.device_types,
            vec![
                kind.device_type(),
                matter_rs_engine::DeviceType {
                    id: matter_rs_bridge::ids::device_type::BRIDGED_NODE.0,
                    revision: matter_rs_bridge::ids::device_type::BRIDGED_NODE.1,
                }
            ],
            "{name}"
        );
        let mut listed: Vec<ClusterId> = description.clusters.iter().map(|c| c.id).collect();
        let mut expected: Vec<ClusterId> = clusters.to_vec();
        expected.push(bdbi::CLUSTER);
        listed.sort();
        expected.sort();
        assert_eq!(listed, expected, "{name}");
        // Every listed attribute is readable: the engine never invents a value.
        for cluster in &description.clusters {
            assert!(!cluster.attributes.is_empty(), "{name}: {}", cluster.id);
            for attribute in &cluster.attributes {
                assert!(
                    harness.fake.read(ep(id), cluster.id, *attribute).is_some(),
                    "{name}: {}/{attribute} has no value",
                    cluster.id
                );
            }
        }
        // The Bridged Device Basic Information cluster carries label, reachability and id.
        let bdbi = description.cluster(bdbi::CLUSTER).unwrap();
        assert!(bdbi.has_attribute(bdbi::NODE_LABEL), "{name}");
        assert!(bdbi.has_attribute(bdbi::REACHABLE), "{name}");
        assert!(bdbi.has_attribute(bdbi::UNIQUE_ID), "{name}");
        assert!(bdbi.has_event(bridged_device::REACHABLE_CHANGED), "{name}");
        assert_eq!(
            harness.fake.read(ep(id), bdbi::CLUSTER, bdbi::NODE_LABEL),
            Some(Value::from(name)),
            "{name}"
        );
    }
    assert_eq!(
        DeviceKind::ALL
            .iter()
            .filter(|kind| expected_clusters.iter().any(|(k, _)| k == *kind))
            .count(),
        expected_clusters.len()
    );
    harness.stop();
}

#[test]
fn stage2_sensors_describe_their_endpoints() {
    let expected: &[(DeviceKind, ClusterId, Attribute, Value, u32)] = &[
        (
            DeviceKind::PressureSensor,
            pressure_measurement::CLUSTER,
            Attribute::Pressure,
            Value::I16(1013),
            0,
        ),
        (
            DeviceKind::LightSensor,
            illuminance_measurement::CLUSTER,
            Attribute::Illuminance,
            Value::U16(20000),
            0,
        ),
        (
            DeviceKind::OccupancySensor,
            occupancy_sensing::CLUSTER,
            Attribute::Occupancy,
            Value::U8(0),
            occupancy_sensing::FEATURE_OTHER,
        ),
    ];
    let harness = Harness::start();
    for (index, (kind, cluster, measured, initial, feature_map)) in expected.iter().enumerate() {
        let name = kind.name();
        let handle = harness.add(
            DeviceSpec::single(key(name), name, *kind),
            required_values(*kind),
        );
        let id = 2 + u16::try_from(index).unwrap();
        let description = harness.endpoint(id);
        assert_eq!(description.device_types[0], kind.device_type(), "{name}");
        let mut listed: Vec<ClusterId> = description.clusters.iter().map(|c| c.id).collect();
        listed.sort();
        let mut wanted = vec![identify::CLUSTER, *cluster, bdbi::CLUSTER];
        wanted.sort();
        assert_eq!(listed, wanted, "{name}");
        assert_eq!(
            description.cluster(*cluster).unwrap().feature_map,
            *feature_map,
            "{name}"
        );
        assert_eq!(harness.read(id, *measured), Some(initial.clone()), "{name}");
        for cluster in &description.clusters {
            for attribute in &cluster.attributes {
                assert!(
                    harness.fake.read(ep(id), cluster.id, *attribute).is_some(),
                    "{name}: {}/{attribute} has no value",
                    cluster.id
                );
            }
        }
        // The sensors report through the handle like every other device.
        let value = match measured {
            Attribute::Pressure => Value::I16(990),
            Attribute::Illuminance => Value::Null,
            _ => Value::U8(occupancy_sensing::OCCUPIED),
        };
        block_on(handle.set(0, *measured, value.clone())).unwrap();
        assert_eq!(harness.read(id, *measured), Some(value), "{name}");
    }
    // The measurement limits default to "not available" and may be supplied.
    let limits = harness.add(
        DeviceSpec::single(key("limits"), "Limits", DeviceKind::PressureSensor),
        InitialValues::new()
            .value(Attribute::Pressure, Value::I16(1000))
            .value(Attribute::PressureMin, Value::I16(300))
            .value(Attribute::PressureMax, Value::I16(1100)),
    );
    let id = limits.endpoints().unwrap()[0].endpoint.raw();
    assert_eq!(
        harness.read(id, Attribute::PressureMin),
        Some(Value::I16(300))
    );
    assert_eq!(
        harness.read(id, Attribute::PressureMax),
        Some(Value::I16(1100))
    );
    assert_eq!(harness.read(2, Attribute::PressureMin), Some(Value::Null));
    // An occupancy value outside the bitmap is refused.
    let error = block_on(harness.bridge.add_device(
        DeviceSpec::single(key("bad"), "Bad", DeviceKind::OccupancySensor),
        InitialValues::new().value(Attribute::Occupancy, Value::U8(2)),
    ))
    .unwrap_err();
    assert!(matches!(
        error,
        Error::InvalidValue {
            attribute: Attribute::Occupancy,
            ..
        }
    ));
    harness.stop();
}

#[test]
fn kinds_set_their_feature_maps_and_defaults() {
    let harness = Harness::start();
    let name = DeviceKind::ExtendedColorLight.name();
    harness.add(
        DeviceSpec::single(key(name), name, DeviceKind::ExtendedColorLight),
        required_values(DeviceKind::ExtendedColorLight),
    );
    let description = harness.endpoint(2);
    assert_eq!(
        description.cluster(on_off::CLUSTER).unwrap().feature_map,
        on_off::FEATURE_LIGHTING
    );
    assert_eq!(description.cluster(lc::CLUSTER).unwrap().feature_map, 0b11);
    assert_eq!(description.cluster(cc::CLUSTER).unwrap().feature_map, 0x19);
    assert_eq!(harness.read(2, Attribute::ColorMode), Some(Value::U8(2)));
    assert_eq!(harness.read(2, Attribute::OnLevel), Some(Value::Null));
    assert_eq!(harness.read(2, Attribute::StartUpOnOff), Some(Value::Null));
    assert_eq!(
        harness.fake.read(ep(2), lc::CLUSTER, lc::MIN_LEVEL),
        Some(Value::U8(1))
    );
    assert_eq!(
        harness.fake.read(
            ep(2),
            cc::CLUSTER,
            cc::COUPLE_COLOR_TEMP_TO_LEVEL_MIN_MIREDS
        ),
        Some(Value::U16(153))
    );
    assert_eq!(
        harness
            .fake
            .read(ep(2), cc::CLUSTER, cc::COLOR_CAPABILITIES),
        Some(Value::U16(0x19))
    );
    harness.stop();
}

#[test]
fn missing_initial_value_is_rejected() {
    let harness = Harness::start();
    for kind in DeviceKind::ALL {
        // A thermostat without features is no device at all; see
        // `a_thermostat_needs_its_features_and_their_values`.
        if kind == DeviceKind::Thermostat {
            continue;
        }
        for missing in kind.required_attributes() {
            let full = required_values(kind);
            let mut initial = InitialValues::new();
            for (part, attribute, value) in full.iter() {
                if attribute != missing {
                    initial = initial.with(part, attribute, value.clone());
                }
            }
            let error = block_on(
                harness
                    .bridge
                    .add_device(DeviceSpec::single(key("dev"), "Device", kind), initial),
            )
            .unwrap_err();
            assert_eq!(
                error,
                Error::MissingInitialValue {
                    key: key("dev"),
                    part: 0,
                    attribute: missing,
                },
                "{kind:?}"
            );
            assert!(harness.fake.endpoints().is_empty(), "{kind:?}");
            assert!(harness.bridge.devices().is_empty(), "{kind:?}");
        }
    }
    // A value of the wrong type names the attribute as well.
    let error = block_on(harness.bridge.add_device(
        DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, Value::U8(1)),
    ))
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::InvalidValue {
                attribute: Attribute::OnOff,
                ..
            }
        ),
        "{error:?}"
    );
    harness.stop();
}

// --- composed devices ------------------------------------------------------------------------

#[test]
fn composed_device_endpoints() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    let endpoints = strip.endpoints().unwrap();
    assert_eq!(endpoints.len(), 4);
    let parent = harness.endpoint(2);
    assert_eq!(parent.parent, None);
    assert_eq!(parent.device_types.len(), 1);
    assert_eq!(
        parent.device_types[0].id,
        matter_rs_bridge::ids::device_type::BRIDGED_NODE.0
    );
    assert_eq!(parent.clusters.len(), 1);
    assert_eq!(parent.clusters[0].id, bdbi::CLUSTER);
    assert_eq!(
        harness.fake.read(ep(2), bdbi::CLUSTER, bdbi::NODE_LABEL),
        Some(Value::from("Power strip"))
    );
    for (id, kind) in [
        (3, DeviceKind::OnOffPlugInUnit),
        (4, DeviceKind::OnOffPlugInUnit),
        (5, DeviceKind::TemperatureSensor),
    ] {
        let child = harness.endpoint(id);
        assert_eq!(child.parent, Some(ep(2)));
        assert_eq!(child.device_types, vec![kind.device_type()]);
        assert!(child.cluster(bdbi::CLUSTER).is_none());
    }
    assert_eq!(harness.read(3, Attribute::OnOff), Some(Value::Bool(false)));
    assert_eq!(harness.read(4, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(
        harness.read(5, Attribute::Temperature),
        Some(Value::I16(2000))
    );
    // Parts are addressed by index.
    block_on(strip.set(1, Attribute::OnOff, false)).unwrap();
    assert_eq!(harness.read(4, Attribute::OnOff), Some(Value::Bool(false)));
    assert_eq!(
        block_on(strip.set(3, Attribute::OnOff, false)),
        Err(Error::UnknownPart {
            key: key("strip"),
            part: 3
        })
    );
    harness.stop();
}

#[test]
fn composed_siblings_get_tags() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    let endpoints = strip.endpoints().unwrap();
    assert!(endpoints[0].tags.is_empty());
    assert_eq!(endpoints[1].tags, vec![SemanticTag::standard(0x07, 1)]);
    assert_eq!(
        endpoints[2].tags,
        vec![SemanticTag::standard(0x07, 2).with_label("Lamp")]
    );
    assert!(endpoints[3].tags.is_empty());

    // The engine serves the tags in the Descriptor `TagList` (field tags of
    // `SemanticTagStruct`: MfgCode 0, NamespaceID 1, Tag 2, Label 3), and only where there are
    // tags.
    let tag_list = |endpoint: EndpointId| {
        use matter_rs_engine::descriptor;
        harness
            .fake
            .read(endpoint, descriptor::CLUSTER, descriptor::TAG_LIST)
    };
    assert_eq!(tag_list(endpoints[0].endpoint), None);
    assert_eq!(
        tag_list(endpoints[1].endpoint),
        Some(Value::List(vec![Value::Struct(vec![
            (0, Value::Null),
            (1, Value::U8(0x07)),
            (2, Value::U8(1)),
        ])]))
    );
    assert_eq!(
        tag_list(endpoints[2].endpoint),
        Some(Value::List(vec![Value::Struct(vec![
            (0, Value::Null),
            (1, Value::U8(0x07)),
            (2, Value::U8(2)),
            (3, Value::from("Lamp")),
        ])]))
    );
    assert_eq!(tag_list(endpoints[3].endpoint), None);
    harness.stop();
}

/// The bridge keeps the specification it is given: an adapter that passes it as an `Arc`
/// shares it with the bridge, and nothing of the device is copied.
#[test]
fn a_shared_specification_is_kept_not_copied() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let spec = Arc::new(spec);
    let handle =
        block_on(harness.bridge.add_device(Arc::clone(&spec), initial)).expect("the device adds");
    assert!(Arc::ptr_eq(&handle.spec().unwrap(), &spec));
    // The adapter's reference and the bridge's, and the one just taken and dropped.
    assert_eq!(Arc::strong_count(&spec), 2);

    // A plain specification is taken as it is.
    let plain = DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::OnOffLight);
    let lamp = harness.add(plain.clone(), required_values(DeviceKind::OnOffLight));
    assert_eq!(*lamp.spec().unwrap(), plain);

    // Removing the device gives the bridge's reference back.
    block_on(harness.bridge.remove_device(&spec.key)).unwrap();
    assert_eq!(Arc::strong_count(&spec), 1);
    assert!(matches!(handle.spec(), Err(Error::UnknownDevice(_))));
    harness.stop();
}

#[test]
fn remove_cascades() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    harness.add(spec, initial);
    harness.on_off_light("other", true);
    assert_eq!(harness.fake.endpoints().len(), 5);
    block_on(harness.bridge.remove_device(&key("strip"))).unwrap();
    let left: Vec<EndpointId> = harness.fake.endpoints().iter().map(|e| e.id).collect();
    assert_eq!(left, vec![ep(6)]);
    assert_eq!(harness.bridge.devices(), vec![key("other")]);
    harness.stop();
}

// --- Bridged Device Basic Information --------------------------------------------------------

#[test]
fn bdbi_unique_id_is_stable() {
    let storage = Arc::new(MemoryStorage::new());
    let first = Harness::start_on(Arc::clone(&storage), Options::default());
    first.on_off_light("lamp-1", false);
    first.on_off_light("lamp-2", false);
    let read = |h: &Harness, id: u16| h.fake.read(ep(id), bdbi::CLUSTER, bdbi::UNIQUE_ID);
    let one = read(&first, 2).unwrap();
    let two = read(&first, 3).unwrap();
    assert_ne!(one, two);
    assert_eq!(one, Value::from("lamp-1"));
    first.stop();

    let second = Harness::start_on(storage, Options::default());
    second.on_off_light("lamp-2", true);
    second.on_off_light("lamp-1", true);
    assert_eq!(read(&second, 2), Some(one));
    assert_eq!(read(&second, 3), Some(two));
    // A key that does not fit the attribute becomes a stable hash of at most 32 characters.
    second.add(
        DeviceSpec::single(
            key("a key with spaces that is far too long for the attribute"),
            "Long",
            DeviceKind::OnOffLight,
        ),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    let Some(Value::Utf8(hashed)) = read(&second, 4) else {
        panic!("a unique id");
    };
    assert!(hashed.len() <= 32);
    assert_eq!(
        hashed,
        matter_rs_bridge::unique_id(&key(
            "a key with spaces that is far too long for the attribute"
        ))
    );
    second.stop();
}

/// A composed device is one bridged device: its name, unique id and reachability are on the
/// parent, and its parts carry none of them.
#[test]
fn a_composed_device_has_one_identity_on_its_parent() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    let read = |id: u16, attribute| harness.fake.read(ep(id), bdbi::CLUSTER, attribute);
    assert_eq!(read(2, bdbi::NODE_LABEL), Some(Value::from("Power strip")));
    assert_eq!(read(2, bdbi::UNIQUE_ID), Some(Value::from("strip")));
    assert_eq!(read(2, bdbi::REACHABLE), Some(Value::Bool(true)));
    for child in 3..=5 {
        assert_eq!(read(child, bdbi::NODE_LABEL), None);
        assert_eq!(read(child, bdbi::UNIQUE_ID), None);
        assert_eq!(read(child, bdbi::REACHABLE), None);
    }
    block_on(strip.set_reachable(false)).unwrap();
    let events: Vec<EndpointId> = harness
        .fake
        .event_log()
        .iter()
        .map(|event| event.endpoint)
        .collect();
    assert_eq!(events, vec![ep(2)]);
    // Removing the device removes the parent and its children.
    block_on(harness.bridge.remove_device(&key("strip"))).unwrap();
    assert!(harness.fake.endpoints().is_empty());
    harness.stop();
}

// --- split devices ---------------------------------------------------------------------------

fn split_strip() -> (DeviceSpec, InitialValues) {
    let (mut spec, initial) = composed_strip();
    spec.layout = Layout::Split;
    spec.parts[2] = PartSpec::new(DeviceKind::TemperatureSensor).with_name("Strip temperature");
    (spec, initial)
}

/// A split device is one bridged device per part: no parent, each part with the Bridged Node
/// device type, its own name and unique id, and no tags.
#[test]
fn a_split_device_is_a_bridged_device_per_part() {
    let harness = Harness::start();
    let (spec, initial) = split_strip();
    assert_eq!(spec.endpoint_count(), 3);
    let strip = harness.add(spec, initial);
    let endpoints = strip.endpoints().unwrap();
    assert_eq!(endpoints.len(), 3);
    assert_eq!(harness.fake.endpoints().len(), 3);
    let read = |id: u16, attribute| harness.fake.read(ep(id), bdbi::CLUSTER, attribute);
    for (id, part, kind, name) in [
        (2, 0, DeviceKind::OnOffPlugInUnit, "Power strip 1"),
        (3, 1, DeviceKind::OnOffPlugInUnit, "Power strip Lamp"),
        (4, 2, DeviceKind::TemperatureSensor, "Strip temperature"),
    ] {
        let endpoint = harness.endpoint(id);
        assert_eq!(endpoint.parent, None, "{name}");
        assert_eq!(
            endpoint.device_types,
            vec![
                kind.device_type(),
                matter_rs_engine::DeviceType {
                    id: matter_rs_bridge::ids::device_type::BRIDGED_NODE.0,
                    revision: matter_rs_bridge::ids::device_type::BRIDGED_NODE.1,
                }
            ]
        );
        assert_eq!(endpoints[usize::from(part)].endpoint, ep(id));
        assert!(endpoints[usize::from(part)].tags.is_empty());
        assert_eq!(read(id, bdbi::NODE_LABEL), Some(Value::from(name)));
        assert_eq!(
            read(id, bdbi::UNIQUE_ID),
            Some(Value::Utf8(matter_rs_bridge::part_unique_id(
                &key("strip"),
                part
            )))
        );
        assert_eq!(read(id, bdbi::REACHABLE), Some(Value::Bool(true)));
    }
    // Parts are addressed by index, as in a composed device.
    block_on(strip.set(1, Attribute::OnOff, false)).unwrap();
    assert_eq!(harness.read(3, Attribute::OnOff), Some(Value::Bool(false)));
    let status = harness.invoke(2, on_off::CLUSTER, on_off::ON, Value::Struct(vec![]));
    assert_eq!(status, Status::Success);
    let command = harness.next_command();
    assert_eq!(command.key, key("strip"));
    assert_eq!(command.part, Some(0));
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
    // Removing the device removes every part.
    block_on(harness.bridge.remove_device(&key("strip"))).unwrap();
    assert!(harness.fake.endpoints().is_empty());
    harness.stop();
}

/// Endpoint numbers, names and unique ids of a split device survive a restart.
#[test]
fn a_split_device_keeps_numbers_names_and_ids_across_restarts() {
    let storage = Arc::new(MemoryStorage::new());
    let identity = |harness: &Harness| -> Vec<(EndpointId, Option<Value>, Option<Value>)> {
        harness
            .fake
            .endpoints()
            .iter()
            .map(|e| {
                (
                    e.id,
                    harness.fake.read(e.id, bdbi::CLUSTER, bdbi::NODE_LABEL),
                    harness.fake.read(e.id, bdbi::CLUSTER, bdbi::UNIQUE_ID),
                )
            })
            .collect()
    };
    let first = Harness::start_on(Arc::clone(&storage), Options::default());
    first.on_off_light("lamp", false);
    let (spec, initial) = split_strip();
    first.add(spec, initial);
    let before = identity(&first);
    assert_eq!(before.len(), 4);
    first.stop();

    let second = Harness::start_on(storage, Options::default());
    let (spec, initial) = split_strip();
    second.add(spec, initial);
    second.on_off_light("lamp", false);
    assert_eq!(identity(&second), before);
    second.stop();
}

/// The parts of a split device share the device's reachability: one call marks every part,
/// each with its own `ReachableChanged`.
#[test]
fn the_parts_of_a_split_device_share_its_reachability() {
    let harness = Harness::start();
    let (spec, initial) = split_strip();
    let strip = harness.add(spec, initial.reachable(false));
    assert!(!strip.is_reachable());
    let reachable = |id: u16| harness.fake.read(ep(id), bdbi::CLUSTER, bdbi::REACHABLE);
    for id in 2..=4 {
        assert_eq!(reachable(id), Some(Value::Bool(false)));
    }
    block_on(strip.set_reachable(true)).unwrap();
    assert!(strip.is_reachable());
    for id in 2..=4 {
        assert_eq!(reachable(id), Some(Value::Bool(true)));
    }
    block_on(strip.set_reachable(false)).unwrap();
    assert!(!strip.is_reachable());
    for id in 2..=4 {
        assert_eq!(reachable(id), Some(Value::Bool(false)));
    }
    let events: Vec<(EndpointId, Value)> = harness
        .fake
        .event_log()
        .into_iter()
        .map(|event| (event.endpoint, event.payload))
        .collect();
    let changed = |on: bool| {
        Value::Struct(vec![(
            bridged_device::REACHABLE_NEW_VALUE_TAG,
            Value::Bool(on),
        )])
    };
    assert_eq!(
        events,
        vec![
            (ep(2), changed(true)),
            (ep(3), changed(true)),
            (ep(4), changed(true)),
            (ep(2), changed(false)),
            (ep(3), changed(false)),
            (ep(4), changed(false)),
        ]
    );
    harness.stop();
}

/// A controller renames one part of a split device: the part keeps its new name across a
/// restart, the other parts keep theirs, and the adapter learns which part it was.
#[test]
fn a_rename_of_a_split_part_names_the_part() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    let (spec, initial) = split_strip();
    harness.add(spec, initial);
    let status = harness.write(
        3,
        bdbi::CLUSTER,
        bdbi::NODE_LABEL,
        Value::from("Reading lamp"),
    );
    assert_eq!(status, Status::Success);
    let command = harness.next_command();
    assert_eq!(command.key, key("strip"));
    assert_eq!(command.part, Some(1));
    assert_eq!(
        command.command,
        DeviceCommand::Rename("Reading lamp".into())
    );
    harness.stop();

    let second = Harness::start_on(storage, Options::default());
    let (spec, initial) = split_strip();
    second.add(spec, initial);
    let label = |id: u16| second.fake.read(ep(id), bdbi::CLUSTER, bdbi::NODE_LABEL);
    assert_eq!(label(2), Some(Value::from("Power strip 1")));
    assert_eq!(label(3), Some(Value::from("Reading lamp")));
    assert_eq!(label(4), Some(Value::from("Strip temperature")));
    second.stop();
}

/// Switching a device's layout keeps the numbers of its parts; the parent's number stays
/// reserved for the key, so switching back gives the composed device its old numbers.
#[test]
fn a_layout_switch_keeps_the_numbers_of_the_parts() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    let numbers = |handle: &DeviceHandle| -> Vec<EndpointId> {
        handle
            .endpoints()
            .unwrap()
            .iter()
            .map(|e| e.endpoint)
            .collect()
    };
    assert_eq!(numbers(&strip), vec![ep(2), ep(3), ep(4), ep(5)]);
    block_on(harness.bridge.remove_device(&key("strip"))).unwrap();
    let (mut spec, initial) = composed_strip();
    spec.layout = Layout::Split;
    let strip = harness.add(spec, initial);
    assert_eq!(numbers(&strip), vec![ep(3), ep(4), ep(5)]);
    block_on(harness.bridge.remove_device(&key("strip"))).unwrap();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    assert_eq!(numbers(&strip), vec![ep(2), ep(3), ep(4), ep(5)]);
    harness.stop();
}

#[test]
fn node_label_write_is_rename() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    let (spec, initial) = composed_strip();
    harness.add(spec, initial);
    let status = harness.write(
        2,
        bdbi::CLUSTER,
        bdbi::NODE_LABEL,
        Value::from("Kitchen strip"),
    );
    assert_eq!(status, Status::Success);
    assert_eq!(
        harness.fake.read(ep(2), bdbi::CLUSTER, bdbi::NODE_LABEL),
        Some(Value::from("Kitchen strip"))
    );
    let command = harness.next_command();
    assert_eq!(command.key, key("strip"));
    assert_eq!(command.part, None);
    assert_eq!(
        command.command,
        DeviceCommand::Rename("Kitchen strip".into())
    );
    // Too long is a constraint error and changes nothing.
    let status = harness.write(
        2,
        bdbi::CLUSTER,
        bdbi::NODE_LABEL,
        Value::from("x".repeat(33).as_str()),
    );
    assert_eq!(status, Status::ConstraintError);
    harness.no_command();
    // The label is stored under the bridge's attribute keys and restored after a restart.
    assert!(
        storage
            .keys()
            .contains(&"bridge/attributes/strip".to_owned())
    );
    harness.stop();
    let second = Harness::start_on(storage, Options::default());
    let (spec, initial) = composed_strip();
    second.add(spec, initial);
    assert_eq!(
        second.fake.read(ep(2), bdbi::CLUSTER, bdbi::NODE_LABEL),
        Some(Value::from("Kitchen strip"))
    );
    second.stop();
}

/// What a subscriber is told about since `mark`, a length of the engine's attribute log.
fn told_since(harness: &Harness, mark: usize) -> Vec<(EndpointId, ClusterId, AttributeId, Value)> {
    harness.fake.attribute_log()[mark..]
        .iter()
        .map(|a| (a.endpoint, a.cluster, a.attribute, a.value.clone()))
        .collect()
}

fn name_on(harness: &Harness, endpoint: u16) -> Option<Value> {
    harness
        .fake
        .read(ep(endpoint), bdbi::CLUSTER, bdbi::NODE_LABEL)
}

/// Another name for a device on the node: its `NodeLabel` changes, and nothing else does.
#[test]
fn a_device_gets_another_name_in_place() {
    let harness = Harness::start();
    let lamp = harness.on_off_light("lamp", true);
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    let before = harness.fake.endpoints();
    let mark = harness.fake.attribute_log().len();

    block_on(lamp.set_name("Hall lamp")).unwrap();
    block_on(strip.set_name("Kitchen strip")).unwrap();
    // On the one endpoint of the lamp and on the parent of the composed device.
    let label = |endpoint, name| (ep(endpoint), bdbi::CLUSTER, bdbi::NODE_LABEL, name);
    assert_eq!(
        told_since(&harness, mark),
        vec![
            label(2, Value::from("Hall lamp")),
            label(3, Value::from("Kitchen strip")),
        ]
    );
    let numbers = |endpoints: Vec<EndpointDescription>| -> Vec<EndpointId> {
        endpoints.iter().map(|e| e.id).collect()
    };
    assert_eq!(numbers(harness.fake.endpoints()), numbers(before));
    assert_eq!(lamp.value(0, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(lamp.spec().unwrap().name, "Hall lamp");
    assert_eq!(strip.spec().unwrap().name, "Kitchen strip");
    harness.no_command();

    // The name it has: nothing to tell. 32 characters are a name, 33 are none, as for a
    // device that is added.
    let mark = harness.fake.attribute_log().len();
    block_on(lamp.set_name("Hall lamp")).unwrap();
    assert!(told_since(&harness, mark).is_empty());
    let error = block_on(lamp.set_name("ü".repeat(33))).unwrap_err();
    let refused = DeviceSpec::single(key("other"), "ü".repeat(33), DeviceKind::OnOffLight);
    let initial = InitialValues::new().value(Attribute::OnOff, true);
    let Err(Error::InvalidSpec { reason, .. }) =
        block_on(harness.bridge.add_device(refused, initial))
    else {
        panic!("a name of 33 characters was added");
    };
    assert_eq!(
        error,
        Error::InvalidSpec {
            key: key("lamp"),
            reason
        }
    );
    assert_eq!(name_on(&harness, 2), Some(Value::from("Hall lamp")));
    assert_eq!(lamp.spec().unwrap().name, "Hall lamp");
    let longest = "ü".repeat(32);
    block_on(lamp.set_name(longest.as_str())).unwrap();
    assert_eq!(name_on(&harness, 2), Some(Value::from(longest.as_str())));

    block_on(harness.bridge.remove_device(&key("lamp"))).unwrap();
    assert_eq!(
        block_on(lamp.set_name("Gone")),
        Err(Error::UnknownDevice(key("lamp")))
    );
    // The name is the adapter's to keep: the device has the one it is added with.
    harness.on_off_light("lamp", true);
    assert_eq!(name_on(&harness, 2), Some(Value::from("lamp")));
    harness.stop();
}

/// The name a controller wrote goes before every name of the adapter: when the device is added
/// again with another one, when it gets another one in place, and over a restart. It ends with
/// the device or with a reset of the node.
#[test]
fn a_name_a_controller_wrote_goes_before_the_adapters() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    let named = |harness: &Harness, name: &str| {
        harness.add(
            DeviceSpec::single(key("lamp"), name, DeviceKind::OnOffLight),
            InitialValues::new().value(Attribute::OnOff, false),
        )
    };
    named(&harness, "Lamp");
    let written = Value::from("Reading lamp");
    let status = harness.write(2, bdbi::CLUSTER, bdbi::NODE_LABEL, written.clone());
    assert_eq!(status, Status::Success);
    harness.next_command();

    // Added again with another name.
    block_on(harness.bridge.remove_device(&key("lamp"))).unwrap();
    let lamp = named(&harness, "Desk");
    assert_eq!(name_on(&harness, 2), Some(written.clone()));
    // Another name in place: the same, and there is nothing to tell.
    let mark = harness.fake.attribute_log().len();
    block_on(lamp.set_name("Shelf")).unwrap();
    assert_eq!(name_on(&harness, 2), Some(written.clone()));
    assert!(told_since(&harness, mark).is_empty());
    assert_eq!(lamp.spec().unwrap().name, "Shelf");
    harness.stop();

    let second = Harness::start_on(Arc::clone(&storage), Options::default());
    let lamp = named(&second, "Shelf");
    assert_eq!(name_on(&second, 2), Some(written.clone()));
    block_on(lamp.set_name("Window")).unwrap();
    assert_eq!(name_on(&second, 2), Some(written.clone()));
    // A forgotten device is a new one.
    block_on(second.bridge.forget_device(&key("lamp"))).unwrap();
    let lamp = named(&second, "Window");
    let endpoint = lamp.endpoints().unwrap()[0].endpoint.raw();
    assert_eq!(name_on(&second, endpoint), Some(Value::from("Window")));
    // So is every device after a reset of the node.
    second.write(endpoint, bdbi::CLUSTER, bdbi::NODE_LABEL, written);
    second.next_command();
    block_on(second.bridge.factory_reset()).unwrap();
    block_on(lamp.set_name("Window")).unwrap();
    assert_eq!(name_on(&second, endpoint), Some(Value::from("Window")));
    second.stop();
}

/// The parts of a split device are called after it, except one with a name of its own and one
/// a controller renamed.
#[test]
fn another_name_of_a_split_device_renames_the_parts_called_after_it() {
    let harness = Harness::start();
    let (mut spec, initial) = split_strip();
    spec.parts.push(PartSpec::new(DeviceKind::OnOffPlugInUnit));
    let strip = harness.add(spec, initial.with(3, Attribute::OnOff, false));
    harness.write(3, bdbi::CLUSTER, bdbi::NODE_LABEL, Value::from("Desk"));
    // The write is answered before the bridge is done with it; the command comes after.
    harness.next_command();
    let mark = harness.fake.attribute_log().len();
    block_on(strip.set_name("Hall")).unwrap();
    let label = |endpoint, name| (ep(endpoint), bdbi::CLUSTER, bdbi::NODE_LABEL, name);
    assert_eq!(
        told_since(&harness, mark),
        vec![
            label(2, Value::from("Hall 1")),
            label(5, Value::from("Hall 4")),
        ]
    );
    assert_eq!(name_on(&harness, 3), Some(Value::from("Desk")));
    assert_eq!(name_on(&harness, 4), Some(Value::from("Strip temperature")));
    harness.stop();
}

/// A storage that can refuse to write.
#[derive(Default)]
struct RefusingStorage {
    inner: Arc<MemoryStorage>,
    refuse: std::sync::atomic::AtomicBool,
}

impl Storage for RefusingStorage {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StorageError::Backend {
                message: "refused by the test".into(),
            });
        }
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.inner.remove(key)
    }
}

/// A name that could not be stored was refused to the controller, so it is no name of the
/// device: the one written before holds, or else the adapter's.
#[test]
fn a_refused_name_does_not_go_before_the_adapters() {
    let storage = Arc::new(RefusingStorage::default());
    let used = Arc::clone(&storage) as Arc<dyn Storage>;
    let kept = Arc::clone(&storage.inner);
    let harness = Harness::start_through(used, kept, Options::default());
    let first = harness.on_off_light("first", false);
    let second = harness.on_off_light("second", false);
    let write = |endpoint, name| {
        harness.write(endpoint, bdbi::CLUSTER, bdbi::NODE_LABEL, Value::from(name))
    };
    assert_eq!(write(3, "Kept"), Status::Success);
    storage
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for endpoint in [2, 3] {
        assert_eq!(write(endpoint, "Refused"), Status::Failure);
    }
    block_on(first.set_name("Hall")).unwrap();
    block_on(second.set_name("Hall")).unwrap();
    assert_eq!(name_on(&harness, 2), Some(Value::from("Hall")));
    assert_eq!(name_on(&harness, 3), Some(Value::from("Kept")));
    harness.stop();
}

#[test]
fn reachable_change_is_event() {
    let harness = Harness::start();
    let light = harness.on_off_light("lamp", false);
    assert!(light.is_reachable());
    assert_eq!(
        harness.fake.read(ep(2), bdbi::CLUSTER, bdbi::REACHABLE),
        Some(Value::Bool(true))
    );
    block_on(light.set_reachable(false)).unwrap();
    assert!(!light.is_reachable());
    assert_eq!(
        harness.fake.read(ep(2), bdbi::CLUSTER, bdbi::REACHABLE),
        Some(Value::Bool(false))
    );
    assert_eq!(
        harness.fake.event_log(),
        vec![EmittedEvent {
            endpoint: ep(2),
            cluster: bdbi::CLUSTER,
            event: bridged_device::REACHABLE_CHANGED,
            payload: Value::Struct(vec![(
                bridged_device::REACHABLE_NEW_VALUE_TAG,
                Value::Bool(false)
            )]),
        }]
    );
    // A device may start unreachable; the composed device's parent carries the flag.
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial.reachable(false));
    assert!(!strip.is_reachable());
    assert_eq!(
        harness.fake.read(ep(3), bdbi::CLUSTER, bdbi::REACHABLE),
        Some(Value::Bool(false))
    );
    block_on(strip.set_reachable(true)).unwrap();
    assert_eq!(harness.fake.event_log().len(), 2);
    assert_eq!(harness.fake.event_log()[1].endpoint, ep(3));
    // A controller cannot write `Reachable`: the engine's metadata or the bridge refuse it.
    let status = harness.write(2, bdbi::CLUSTER, bdbi::REACHABLE, Value::Bool(true));
    assert_eq!(status, Status::UnsupportedWrite);
    harness.stop();
}

// --- semantics -------------------------------------------------------------------------------

#[test]
fn light_commands_set_target_values() {
    /// One row: the command a client sends and what the bridge must do.
    struct Case {
        name: &'static str,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
        expected_values: Vec<(Attribute, Value)>,
        expected_command: DeviceCommand,
    }
    let cases = vec![
        Case {
            name: "On",
            cluster: on_off::CLUSTER,
            command: on_off::ON,
            payload: Value::Null,
            expected_values: vec![(Attribute::OnOff, Value::Bool(true))],
            expected_command: DeviceCommand::SetOnOff { on: true },
        },
        Case {
            name: "Off",
            cluster: on_off::CLUSTER,
            command: on_off::OFF,
            payload: Value::Null,
            expected_values: vec![(Attribute::OnOff, Value::Bool(false))],
            expected_command: DeviceCommand::SetOnOff { on: false },
        },
        Case {
            name: "Toggle",
            cluster: on_off::CLUSTER,
            command: on_off::TOGGLE,
            payload: Value::Null,
            expected_values: vec![(Attribute::OnOff, Value::Bool(true))],
            expected_command: DeviceCommand::SetOnOff { on: true },
        },
        Case {
            name: "OffWithEffect",
            cluster: on_off::CLUSTER,
            command: on_off::OFF_WITH_EFFECT,
            payload: fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
            expected_values: vec![(Attribute::OnOff, Value::Bool(false))],
            expected_command: DeviceCommand::SetOnOff { on: false },
        },
        Case {
            name: "OnWithRecallGlobalScene",
            cluster: on_off::CLUSTER,
            command: on_off::ON_WITH_RECALL_GLOBAL_SCENE,
            payload: Value::Null,
            expected_values: vec![(Attribute::OnOff, Value::Bool(true))],
            expected_command: DeviceCommand::SetOnOff { on: true },
        },
        Case {
            name: "OnWithTimedOff",
            cluster: on_off::CLUSTER,
            command: on_off::ON_WITH_TIMED_OFF,
            payload: fields(&[(0, Value::U8(0)), (1, Value::U16(300)), (2, Value::U16(0))]),
            expected_values: vec![
                (Attribute::OnOff, Value::Bool(true)),
                (Attribute::OnTime, Value::U16(300)),
            ],
            expected_command: DeviceCommand::SetOnOff { on: true },
        },
        Case {
            name: "MoveToLevel",
            cluster: lc::CLUSTER,
            command: lc::MOVE_TO_LEVEL,
            payload: fields(&[
                (0, Value::U8(200)),
                (1, Value::U16(10)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
            expected_values: vec![(Attribute::CurrentLevel, Value::U8(200))],
            expected_command: DeviceCommand::SetLevel {
                level: 200,
                transition: Some(Duration::from_secs(1)),
                on_off: None,
            },
        },
        Case {
            name: "MoveToLevelWithOnOff",
            cluster: lc::CLUSTER,
            command: lc::MOVE_TO_LEVEL_WITH_ON_OFF,
            payload: fields(&[
                (0, Value::U8(1)),
                (1, Value::Null),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
            expected_values: vec![
                (Attribute::CurrentLevel, Value::U8(1)),
                (Attribute::OnOff, Value::Bool(false)),
            ],
            expected_command: DeviceCommand::SetLevel {
                level: 1,
                transition: None,
                on_off: Some(false),
            },
        },
        Case {
            name: "Move",
            cluster: lc::CLUSTER,
            command: lc::MOVE,
            payload: fields(&[
                (0, Value::U8(0)),
                (1, Value::U8(154)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
            expected_values: vec![(Attribute::CurrentLevel, Value::U8(254))],
            expected_command: DeviceCommand::SetLevel {
                level: 254,
                transition: Some(Duration::from_secs(1)),
                on_off: None,
            },
        },
        Case {
            name: "Step",
            cluster: lc::CLUSTER,
            command: lc::STEP,
            payload: fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(50)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
            expected_values: vec![(Attribute::CurrentLevel, Value::U8(50))],
            expected_command: DeviceCommand::SetLevel {
                level: 50,
                transition: Some(Duration::ZERO),
                on_off: None,
            },
        },
        Case {
            name: "Stop",
            cluster: lc::CLUSTER,
            command: lc::STOP,
            payload: fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
            expected_values: vec![(Attribute::CurrentLevel, Value::U8(100))],
            expected_command: DeviceCommand::SetLevel {
                level: 100,
                transition: Some(Duration::ZERO),
                on_off: None,
            },
        },
        Case {
            name: "MoveToColorTemperature",
            cluster: cc::CLUSTER,
            command: cc::MOVE_TO_COLOR_TEMPERATURE,
            payload: fields(&[
                (0, Value::U16(250)),
                (1, Value::U16(5)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
            expected_values: vec![
                (Attribute::ColorTemperatureMireds, Value::U16(250)),
                (Attribute::ColorMode, Value::U8(2)),
            ],
            expected_command: DeviceCommand::SetColorTemperature {
                mireds: 250,
                transition: Some(Duration::from_millis(500)),
            },
        },
        Case {
            name: "MoveToHue",
            cluster: cc::CLUSTER,
            command: cc::MOVE_TO_HUE,
            payload: fields(&[
                (0, Value::U8(10)),
                (1, Value::U8(0)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
            expected_values: vec![
                (Attribute::CurrentHue, Value::U8(10)),
                (Attribute::ColorMode, Value::U8(0)),
            ],
            expected_command: DeviceCommand::SetHue {
                hue: 10,
                transition: Some(Duration::ZERO),
            },
        },
        Case {
            name: "MoveToSaturation",
            cluster: cc::CLUSTER,
            command: cc::MOVE_TO_SATURATION,
            payload: fields(&[
                (0, Value::U8(20)),
                (1, Value::U16(0)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
            expected_values: vec![
                (Attribute::CurrentSaturation, Value::U8(20)),
                (Attribute::ColorMode, Value::U8(0)),
            ],
            expected_command: DeviceCommand::SetSaturation {
                saturation: 20,
                transition: Some(Duration::ZERO),
            },
        },
        Case {
            name: "MoveToColor",
            cluster: cc::CLUSTER,
            command: cc::MOVE_TO_COLOR,
            payload: fields(&[
                (0, Value::U16(1000)),
                (1, Value::U16(2000)),
                (2, Value::U16(20)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
            expected_values: vec![
                (Attribute::CurrentX, Value::U16(1000)),
                (Attribute::CurrentY, Value::U16(2000)),
                (Attribute::ColorMode, Value::U8(1)),
            ],
            expected_command: DeviceCommand::SetColorXy {
                x: 1000,
                y: 2000,
                transition: Some(Duration::from_secs(2)),
            },
        },
        Case {
            name: "Identify",
            cluster: identify::CLUSTER,
            command: identify::IDENTIFY,
            payload: fields(&[(0, Value::U16(30))]),
            expected_values: vec![(Attribute::IdentifyTime, Value::U16(30))],
            expected_command: DeviceCommand::Identify {
                duration: Duration::from_secs(30),
            },
        },
    ];
    let harness = Harness::start();
    for (index, case) in cases.into_iter().enumerate() {
        // A fresh extended colour light per row: off (so `Toggle` turns it on), level 100.
        let name = format!("light-{index}");
        let initial = InitialValues::new()
            .value(Attribute::OnOff, false)
            .value(Attribute::CurrentLevel, Value::U8(100))
            .value(Attribute::ColorTemperatureMireds, Value::U16(300))
            .value(Attribute::ColorTempPhysicalMinMireds, Value::U16(153))
            .value(Attribute::ColorTempPhysicalMaxMireds, Value::U16(500))
            // Lights are off in this table, so the colour and level commands without an
            // On/Off effect need `ExecuteIfOff`.
            .value(Attribute::LevelOptions, Value::U8(1))
            .value(Attribute::ColorOptions, Value::U8(1));
        let light = harness.add(
            DeviceSpec::single(key(&name), &name, DeviceKind::ExtendedColorLight),
            initial,
        );
        let id = light.endpoints().unwrap()[0].endpoint.raw();
        let status = harness.invoke(id, case.cluster, case.command, case.payload);
        assert_eq!(status, Status::Success, "{}", case.name);
        for (attribute, value) in &case.expected_values {
            assert_eq!(
                harness.read(id, *attribute).as_ref(),
                Some(value),
                "{}: {attribute:?}",
                case.name
            );
            assert_eq!(
                light.value(0, *attribute).as_ref(),
                Some(value),
                "{}: cache of {attribute:?}",
                case.name
            );
        }
        let command = harness.next_command();
        assert_eq!(command.key, key(&name), "{}", case.name);
        assert_eq!(command.part, Some(0), "{}", case.name);
        assert_eq!(command.command, case.expected_command, "{}", case.name);
    }
    harness.no_command();
    harness.stop();
}

#[test]
fn on_level_is_applied_by_on() {
    let harness = Harness::start();
    harness.dimmable_light("lamp", false, 10);
    assert_eq!(
        harness.write(2, lc::CLUSTER, lc::ON_LEVEL, Value::U8(200)),
        Status::Success
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::Written {
            attribute: Attribute::OnLevel,
            value: Value::U8(200)
        }
    );
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::ON, Value::Null),
        Status::Success
    );
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(200))
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetLevel {
            level: 200,
            transition: None,
            on_off: Some(true)
        }
    );
    harness.stop();
}

#[test]
fn writable_attributes_persist() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    harness.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    let writes = [
        (lc::CLUSTER, lc::ON_LEVEL, Value::U8(77), Attribute::OnLevel),
        (
            on_off::CLUSTER,
            on_off::START_UP_ON_OFF,
            Value::U8(1),
            Attribute::StartUpOnOff,
        ),
        (
            lc::CLUSTER,
            lc::START_UP_CURRENT_LEVEL,
            Value::U8(50),
            Attribute::StartUpCurrentLevel,
        ),
        (
            lc::CLUSTER,
            lc::OPTIONS,
            Value::U8(1),
            Attribute::LevelOptions,
        ),
        (
            cc::CLUSTER,
            cc::OPTIONS,
            Value::U8(1),
            Attribute::ColorOptions,
        ),
        (
            cc::CLUSTER,
            cc::START_UP_COLOR_TEMPERATURE_MIREDS,
            Value::U16(400),
            Attribute::StartUpColorTemperatureMireds,
        ),
    ];
    for (cluster, attribute, value, typed) in &writes {
        assert_eq!(
            harness.write(2, *cluster, *attribute, value.clone()),
            Status::Success,
            "{typed:?}"
        );
        assert_eq!(harness.read(2, *typed), Some(value.clone()), "{typed:?}");
        assert_eq!(
            harness.next_command().command,
            DeviceCommand::Written {
                attribute: *typed,
                value: value.clone()
            }
        );
    }
    // A write outside the constraint is refused and leaves the value.
    assert_eq!(
        harness.write(2, on_off::CLUSTER, on_off::START_UP_ON_OFF, Value::U8(9)),
        Status::ConstraintError
    );
    assert_eq!(harness.read(2, Attribute::StartUpOnOff), Some(Value::U8(1)));
    harness.no_command();
    assert!(
        storage
            .keys()
            .contains(&"bridge/attributes/lamp".to_owned())
    );
    harness.stop();

    // After a restart the written values are back; the start-up ones take effect.
    let second = Harness::start_on(Arc::clone(&storage), Options::default());
    second.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    for (_, _, value, typed) in &writes {
        assert_eq!(second.read(2, *typed), Some(value.clone()), "{typed:?}");
    }
    // Forgetting the device deletes its values.
    block_on(second.bridge.forget_device(&key("lamp"))).unwrap();
    assert!(
        !storage
            .keys()
            .contains(&"bridge/attributes/lamp".to_owned())
    );
    second.stop();
}

#[test]
fn startup_values_never_invented() {
    let storage = Arc::new(MemoryStorage::new());
    // Without persisted start-up values the adapter's initial values stand and no command is
    // sent.
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    harness.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(100))
    );
    assert_eq!(
        harness.read(2, Attribute::ColorTemperatureMireds),
        Some(Value::U16(300))
    );
    harness.no_command();
    // A controller sets the start-up behaviour.
    assert_eq!(
        harness.write(
            2,
            on_off::CLUSTER,
            on_off::START_UP_ON_OFF,
            Value::U8(on_off::START_UP_ON)
        ),
        Status::Success
    );
    assert_eq!(
        harness.write(2, lc::CLUSTER, lc::START_UP_CURRENT_LEVEL, Value::U8(0)),
        Status::Success
    );
    assert_eq!(
        harness.write(
            2,
            cc::CLUSTER,
            cc::START_UP_COLOR_TEMPERATURE_MIREDS,
            Value::U16(100)
        ),
        Status::Success
    );
    for _ in 0..3 {
        harness.next_command();
    }
    harness.stop();

    // On the next start the persisted start-up values are applied as targets: on, minimum
    // level, the coldest colour temperature the device has (100 is clamped to 153).
    let second = Harness::start_on(Arc::clone(&storage), Options::default());
    second.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(second.read(2, Attribute::CurrentLevel), Some(Value::U8(1)));
    assert_eq!(
        second.read(2, Attribute::ColorTemperatureMireds),
        Some(Value::U16(153))
    );
    let mut commands = vec![
        second.next_command().command,
        second.next_command().command,
        second.next_command().command,
    ];
    commands.sort_by_key(|c| format!("{c:?}"));
    let mut expected = vec![
        DeviceCommand::SetOnOff { on: true },
        DeviceCommand::SetLevel {
            level: 1,
            transition: None,
            on_off: None,
        },
        DeviceCommand::SetColorTemperature {
            mireds: 153,
            transition: None,
        },
    ];
    expected.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(commands, expected);
    second.no_command();
    second.stop();

    // Null start-up values (the specification's "previous value") change nothing either.
    let third = Harness::start_on(Arc::clone(&storage), Options::default());
    third.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    for _ in 0..3 {
        third.next_command();
    }
    assert_eq!(
        third.write(2, on_off::CLUSTER, on_off::START_UP_ON_OFF, Value::Null),
        Status::Success
    );
    assert_eq!(
        third.write(2, lc::CLUSTER, lc::START_UP_CURRENT_LEVEL, Value::Null),
        Status::Success
    );
    assert_eq!(
        third.write(
            2,
            cc::CLUSTER,
            cc::START_UP_COLOR_TEMPERATURE_MIREDS,
            Value::Null
        ),
        Status::Success
    );
    third.stop();
    let fourth = Harness::start_on(storage, Options::default());
    fourth.add(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::ColorTemperatureLight),
        required_values(DeviceKind::ColorTemperatureLight),
    );
    assert_eq!(fourth.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    fourth.no_command();
    fourth.stop();
}

#[test]
fn unknown_command_is_unsupported() {
    let harness = Harness::start();
    harness.on_off_light("lamp", false);
    // A command the endpoint does not list is refused before it reaches the adapter; a command
    // on a cluster the endpoint does not have as well.
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, CommandId::new(0x7E), Value::Null),
        Status::UnsupportedCommand
    );
    assert_eq!(
        harness.invoke(2, lc::CLUSTER, lc::MOVE_TO_LEVEL, Value::Null),
        Status::UnsupportedCluster
    );
    // A malformed payload is an invalid command.
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::OFF_WITH_EFFECT, Value::Null),
        Status::InvalidCommand
    );
    harness.no_command();
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    harness.stop();
}

// --- device API ------------------------------------------------------------------------------

fn vendor_cluster() -> ClusterDescription {
    ClusterDescription {
        id: ClusterId::new(0xFFF1_FC01),
        revision: 1,
        feature_map: 0,
        attributes: vec![AttributeId::new(0)],
        accepted_commands: vec![CommandId::new(1)],
        generated_commands: vec![],
        events: vec![],
        manage_writes: vec![],
    }
}

fn light_with_vendor_cluster(harness: &Harness) -> DeviceHandle {
    let mut spec = DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::OnOffLight);
    spec.parts[0].extra_clusters.push(vendor_cluster());
    harness.add(
        spec,
        InitialValues::new().value(Attribute::OnOff, false).value(
            Attribute::Raw(vendor_cluster().id, AttributeId::new(0)),
            Value::U8(0),
        ),
    )
}

#[test]
fn raw_command_times_out() {
    let timer = ManualTimer::default();
    let harness = Harness::start_on(
        Arc::new(MemoryStorage::new()),
        Options {
            response_timeout: Duration::from_secs(1),
            timer: Some(Arc::new(timer.clone())),
        },
    );
    light_with_vendor_cluster(&harness);
    let vendor = vendor_cluster().id;
    let invoke = harness
        .fake
        .invoke(ep(2), vendor, CommandId::new(1), Value::U8(7));
    let client = thread::spawn(move || block_on(invoke));
    let command = harness.next_command();
    let DeviceCommand::Raw {
        cluster,
        command: id,
        payload,
        response,
    } = command.command
    else {
        panic!("a raw command, got {:?}", command.command);
    };
    assert_eq!(
        (cluster, id, payload),
        (vendor, CommandId::new(1), Value::U8(7))
    );
    // The adapter does not answer; the timeout passes; the bridge answers `Failure`.
    assert!(!client.is_finished());
    timer.fire();
    let answer = client.join().unwrap().unwrap();
    assert_eq!(answer.status, Status::Failure);
    // A late answer is refused.
    assert!(matches!(
        block_on(response.succeed()),
        Err(Error::Engine(matter_rs_engine::Error::UnknownCorrelation(
            _
        )))
    ));
    harness.stop();
}

#[test]
fn raw_command_and_write_reach_the_adapter_with_a_response_handle() {
    let harness = Harness::start();
    let light = light_with_vendor_cluster(&harness);
    let vendor = vendor_cluster().id;
    // A raw command answered by the adapter with a payload.
    let invoke = harness
        .fake
        .invoke(ep(2), vendor, CommandId::new(1), Value::Null);
    let client = thread::spawn(move || block_on(invoke));
    let command = harness.next_command();
    let DeviceCommand::Raw { response, .. } = command.command else {
        panic!("a raw command");
    };
    block_on(response.respond(Response::with_payload(Value::U8(42)))).unwrap();
    let answer = client.join().unwrap().unwrap();
    assert_eq!(answer.status, Status::Success);
    assert_eq!(answer.payload, Some(Value::U8(42)));
    // A write forwarded and accepted: the engine stores it, the bridge's cache follows.
    let write = harness
        .fake
        .write(ep(2), vendor, AttributeId::new(0), Value::U8(5));
    let client = thread::spawn(move || block_on(write));
    let command = harness.next_command();
    let DeviceCommand::Write {
        attribute,
        value,
        response,
    } = command.command
    else {
        panic!("a write");
    };
    assert_eq!(attribute, Attribute::Raw(vendor, AttributeId::new(0)));
    assert_eq!(value, Value::U8(5));
    block_on(response.succeed()).unwrap();
    assert_eq!(client.join().unwrap().unwrap().status, Status::Success);
    assert_eq!(
        harness.fake.read(ep(2), vendor, AttributeId::new(0)),
        Some(Value::U8(5))
    );
    assert_eq!(
        light.value(0, Attribute::Raw(vendor, AttributeId::new(0))),
        Some(Value::U8(5))
    );
    // A write refused by the adapter leaves the value.
    let write = harness
        .fake
        .write(ep(2), vendor, AttributeId::new(0), Value::U8(9));
    let client = thread::spawn(move || block_on(write));
    let DeviceCommand::Write { response, .. } = harness.next_command().command else {
        panic!("a write");
    };
    block_on(response.fail(Status::ConstraintError)).unwrap();
    assert_eq!(
        client.join().unwrap().unwrap().status,
        Status::ConstraintError
    );
    assert_eq!(
        harness.fake.read(ep(2), vendor, AttributeId::new(0)),
        Some(Value::U8(5))
    );
    // A dropped handle is a failure.
    let invoke = harness
        .fake
        .invoke(ep(2), vendor, CommandId::new(1), Value::Null);
    let client = thread::spawn(move || block_on(invoke));
    drop(harness.next_command());
    assert_eq!(client.join().unwrap().unwrap().status, Status::Failure);
    // The adapter sets a raw attribute of the extra cluster like any other.
    block_on(light.set(0, Attribute::Raw(vendor, AttributeId::new(0)), Value::U8(1))).unwrap();
    assert_eq!(
        harness.fake.read(ep(2), vendor, AttributeId::new(0)),
        Some(Value::U8(1))
    );
    harness.stop();
}

#[test]
fn device_errors_are_isolated() {
    let harness = Harness::start();
    let a = harness.dimmable_light("a", true, 100);
    let b = harness.dimmable_light("b", true, 50);
    // Wrong type, out of range, unknown attribute, unknown part: each an error on `a` only.
    assert!(matches!(
        block_on(a.set(0, Attribute::OnOff, Value::U8(1))),
        Err(Error::InvalidValue { .. })
    ));
    assert!(matches!(
        block_on(a.set(0, Attribute::CurrentLevel, Value::U8(0))),
        Err(Error::InvalidValue { .. })
    ));
    assert_eq!(
        block_on(a.set(0, Attribute::Temperature, Value::I16(1))),
        Err(Error::UnknownAttribute {
            key: key("a"),
            part: 0,
            attribute: Attribute::Temperature
        })
    );
    assert_eq!(
        block_on(a.set(1, Attribute::OnOff, false)),
        Err(Error::UnknownPart {
            key: key("a"),
            part: 1
        })
    );
    assert_eq!(
        block_on(a.emit(
            0,
            matter_rs_bridge::DeviceEvent::InitialPress { position: 1 }
        )),
        Err(Error::UnsupportedEvent {
            key: key("a"),
            part: 0
        })
    );
    // `a` itself is unchanged, and so is `b`.
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(100))
    );
    assert_eq!(harness.read(3, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(
        harness.read(3, Attribute::CurrentLevel),
        Some(Value::U8(50))
    );
    assert!(a.is_reachable());
    assert!(b.is_reachable());
    // A removed device's handle fails while the other keeps working.
    block_on(harness.bridge.remove_device(&key("a"))).unwrap();
    assert_eq!(
        block_on(a.set_reachable(false)),
        Err(Error::UnknownDevice(key("a")))
    );
    assert_eq!(a.endpoints(), Err(Error::UnknownDevice(key("a"))));
    block_on(b.set(0, Attribute::CurrentLevel, Value::U8(60))).unwrap();
    assert_eq!(
        harness.read(3, Attribute::CurrentLevel),
        Some(Value::U8(60))
    );
    assert!(
        harness
            .fake
            .attribute_log()
            .iter()
            .all(|v| v.endpoint == ep(3))
    );
    harness.stop();
}

#[test]
fn contact_sensor_change_emits_state_change() {
    let harness = Harness::start();
    let contact = harness.add(
        DeviceSpec::single(key("door"), "Door", DeviceKind::ContactSensor),
        InitialValues::new().value(Attribute::StateValue, true),
    );
    block_on(contact.set(0, Attribute::StateValue, false)).unwrap();
    // Setting the same value again reports no change.
    block_on(contact.set(0, Attribute::StateValue, false)).unwrap();
    assert_eq!(
        harness.read(2, Attribute::StateValue),
        Some(Value::Bool(false))
    );
    assert_eq!(
        harness.fake.event_log(),
        vec![EmittedEvent {
            endpoint: ep(2),
            cluster: boolean_state::CLUSTER,
            event: boolean_state::STATE_CHANGE,
            payload: Value::Struct(vec![(0, Value::Bool(false))]),
        }]
    );
    harness.stop();
}

#[test]
fn duplicate_device_is_rejected_and_nothing_is_left_after_a_failed_add() {
    let harness = Harness::start();
    harness.on_off_light("lamp", false);
    let error = block_on(harness.bridge.add_device(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    ))
    .unwrap_err();
    assert_eq!(error, Error::DuplicateDevice(key("lamp")));
    // An engine with room for two endpoints refuses the composed device's third; the bridge
    // removes what it added.
    let limited = FakeEngine::with_capabilities(matter_rs_engine::Capabilities {
        max_endpoints: Some(2),
        ..matter_rs_engine::Capabilities::unbounded()
    });
    let bridge = block_on(Bridge::start(
        Box::new(limited.clone()),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        Arc::new(MemoryStorage::new()),
    ))
    .unwrap();
    let (spec, initial) = composed_strip();
    let error = block_on(bridge.add_device(spec, initial)).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Engine(matter_rs_engine::Error::CapacityExceeded { .. })
        ),
        "{error:?}"
    );
    assert!(limited.endpoints().is_empty());
    assert!(bridge.devices().is_empty());
    block_on(bridge.stop()).unwrap();
    harness.stop();
}

#[test]
fn node_lifecycle_passes_through() {
    let harness = Harness::start();
    let state = block_on(harness.bridge.commissioning_state()).unwrap();
    assert!(!state.commissioned);
    let info = block_on(harness.bridge.pairing_info()).unwrap();
    assert_eq!(info.discriminator, 3840);
    assert!(block_on(harness.bridge.fabrics()).unwrap().is_empty());
    block_on(harness.bridge.close_commissioning_window()).unwrap();
    assert_eq!(
        block_on(harness.bridge.commissioning_state())
            .unwrap()
            .window,
        None
    );
    block_on(
        harness
            .bridge
            .open_commissioning_window(matter_rs_engine::Window::Basic, Duration::from_secs(60)),
    )
    .unwrap();
    assert_eq!(
        block_on(harness.bridge.commissioning_state())
            .unwrap()
            .window,
        Some(matter_rs_engine::Window::Basic)
    );
    assert_eq!(
        harness.bridge.capabilities(),
        matter_rs_engine::Capabilities::unbounded()
    );
    harness.stop();
}

#[test]
fn factory_reset_forgets_removed_devices_and_written_values() {
    let storage = Arc::new(MemoryStorage::new());
    let harness = Harness::start_on(Arc::clone(&storage), Options::default());
    harness.dimmable_light("kept", true, 100);
    harness.on_off_light("removed", true);
    assert_eq!(
        harness.write(2, lc::CLUSTER, lc::ON_LEVEL, Value::U8(7)),
        Status::Success
    );
    harness.next_command();
    block_on(harness.bridge.remove_device(&key("removed"))).unwrap();
    block_on(harness.bridge.factory_reset()).unwrap();
    assert_eq!(harness.bridge.reserved_endpoints(), vec![ep(2)]);
    assert!(
        !storage
            .keys()
            .iter()
            .any(|k| k.starts_with("bridge/attributes/"))
    );
    // The kept device keeps its endpoint and number; a new device gets the next number.
    assert_eq!(harness.fake.endpoints().len(), 1);
    let new = harness.on_off_light("new", false);
    assert_eq!(new.endpoints().unwrap()[0].endpoint, ep(4));
    harness.stop();
}

#[test]
fn bridge_futures_are_send() {
    fn assert_send<T: Send>(_: &T) {}
    let fake = FakeEngine::new();
    let start = Bridge::start(
        Box::new(fake.clone()),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        Arc::new(MemoryStorage::new()),
    );
    assert_send(&start);
    let bridge = block_on(start).unwrap();
    assert_send(&bridge.next_command());
    assert_send(&bridge.next_event());
    let add = bridge.add_device(
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    assert_send(&add);
    let light = block_on(add).unwrap();
    assert_send(&light.set(0, Attribute::OnOff, true));
    assert_send(&light.set_reachable(false));
    assert_send(&bridge.remove_device(&key("lamp")));
    assert_send(&bridge.stop());
    block_on(bridge.stop()).unwrap();
}

#[test]
fn generic_switch_events() {
    let harness = Harness::start();
    let button = harness.add(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("button"),
            name: "Button".into(),
            parts: vec![
                PartSpec::new(DeviceKind::GenericSwitch)
                    .with_feature(PartFeature::SwitchRelease)
                    .with_feature(PartFeature::SwitchLongPress)
                    .with_feature(PartFeature::SwitchMultiPress),
            ],
        },
        InitialValues::new(),
    );
    let description = harness.endpoint(2);
    assert_eq!(
        description.device_types[0],
        DeviceKind::GenericSwitch.device_type()
    );
    let cluster = description.cluster(switch::CLUSTER).unwrap();
    assert_eq!(cluster.feature_map, 0x1E);
    assert_eq!(
        harness.read(2, Attribute::NumberOfPositions),
        Some(Value::U8(2))
    );
    assert_eq!(
        harness.read(2, Attribute::CurrentPosition),
        Some(Value::U8(0))
    );
    assert_eq!(
        harness.read(2, Attribute::MultiPressMax),
        Some(Value::U8(2))
    );

    // A short press, a long press and a double press, as the adapter sees them.
    let presses = [
        DeviceEvent::InitialPress { position: 1 },
        DeviceEvent::ShortRelease {
            previous_position: 1,
        },
        DeviceEvent::InitialPress { position: 1 },
        DeviceEvent::LongPress { position: 1 },
        DeviceEvent::LongRelease {
            previous_position: 1,
        },
        DeviceEvent::InitialPress { position: 1 },
        DeviceEvent::ShortRelease {
            previous_position: 1,
        },
        DeviceEvent::InitialPress { position: 1 },
        DeviceEvent::MultiPressOngoing {
            position: 1,
            count: 2,
        },
        DeviceEvent::ShortRelease {
            previous_position: 1,
        },
        DeviceEvent::MultiPressComplete {
            previous_position: 1,
            count: 2,
        },
    ];
    let mut positions = Vec::new();
    for press in presses {
        block_on(button.emit(0, press)).unwrap();
        positions.push(harness.read(2, Attribute::CurrentPosition).unwrap());
    }
    // `CurrentPosition` follows: pressed while held, idle after every release.
    assert_eq!(
        positions,
        [1, 0, 1, 1, 0, 1, 0, 1, 1, 0, 0].map(Value::U8).to_vec()
    );
    // The events reach the engine in order with the Switch cluster's fields.
    let events: Vec<(matter_rs_engine::EventId, Value)> = harness
        .fake
        .event_log()
        .into_iter()
        .map(|e| {
            assert_eq!(e.endpoint, ep(2));
            assert_eq!(e.cluster, switch::CLUSTER);
            (e.event, e.payload)
        })
        .collect();
    let position = |p: u8| Value::Struct(vec![(0, Value::U8(p))]);
    let counted = |p: u8, n: u8| Value::Struct(vec![(0, Value::U8(p)), (1, Value::U8(n))]);
    assert_eq!(
        events,
        vec![
            (switch::INITIAL_PRESS, position(1)),
            (switch::SHORT_RELEASE, position(1)),
            (switch::INITIAL_PRESS, position(1)),
            (switch::LONG_PRESS, position(1)),
            (switch::LONG_RELEASE, position(1)),
            (switch::INITIAL_PRESS, position(1)),
            (switch::SHORT_RELEASE, position(1)),
            (switch::INITIAL_PRESS, position(1)),
            (switch::MULTI_PRESS_ONGOING, counted(1, 2)),
            (switch::SHORT_RELEASE, position(1)),
            (switch::MULTI_PRESS_COMPLETE, counted(1, 2)),
        ]
    );
    // A raw event of an unlisted cluster is refused; a switch event on a light as well.
    assert_eq!(
        block_on(button.emit(
            0,
            DeviceEvent::Raw {
                cluster: on_off::CLUSTER,
                event: matter_rs_engine::EventId::new(0),
                payload: Value::Null,
            }
        )),
        Err(Error::UnsupportedEvent {
            key: key("button"),
            part: 0
        })
    );
    harness.stop();
}

#[test]
fn a_generic_switch_serves_and_accepts_only_what_its_features_name() {
    let harness = Harness::start();
    // A button that only knows a single press: momentary with release, nothing else.
    let button = harness.add(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("button"),
            name: "Button".into(),
            parts: vec![
                PartSpec::new(DeviceKind::GenericSwitch).with_feature(PartFeature::SwitchRelease),
            ],
        },
        InitialValues::new(),
    );
    let description = harness.endpoint(2);
    let cluster = description.cluster(switch::CLUSTER).unwrap();
    assert_eq!(cluster.feature_map, 0x06);
    assert_eq!(
        cluster.attributes,
        vec![switch::NUMBER_OF_POSITIONS, switch::CURRENT_POSITION]
    );
    assert_eq!(
        cluster.events,
        vec![switch::INITIAL_PRESS, switch::SHORT_RELEASE]
    );
    assert_eq!(harness.read(2, Attribute::MultiPressMax), None);

    // The press itself is taken.
    block_on(button.emit(0, DeviceEvent::InitialPress { position: 1 })).unwrap();
    block_on(button.emit(
        0,
        DeviceEvent::ShortRelease {
            previous_position: 1,
        },
    ))
    .unwrap();
    // What the features exclude is refused, and never reaches the engine.
    let unsupported = Err(Error::UnsupportedEvent {
        key: key("button"),
        part: 0,
    });
    for excluded in [
        DeviceEvent::LongPress { position: 1 },
        DeviceEvent::LongRelease {
            previous_position: 1,
        },
        DeviceEvent::MultiPressOngoing {
            position: 1,
            count: 2,
        },
        DeviceEvent::MultiPressComplete {
            previous_position: 1,
            count: 1,
        },
    ] {
        assert_eq!(
            block_on(button.emit(0, excluded.clone())),
            unsupported,
            "{excluded:?}"
        );
    }
    let emitted: Vec<matter_rs_engine::EventId> = harness
        .fake
        .event_log()
        .into_iter()
        .map(|e| e.event)
        .collect();
    assert_eq!(emitted, vec![switch::INITIAL_PRESS, switch::SHORT_RELEASE]);
    assert_eq!(
        block_on(button.set(0, Attribute::MultiPressMax, Value::U8(3))),
        Err(Error::UnknownAttribute {
            key: key("button"),
            part: 0,
            attribute: Attribute::MultiPressMax,
        })
    );

    // A multi-press without the release is a combination the Switch cluster forbids.
    let refused = block_on(harness.bridge.add_device(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("remote"),
            name: "Remote".into(),
            parts: vec![
                    PartSpec::new(DeviceKind::GenericSwitch)
                        .with_feature(PartFeature::SwitchMultiPress),
                ],
        },
        InitialValues::new(),
    ));
    assert!(
        matches!(&refused, Err(Error::InvalidSpec { reason, .. }) if reason.contains("SwitchMultiPress, which needs SwitchRelease")),
        "{refused:?}"
    );
    harness.stop();
}

/// A window covering with these features on endpoint 2.
fn covering(harness: &Harness, features: &[PartFeature]) -> DeviceHandle {
    let mut part = PartSpec::new(DeviceKind::WindowCovering);
    part.features = features.to_vec();
    harness.add(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("blind"),
            name: "Blind".into(),
            parts: vec![part],
        },
        InitialValues::new(),
    )
}

#[test]
fn a_window_covering_serves_what_its_features_name() {
    for (features, feature_map, commands) in [
        (&[][..], 0x01, vec![0x00, 0x01, 0x02]),
        (
            &[PartFeature::LiftPosition][..],
            0x05,
            vec![0x00, 0x01, 0x02, 0x05],
        ),
        (
            &[PartFeature::LiftPosition, PartFeature::TiltPosition][..],
            0x17,
            vec![0x00, 0x01, 0x02, 0x05, 0x08],
        ),
    ] {
        let harness = Harness::start();
        covering(&harness, features);
        let description = harness.endpoint(2);
        assert_eq!(
            description.device_types[0],
            DeviceKind::WindowCovering.device_type()
        );
        assert_eq!(description.device_types[0].id.raw(), 0x0202);
        let cluster = description.cluster(wc::CLUSTER).unwrap();
        assert_eq!(cluster.feature_map, feature_map);
        let accepted: Vec<u32> = cluster.accepted_commands.iter().map(|c| c.raw()).collect();
        assert_eq!(accepted, commands);
        assert_eq!(
            harness.read(2, Attribute::CoveringOperationalStatus),
            Some(Value::U8(0))
        );
        let lift = features.contains(&PartFeature::LiftPosition);
        for attribute in [Attribute::LiftPosition, Attribute::TargetLiftPosition] {
            assert_eq!(harness.read(2, attribute), lift.then_some(Value::Null));
        }
        let tilt = features.contains(&PartFeature::TiltPosition);
        for attribute in [Attribute::TiltPosition, Attribute::TargetTiltPosition] {
            assert_eq!(harness.read(2, attribute), tilt.then_some(Value::Null));
        }
        harness.stop();
    }
}

#[test]
fn window_covering_commands_reach_the_adapter_and_reports_end_the_movement() {
    let harness = Harness::start();
    let blind = covering(
        &harness,
        &[PartFeature::LiftPosition, PartFeature::TiltPosition],
    );
    block_on(blind.set(0, Attribute::LiftPosition, Value::U16(2000))).unwrap();
    block_on(blind.set(0, Attribute::TiltPosition, Value::U16(0))).unwrap();
    // A covering that stands still is where it is meant to be.
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(2000))
    );
    let status = || harness.read(2, Attribute::CoveringOperationalStatus);
    let command = || {
        let event = harness.next_command();
        assert_eq!((event.key, event.part), (key("blind"), Some(0)));
        event.command
    };

    // GoToLiftPercentage: the target is set, the covering closes, the adapter is told.
    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_LIFT_PERCENTAGE,
            fields(&[(0, Value::U16(7500))])
        ),
        Status::Success
    );
    assert_eq!(
        command(),
        DeviceCommand::SetLiftPosition {
            percent100ths: 7500
        }
    );
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(7500))
    );
    assert_eq!(
        harness.read(2, Attribute::LiftPosition),
        Some(Value::U16(2000))
    );
    assert_eq!(status(), Some(Value::U8(0b00_10_10)));

    // The adapter reports the new position: the movement is over.
    block_on(blind.set(0, Attribute::LiftPosition, Value::U16(7500))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::LiftPosition),
        Some(Value::U16(7500))
    );
    assert_eq!(status(), Some(Value::U8(0)));
    assert_eq!(
        blind.value(0, Attribute::CoveringOperationalStatus),
        Some(Value::U8(0))
    );

    // Open, and a stop on the way.
    assert_eq!(
        harness.invoke(2, wc::CLUSTER, wc::UP_OR_OPEN, Value::Null),
        Status::Success
    );
    assert_eq!(command(), DeviceCommand::OpenCovering);
    assert_eq!(status(), Some(Value::U8(0b00_01_01)));
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(0))
    );
    assert_eq!(
        harness.invoke(2, wc::CLUSTER, wc::STOP_MOTION, Value::Null),
        Status::Success
    );
    assert_eq!(command(), DeviceCommand::StopCovering);
    assert_eq!(status(), Some(Value::U8(0)));
    block_on(blind.set(0, Attribute::LiftPosition, Value::U16(4100))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(4100))
    );
    assert_eq!(
        blind.value(0, Attribute::TargetLiftPosition),
        Some(Value::U16(4100))
    );

    // Close and the tilt.
    assert_eq!(
        harness.invoke(2, wc::CLUSTER, wc::DOWN_OR_CLOSE, Value::Null),
        Status::Success
    );
    assert_eq!(command(), DeviceCommand::CloseCovering);
    assert_eq!(status(), Some(Value::U8(0b10_10_10)));
    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_TILT_PERCENTAGE,
            fields(&[(0, Value::U16(5000))])
        ),
        Status::Success
    );
    assert_eq!(
        command(),
        DeviceCommand::SetTiltPosition {
            percent100ths: 5000
        }
    );

    // Out of range: the Matter status, nothing set, nothing for the adapter.
    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_LIFT_PERCENTAGE,
            fields(&[(0, Value::U16(10001))])
        ),
        Status::ConstraintError
    );
    assert_eq!(
        harness.invoke(2, wc::CLUSTER, wc::GO_TO_LIFT_PERCENTAGE, Value::Null),
        Status::InvalidCommand
    );
    harness.no_command();
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(10000))
    );

    // The attributes are the bridge's: a client cannot write them, and a position out of
    // range from the adapter is refused.
    assert_eq!(
        harness.write(2, wc::CLUSTER, wc::MODE, Value::U8(1)),
        Status::UnsupportedWrite
    );
    assert!(matches!(
        block_on(blind.set(0, Attribute::LiftPosition, Value::U16(10001))),
        Err(Error::InvalidValue { .. })
    ));
    harness.stop();
}

#[test]
fn a_window_covering_without_position_refuses_positions() {
    let harness = Harness::start();
    let blind = covering(&harness, &[]);
    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_LIFT_PERCENTAGE,
            fields(&[(0, Value::U16(5000))])
        ),
        Status::UnsupportedCommand
    );
    harness.no_command();
    assert!(matches!(
        block_on(blind.set(0, Attribute::LiftPosition, Value::U16(5000))),
        Err(Error::UnknownAttribute { .. })
    ));
    for (command, expected) in [
        (wc::UP_OR_OPEN, DeviceCommand::OpenCovering),
        (wc::DOWN_OR_CLOSE, DeviceCommand::CloseCovering),
        (wc::STOP_MOTION, DeviceCommand::StopCovering),
    ] {
        assert_eq!(
            harness.invoke(2, wc::CLUSTER, command, Value::Null),
            Status::Success
        );
        assert_eq!(harness.next_command().command, expected);
        assert_eq!(
            harness.read(2, Attribute::CoveringOperationalStatus),
            Some(Value::U8(0))
        );
    }
    harness.stop();
}

// --- thermostats ------------------------------------------------------------------------------

const THERMOSTAT_AUTO: &[PartFeature] = &[
    PartFeature::Heating,
    PartFeature::Cooling,
    PartFeature::AutoMode,
    PartFeature::RunningState,
    PartFeature::SystemModeOff,
    PartFeature::SystemModeHeat,
    PartFeature::SystemModeCool,
];

/// The values a thermostat with these features needs: 21.5 °C in the room, heating 20 °C
/// within 5 to 30 °C, cooling 26 °C within 16 to 32 °C, a dead band of 2 °C, idle and off.
fn thermostat_values(features: &[PartFeature]) -> InitialValues {
    let mut initial = InitialValues::new()
        .value(Attribute::LocalTemperature, Value::I16(2150))
        .value(Attribute::SystemMode, Value::U8(0));
    if features.contains(&PartFeature::Heating) {
        initial = initial
            .value(Attribute::OccupiedHeatingSetpoint, Value::I16(2000))
            .value(Attribute::AbsMinHeatSetpointLimit, Value::I16(500))
            .value(Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000));
    }
    if features.contains(&PartFeature::Cooling) {
        initial = initial
            .value(Attribute::OccupiedCoolingSetpoint, Value::I16(2600))
            .value(Attribute::AbsMinCoolSetpointLimit, Value::I16(1600))
            .value(Attribute::AbsMaxCoolSetpointLimit, Value::I16(3200));
    }
    if features.contains(&PartFeature::AutoMode) {
        initial = initial.value(Attribute::MinSetpointDeadBand, Value::I8(20));
    }
    if features.contains(&PartFeature::RunningState) {
        initial = initial.value(Attribute::ThermostatRunningState, Value::U16(0));
    }
    initial
}

fn thermostat_spec(features: &[PartFeature]) -> DeviceSpec {
    let mut part = PartSpec::new(DeviceKind::Thermostat);
    part.features = features.to_vec();
    DeviceSpec {
        layout: matter_rs_bridge::Layout::Composed,
        key: key("thermostat"),
        name: "Thermostat".into(),
        parts: vec![part],
    }
}

/// A thermostat with these features on endpoint 2.
fn thermostat(harness: &Harness, features: &[PartFeature]) -> DeviceHandle {
    harness.add(thermostat_spec(features), thermostat_values(features))
}

#[test]
fn a_thermostat_serves_what_its_features_name() {
    use PartFeature::{AutoMode, Cooling, Heating};
    let raw = |id| Attribute::Raw(th::CLUSTER, id);
    for (features, feature_map, sequence) in [
        (&[Heating][..], 0x01, 2),
        (&[Cooling][..], 0x02, 0),
        (&[Heating, Cooling][..], 0x03, 4),
        (&[Heating, Cooling, AutoMode][..], 0x23, 4),
    ] {
        let harness = Harness::start();
        thermostat(&harness, features);
        let description = harness.endpoint(2);
        assert_eq!(description.device_types[0].id.raw(), 0x0301);
        assert_eq!(
            description.device_types[0],
            DeviceKind::Thermostat.device_type()
        );
        let cluster = description.cluster(th::CLUSTER).unwrap();
        assert_eq!(cluster.feature_map, feature_map, "{features:?}");
        assert_eq!(cluster.revision, 11);
        assert_eq!(cluster.accepted_commands, vec![th::SETPOINT_RAISE_LOWER]);
        assert_eq!(
            harness.read(2, raw(th::CONTROL_SEQUENCE_OF_OPERATION)),
            Some(Value::U8(sequence)),
            "{features:?}"
        );
        assert_eq!(
            harness.read(2, Attribute::LocalTemperature),
            Some(Value::I16(2150))
        );
        let heating = features.contains(&Heating);
        let cooling = features.contains(&Cooling);
        // A setpoint comes with its limits, absolute and current, and only where the
        // thermostat has it.
        for (has, attribute, value) in [
            (heating, Attribute::OccupiedHeatingSetpoint, 2000),
            (heating, Attribute::AbsMinHeatSetpointLimit, 500),
            (heating, Attribute::AbsMaxHeatSetpointLimit, 3000),
            (heating, raw(th::MIN_HEAT_SETPOINT_LIMIT), 500),
            (heating, raw(th::MAX_HEAT_SETPOINT_LIMIT), 3000),
            (cooling, Attribute::OccupiedCoolingSetpoint, 2600),
            (cooling, Attribute::AbsMinCoolSetpointLimit, 1600),
            (cooling, Attribute::AbsMaxCoolSetpointLimit, 3200),
            (cooling, raw(th::MIN_COOL_SETPOINT_LIMIT), 1600),
            (cooling, raw(th::MAX_COOL_SETPOINT_LIMIT), 3200),
        ] {
            assert_eq!(
                harness.read(2, attribute),
                has.then_some(Value::I16(value)),
                "{features:?} {attribute:?}"
            );
        }
        assert_eq!(
            harness.read(2, Attribute::MinSetpointDeadBand),
            features.contains(&AutoMode).then_some(Value::I8(20))
        );
        // Not reported by the adapter: not served, and not zero either.
        assert_eq!(harness.read(2, Attribute::ThermostatRunningState), None);
        harness.stop();
    }
}

#[test]
fn a_thermostat_needs_its_features_and_their_values() {
    let harness = Harness::start();
    // Neither heating nor cooling.
    let error = block_on(harness.bridge.add_device(
        DeviceSpec::single(key("thermostat"), "Thermostat", DeviceKind::Thermostat),
        thermostat_values(THERMOSTAT_AUTO),
    ))
    .unwrap_err();
    let Error::InvalidSpec { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(reason.contains("neither heats nor cools"), "{reason}");
    // The auto mode without a cooling setpoint.
    let error = block_on(harness.bridge.add_device(
        thermostat_spec(&[PartFeature::Heating, PartFeature::AutoMode]),
        thermostat_values(THERMOSTAT_AUTO),
    ))
    .unwrap_err();
    assert!(matches!(error, Error::InvalidSpec { .. }), "{error:?}");

    // Every value the features serve is the adapter's to give: none is defaulted.
    let full = thermostat_values(THERMOSTAT_AUTO);
    let required = DeviceKind::Thermostat.required_attributes_with(THERMOSTAT_AUTO);
    assert_eq!(required.len(), 10);
    for missing in required {
        let mut initial = InitialValues::new();
        for (part, attribute, value) in full.iter() {
            if attribute != missing {
                initial = initial.with(part, attribute, value.clone());
            }
        }
        let error = block_on(
            harness
                .bridge
                .add_device(thermostat_spec(THERMOSTAT_AUTO), initial),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::MissingInitialValue {
                key: key("thermostat"),
                part: 0,
                attribute: missing,
            }
        );
    }
    // A value for a setpoint the thermostat does not have is refused.
    let error = block_on(harness.bridge.add_device(
        thermostat_spec(&[PartFeature::Heating]),
        thermostat_values(&[PartFeature::Heating, PartFeature::Cooling]),
    ))
    .unwrap_err();
    assert!(matches!(error, Error::UnknownAttribute { .. }), "{error:?}");
    assert!(harness.bridge.devices().is_empty());
    harness.stop();
}

#[test]
fn thermostat_writes_reach_the_adapter_within_the_limits() {
    let harness = Harness::start();
    let device = thermostat(&harness, THERMOSTAT_AUTO);
    let heating = Attribute::OccupiedHeatingSetpoint;
    let cooling = Attribute::OccupiedCoolingSetpoint;
    let write = |attribute: Attribute, value: Value| {
        let (cluster, id) = attribute.path();
        harness.write(2, cluster, id, value)
    };
    let command = || {
        let event = harness.next_command();
        assert_eq!((event.key, event.part), (key("thermostat"), Some(0)));
        event.command
    };

    // A setpoint within its limits: served to controllers and passed on.
    assert_eq!(write(heating, Value::I16(2250)), Status::Success);
    assert_eq!(
        command(),
        DeviceCommand::SetHeatingSetpoint { temperature: 2250 }
    );
    assert_eq!(harness.read(2, heating), Some(Value::I16(2250)));
    assert_eq!(device.value(0, heating), Some(Value::I16(2250)));
    assert_eq!(harness.read(2, cooling), Some(Value::I16(2600)));

    // Beyond a limit: the Matter status, nothing set, nothing for the adapter.
    assert_eq!(write(heating, Value::I16(3050)), Status::ConstraintError);
    assert_eq!(write(heating, Value::I16(450)), Status::ConstraintError);
    assert_eq!(write(cooling, Value::I16(1550)), Status::ConstraintError);
    harness.no_command();
    assert_eq!(harness.read(2, heating), Some(Value::I16(2250)));

    // Closer than the dead band: the other setpoint moves with it, in the engine, in the
    // bridge and at the adapter.
    assert_eq!(write(heating, Value::I16(2500)), Status::Success);
    assert_eq!(
        command(),
        DeviceCommand::SetHeatingSetpoint { temperature: 2500 }
    );
    assert_eq!(
        command(),
        DeviceCommand::SetCoolingSetpoint { temperature: 2700 }
    );
    assert_eq!(harness.read(2, heating), Some(Value::I16(2500)));
    assert_eq!(harness.read(2, cooling), Some(Value::I16(2700)));
    assert_eq!(device.value(0, cooling), Some(Value::I16(2700)));
    assert_eq!(write(cooling, Value::I16(2300)), Status::Success);
    assert_eq!(
        command(),
        DeviceCommand::SetCoolingSetpoint { temperature: 2300 }
    );
    assert_eq!(
        command(),
        DeviceCommand::SetHeatingSetpoint { temperature: 2100 }
    );
    assert_eq!(harness.read(2, heating), Some(Value::I16(2100)));

    // SetpointRaiseLower, in tenths of a degree.
    assert_eq!(
        harness.invoke(
            2,
            th::CLUSTER,
            th::SETPOINT_RAISE_LOWER,
            fields(&[(0, Value::U8(th::RAISE_LOWER_BOTH)), (1, Value::I8(-10))])
        ),
        Status::Success
    );
    assert_eq!(
        command(),
        DeviceCommand::SetHeatingSetpoint { temperature: 2000 }
    );
    assert_eq!(
        command(),
        DeviceCommand::SetCoolingSetpoint { temperature: 2200 }
    );
    assert_eq!(harness.read(2, heating), Some(Value::I16(2000)));
    assert_eq!(harness.read(2, cooling), Some(Value::I16(2200)));
    assert_eq!(
        harness.invoke(
            2,
            th::CLUSTER,
            th::SETPOINT_RAISE_LOWER,
            fields(&[(0, Value::U8(7)), (1, Value::I8(1))])
        ),
        Status::InvalidCommand
    );

    // The system mode: every mode the part names, and no other.
    for (value, mode) in [
        (4, SystemMode::Heat),
        (3, SystemMode::Cool),
        (1, SystemMode::Auto),
        (0, SystemMode::Off),
    ] {
        assert_eq!(
            write(Attribute::SystemMode, Value::U8(value)),
            Status::Success
        );
        assert_eq!(command(), DeviceCommand::SetSystemMode { mode });
        assert_eq!(
            harness.read(2, Attribute::SystemMode),
            Some(Value::U8(value))
        );
        assert_eq!(mode.value(), value);
        assert_eq!(SystemMode::from_value(value), Some(mode));
    }
    for value in [2, 5, 7, 8, 9, 10] {
        assert_eq!(
            write(Attribute::SystemMode, Value::U8(value)),
            Status::ConstraintError,
            "{value}"
        );
    }
    assert_eq!(SystemMode::from_value(7), None);
    harness.no_command();
    assert_eq!(harness.read(2, Attribute::SystemMode), Some(Value::U8(0)));

    // What the device says is the adapter's to report, and never a controller's to write.
    for (attribute, value) in [
        (Attribute::LocalTemperature, Value::I16(1900)),
        (Attribute::AbsMaxHeatSetpointLimit, Value::I16(3500)),
        (Attribute::MinSetpointDeadBand, Value::I8(5)),
        (Attribute::ThermostatRunningState, Value::U16(1)),
        (
            Attribute::Raw(th::CLUSTER, th::CONTROL_SEQUENCE_OF_OPERATION),
            Value::U8(2),
        ),
        (
            Attribute::Raw(th::CLUSTER, th::MAX_HEAT_SETPOINT_LIMIT),
            Value::I16(2500),
        ),
    ] {
        assert_eq!(write(attribute, value), Status::UnsupportedWrite);
    }
    harness.no_command();
    harness.stop();
}

#[test]
fn thermostat_reports_are_served_and_checked() {
    let harness = Harness::start();
    let device = thermostat(&harness, THERMOSTAT_AUTO);
    block_on(device.set(0, Attribute::LocalTemperature, Value::I16(1875))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::LocalTemperature),
        Some(Value::I16(1875))
    );
    // A temperature that is not known is null, never a number.
    block_on(device.set(0, Attribute::LocalTemperature, Value::Null)).unwrap();
    assert_eq!(
        harness.read(2, Attribute::LocalTemperature),
        Some(Value::Null)
    );
    block_on(device.set(0, Attribute::ThermostatRunningState, Value::U8(1))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::ThermostatRunningState),
        Some(Value::U16(1))
    );
    // The device takes a wider range now: both limits follow in one step, and the next
    // write is measured against them.
    block_on(device.set(0, Attribute::AbsMaxHeatSetpointLimit, Value::I16(2100))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::Raw(th::CLUSTER, th::MAX_HEAT_SETPOINT_LIMIT)),
        Some(Value::I16(2100))
    );
    let (cluster, id) = Attribute::OccupiedHeatingSetpoint.path();
    assert_eq!(
        harness.write(2, cluster, id, Value::I16(2150)),
        Status::ConstraintError
    );
    // The setpoint the device reports is taken as it is, also beyond what a controller
    // may write: the device is the truth.
    block_on(device.set(0, Attribute::OccupiedHeatingSetpoint, Value::I16(2500))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2500))
    );
    assert_eq!(
        harness.read(2, Attribute::OccupiedCoolingSetpoint),
        Some(Value::I16(2600))
    );
    block_on(device.set(0, Attribute::SystemMode, Value::U8(1))).unwrap();
    assert_eq!(harness.read(2, Attribute::SystemMode), Some(Value::U8(1)));
    for (attribute, value) in [
        (Attribute::SystemMode, Value::U8(2)),
        (Attribute::SystemMode, Value::U8(10)),
        (Attribute::MinSetpointDeadBand, Value::I8(-1)),
        (Attribute::OccupiedHeatingSetpoint, Value::Null),
        (Attribute::ThermostatRunningState, Value::U16(0x80)),
    ] {
        assert!(
            matches!(
                block_on(device.set(0, attribute, value.clone())),
                Err(Error::InvalidValue { .. })
            ),
            "{attribute:?} {value:?}"
        );
    }
    harness.no_command();
    harness.stop();

    // A thermostat that only heats is never in a cooling or an automatic mode.
    let harness = Harness::start();
    let device = thermostat(&harness, &[PartFeature::Heating]);
    for mode in [1, 3] {
        let error = block_on(device.set(0, Attribute::SystemMode, Value::U8(mode))).unwrap_err();
        let Error::InvalidValue { reason, .. } = &error else {
            panic!("{error:?}");
        };
        assert!(reason.contains("needs the feature"), "{reason}");
    }
    block_on(device.set(0, Attribute::SystemMode, Value::U8(4))).unwrap();
    assert_eq!(harness.read(2, Attribute::SystemMode), Some(Value::U8(4)));
    harness.stop();
}

/// Whether a sleep ended, and who waits for it.
type SleepState = Mutex<(bool, Option<Waker>)>;

/// A sleep the clock was asked for, with its duration; gone once its future is dropped.
type Sleep = (Duration, std::sync::Weak<SleepState>);

/// A clock the test controls: every sleep is recorded with its duration and ends only when the
/// test fires it. A sleep that is dropped counts as cancelled.
#[derive(Clone, Default)]
struct Clock {
    sleeps: Arc<Mutex<Vec<Sleep>>>,
}

impl Clock {
    /// The durations of the sleeps that neither ended nor were dropped, oldest first.
    fn live(&self) -> Vec<Duration> {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(duration, shared)| {
                let shared = shared.upgrade()?;
                let fired = shared.lock().unwrap().0;
                (!fired).then_some(*duration)
            })
            .collect()
    }

    /// Ends the live sleep with this duration.
    fn fire(&self, duration: Duration) {
        let waker = {
            let sleeps = self.sleeps.lock().unwrap();
            let shared = sleeps
                .iter()
                .filter(|(d, _)| *d == duration)
                .filter_map(|(_, shared)| shared.upgrade())
                .find(|shared| !shared.lock().unwrap().0)
                .expect("a live sleep of this duration");
            let mut state = shared.lock().unwrap();
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Timer for Clock {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let shared = Arc::new(Mutex::new((false, None::<Waker>)));
        self.sleeps
            .lock()
            .unwrap()
            .push((duration, Arc::downgrade(&shared)));
        Box::pin(core::future::poll_fn(move |cx| {
            let mut state = shared.lock().unwrap();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }))
    }
}

/// Waits until the condition holds; the product thread works on its own.
fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// A covering on endpoint 2 with a lift position at 2000, on a clock the test controls. The
/// long response timeout is a sleep of its own on the clock.
fn timed_covering(
    clock: &Clock,
    features: &[PartFeature],
    timeout: Option<Duration>,
) -> (Harness, DeviceHandle) {
    let harness = Harness::start_on(
        Arc::new(MemoryStorage::new()),
        Options {
            response_timeout: Duration::from_secs(3600),
            timer: Some(Arc::new(clock.clone())),
        },
    );
    let mut part = PartSpec::new(DeviceKind::WindowCovering);
    part.features = features.to_vec();
    part.travel_timeout = timeout;
    let blind = harness.add(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("blind"),
            name: "Blind".into(),
            parts: vec![part],
        },
        InitialValues::new(),
    );
    if features.contains(&PartFeature::LiftPosition) {
        block_on(blind.set(0, Attribute::LiftPosition, Value::U16(2000))).unwrap();
    }
    (harness, blind)
}

fn go_to_lift(harness: &Harness, percent100ths: u16) {
    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_LIFT_PERCENTAGE,
            fields(&[(0, Value::U16(percent100ths))])
        ),
        Status::Success
    );
}

const CLOSING: u8 = 0b00_10_10;
const LIFT_ONLY: &[PartFeature] = &[PartFeature::LiftPosition];

#[test]
fn a_movement_the_source_never_ends_is_ended_after_the_travel_timeout() {
    let clock = Clock::default();
    let timeout = Duration::from_secs(45);
    let (harness, _blind) = timed_covering(&clock, LIFT_ONLY, Some(timeout));
    go_to_lift(&harness, 7500);
    let status = || harness.read(2, Attribute::CoveringOperationalStatus);
    assert_eq!(status(), Some(Value::U8(CLOSING)));
    eventually("the movement has a timeout", || clock.live() == [timeout]);

    clock.fire(timeout);
    eventually("the movement ended", || status() == Some(Value::U8(0)));
    // The target stays as commanded; the position is what the source last said.
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(7500))
    );
    assert_eq!(
        harness.read(2, Attribute::LiftPosition),
        Some(Value::U16(2000))
    );
    harness.stop();
}

#[test]
fn the_travel_timeout_is_two_minutes_when_the_part_names_none() {
    let clock = Clock::default();
    let (harness, _blind) = timed_covering(&clock, LIFT_ONLY, None);
    go_to_lift(&harness, 7500);
    let default = Duration::from_secs(120);
    eventually("the default timeout runs", || clock.live() == [default]);
    clock.fire(default);
    eventually("the movement ended", || {
        harness.read(2, Attribute::CoveringOperationalStatus) == Some(Value::U8(0))
    });
    harness.stop();
}

#[test]
fn a_position_report_cancels_the_travel_timeout() {
    let clock = Clock::default();
    let (harness, blind) = timed_covering(&clock, LIFT_ONLY, Some(Duration::from_secs(45)));
    go_to_lift(&harness, 7500);
    eventually("the movement has a timeout", || clock.live().len() == 1);

    block_on(blind.set(0, Attribute::LiftPosition, Value::U16(7500))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::CoveringOperationalStatus),
        Some(Value::U8(0))
    );
    assert!(clock.live().is_empty(), "the timer was cancelled");
    harness.stop();
}

#[test]
fn a_new_command_restarts_the_travel_timeout() {
    let clock = Clock::default();
    let (harness, _blind) = timed_covering(&clock, LIFT_ONLY, Some(Duration::from_secs(45)));
    go_to_lift(&harness, 7500);
    eventually("the first timeout runs", || clock.live().len() == 1);
    go_to_lift(&harness, 9000);
    // Only the timer of the second command is left; the first can no longer end the movement.
    eventually("the first timeout was replaced", || {
        clock.sleeps.lock().unwrap().len() == 2 && clock.live().len() == 1
    });
    harness.stop();
}

#[test]
fn a_stop_command_cancels_the_travel_timeout() {
    let clock = Clock::default();
    let (harness, _blind) = timed_covering(&clock, LIFT_ONLY, Some(Duration::from_secs(45)));
    go_to_lift(&harness, 7500);
    eventually("the movement has a timeout", || clock.live().len() == 1);
    assert_eq!(
        harness.invoke(2, wc::CLUSTER, wc::STOP_MOTION, Value::Struct(vec![])),
        Status::Success
    );
    eventually("the timer was cancelled", || clock.live().is_empty());
    harness.stop();
}

#[test]
fn a_covering_that_reports_its_movement_has_no_travel_timeout() {
    let clock = Clock::default();
    let (harness, _blind) = timed_covering(
        &clock,
        &[PartFeature::LiftPosition, PartFeature::MovementReports],
        Some(Duration::from_secs(45)),
    );
    go_to_lift(&harness, 7500);
    // The command is through; the product thread has seen it.
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetLiftPosition {
            percent100ths: 7500
        }
    );
    assert!(clock.live().is_empty(), "the source owns the status");
    harness.stop();
}

#[test]
fn positions_on_the_way_keep_the_target_and_the_timeout_ends_where_the_covering_rests() {
    let clock = Clock::default();
    let timeout = Duration::from_secs(45);
    let (harness, blind) = timed_covering(&clock, LIFT_ONLY, Some(timeout));
    go_to_lift(&harness, 7500);
    let status = || harness.read(2, Attribute::CoveringOperationalStatus);
    let target = || harness.read(2, Attribute::TargetLiftPosition);
    eventually("the movement has a timeout", || clock.live() == [timeout]);

    // Reports on the way move the current position only, and restart the timeout.
    for (n, position) in [2000u16, 3000, 4500, 6000].into_iter().enumerate() {
        block_on(blind.set(0, Attribute::LiftPosition, Value::U16(position))).unwrap();
        assert_eq!(
            harness.read(2, Attribute::LiftPosition),
            Some(Value::U16(position))
        );
        assert_eq!(target(), Some(Value::U16(7500)), "{position}");
        assert_eq!(status(), Some(Value::U8(CLOSING)), "{position}");
        assert_eq!(clock.live(), [timeout]);
        // One sleep for the command and one per report.
        assert_eq!(clock.sleeps.lock().unwrap().len(), n + 2);
    }

    // The covering was stopped on the way and says nothing more: the timeout ends the
    // movement there.
    clock.fire(timeout);
    eventually("the movement ended", || status() == Some(Value::U8(0)));
    assert_eq!(target(), Some(Value::U16(6000)));
    harness.stop();
}

// --- groups -------------------------------------------------------------------------------------

const EVERY_KIND: [DeviceKind; 14] = [
    DeviceKind::OnOffLight,
    DeviceKind::DimmableLight,
    DeviceKind::ColorTemperatureLight,
    DeviceKind::ExtendedColorLight,
    DeviceKind::OnOffPlugInUnit,
    DeviceKind::ContactSensor,
    DeviceKind::TemperatureSensor,
    DeviceKind::HumiditySensor,
    DeviceKind::PressureSensor,
    DeviceKind::LightSensor,
    DeviceKind::OccupancySensor,
    DeviceKind::GenericSwitch,
    DeviceKind::WindowCovering,
    DeviceKind::Thermostat,
];

/// Adds one device of every kind that needs no feature to be described, and says which of
/// their endpoints ask the engine for the Groups cluster.
fn kinds_with_groups(harness: &Harness) -> Vec<DeviceKind> {
    let mut with_groups = Vec::new();
    for kind in EVERY_KIND.into_iter().filter(|kind| {
        !matches!(
            kind,
            DeviceKind::GenericSwitch | DeviceKind::WindowCovering | DeviceKind::Thermostat
        )
    }) {
        let handle = harness.add(
            DeviceSpec::single(key(kind.name()), kind.name(), kind),
            required_values(kind),
        );
        let endpoint = handle.endpoints().unwrap()[0].endpoint;
        let description = harness.endpoint(endpoint.raw());
        // The cluster is the engine's: the bridge never lists it itself.
        assert!(
            description
                .clusters
                .iter()
                .all(|cluster| cluster.id != matter_rs_engine::groups::CLUSTER),
            "{kind:?} lists the Groups cluster"
        );
        if description.groups {
            with_groups.push(kind);
        }
    }
    with_groups
}

#[test]
fn the_lights_and_the_plug_serve_groups_where_the_engine_has_them() {
    // The kinds for which the device library makes the Groups cluster mandatory.
    let owed = [
        DeviceKind::OnOffLight,
        DeviceKind::DimmableLight,
        DeviceKind::ColorTemperatureLight,
        DeviceKind::ExtendedColorLight,
        DeviceKind::OnOffPlugInUnit,
    ];
    let harness = Harness::start();
    assert_eq!(kinds_with_groups(&harness), owed);
    for kind in EVERY_KIND {
        assert_eq!(kind.serves_groups(), owed.contains(&kind), "{kind:?}");
    }
    harness.stop();

    // An engine without groups is asked for none, and serves the same devices.
    let storage = Arc::new(MemoryStorage::new());
    let fake = FakeEngine::with_capabilities(Capabilities {
        groups: None,
        ..Capabilities::unbounded()
    });
    let harness = Harness::start_engine(
        fake,
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage,
        Options::default(),
    );
    assert_eq!(kinds_with_groups(&harness), []);
    harness.stop();
}

#[test]
fn the_parts_of_a_composed_device_serve_groups_and_its_parent_does_not() {
    let harness = Harness::start();
    let (spec, initial) = composed_strip();
    let strip = harness.add(spec, initial);
    for plan in strip.endpoints().unwrap() {
        let description = harness.endpoint(plan.endpoint.raw());
        assert_eq!(
            description.groups,
            plan.kind.is_some_and(DeviceKind::serves_groups),
            "endpoint {:?}",
            plan.endpoint
        );
    }
    assert!(
        strip
            .endpoints()
            .unwrap()
            .iter()
            .any(|plan| plan.kind.is_none())
    );
    harness.stop();
}

#[test]
fn a_command_for_a_group_switches_every_member() {
    let harness = Harness::start();
    harness.on_off_light("hall", false);
    harness.dimmable_light("desk", false, 100);
    harness.on_off_light("porch", false);
    harness.add(
        DeviceSpec::single(key("heater"), "heater", DeviceKind::OnOffPlugInUnit),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    const GROUP: u16 = 0x0101;
    for member in [2, 3, 5] {
        harness.fake.join_group(GROUP, ep(member)).unwrap();
    }

    let reached = harness
        .fake
        .invoke_group(GROUP, on_off::CLUSTER, on_off::ON, &Value::Null)
        .unwrap();
    assert_eq!(reached, [ep(2), ep(3), ep(5)]);
    let mut switched = Vec::new();
    for _ in 0..3 {
        let event = harness.next_command();
        assert_eq!(event.command, DeviceCommand::SetOnOff { on: true });
        switched.push(event.key);
    }
    assert_eq!(switched, [key("hall"), key("desk"), key("heater")]);
    harness.no_command();
    for (endpoint, on) in [(2, true), (3, true), (4, false), (5, true)] {
        assert_eq!(
            harness.read(endpoint, Attribute::OnOff),
            Some(Value::Bool(on)),
            "endpoint {endpoint}"
        );
    }

    // A command that only some members have goes to those.
    let reached = harness
        .fake
        .invoke_group(
            GROUP,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &fields(&[
                (0, Value::U8(40)),
                (1, Value::Null),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        )
        .unwrap();
    assert_eq!(reached, [ep(3)]);
    let event = harness.next_command();
    assert_eq!(event.key, key("desk"));
    assert!(matches!(
        event.command,
        DeviceCommand::SetLevel { level: 40, .. }
    ));
    harness.no_command();
    harness.stop();
}

/// A group is as large as the engine allows; the bridge adds no limit of its own, and one
/// group message becomes one command for each member without the bridge waiting in between.
#[test]
fn a_group_of_a_hundred_lamps_is_switched_at_once() {
    const LAMPS: u16 = 100;
    const GROUP: u16 = 0x0102;
    let harness = Harness::start();
    for n in 0..LAMPS {
        harness.on_off_light(&format!("lamp-{n}"), false);
        harness.fake.join_group(GROUP, ep(2 + n)).unwrap();
    }
    let started = std::time::Instant::now();
    let reached = harness
        .fake
        .invoke_group(GROUP, on_off::CLUSTER, on_off::ON, &Value::Null)
        .unwrap();
    assert_eq!(reached.len(), usize::from(LAMPS));
    for n in 0..LAMPS {
        let event = harness.next_command();
        assert_eq!(event.key, key(&format!("lamp-{n}")));
        assert_eq!(event.command, DeviceCommand::SetOnOff { on: true });
    }
    let took = started.elapsed();
    // The node answers others meanwhile and after: a read and a command to a single lamp.
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::OFF, Value::Null),
        Status::Success
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetOnOff { on: false }
    );
    println!("a group of {LAMPS} lamps: all commands at the adapter after {took:?}");
    assert!(
        took < Duration::from_secs(5),
        "a group of {LAMPS} lamps took {took:?}"
    );
    harness.stop();
}
