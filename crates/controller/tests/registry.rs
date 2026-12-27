//! The registry on the fake controller engine: restarts, unreachable nodes, collected
//! writes, structure changes, removal and the engine's subscription limit. The bench is in
//! `common`.

mod common;

use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_controller::registry::VALUE_SAVE_INTERVAL;
use matter_rs_controller::registry::record::{INDEX_KEY, RecordKind};
use matter_rs_controller::subscription::MAX_INTERVAL_CEILING;
use matter_rs_controller::{
    Error, FabricRemoval, Freshness, NODE_ID_KEY, NodeState, Registry, RegistryConfig,
    RegistryEvent,
};
use matter_rs_engine::testing::{FakeControllerEngine, FakeDevice, LIVENESS_ALLOWANCE, block_on};
use matter_rs_engine::{
    AttestationPolicy, AttributePath, AttributeReport, AttributeWrite, BluetoothState, BoxFuture,
    CommandPath, Commissionable, CommissionableFilter, CommissionedNode, CommissioningOptions,
    ConcreteAttributePath, ConcreteEventPath, ControllerCapabilities, ControllerEvent,
    ControllerFabricInfo, ControllerRunning, EndpointId, EventOutcome, EventPriority, FabricIndex,
    InvokeResult, NodeFabric, NodeId, OpenedWindow, PairingTarget, SearchOver, Status, StopReason,
    Storage, SubscribeRequest, SubscriptionId, Value, WriteResult,
};

type EngineError = matter_rs_engine::Error;

use common::{
    BASIC, MAX_INTERVAL, NODE_LABEL, ON_OFF, PRESSED, ROOT_PARTS, Reg, SECOND, SWITCH, World,
    bridge, ids, light, on_off,
};

fn state(registry: &Reg<'_>, node: NodeId) -> NodeState {
    registry.node(node).expect("the node is known").state()
}

fn read(
    registry: &Reg<'_>,
    node: NodeId,
    path: ConcreteAttributePath,
) -> Option<(Value, Freshness)> {
    registry
        .node(node)?
        .attribute(&path)
        .map(|view| (view.value.clone(), view.freshness))
}

fn endpoints(registry: &Reg<'_>, node: NodeId) -> Vec<u16> {
    let node = registry.node(node).expect("the node is known");
    node.structure()
        .endpoints
        .keys()
        .map(|id| id.raw())
        .collect()
}

fn states(events: &[RegistryEvent], node: NodeId) -> Vec<NodeState> {
    events
        .iter()
        .filter_map(|event| match event {
            RegistryEvent::StateChanged { node: of, state } if *of == node => Some(*state),
            _ => None,
        })
        .collect()
}

/// A world with two bridges in the registry, both established, and everything written as
/// by a clean stop.
fn two_bridges(world: &World) -> (NodeId, FakeDevice, NodeId, FakeDevice) {
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (first, hall) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    let (second, attic) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    registry
        .set_label(first, Some(String::from("hall")))
        .unwrap();
    hall.set_attribute(on_off(2), Value::Bool(true)).unwrap();
    let events = world.drain(&mut registry);
    assert_eq!(states(&events, first), [NodeState::Subscribed]);
    assert_eq!(states(&events, second), [NodeState::Subscribed]);
    registry.flush().expect("the registry is written");
    (first, hall, second, attic)
}

#[test]
fn a_new_node_is_subscribed_and_its_values_are_current() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    assert_eq!(registry.nodes().count(), 0);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    assert_eq!(node, NodeId::new(1));
    assert_eq!(state(&registry, node), NodeState::Subscribing);
    assert!(registry.node(node).unwrap().structure().is_empty());

    let events = world.drain(&mut registry);
    assert!(
        events.iter().any(|event| matches!(
            event,
            RegistryEvent::Engine(ControllerEvent::CommissioningStep { .. })
        )),
        "what is not about the registry's subscriptions is passed on"
    );
    assert_eq!(state(&registry, node), NodeState::Subscribed);
    assert_eq!(endpoints(&registry, node), [0, 1, 2]);
    assert_eq!(
        read(&registry, node, on_off(1)),
        Some((Value::Bool(false), Freshness::Current))
    );
    assert_eq!(device.subscription_count(), 1, "one subscription per node");

    device.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    assert_eq!(
        world.drain(&mut registry),
        [RegistryEvent::ValuesChanged {
            node,
            paths: vec![on_off(1)]
        }]
    );
    assert_eq!(
        read(&registry, node, on_off(1)),
        Some((Value::Bool(true), Freshness::Current))
    );
    assert_eq!(registry.add(node, None), Err(Error::NodeAlreadyKnown(node)));
}

