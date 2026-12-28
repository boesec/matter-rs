//! The readings of a measuring plug on the wire, in process: a node of this engine carries an
//! endpoint that is a plug and an Electrical Sensor at once, and the engine's controller reads
//! it and subscribes to it as an ecosystem does.
//!
//! What the product hands the node are dynamic values: signed 64-bit readings, nulls, lists of
//! structures within structures, and an event whose fields are a structure. The tests pin that
//! each of them arrives at a reader as it was given, and that a reading that changes and the
//! event are reported to a subscriber.

use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::testing::block_on;
use matter_rs_engine::{
    AttributeId, AttributePath, ClusterDescription, ClusterId, ControllerEvent, ControllerRunning,
    DeviceType, DeviceTypeId, EndpointDescription, EndpointId, EventId, EventOutcome, EventPath,
    MemoryStorage, NodeId, Running, SubscribeRequest, SubscriptionId, Value,
};

use crate::controller_on_rsmatter::{
    AGGREGATOR, Fixture, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting,
};
use crate::table::DESCRIPTOR;

/// How long one step of a test may take.
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) const PLUG: EndpointId = EndpointId::new(3);
pub(crate) const NODE: NodeId = NodeId::new(0x0E1E_0001);

const DEVICE_TYPE_LIST: AttributeId = AttributeId::new(0x0000);
const SERVER_LIST: AttributeId = AttributeId::new(0x0001);
const FEATURE_MAP: AttributeId = AttributeId::new(0xFFFC);
const CLUSTER_REVISION: AttributeId = AttributeId::new(0xFFFD);

const POWER: ClusterId = ClusterId::new(0x0090);
const ENERGY: ClusterId = ClusterId::new(0x0091);
const TOPOLOGY: ClusterId = ClusterId::new(0x009C);

const POWER_MODE: AttributeId = AttributeId::new(0x0000);
const NUMBER_OF_MEASUREMENT_TYPES: AttributeId = AttributeId::new(0x0001);
const ACCURACY: AttributeId = AttributeId::new(0x0002);
const VOLTAGE: AttributeId = AttributeId::new(0x0004);
const ACTIVE_CURRENT: AttributeId = AttributeId::new(0x0005);
const ACTIVE_POWER: AttributeId = AttributeId::new(0x0008);
const ENERGY_ACCURACY: AttributeId = AttributeId::new(0x0000);
const CUMULATIVE_ENERGY_IMPORTED: AttributeId = AttributeId::new(0x0001);
const CUMULATIVE_ENERGY_MEASURED: EventId = EventId::new(0x00);

/// A reading no 32-bit or floating-point value holds.
const LARGE: i64 = (1 << 62) + 1;

/// The accuracy of one kind of measurement, as a device states it: a structure with a list of
/// structures in it.
fn accuracy(measurement_type: u8) -> Value {
    Value::Struct(vec![
        (0, Value::U8(measurement_type)),
        (1, Value::Bool(true)),
        (2, Value::I64(-LARGE)),
        (3, Value::I64(LARGE)),
        (
            4,
            Value::List(vec![Value::Struct(vec![
                (0, Value::I64(-LARGE)),
                (1, Value::I64(LARGE)),
                (2, Value::U16(100)),
            ])]),
        ),
    ])
}

/// An energy measurement: the energy and the time it was taken at.
fn energy(milliwatt_hours: i64) -> Value {
    Value::Struct(vec![
        (0, Value::I64(milliwatt_hours)),
        (1, Value::U32(820_454_400)),
    ])
}

fn cluster(
    id: u32,
    revision: u16,
    feature_map: u32,
    attributes: &[AttributeId],
) -> ClusterDescription {
    ClusterDescription {
        id: ClusterId::new(id),
        revision,
        feature_map,
        attributes: attributes.to_vec(),
        accepted_commands: vec![],
        generated_commands: vec![],
        events: vec![],
        manage_writes: vec![],
    }
}

