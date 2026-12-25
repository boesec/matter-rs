//! What the registry logs: node ids, paths and record names, never a value.
//!
//! The test installs a logger of its own that keeps every line, down to the finest level,
//! runs the registry through everything it logs about with values that would be recognised
//! in a line, and then looks for them. It is a test binary of its own because a process has
//! one logger.

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use matter_rs_controller::registry::VALUE_SAVE_INTERVAL;
use matter_rs_controller::registry::record::RecordKind;
use matter_rs_controller::{FabricRemoval, RegistryEvent};
use matter_rs_engine::testing::{FakeAttribute, FakeCluster, FakeEndpoint, LIVENESS_ALLOWANCE};
use matter_rs_engine::{
    AttributeId, ClusterId, ConcreteAttributePath, ConcreteEventPath, EndpointId, EventPriority,
    Status, Storage, Value,
};

use common::{
    ATTRIBUTE_LIST, BASIC, DESCRIPTOR, MAX_INTERVAL, NODE_LABEL, PRESSED, ROOT_PARTS, SWITCH,
    World, bridge, ids, light,
};

/// Keeps every log line.
struct Capture(Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "{} {} {}",
                record.level(),
                record.target(),
                record.args()
            ));
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture(Mutex::new(Vec::new()));

/// A cluster of the vendor's own whose attributes hold what must stay out of the log.
const PRIVATE: ClusterId = ClusterId::new(0xFFF1_FC01);
const TEXT: &str = "canary-text-93f1";
const CHANGED_TEXT: &str = "canary-changed-07c2";
const EVENT_TEXT: &str = "canary-event-55aa";
const NUMBER: u32 = 3_141_592_653;
const OCTETS: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];

fn private(attribute: u32) -> ConcreteAttributePath {
    ConcreteAttributePath::new(EndpointId::new(1), PRIVATE, AttributeId::new(attribute))
}

fn private_cluster() -> FakeCluster {
    FakeCluster {
        id: PRIVATE,
        attributes: vec![
            FakeAttribute::read_only(AttributeId::new(0), Value::Utf8(String::from(TEXT))),
            FakeAttribute::read_only(AttributeId::new(1), Value::U32(NUMBER)),
            FakeAttribute::read_only(AttributeId::new(2), Value::Octets(OCTETS.to_vec())),
            FakeAttribute::read_only(
                AttributeId::new(3),
                Value::Struct(vec![(
                    0,
                    Value::List(vec![Value::Utf8(String::from(TEXT))]),
                )]),
            ),
            FakeAttribute::read_only(ATTRIBUTE_LIST, ids(&[0, 1, 2, 3, 0xFFFB])),
        ],
        commands: Vec::new(),
        events: Vec::new(),
    }
}