#[test]
fn after_a_restart_everything_is_served_as_last_known_before_any_device_answers() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    // No device answers during and after the restart.
    hall.go_offline();
    attic.go_offline();

    let controller = world.start();
    let registry = world.registry(&*controller);
    // Nothing was polled: this is what the storage alone gives.
    let nodes: Vec<NodeId> = registry.nodes().map(|node| node.id()).collect();
    assert_eq!(nodes, [first, second]);
    let node = registry.node(first).unwrap();
    assert_eq!(node.label(), Some("hall"));
    assert_eq!(node.state(), NodeState::Subscribing);
    assert_eq!(node.freshness(), Freshness::LastKnown);
    assert_eq!(endpoints(&registry, first), [0, 1, 2]);
    assert_eq!(endpoints(&registry, second), [0, 1]);
    let light = &node.structure().endpoints[&EndpointId::new(2)];
    assert_eq!(light.device_types[0].id.raw(), 0x0100);
    assert!(light.clusters.contains_key(&ON_OFF));
    assert_eq!(
        read(&registry, first, on_off(2)),
        Some((Value::Bool(true), Freshness::LastKnown))
    );
    assert_eq!(
        read(
            &registry,
            first,
            ConcreteAttributePath::new(EndpointId::new(0), BASIC, NODE_LABEL)
        ),
        Some((Value::Utf8(String::from("hall")), Freshness::LastKnown))
    );
    assert_eq!(
        read(&registry, second, on_off(1)),
        Some((Value::Bool(false), Freshness::LastKnown))
    );
    for node in registry.nodes() {
        assert!(node.attribute_count() > 0);
        assert!(
            node.attributes()
                .all(|view| view.freshness == Freshness::LastKnown),
            "nothing is current before a device answered"
        );
    }
}

#[test]
fn after_a_restart_every_node_is_subscribed_again_and_turns_current() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    // Changed while the controller was down.
    let controller = world.start();
    hall.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    let mut registry = world.registry(&*controller);
    assert_eq!(
        read(&registry, first, on_off(1)),
        Some((Value::Bool(false), Freshness::LastKnown))
    );

    // Nobody asks for anything: the registry subscribes by itself.
    let events = world.drain(&mut registry);
    assert_eq!(states(&events, first), [NodeState::Subscribed]);
    assert_eq!(states(&events, second), [NodeState::Subscribed]);
    assert!(events.contains(&RegistryEvent::ValuesChanged {
        node: first,
        paths: vec![on_off(1)]
    }));
    assert_eq!(
        read(&registry, first, on_off(1)),
        Some((Value::Bool(true), Freshness::Current))
    );
    assert_eq!(
        read(&registry, second, on_off(1)),
        Some((Value::Bool(false), Freshness::Current))
    );
    for node in registry.nodes() {
        assert!(
            node.attributes()
                .all(|view| view.freshness == Freshness::Current)
        );
    }
    assert_eq!(
        (hall.subscription_count(), attic.subscription_count()),
        (1, 1)
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RegistryEvent::StructureChanged { .. })),
        "the structure is the stored one"
    );
}

#[test]
fn an_unreachable_node_delays_neither_loading_nor_the_others() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (third, cellar) = world.commission(&*controller, &mut registry, bridge(0x300, &[1]));
    world.drain(&mut registry);
    registry.flush().unwrap();
    drop(registry);

    // One device is gone, one takes half a minute to answer.
    hall.go_offline();
    cellar.set_response_delay(Duration::from_secs(30));
    let controller = world.start();
    let started = world.now();
    let mut registry = world.registry(&*controller);
    assert_eq!(registry.nodes().count(), 3, "loading waits for no device");
    let events = world.drain(&mut registry);

    // Without a moment passing: the reachable node is current, the others are not.
    assert_eq!(world.now(), started);
    assert_eq!(states(&events, second), [NodeState::Subscribed]);
    assert_eq!(states(&events, first), [NodeState::Unreachable]);
    assert_eq!(state(&registry, third), NodeState::Subscribing);
    assert_eq!(
        read(&registry, second, on_off(1)),
        Some((Value::Bool(false), Freshness::Current))
    );
    assert_eq!(
        read(&registry, first, on_off(2)),
        Some((Value::Bool(true), Freshness::LastKnown))
    );
    // The reachable node goes on reporting while the others are still out.
    attic.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    assert_eq!(
        world.drain(&mut registry),
        [RegistryEvent::ValuesChanged {
            node: second,
            paths: vec![on_off(1)]
        }]
    );

    let events = world.advance(&mut registry, Duration::from_secs(30));
    assert_eq!(states(&events, third), [NodeState::Subscribed]);
    assert_eq!(state(&registry, first), NodeState::Unreachable);
    // The device that was gone comes back and is subscribed without anyone asking.
    hall.go_online();
    let events = world.drain(&mut registry);
    assert_eq!(states(&events, first), [NodeState::Subscribed]);
    assert_eq!(
        read(&registry, first, on_off(2)),
        Some((Value::Bool(true), Freshness::Current))
    );
}

#[test]
fn a_lost_node_turns_last_known_as_a_whole_and_current_again() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    world.drain(&mut registry);
    let handle = registry.subscription(node);
    assert!(handle.is_some());

    device.go_offline();
    let events = world.advance(&mut registry, MAX_INTERVAL + LIVENESS_ALLOWANCE);
    assert_eq!(
        states(&events, node),
        [NodeState::Subscribing, NodeState::Unreachable]
    );
    assert_eq!(registry.subscription(node), handle);
    let view = registry.node(node).unwrap();
    assert_eq!(view.freshness(), Freshness::LastKnown);
    assert!(view.attribute_count() > 0);
    assert!(
        view.attributes()
            .all(|view| view.freshness == Freshness::LastKnown)
    );

    // While it was away the device lost an endpoint and changed a value.
    device.remove_endpoint(EndpointId::new(2));
    device.set_attribute(ROOT_PARTS, ids(&[1])).unwrap();
    device.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    device.go_online();
    let events = world.drain(&mut registry);
    assert_eq!(states(&events, node), [NodeState::Subscribed]);
    // The subscription is the same one for the manager, across the loss.
    assert_eq!(registry.subscription(node), handle);
    assert!(events.contains(&RegistryEvent::StructureChanged {
        node,
        added: Vec::new(),
        removed: vec![EndpointId::new(2)],
        changed: vec![EndpointId::new(0)],
    }));
    assert_eq!(endpoints(&registry, node), [0, 1]);
    assert_eq!(read(&registry, node, on_off(2)), None);
    assert_eq!(
        read(&registry, node, on_off(1)),
        Some((Value::Bool(true), Freshness::Current))
    );
}

