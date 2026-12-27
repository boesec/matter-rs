//! The nodes as the adapters see them, and the parts that are bridged on: the controller
//! on the fake controller engine, the bridge on the fake engine, the built-in adapter under
//! a supervisor between them.

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::controlled::{
    ControlledDevices, ControlledHub, ControlledSet, ControlledState, Measured, NotExposedReason,
    Reading, SetError,
};
use matter_rs_adapter_api::{Supervisor, SupervisorOptions, TokioTimer};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Options,
};
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeCommand, FakeControllerEngine, FakeDevice, FakeDeviceConfig,
    FakeEndpoint, FakeEngine, light,
};
use matter_rs_engine::{
    Attestation, AttestationPolicy, AttestationTrust, AttributeId, Capabilities, ClusterId,
    CommandId, ConcreteAttributePath, ConcreteEventPath, ControllerEngine as _, ControllerIdentity,
    ControllerRunning, EndpointId, EventId, EventPriority, FabricIndex, FabricInfo, InvokeResult,
    MemoryStorage, NetworkConfig, NodeId, NodeIdentity, PeerStatus, ProductId, Secret, Status,
    Storage, Value, VendorId,
};
use serde_json::json;

use super::{Lines, ended, settings};
use crate::control::protocol::{BridgedArg, ErrorCode, ExposureArgs, Request};
use crate::controller::bridged::{BridgedNodes, adapter_id};
use crate::controller::outcome::{Outcome, Outcomes};
use crate::controller::{ControllerService, Host, OWN_NODE, Outward};

const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
const DEVICE_TYPE_LIST: AttributeId = AttributeId::new(0x0000);
const SWITCH: ClusterId = ClusterId::new(0x003B);
const EP1: EndpointId = EndpointId::new(1);
const EP2: EndpointId = EndpointId::new(2);
const UNIQUE_ID: &str = "this-node";

fn descriptor(device_type: u32) -> FakeCluster {
    FakeCluster {
        id: DESCRIPTOR,
        attributes: vec![FakeAttribute::read_only(
            DEVICE_TYPE_LIST,
            Value::List(vec![Value::Struct(vec![
                (0, Value::U32(device_type)),
                (1, Value::U16(1)),
            ])]),
        )],
        commands: Vec::new(),
        events: Vec::new(),
    }
}

/// The fake light with what a real one has on top: its device type, and a momentary switch
/// on endpoint 2. `Off` is refused when `refuses_off` is set.
fn lamp(discriminator: u16, refuses_off: bool) -> FakeDeviceConfig {
    let mut config = FakeDeviceConfig::light(discriminator);
    let light = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id == light::ENDPOINT)
        .expect("the light");
    light.clusters.push(descriptor(0x0100));
    if refuses_off {
        let off = light.clusters[0]
            .commands
            .iter_mut()
            .find(|command| command.id == light::OFF)
            .expect("off");
        *off = FakeCommand {
            id: light::OFF,
            timed: false,
            effects: Vec::new(),
            answer: InvokeResult::Status(PeerStatus::new(Status::InvalidInState.code())),
        };
    }
    config.endpoints.push(FakeEndpoint {
        id: EP2,
        clusters: vec![
            descriptor(0x000F),
            FakeCluster {
                id: SWITCH,
                attributes: vec![
                    FakeAttribute::read_only(AttributeId::new(0x0000), Value::U8(2)),
                    FakeAttribute::read_only(AttributeId::new(0x0001), Value::U8(0)),
                    // Momentary, nothing else.
                    FakeAttribute::read_only(AttributeId::new(0xFFFC), Value::U32(0b10)),
                ],
                commands: Vec::new(),
                events: vec![EventId::new(1)],
            },
        ],
    });
    config
}

/// The endpoint limit the node of these tests is said to run with.
const LIMIT: usize = 50;

struct World {
    fake: FakeControllerEngine,
    storage: Arc<MemoryStorage>,
    hub: Arc<ControlledHub>,
    outcomes: Arc<Outcomes>,
}

impl World {
    fn new() -> Self {
        Self {
            fake: FakeControllerEngine::new(),
            storage: Arc::new(MemoryStorage::new()),
            hub: ControlledHub::new(),
            outcomes: Arc::new(Outcomes::with_limit(LIMIT)),
        }
    }

    /// Starts the controller as the service does, on a fresh picture for the adapters.
    async fn start(&mut self) -> Host {
        self.hub = ControlledHub::new();
        self.start_on_hub().await
    }

    /// Starts the controller on the picture there is, which adapters may read already.
    async fn start_on_hub(&mut self) -> Host {
        if self.fake.node_is_running() {
            self.fake.stop_node().expect("the node stops");
        }
        let storage: Arc<dyn Storage> = self.storage.clone();
        self.fake
            .start_node(Arc::clone(&storage))
            .expect("the node starts");
        let controller = self
            .fake
            .start_controller(
                ControllerIdentity {
                    fabric_id: 0xFAB,
                    node_id: OWN_NODE,
                    vendor_id: VendorId::new(0xFFF1),
                    fabric_label: String::from("test"),
                },
                AttestationTrust::default(),
            )
            .await
            .expect("the controller starts");
        let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
        let fabric = controller.fabric().await.ok();
        Host::start_with(
            controller,
            fabric,
            storage,
            settings(8, AttestationPolicy::strict()),
            None,
            Outward {
                hub: Arc::clone(&self.hub),
                own_unique_id: String::from(UNIQUE_ID),
                outcomes: Arc::clone(&self.outcomes),
            },
        )
    }

    fn devices(&self) -> ControlledDevices {
        self.hub.devices()
    }
}

/// Waits until the picture of the node satisfies `check`.
async fn shown(
    devices: &ControlledDevices,
    node: u64,
    check: impl Fn(&ControlledState) -> bool,
) -> ControlledState {
    for _ in 0..100_000 {
        if let Some(state) = devices.device(NodeId::new(node))
            && check(&state)
        {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the node was never shown like that");
}

async fn commission_with(
    service: &ControllerService,
    device: &FakeDevice,
    label: Option<&str>,
    exposure: ExposureArgs,
) -> u64 {
    let started = service
        .call(Request::Commission {
            code: device.manual_code(),
            label: label.map(String::from),
            exposure,
            over: None,
            thread: None,
            wifi: None,
        })
        .await
        .expect("the commissioning starts");
    let end = ended(service, started["id"].as_u64().expect("an id")).await;
    assert_eq!(end["state"], "succeeded", "{end}");
    end["node"].as_u64().expect("a node id")
}

fn on(state: &ControlledState) -> Option<&Value> {
    state.values.get(&(EP1, Attribute::OnOff))
}

fn set_on(on: bool) -> ControlledSet {
    ControlledSet::Value {
        attribute: Attribute::OnOff,
        value: Value::Bool(on),
    }
}

#[tokio::test(start_paused = true)]
async fn a_commissioned_node_is_shown_to_the_adapters_with_its_parts_and_values() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let devices = world.devices();
    // The registry is loaded: the picture is complete, and empty.
    shown_ready(&devices).await;
    assert!(devices.snapshot().is_empty());

    let device = world.fake.add_device(lamp(1, false));
    let node = commission_with(
        &service,
        &device,
        Some("Hall Light"),
        ExposureArgs::default(),
    )
    .await;
    let state = shown(&devices, node, |state| {
        state.reachable && on(state).is_some() && state.device.parts.len() == 2
    })
    .await;
    assert_eq!(state.device.name, "Hall Light");
    assert_eq!(state.device.topic, "hall_light");
    assert!(state.device.mirrored && state.device.set_allowed);
    assert_eq!(state.device.parts[0].kind, DeviceKind::OnOffLight);
    assert_eq!(state.device.parts[0].endpoint, EP1);
    assert_eq!(state.device.parts[1].kind, DeviceKind::GenericSwitch);
    assert!(state.device.parts.iter().all(|part| !part.bridged));
    assert_eq!(on(&state), Some(&Value::Bool(false)));
    // The root endpoint is listed as no part.
    assert_eq!(state.device.not_exposed[0].endpoint, EndpointId::new(0));

    // The same through the operator's interface, and on the node's detail.
    let exposure = service.call(Request::Exposure(node)).await.expect("shown");
    assert_eq!(exposure["topic"], "hall_light");
    assert_eq!(exposure["mirrored"], true);
    assert_eq!(exposure["set"], true);
    assert_eq!(exposure["bridged"], "none");
    assert_eq!(exposure["parts"][0]["kind"], "on-off-light");
    assert_eq!(exposure["parts"][1]["kind"], "generic-switch");
    assert_eq!(exposure["not_exposed"][0]["endpoint"], 0);
    let detail = service.call(Request::Node(node)).await.expect("the node");
    assert_eq!(detail["exposure"]["topic"], "hall_light");

    // A value the device reports arrives; a set goes to the device and is not served back
    // before the device reports it.
    let mut changes = devices.watch().1;
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Ok(())
    );
    assert_eq!(
        device
            .invocations()
            .last()
            .map(|invocation| invocation.path.command),
        Some(light::ON)
    );
    shown(&devices, node, |state| {
        on(state) == Some(&Value::Bool(true))
    })
    .await;
    // An event of the switch.
    device
        .emit_event(
            ConcreteEventPath {
                endpoint: EP2,
                cluster: SWITCH,
                event: EventId::new(1),
            },
            EventPriority::Info,
            Value::Struct(vec![(0, Value::U8(1))]),
        )
        .expect("the device has the event");
    let event = loop {
        if let matter_rs_adapter_api::controlled::ControlledChange::Event {
            endpoint, event, ..
        } = changes.next().await.expect("the controller runs")
        {
            break (endpoint, event);
        }
    };
    assert_eq!(
        event,
        (
            EP2,
            matter_rs_bridge::DeviceEvent::InitialPress { position: 1 }
        )
    );

    // A new label is the node's name and leaves the topic alone.
    service
        .call(Request::Label {
            node,
            label: Some(String::from("Desk")),
        })
        .await
        .expect("labelled");
    let state = shown(&devices, node, |state| state.device.name == "Desk").await;
    assert_eq!(state.device.topic, "hall_light");

    // The device goes away: unreachable, with its last values.
    device.go_offline();
    world.fake.advance(Duration::from_secs(10 * 60));
    let state = shown(&devices, node, |state| !state.reachable).await;
    assert_eq!(on(&state), Some(&Value::Bool(true)));
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(false)).await,
        Err(SetError::Unreachable)
    );
    device.go_online();
    shown(&devices, node, |state| state.reachable).await;

    // Removed: gone from the picture.
    service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("removed");
    assert!(devices.device(NodeId::new(node)).is_none());
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(false)).await,
        Err(SetError::UnknownDevice)
    );
    host.stop().await;
}

const POWER_MEASUREMENT: ClusterId = ClusterId::new(0x0090);
const ENERGY_MEASUREMENT: ClusterId = ClusterId::new(0x0091);
const VOLTAGE: AttributeId = AttributeId::new(0x0004);
const ACTIVE_CURRENT: AttributeId = AttributeId::new(0x0005);
const ACTIVE_POWER: AttributeId = AttributeId::new(0x0008);
const ENERGY_IMPORTED: AttributeId = AttributeId::new(0x0001);
const ENERGY_EXPORTED: AttributeId = AttributeId::new(0x0002);

fn measuring(id: ClusterId, attributes: Vec<(AttributeId, Value)>) -> FakeCluster {
    FakeCluster {
        id,
        attributes: attributes
            .into_iter()
            .map(|(id, value)| FakeAttribute::read_only(id, value))
            .collect(),
        commands: Vec::new(),
        events: Vec::new(),
    }
}

