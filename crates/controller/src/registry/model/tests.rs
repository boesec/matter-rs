//! The registry's rules on the model alone: reports are fed in by hand, in the pieces and
//! the order a test needs, and the storage counts what is written.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Mutex;

use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributeReport, ClusterId, ConcreteAttributePath,
    ConcreteEventPath, EndpointId, EventId, EventOutcome, EventPriority, EventRecord, EventReport,
    EventTimestamp, MemoryStorage, NodeId, Status, Storage, StorageError, SubscriptionLossCause,
    Value,
};
use proptest::prelude::*;

use super::{Model, WantedRead};
use crate::error::Error;
use crate::registry::exposure::{Bridged, Exposure, ExposureChange, TopicError};
use crate::registry::record::{INDEX_KEY, RECORD_VERSION, RecordError, RecordKind};
use crate::registry::structure::{
    ATTRIBUTE_LIST, CLUSTER_REVISION, DESCRIPTOR, DEVICE_TYPE_LIST, PARTS_LIST, SERVER_LIST,
};
use crate::registry::{
    FabricRemoval, Freshness, NodeState, Problem, RecordProblem, RegistryEvent, VALUE_SAVE_INTERVAL,
};
use crate::subscription::SubscriptionEvent;

const NODE: NodeId = NodeId::new(5);
const OTHER: NodeId = NodeId::new(6);
const BASIC: ClusterId = ClusterId::new(0x0028);
const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON: AttributeId = AttributeId::new(0);
const LABEL: AttributeId = AttributeId::new(5);
const T0: Duration = Duration::from_secs(1_000);

/// A storage that counts the writes per key and can be made to fail them.
#[derive(Default)]
struct Counting {
    inner: MemoryStorage,
    stores: Mutex<BTreeMap<String, usize>>,
    failing: AtomicBool,
}

impl Counting {
    fn stores(&self, key: &str) -> usize {
        self.stores.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }
}

impl Storage for Counting {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(StorageError::Backend {
                message: String::from("disk full"),
            });
        }
        *self
            .stores
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default() += 1;
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(StorageError::Backend {
                message: String::from("disk full"),
            });
        }
        self.inner.remove(key)
    }
}

fn path(endpoint: u16, cluster: ClusterId, attribute: AttributeId) -> ConcreteAttributePath {
    ConcreteAttributePath::new(EndpointId::new(endpoint), cluster, attribute)
}

fn value(
    endpoint: u16,
    cluster: ClusterId,
    attribute: AttributeId,
    value: Value,
) -> AttributeReport {
    AttributeReport {
        path: path(endpoint, cluster, attribute),
        outcome: AttributeOutcome::Value {
            value,
            data_version: 1,
        },
    }
}

fn ids(ids: &[u32]) -> Value {
    Value::List(ids.iter().map(|id| Value::U32(*id)).collect())
}

/// What the root endpoint of a bridge with the endpoints `parts` reports.
fn root(parts: &[u32]) -> Vec<AttributeReport> {
    vec![
        value(0, DESCRIPTOR, PARTS_LIST, ids(parts)),
        value(
            0,
            DESCRIPTOR,
            SERVER_LIST,
            ids(&[DESCRIPTOR.raw(), BASIC.raw()]),
        ),
        value(0, DESCRIPTOR, ATTRIBUTE_LIST, ids(&[0, 1, 2, 3, 0xFFFB])),
        value(0, BASIC, ATTRIBUTE_LIST, ids(&[LABEL.raw(), 0xFFFB])),
        value(0, BASIC, LABEL, Value::Utf8(String::from("hall"))),
    ]
}

/// What a light on `endpoint` reports.
fn light(endpoint: u16, on: bool) -> Vec<AttributeReport> {
    vec![
        value(
            endpoint,
            DESCRIPTOR,
            SERVER_LIST,
            ids(&[DESCRIPTOR.raw(), ON_OFF.raw()]),
        ),
        value(
            endpoint,
            DESCRIPTOR,
            DEVICE_TYPE_LIST,
            Value::List(vec![Value::Struct(vec![
                (0, Value::U16(0x0100)),
                (1, Value::U8(3)),
            ])]),
        ),
        value(
            endpoint,
            ON_OFF,
            ATTRIBUTE_LIST,
            ids(&[ON.raw(), 0xFFFB, 0xFFFD]),
        ),
        value(endpoint, ON_OFF, CLUSTER_REVISION, Value::U8(6)),
        value(endpoint, ON_OFF, ON, Value::Bool(on)),
    ]
}

fn report(attributes: Vec<AttributeReport>) -> SubscriptionEvent {
    SubscriptionEvent::Report {
        attributes,
        events: Vec::new(),
    }
}

fn established() -> SubscriptionEvent {
    SubscriptionEvent::Established {
        max_interval: Duration::from_secs(60),
    }
}

fn lost() -> SubscriptionEvent {
    SubscriptionEvent::Lost {
        cause: SubscriptionLossCause::LivenessTimeout,
    }
}

fn load(storage: &Arc<Counting>) -> (Model, Vec<RecordProblem>) {
    Model::load(Arc::clone(storage) as Arc<dyn Storage>, T0).expect("the registry loads")
}

fn events(model: &mut Model) -> Vec<RegistryEvent> {
    core::iter::from_fn(|| model.poll_event()).collect()
}

/// A model with `NODE` as a bridge with two lights, established at `T0`.
fn bridge(storage: &Arc<Counting>) -> Model {
    let (mut model, problems) = load(storage);
    assert!(problems.is_empty());
    model.add(NODE, None).expect("the node is added");
    let mut prime = root(&[1, 2]);
    prime.extend(light(1, false));
    prime.extend(light(2, true));
    model.subscription_event(T0, NODE, report(prime));
    model.subscription_event(T0, NODE, established());
    model
}