#[test]
fn a_value_change_does_not_write_by_itself() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1]));
    let (quiet, _still) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    world.drain(&mut registry);
    let key = RecordKind::Values.key(node);
    let quiet_key = RecordKind::Values.key(quiet);
    // The first values of both nodes are written one interval after they arrived.
    world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    assert_eq!(
        (world.storage.stores(&key), world.storage.stores(&quiet_key)),
        (1, 1)
    );

    // A change every second for twenty minutes.
    device
        .schedule_reports(
            on_off(1),
            SECOND,
            vec![Value::Bool(true), Value::Bool(false)],
        )
        .unwrap();
    let mut written = Vec::new();
    for _ in 0..(20 * 60) {
        let before = world.storage.stores(&key);
        world.advance(&mut registry, SECOND);
        if world.storage.stores(&key) != before {
            assert_eq!(world.storage.stores(&key), before + 1);
            written.push(world.now());
        }
    }
    assert_eq!(
        written.len(),
        3,
        "at most one write in five minutes: {written:?}"
    );
    for pair in written.windows(2) {
        assert!(pair[1] - pair[0] >= VALUE_SAVE_INTERVAL, "{written:?}");
    }
    assert_eq!(
        world.storage.stores(&quiet_key),
        1,
        "a node whose values did not change is not written"
    );
    assert_eq!(
        world.storage.stores(&RecordKind::Structure.key(node)),
        1,
        "the structure did not change"
    );

    // Nothing changes any more: nothing is written, however long it takes.
    device.clear_schedules();
    world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    let settled = world.storage.stores(&key);
    world.advance(&mut registry, 4 * VALUE_SAVE_INTERVAL);
    registry.flush().unwrap();
    assert_eq!(world.storage.stores(&key), settled);
    assert_eq!(world.storage.stores(&quiet_key), 1);

    // One change and a clean stop: one write, at the stop.
    device.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    world.advance(&mut registry, Duration::from_secs(10));
    assert_eq!(world.storage.stores(&key), settled);
    registry.flush().unwrap();
    registry.flush().unwrap();
    assert_eq!(world.storage.stores(&key), settled + 1);
    assert_eq!(world.storage.stores(&quiet_key), 1);
    assert_eq!(
        world.storage.stores(INDEX_KEY),
        2,
        "one write per added node"
    );
}

#[test]
fn the_engines_stop_writes_what_is_unsaved() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1]));
    world.drain(&mut registry);
    device.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    world.drain(&mut registry);
    assert_eq!(world.storage.stores(&RecordKind::Values.key(node)), 0);

    block_on(controller.stop()).expect("the controller stops");
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(Ok(event)) = registry.poll_next(&mut context) else {
        panic!("the stop is handed on");
    };
    assert_eq!(
        event,
        RegistryEvent::Engine(ControllerEvent::Stopped(StopReason::Requested))
    );
    assert_eq!(world.storage.stores(&RecordKind::Values.key(node)), 1);
    assert_eq!(state(&registry, node), NodeState::Stopped);
    assert_eq!(
        read(&registry, node, on_off(1)),
        Some((Value::Bool(true), Freshness::LastKnown))
    );
    assert!(matches!(
        registry.poll_next(&mut context),
        Poll::Ready(Err(Error::Engine(matter_rs_engine::Error::NotRunning)))
    ));
}

#[test]
fn a_structure_change_is_stored_at_once_and_reported_with_its_endpoints() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    world.drain(&mut registry);
    let structure_key = RecordKind::Structure.key(node);
    let values_key = RecordKind::Values.key(node);
    assert_eq!(world.storage.stores(&structure_key), 1);

    // The bridge gets a device: it reports the list that names the new endpoint, and the
    // registry asks for what is on it.
    device.add_endpoint(light(3, true));
    device.set_attribute(ROOT_PARTS, ids(&[1, 2, 3])).unwrap();
    let events = world.drain(&mut registry);
    assert_eq!(
        events,
        [
            RegistryEvent::StructureChanged {
                node,
                added: vec![EndpointId::new(3)],
                removed: Vec::new(),
                changed: vec![EndpointId::new(0)],
            },
            RegistryEvent::ValuesChanged {
                node,
                paths: vec![ROOT_PARTS]
            },
            RegistryEvent::StructureChanged {
                node,
                added: Vec::new(),
                removed: Vec::new(),
                changed: vec![EndpointId::new(3)],
            },
            RegistryEvent::ValuesChanged {
                node,
                paths: registry
                    .node(node)
                    .unwrap()
                    .attributes()
                    .map(|view| view.path)
                    .filter(|path| path.endpoint == EndpointId::new(3))
                    .collect(),
            },
        ]
    );
    assert_eq!(endpoints(&registry, node), [0, 1, 2, 3]);
    assert_eq!(
        read(&registry, node, on_off(3)),
        Some((Value::Bool(true), Freshness::Current))
    );
    let structure = registry.node(node).unwrap().structure();
    assert!(
        structure.endpoints[&EndpointId::new(3)]
            .clusters
            .contains_key(&ON_OFF)
    );
    assert_eq!(
        world.storage.stores(&structure_key),
        3,
        "written at once, both times"
    );
    assert_eq!(world.storage.stores(&values_key), 0);
    // The new endpoint reports like the others.
    device.set_attribute(on_off(3), Value::Bool(false)).unwrap();
    assert_eq!(
        world.drain(&mut registry),
        [RegistryEvent::ValuesChanged {
            node,
            paths: vec![on_off(3)]
        }]
    );
    registry.flush().unwrap();

    // The bridge loses a device: its values go with it, at once.
    device.remove_endpoint(EndpointId::new(1));
    device.set_attribute(ROOT_PARTS, ids(&[2, 3])).unwrap();
    let events = world.drain(&mut registry);
    assert_eq!(
        events[0],
        RegistryEvent::StructureChanged {
            node,
            added: Vec::new(),
            removed: vec![EndpointId::new(1)],
            changed: vec![EndpointId::new(0)],
        }
    );
    assert_eq!(endpoints(&registry, node), [0, 2, 3]);
    assert_eq!(read(&registry, node, on_off(1)), None);
    assert_eq!(world.storage.stores(&structure_key), 4);
    assert_eq!(
        world.storage.stores(&values_key),
        1,
        "only the flush before"
    );

    // Killed without a stop, started with the device away: the stored values still held
    // endpoint 1, the stored structure does not, and the structure wins.
    drop(registry);
    device.go_offline();
    let controller = world.start();
    let registry = world.registry(&*controller);
    assert_eq!(endpoints(&registry, node), [0, 2, 3]);
    assert_eq!(read(&registry, node, on_off(1)), None);
    assert_eq!(
        read(&registry, node, on_off(3)),
        Some((Value::Bool(false), Freshness::LastKnown))
    );
    assert!(
        registry
            .node(node)
            .unwrap()
            .attributes()
            .all(|view| view.path.endpoint != EndpointId::new(1))
    );
}

