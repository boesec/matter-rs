//! The registry names the controller's fabric on its nodes, on the fake controller engine.
//! The bench is in `common`.
//!
//! The test installs a logger that keeps the warnings of each thread for itself: every test
//! polls its registry on its own thread.

mod common;

use std::cell::RefCell;
use std::sync::Once;
use std::time::Duration;

use matter_rs_controller::{NodeState, RegistryEvent};
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeDevice, FakeDeviceConfig, block_on,
};
use matter_rs_engine::{AttributeId, ClusterId, ControllerRunning, NodeId, Value, VendorId};

use common::{ATTRIBUTE_LIST, MAX_INTERVAL, Reg, SECOND, World, bridge, ids};

const OPERATIONAL_CREDENTIALS: ClusterId = ClusterId::new(0x003E);

thread_local! {
    static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct Warnings;

impl log::Log for Warnings {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            WARNINGS.with_borrow_mut(|lines| lines.push(record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

fn capture_warnings() {
    static LOGGER: Once = Once::new();
    LOGGER.call_once(|| {
        log::set_logger(&Warnings).expect("the test's logger is the only one");
        log::set_max_level(log::LevelFilter::Warn);
    });
}

fn label_warnings() -> Vec<String> {
    WARNINGS.with_borrow(|lines| {
        lines
            .iter()
            .filter(|line| line.contains("fabric label"))
            .cloned()
            .collect()
    })
}

/// A bridge that describes its Operational Credentials cluster.
fn device(discriminator: u16) -> FakeDeviceConfig {
    let mut config = bridge(discriminator, &[1]);
    config.endpoints[0].clusters.push(FakeCluster {
        id: OPERATIONAL_CREDENTIALS,
        attributes: vec![
            FakeAttribute::read_only(AttributeId::new(1), Value::List(Vec::new())),
            FakeAttribute::read_only(AttributeId::new(5), Value::U8(0)),
            FakeAttribute::read_only(ATTRIBUTE_LIST, ids(&[1, 5, 0xFFFB])),
        ],
        commands: Vec::new(),
        events: Vec::new(),
    });
    config
}

/// The label the device has for the controller's fabric.
fn on_device(controller: &dyn ControllerRunning, node: NodeId) -> String {
    block_on(controller.fabrics(node))
        .expect("the fabrics are read")
        .into_iter()
        .find(|fabric| fabric.ours)
        .and_then(|fabric| fabric.label)
        .expect("our fabric has a label")
}

fn named<'a>(world: &'a World, controller: &'a dyn ControllerRunning, label: &str) -> Reg<'a> {
    let mut registry = world.registry(controller);
    registry.set_fabric_label(String::from(label));
    registry
}

fn subscribed_again(events: &[RegistryEvent], node: NodeId) -> bool {
    events.contains(&RegistryEvent::StateChanged {
        node,
        state: NodeState::Subscribed,
    })
}

/// Commissions a device with `label` wanted and lets the registry do what it does.
fn commissioned<'a>(
    world: &'a World,
    controller: &'a dyn ControllerRunning,
    label: &str,
) -> (Reg<'a>, NodeId, FakeDevice) {
    let mut registry = named(world, controller, label);
    let (node, device) = world.commission(controller, &mut registry, device(0x100));
    world.drain(&mut registry);
    (registry, node, device)
}

#[test]
fn a_commissioned_node_gets_the_label_once() {
    let world = World::new();
    let controller = world.start();
    let (mut registry, node, device) = commissioned(&world, &*controller, "cellar");

    assert_eq!(on_device(&*controller, node), "cellar");
    assert_eq!(device.label_updates(), ["cellar"]);

    // Also over later subscriptions: the node reports the label, so nothing is sent.
    device.restart();
    let events = world.advance(&mut registry, 2 * MAX_INTERVAL);
    assert!(subscribed_again(&events, node), "{events:?}");
    assert_eq!(device.label_updates(), ["cellar"]);
}

#[test]
fn a_node_commissioned_before_gets_it_with_its_next_subscription_and_after_a_change() {
    let world = World::new();
    let controller = world.start();
    let (registry, node, device) = commissioned(&world, &*controller, "");
    assert_eq!(on_device(&*controller, node), "");
    assert_eq!(device.label_updates(), [] as [&str; 0], "switched off");
    drop(registry);

    for (label, sent) in [
        ("attic", vec!["attic"]),
        ("attic", vec!["attic"]),
        ("cellar", vec!["attic", "cellar"]),
        ("", vec!["attic", "cellar"]),
    ] {
        let controller = world.start();
        let mut registry = named(&world, &*controller, label);
        world.drain(&mut registry);
        assert_eq!(device.label_updates(), sent, "with {label:?}");
        if !label.is_empty() {
            assert_eq!(on_device(&*controller, node), label);
        } else {
            assert_eq!(on_device(&*controller, node), "cellar", "left alone");
        }
    }
}

#[test]
fn a_refused_label_is_logged_once_and_not_tried_again() {
    capture_warnings();
    let world = World::new();
    let controller = world.start();
    let mut registry = named(&world, &*controller, "taken");
    let (node, device) = world.commission(&*controller, &mut registry, device(0x100));
    device.add_fabric(VendorId::new(0x1349), 0xABCD, NodeId::new(9), "taken");
    world.drain(&mut registry);

    assert_eq!(device.label_updates(), ["taken"]);
    assert_eq!(on_device(&*controller, node), "");
    assert_eq!(registry.node(node).unwrap().state(), NodeState::Subscribed);

    for _ in 0..3 {
        device.restart();
        let events = world.advance(&mut registry, 2 * MAX_INTERVAL);
        assert!(subscribed_again(&events, node), "{events:?}");
    }
    assert_eq!(registry.node(node).unwrap().state(), NodeState::Subscribed);
    assert_eq!(device.label_updates(), ["taken"], "no retry loop");
    let warnings = label_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("another fabric"), "{warnings:?}");
    drop(registry);

    // The next start asks once more.
    let controller = world.start();
    let mut registry = named(&world, &*controller, "taken");
    world.drain(&mut registry);
    assert_eq!(device.label_updates(), ["taken", "taken"]);
}

#[test]
fn an_unreachable_node_gets_the_label_with_its_next_subscription() {
    capture_warnings();
    let world = World::new();
    let controller = world.start();
    let mut registry = named(&world, &*controller, "cellar");
    let (node, device) = world.commission(&*controller, &mut registry, device(0x100));
    // The subscription takes a second, and so does the change of the label: the device is
    // gone in between.
    device.set_response_delay(SECOND);
    world.advance(&mut registry, SECOND);
    assert_eq!(registry.node(node).unwrap().state(), NodeState::Subscribed);
    device.go_offline();
    world.advance(&mut registry, Duration::from_secs(2));
    assert_eq!(label_warnings().len(), 1, "{:?}", label_warnings());
    assert_eq!(device.label_updates(), [] as [&str; 0]);

    device.set_response_delay(Duration::ZERO);
    device.go_online();
    device.restart();
    world.advance(&mut registry, 2 * MAX_INTERVAL);
    assert_eq!(registry.node(node).unwrap().state(), NodeState::Subscribed);
    assert_eq!(on_device(&*controller, node), "cellar");
    assert_eq!(device.label_updates(), ["cellar"]);
    assert_eq!(label_warnings().len(), 1, "one warning");
}