fn endpoints(model: &Model, node: NodeId) -> Vec<u16> {
    model
        .node(node)
        .expect("the node is known")
        .structure()
        .endpoints
        .keys()
        .map(|id| id.raw())
        .collect()
}

fn read(model: &Model, node: NodeId, at: ConcreteAttributePath) -> Option<(Value, Freshness)> {
    model
        .node(node)?
        .attribute(&at)
        .map(|view| (view.value.clone(), view.freshness))
}

#[test]
fn a_first_priming_fills_the_node_and_reports_it_once() {
    let storage = Arc::new(Counting::default());
    let (mut model, _) = load(&storage);
    model.add(NODE, Some(String::from("bridge"))).unwrap();
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Subscribing);
    assert!(model.node(NODE).unwrap().structure().is_empty());

    model.subscription_event(T0, NODE, report(root(&[1])));
    // Primed values are there, but not current before the device confirmed.
    assert_eq!(
        read(&model, NODE, path(0, BASIC, LABEL)),
        Some((Value::Utf8(String::from("hall")), Freshness::LastKnown))
    );
    assert!(model.node(NODE).unwrap().structure().is_empty());
    assert_eq!(storage.stores(&RecordKind::Structure.key(NODE)), 0);
    model.subscription_event(T0, NODE, report(light(1, true)));
    model.subscription_event(T0, NODE, established());

    assert_eq!(endpoints(&model, NODE), [0, 1]);
    assert_eq!(
        read(&model, NODE, path(1, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::Current))
    );
    let events = events(&mut model);
    let structure: Vec<&RegistryEvent> = events
        .iter()
        .filter(|event| matches!(event, RegistryEvent::StructureChanged { .. }))
        .collect();
    assert_eq!(
        structure,
        [&RegistryEvent::StructureChanged {
            node: NODE,
            added: vec![EndpointId::new(0), EndpointId::new(1)],
            removed: Vec::new(),
            changed: Vec::new(),
        }],
        "the structure is computed once, when the priming ends"
    );
    assert_eq!(
        events.last(),
        Some(&RegistryEvent::StateChanged {
            node: NODE,
            state: NodeState::Subscribed
        })
    );
    assert_eq!(storage.stores(&RecordKind::Structure.key(NODE)), 1);
    assert_eq!(storage.stores(&RecordKind::Values.key(NODE)), 0);
}

#[test]
fn what_a_finished_priming_does_not_mention_is_gone() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    model.subscription_event(T0, NODE, lost());
    assert_eq!(
        read(&model, NODE, path(2, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::LastKnown)),
        "a lost node keeps its values as last known"
    );

    // While we were away endpoint 2 went and the root lost its label.
    let mut first = root(&[1]);
    first.retain(|report| report.path != path(0, BASIC, LABEL));
    model.subscription_event(T0, NODE, report(first));
    assert!(read(&model, NODE, path(0, BASIC, LABEL)).is_some());
    assert!(
        read(&model, NODE, path(2, ON_OFF, ON)).is_some(),
        "nothing is dropped before the priming has ended"
    );
    model.subscription_event(T0, NODE, report(light(1, false)));
    model.subscription_event(T0, NODE, established());

    assert_eq!(read(&model, NODE, path(0, BASIC, LABEL)), None);
    assert_eq!(read(&model, NODE, path(2, ON_OFF, ON)), None);
    assert_eq!(endpoints(&model, NODE), [0, 1]);
    assert!(
        events(&mut model).contains(&RegistryEvent::StructureChanged {
            node: NODE,
            added: Vec::new(),
            removed: vec![EndpointId::new(2)],
            changed: vec![EndpointId::new(0)],
        })
    );
}

#[test]
fn a_priming_that_is_cut_off_removes_nothing() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.subscription_event(T0, NODE, lost());
    events(&mut model);
    let before = model.node(NODE).unwrap().attribute_count();

    // The first piece of a new priming: endpoint 1 only, with a new value.
    model.subscription_event(T0, NODE, report(light(1, true)));
    model.subscription_event(T0, NODE, lost());

    assert_eq!(model.node(NODE).unwrap().attribute_count(), before);
    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
    assert_eq!(
        read(&model, NODE, path(1, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::LastKnown)),
        "what the priming brought is kept"
    );
    assert_eq!(
        read(&model, NODE, path(2, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::LastKnown))
    );
    assert!(
        !events(&mut model)
            .iter()
            .any(|event| matches!(event, RegistryEvent::StructureChanged { .. }))
    );

    // The same for a priming that ends with a failed attempt, and with the engine's stop.
    model.subscription_event(T0, NODE, report(root(&[1, 2])));
    model.subscription_event(
        T0,
        NODE,
        SubscriptionEvent::AttemptFailed {
            attempt: 0,
            error: matter_rs_engine::Error::NodeUnreachable(NODE),
        },
    );
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Unreachable);
    assert_eq!(model.node(NODE).unwrap().attribute_count(), before);
    model.subscription_event(T0, NODE, report(root(&[1, 2])));
    model.engine_stopped(T0);
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Stopped);
    assert_eq!(model.node(NODE).unwrap().attribute_count(), before);
}

#[test]
fn a_device_that_primes_nothing_has_nothing() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.subscription_event(T0, NODE, lost());
    model.subscription_event(T0, NODE, established());
    assert_eq!(model.node(NODE).unwrap().attribute_count(), 0);
    assert!(model.node(NODE).unwrap().structure().is_empty());
}