fn removed(events: &[RegistryEvent]) -> Vec<(NodeId, FabricRemoval)> {
    events
        .iter()
        .filter_map(|event| match event {
            RegistryEvent::Removed { node, fabric } => Some((*node, fabric.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn removing_a_reachable_node_removes_our_fabric_and_every_record() {
    let world = World::new();
    let (first, hall, second, _attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);
    assert_eq!(world.storage.keys_of(first).len(), 4);

    registry.remove(first).expect("the removal starts");
    assert_eq!(state(&registry, first), NodeState::Removing);
    assert_eq!(registry.remove(first), Err(Error::UnknownNode(first)));
    let events = world.drain(&mut registry);
    assert_eq!(removed(&events), [(first, FabricRemoval::Removed)]);
    assert!(hall.node_ids().is_empty(), "the device dropped our fabric");
    assert!(registry.node(first).is_none());
    assert_eq!(world.storage.keys_of(first), [] as [String; 0]);
    assert_eq!(hall.subscription_count(), 0);
    assert_eq!(state(&registry, second), NodeState::Subscribed);

    // Its id is not given out again, now or after a restart.
    assert_eq!(registry.allocate_node_id(), Ok(NodeId::new(3)));
    drop(registry);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let nodes: Vec<NodeId> = registry.nodes().map(|node| node.id()).collect();
    assert_eq!(nodes, [second]);
    assert_eq!(registry.allocate_node_id(), Ok(NodeId::new(4)));
    assert_eq!(
        registry.remove(first),
        Err(Error::UnknownNode(first)),
        "a removed node is not known"
    );
}

#[test]
fn removing_an_unreachable_or_refusing_node_forgets_it_and_says_the_fabric_may_remain() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);

    // One device is off the network, the other refuses.
    hall.go_offline();
    attic.refuse_decommission(Some(Status::Busy.into()));
    registry.remove(first).unwrap();
    registry.remove(second).unwrap();
    let events = world.drain(&mut registry);
    assert_eq!(
        removed(&events),
        [
            (
                first,
                FabricRemoval::MayRemain {
                    reason: matter_rs_engine::Error::NodeUnreachable(first)
                }
            ),
            (
                second,
                FabricRemoval::MayRemain {
                    reason: matter_rs_engine::Error::InteractionRefused {
                        node: second,
                        status: Status::Busy.into()
                    }
                }
            ),
        ]
    );
    assert_eq!(hall.node_ids(), [first], "the fabric stays on the device");
    assert_eq!(attic.node_ids(), [second]);
    assert_eq!(registry.nodes().count(), 0);
    assert_eq!(world.storage.keys_of(first), [] as [String; 0]);
    assert_eq!(world.storage.keys_of(second), [] as [String; 0]);
    assert_eq!(
        attic.subscription_count(),
        0,
        "the engine holds nothing for a forgotten node"
    );
    assert_eq!(registry.allocate_node_id(), Ok(NodeId::new(3)));
    assert!(world.storage.inner.load(NODE_ID_KEY).unwrap().is_some());

    // Nothing of them comes back, and nothing is subscribed again.
    hall.go_online();
    let events = world.advance(&mut registry, Duration::from_secs(600));
    assert_eq!(
        events,
        [RegistryEvent::Engine(ControllerEvent::NodeAnnounced {
            node: first
        })],
        "the device still announces itself on our fabric; the registry does not know it"
    );
    drop(registry);
    let controller = world.start();
    let registry = world.registry(&*controller);
    assert_eq!(registry.nodes().count(), 0);
}

#[test]
fn a_removal_that_takes_time_delays_no_other_node() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);

    hall.set_response_delay(Duration::from_secs(20));
    registry.remove(first).unwrap();
    attic.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    let events = world.drain(&mut registry);
    assert!(removed(&events).is_empty());
    assert!(events.contains(&RegistryEvent::ValuesChanged {
        node: second,
        paths: vec![on_off(1)]
    }));
    assert_eq!(state(&registry, first), NodeState::Removing);
    let events = world.advance(&mut registry, Duration::from_secs(20));
    assert_eq!(removed(&events), [(first, FabricRemoval::Removed)]);
}

/// Everything the registry hands out until its stream ends with the engine's.
fn until_the_end(registry: &mut Reg<'_>) -> Vec<RegistryEvent> {
    let mut events = Vec::new();
    let mut context = Context::from_waker(Waker::noop());
    loop {
        match registry.poll_next(&mut context) {
            Poll::Ready(Ok(event)) => events.push(event),
            Poll::Ready(Err(error)) => {
                assert_eq!(error, Error::Engine(matter_rs_engine::Error::NotRunning));
                return events;
            }
            Poll::Pending => panic!("the stream of a stopped engine ends"),
        }
    }
}

#[test]
fn a_stop_during_a_removal_ends_it_and_leaves_no_record() {
    let world = World::new();
    let (first, hall, second, _attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);

    // The device takes longer to answer than the controller runs.
    hall.set_response_delay(Duration::from_secs(3600));
    registry.remove(first).expect("the removal starts");
    let events = world.drain(&mut registry);
    assert!(removed(&events).is_empty());
    assert_eq!(state(&registry, first), NodeState::Removing);
    assert_eq!(world.storage.keys_of(first).len(), 4);

    block_on(controller.stop()).expect("the controller stops");
    let events = until_the_end(&mut registry);
    // The node is gone as it was asked, and the consumer hears of it before the stop.
    let not_told = FabricRemoval::MayRemain {
        reason: matter_rs_engine::Error::NotRunning,
    };
    assert_eq!(removed(&events), [(first, not_told.clone())]);
    let position = |wanted: &RegistryEvent| events.iter().position(|event| event == wanted);
    let gone = position(&RegistryEvent::Removed {
        node: first,
        fabric: not_told,
    });
    let stop = position(&RegistryEvent::Engine(ControllerEvent::Stopped(
        StopReason::Requested,
    )));
    assert!(gone.is_some() && gone < stop, "{events:?}");
    assert_eq!(stop, Some(events.len() - 1), "the stop is the last event");
    assert!(registry.node(first).is_none());
    assert_eq!(world.storage.keys_of(first), [] as [String; 0]);
    assert_eq!(state(&registry, second), NodeState::Stopped);

    // A registry loaded afterwards does not list it, and its id stays used.
    drop(registry);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let nodes: Vec<NodeId> = registry.nodes().map(|node| node.id()).collect();
    assert_eq!(nodes, [second]);
    assert_eq!(registry.remove(first), Err(Error::UnknownNode(first)));
    assert_eq!(registry.allocate_node_id(), Ok(NodeId::new(3)));
}

/// An engine that never gets to forgetting a node: everything else is the wrapped engine's.
struct NeverForgets<'a>(&'a dyn ControllerRunning);

