//! What a subscriber hears of values that are set and do not change, in process: a node of
//! this engine, the engine's controller, and a subscription between them over real sockets.
//!
//! No test waits for a silence. Each sets the values that must not be reported, then changes
//! one attribute that is there for nothing else, the marker: a change is reported at the
//! latest with the next one, so whatever came up to the marker is all there is.

use std::cell::Cell;
use std::thread;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::testing::block_on;
use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, AttributeValue, AttributeWrite,
    ClusterDescription, ClusterId, ConcreteAttributePath, DeviceType, DeviceTypeId,
    EndpointDescription, PeerStatus, SubscriptionId, Value,
};

use crate::controller_on_rsmatter::AGGREGATOR;
use crate::electrical_on_rsmatter::{NODE, PLUG, STEP_TIMEOUT, World, widened};

/// A cluster of the test vendor: a client may write everything in it.
const CLUSTER: ClusterId = ClusterId::new(0xFFF1_FC01);
/// The same shape once more, to see that the data version of one says nothing of the other.
const OTHER_CLUSTER: ClusterId = ClusterId::new(0xFFF1_FC02);
/// The cluster of the marker, so that it moves no data version a test looks at.
const MARKER_CLUSTER: ClusterId = ClusterId::new(0xFFF1_FC03);
const MARKER: AttributeId = AttributeId::new(0);
const NUMBER: AttributeId = AttributeId::new(1);
const NULLABLE: AttributeId = AttributeId::new(2);
const FLOAT: AttributeId = AttributeId::new(3);
const LIST: AttributeId = AttributeId::new(4);
const STRUCTURE: AttributeId = AttributeId::new(5);

/// The number at the start.
const START: u16 = 1000;

fn structure(number: Value) -> Value {
    Value::Struct(vec![(0, number), (1, Value::Null)])
}

fn endpoint() -> EndpointDescription {
    let values = [
        (MARKER, Value::U32(0)),
        (NUMBER, Value::U16(START)),
        (NULLABLE, Value::Null),
        (FLOAT, Value::F32(f32::NAN)),
        (LIST, Value::List(vec![Value::U16(1), Value::U16(2)])),
        (STRUCTURE, structure(Value::U32(7))),
    ];
    let clusters = [CLUSTER, OTHER_CLUSTER, MARKER_CLUSTER];
    EndpointDescription {
        id: PLUG,
        device_types: vec![DeviceType {
            id: DeviceTypeId::new(0x010A),
            revision: 4,
        }],
        clusters: clusters
            .iter()
            .map(|id| ClusterDescription {
                id: *id,
                revision: 1,
                feature_map: 0,
                attributes: values.iter().map(|(id, _)| *id).collect(),
                accepted_commands: vec![],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![],
            })
            .collect(),
        parent: Some(AGGREGATOR),
        initial_values: clusters
            .iter()
            .flat_map(|cluster| {
                values
                    .iter()
                    .map(|(id, value)| (*cluster, *id, value.clone()))
            })
            .collect(),
        tags: vec![],
        groups: false,
    }
}

/// A subscriber of all clusters that has everything it was primed with behind it.
struct Subscriber {
    world: World,
    subscription: SubscriptionId,
    marker: Cell<u32>,
}

impl Subscriber {
    fn new() -> Self {
        let world = World::with(endpoint());
        let subscription = world.subscribe_to(&[CLUSTER, OTHER_CLUSTER, MARKER_CLUSTER]);
        let subscriber = Self {
            world,
            subscription,
            marker: Cell::new(0),
        };
        subscriber.heard();
        subscriber
    }

    fn set(&self, attribute: AttributeId, value: Value) {
        self.set_in(CLUSTER, attribute, value);
    }

    fn set_in(&self, cluster: ClusterId, attribute: AttributeId, value: Value) {
        block_on(
            self.world
                .plug
                .node()
                .set_attribute(PLUG, cluster, attribute, value),
        )
        .expect("the value is set");
    }

    /// Everything the subscriber was told since the last call, in order, without the marker.
    fn heard(&self) -> Vec<(ClusterId, AttributeId, Value)> {
        let marker = self.marker.get() + 1;
        self.marker.set(marker);
        self.set_in(MARKER_CLUSTER, MARKER, Value::U32(marker));
        let mut values = self
            .world
            .reported(self.subscription, |reported| {
                reported.value(MARKER_CLUSTER, MARKER) == Some(&widened(Value::U32(marker)))
            })
            .values;
        values.retain(|(cluster, _, _)| *cluster != MARKER_CLUSTER);
        values
    }

    /// The data version of a cluster as a client reads it, and the value of `NUMBER` there.
    fn read(&self, cluster: ClusterId) -> (u32, Value) {
        let reports = block_on_within(
            self.world
                .controller
                .read(NODE, vec![AttributePath::new(PLUG, cluster, NUMBER)]),
            STEP_TIMEOUT,
        )
        .expect("the node answers the read");
        match &reports[..] {
            [report] => match &report.outcome {
                AttributeOutcome::Value {
                    value,
                    data_version,
                } => (*data_version, widened(value.clone())),
                AttributeOutcome::Status(status) => panic!("a status: {status:?}"),
            },
            other => panic!("one report expected: {other:?}"),
        }
    }
}