#[test]
fn a_status_in_place_of_a_value_drops_the_value() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    let on = path(1, ON_OFF, ON);
    let refused = || {
        report(vec![AttributeReport {
            path: on,
            outcome: AttributeOutcome::Status(Status::UnsupportedAccess.into()),
        }])
    };
    model.subscription_event(T0, NODE, refused());
    assert_eq!(read(&model, NODE, on), None, "a missing value is absent");
    assert_eq!(
        events(&mut model),
        [RegistryEvent::ValuesChanged {
            node: NODE,
            paths: vec![on]
        }]
    );
    // A status for something that had no value changes nothing.
    model.subscription_event(T0, NODE, refused());
    assert!(events(&mut model).is_empty());
}

#[test]
fn only_values_that_differ_are_reported_as_changed() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    model.subscription_event(T0, NODE, report(light(1, false)));
    assert!(events(&mut model).is_empty(), "the same values again");
    model.subscription_event(T0, NODE, report(light(1, true)));
    assert_eq!(
        events(&mut model),
        [RegistryEvent::ValuesChanged {
            node: NODE,
            paths: vec![path(1, ON_OFF, ON)]
        }]
    );
    let node = model.node(NODE).unwrap();
    assert_eq!(
        node.attribute(&path(1, ON_OFF, ON)).unwrap().data_version,
        Some(1)
    );
}

#[test]
fn a_removed_endpoint_takes_its_values_and_is_stored_at_once() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    let structure_key = RecordKind::Structure.key(NODE);
    let written = storage.stores(&structure_key);

    model.subscription_event(
        T0 + Duration::from_secs(10),
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1]))]),
    );

    assert_eq!(endpoints(&model, NODE), [0, 1]);
    assert_eq!(read(&model, NODE, path(2, ON_OFF, ON)), None);
    assert_eq!(read(&model, NODE, path(2, DESCRIPTOR, SERVER_LIST)), None);
    assert_eq!(
        events(&mut model),
        [
            RegistryEvent::StructureChanged {
                node: NODE,
                added: Vec::new(),
                removed: vec![EndpointId::new(2)],
                changed: vec![EndpointId::new(0)],
            },
            RegistryEvent::ValuesChanged {
                node: NODE,
                paths: vec![path(0, DESCRIPTOR, PARTS_LIST)]
            },
        ]
    );
    assert_eq!(
        storage.stores(&structure_key),
        written + 1,
        "written at once"
    );
    assert_eq!(
        storage.stores(&RecordKind::Values.key(NODE)),
        0,
        "the values wait for their interval"
    );

    // Killed right now and started again: the endpoint stays gone.
    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(endpoints(&model, NODE), [0, 1]);
}

#[test]
fn values_older_than_the_structure_lose_what_the_structure_no_longer_has() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.flush().expect("the values are written");
    assert!(
        read(&load(&storage).0, NODE, path(2, ON_OFF, ON)).is_some(),
        "the values record holds endpoint 2"
    );
    // Endpoint 2 goes; the structure is written, the values are not, and the controller
    // is killed.
    model.subscription_event(
        T0 + Duration::from_secs(10),
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1]))]),
    );
    drop(model);

    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(endpoints(&model, NODE), [0, 1]);
    assert_eq!(read(&model, NODE, path(2, ON_OFF, ON)), None);
    assert_eq!(
        read(&model, NODE, path(1, ON_OFF, ON)),
        Some((Value::Bool(false), Freshness::LastKnown))
    );
    assert_eq!(
        model.next_save(),
        Some(T0 + VALUE_SAVE_INTERVAL),
        "the stale record is replaced with the next write"
    );
}

#[test]
fn a_new_endpoint_the_device_does_not_describe_is_read() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    assert!(model.take_reads().is_empty());

    model.subscription_event(
        T0,
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1, 2, 3]))]),
    );
    assert_eq!(endpoints(&model, NODE), [0, 1, 2, 3]);
    let reads = model.take_reads();
    assert_eq!(
        reads,
        [WantedRead {
            node: NODE,
            epoch: 1,
            endpoints: vec![EndpointId::new(3)],
        }]
    );
    assert!(model.take_reads().is_empty(), "asked for once");
    events(&mut model);

    model.read_result(T0, NODE, 1, light(3, true));
    assert_eq!(
        read(&model, NODE, path(3, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::Current))
    );
    assert!(
        events(&mut model).contains(&RegistryEvent::StructureChanged {
            node: NODE,
            added: Vec::new(),
            removed: Vec::new(),
            changed: vec![EndpointId::new(3)],
        })
    );
    assert!(
        model.take_reads().is_empty(),
        "a read asks for no further read"
    );
}

#[test]
fn an_endpoint_that_reports_itself_before_it_is_listed_keeps_its_values() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    // The attributes of the new endpoint come first, the list that names it after.
    model.subscription_event(T0, NODE, report(light(3, true)));
    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
    model.subscription_event(
        T0,
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1, 2, 3]))]),
    );
    assert_eq!(endpoints(&model, NODE), [0, 1, 2, 3]);
    assert_eq!(
        read(&model, NODE, path(3, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::Current))
    );
    assert!(model.take_reads().is_empty(), "nothing is left to read");
}

#[test]
fn the_answer_to_a_read_of_an_earlier_subscription_is_not_taken() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.subscription_event(
        T0,
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1, 2, 3]))]),
    );
    let epoch = model.take_reads()[0].epoch;
    model.subscription_event(T0, NODE, lost());
    model.read_result(T0, NODE, epoch, light(3, true));
    assert_eq!(read(&model, NODE, path(3, ON_OFF, ON)), None);
    // Established again: still not, the priming has brought what there is.
    model.subscription_event(T0, NODE, report(root(&[1])));
    model.subscription_event(T0, NODE, established());
    model.read_result(T0, NODE, epoch, light(3, true));
    assert_eq!(read(&model, NODE, path(3, ON_OFF, ON)), None);
}