impl ControllerRunning for NeverForgets<'_> {
    fn fabric(&self) -> BoxFuture<'_, Result<ControllerFabricInfo, EngineError>> {
        self.0.fabric()
    }

    fn discover_over(
        &self,
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, EngineError>> {
        self.0.discover_over(filter, window, search)
    }

    fn bluetooth(&self) -> BoxFuture<'_, Result<BluetoothState, EngineError>> {
        self.0.bluetooth()
    }

    fn commission_with(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        options: CommissioningOptions,
    ) -> BoxFuture<'_, Result<CommissionedNode, EngineError>> {
        self.0.commission_with(target, node, policy, options)
    }

    fn cancel_commissioning(&self, node: NodeId) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.cancel_commissioning(node)
    }

    fn decommission(&self, node: NodeId) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.decommission(node)
    }

    fn forget(&self, _node: NodeId) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(std::future::pending())
    }

    fn open_commissioning_window(
        &self,
        node: NodeId,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenedWindow, EngineError>> {
        self.0.open_commissioning_window(node, timeout)
    }

    fn close_commissioning_window(&self, node: NodeId) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.close_commissioning_window(node)
    }

    fn fabrics(&self, node: NodeId) -> BoxFuture<'_, Result<Vec<NodeFabric>, EngineError>> {
        self.0.fabrics(node)
    }

    fn update_fabric_label(
        &self,
        node: NodeId,
        label: String,
    ) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.update_fabric_label(node, label)
    }

    fn remove_fabric(
        &self,
        node: NodeId,
        fabric: FabricIndex,
    ) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.remove_fabric(node, fabric)
    }

    fn read(
        &self,
        node: NodeId,
        attributes: Vec<AttributePath>,
    ) -> BoxFuture<'_, Result<Vec<AttributeReport>, EngineError>> {
        self.0.read(node, attributes)
    }

    fn write(
        &self,
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<Vec<WriteResult>, EngineError>> {
        self.0.write(node, writes, timed)
    }

    fn invoke(
        &self,
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<InvokeResult, EngineError>> {
        self.0.invoke(node, command, fields, timed)
    }

    fn subscribe(
        &self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> BoxFuture<'_, Result<SubscriptionId, EngineError>> {
        self.0.subscribe(node, request)
    }

    fn unsubscribe(&self, subscription: SubscriptionId) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.unsubscribe(subscription)
    }

    fn capabilities(&self) -> ControllerCapabilities {
        self.0.capabilities()
    }

    fn next_event(&self) -> BoxFuture<'_, Result<ControllerEvent, EngineError>> {
        self.0.next_event()
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), EngineError>> {
        self.0.stop()
    }
}