/// An energy as the Electrical Energy Measurement cluster carries it: the energy with the
/// time since the device counts.
fn energy(milliwatt_hours: i64) -> Value {
    Value::Struct(vec![
        (0, Value::I64(milliwatt_hours)),
        (3, Value::U64(0)),
        (4, Value::U64(60_000)),
    ])
}

/// A plug that measures on its own endpoint, as a measuring plug does (the plug-in unit
/// and the electrical sensor on one endpoint), with an electrical sensor on endpoint 2
/// that counts what flows back and is nothing else.
fn measuring_plug(discriminator: u16) -> FakeDeviceConfig {
    let mut config = FakeDeviceConfig::light(discriminator);
    let plug = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id == light::ENDPOINT)
        .expect("the plug");
    let device_type = |id: u32| Value::Struct(vec![(0, Value::U32(id)), (1, Value::U16(1))]);
    plug.clusters.push(measuring(
        DESCRIPTOR,
        vec![(
            DEVICE_TYPE_LIST,
            Value::List(vec![device_type(0x010A), device_type(0x0510)]),
        )],
    ));
    plug.clusters.push(measuring(
        POWER_MEASUREMENT,
        vec![
            (VOLTAGE, Value::I64(231_400)),
            // The device cannot say its current yet.
            (ACTIVE_CURRENT, Value::Null),
            (ACTIVE_POWER, Value::I64(0)),
        ],
    ));
    plug.clusters.push(measuring(
        ENERGY_MEASUREMENT,
        vec![(ENERGY_IMPORTED, energy(18_250_000))],
    ));
    config.endpoints.push(FakeEndpoint {
        id: EP2,
        clusters: vec![
            descriptor(0x0510),
            measuring(ENERGY_MEASUREMENT, vec![(ENERGY_EXPORTED, energy(7))]),
        ],
    });
    config
}

fn measured(state: &ControlledState, endpoint: EndpointId, reading: Reading) -> Option<Measured> {
    state.readings.get(&(endpoint, reading)).copied()
}

/// What a device measures reaches the adapters from the registry: at commissioning, with
/// every report, and after a restart from what was stored, without the device.
#[tokio::test(start_paused = true)]
async fn the_readings_of_a_measuring_plug_are_shown_and_follow_its_reports() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let devices = world.devices();
    let device = world.fake.add_device(measuring_plug(1));
    let node = commission_with(
        &service,
        &device,
        Some("Desk Plug"),
        ExposureArgs::default(),
    )
    .await;
    let state = shown(&devices, node, |state| {
        state.reachable && state.readings.len() == 5
    })
    .await;

    // The plug is the part it always was; the sensor of its own is no part, and both
    // are meters.
    assert_eq!(state.device.parts.len(), 1);
    assert_eq!(state.device.parts[0].kind, DeviceKind::OnOffPlugInUnit);
    assert_eq!(on(&state), Some(&Value::Bool(false)));
    let sensor = state
        .device
        .not_exposed
        .iter()
        .find(|entry| entry.endpoint == EP2)
        .expect("the sensor is no part");
    assert_eq!(sensor.reason, NotExposedReason::NoKind);
    let meters: Vec<(EndpointId, &[Reading])> = state
        .device
        .meters
        .iter()
        .map(|meter| (meter.endpoint, meter.readings.as_slice()))
        .collect();
    assert_eq!(
        meters,
        [
            (
                EP1,
                &[
                    Reading::Power,
                    Reading::Voltage,
                    Reading::Current,
                    Reading::EnergyImported
                ][..]
            ),
            (EP2, &[Reading::EnergyExported][..]),
        ]
    );
    assert_eq!(measured(&state, EP1, Reading::Power), Some(Some(0)));
    assert_eq!(measured(&state, EP1, Reading::Voltage), Some(Some(231_400)));
    // A null is a null, not a zero.
    assert_eq!(measured(&state, EP1, Reading::Current), Some(None));
    assert_eq!(
        measured(&state, EP1, Reading::EnergyImported),
        Some(Some(18_250_000))
    );
    assert_eq!(
        measured(&state, EP2, Reading::EnergyExported),
        Some(Some(7))
    );

    // The device reports: a number beyond what a double holds arrives whole, a null
    // replaces a number, an energy is read out of its structure.
    let path =
        |endpoint, cluster, attribute| ConcreteAttributePath::new(endpoint, cluster, attribute);
    let power = path(EP1, POWER_MEASUREMENT, ACTIVE_POWER);
    device
        .set_attribute(power, Value::I64(9_007_199_254_740_993))
        .expect("the device has the attribute");
    shown(&devices, node, |state| {
        measured(state, EP1, Reading::Power) == Some(Some(9_007_199_254_740_993))
    })
    .await;
    device
        .set_attribute(path(EP1, POWER_MEASUREMENT, VOLTAGE), Value::Null)
        .expect("the device has the attribute");
    device
        .set_attribute(
            path(EP1, POWER_MEASUREMENT, ACTIVE_CURRENT),
            Value::I64(-265),
        )
        .expect("the device has the attribute");
    device
        .set_attribute(path(EP2, ENERGY_MEASUREMENT, ENERGY_EXPORTED), energy(8))
        .expect("the device has the attribute");
    let state = shown(&devices, node, |state| {
        measured(state, EP2, Reading::EnergyExported) == Some(Some(8))
            && measured(state, EP1, Reading::Current) == Some(Some(-265))
            && measured(state, EP1, Reading::Voltage) == Some(None)
    })
    .await;
    // The plug's own value and the other readings are what they were.
    assert_eq!(on(&state), Some(&Value::Bool(false)));
    assert_eq!(
        measured(&state, EP1, Reading::EnergyImported),
        Some(Some(18_250_000))
    );

    // Something that is no energy says nothing: the reading is not known any more, and
    // nothing else is touched.
    device
        .set_attribute(
            path(EP1, ENERGY_MEASUREMENT, ENERGY_IMPORTED),
            Value::Utf8(String::from("a lot")),
        )
        .expect("the device has the attribute");
    let state = shown(&devices, node, |state| {
        measured(state, EP1, Reading::EnergyImported).is_none()
    })
    .await;
    assert_eq!(state.readings.len(), 4);
    device
        .set_attribute(
            path(EP1, ENERGY_MEASUREMENT, ENERGY_IMPORTED),
            energy(18_260_000),
        )
        .expect("the device has the attribute");
    shown(&devices, node, |state| {
        measured(state, EP1, Reading::EnergyImported) == Some(Some(18_260_000))
    })
    .await;

    // A restart with the device away: the readings are there from what was stored, for a
    // node that was commissioned before, and nothing is commissioned again.
    host.stop().await;
    device.go_offline();
    let host = world.start().await;
    let devices = world.devices();
    shown_ready(&devices).await;
    let state = devices
        .device(NodeId::new(node))
        .expect("the node is loaded");
    assert!(!state.reachable);
    assert_eq!(state.device.meters.len(), 2);
    assert_eq!(
        state.readings,
        [
            ((EP1, Reading::Power), Some(9_007_199_254_740_993)),
            ((EP1, Reading::Voltage), None),
            ((EP1, Reading::Current), Some(-265)),
            ((EP1, Reading::EnergyImported), Some(18_260_000)),
            ((EP2, Reading::EnergyExported), Some(8)),
        ]
        .into()
    );
    host.stop().await;
}

async fn shown_ready(devices: &ControlledDevices) {
    for _ in 0..100_000 {
        if devices.is_ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the registry was never loaded");
}

#[tokio::test(start_paused = true)]
async fn the_settings_of_a_node_are_changed_checked_and_kept() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let first = world.fake.add_device(lamp(1, true));
    let node = commission_with(
        &service,
        &first,
        None,
        ExposureArgs {
            topic: Some(String::from("hall")),
            set: Some(false),
            ..ExposureArgs::default()
        },
    )
    .await;
    let devices = world.devices();
    let state = shown(&devices, node, |state| {
        state.reachable && on(state).is_some()
    })
    .await;
    assert_eq!(state.device.topic, "hall");
    // Without a label the name is what the device calls itself, or its number.
    assert_eq!(state.device.name, format!("Node {node}"));

    // Read-only: the adapters may not set.
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Err(SetError::ReadOnly)
    );
    assert!(first.invocations().is_empty());

    // A topic that is taken is refused before the device is contacted.
    let second = world.fake.add_device(lamp(2, false));
    let refused = service
        .call(Request::Commission {
            code: second.manual_code(),
            label: None,
            exposure: ExposureArgs {
                topic: Some(String::from("hall")),
                ..ExposureArgs::default()
            },
            over: None,
            thread: None,
            wifi: None,
        })
        .await
        .expect_err("refused");
    assert_eq!(refused.code, ErrorCode::TopicTaken);
    assert!(second.is_commissionable());
    assert!(second.node_ids().is_empty());
    // A label that would give the same topic gets the node id appended.
    let other = commission_with(&service, &second, Some("Hall"), ExposureArgs::default()).await;
    let state = shown(&devices, other, |_| true).await;
    assert_eq!(state.device.topic, format!("hall-{other}"));

    // Changes: one setting at a time, the others stay.
    let changed = service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                set: Some(true),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("changed");
    assert_eq!(changed["set"], true);
    assert_eq!(changed["topic"], "hall");
    // The device refuses: the refusal arrives with the device's status.
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Ok(())
    );
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(false)).await,
        Err(SetError::Refused(Status::InvalidInState.code()))
    );
    for (change, code) in [
        (
            ExposureArgs {
                topic: Some(format!("hall-{other}")),
                ..ExposureArgs::default()
            },
            ErrorCode::TopicTaken,
        ),
        (
            ExposureArgs {
                bridged: Some(BridgedArg::Endpoints(vec![1, 7])),
                ..ExposureArgs::default()
            },
            ErrorCode::InvalidRequest,
        ),
    ] {
        let refused = service
            .call(Request::Expose {
                node,
                change,
                expected: None,
            })
            .await
            .expect_err("refused");
        assert_eq!(refused.code, code, "{refused:?}");
    }
    assert_eq!(
        service
            .call(Request::Exposure(99))
            .await
            .expect_err("unknown")
            .code,
        ErrorCode::UnknownNode
    );
    let changed = service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                topic: Some(String::from("flur")),
                mirrored: Some(false),
                bridged: Some(BridgedArg::Endpoints(vec![1])),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("changed");
    assert_eq!(changed["topic"], "flur");
    assert_eq!(changed["mirrored"], false);
    assert_eq!(changed["bridged"], json!([1]));
    assert_eq!(changed["parts"][0]["bridged"], true);
    assert_eq!(changed["parts"][1]["bridged"], false);
    let state = shown(&devices, node, |state| state.device.topic == "flur").await;
    assert!(!state.device.mirrored);
    assert!(state.device.parts[0].bridged);

    // Kept over a restart, before any device answers.
    host.stop().await;
    first.go_offline();
    second.go_offline();
    let host = world.start().await;
    let devices = world.devices();
    shown_ready(&devices).await;
    let state = devices.device(NodeId::new(node)).expect("the node is back");
    assert_eq!(state.device.topic, "flur");
    assert!(!state.device.mirrored && state.device.set_allowed);
    assert!(state.device.parts[0].bridged);
    assert!(!state.reachable);
    // The last value is known.
    assert_eq!(on(&state), Some(&Value::Bool(true)));
    assert_eq!(
        devices
            .device(NodeId::new(other))
            .expect("the other node")
            .device
            .topic,
        format!("hall-{other}")
    );
    host.stop().await;
    // The controller stopped: nothing can be asked any more.
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Err(SetError::NotRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn this_node_itself_is_never_bridged_on() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let mut config = lamp(1, false);
    config.endpoints[0].clusters[0]
        .attributes
        .push(FakeAttribute::read_only(
            AttributeId::new(0x0012),
            Value::Utf8(String::from(UNIQUE_ID)),
        ));
    let device = world.fake.add_device(config);
    let node = commission_with(
        &service,
        &device,
        None,
        ExposureArgs {
            bridged: Some(BridgedArg::All),
            ..ExposureArgs::default()
        },
    )
    .await;
    let state = shown(&world.devices(), node, |state| {
        state.reachable && on(state).is_some()
    })
    .await;
    assert!(state.device.parts.iter().all(|part| !part.bridged));
    let exposure = service.call(Request::Exposure(node)).await.expect("shown");
    assert_eq!(exposure["own_node"], true);
    assert_eq!(exposure["bridged"], "all");
    host.stop().await;
}

