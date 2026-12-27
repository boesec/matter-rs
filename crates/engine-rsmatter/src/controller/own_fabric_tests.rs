//! Another administrator removes the controller's fabric from the node it shares with the
//! controller, with real nodes: the controller's node, a light it commissioned, and a second
//! controller that commissions the node and removes the fabric as any administrator may.
//!
//! The case of the controller suite covers the plain removal; these are the moments in
//! which it is awkward. What the controller does with its own state in each of them is
//! pinned without a network in the tests beside the controller's state.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{
    ControllerFixture, DeviceUnderControl, NodeUnderController,
};
use matter_rs_engine::{
    AttributePath, ClusterId, ControllerEvent, ControllerRunning, Error, Event, EventPath,
    MemoryStorage, NodeId, PairingTarget, ROOT_ENDPOINT, SubscribeRequest, SubscriptionId,
};

use crate::controller_on_rsmatter::{
    ControllerNode, Fixture, Light, SecondAdmin, accepting, identity,
};
use crate::pairing::pairing_info_for;

const NODE: NodeId = NodeId::new(0x31);
const SECOND_NODE: NodeId = NodeId::new(0x32);
const GHOST: NodeId = NodeId::new(0x33);

const TIMEOUT: Duration = Duration::from_secs(120);

const OPERATIONAL_CREDENTIALS: ClusterId = ClusterId::new(0x003E);

/// A controller on its node with one commissioned light.
struct World {
    controller: Box<dyn ControllerRunning>,
    light: Light,
    node: ControllerNode,
    _fixture: Fixture,
}

fn everything() -> SubscribeRequest {
    SubscribeRequest {
        attributes: vec![AttributePath::ALL],
        events: vec![EventPath::ALL],
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(600),
        event_min: None,
        keep_subscriptions: false,
    }
}

impl World {
    fn new() -> Self {
        let fixture = Fixture::new();
        let node = fixture.node(Arc::new(MemoryStorage::new()));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture).start_controller(
                ControllerFixture::identity(&fixture),
                ControllerFixture::trust(&fixture),
            ),
            TIMEOUT,
        )
        .expect("the controller starts");
        let light = Light::new();
        let world = Self {
            controller,
            light,
            node,
            _fixture: fixture,
        };
        world.commission(&world.light, NODE);
        world
    }

    fn commission(&self, light: &Light, node: NodeId) {
        block_on_within(
            self.controller
                .commission(light.pairing_target(), node, accepting()),
            TIMEOUT,
        )
        .expect("the light is commissioned");
    }

    /// Pulls the controller's events until one fits `wanted`; the events before it.
    fn wait(&self, wanted: impl Fn(&ControllerEvent) -> bool) -> Vec<ControllerEvent> {
        let mut before = Vec::new();
        loop {
            let event = block_on_within(self.controller.next_event(), TIMEOUT)
                .unwrap_or_else(|error| panic!("the events ended ({error}) after {before:?}"));
            if wanted(&event) {
                return before;
            }
            before.push(event);
        }
    }

    fn wait_for_the_fabric(&self) -> Vec<ControllerEvent> {
        self.wait(|event| matches!(event, ControllerEvent::FabricRestored))
    }

    /// Subscribes to all the light has, and waits until the subscription stands.
    fn subscribe(&self) -> SubscriptionId {
        let subscription = block_on_within(self.controller.subscribe(NODE, everything()), TIMEOUT)
            .expect("the light accepts the subscription");
        self.wait(|event| {
            matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
                if *id == subscription)
        });
        subscription
    }

    fn end(self) {
        drop(self.controller);
        self.node.stop();
    }
}

fn lost(events: &[ControllerEvent], subscription: SubscriptionId) -> bool {
    events.iter().any(|event| {
        matches!(event, ControllerEvent::SubscriptionLost { subscription: id, .. }
            if *id == subscription)
    })
}

/// The events the node has for the product right now.
fn node_events(node: &ControllerNode) -> Vec<Event> {
    let mut context = Context::from_waker(Waker::noop());
    let mut events = Vec::new();
    loop {
        let mut next = node.running().next_event();
        match next.as_mut().poll(&mut context) {
            Poll::Ready(Ok(event)) => events.push(event),
            _ => return events,
        }
    }
}

/// The fabric is removed, comes back, and is removed again right away: it comes back a second
/// time, after the delay, and the device is subscribed again each time. What the product sees
/// of the node's own commissioning never shows the controller's fabric, neither while it is
/// gone nor under the new index it comes back with.
#[test]
fn a_fabric_removed_twice_in_a_row_returns_twice_and_stays_hidden() {
    let world = World::new();
    let first = world.subscribe();

    world.node.lose_controller_fabric();
    let events = world.wait_for_the_fabric();
    assert!(lost(&events, first), "{events:?}");
    assert!(events.contains(&ControllerEvent::FabricLost), "{events:?}");
    let second = world.subscribe();

    let removed = Instant::now();
    world.node.lose_controller_fabric();
    let events = world.wait_for_the_fabric();
    assert!(
        removed.elapsed() >= Duration::from_secs(1),
        "the second return follows the removal after {:?}",
        removed.elapsed()
    );
    assert!(lost(&events, second), "{events:?}");
    assert!(events.contains(&ControllerEvent::FabricLost), "{events:?}");
    world.subscribe();

    let fabrics = block_on_within(world.node.running().fabrics(), TIMEOUT).unwrap();
    assert_eq!(
        fabrics.len(),
        1,
        "only the other administrator's: {fabrics:?}"
    );
    let events = node_events(&world.node);
    let added = events
        .iter()
        .filter(|event| matches!(event, Event::FabricAdded(_)))
        .count();
    assert_eq!(added, 1, "the other administrator joined once: {events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::FabricRemoved(_))),
        "the controller's fabric is none the node reports: {events:?}"
    );
    world.end();
}