#[test]
fn a_removal_whose_device_had_answered_when_the_engine_stopped_is_reported_as_it_ended() {
    let world = World::new();
    let (first, hall, _second, _attic) = two_bridges(&world);
    let controller = world.start();
    let slow = NeverForgets(&*controller);
    let mut registry = world.registry(&slow);
    world.drain(&mut registry);

    // The device drops the fabric; the engine is still busy with the node when it stops.
    registry.remove(first).expect("the removal starts");
    assert!(removed(&world.drain(&mut registry)).is_empty());
    assert!(hall.node_ids().is_empty(), "the device dropped our fabric");
    assert_eq!(state(&registry, first), NodeState::Removing);

    block_on(controller.stop()).expect("the controller stops");
    let events = until_the_end(&mut registry);
    assert_eq!(removed(&events), [(first, FabricRemoval::Removed)]);
    assert!(matches!(
        events.last(),
        Some(RegistryEvent::Engine(ControllerEvent::Stopped(_)))
    ));
    assert_eq!(world.storage.keys_of(first), [] as [String; 0]);
}

#[test]
fn a_product_that_stops_without_the_engines_stop_event_finishes_its_removals() {
    let world = World::new();
    let (first, hall, second, _attic) = two_bridges(&world);
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);

    hall.set_response_delay(Duration::from_secs(3600));
    registry.remove(first).expect("the removal starts");
    world.drain(&mut registry);

    // Writing what is unsaved does not end a removal.
    registry.flush().expect("the registry is written");
    assert_eq!(world.storage.keys_of(first).len(), 4);
    assert_eq!(state(&registry, first), NodeState::Removing);

    registry.finish_removals();
    assert!(registry.node(first).is_none());
    assert_eq!(world.storage.keys_of(first), [] as [String; 0]);
    let events = world.drain(&mut registry);
    assert_eq!(
        removed(&events),
        [(
            first,
            FabricRemoval::MayRemain {
                reason: matter_rs_engine::Error::NotRunning
            }
        )]
    );
    // Nothing is left to finish.
    registry.finish_removals();
    assert!(removed(&world.drain(&mut registry)).is_empty());

    drop(registry);
    let controller = world.start();
    let registry = world.registry(&*controller);
    let nodes: Vec<NodeId> = registry.nodes().map(|node| node.id()).collect();
    assert_eq!(nodes, [second]);
}

#[test]
fn by_default_devices_are_asked_for_the_longest_interval_the_manager_allows() {
    let config = RegistryConfig::default();
    assert_eq!(config.max_interval, MAX_INTERVAL_CEILING);
    assert_eq!(config.max_interval, Duration::from_secs(300));
    assert_eq!(config.min_interval, Duration::from_secs(1));

    // That is what a device is asked for.
    let world = World::new();
    let controller = world.start();
    let mut registry = Registry::load(
        &*controller,
        &world.clock,
        common::Sequence(0x5EED),
        std::sync::Arc::clone(&world.storage) as std::sync::Arc<dyn Storage>,
        common::OWN,
        config,
    )
    .expect("the registry loads");
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1]));
    let events = world.drain(&mut registry);
    assert_eq!(states(&events, node), [NodeState::Subscribed]);

    // A device that falls silent is given up after that interval and the engine's
    // allowance, not earlier.
    device.go_offline();
    let events = world.advance(&mut registry, MAX_INTERVAL_CEILING);
    assert_eq!(states(&events, node), [] as [NodeState; 0]);
    assert_eq!(state(&registry, node), NodeState::Subscribed);
    let events = world.advance(&mut registry, LIVENESS_ALLOWANCE);
    assert_eq!(states(&events, node).first(), Some(&NodeState::Subscribing));
}

#[test]
fn more_nodes_than_subscriptions_are_listed_as_over_capacity() {
    let world = World::with(FakeControllerEngine::with_capabilities(
        ControllerCapabilities {
            max_subscriptions: Some(2),
            ..ControllerCapabilities::unbounded()
        },
    ));
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let mut nodes = Vec::new();
    for discriminator in [0x100, 0x200, 0x300, 0x400] {
        nodes.push(world.commission(&*controller, &mut registry, bridge(discriminator, &[1])));
    }
    let events = world.drain(&mut registry);
    let ids: Vec<NodeId> = nodes.iter().map(|(node, _)| *node).collect();
    assert_eq!(state(&registry, ids[0]), NodeState::Subscribed);
    assert_eq!(state(&registry, ids[1]), NodeState::Subscribed);
    assert_eq!(state(&registry, ids[2]), NodeState::OverCapacity);
    assert_eq!(state(&registry, ids[3]), NodeState::OverCapacity);
    assert_eq!(states(&events, ids[2]), [NodeState::OverCapacity]);
    assert_eq!(world.fake.subscription_count(), 2);
    // The others work.
    nodes[1]
        .1
        .set_attribute(on_off(1), Value::Bool(true))
        .unwrap();
    assert_eq!(
        world.drain(&mut registry),
        [RegistryEvent::ValuesChanged {
            node: ids[1],
            paths: vec![on_off(1)]
        }]
    );
    // A surplus node is listed, without values it never got, and is not tried in vain.
    let surplus = registry.node(ids[2]).unwrap();
    assert_eq!(surplus.freshness(), Freshness::LastKnown);
    assert_eq!(surplus.attribute_count(), 0);
    assert!(
        world
            .advance(&mut registry, Duration::from_secs(600))
            .is_empty()
    );
    registry.flush().unwrap();
    drop(registry);

    // The same after a restart: the first two by their ids, the others listed.
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    world.drain(&mut registry);
    let listed: Vec<(NodeId, NodeState)> = registry
        .nodes()
        .map(|node| (node.id(), node.state()))
        .collect();
    assert_eq!(
        listed,
        [
            (ids[0], NodeState::Subscribed),
            (ids[1], NodeState::Subscribed),
            (ids[2], NodeState::OverCapacity),
            (ids[3], NodeState::OverCapacity),
        ]
    );

    // A removed node makes room for the next one.
    registry.remove(ids[0]).unwrap();
    let events = world.drain(&mut registry);
    assert_eq!(
        states(&events, ids[2]),
        [NodeState::Subscribing, NodeState::Subscribed]
    );
    assert_eq!(state(&registry, ids[3]), NodeState::OverCapacity);
    assert_eq!(
        read(&registry, ids[2], on_off(1)),
        Some((Value::Bool(false), Freshness::Current))
    );
}