// Bridging on.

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
        software_version_string: "0.1.0".into(),
        unique_id: UNIQUE_ID.into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

/// The bridge on the fake engine with the built-in adapter under a supervisor.
struct BridgeSide {
    fake: FakeEngine,
    supervisor: Supervisor,
    run: tokio::task::JoinHandle<Result<(), matter_rs_adapter_api::Error>>,
}

impl BridgeSide {
    async fn start(storage: Arc<MemoryStorage>, hub: &Arc<ControlledHub>) -> Self {
        Self::start_on(FakeEngine::new(), storage, hub).await
    }

    /// Starts the bridge on an engine that may have been commissioned before.
    async fn start_on(
        fake: FakeEngine,
        storage: Arc<MemoryStorage>,
        hub: &Arc<ControlledHub>,
    ) -> Self {
        Self::start_telling(fake, storage, hub, &Arc::default()).await
    }

    /// Starts the bridge, which writes down in `outcomes` what became of the parts.
    async fn start_telling(
        fake: FakeEngine,
        storage: Arc<MemoryStorage>,
        hub: &Arc<ControlledHub>,
        outcomes: &Arc<Outcomes>,
    ) -> Self {
        let bridge = Bridge::start_with(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            storage,
            Options {
                timer: Some(Arc::new(TokioTimer)),
                ..Options::default()
            },
        )
        .await
        .expect("the bridge starts");
        let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
        supervisor.set_controlled(Arc::clone(hub));
        supervisor
            .add_with_own_devices(adapter_id(), {
                let outcomes = Arc::clone(outcomes);
                move || {
                    Ok(Box::new(BridgedNodes {
                        outcomes: Arc::clone(&outcomes),
                    }))
                }
            })
            .expect("added");
        let run = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.run().await }
        });
        Self {
            fake,
            supervisor,
            run,
        }
    }

    async fn stop(self) {
        self.supervisor.shutdown();
        self.run.await.expect("no panic").expect("orderly shutdown");
    }

    /// Waits until the part is a bridged device, and returns its endpoint on this node.
    async fn bridged(&self, node: u64, endpoint: u16) -> EndpointId {
        let key = DeviceKey::new(format!("node:{node}:{endpoint}")).expect("a key");
        for _ in 0..100_000 {
            if let Some(device) = self.supervisor.bridge().device(&key) {
                return device.endpoints().expect("added")[0].endpoint;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the part was never bridged on");
    }

    async fn not_bridged(&self, node: u64, endpoint: u16) {
        let key = DeviceKey::new(format!("node:{node}:{endpoint}")).expect("a key");
        for _ in 0..100_000 {
            if self.supervisor.bridge().device(&key).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the part stayed bridged on");
    }

    async fn invoke(&self, endpoint: EndpointId, command: CommandId) -> Status {
        self.fake
            .invoke(endpoint, light::ON_OFF, command, Value::Null)
            .await
            .expect("the node runs")
            .status
    }

    fn on(&self, endpoint: EndpointId) -> Option<Value> {
        self.fake
            .read(endpoint, light::ON_OFF, light::ON_OFF_ATTRIBUTE)
    }

    /// `Reachable` of the Bridged Device Basic Information cluster.
    fn reachable(&self, endpoint: EndpointId) -> Option<Value> {
        self.fake
            .read(endpoint, ClusterId::new(0x0039), AttributeId::new(0x0011))
    }

    async fn until(&self, what: &str, check: impl Fn(&Self) -> bool) {
        for _ in 0..100_000 {
            if check(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never: {what}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_switched_on_part_is_a_bridged_device_that_passes_commands_and_refusals_on() {
    let mut world = World::new();
    let bridge_storage = Arc::new(MemoryStorage::new());
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::clone(&bridge_storage), &world.hub).await;

    // Not switched on: commissioned, shown, and no bridged device.
    let device = world.fake.add_device(lamp(1, true));
    let node = commission_with(&service, &device, Some("Hall"), ExposureArgs::default()).await;
    shown(&world.devices(), node, |state| {
        state.reachable && on(state).is_some()
    })
    .await;
    assert!(bridge.supervisor.bridge().devices().is_empty());

    // Switched on: the light appears with the device's value and its name.
    service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                bridged: Some(BridgedArg::Endpoints(vec![1])),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("switched on");
    let endpoint = bridge.bridged(node, 1).await;
    assert_eq!(bridge.on(endpoint), Some(Value::Bool(false)));
    assert_eq!(bridge.reachable(endpoint), Some(Value::Bool(true)));
    assert_eq!(
        bridge
            .fake
            .read(endpoint, ClusterId::new(0x0039), AttributeId::new(0x0005)),
        Some(Value::Utf8(String::from("Hall")))
    );
    // Only the part that was switched on.
    assert_eq!(bridge.supervisor.bridge().devices().len(), 1);

    // Another name for the node is another name for the bridged device, on the endpoint it
    // has: an ecosystem keeps what it knows about it.
    service
        .call(Request::Label {
            node,
            label: Some(String::from("Hallway")),
        })
        .await
        .expect("labelled");
    let name = |bridge: &BridgeSide| {
        bridge
            .fake
            .read(endpoint, ClusterId::new(0x0039), AttributeId::new(0x0005))
    };
    bridge
        .until("the new name", |bridge| {
            name(bridge) == Some(Value::Utf8(String::from("Hallway")))
        })
        .await;
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(bridge.on(endpoint), Some(Value::Bool(false)));
    assert_eq!(bridge.reachable(endpoint), Some(Value::Bool(true)));

    // A command of a Matter controller reaches the device, and is answered when the device
    // took it; the value follows the device's report.
    assert_eq!(bridge.invoke(endpoint, light::ON).await, Status::Success);
    assert_eq!(
        device
            .invocations()
            .last()
            .map(|invocation| invocation.path.command),
        Some(light::ON)
    );
    bridge
        .until("the report of the device", |bridge| {
            bridge.on(endpoint) == Some(Value::Bool(true))
        })
        .await;
    // The device refuses: the controller is told, and nothing changes.
    assert_ne!(bridge.invoke(endpoint, light::OFF).await, Status::Success);
    assert_eq!(bridge.on(endpoint), Some(Value::Bool(true)));

    // The other direction: the device changes on its own.
    device
        .set_attribute(
            ConcreteAttributePath::new(EP1, light::ON_OFF, light::ON_OFF_ATTRIBUTE),
            Value::Bool(false),
        )
        .expect("the device has the attribute");
    bridge
        .until("the change of the device", |bridge| {
            bridge.on(endpoint) == Some(Value::Bool(false))
        })
        .await;

    // Read-only for the adapters is no matter for the bridged part.
    service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                set: Some(false),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("read-only");
    assert_eq!(bridge.invoke(endpoint, light::ON).await, Status::Success);

    // An absent device is unreachable, not gone.
    device.go_offline();
    world.fake.advance(Duration::from_secs(10 * 60));
    bridge
        .until("unreachable", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(false))
        })
        .await;
    assert_ne!(bridge.invoke(endpoint, light::ON).await, Status::Success);
    device.go_online();
    bridge
        .until("reachable again", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(true))
        })
        .await;

    // Everything: the switch as well, on an endpoint of its own. The light keeps its
    // endpoint.
    service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                bridged: Some(BridgedArg::All),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("all");
    let switch = bridge.bridged(node, 2).await;
    assert_ne!(switch, endpoint);
    assert_eq!(bridge.bridged(node, 1).await, endpoint);

    // The endpoint numbers survive a restart of the service: bridge and controller start
    // again on their storage, the device is away, and the parts are back from the last
    // known values, unreachable.
    host.stop().await;
    bridge.stop().await;
    device.go_offline();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::clone(&bridge_storage), &world.hub).await;
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(bridge.bridged(node, 2).await, switch);
    assert_eq!(bridge.reachable(endpoint), Some(Value::Bool(false)));
    device.go_online();
    bridge
        .until("reachable after the restart", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(true))
        })
        .await;

    // Switched off: the device is forgotten, its endpoint number is free.
    service
        .call(Request::Expose {
            node,
            change: ExposureArgs {
                bridged: Some(BridgedArg::Endpoints(vec![2])),
                ..ExposureArgs::default()
            },
            expected: None,
        })
        .await
        .expect("switched off");
    bridge.not_bridged(node, 1).await;
    assert!(
        !bridge
            .supervisor
            .bridge()
            .reserved_endpoints()
            .contains(&endpoint)
    );
    assert_eq!(bridge.bridged(node, 2).await, switch);

    // The node is removed: its last part goes as well.
    service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("removed");
    bridge.not_bridged(node, 2).await;
    assert!(bridge.supervisor.bridge().devices().is_empty());
    host.stop().await;
    bridge.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_node_commissioned_with_all_parts_is_bridged_on_at_once_and_isolated() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::new(MemoryStorage::new()), &world.hub).await;
    let all = || ExposureArgs {
        bridged: Some(BridgedArg::All),
        ..ExposureArgs::default()
    };
    let first = world.fake.add_device(lamp(1, false));
    let second = world.fake.add_device(lamp(2, false));
    let one = commission_with(&service, &first, Some("One"), all()).await;
    let two = commission_with(&service, &second, Some("Two"), all()).await;
    let light_one = bridge.bridged(one, 1).await;
    let light_two = bridge.bridged(two, 1).await;
    bridge.bridged(one, 2).await;
    bridge.bridged(two, 2).await;

    // A device that takes its time holds up its own commands only.
    first.set_response_delay(Duration::from_secs(20));
    let slow = tokio::spawn({
        let fake = bridge.fake.clone();
        async move {
            fake.invoke(light_one, light::ON_OFF, light::ON, Value::Null)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(bridge.invoke(light_two, light::ON).await, Status::Success);
    assert!(!slow.is_finished());
    // The slow one is answered as failed when the bridge's response time has passed.
    let answer = slow.await.expect("no panic").expect("the node runs");
    assert_ne!(answer.status, Status::Success);
    host.stop().await;
    // The controller is gone: the parts stay, unreachable.
    bridge
        .until("unreachable after the stop", |bridge| {
            bridge.reachable(light_two) == Some(Value::Bool(false))
        })
        .await;
    assert_eq!(bridge.supervisor.bridge().devices().len(), 4);
    bridge.stop().await;
}

/// Waits until the node of the bridge answers its controllers; how long that took.
async fn released(bridge: &BridgeSide) -> Duration {
    let started = tokio::time::Instant::now();
    while bridge.fake.is_held_back() {
        assert!(started.elapsed() < Duration::from_secs(600), "never");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    started.elapsed()
}

fn commissioned(fake: &FakeEngine) {
    fake.add_fabric(FabricInfo {
        index: FabricIndex::new(1),
        vendor_id: VendorId::new(0xFFF1),
        fabric_id: 1,
        node_id: 1,
        label: "home".into(),
    })
    .expect("a fabric");
}

/// A controller of this node knows the bridged parts from before the restart: the node
/// answers it only when they are there again, from what the registry stored, before any
/// device was reached.
#[tokio::test(start_paused = true)]
async fn after_a_restart_the_node_answers_with_the_parts_that_were_bridged_on() {
    let mut world = World::new();
    let bridge_storage = Arc::new(MemoryStorage::new());
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::clone(&bridge_storage), &world.hub).await;
    let all = || ExposureArgs {
        bridged: Some(BridgedArg::All),
        ..ExposureArgs::default()
    };
    let first = world.fake.add_device(lamp(1, false));
    let second = world.fake.add_device(lamp(2, false));
    let one = commission_with(&service, &first, Some("One"), all()).await;
    let two = commission_with(&service, &second, Some("Two"), all()).await;
    // A third that is shown and not bridged on.
    let third = world.fake.add_device(lamp(3, false));
    commission_with(&service, &third, Some("Three"), ExposureArgs::default()).await;
    let mut before = Vec::new();
    for (node, endpoint) in [(one, 1), (one, 2), (two, 1), (two, 2)] {
        before.push(bridge.bridged(node, endpoint).await);
    }
    assert_eq!(bridge.invoke(before[0], light::ON).await, Status::Success);
    bridge
        .until("the report of the device", |bridge| {
            bridge.on(before[0]) == Some(Value::Bool(true))
        })
        .await;
    // Somebody commissions the node of the bridge; then everything stops in order.
    let engine = bridge.fake.clone();
    commissioned(&engine);
    host.stop().await;
    bridge.stop().await;

    // The restart, with every device away: the bridge and its adapters first, as in the
    // service. Nothing is answered while the controller has not loaded its registry.
    for device in [&first, &second, &third] {
        device.go_offline();
    }
    world.hub = ControlledHub::new();
    let bridge = BridgeSide::start_on(engine, Arc::clone(&bridge_storage), &world.hub).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(bridge.fake.is_held_back(), "the parts are not there yet");
    assert!(bridge.supervisor.bridge().devices().is_empty());

    let host = world.start_on_hub().await;
    let after = released(&bridge).await;
    assert!(after < Duration::from_secs(1), "{after:?}");
    // At that moment every part is there, on the endpoint it had, with the value that was
    // stored, and unreachable: no device has answered.
    let mut now = Vec::new();
    for (node, endpoint) in [(one, 1), (one, 2), (two, 1), (two, 2)] {
        let key = DeviceKey::new(format!("node:{node}:{endpoint}")).expect("a key");
        let device = bridge
            .supervisor
            .bridge()
            .device(&key)
            .expect("the part is there when the node answers");
        now.push(device.endpoints().expect("added")[0].endpoint);
    }
    assert_eq!(now, before, "the endpoints are the ones from before");
    assert_eq!(bridge.supervisor.bridge().devices().len(), 4);
    assert_eq!(bridge.on(now[0]), Some(Value::Bool(true)));
    assert_eq!(bridge.on(now[2]), Some(Value::Bool(false)));
    for endpoint in &now {
        assert_eq!(bridge.reachable(*endpoint), Some(Value::Bool(false)));
    }

    // The devices come back: the parts are reachable again.
    for device in [&first, &second, &third] {
        device.go_online();
    }
    bridge
        .until("reachable again", |bridge| {
            now.iter()
                .all(|endpoint| bridge.reachable(*endpoint) == Some(Value::Bool(true)))
        })
        .await;
    host.stop().await;
    bridge.stop().await;
}

/// A controller that does not start shows nothing: the node does not wait for it.
#[tokio::test(start_paused = true)]
async fn a_controller_that_does_not_start_holds_the_node_back_for_nothing() {
    let engine = FakeEngine::new();
    let storage = Arc::new(MemoryStorage::new());
    let hub = ControlledHub::new();
    let first = BridgeSide::start_on(engine.clone(), Arc::clone(&storage), &hub).await;
    commissioned(&engine);
    first.stop().await;

    // Told before the adapter looks, and while it waits.
    for told_first in [true, false] {
        let hub = ControlledHub::new();
        if told_first {
            hub.close();
        }
        let bridge = BridgeSide::start_on(engine.clone(), Arc::clone(&storage), &hub).await;
        if !told_first {
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(bridge.fake.is_held_back());
            hub.close();
        }
        let after = released(&bridge).await;
        assert!(after < Duration::from_secs(1), "{after:?}");
        bridge.stop().await;
    }
}

/// The adapter that did not keep up with the picture while the registry was loaded is not
/// told that the picture is ready, only that it lagged: it then finds the picture complete,
/// adds the parts and says that its devices are there all the same.
#[tokio::test(start_paused = true)]
async fn a_picture_that_was_loaded_faster_than_it_was_read_releases_the_node_too() {
    // What a controller shows of a node with both parts bridged on.
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.fake.add_device(lamp(1, false));
    let all = ExposureArgs {
        bridged: Some(BridgedArg::All),
        ..ExposureArgs::default()
    };
    let node = commission_with(&service, &device, Some("One"), all).await;
    shown(&world.devices(), node, |state| {
        state.reachable && on(state).is_some()
    })
    .await;
    let states = world.devices().snapshot();
    host.stop().await;

    // A node of the bridge that somebody commissioned, started again.
    let engine = FakeEngine::new();
    let storage = Arc::new(MemoryStorage::new());
    let first =
        BridgeSide::start_on(engine.clone(), Arc::clone(&storage), &ControlledHub::new()).await;
    commissioned(&engine);
    first.stop().await;
    let hub = ControlledHub::new();
    let bridge = BridgeSide::start_on(engine, storage, &hub).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(bridge.fake.is_held_back(), "the picture is not loaded yet");

    // The picture is loaded in one go, with more changes than the adapter's queue holds.
    for state in states {
        hub.put((*state.device).clone(), false, state.values);
    }
    for round in 0..=matter_rs_adapter_api::controlled::WATCH_CAPACITY + 1 {
        hub.reachable(NodeId::new(node), round % 2 == 0);
    }
    hub.reachable(NodeId::new(node), false);
    hub.set_ready();

    let after = released(&bridge).await;
    assert!(after < Duration::from_secs(1), "{after:?}");
    assert_eq!(bridge.supervisor.bridge().devices().len(), 2);
    bridge.stop().await;
}

/// What the answers say became of the node's parts on the endpoints 1 and 2, once it is
/// `expected`; the settings say `bridged` for a part that has an outcome at all.
async fn outcomes_are(service: &ControllerService, node: u64, expected: [serde_json::Value; 2]) {
    let mut said = json!(null);
    for _ in 0..1_000 {
        let exposure = service.call(Request::Exposure(node)).await.expect("shown");
        said = json!([
            exposure["parts"][0]["outcome"],
            exposure["parts"][1]["outcome"]
        ]);
        for part in exposure["parts"].as_array().expect("the parts") {
            assert_eq!(
                part["bridged"] == true,
                !part["outcome"].is_null(),
                "{part}"
            );
        }
        if said == json!(expected) {
            // The node's detail says the same.
            let detail = service.call(Request::Node(node)).await.expect("the node");
            assert_eq!(detail["exposure"], exposure);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the outcomes stayed {said}, not {expected:?}");
}

#[tokio::test(start_paused = true)]
async fn a_part_without_room_on_the_node_is_said_to_be_left_out() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let expose = |node, bridged| {
        let service = service.clone();
        async move {
            let change = ExposureArgs {
                bridged: Some(bridged),
                ..ExposureArgs::default()
            };
            service
                .call(Request::Expose {
                    node,
                    change,
                    expected: None,
                })
                .await
                .expect("changed")
        }
    };
    let device = world.fake.add_device(lamp(1, false));
    let node = commission_with(&service, &device, Some("Hall"), ExposureArgs::default()).await;
    shown(&world.devices(), node, |state| {
        state.reachable && on(state).is_some() && state.device.parts.len() == 2
    })
    .await;
    outcomes_are(&service, node, [json!(null), json!(null)]).await;

    // Switched on while nothing bridges parts on: what comes of it is not known.
    let answer = expose(node, BridgedArg::All).await;
    assert_eq!(answer["parts"][0]["bridged"], true);
    outcomes_are(&service, node, [json!("unknown"), json!("unknown")]).await;

    // A node with room for one device: the limit counts what the bridge adds only.
    let engine = FakeEngine::with_capabilities(Capabilities {
        max_endpoints: Some(1),
        ..Capabilities::unbounded()
    });
    let bridge = BridgeSide::start_telling(
        engine,
        Arc::new(MemoryStorage::new()),
        &world.hub,
        &world.outcomes,
    )
    .await;
    outcomes_are(&service, node, [json!("bridged"), json!("no-room")]).await;
    bridge.bridged(node, 1).await;
    assert_eq!(bridge.supervisor.bridge().devices().len(), 1);
    // The setting is what it was. The answer names the limit that would have room.
    let exposure = service.call(Request::Exposure(node)).await.expect("shown");
    assert_eq!(exposure["max_endpoints_needed"], LIMIT + 1);
    assert_eq!(exposure["bridged"], "all");
    assert_eq!(exposure["parts"][1]["bridged"], true);

    // The other part gives its room up: nothing waits, and no number is named.
    expose(node, BridgedArg::Endpoints(vec![2])).await;
    outcomes_are(&service, node, [json!(null), json!("bridged")]).await;
    bridge.bridged(node, 2).await;
    let exposure = service.call(Request::Exposure(node)).await.expect("shown");
    assert_eq!(exposure.get("max_endpoints_needed"), None, "{exposure}");
    expose(node, BridgedArg::Endpoints(Vec::new())).await;
    outcomes_are(&service, node, [json!(null), json!(null)]).await;

    // Without the adapter nothing is claimed about a part any more.
    expose(node, BridgedArg::Endpoints(vec![1])).await;
    outcomes_are(&service, node, [json!("bridged"), json!(null)]).await;
    bridge.stop().await;
    outcomes_are(&service, node, [json!("unknown"), json!(null)]).await;
    host.stop().await;
}

/// Two operators read the same settings, and both change the list of parts.
#[tokio::test(start_paused = true)]
async fn a_change_made_for_settings_that_are_gone_is_refused_and_loses_nothing() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.fake.add_device(lamp(1, false));
    let node = commission_with(&service, &device, Some("Hall"), ExposureArgs::default()).await;
    shown(&world.devices(), node, |state| {
        state.device.parts.len() == 2
    })
    .await;
    let read = ExposureArgs {
        topic: Some(String::from("hall")),
        mirrored: Some(true),
        set: Some(true),
        bridged: Some(BridgedArg::Endpoints(Vec::new())),
    };
    let expose = |endpoint, expected: Option<&ExposureArgs>| {
        service.call(Request::Expose {
            node,
            change: ExposureArgs {
                bridged: Some(BridgedArg::Endpoints(vec![endpoint])),
                ..ExposureArgs::default()
            },
            expected: expected.cloned(),
        })
    };

    // Both are on their way at once; the first one that arrives wins.
    let (first, second) = tokio::join!(expose(1, Some(&read)), expose(2, Some(&read)));
    assert_eq!(first.expect("the first")["bridged"], json!([1]));
    let refused = second.expect_err("the second");
    assert_eq!(refused.code, ErrorCode::ExposureChanged);
    assert_eq!(refused.details["node"], node);
    let now = service.call(Request::Exposure(node)).await.expect("shown");
    assert_eq!(now["bridged"], json!([1]));

    // Every setting counts, and one that is not named does not.
    for expected in [
        ExposureArgs {
            topic: Some(String::from("attic")),
            ..ExposureArgs::default()
        },
        ExposureArgs {
            mirrored: Some(false),
            ..ExposureArgs::default()
        },
        ExposureArgs {
            set: Some(false),
            ..ExposureArgs::default()
        },
        ExposureArgs {
            bridged: Some(BridgedArg::All),
            ..ExposureArgs::default()
        },
    ] {
        let refused = expose(2, Some(&expected)).await.expect_err("others");
        assert_eq!(refused.code, ErrorCode::ExposureChanged, "{expected:?}");
    }
    let named = ExposureArgs {
        bridged: Some(BridgedArg::Endpoints(vec![1])),
        ..ExposureArgs::default()
    };
    let answer = expose(2, Some(&named)).await.expect("still so");
    assert_eq!(answer["bridged"], json!([2]));

    // Without expected settings the last change wins, as ever.
    let answer = expose(1, None).await.expect("changed");
    assert_eq!(answer["bridged"], json!([1]));
    host.stop().await;
}

/// Room for `devices` bridged devices on this node, and the bridge that bridges parts on.
async fn bridge_with_room(world: &World, devices: u16) -> BridgeSide {
    let engine = FakeEngine::with_capabilities(Capabilities {
        max_endpoints: Some(devices.into()),
        ..Capabilities::unbounded()
    });
    BridgeSide::start_telling(
        engine,
        Arc::new(MemoryStorage::new()),
        &world.hub,
        &world.outcomes,
    )
    .await
}

/// A light of the node's own, as the configuration would add it: it takes one endpoint.
async fn add_configured(bridge: &BridgeSide, id: &str) -> DeviceKey {
    let key = DeviceKey::new(id).expect("a key");
    let spec = DeviceSpec::single(key.clone(), id, DeviceKind::OnOffLight);
    bridge
        .supervisor
        .bridge()
        .add_device(
            spec,
            InitialValues::new().with(0, Attribute::OnOff, Value::Bool(false)),
        )
        .await
        .expect("added");
    key
}

/// Commissions a lamp and waits until both its parts are known.
async fn known_lamp(world: &World, service: &ControllerService, discriminator: u16) -> u64 {
    let device = world.fake.add_device(lamp(discriminator, false));
    let node = commission_with(service, &device, None, ExposureArgs::default()).await;
    shown(&world.devices(), node, |state| {
        state.reachable && on(state).is_some() && state.device.parts.len() == 2
    })
    .await;
    node
}

async fn switch(service: &ControllerService, node: u64, endpoints: &[u16]) {
    let change = ExposureArgs {
        bridged: Some(BridgedArg::Endpoints(endpoints.to_vec())),
        ..ExposureArgs::default()
    };
    service
        .call(Request::Expose {
            node,
            change,
            expected: None,
        })
        .await
        .expect("changed");
}

fn is_bridged(bridge: &BridgeSide, node: u64, endpoint: u16) -> bool {
    let key = DeviceKey::new(format!("node:{node}:{endpoint}")).expect("a key");
    bridge.supervisor.bridge().device(&key).is_some()
}

/// Waits until the part is bridged on, and says how long that took.
async fn bridged_after(bridge: &BridgeSide, node: u64, endpoint: u16) -> Duration {
    let start = tokio::time::Instant::now();
    bridge.bridged(node, endpoint).await;
    start.elapsed()
}

const AT_ONCE: Duration = Duration::from_secs(1);
const NEXT_MINUTE: Duration = Duration::from_secs(61);

/// The devices here report nothing after their commissioning.
#[tokio::test(start_paused = true)]
async fn a_silent_device_gets_the_endpoint_another_part_freed_at_once() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = bridge_with_room(&world, 1).await;
    let first = known_lamp(&world, &service, 1).await;
    let second = known_lamp(&world, &service, 2).await;
    let third = known_lamp(&world, &service, 3).await;
    switch(&service, first, &[1]).await;
    bridge.bridged(first, 1).await;
    switch(&service, third, &[1]).await;
    switch(&service, second, &[1]).await;
    outcomes_are(&service, second, [json!("no-room"), json!(null)]).await;
    outcomes_are(&service, third, [json!("no-room"), json!(null)]).await;

    // Switched off: the room goes to the lowest node that waits.
    switch(&service, first, &[]).await;
    assert!(bridged_after(&bridge, second, 1).await < AT_ONCE);
    outcomes_are(&service, second, [json!("bridged"), json!(null)]).await;
    outcomes_are(&service, third, [json!("no-room"), json!(null)]).await;

    // Removed altogether.
    service
        .call(Request::Remove {
            node: second,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("removed");
    assert!(bridged_after(&bridge, third, 1).await < AT_ONCE);
    outcomes_are(&service, third, [json!("bridged"), json!(null)]).await;

    // What waited comes before what is switched on only now.
    switch(&service, first, &[1]).await;
    outcomes_are(&service, first, [json!("no-room"), json!(null)]).await;
    switch(&service, third, &[2]).await;
    assert!(bridged_after(&bridge, first, 1).await < AT_ONCE);
    outcomes_are(&service, third, [json!(null), json!("no-room")]).await;
    host.stop().await;
    bridge.stop().await;
}

/// The adapter is not told that a configured device is gone: it looks once a minute.
#[tokio::test(start_paused = true)]
async fn parts_get_the_endpoints_of_removed_configured_devices_in_order() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = bridge_with_room(&world, 4).await;
    let mut configured = Vec::new();
    for id in ["a", "b", "c", "d"] {
        configured.push(add_configured(&bridge, id).await);
    }
    let first = known_lamp(&world, &service, 1).await;
    let second = known_lamp(&world, &service, 2).await;
    // Not in the order in which they are tried.
    switch(&service, second, &[1, 2]).await;
    switch(&service, first, &[1, 2]).await;
    outcomes_are(&service, first, [json!("no-room"), json!("no-room")]).await;
    outcomes_are(&service, second, [json!("no-room"), json!("no-room")]).await;

    let order = [(first, 1), (first, 2), (second, 1), (second, 2)];
    for (taken, key) in configured.iter().enumerate() {
        bridge
            .supervisor
            .bridge()
            .remove_device(key)
            .await
            .expect("removed");
        let (node, endpoint) = order[taken];
        assert!(bridged_after(&bridge, node, endpoint).await < NEXT_MINUTE);
        for (node, endpoint) in &order[taken + 1..] {
            assert!(!is_bridged(&bridge, *node, *endpoint), "{node}:{endpoint}");
        }
    }
    outcomes_are(&service, second, [json!("bridged"), json!("bridged")]).await;
    host.stop().await;
    bridge.stop().await;
}

/// Minutes of attempts that find no room: the log has said so once, and the answers never
/// say anything else in between. A part that is switched off meanwhile, or whose node is
/// removed, is not tried.
#[tokio::test(start_paused = true)]
async fn a_part_that_still_finds_no_room_is_logged_once_and_dropped_when_not_wanted() {
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    // While there is only one dispatcher, a log line that another test's thread passes first
    // is switched off for all threads: tracing asks that thread's default. With a second one
    // it asks every dispatcher there is.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    // The test's runtime has one thread, so the default of this thread sees every task.
    let _guard = tracing::subscriber::set_default(subscriber);
    let said = |what: &str| {
        let bytes = lines.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).matches(what).count()
    };

    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = bridge_with_room(&world, 1).await;
    let configured = add_configured(&bridge, "a").await;
    let first = known_lamp(&world, &service, 1).await;
    let second = known_lamp(&world, &service, 2).await;
    let third = known_lamp(&world, &service, 3).await;
    for node in [first, second, third] {
        switch(&service, node, &[1]).await;
        outcomes_are(&service, node, [json!("no-room"), json!(null)]).await;
    }
    for _ in 0..300 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(world.outcomes.get(NodeId::new(first), EP1), Outcome::NoRoom);
    }
    assert_eq!(said("a part cannot be bridged on"), 3);
    // Each warning counts the parts that wait at that moment.
    for needed in 1..=3 {
        let named = format!("Set `node.max_endpoints` to at least {}", LIMIT + needed);
        assert_eq!(said(&named), 1, "{named}");
    }

    switch(&service, first, &[]).await;
    service
        .call(Request::Remove {
            node: second,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("removed");
    bridge
        .supervisor
        .bridge()
        .remove_device(&configured)
        .await
        .expect("removed");
    assert!(bridged_after(&bridge, third, 1).await < NEXT_MINUTE);
    assert_eq!(bridge.supervisor.bridge().devices().len(), 1);
    assert_eq!(said("a part cannot be bridged on"), 3);
    host.stop().await;
    bridge.stop().await;
}

/// Another administrator removes the controller's fabric from this node, and the fabric
/// table has no room for it: until it is back, no node is subscribed or reachable anywhere,
/// the state says why, and the log says each change once.
#[tokio::test(start_paused = true)]
async fn without_the_controllers_fabric_no_node_is_reachable_until_it_is_back() {
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    // As in the test above: with a second dispatcher every one is asked.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(subscriber);
    let said = |what: &str| {
        let bytes = lines.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).matches(what).count()
    };

    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::new(MemoryStorage::new()), &world.hub).await;
    let devices = world.devices();
    let device = world.fake.add_device(lamp(1, false));
    let node = commission_with(
        &service,
        &device,
        Some("Hall"),
        ExposureArgs {
            bridged: Some(BridgedArg::Endpoints(vec![1])),
            ..ExposureArgs::default()
        },
    )
    .await;
    shown(&devices, node, |state| {
        state.reachable && on(state).is_some()
    })
    .await;
    let endpoint = bridge.bridged(node, 1).await;
    bridge
        .until("reachable", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(true))
        })
        .await;
    let state = service.state().await;
    assert_eq!(state["reason"], json!(null), "{state}");
    assert_eq!(state["nodes"]["subscribed"], 1, "{state}");

    // The fabric is removed and cannot return: the table is full.
    world.fake.set_fabric_table_full(true);
    world.fake.remove_controller_fabric();

    // The adapters (MQTT) and the fabrics the part is bridged on to.
    let state = shown(&devices, node, |state| !state.reachable).await;
    assert!(on(&state).is_some(), "the last values stay");
    bridge
        .until("unreachable", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(false))
        })
        .await;
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Err(SetError::Unreachable)
    );
    // The operator's interface, which the command line and the management API share.
    let detail = service.call(Request::Node(node)).await.expect("the node");
    assert_eq!(detail["state"], "unreachable", "{detail}");
    let mut state = service.state().await;
    for _ in 0..100_000 {
        if state["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("full"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        state = service.state().await;
    }
    assert_eq!(state["state"], "running", "{state}");
    let reason = state["reason"].as_str().expect("a reason");
    assert!(
        reason.contains("fabric table of the node is full"),
        "{reason}"
    );
    assert_eq!(state["nodes"]["subscribed"], 0, "{state}");
    assert_eq!(state["nodes"]["by_state"]["unreachable"], 1, "{state}");
    let (summary, why) = service.summary();
    assert_eq!(summary, "running");
    assert_eq!(why.as_deref(), Some(reason));
    // A commissioning is refused by name, and the device is not touched.
    let other = world.fake.add_device(lamp(2, false));
    let refused = service
        .call(Request::Commission {
            code: other.manual_code(),
            label: None,
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: None,
        })
        .await;
    match refused {
        Err(failure) => assert_eq!(failure.code, ErrorCode::ControllerUnavailable, "{failure}"),
        Ok(started) => {
            let end = ended(&service, started["id"].as_u64().expect("an id")).await;
            assert_eq!(end["state"], "failed", "{end}");
            assert_eq!(end["error"]["code"], "controller_unavailable", "{end}");
        }
    }
    assert!(other.is_commissionable());

    // It stays so, without a line more in the log, however long it takes.
    for _ in 0..600 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        world.fake.advance(Duration::from_secs(1));
    }
    assert!(!shown(&devices, node, |_| true).await.reachable);
    assert_eq!(said("removed the controller's fabric from this node"), 1);
    assert_eq!(said("the fabric table of the node is full"), 1);
    assert_eq!(said("installed again on this node"), 0);

    // Room in the table: the fabric returns and the node with it, without a restart.
    world.fake.set_fabric_table_full(false);
    shown(&devices, node, |state| state.reachable).await;
    bridge
        .until("reachable again", |bridge| {
            bridge.reachable(endpoint) == Some(Value::Bool(true))
        })
        .await;
    let detail = service.call(Request::Node(node)).await.expect("the node");
    assert_eq!(detail["state"], "subscribed", "{detail}");
    let state = service.state().await;
    assert_eq!(state["reason"], json!(null), "{state}");
    assert_eq!(state["nodes"]["subscribed"], 1, "{state}");
    assert_eq!(
        devices.set(NodeId::new(node), EP1, &set_on(true)).await,
        Ok(())
    );
    assert_eq!(said("installed again on this node"), 1);
    assert_eq!(said("removed the controller's fabric from this node"), 1);
    host.stop().await;
    bridge.stop().await;
}