/// A plug that measures: the plug's device type and the Electrical Sensor on one endpoint,
/// with the three clusters of the sensor beside the plug's own.
fn measuring_plug() -> EndpointDescription {
    let mut energy_cluster = cluster(
        ENERGY.raw(),
        1,
        0x05,
        &[ENERGY_ACCURACY, CUMULATIVE_ENERGY_IMPORTED],
    );
    energy_cluster.events = vec![CUMULATIVE_ENERGY_MEASURED];
    EndpointDescription {
        id: PLUG,
        device_types: vec![
            DeviceType {
                id: DeviceTypeId::new(0x010A),
                revision: 4,
            },
            DeviceType {
                id: DeviceTypeId::new(0x0510),
                revision: 1,
            },
        ],
        clusters: vec![
            cluster(ON_OFF.raw(), 6, 0, &[ON_OFF_ATTRIBUTE]),
            cluster(
                POWER.raw(),
                3,
                0x02,
                &[
                    POWER_MODE,
                    NUMBER_OF_MEASUREMENT_TYPES,
                    ACCURACY,
                    VOLTAGE,
                    ACTIVE_CURRENT,
                    ACTIVE_POWER,
                ],
            ),
            energy_cluster,
            cluster(TOPOLOGY.raw(), 1, 0x02, &[]),
        ],
        parent: Some(AGGREGATOR),
        initial_values: vec![
            (ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(true)),
            (POWER, POWER_MODE, Value::U8(2)),
            (POWER, NUMBER_OF_MEASUREMENT_TYPES, Value::U8(3)),
            (
                POWER,
                ACCURACY,
                Value::List(vec![accuracy(1), accuracy(2), accuracy(5)]),
            ),
            (POWER, VOLTAGE, Value::I64(230_100)),
            (POWER, ACTIVE_CURRENT, Value::Null),
            (POWER, ACTIVE_POWER, Value::I64(LARGE)),
            (ENERGY, ENERGY_ACCURACY, accuracy(14)),
            (ENERGY, CUMULATIVE_ENERGY_IMPORTED, energy(LARGE)),
        ],
        tags: vec![],
        groups: false,
    }
}

/// A controller with a node it has commissioned, which carries the measuring plug or whatever
/// else a test puts in its place.
pub(crate) struct World {
    pub(crate) plug: Light,
    pub(crate) controller: Box<dyn ControllerRunning>,
    node: Box<dyn Running>,
    _fixture: Fixture,
}

impl World {
    fn new() -> Self {
        Self::with(measuring_plug())
    }

    /// A world whose node carries `endpoint`, which has the id [`PLUG`].
    pub(crate) fn with(endpoint: EndpointDescription) -> Self {
        let fixture = Fixture::new();
        let node = fixture.start(Arc::new(MemoryStorage::new()));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(fixture.identity(), fixture.trust()),
            STEP_TIMEOUT,
        )
        .expect("the controller starts");
        let plug = Light::new();
        block_on(plug.node().add_endpoint(endpoint)).expect("the plug is added");
        block_on_within(
            controller.commission(plug.pairing_target(), NODE, accepting()),
            STEP_TIMEOUT,
        )
        .expect("the node is commissioned");
        Self {
            plug,
            controller,
            node,
            _fixture: fixture,
        }
    }

    /// Reads one attribute of the plug; `None` when the node has no value for it.
    fn read(&self, cluster: ClusterId, attribute: AttributeId) -> Option<Value> {
        let reports = block_on_within(
            self.controller
                .read(NODE, vec![AttributePath::new(PLUG, cluster, attribute)]),
            STEP_TIMEOUT,
        )
        .expect("the node answers the read");
        assert_eq!(reports.len(), 1, "{reports:?}");
        reports[0].value().cloned().map(widened)
    }

    /// Subscribes to everything the sensor's two measuring clusters have.
    fn subscribe(&self) -> SubscriptionId {
        self.subscribe_to(&[POWER, ENERGY])
    }

    /// Subscribes to all attributes of these clusters of the plug, and to all events.
    pub(crate) fn subscribe_to(&self, clusters: &[ClusterId]) -> SubscriptionId {
        block_on_within(
            self.controller.subscribe(
                NODE,
                SubscribeRequest {
                    attributes: clusters
                        .iter()
                        .map(|cluster| AttributePath::cluster(PLUG, *cluster))
                        .collect(),
                    events: vec![EventPath::ALL],
                    min_interval: Duration::ZERO,
                    max_interval: Duration::from_secs(600),
                    event_min: None,
                    keep_subscriptions: false,
                },
            ),
            STEP_TIMEOUT,
        )
        .expect("the node accepts the subscription")
    }

    /// The controller's next event, if one comes within `limit`.
    fn event_within(&self, limit: Duration) -> Option<ControllerEvent> {
        let deadline = Instant::now() + limit;
        let mut event = self.controller.next_event();
        loop {
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            if let std::task::Poll::Ready(event) = event.as_mut().poll(&mut context) {
                return event.ok();
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// What `subscription` reports until `done` says of everything collected that it is
    /// enough: the values by attribute and the fields of the events, in the order they came.
    pub(crate) fn reported(
        &self,
        subscription: SubscriptionId,
        done: impl Fn(&Reported) -> bool,
    ) -> Reported {
        let deadline = Instant::now() + STEP_TIMEOUT;
        let mut reported = Reported::default();
        while !done(&reported) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "not reported in time, so far {reported:?}");
            reported.take(subscription, self.event_within(left));
        }
        reported
    }

    /// What `subscription` reports within `quiet`.
    fn reported_within(&self, subscription: SubscriptionId, quiet: Duration) -> Reported {
        let deadline = Instant::now() + quiet;
        let mut reported = Reported::default();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return reported;
            }
            reported.take(subscription, self.event_within(left));
        }
    }

    pub(crate) fn end(self) {
        let _ = block_on_within(self.controller.stop(), STEP_TIMEOUT);
        let _ = block_on_within(self.node.stop(), STEP_TIMEOUT);
    }
}