#[test]
fn clusters_and_attributes_a_list_no_longer_names_are_dropped() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    model.subscription_event(
        T0,
        NODE,
        report(vec![value(0, BASIC, ATTRIBUTE_LIST, ids(&[0xFFFB]))]),
    );
    assert_eq!(read(&model, NODE, path(0, BASIC, LABEL)), None);
    model.subscription_event(
        T0,
        NODE,
        report(vec![value(
            1,
            DESCRIPTOR,
            SERVER_LIST,
            ids(&[DESCRIPTOR.raw()]),
        )]),
    );
    assert_eq!(read(&model, NODE, path(1, ON_OFF, ON)), None);
    assert_eq!(read(&model, NODE, path(1, ON_OFF, CLUSTER_REVISION)), None);
    assert!(read(&model, NODE, path(2, ON_OFF, ON)).is_some());
    let changed: Vec<Vec<EndpointId>> = events(&mut model)
        .into_iter()
        .filter_map(|event| match event {
            RegistryEvent::StructureChanged { changed, .. } => Some(changed),
            _ => None,
        })
        .collect();
    assert_eq!(
        changed,
        [vec![EndpointId::new(0)], vec![EndpointId::new(1)]]
    );
}

#[test]
fn values_are_written_collected_and_only_when_they_changed() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    let key = RecordKind::Values.key(NODE);
    let step = Duration::from_secs(1);
    assert_eq!(model.next_save(), Some(T0 + VALUE_SAVE_INTERVAL));
    let toggle = |on: bool| report(vec![value(1, ON_OFF, ON, Value::Bool(on))]);

    // A change every second for ten minutes: one write per interval, none by a report.
    let mut now = T0;
    let mut on = false;
    while now <= T0 + 2 * VALUE_SAVE_INTERVAL {
        now += step;
        on = !on;
        model.subscription_event(now, NODE, toggle(on));
        model.save_due(now);
    }
    assert_eq!(storage.stores(&key), 2);

    // Nothing changes: nothing is due and nothing is written, however long it takes.
    model.save_due(now + VALUE_SAVE_INTERVAL);
    let written = storage.stores(&key);
    assert_eq!(model.next_save(), None);
    model.subscription_event(now, NODE, toggle(on));
    model.save_due(now + 10 * VALUE_SAVE_INTERVAL);
    model.flush().unwrap();
    assert_eq!(
        storage.stores(&key),
        written,
        "the same value again is no change"
    );

    // One change, then a clean stop: one write, and none for a second flush.
    model.subscription_event(now, NODE, toggle(!on));
    assert_eq!(model.next_save(), Some(now + VALUE_SAVE_INTERVAL));
    model.save_due(now + VALUE_SAVE_INTERVAL - step);
    assert_eq!(
        storage.stores(&key),
        written,
        "not before the interval is over"
    );
    model.flush().unwrap();
    model.flush().unwrap();
    assert_eq!(storage.stores(&key), written + 1);
    assert_eq!(
        read(&load(&storage).0, NODE, path(1, ON_OFF, ON)),
        Some((Value::Bool(!on), Freshness::LastKnown))
    );
}

#[test]
fn each_node_has_its_own_write() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.add(OTHER, None).unwrap();
    model.flush().unwrap();
    let late = T0 + Duration::from_secs(200);
    model.subscription_event(late, OTHER, report(light(1, true)));
    model.subscription_event(late, OTHER, established());
    model.subscription_event(
        late,
        NODE,
        report(vec![value(1, ON_OFF, ON, Value::Bool(true))]),
    );
    model.save_due(late + VALUE_SAVE_INTERVAL);
    assert_eq!(storage.stores(&RecordKind::Values.key(NODE)), 2);
    assert_eq!(storage.stores(&RecordKind::Values.key(OTHER)), 1);
}

#[test]
fn a_failed_write_is_reported_and_tried_again() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    events(&mut model);
    storage.fail(true);
    let due = T0 + VALUE_SAVE_INTERVAL;
    model.save_due(due);
    assert!(matches!(
        events(&mut model).as_slice(),
        [RegistryEvent::StorageFailed {
            node: Some(NODE),
            ..
        }]
    ));
    assert_eq!(model.next_save(), Some(due + VALUE_SAVE_INTERVAL));
    assert!(model.flush().is_err());
    // A structure that cannot be written is reported and written with a later attempt.
    model.subscription_event(
        due,
        NODE,
        report(vec![value(0, DESCRIPTOR, PARTS_LIST, ids(&[1]))]),
    );
    assert!(
        events(&mut model)
            .iter()
            .any(|event| matches!(event, RegistryEvent::StorageFailed { .. }))
    );
    storage.fail(false);
    model.flush().expect("the storage works again");
    let (model, _) = load(&storage);
    assert_eq!(endpoints(&model, NODE), [0, 1]);
    assert!(read(&model, NODE, path(1, ON_OFF, ON)).is_some());
}

fn press(number: u64) -> EventReport {
    EventReport {
        path: ConcreteEventPath {
            endpoint: EndpointId::new(1),
            cluster: ClusterId::new(0x3B),
            event: EventId::new(1),
        },
        outcome: EventOutcome::Event(EventRecord {
            number,
            priority: EventPriority::Info,
            timestamp: EventTimestamp::System(0),
            payload: Value::Struct(vec![(0, Value::U8(1))]),
        }),
    }
}

#[test]
fn events_are_passed_on_and_only_their_watermark_is_kept() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.flush().unwrap();
    events(&mut model);
    assert_eq!(model.node(NODE).unwrap().watermark(), None);
    model.subscription_event(
        T0,
        NODE,
        SubscriptionEvent::Report {
            attributes: Vec::new(),
            events: vec![press(7), press(9)],
        },
    );
    assert_eq!(
        events(&mut model),
        [RegistryEvent::Events {
            node: NODE,
            events: vec![press(7), press(9)]
        }]
    );
    assert_eq!(model.node(NODE).unwrap().watermark(), Some(9));
    assert_eq!(model.next_save(), Some(T0 + VALUE_SAVE_INTERVAL));
    model.flush().unwrap();
    let (model, _) = load(&storage);
    assert_eq!(model.node(NODE).unwrap().watermark(), Some(9));
}