fn event_numbers(events: &[RegistryEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            RegistryEvent::Events { events, .. } => Some(events),
            _ => None,
        })
        .flatten()
        .filter_map(|report| match &report.outcome {
            EventOutcome::Event(record) => Some(record.number),
            EventOutcome::Status(_) => None,
        })
        .collect()
}

#[test]
fn events_are_handed_on_once_also_across_a_restart() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1]));
    world.drain(&mut registry);
    let press = ConcreteEventPath {
        endpoint: EndpointId::new(1),
        cluster: SWITCH,
        event: PRESSED,
    };
    let emit = || {
        device
            .emit_event(press, EventPriority::Info, Value::Null)
            .expect("the device has the event")
    };
    let first = emit();
    let second = emit();
    assert_eq!(event_numbers(&world.drain(&mut registry)), [first, second]);
    assert_eq!(registry.node(node).unwrap().event_watermark(), Some(second));
    registry.flush().unwrap();
    drop(registry);

    // The device still has both events when the controller is back, and a third.
    let controller = world.start();
    let third = emit();
    let mut registry = world.registry(&*controller);
    assert_eq!(registry.node(node).unwrap().event_watermark(), Some(second));
    assert_eq!(event_numbers(&world.drain(&mut registry)), [third]);
}

#[test]
fn a_damaged_record_costs_one_node_and_a_damaged_index_is_an_error() {
    let world = World::new();
    let (first, hall, second, attic) = two_bridges(&world);
    hall.go_offline();
    attic.go_offline();
    let values = RecordKind::Values.key(first);
    let good = world.storage.inner.load(&values).unwrap().unwrap();
    world
        .storage
        .inner
        .store(&values, &good[..good.len() - 3])
        .unwrap();
    let structure = RecordKind::Structure.key(second);
    world
        .storage
        .inner
        .store(&structure, &[0xFE, 1, 2])
        .unwrap();

    let controller = world.start();
    let registry = world.load(&*controller).expect("the registry loads");
    assert_eq!(registry.load_problems().len(), 2);
    assert_eq!(registry.nodes().count(), 2);
    // The first node lost its values and kept its structure.
    assert_eq!(endpoints(&registry, first), [0, 1, 2]);
    assert_eq!(read(&registry, first, on_off(2)), None);
    // The second lost its structure record and kept its values.
    assert_eq!(
        read(&registry, second, on_off(1)),
        Some((Value::Bool(false), Freshness::LastKnown))
    );
    drop(registry);

    // Both are read again when their devices answer.
    hall.go_online();
    attic.go_online();
    let mut registry = world.load(&*controller).expect("the registry loads");
    world.drain(&mut registry);
    assert_eq!(
        read(&registry, first, on_off(2)),
        Some((Value::Bool(true), Freshness::Current))
    );
    assert_eq!(endpoints(&registry, second), [0, 1]);
    registry.flush().unwrap();
    drop(registry);
    assert!(world.load(&*controller).unwrap().load_problems().is_empty());

    world.storage.inner.store(INDEX_KEY, b"nonsense").unwrap();
    assert!(matches!(
        world.load(&*controller),
        Err(Error::CorruptRecord { key }) if key == INDEX_KEY
    ));
    assert_eq!(
        world.storage.inner.load(INDEX_KEY).unwrap().as_deref(),
        Some(b"nonsense".as_slice()),
        "an index that cannot be read is left as it is"
    );
}

#[test]
fn a_storage_that_fails_is_reported_and_the_values_are_written_later() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (node, _device) = world.commission(&*controller, &mut registry, bridge(0x100, &[1]));
    world.drain(&mut registry);
    world.storage.failing.store(true, Ordering::SeqCst);
    let events = world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    assert!(matches!(
        events.as_slice(),
        [RegistryEvent::StorageFailed { node: Some(of), .. }] if *of == node
    ));
    assert!(matches!(registry.flush(), Err(Error::Storage(_))));
    world.storage.failing.store(false, Ordering::SeqCst);
    let events = world.advance(&mut registry, VALUE_SAVE_INTERVAL);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(world.storage.stores(&RecordKind::Values.key(node)), 1);
}

fn engine_events(events: &[RegistryEvent]) -> Vec<&ControllerEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            RegistryEvent::Engine(
                event @ (ControllerEvent::FabricLost
                | ControllerEvent::FabricRestoreFailed { .. }
                | ControllerEvent::FabricRestored),
            ) => Some(event),
            _ => None,
        })
        .collect()
}