const POWER_TOPOLOGY: ClusterId = ClusterId::new(0x009C);
const FEATURE_MAP: AttributeId = AttributeId::new(0xFFFC);
const CLUSTER_REVISION: AttributeId = AttributeId::new(0xFFFD);
const POWER_ACCURACY: AttributeId = AttributeId::new(0x0002);
const ENERGY_ACCURACY: AttributeId = AttributeId::new(0x0000);
const ENERGY_MEASURED: EventId = EventId::new(0x00);
const ELECTRICAL_SENSOR: u32 = 0x0510;
const PLUG: u32 = 0x010A;
/// The Power Topology features `NodeTopology`, `TreeTopology` and `SetTopology`.
const NODE_TOPOLOGY: u32 = 0b001;
const TREE_TOPOLOGY: u32 = 0b010;
const SET_TOPOLOGY: u32 = 0b100;
/// The largest magnitude the measurement clusters allow: 2^62.
const LARGEST: i64 = 4_611_686_018_427_387_904;

/// A `MeasurementAccuracyStruct` with 64-bit limits and one accuracy range.
fn accuracy(measurement_type: u8) -> Value {
    Value::Struct(vec![
        (0, Value::U8(measurement_type)),
        (1, Value::Bool(true)),
        (2, Value::I64(-LARGEST)),
        (3, Value::I64(LARGEST)),
        (
            4,
            Value::List(vec![Value::Struct(vec![
                (0, Value::I64(-LARGEST)),
                (1, Value::I64(LARGEST)),
                (2, Value::U16(100)),
            ])]),
        ),
    ])
}