/// A storage with `NODE` and `OTHER` as bridges, everything written.
fn two_nodes() -> Arc<Counting> {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.set_label(NODE, Some(String::from("first"))).unwrap();
    model.add(OTHER, Some(String::from("second"))).unwrap();
    let mut prime = root(&[1]);
    prime.extend(light(1, true));
    model.subscription_event(T0, OTHER, report(prime));
    model.subscription_event(T0, OTHER, established());
    model.flush().unwrap();
    storage
}

fn assert_other_is_whole(model: &Model) {
    let other = model.node(OTHER).expect("the other node is known");
    assert_eq!(other.label(), Some("second"));
    assert_eq!(endpoints(model, OTHER), [0, 1]);
    assert_eq!(
        read(model, OTHER, path(1, ON_OFF, ON)),
        Some((Value::Bool(true), Freshness::LastKnown))
    );
}

#[test]
fn a_loaded_registry_serves_everything_as_last_known() {
    let storage = two_nodes();
    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    let nodes: Vec<NodeId> = model.nodes().map(|(node, _)| node).collect();
    assert_eq!(nodes, [NODE, OTHER]);
    let node = model.node(NODE).unwrap();
    assert_eq!(node.label(), Some("first"));
    assert_eq!(node.state(), NodeState::Subscribing);
    assert_eq!(node.freshness(), Freshness::LastKnown);
    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
    assert_eq!(node.attribute_count(), 15);
    assert!(
        node.attributes()
            .all(|view| view.freshness == Freshness::LastKnown)
    );
    let light = &node.structure().endpoints[&EndpointId::new(2)];
    assert_eq!(light.device_types[0].id.raw(), 0x0100);
    assert_eq!(light.clusters[&ON_OFF].revision, Some(6));
    assert_eq!(
        node.attribute(&path(2, ON_OFF, ON)).unwrap().data_version,
        Some(1)
    );
    assert_other_is_whole(&model);
}

#[test]
fn a_record_that_cannot_be_read_costs_its_own_node_only() {
    for kind in RecordKind::ALL {
        let good = two_nodes().inner.load(&kind.key(NODE)).unwrap().unwrap();
        let mut newer = good.clone();
        newer[0] = RECORD_VERSION + 1;
        // The byte after the version: a count, a flag or the first letter of a label.
        let mut changed = good.clone();
        changed[1] = 0xFF;
        let cases: [(Vec<u8>, RecordError); 4] = [
            (good[..good.len() / 2].to_vec(), RecordError::Damaged),
            (Vec::new(), RecordError::Damaged),
            (changed, RecordError::Damaged),
            (newer, RecordError::Newer(RECORD_VERSION + 1)),
        ];
        for (bytes, error) in cases {
            if kind == RecordKind::Label && error == RecordError::Damaged && bytes.len() > 1 {
                // Any text is a label: a label cut short is another label. The changed
                // one, which is no text, stays in.
                if core::str::from_utf8(&bytes[1..]).is_ok() {
                    continue;
                }
            }
            let storage = two_nodes();
            storage.inner.store(&kind.key(NODE), &bytes).unwrap();
            let (mut model, problems) = load(&storage);
            assert_eq!(
                problems,
                [RecordProblem {
                    node: NODE,
                    record: kind,
                    problem: Problem::Record(error),
                }],
                "{kind:?}"
            );
            assert_other_is_whole(&model);
            let node = model.node(NODE).expect("the node stays known by its id");
            match kind {
                RecordKind::Label => {
                    assert_eq!(node.label(), None);
                    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
                }
                RecordKind::Structure => {
                    assert_eq!(node.label(), Some("first"));
                    // What is left is the values; the structure is read again.
                    assert!(read(&model, NODE, path(1, ON_OFF, ON)).is_some());
                    assert_eq!(read(&model, NODE, path(0, DESCRIPTOR, PARTS_LIST)), None);
                }
                RecordKind::Values => {
                    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
                    assert_eq!(read(&model, NODE, path(1, ON_OFF, ON)), None);
                    assert_eq!(node.watermark(), None);
                }
                RecordKind::Exposure => {
                    // The node works with the defaults, and the record is left alone.
                    assert_eq!(node.label(), Some("first"));
                    assert_eq!(node.exposure(), &Exposure::with_topic("first".into()));
                    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
                    assert_eq!(storage.inner.load(&kind.key(NODE)).unwrap().unwrap(), bytes);
                }
            }
            // The node is read again when it answers, and the record is replaced.
            let mut prime = root(&[1, 2]);
            prime.extend(light(1, false));
            prime.extend(light(2, true));
            model.subscription_event(T0, NODE, report(prime));
            model.subscription_event(T0, NODE, established());
            model.set_label(NODE, Some(String::from("first"))).unwrap();
            model.flush().unwrap();
            if kind == RecordKind::Exposure {
                // Neither a report nor a flush replaces the settings: the operator does.
                assert_eq!(storage.inner.load(&kind.key(NODE)).unwrap().unwrap(), bytes);
                model
                    .set_exposure(NODE, &ExposureChange::default())
                    .unwrap();
            }
            let (model, problems) = load(&storage);
            assert!(problems.is_empty(), "{kind:?}");
            assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
            assert!(read(&model, NODE, path(2, ON_OFF, ON)).is_some());
        }
    }
}