/// The value with every integer in its widest form. An integer travels in as few octets as
/// hold it, so a reader finds the number that was given, not the width it was given in.
pub(crate) fn widened(value: Value) -> Value {
    match value {
        Value::U8(v) => Value::U64(u64::from(v)),
        Value::U16(v) => Value::U64(u64::from(v)),
        Value::U32(v) => Value::U64(u64::from(v)),
        Value::I8(v) => Value::I64(i64::from(v)),
        Value::I16(v) => Value::I64(i64::from(v)),
        Value::I32(v) => Value::I64(i64::from(v)),
        Value::List(entries) => Value::List(entries.into_iter().map(widened).collect()),
        Value::Struct(fields) => Value::Struct(
            fields
                .into_iter()
                .map(|(tag, value)| (tag, widened(value)))
                .collect(),
        ),
        other => other,
    }
}

/// What a subscription reported, every integer in its widest form.
#[derive(Debug, Default)]
pub(crate) struct Reported {
    pub(crate) values: Vec<(ClusterId, AttributeId, Value)>,
    events: Vec<(ClusterId, EventId, Value)>,
}

impl Reported {
    fn take(&mut self, subscription: SubscriptionId, event: Option<ControllerEvent>) {
        match event {
            Some(ControllerEvent::Report {
                subscription: of,
                attributes,
                events,
                ..
            }) if of == subscription => {
                for report in attributes {
                    assert_eq!(report.path.endpoint, PLUG, "{report:?}");
                    let value = report
                        .value()
                        .unwrap_or_else(|| panic!("a status in place of a value: {report:?}"))
                        .clone();
                    self.values
                        .push((report.path.cluster, report.path.attribute, widened(value)));
                }
                for report in events {
                    if report.path.endpoint != PLUG {
                        continue;
                    }
                    match report.outcome {
                        EventOutcome::Event(record) => {
                            self.events.push((
                                report.path.cluster,
                                report.path.event,
                                widened(record.payload),
                            ));
                        }
                        EventOutcome::Status(status) => {
                            panic!("a status in place of an event: {status:?}")
                        }
                    }
                }
            }
            Some(ControllerEvent::SubscriptionLost {
                subscription: of,
                cause,
                ..
            }) if of == subscription => panic!("the subscription is lost: {cause:?}"),
            _ => {}
        }
    }

    pub(crate) fn value(&self, cluster: ClusterId, attribute: AttributeId) -> Option<&Value> {
        self.values
            .iter()
            .rev()
            .find(|(of, id, _)| *of == cluster && *id == attribute)
            .map(|(_, _, value)| value)
    }
}

/// The ids in a list of unsigned values or of structures whose first field is the id.
fn ids(list: Option<Value>) -> Vec<u64> {
    let Some(Value::List(entries)) = list else {
        panic!("not a list: {list:?}")
    };
    entries
        .iter()
        .map(|entry| {
            let id = match entry {
                Value::Struct(fields) => &fields[0].1,
                other => other,
            };
            match id {
                Value::U64(id) => *id,
                other => panic!("not an id: {other:?}"),
            }
        })
        .collect()
}