/// The clusters of the Electrical Sensor as a measuring plug serves them: the Power
/// Topology with `topology`, the power measurement of alternating current with a current
/// that is null, and the energy it took in.
fn sensor_clusters(topology: u32) -> Vec<FakeCluster> {
    let mut energy_measurement = measuring(
        ENERGY_MEASUREMENT,
        vec![
            (ENERGY_ACCURACY, accuracy(14)),
            (ENERGY_IMPORTED, energy(18_250_000)),
            // Imported and cumulative.
            (FEATURE_MAP, Value::U32(0b0101)),
            (CLUSTER_REVISION, Value::U16(2)),
        ],
    );
    energy_measurement.events = vec![ENERGY_MEASURED];
    vec![
        measuring(
            POWER_TOPOLOGY,
            vec![
                (FEATURE_MAP, Value::U32(topology)),
                (CLUSTER_REVISION, Value::U16(1)),
            ],
        ),
        measuring(
            POWER_MEASUREMENT,
            vec![
                (AttributeId::new(0x0000), Value::U8(2)),
                (AttributeId::new(0x0001), Value::U8(3)),
                (
                    POWER_ACCURACY,
                    Value::List(vec![accuracy(5), accuracy(1), accuracy(2)]),
                ),
                (VOLTAGE, Value::I64(231_400)),
                (ACTIVE_CURRENT, Value::Null),
                (ACTIVE_POWER, Value::I64(0)),
                (FEATURE_MAP, Value::U32(0b10)),
                (CLUSTER_REVISION, Value::U16(3)),
            ],
        ),
        energy_measurement,
    ]
}