/// The fabric goes while a commissioning looks for its device: the commissioning ends with
/// that reason and not as cancelled or failed, and the controller commissions and subscribes
/// as before once the fabric is back.
#[test]
fn a_commissioning_in_progress_ends_with_the_fabric_and_the_next_one_works() {
    let world = World::new();
    // The other administrator is there before the commissioning begins, so that the removal
    // itself takes two requests.
    world.node.with_other_admin(|_| ());
    let mut interrupted = false;
    for _ in 0..3 {
        // A device nobody will find: its commissioning searches for ten seconds.
        let ghost = pairing_info_for(&identity("ghost"))
            .expect("a pairing code")
            .qr_text;
        let commissioning =
            world
                .controller
                .commission(PairingTarget::Code(ghost), GHOST, accepting());
        world.wait(|event| {
            matches!(event, ControllerEvent::CommissioningStep { node, .. } if *node == GHOST)
        });
        world.node.lose_controller_fabric();
        let result = block_on_within(commissioning, TIMEOUT);
        world.wait_for_the_fabric();
        match result {
            Err(Error::FabricMissing) => {
                interrupted = true;
                break;
            }
            // On a machine that stood still for the whole search the search ended first.
            Err(_) => {}
            Ok(commissioned) => panic!("nobody is there to be commissioned: {commissioned:?}"),
        }
    }
    assert!(interrupted, "the commissioning never ended with the fabric");

    let other = Light::new();
    world.commission(&other, SECOND_NODE);
    world.subscribe();
    world.end();
}

/// The fabric goes while a subscription waits for a device that does not answer: the request
/// is answered, the fabric comes back, and the device is subscribed to as soon as it is
/// there again.
#[test]
fn a_subscription_being_set_up_is_answered_and_set_up_after_the_return() {
    let world = World::new();
    world.light.disconnect();
    let pending = world.controller.subscribe(NODE, everything());

    world.node.lose_controller_fabric();

    let result = block_on_within(pending, TIMEOUT);
    assert!(
        matches!(
            result,
            Err(Error::FabricMissing | Error::NodeUnreachable(_))
        ),
        "{result:?}"
    );
    world.wait_for_the_fabric();
    world.light.reconnect();
    let started = Instant::now();
    let subscription = loop {
        match block_on_within(world.controller.subscribe(NODE, everything()), TIMEOUT) {
            Ok(subscription) => break subscription,
            // The light is not found yet.
            Err(Error::NodeUnreachable(_)) if started.elapsed() < TIMEOUT => {}
            Err(error) => panic!("the light is not subscribed to: {error}"),
        }
    };
    world.wait(|event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });
    world.end();
}

/// The other administrator holds a subscription on the node while it removes the
/// controller's fabric and the controller takes it back: its fabric, its session and its
/// subscription are untouched, and a change it makes afterwards is reported to it.
#[test]
fn the_subscription_of_the_other_administrator_goes_on() {
    const LABEL: &str = "still here";
    let world = World::new();
    world.subscribe();
    let theirs = world.node.with_other_admin(|admin| {
        let controller = admin.controller();
        let request = SubscribeRequest {
            attributes: vec![AttributePath::cluster(
                ROOT_ENDPOINT,
                OPERATIONAL_CREDENTIALS,
            )],
            events: Vec::new(),
            min_interval: Duration::ZERO,
            max_interval: Duration::from_secs(600),
            event_min: None,
            keep_subscriptions: true,
        };
        block_on_within(
            controller.subscribe(SecondAdmin::NODE, request),
            SecondAdmin::TIMEOUT,
        )
        .expect("the node takes the other administrator's subscription")
    });

    world.node.lose_controller_fabric();
    world.wait_for_the_fabric();

    world.node.with_other_admin(|admin| {
        assert!(
            matter_rs_engine::contract::controller::OtherAdmin::set_fabric_label(admin, LABEL),
            "the other administrator still administers the node"
        );
        let controller = admin.controller();
        loop {
            let event = block_on_within(controller.next_event(), SecondAdmin::TIMEOUT)
                .expect("the other administrator's controller runs");
            match event {
                ControllerEvent::Report {
                    subscription,
                    attributes,
                    ..
                } if subscription == theirs && format!("{attributes:?}").contains(LABEL) => break,
                ControllerEvent::SubscriptionLost { subscription, .. }
                    if subscription == theirs =>
                {
                    panic!("the other administrator lost its subscription")
                }
                _ => {}
            }
        }
    });
    let fabrics = block_on_within(world.node.running().fabrics(), TIMEOUT).unwrap();
    assert_eq!(fabrics.len(), 1, "{fabrics:?}");
    assert_eq!(fabrics[0].label, LABEL);
    world.subscribe();
    world.end();
}