#[test]
fn no_attribute_value_appears_in_a_log_line() {
    log::set_logger(&CAPTURE).expect("the test's logger is the only one");
    log::set_max_level(log::LevelFilter::Trace);

    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let mut config = bridge(0x100, &[1, 2]);
    config.endpoints[1].clusters.push(private_cluster());
    let servers = ConcreteAttributePath::new(EndpointId::new(1), DESCRIPTOR, common::SERVER_LIST);
    let (node, device) = world.commission(&*controller, &mut registry, config);
    let (other, attic) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    device
        .set_attribute(
            servers,
            ids(&[
                DESCRIPTOR.raw(),
                common::ON_OFF.raw(),
                SWITCH.raw(),
                PRIVATE.raw(),
            ]),
        )
        .unwrap();
    world.drain(&mut registry);
    assert_eq!(
        registry
            .node(node)
            .unwrap()
            .attribute(&private(0))
            .map(|view| view.value.clone()),
        Some(Value::Utf8(String::from(TEXT))),
        "the registry holds the values the log must not show"
    );

    // Values change, an event arrives, a value turns into a status.
    device
        .set_attribute(private(0), Value::Utf8(String::from(CHANGED_TEXT)))
        .unwrap();
    device
        .set_attribute(
            ConcreteAttributePath::new(EndpointId::new(0), BASIC, NODE_LABEL),
            Value::Utf8(String::from(CHANGED_TEXT)),
        )
        .unwrap();
    device
        .emit_event(
            ConcreteEventPath {
                endpoint: EndpointId::new(1),
                cluster: SWITCH,
                event: PRESSED,
            },
            EventPriority::Info,
            Value::Utf8(String::from(EVENT_TEXT)),
        )
        .unwrap();
    world.drain(&mut registry);

    // The structure changes: an endpoint with private values comes, is read, and goes.
    let mut added = light(3, true);
    added.clusters.push(private_cluster());
    device.add_endpoint(FakeEndpoint {
        id: EndpointId::new(3),
        clusters: added.clusters,
    });
    device.set_attribute(ROOT_PARTS, ids(&[1, 2, 3])).unwrap();
    world.drain(&mut registry);
    device.remove_endpoint(EndpointId::new(3));
    device.set_attribute(ROOT_PARTS, ids(&[1, 2])).unwrap();
    world.drain(&mut registry);

    // The node is lost and primed again.
    device.go_offline();
    world.advance(&mut registry, MAX_INTERVAL + LIVENESS_ALLOWANCE);
    device.go_online();
    world.drain(&mut registry);

    // Values are written, and once the storage fails.
    world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    device
        .set_attribute(private(1), Value::U32(NUMBER - 1))
        .unwrap();
    world.storage.failing.store(true, Ordering::SeqCst);
    let events = world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RegistryEvent::StorageFailed { .. }))
    );
    world.storage.failing.store(false, Ordering::SeqCst);
    registry.flush().unwrap();
    drop(registry);

    // A restart with a record that cannot be read.
    let key = RecordKind::Values.key(node);
    let mut record = world.storage.inner.load(&key).unwrap().unwrap();
    record.truncate(record.len() - 2);
    world.storage.inner.store(&key, &record).unwrap();
    let controller = world.start();
    let mut registry = world.load(&*controller).expect("the registry loads");
    assert_eq!(registry.load_problems().len(), 1);
    world.drain(&mut registry);

    // Both nodes are removed, one of them refusing.
    attic.refuse_decommission(Some(Status::Busy.into()));
    registry.remove(node).unwrap();
    registry.remove(other).unwrap();
    let events = world.advance(&mut registry, Duration::from_secs(1));
    assert!(events.iter().any(|event| matches!(
        event,
        RegistryEvent::Removed {
            fabric: FabricRemoval::MayRemain { .. },
            ..
        }
    )));

    let lines = CAPTURE.0.lock().unwrap_or_else(PoisonError::into_inner);
    // The log did say what happened, with ids and paths.
    let said = |needle: &str| lines.iter().any(|line| line.contains(needle));
    for needle in [
        "node 0x0000000000000001 added",
        "structure changed",
        "is subscribed",
        "is unreachable",
        "cannot be read",
        "could not write",
        "our fabric may remain",
        "it dropped our fabric",
    ] {
        assert!(
            said(needle),
            "no line says {needle:?}:\n{}",
            lines.join("\n")
        );
    }
    // And it shows no value: not as text, not as a number, not as bytes in any notation.
    for needle in [
        "canary",
        "3141592653",
        "3141592652",
        "3_141_592_653",
        "bb40e64d",
        "BB40E64D",
        "202, 254",
        "cafe",
        "CAFE",
        "ca, fe",
        "Utf8(",
        "Octets(",
        "Bool(",
        "Struct(",
        "List(",
    ] {
        let leaked: Vec<&String> = lines.iter().filter(|line| line.contains(needle)).collect();
        assert!(leaked.is_empty(), "{needle:?} is in the log: {leaked:?}");
    }
}