fn device_types(types: &[u32]) -> FakeCluster {
    measuring(
        DESCRIPTOR,
        vec![(
            DEVICE_TYPE_LIST,
            Value::List(
                types
                    .iter()
                    .map(|id| Value::Struct(vec![(0, Value::U32(*id)), (1, Value::U16(1))]))
                    .collect(),
            ),
        )],
    )
}

/// A plug: the fake light as an On/Off Plug-in Unit, with `more` on its endpoint.
fn plug(discriminator: u16, types: &[u32], more: Vec<FakeCluster>) -> FakeDeviceConfig {
    let mut config = FakeDeviceConfig::light(discriminator);
    let endpoint = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id == light::ENDPOINT)
        .expect("the plug");
    endpoint.clusters.push(device_types(types));
    endpoint.clusters.extend(more);
    config
}

/// A plug that measures, with the Electrical Sensor on its own endpoint.
fn sensor_plug(discriminator: u16, topology: u32) -> FakeDeviceConfig {
    plug(
        discriminator,
        &[PLUG, ELECTRICAL_SENSOR],
        sensor_clusters(topology),
    )
}

fn all_bridged() -> ExposureArgs {
    ExposureArgs {
        bridged: Some(BridgedArg::All),
        ..ExposureArgs::default()
    }
}

impl BridgeSide {
    fn described(&self, endpoint: EndpointId) -> matter_rs_engine::EndpointDescription {
        self.fake
            .endpoints()
            .into_iter()
            .find(|description| description.id == endpoint)
            .expect("the endpoint is described")
    }

    fn device_types(&self, endpoint: EndpointId) -> Vec<(u32, u16)> {
        self.described(endpoint)
            .device_types
            .iter()
            .map(|listed| (listed.id.raw(), listed.revision))
            .collect()
    }

    fn clusters(&self, endpoint: EndpointId) -> Vec<u32> {
        self.described(endpoint)
            .clusters
            .iter()
            .map(|cluster| cluster.id.raw())
            .collect()
    }

    /// How often the bridge told its engine a value of the attribute.
    fn told(&self, endpoint: EndpointId, cluster: ClusterId, attribute: AttributeId) -> usize {
        self.fake
            .attribute_log()
            .iter()
            .filter(|value| {
                (value.endpoint, value.cluster, value.attribute) == (endpoint, cluster, attribute)
            })
            .count()
    }
}

/// The device types and the clusters of a plug that is bridged on and does not measure.
const PLAIN_DEVICE_TYPES: [(u32, u16); 2] = [(PLUG, 4), (0x0013, 3)];
const PLAIN_CLUSTERS: [u32; 3] = [0x0003, 0x0006, 0x0039];