/// Another administrator removes the controller's fabric from its node while two nodes are
/// subscribed. Nobody asks the registry anything: it reports both nodes unreachable, hands
/// the engine's events on, and has both subscribed again as soon as the fabric is back,
/// with the handles they had and without a restart.
#[test]
fn a_removed_controller_fabric_is_noticed_and_the_nodes_come_back_by_themselves() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (first, hall) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    let (second, _attic) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    world.drain(&mut registry);
    let handles = (registry.subscription(first), registry.subscription(second));

    world.fake.remove_controller_fabric();
    let events = world.drain(&mut registry);

    assert_eq!(
        engine_events(&events),
        [
            &ControllerEvent::FabricLost,
            &ControllerEvent::FabricRestored
        ]
    );
    for node in [first, second] {
        assert_eq!(
            states(&events, node),
            [
                NodeState::Subscribing,
                NodeState::Unreachable,
                NodeState::Subscribed
            ],
            "node {node}"
        );
        assert_eq!(state(&registry, node), NodeState::Subscribed);
    }
    assert_eq!(
        (registry.subscription(first), registry.subscription(second)),
        handles
    );
    assert_eq!(hall.subscription_count(), 1);
    // The values are followed again.
    hall.set_attribute(on_off(1), Value::Bool(true)).unwrap();
    assert_eq!(
        world.drain(&mut registry),
        [RegistryEvent::ValuesChanged {
            node: first,
            paths: vec![on_off(1)]
        }]
    );
}

/// The fabric table is full when the fabric is removed: every node is unreachable and stays
/// so, with its last values, however much time passes, and no attempt is made on any device
/// meanwhile. The reason is handed on once. Once the table has room the nodes are subscribed
/// again at once.
#[test]
fn with_a_full_fabric_table_the_nodes_stay_unreachable_until_there_is_room() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (first, hall) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    let (second, attic) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    world.drain(&mut registry);
    world.fake.set_fabric_table_full(true);

    world.fake.remove_controller_fabric();
    let events = world.drain(&mut registry);

    assert_eq!(
        engine_events(&events),
        [
            &ControllerEvent::FabricLost,
            &ControllerEvent::FabricRestoreFailed {
                error: EngineError::CapacityExceeded { what: "fabrics" },
            },
        ]
    );
    for node in [first, second] {
        assert_eq!(
            states(&events, node),
            [NodeState::Subscribing, NodeState::Unreachable],
            "node {node}"
        );
        let view = registry.node(node).unwrap();
        assert_eq!(view.freshness(), Freshness::LastKnown);
        assert!(view.attribute_count() > 0, "the last values are kept");
    }
    // A day passes: nothing changes, nothing is tried and nothing more is said.
    let events = world.advance(&mut registry, Duration::from_secs(86_400));
    assert_eq!(events, [], "{events:?}");
    assert_eq!(hall.subscription_count() + attic.subscription_count(), 0);
    assert_eq!(state(&registry, first), NodeState::Unreachable);
    assert_eq!(state(&registry, second), NodeState::Unreachable);

    world.fake.set_fabric_table_full(false);
    let events = world.drain(&mut registry);

    assert_eq!(engine_events(&events), [&ControllerEvent::FabricRestored]);
    for node in [first, second] {
        assert_eq!(
            states(&events, node),
            [NodeState::Subscribed],
            "node {node}"
        );
    }
    assert_eq!(hall.subscription_count(), 1);
    assert_eq!(attic.subscription_count(), 1);
}

/// The fabric is removed twice in a row, and once more while a node is being removed: the
/// registry ends where it should every time, with every node subscribed that is still there.
#[test]
fn a_fabric_removed_again_and_again_leaves_no_node_behind() {
    let world = World::new();
    let controller = world.start();
    let mut registry = world.registry(&*controller);
    let (first, hall) = world.commission(&*controller, &mut registry, bridge(0x100, &[1, 2]));
    let (second, attic) = world.commission(&*controller, &mut registry, bridge(0x200, &[1]));
    world.drain(&mut registry);

    // Twice before the registry looked at anything.
    world.fake.remove_controller_fabric();
    world.fake.remove_controller_fabric();
    let events = world.drain(&mut registry);
    assert_eq!(
        engine_events(&events),
        [
            &ControllerEvent::FabricLost,
            &ControllerEvent::FabricRestored,
            &ControllerEvent::FabricLost,
            &ControllerEvent::FabricRestored,
        ]
    );
    assert_eq!(state(&registry, first), NodeState::Subscribed);
    assert_eq!(state(&registry, second), NodeState::Subscribed);
    assert_eq!(hall.subscription_count(), 1);
    assert_eq!(attic.subscription_count(), 1);

    // And while the second node is being removed and its device takes its time.
    attic.set_response_delay(SECOND);
    registry.remove(second).unwrap();
    world.fake.set_fabric_table_full(true);
    world.fake.remove_controller_fabric();
    let events = world.drain(&mut registry);
    assert_eq!(
        removed(&events).len(),
        1,
        "the removal ends although the device cannot be told: {events:?}"
    );
    assert!(registry.node(second).is_none());
    assert_eq!(state(&registry, first), NodeState::Unreachable);

    world.fake.set_fabric_table_full(false);
    world.drain(&mut registry);
    assert_eq!(state(&registry, first), NodeState::Subscribed);
    assert_eq!(hall.subscription_count(), 1);
}