/// A reader finds the plug and the sensor on the one endpoint, and every value as the
/// product gave it: 64 bits without loss, a null as a null, the nested structures whole.
#[test]
fn the_readings_of_a_measuring_plug_are_read_as_they_were_given() {
    let world = World::new();

    assert_eq!(
        ids(world.read(DESCRIPTOR, DEVICE_TYPE_LIST)),
        vec![0x010A, 0x0510]
    );
    let servers = ids(world.read(DESCRIPTOR, SERVER_LIST));
    for cluster in [ON_OFF, POWER, ENERGY, TOPOLOGY] {
        assert!(
            servers.contains(&u64::from(cluster.raw())),
            "{cluster:?} is missing in {servers:?}"
        );
    }

    assert_eq!(world.read(POWER, POWER_MODE), Some(Value::U64(2)));
    assert_eq!(world.read(POWER, VOLTAGE), Some(Value::I64(230_100)));
    assert_eq!(world.read(POWER, ACTIVE_CURRENT), Some(Value::Null));
    assert_eq!(world.read(POWER, ACTIVE_POWER), Some(Value::I64(LARGE)));
    assert_eq!(
        world.read(POWER, ACCURACY),
        Some(widened(Value::List(vec![
            accuracy(1),
            accuracy(2),
            accuracy(5)
        ])))
    );
    assert_eq!(
        world.read(ENERGY, ENERGY_ACCURACY),
        Some(widened(accuracy(14)))
    );
    assert_eq!(
        world.read(ENERGY, CUMULATIVE_ENERGY_IMPORTED),
        Some(widened(energy(LARGE)))
    );
    // The features and the revisions are the ones described, not rs-matter's own.
    assert_eq!(world.read(POWER, FEATURE_MAP), Some(Value::U64(0x02)));
    assert_eq!(world.read(ENERGY, FEATURE_MAP), Some(Value::U64(0x05)));
    assert_eq!(world.read(TOPOLOGY, FEATURE_MAP), Some(Value::U64(0x02)));
    assert_eq!(world.read(POWER, CLUSTER_REVISION), Some(Value::U64(3)));
    world.end();
}

/// A subscriber is primed with the readings, is reported a reading that changes, also to a
/// null, and gets the event of the energy measurement with its structure.
#[test]
fn a_subscriber_is_reported_the_readings_that_change_and_the_energy_event() {
    let world = World::new();
    let node = world.plug.node();
    let subscription = world.subscribe();

    let primed = world.reported(subscription, |reported| {
        reported.value(POWER, ACTIVE_POWER).is_some()
            && reported.value(ENERGY, CUMULATIVE_ENERGY_IMPORTED).is_some()
    });
    assert_eq!(
        primed.value(POWER, ACTIVE_POWER),
        Some(&Value::I64(LARGE)),
        "{primed:?}"
    );
    assert_eq!(
        primed.value(ENERGY, CUMULATIVE_ENERGY_IMPORTED),
        Some(&widened(energy(LARGE))),
        "{primed:?}"
    );
    // Whatever is left of the priming is not what the next steps look at.
    world.reported_within(subscription, Duration::from_millis(500));

    block_on(node.set_attribute(PLUG, POWER, ACTIVE_POWER, Value::I64(-LARGE))).unwrap();
    let changed = world.reported(subscription, |reported| {
        reported.value(POWER, ACTIVE_POWER).is_some()
    });
    assert_eq!(
        changed.values,
        vec![(POWER, ACTIVE_POWER, Value::I64(-LARGE))]
    );

    block_on(node.set_attribute(PLUG, POWER, ACTIVE_POWER, Value::Null)).unwrap();
    let gone = world.reported(subscription, |reported| {
        reported.value(POWER, ACTIVE_POWER).is_some()
    });
    assert_eq!(gone.values, vec![(POWER, ACTIVE_POWER, Value::Null)]);

    let measured = Value::Struct(vec![(0, energy(LARGE - 1))]);
    block_on(node.emit_event(PLUG, ENERGY, CUMULATIVE_ENERGY_MEASURED, measured.clone())).unwrap();
    block_on(node.set_attribute(PLUG, ENERGY, CUMULATIVE_ENERGY_IMPORTED, energy(LARGE - 1)))
        .unwrap();
    let energy_report = world.reported(subscription, |reported| {
        !reported.events.is_empty() && reported.value(ENERGY, CUMULATIVE_ENERGY_IMPORTED).is_some()
    });
    assert_eq!(
        energy_report.events,
        vec![(ENERGY, CUMULATIVE_ENERGY_MEASURED, widened(measured))]
    );
    assert_eq!(
        energy_report.value(ENERGY, CUMULATIVE_ENERGY_IMPORTED),
        Some(&widened(energy(LARGE - 1)))
    );
    world.end();
}