/// The value an attribute has already is not reported and leaves the data version alone,
/// whatever the kind of the value; one that changes is reported once, alone and in a batch.
#[test]
fn a_subscriber_hears_only_of_values_that_change() {
    let subscriber = Subscriber::new();
    let (before, _) = subscriber.read(CLUSTER);

    for _ in 0..3 {
        subscriber.set(NUMBER, Value::U16(START));
        subscriber.set(NUMBER, Value::U64(u64::from(START)));
        subscriber.set(NULLABLE, Value::Null);
        subscriber.set(FLOAT, Value::F32(f32::NAN));
        subscriber.set(LIST, Value::List(vec![Value::U8(1), Value::U8(2)]));
        subscriber.set(STRUCTURE, structure(Value::U8(7)));
    }
    assert_eq!(subscriber.heard(), []);
    assert_eq!(subscriber.read(CLUSTER).0, before);

    let changes = [
        (NUMBER, Value::U16(1)),
        // From "not available" to a value, and back.
        (NULLABLE, Value::U8(0)),
        (NULLABLE, Value::Null),
        (FLOAT, Value::F32(0.5)),
        (LIST, Value::List(vec![Value::U16(2), Value::U16(1)])),
        (STRUCTURE, structure(Value::U32(8))),
    ];
    for (attribute, value) in changes {
        let (before, _) = subscriber.read(CLUSTER);
        subscriber.set(attribute, value.clone());
        assert_ne!(subscriber.read(CLUSTER).0, before, "{value:?}");
        assert_eq!(
            subscriber.heard(),
            [(CLUSTER, attribute, widened(value))],
            "a change is reported once"
        );
    }

    // A batch over two clusters: in one of them nothing changes.
    let (other, _) = subscriber.read(OTHER_CLUSTER);
    let value = |cluster, attribute, value| AttributeValue {
        endpoint: PLUG,
        cluster,
        attribute,
        value,
    };
    block_on(subscriber.world.plug.node().set_attributes(vec![
        value(OTHER_CLUSTER, NUMBER, Value::U16(START)),
        value(CLUSTER, NULLABLE, Value::Null),
        value(CLUSTER, NUMBER, Value::U16(2)),
        value(CLUSTER, FLOAT, Value::F32(0.5)),
    ]))
    .expect("the batch is set");
    assert_eq!(subscriber.read(OTHER_CLUSTER).0, other);
    assert_eq!(subscriber.heard(), [(CLUSTER, NUMBER, Value::U64(2))]);
    subscriber.world.end();
}

/// Whatever is set in quick succession and by however many tasks, the last value a subscriber
/// hears is the one the node serves.
#[test]
fn a_subscriber_ends_with_the_value_the_node_serves() {
    let subscriber = Subscriber::new();
    let last = |heard: Vec<(ClusterId, AttributeId, Value)>| {
        heard
            .into_iter()
            .rfind(|(cluster, attribute, _)| (*cluster, *attribute) == (CLUSTER, NUMBER))
            .map(|(_, _, value)| value)
    };

    // There and back, most of the time before a report went out in between.
    for _ in 0..20 {
        subscriber.set(NUMBER, Value::U16(1));
        subscriber.set(NUMBER, Value::U16(START));
        assert_eq!(
            last(subscriber.heard()),
            Some(Value::U64(u64::from(START))),
            "the way back is a change as well"
        );
    }

    let setters: Vec<_> = (0..4_u16)
        .map(|setter| {
            let node = subscriber.world.plug.node();
            thread::spawn(move || {
                for step in 0..100 {
                    let value = Value::U16((setter + step) % 3);
                    block_on(node.set_attribute(PLUG, CLUSTER, NUMBER, value))
                        .expect("the value is set");
                }
            })
        })
        .collect();
    for setter in setters {
        setter.join().expect("the setter ends");
    }
    let served = subscriber.read(CLUSTER).1;
    assert_eq!(last(subscriber.heard()), Some(served));
    subscriber.world.end();
}

/// The comparison is with what the node serves, not with what the product set last: a value a
/// controller wrote is not reported again when the product confirms it, and the product's old
/// value is a change after it.
#[test]
fn a_value_a_controller_wrote_is_what_the_next_one_is_compared_with() {
    let subscriber = Subscriber::new();
    let results = block_on_within(
        subscriber.world.controller.write(
            NODE,
            vec![AttributeWrite::new(
                ConcreteAttributePath {
                    endpoint: PLUG,
                    cluster: CLUSTER,
                    attribute: NUMBER,
                },
                Value::U16(5),
            )],
            None,
        ),
        STEP_TIMEOUT,
    )
    .expect("the node answers the write");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, PeerStatus::SUCCESS);
    assert_eq!(subscriber.heard(), [(CLUSTER, NUMBER, Value::U64(5))]);

    let (written, value) = subscriber.read(CLUSTER);
    assert_eq!(value, Value::U64(5));
    // The controller sent it in one octet, the product has it in two.
    subscriber.set(NUMBER, Value::U16(5));
    assert_eq!(subscriber.heard(), []);
    assert_eq!(subscriber.read(CLUSTER).0, written);

    subscriber.set(NUMBER, Value::U16(START));
    assert_eq!(
        subscriber.heard(),
        [(CLUSTER, NUMBER, Value::U64(u64::from(START)))]
    );
    subscriber.world.end();
}