#[test]
fn a_record_the_storage_cannot_load_is_a_problem_of_its_node() {
    /// Fails to load one key.
    struct Broken(Arc<Counting>, String);
    impl Storage for Broken {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            if key == self.1 {
                return Err(StorageError::Backend {
                    message: String::from("read error"),
                });
            }
            self.0.load(key)
        }
        fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
            self.0.store(key, value)
        }
        fn remove(&self, key: &str) -> Result<(), StorageError> {
            self.0.remove(key)
        }
    }
    let broken = Broken(two_nodes(), RecordKind::Values.key(NODE));
    let (model, problems) = Model::load(Arc::new(broken), T0).expect("the registry loads");
    assert!(matches!(
        problems.as_slice(),
        [RecordProblem {
            node: NODE,
            record: RecordKind::Values,
            problem: Problem::Storage(_),
        }]
    ));
    assert_eq!(endpoints(&model, NODE), [0, 1, 2]);
    assert_other_is_whole(&model);
}

#[test]
fn an_index_that_cannot_be_read_is_an_error_and_is_left_alone() {
    let storage = two_nodes();
    storage
        .inner
        .store(INDEX_KEY, &[RECORD_VERSION, 0, 0])
        .unwrap();
    let result = Model::load(Arc::clone(&storage) as Arc<dyn Storage>, T0);
    assert!(matches!(result, Err(Error::CorruptRecord { key }) if key == INDEX_KEY));
    assert_eq!(
        storage.inner.load(INDEX_KEY).unwrap(),
        Some(vec![RECORD_VERSION, 0, 0])
    );
}

#[test]
fn adding_writes_the_node_before_it_counts() {
    let storage = Arc::new(Counting::default());
    let (mut model, _) = load(&storage);
    model.add(NODE, Some(String::from("lamp"))).unwrap();
    assert_eq!(model.add(NODE, None), Err(Error::NodeAlreadyKnown(NODE)));
    assert_eq!(
        model.add(NodeId::new(0), None),
        Err(Error::InvalidNodeId(NodeId::new(0)))
    );
    let (loaded, _) = load(&storage);
    assert_eq!(loaded.node(NODE).unwrap().label(), Some("lamp"));

    storage.fail(true);
    assert!(matches!(model.add(OTHER, None), Err(Error::Storage(_))));
    assert!(
        model.node(OTHER).is_none(),
        "a node that was not written is not known"
    );
    assert!(matches!(
        model.set_label(NODE, Some(String::from("x"))),
        Err(Error::Storage(_))
    ));
    assert_eq!(model.node(NODE).unwrap().label(), Some("lamp"));
    storage.fail(false);
    model.set_label(NODE, None).unwrap();
    assert_eq!(load(&storage).0.node(NODE).unwrap().label(), None);
    assert_eq!(model.set_label(OTHER, None), Err(Error::UnknownNode(OTHER)));
}

#[test]
fn a_removed_node_leaves_no_record() {
    let storage = two_nodes();
    let (mut model, _) = load(&storage);
    model.begin_removal(NODE).unwrap();
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Removing);
    assert_eq!(model.begin_removal(NODE), Err(Error::UnknownNode(NODE)));
    assert_eq!(
        model.begin_removal(NodeId::new(99)),
        Err(Error::UnknownNode(NodeId::new(99)))
    );
    // Its subscription no longer counts.
    model.subscription_event(T0, NODE, established());
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Removing);
    events(&mut model);

    model.finish_removal(NODE, FabricRemoval::Removed);
    assert_eq!(
        events(&mut model),
        [RegistryEvent::Removed {
            node: NODE,
            fabric: FabricRemoval::Removed
        }]
    );
    assert!(model.node(NODE).is_none());
    let keys = storage.inner.keys();
    assert!(
        keys.iter().all(|key| !key.contains("0000000000000005")),
        "{keys:?}"
    );
    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert!(model.node(NODE).is_none());
    assert_other_is_whole(&model);
}

#[test]
fn a_node_whose_records_cannot_be_deleted_is_known_again_after_a_start() {
    let storage = two_nodes();
    let (mut model, _) = load(&storage);
    model.begin_removal(NODE).unwrap();
    events(&mut model);
    storage.fail(true);
    model.finish_removal(NODE, FabricRemoval::Removed);
    let events = events(&mut model);
    assert!(matches!(
        events[0],
        RegistryEvent::StorageFailed {
            node: Some(NODE),
            ..
        }
    ));
    assert!(matches!(
        events[1],
        RegistryEvent::Removed { node: NODE, .. }
    ));
    assert!(model.node(NODE).is_none());
    storage.fail(false);
    let (mut model, _) = load(&storage);
    assert!(model.node(NODE).is_some(), "it can be removed again");
    model.begin_removal(NODE).unwrap();
    model.finish_removal(NODE, FabricRemoval::Removed);
    assert!(load(&storage).0.node(NODE).is_none());
}

#[test]
fn capacity_and_reachability_are_told_apart() {
    let storage = Arc::new(Counting::default());
    let mut model = bridge(&storage);
    model.subscription_event(T0, NODE, lost());
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Subscribing);
    model.subscription_event(
        T0,
        NODE,
        SubscriptionEvent::AttemptFailed {
            attempt: 0,
            error: matter_rs_engine::Error::CapacityExceeded {
                what: "subscriptions",
            },
        },
    );
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::OverCapacity);
    model.subscription_event(
        T0,
        NODE,
        SubscriptionEvent::AttemptFailed {
            attempt: 1,
            error: matter_rs_engine::Error::NodeUnreachable(NODE),
        },
    );
    assert_eq!(model.node(NODE).unwrap().state(), NodeState::Unreachable);
    assert_eq!(model.node(NODE).unwrap().freshness(), Freshness::LastKnown);
}