/// A plug that measures is bridged on with the Electrical Sensor on its own endpoint: the
/// clusters, the values and the events are the device's, at the rate of its reports.
#[tokio::test(start_paused = true)]
async fn a_measuring_plug_is_bridged_on_with_its_electrical_sensor() {
    let mut world = World::new();
    let bridge_storage = Arc::new(MemoryStorage::new());
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::clone(&bridge_storage), &world.hub).await;
    let device = world.fake.add_device(sensor_plug(1, NODE_TOPOLOGY));
    let node = commission_with(&service, &device, Some("Desk Plug"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;

    // One bridged device on one endpoint: the plug, the sensor beside it.
    assert_eq!(bridge.supervisor.bridge().devices().len(), 1);
    assert_eq!(
        bridge.device_types(endpoint),
        [(PLUG, 4), (ELECTRICAL_SENSOR, 1), (0x0013, 3)]
    );
    assert_eq!(
        bridge.clusters(endpoint),
        [0x0003, 0x0006, 0x009C, 0x0090, 0x0091, 0x0039]
    );
    let described = bridge.described(endpoint);
    let cluster = |id: ClusterId| described.cluster(id).expect("the cluster").clone();
    // The power the plug measures is that of its whole node, which is this endpoint here.
    let topology = cluster(POWER_TOPOLOGY);
    assert_eq!(
        (topology.revision, topology.feature_map),
        (1, TREE_TOPOLOGY)
    );
    assert!(topology.attributes.is_empty());
    // The measurement clusters are the device's: revision, features, attributes.
    let power = cluster(POWER_MEASUREMENT);
    assert_eq!((power.revision, power.feature_map), (3, 0b10));
    assert_eq!(
        power.attributes,
        [0x0000, 0x0001, 0x0002, 0x0004, 0x0005, 0x0008].map(AttributeId::new)
    );
    assert!(power.events.is_empty());
    let energy_measurement = cluster(ENERGY_MEASUREMENT);
    assert_eq!(
        (energy_measurement.revision, energy_measurement.feature_map),
        (2, 0b0101)
    );
    assert_eq!(
        energy_measurement.attributes,
        [ENERGY_ACCURACY, ENERGY_IMPORTED]
    );
    assert_eq!(energy_measurement.events, [ENERGY_MEASURED]);

    // Every value is what the device reported: structures whole, a null as a null.
    let read = |cluster, attribute| bridge.fake.read(endpoint, cluster, attribute);
    assert_eq!(
        read(POWER_MEASUREMENT, POWER_ACCURACY),
        Some(Value::List(vec![accuracy(5), accuracy(1), accuracy(2)]))
    );
    assert_eq!(read(POWER_MEASUREMENT, VOLTAGE), Some(Value::I64(231_400)));
    assert_eq!(read(POWER_MEASUREMENT, ACTIVE_CURRENT), Some(Value::Null));
    assert_eq!(read(POWER_MEASUREMENT, ACTIVE_POWER), Some(Value::I64(0)));
    assert_eq!(
        read(ENERGY_MEASUREMENT, ENERGY_ACCURACY),
        Some(accuracy(14))
    );
    assert_eq!(
        read(ENERGY_MEASUREMENT, ENERGY_IMPORTED),
        Some(energy(18_250_000))
    );
    assert_eq!(bridge.on(endpoint), Some(Value::Bool(false)));

    // The device reports: 64 bits arrive whole, a null replaces a number, a number a null.
    let path = |cluster, attribute| ConcreteAttributePath::new(EP1, cluster, attribute);
    let power_path = path(POWER_MEASUREMENT, ACTIVE_POWER);
    device
        .set_attribute(power_path, Value::I64(9_007_199_254_740_993))
        .expect("the device has the attribute");
    bridge
        .until("the power", |bridge| {
            bridge.fake.read(endpoint, POWER_MEASUREMENT, ACTIVE_POWER)
                == Some(Value::I64(9_007_199_254_740_993))
        })
        .await;
    device
        .set_attribute(path(POWER_MEASUREMENT, VOLTAGE), Value::Null)
        .expect("the device has the attribute");
    device
        .set_attribute(path(POWER_MEASUREMENT, ACTIVE_CURRENT), Value::I64(-265))
        .expect("the device has the attribute");
    device
        .set_attribute(path(ENERGY_MEASUREMENT, ENERGY_IMPORTED), energy(LARGEST))
        .expect("the device has the attribute");
    bridge
        .until("the other readings", |bridge| {
            let read = |cluster, attribute| bridge.fake.read(endpoint, cluster, attribute);
            read(POWER_MEASUREMENT, VOLTAGE) == Some(Value::Null)
                && read(POWER_MEASUREMENT, ACTIVE_CURRENT) == Some(Value::I64(-265))
                && read(ENERGY_MEASUREMENT, ENERGY_IMPORTED) == Some(energy(LARGEST))
        })
        .await;

    // A value the device repeats is told nobody again: one change, one value set.
    let told = bridge.told(endpoint, POWER_MEASUREMENT, ACTIVE_POWER);
    for _ in 0..5 {
        device
            .set_attribute(power_path, Value::I64(9_007_199_254_740_993))
            .expect("the device has the attribute");
    }
    device
        .set_attribute(power_path, Value::I64(1_500))
        .expect("the device has the attribute");
    bridge
        .until("the new power", |bridge| {
            bridge.fake.read(endpoint, POWER_MEASUREMENT, ACTIVE_POWER) == Some(Value::I64(1_500))
        })
        .await;
    assert_eq!(
        bridge.told(endpoint, POWER_MEASUREMENT, ACTIVE_POWER),
        told + 1
    );
    // And a reading touches nothing else of the bridged device.
    assert_eq!(
        bridge.told(endpoint, light::ON_OFF, light::ON_OFF_ATTRIBUTE),
        0
    );

    // The event of the energy measurement, a structure in a structure, is the device's.
    let measured = Value::Struct(vec![(0, energy(LARGEST))]);
    device
        .emit_event(
            ConcreteEventPath {
                endpoint: EP1,
                cluster: ENERGY_MEASUREMENT,
                event: ENERGY_MEASURED,
            },
            EventPriority::Info,
            measured.clone(),
        )
        .expect("the device has the event");
    bridge
        .until("the event", |bridge| {
            bridge.fake.event_log().iter().any(|event| {
                (event.endpoint, event.cluster, event.event)
                    == (endpoint, ENERGY_MEASUREMENT, ENERGY_MEASURED)
                    && event.payload == measured
            })
        })
        .await;

    // A controller cannot write a reading, and is told so at once.
    let written = bridge
        .fake
        .write(endpoint, POWER_MEASUREMENT, ACTIVE_POWER, Value::I64(1))
        .await
        .expect("the node runs");
    assert_eq!(written.status, Status::UnsupportedWrite);
    assert_eq!(
        bridge.fake.read(endpoint, POWER_MEASUREMENT, ACTIVE_POWER),
        Some(Value::I64(1_500))
    );
    // The plug is still a plug.
    assert_eq!(bridge.invoke(endpoint, light::ON).await, Status::Success);
    bridge
        .until("the plug is on", |bridge| {
            bridge.on(endpoint) == Some(Value::Bool(true))
        })
        .await;

    // A restart with the device away: the same endpoint, with the sensor and the last
    // readings, from what was stored.
    let engine = bridge.fake.clone();
    host.stop().await;
    bridge.stop().await;
    device.go_offline();
    world.hub = ControlledHub::new();
    let bridge = BridgeSide::start_on(engine, Arc::clone(&bridge_storage), &world.hub).await;
    let host = world.start_on_hub().await;
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(
        bridge.device_types(endpoint),
        [(PLUG, 4), (ELECTRICAL_SENSOR, 1), (0x0013, 3)]
    );
    let read = |cluster, attribute| bridge.fake.read(endpoint, cluster, attribute);
    assert_eq!(
        read(POWER_MEASUREMENT, ACTIVE_POWER),
        Some(Value::I64(1_500))
    );
    assert_eq!(read(POWER_MEASUREMENT, VOLTAGE), Some(Value::Null));
    assert_eq!(
        read(ENERGY_MEASUREMENT, ENERGY_IMPORTED),
        Some(energy(LARGEST))
    );
    assert_eq!(bridge.reachable(endpoint), Some(Value::Bool(false)));
    host.stop().await;
    bridge.stop().await;
}

/// A plug that does not measure is bridged on exactly as before, and so is one whose
/// sensor cannot be said for this node: nothing stands in for what is left out.
#[tokio::test(start_paused = true)]
async fn a_plug_without_a_sensor_that_can_be_served_is_bridged_on_as_a_plug_alone() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::new(MemoryStorage::new()), &world.hub).await;

    // No sensor at all.
    let plain = world.fake.add_device(plug(1, &[PLUG], Vec::new()));
    let node = commission_with(&service, &plain, Some("Plain"), all_bridged()).await;
    let plain_endpoint = bridge.bridged(node, 1).await;
    assert_eq!(bridge.device_types(plain_endpoint), PLAIN_DEVICE_TYPES);
    assert_eq!(bridge.clusters(plain_endpoint), PLAIN_CLUSTERS);

    // The measurement clusters without the device type that makes them a sensor.
    let untyped = world
        .fake
        .add_device(plug(2, &[PLUG], sensor_clusters(TREE_TOPOLOGY)));
    let node = commission_with(&service, &untyped, Some("Untyped"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;
    assert_eq!(bridge.device_types(endpoint), PLAIN_DEVICE_TYPES);
    assert_eq!(bridge.clusters(endpoint), PLAIN_CLUSTERS);

    // A sensor that measures a set of the device's endpoints and never says which.
    let set = world.fake.add_device(sensor_plug(3, SET_TOPOLOGY));
    let node = commission_with(&service, &set, Some("Set"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;
    assert_eq!(bridge.device_types(endpoint), PLAIN_DEVICE_TYPES);
    assert_eq!(bridge.clusters(endpoint), PLAIN_CLUSTERS);
    // The readings are still the adapters': only the bridged device has none.
    let state = shown(&world.devices(), node, |state| state.reachable).await;
    assert_eq!(measured(&state, EP1, Reading::Voltage), Some(Some(231_400)));
    // The plain description is the same for all three, cluster for cluster.
    assert_eq!(
        bridge.described(endpoint).clusters,
        bridge.described(plain_endpoint).clusters
    );
    host.stop().await;
    bridge.stop().await;
}

/// A plug as one is sold: the sensor before the plug in the device types, clusters of
/// revision 1, a `SetTopology` whose list is the plug's own endpoint, the power measurement
/// with the RMS readings, and all four energies as structures without their optional
/// times.
fn real_plug(discriminator: u16) -> FakeDeviceConfig {
    let revision = || (CLUSTER_REVISION, Value::U16(1));
    let mut energy_measurement = measuring(
        ENERGY_MEASUREMENT,
        vec![
            (ENERGY_ACCURACY, accuracy(14)),
            (ENERGY_IMPORTED, energy(18_250_000)),
            (ENERGY_EXPORTED, energy(0)),
            (PERIODIC_IMPORTED, energy(1_250)),
            (PERIODIC_EXPORTED, Value::Null),
            // Imported and exported, cumulative and periodic.
            (FEATURE_MAP, Value::U32(0b1111)),
            revision(),
        ],
    );
    energy_measurement.events = vec![ENERGY_MEASURED, PERIODIC_MEASURED];
    plug(
        discriminator,
        &[ELECTRICAL_SENSOR, PLUG],
        vec![
            measuring(
                POWER_TOPOLOGY,
                vec![
                    (AVAILABLE_ENDPOINTS, Value::List(vec![Value::U16(1)])),
                    (FEATURE_MAP, Value::U32(SET_TOPOLOGY)),
                    revision(),
                ],
            ),
            measuring(
                POWER_MEASUREMENT,
                vec![
                    (AttributeId::new(0x0000), Value::U8(2)),
                    (AttributeId::new(0x0001), Value::U8(3)),
                    (
                        POWER_ACCURACY,
                        Value::List(vec![accuracy(5), accuracy(11), accuracy(12)]),
                    ),
                    (ACTIVE_POWER, Value::I64(61_250)),
                    (RMS_VOLTAGE, Value::I64(231_400)),
                    (RMS_CURRENT, Value::I64(265)),
                    (FEATURE_MAP, Value::U32(0b10)),
                    revision(),
                ],
            ),
            energy_measurement,
        ],
    )
}

const AVAILABLE_ENDPOINTS: AttributeId = AttributeId::new(0x0000);
const RMS_VOLTAGE: AttributeId = AttributeId::new(0x000B);
const RMS_CURRENT: AttributeId = AttributeId::new(0x000C);
const PERIODIC_IMPORTED: AttributeId = AttributeId::new(0x0003);
const PERIODIC_EXPORTED: AttributeId = AttributeId::new(0x0004);
const PERIODIC_MEASURED: EventId = EventId::new(0x01);

/// A plug whose Power Topology is the set of its own endpoint is bridged on with its
/// sensor, which says that it measures its endpoint. The list is a value: the sensor goes
/// when the device reports another one and is back with the endpoint alone, in place.
#[tokio::test(start_paused = true)]
async fn a_set_of_the_plugs_own_endpoint_is_bridged_on_as_its_sensor() {
    let mut world = World::new();
    let bridge_storage = Arc::new(MemoryStorage::new());
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::clone(&bridge_storage), &world.hub).await;
    let device = world.fake.add_device(real_plug(1));
    let node = commission_with(&service, &device, Some("Desk Plug"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;

    // The plug's kind is found behind the sensor, and both are on the one endpoint.
    let with_sensor = [(PLUG, 4), (ELECTRICAL_SENSOR, 1), (0x0013, 3)];
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    assert_eq!(
        bridge.clusters(endpoint),
        [0x0003, 0x0006, 0x009C, 0x0090, 0x0091, 0x0039]
    );
    let described = bridge.described(endpoint);
    let cluster = |id: ClusterId| described.cluster(id).expect("the cluster").clone();
    // A set of one endpoint is that endpoint: a tree with nothing below it, which has no
    // list to serve.
    let topology = cluster(POWER_TOPOLOGY);
    assert_eq!(
        (topology.revision, topology.feature_map),
        (1, TREE_TOPOLOGY)
    );
    assert!(topology.attributes.is_empty());
    assert_eq!(
        bridge
            .fake
            .read(endpoint, POWER_TOPOLOGY, AVAILABLE_ENDPOINTS),
        None
    );
    // The measurement clusters are the device's, at its revision.
    let power = cluster(POWER_MEASUREMENT);
    assert_eq!((power.revision, power.feature_map), (1, 0b10));
    assert_eq!(
        power.attributes,
        [0x0000, 0x0001, 0x0002, 0x0008, 0x000B, 0x000C].map(AttributeId::new)
    );
    assert!(power.events.is_empty());
    let energy_measurement = cluster(ENERGY_MEASUREMENT);
    assert_eq!(
        (energy_measurement.revision, energy_measurement.feature_map),
        (1, 0b1111)
    );
    assert_eq!(
        energy_measurement.attributes,
        [0x0000, 0x0001, 0x0002, 0x0003, 0x0004].map(AttributeId::new)
    );
    assert_eq!(
        energy_measurement.events,
        [ENERGY_MEASURED, PERIODIC_MEASURED]
    );
    // The values are the device's: an energy has the fields the device gave it, no more.
    let read = |cluster, attribute| bridge.fake.read(endpoint, cluster, attribute);
    assert_eq!(
        read(ENERGY_MEASUREMENT, ENERGY_IMPORTED),
        Some(Value::Struct(vec![
            (0, Value::I64(18_250_000)),
            (3, Value::U64(0)),
            (4, Value::U64(60_000)),
        ]))
    );
    assert_eq!(read(ENERGY_MEASUREMENT, ENERGY_EXPORTED), Some(energy(0)));
    assert_eq!(
        read(ENERGY_MEASUREMENT, PERIODIC_IMPORTED),
        Some(energy(1_250))
    );
    assert_eq!(
        read(ENERGY_MEASUREMENT, PERIODIC_EXPORTED),
        Some(Value::Null)
    );
    assert_eq!(
        read(POWER_MEASUREMENT, ACTIVE_POWER),
        Some(Value::I64(61_250))
    );
    assert_eq!(
        read(POWER_MEASUREMENT, RMS_VOLTAGE),
        Some(Value::I64(231_400))
    );
    assert_eq!(read(POWER_MEASUREMENT, RMS_CURRENT), Some(Value::I64(265)));
    assert_eq!(
        read(POWER_MEASUREMENT, POWER_ACCURACY),
        Some(Value::List(vec![accuracy(5), accuracy(11), accuracy(12)]))
    );

    // Readings and both energy events go on as for any sensor.
    let path = |cluster, attribute| ConcreteAttributePath::new(EP1, cluster, attribute);
    let report = |cluster, attribute, value| {
        device
            .set_attribute(path(cluster, attribute), value)
            .expect("the device has the attribute");
    };
    report(POWER_MEASUREMENT, RMS_CURRENT, Value::I64(270));
    bridge
        .until("the current", |bridge| {
            bridge.fake.read(endpoint, POWER_MEASUREMENT, RMS_CURRENT) == Some(Value::I64(270))
        })
        .await;
    for (event, field) in [(ENERGY_MEASURED, 0), (PERIODIC_MEASURED, 0)] {
        let measured = Value::Struct(vec![(field, energy(18_251_250))]);
        device
            .emit_event(
                ConcreteEventPath {
                    endpoint: EP1,
                    cluster: ENERGY_MEASUREMENT,
                    event,
                },
                EventPriority::Info,
                measured.clone(),
            )
            .expect("the device has the event");
        bridge
            .until("the event", |bridge| {
                bridge.fake.event_log().iter().any(|emitted| {
                    (emitted.endpoint, emitted.cluster, emitted.event)
                        == (endpoint, ENERGY_MEASUREMENT, event)
                        && emitted.payload == measured
                })
            })
            .await;
    }

    // The device reports another set: endpoints that are none of this node. The sensor
    // goes, the plug stays where it is; an empty set changes nothing of that.
    let endpoints = |ids: &[u16]| Value::List(ids.iter().map(|id| Value::U16(*id)).collect());
    for other in [endpoints(&[1, 2]), endpoints(&[]), endpoints(&[2])] {
        report(POWER_TOPOLOGY, AVAILABLE_ENDPOINTS, other);
        bridge
            .until("the sensor is left out", |bridge| {
                bridge.device_types(endpoint) == PLAIN_DEVICE_TYPES
            })
            .await;
        assert_eq!(bridge.clusters(endpoint), PLAIN_CLUSTERS);
        // The readings are still the adapters'.
        let state = shown(&world.devices(), node, |state| state.reachable).await;
        assert_eq!(measured(&state, EP1, Reading::Power), Some(Some(61_250)));
    }
    // A reading that arrives meanwhile brings nothing back.
    report(POWER_MEASUREMENT, ACTIVE_POWER, Value::I64(1_500));
    shown(&world.devices(), node, |state| {
        measured(state, EP1, Reading::Power) == Some(Some(1_500))
    })
    .await;
    assert_eq!(bridge.device_types(endpoint), PLAIN_DEVICE_TYPES);

    // The set is the endpoint alone again: the sensor is back, with the values of now.
    report(POWER_TOPOLOGY, AVAILABLE_ENDPOINTS, endpoints(&[1]));
    bridge
        .until("the sensor is back", |bridge| {
            bridge.device_types(endpoint) == with_sensor
                && bridge.fake.read(endpoint, POWER_MEASUREMENT, ACTIVE_POWER)
                    == Some(Value::I64(1_500))
        })
        .await;
    assert_eq!(bridge.bridged(node, 1).await, endpoint);

    // A restart with the device away: the same endpoint with the sensor, from what was
    // stored of the device, its list included.
    let engine = bridge.fake.clone();
    host.stop().await;
    bridge.stop().await;
    device.go_offline();
    world.hub = ControlledHub::new();
    let bridge = BridgeSide::start_on(engine, Arc::clone(&bridge_storage), &world.hub).await;
    let host = world.start_on_hub().await;
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    assert_eq!(
        bridge.fake.read(endpoint, POWER_MEASUREMENT, ACTIVE_POWER),
        Some(Value::I64(1_500))
    );
    host.stop().await;
    bridge.stop().await;
}

/// A reading the device reports in a shape the attribute does not have is no reading: it is
/// not passed on, and what needs it is left out until the device reports a value again.
#[tokio::test(start_paused = true)]
async fn a_reading_of_the_wrong_shape_is_not_passed_on() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::new(MemoryStorage::new()), &world.hub).await;
    let device = world.fake.add_device(sensor_plug(1, TREE_TOPOLOGY));
    let node = commission_with(&service, &device, Some("Plug"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;
    let with_sensor = [(PLUG, 4), (ELECTRICAL_SENSOR, 1), (0x0013, 3)];
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    let path = |cluster, attribute| ConcreteAttributePath::new(EP1, cluster, attribute);
    let report = |cluster, attribute, value| {
        device
            .set_attribute(path(cluster, attribute), value)
            .expect("the device has the attribute");
    };
    // Whether the bridged device lists the attribute; `None` without the cluster.
    let lists = |bridge: &BridgeSide, cluster: ClusterId, attribute: AttributeId| {
        bridge
            .described(endpoint)
            .clusters
            .iter()
            .find(|listed| listed.id == cluster)
            .map(|listed| listed.has_attribute(attribute))
    };

    // An optional reading: it alone is left out, and it is back with a number.
    report(POWER_MEASUREMENT, VOLTAGE, Value::Utf8("231.4 V".into()));
    bridge
        .until("the voltage is left out", |bridge| {
            lists(bridge, POWER_MEASUREMENT, VOLTAGE) == Some(false)
        })
        .await;
    assert_eq!(
        lists(&bridge, POWER_MEASUREMENT, ACTIVE_POWER),
        Some(true),
        "the other readings stay"
    );
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    report(POWER_MEASUREMENT, VOLTAGE, Value::I64(229_900));
    bridge
        .until("the voltage is back", |bridge| {
            bridge.fake.read(endpoint, POWER_MEASUREMENT, VOLTAGE) == Some(Value::I64(229_900))
        })
        .await;

    // A reading its cluster must have: the cluster is left out, the other one stays.
    report(POWER_MEASUREMENT, ACTIVE_POWER, Value::Bool(true));
    bridge
        .until("the power measurement is left out", |bridge| {
            lists(bridge, POWER_MEASUREMENT, ACTIVE_POWER).is_none()
        })
        .await;
    assert_eq!(
        lists(&bridge, ENERGY_MEASUREMENT, ENERGY_IMPORTED),
        Some(true)
    );
    assert_eq!(bridge.device_types(endpoint), with_sensor);

    // Neither cluster left: a plug alone, on its endpoint.
    report(ENERGY_MEASUREMENT, ENERGY_IMPORTED, Value::I64(18_250_000));
    bridge
        .until("the sensor is left out", |bridge| {
            bridge.device_types(endpoint) == PLAIN_DEVICE_TYPES
        })
        .await;
    assert_eq!(bridge.clusters(endpoint), PLAIN_CLUSTERS);

    // The device reports as it should again: everything is back, with the new values.
    report(POWER_MEASUREMENT, ACTIVE_POWER, Value::I64(1_200));
    report(ENERGY_MEASUREMENT, ENERGY_IMPORTED, energy(18_260_000));
    bridge
        .until("the sensor is back", |bridge| {
            let read = |cluster, attribute| bridge.fake.read(endpoint, cluster, attribute);
            read(POWER_MEASUREMENT, ACTIVE_POWER) == Some(Value::I64(1_200))
                && read(ENERGY_MEASUREMENT, ENERGY_IMPORTED) == Some(energy(18_260_000))
        })
        .await;
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    host.stop().await;
    bridge.stop().await;
}

/// A device that gains the sensor with a new firmware, and loses it again, keeps its
/// bridged device on the same endpoint.
#[tokio::test(start_paused = true)]
async fn a_sensor_that_comes_or_goes_with_a_firmware_changes_the_bridged_device_in_place() {
    let mut world = World::new();
    let host = world.start().await;
    let service = host.service();
    let bridge = BridgeSide::start(Arc::new(MemoryStorage::new()), &world.hub).await;
    let config = plug(1, &[PLUG], Vec::new());
    let on_off = config
        .endpoints
        .iter()
        .find(|endpoint| endpoint.id == light::ENDPOINT)
        .expect("the plug")
        .clusters[0]
        .clone();
    let device = world.fake.add_device(config);
    let node = commission_with(&service, &device, Some("Plug"), all_bridged()).await;
    let endpoint = bridge.bridged(node, 1).await;
    assert_eq!(bridge.device_types(endpoint), PLAIN_DEVICE_TYPES);

    // The device restarts with a firmware that measures.
    let restart_with = |types: &[u32], more: Vec<FakeCluster>| {
        let mut clusters = vec![on_off.clone(), device_types(types)];
        clusters.extend(more);
        device.add_endpoint(FakeEndpoint { id: EP1, clusters });
        device.restart();
    };
    restart_with(&[PLUG, ELECTRICAL_SENSOR], sensor_clusters(TREE_TOPOLOGY));
    let with_sensor = [(PLUG, 4), (ELECTRICAL_SENSOR, 1), (0x0013, 3)];
    for _ in 0..600 {
        if bridge.device_types(endpoint) == with_sensor {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        world.fake.advance(Duration::from_secs(1));
    }
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(bridge.device_types(endpoint), with_sensor);
    assert_eq!(
        bridge.fake.read(endpoint, POWER_MEASUREMENT, VOLTAGE),
        Some(Value::I64(231_400))
    );

    // And with one that does not measure any more.
    restart_with(&[PLUG], Vec::new());
    for _ in 0..600 {
        if bridge.device_types(endpoint) == PLAIN_DEVICE_TYPES {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        world.fake.advance(Duration::from_secs(1));
    }
    assert_eq!(bridge.bridged(node, 1).await, endpoint);
    assert_eq!(bridge.device_types(endpoint), PLAIN_DEVICE_TYPES);
    assert_eq!(bridge.clusters(endpoint), PLAIN_CLUSTERS);
    assert_eq!(bridge.fake.read(endpoint, POWER_MEASUREMENT, VOLTAGE), None);
    host.stop().await;
    bridge.stop().await;
}