fn any_scalar() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<u8>().prop_map(Value::U8),
        any::<i32>().prop_map(Value::I32),
        "[a-z]{0,6}".prop_map(Value::Utf8),
        proptest::collection::vec(0_u32..6, 0..5)
            .prop_map(|ids| Value::List(ids.into_iter().map(Value::U32).collect())),
    ]
}

/// A report over a small space of paths that includes the lists the structure is read from,
/// with values of any shape and statuses in between.
fn any_report() -> impl Strategy<Value = AttributeReport> {
    let attribute = prop_oneof![
        (0_u32..6).prop_map(AttributeId::new),
        Just(ATTRIBUTE_LIST),
        Just(CLUSTER_REVISION),
    ];
    let cluster = prop_oneof![Just(DESCRIPTOR), Just(ON_OFF), Just(BASIC)];
    (
        0_u16..5,
        cluster,
        attribute,
        proptest::option::weighted(0.9, any_scalar()),
        any::<u32>(),
    )
        .prop_map(
            |(endpoint, cluster, attribute, value, data_version)| AttributeReport {
                path: path(endpoint, cluster, attribute),
                outcome: match value {
                    Some(value) => AttributeOutcome::Value {
                        value,
                        data_version,
                    },
                    None => AttributeOutcome::Status(Status::UnsupportedAttribute.into()),
                },
            },
        )
}

#[derive(Debug, Clone)]
enum Step {
    Report(Vec<AttributeReport>),
    Established,
    Lost,
}

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => proptest::collection::vec(any_report(), 0..8).prop_map(Step::Report),
        1 => Just(Step::Established),
        1 => Just(Step::Lost),
    ]
}

/// The attributes of a node as plain data.
fn snapshot(model: &Model) -> Vec<(ConcreteAttributePath, Value, Option<u32>)> {
    model
        .node(NODE)
        .unwrap()
        .attributes()
        .map(|view| (view.path, view.value.clone(), view.data_version))
        .collect()
}

proptest! {
    /// Whatever a device reports in whatever order: nothing panics, and what the registry
    /// holds after a clean stop is what it holds after the next start, structure included,
    /// except for values the structure does not cover.
    #[test]
    fn any_reports_survive_a_stop_and_a_start(
        steps in proptest::collection::vec(any_step(), 0..24)
    ) {
        let storage = Arc::new(Counting::default());
        let (mut model, _) = load(&storage);
        model.add(NODE, None).unwrap();
        for step in steps {
            let event = match step {
                Step::Report(attributes) => report(attributes),
                Step::Established => established(),
                Step::Lost => lost(),
            };
            model.subscription_event(T0, NODE, event);
        }
        // A stop ends a priming like a loss does.
        model.engine_stopped(T0);
        model.flush().unwrap();
        let (loaded, problems) = load(&storage);
        prop_assert!(problems.is_empty());
        prop_assert_eq!(
            loaded.node(NODE).unwrap().structure(),
            model.node(NODE).unwrap().structure()
        );
        let before = snapshot(&model);
        let after = snapshot(&loaded);
        for entry in &after {
            prop_assert!(before.contains(entry), "{:?} appeared", entry);
        }
        let structure = loaded.node(NODE).unwrap().structure();
        for (at, _, _) in before.iter().filter(|entry| !after.contains(entry)) {
            let covered = structure
                .endpoints
                .get(&at.endpoint)
                .and_then(|endpoint| endpoint.clusters.get(&at.cluster))
                .is_some_and(|cluster| cluster.attributes.contains(&at.attribute));
            prop_assert!(!covered, "{:?} was lost although the structure has it", at);
        }
    }
}

fn topic(model: &Model, node: NodeId) -> String {
    model.node(node).unwrap().exposure().topic.clone()
}

#[test]
fn a_new_node_gets_the_default_exposure_with_its_topic_from_the_label() {
    let storage = Arc::new(Counting::default());
    let (mut model, _) = load(&storage);
    model.add(NODE, Some(String::from("Hall lamp"))).unwrap();
    assert_eq!(
        model.node(NODE).unwrap().exposure(),
        &Exposure {
            topic: String::from("hall_lamp"),
            mirrored: true,
            set_allowed: true,
            bridged: Bridged::NONE,
        }
    );
    assert_eq!(storage.stores(&RecordKind::Exposure.key(NODE)), 1);
    // Without a label the topic names the node; a label that is taken gets the id.
    model.add(OTHER, None).unwrap();
    assert_eq!(topic(&model, OTHER), "node-6");
    let third = NodeId::new(7);
    model.add(third, Some(String::from("hall lamp"))).unwrap();
    assert_eq!(topic(&model, third), "hall_lamp-7");
}

#[test]
fn a_node_starts_with_the_settings_it_was_commissioned_with() {
    let storage = Arc::new(Counting::default());
    let (mut model, _) = load(&storage);
    let given = ExposureChange {
        topic: Some(String::from("desk")),
        mirrored: Some(false),
        set_allowed: Some(false),
        bridged: Some(Bridged::All),
    };
    assert_eq!(model.check_exposure(None, &given), Ok(()));
    model
        .add_exposed(NODE, Some(String::from("Lamp")), &given)
        .unwrap();
    let expected = Exposure {
        topic: String::from("desk"),
        mirrored: false,
        set_allowed: false,
        bridged: Bridged::All,
    };
    assert_eq!(model.node(NODE).unwrap().exposure(), &expected);
    // A given topic that another node has is refused before anything starts ...
    assert_eq!(
        model.check_exposure(None, &given),
        Err(Error::TopicTaken { node: NODE })
    );
    assert_eq!(
        model.check_exposure(
            None,
            &ExposureChange {
                topic: Some(String::from("a/b")),
                ..ExposureChange::default()
            }
        ),
        Err(Error::InvalidTopic(TopicError::Separator))
    );
    // ... and one that was taken in the meantime is replaced by a derived one.
    model
        .add_exposed(OTHER, Some(String::from("Lamp")), &given)
        .unwrap();
    assert_eq!(topic(&model, OTHER), "lamp");
    assert_eq!(model.node(OTHER).unwrap().exposure().bridged, Bridged::All);
    // The settings are read back as they were written.
    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(model.node(NODE).unwrap().exposure(), &expected);
}

#[test]
fn the_exposure_is_changed_piece_by_piece_and_written_at_once() {
    let storage = Arc::new(Counting::default());
    let (mut model, _) = load(&storage);
    model.add(NODE, Some(String::from("Lamp"))).unwrap();
    model.add(OTHER, Some(String::from("Desk"))).unwrap();
    let before = model
        .set_exposure(
            NODE,
            &ExposureChange {
                bridged: Some(Bridged::endpoints([EndpointId::new(2), EndpointId::new(1)])),
                ..ExposureChange::default()
            },
        )
        .unwrap();
    assert_eq!(before, Exposure::with_topic(String::from("lamp")));
    assert_eq!(storage.stores(&RecordKind::Exposure.key(NODE)), 2);
    // The topic of another node is refused and nothing changes; the node's own is fine.
    let taken = ExposureChange {
        topic: Some(String::from("desk")),
        mirrored: Some(false),
        ..ExposureChange::default()
    };
    assert_eq!(
        model.set_exposure(NODE, &taken),
        Err(Error::TopicTaken { node: OTHER })
    );
    assert!(model.node(NODE).unwrap().exposure().mirrored);
    let own = ExposureChange {
        topic: Some(String::from("lamp")),
        set_allowed: Some(false),
        ..ExposureChange::default()
    };
    model.set_exposure(NODE, &own).unwrap();
    assert_eq!(
        model.set_exposure(NodeId::new(9), &own),
        Err(Error::UnknownNode(NodeId::new(9)))
    );
    // A write that fails leaves the settings as they were.
    storage.fail(true);
    assert!(matches!(
        model.set_exposure(
            NODE,
            &ExposureChange {
                topic: Some(String::from("new")),
                ..ExposureChange::default()
            }
        ),
        Err(Error::Storage(_))
    ));
    storage.fail(false);
    let (model, _) = load(&storage);
    let exposure = model.node(NODE).unwrap().exposure();
    assert_eq!(exposure.topic, "lamp");
    assert!(exposure.mirrored && !exposure.set_allowed);
    assert_eq!(
        exposure.bridged,
        Bridged::Endpoints(vec![EndpointId::new(1), EndpointId::new(2)])
    );
}

/// A node from before the settings existed: it has no record.
#[test]
fn a_node_without_a_record_gets_the_defaults_once_and_keeps_its_topic() {
    let storage = two_nodes();
    let key = RecordKind::Exposure.key(NODE);
    storage.inner.remove(&key).unwrap();
    storage
        .inner
        .remove(&RecordKind::Exposure.key(OTHER))
        .unwrap();
    let written = storage.stores(&key);

    let (mut model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(
        model.node(NODE).unwrap().exposure(),
        &Exposure::with_topic(String::from("first"))
    );
    assert_eq!(topic(&model, OTHER), "second");
    assert_eq!(storage.stores(&key), written + 1);

    // A new label does not change the topic, also not over a restart.
    model
        .set_label(NODE, Some(String::from("renamed")))
        .unwrap();
    assert_eq!(topic(&model, NODE), "first");
    let (mut model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(model.node(NODE).unwrap().label(), Some("renamed"));
    assert_eq!(topic(&model, NODE), "first");
    assert_eq!(storage.stores(&key), written + 1);

    // The operator changes it.
    model
        .set_exposure(
            NODE,
            &ExposureChange {
                topic: Some(String::from("renamed")),
                ..ExposureChange::default()
            },
        )
        .unwrap();
    let (model, _) = load(&storage);
    assert_eq!(topic(&model, NODE), "renamed");
}

#[test]
fn defaults_that_cannot_be_written_are_written_with_the_next_flush() {
    let storage = two_nodes();
    let key = RecordKind::Exposure.key(NODE);
    storage.inner.remove(&key).unwrap();
    storage.fail(true);
    let (mut model, problems) = load(&storage);
    assert!(problems.is_empty());
    assert_eq!(topic(&model, NODE), "first");
    assert!(matches!(
        model.poll_event(),
        Some(RegistryEvent::StorageFailed {
            node: Some(NODE),
            ..
        })
    ));
    assert_eq!(storage.inner.load(&key).unwrap(), None);
    storage.fail(false);
    model.flush().unwrap();
    assert!(storage.inner.load(&key).unwrap().is_some());
}

#[test]
fn two_stored_nodes_with_one_topic_are_told_apart() {
    let storage = two_nodes();
    let record = storage
        .inner
        .load(&RecordKind::Exposure.key(NODE))
        .unwrap()
        .unwrap();
    storage
        .inner
        .store(&RecordKind::Exposure.key(OTHER), &record)
        .unwrap();
    let (model, problems) = load(&storage);
    assert!(problems.is_empty());
    // The first node was added without a label and named by its id.
    assert_eq!(topic(&model, NODE), "node-5");
    assert_eq!(topic(&model, OTHER), "second");
}

#[test]
fn a_removed_node_leaves_no_settings_behind() {
    let storage = two_nodes();
    let (mut model, _) = load(&storage);
    model.begin_removal(NODE).unwrap();
    model.finish_removal(NODE, FabricRemoval::Removed);
    assert_eq!(
        storage.inner.load(&RecordKind::Exposure.key(NODE)).unwrap(),
        None
    );
    // Its topic is free again.
    model
        .set_exposure(
            OTHER,
            &ExposureChange {
                topic: Some(String::from("first")),
                ..ExposureChange::default()
            },
        )
        .unwrap();
}
