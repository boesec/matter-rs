//! What controllers see of a node that restarts, in process: a light of this engine is
//! commissioned by the engine's controller, stopped or killed, and started again on the same
//! state and the same port, as a service is.
//!
//! A controller keeps its session with a node for as long as nothing tells it otherwise. A node
//! that restarts has lost every session, and the protocol has no answer to a message on a
//! session the receiver does not know: such a message is dropped, and the sender finds out
//! when its retransmissions have run out. Two things keep the first command after a restart
//! from being that message. A node that stops tells every peer that its session is closed, and
//! a node that starts reaches out to its subscribers over sessions of its own, so that a
//! controller with a subscription has a session the node knows before it sends anything.

use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::{
    CommandId, CommandPath, ConcreteAttributePath, ControllerEvent, ControllerRunning, Error,
    EventPath, InvokeResult, MemoryStorage, NodeId, Running, Storage, SubscribeRequest,
    SubscriptionId, Value,
};

use crate::contract_on_rsmatter::capture;
use crate::controller_on_rsmatter::{Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE};
use crate::store::KEY_PREFIX;

const TOGGLE: CommandId = CommandId::new(0x02);

/// How long one step of a test may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// The first key of the records rs-matter keeps of its subscriptions, one key per
/// subscription.
const SUBSCRIPTION_KEYS_START: u16 = rs_matter::persist::PERSISTENT_SUBSCRIPTIONS_START;

/// A controller with a light it has commissioned as `node`.
struct World {
    light: Light,
    controller: Box<dyn ControllerRunning>,
    node: Box<dyn Running>,
    _fixture: Fixture,
    id: NodeId,
}

impl World {
    fn new(id: NodeId, light_storage: Arc<dyn Storage>) -> Self {
        // Kept for the lines the tests look for.
        capture();
        let fixture = Fixture::new();
        let node = fixture.start(Arc::new(MemoryStorage::new()));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(fixture.identity(), fixture.trust()),
            STEP_TIMEOUT,
        )
        .expect("the controller starts");
        let light = Light::on_one_port(light_storage);
        block_on_within(
            controller.commission(
                light.pairing_target(),
                id,
                crate::controller_on_rsmatter::accepting(),
            ),
            STEP_TIMEOUT,
        )
        .expect("the light is commissioned");
        Self {
            light,
            controller,
            node,
            _fixture: fixture,
            id,
        }
    }

    /// Toggles the light; the result and how long it took.
    fn toggle(&self) -> (Result<InvokeResult, Error>, Duration) {
        let sent = Instant::now();
        let result = block_on_within(
            self.controller.invoke(
                self.id,
                CommandPath::new(LIGHT, ON_OFF, TOGGLE),
                Value::Null,
                None,
            ),
            STEP_TIMEOUT,
        );
        (result, sent.elapsed())
    }

    /// Waits until the controller and the light have nothing left to say to each other, so
    /// that what follows meets no message on its way.
    fn settle(&self) {
        while self.event_within(Duration::from_millis(500)).is_some() {}
    }

    /// Subscribes to the light's on/off attribute and to its events.
    fn subscribe(&self) -> SubscriptionId {
        let subscription = block_on_within(
            self.controller.subscribe(
                self.id,
                SubscribeRequest {
                    attributes: vec![
                        ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE).into(),
                    ],
                    events: vec![EventPath::ALL],
                    min_interval: Duration::ZERO,
                    max_interval: Duration::from_secs(600),
                    event_min: None,
                    keep_subscriptions: false,
                },
            ),
            STEP_TIMEOUT,
        )
        .expect("the light accepts the subscription");
        // What the subscription was primed with is of no interest below.
        while self.event_within(Duration::from_millis(200)).is_some() {}
        subscription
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
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until the light's on/off attribute is reported as `on`, and returns the
    /// subscription that reported it and every subscription lost on the way.
    fn reported(&self, on: bool, limit: Duration) -> (Option<SubscriptionId>, Vec<SubscriptionId>) {
        let deadline = Instant::now() + limit;
        let mut lost = Vec::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.event_within(left) {
                Some(ControllerEvent::Report {
                    subscription,
                    attributes,
                    ..
                }) => {
                    let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
                    if attributes.iter().any(|report| {
                        report.path == path && report.value() == Some(&Value::Bool(on))
                    }) {
                        return (Some(subscription), lost);
                    }
                }
                Some(ControllerEvent::SubscriptionLost { subscription, .. }) => {
                    lost.push(subscription);
                }
                Some(_) => {}
                None => break,
            }
        }
        (None, lost)
    }

    /// Whether a request of the controller to the light ran into the end of its
    /// retransmissions since the test began: it went to a session the light does not have.
    fn waited_for_a_dead_session(&self) -> bool {
        let failed = format!("interaction with node {} failed: TxTimeout", self.id);
        capture().lines().iter().any(|line| line.contains(&failed))
    }

    fn end(self) {
        let _ = block_on_within(self.node.stop(), STEP_TIMEOUT);
    }
}

fn memory() -> Arc<dyn Storage> {
    Arc::new(MemoryStorage::new())
}

/// The first command after a restart: it succeeds, on a session the light knows, without
/// the controller having to find out first that its old session is dead.
fn first_command_gets_through(world: &World, what: &str) {
    let (result, took) = world.toggle();
    eprintln!("first command after {what}: {result:?} after {took:?}");
    result.unwrap_or_else(|error| panic!("the first command after {what} fails: {error}"));
    assert!(
        !world.waited_for_a_dead_session(),
        "the first command after {what} went to a session the light no longer has, and the \
         controller waited {took:?} to find out"
    );
}

/// A controller that holds a session with the node and nothing else: the node says that the
/// session is closed when it stops, so the first command after the restart sets up a new
/// one at once.
#[test]
#[ignore = "the controller of this test is rs-matter, which at the pinned revision drops a \
            CloseSession that opens an exchange of its own; the node's side is covered with \
            chip-tool in the interop scenarios"]
fn a_clean_restart_does_not_cost_a_controller_with_a_session_its_first_command() {
    let _recording = capture().record();
    let world = World::new(NodeId::new(0xB21_0001), memory());
    world
        .toggle()
        .0
        .expect("the light is switched before the restart");

    world.light.stop_cleanly();
    world.light.start_again();

    first_command_gets_through(&world, "a clean restart, with a session only");
    world.end();
}

/// The same for a controller that also holds a subscription.
#[test]
#[ignore = "the controller of this test is rs-matter, which at the pinned revision drops a \
            CloseSession that opens an exchange of its own; the node's side is covered with \
            chip-tool in the interop scenarios"]
fn a_clean_restart_does_not_cost_a_subscriber_its_first_command() {
    let _recording = capture().record();
    let world = World::new(NodeId::new(0xB21_0002), memory());
    world.subscribe();
    world
        .toggle()
        .0
        .expect("the light is switched before the restart");

    world.light.stop_cleanly();
    world.light.start_again();

    first_command_gets_through(&world, "a clean restart, with a subscription");
    world.end();
}

/// A killed node says nothing. It comes back to its subscribers by itself, so a subscriber
/// has a session the node knows before it sends its first command.
#[test]
fn a_kill_does_not_cost_a_subscriber_its_first_command() {
    let _recording = capture().record();
    let world = World::new(NodeId::new(0xB21_0003), memory());
    let subscription = world.subscribe();
    world
        .toggle()
        .0
        .expect("the light is switched before the kill");
    let on = world.light.on_off();
    world.settle();

    world.light.kill();
    let started = Instant::now();
    world.light.start_again();

    // The light reports to its subscriber again, under the subscription it had, without the
    // controller having noticed anything.
    world.light.set_on_off(!on);
    let (reporting, lost) = world.reported(!on, Duration::from_secs(60));
    eprintln!(
        "subscription after a kill: reports again after {:?} ({reporting:?}, lost {lost:?})",
        started.elapsed()
    );
    assert_eq!(
        (reporting, lost),
        (Some(subscription), vec![]),
        "the subscription from before the kill does not report after it"
    );

    first_command_gets_through(&world, "a kill, with a subscription");
    world.end();
}

/// The record the light keeps of its first subscription. The light stores it once it has
/// accepted the subscription, which is after the subscriber has its answer, so this waits.
fn stored_subscription(storage: &dyn Storage) -> Vec<u8> {
    let key = format!("{KEY_PREFIX}{SUBSCRIPTION_KEYS_START}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(record) = storage.load(&key).unwrap() {
            return record;
        }
        assert!(
            Instant::now() < deadline,
            "the accepted subscription is not stored"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the light keeps of a subscription is gone with the fabric of the subscriber, and
/// with a factory reset.
#[test]
fn a_removed_fabric_leaves_no_stored_subscription() {
    let storage = Arc::new(MemoryStorage::new());
    let world = World::new(NodeId::new(0xB21_0004), storage.clone());
    let stored = |storage: &MemoryStorage| -> Vec<String> {
        storage
            .keys()
            .into_iter()
            .filter(|key| {
                key.strip_prefix(KEY_PREFIX)
                    .and_then(|key| key.parse::<u16>().ok())
                    .is_some_and(|key| (SUBSCRIPTION_KEYS_START..0x1000).contains(&key))
            })
            .collect()
    };
    assert_eq!(stored(&storage), Vec::<String>::new());
    world.subscribe();
    stored_subscription(storage.as_ref());
    assert_eq!(
        stored(&storage),
        vec![format!("{KEY_PREFIX}{SUBSCRIPTION_KEYS_START}")],
        "the accepted subscription is stored"
    );

    let node = world.light.node();
    let fabrics =
        block_on_within(node.fabrics(), STEP_TIMEOUT).expect("the light lists its fabrics");
    assert_eq!(fabrics.len(), 1);
    block_on_within(node.remove_fabric(fabrics[0].index), STEP_TIMEOUT)
        .expect("the fabric is removed");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !stored(&storage).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        stored(&storage),
        Vec::<String>::new(),
        "a subscription of the removed fabric is still stored"
    );
    world.end();
}

/// The files of a node with a session and a subscription: the owner's alone, and none of them
/// holds a session. A record of a subscription names the subscriber and what it follows.
#[cfg(unix)]
#[test]
fn stored_subscriptions_are_the_owners_and_no_session_is_stored() {
    use std::os::unix::fs::PermissionsExt;

    use matter_rs_engine::DirectoryStorage;

    let directory = std::env::temp_dir().join(format!(
        "matter-rs-restart-state-{}-{}",
        std::process::id(),
        crate::controller_on_rsmatter::unique_discriminator()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    let storage: Arc<dyn Storage> = Arc::new(DirectoryStorage::open(&directory).unwrap());
    let world = World::new(NodeId::new(0xB21_0005), Arc::clone(&storage));
    world.subscribe();
    stored_subscription(storage.as_ref());
    world.toggle().0.expect("the light is switched");
    world.light.stop_cleanly();

    let mut names = Vec::new();
    for entry in std::fs::read_dir(&directory).unwrap() {
        let entry = entry.unwrap();
        let mode = entry.metadata().unwrap().permissions().mode();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert_eq!(mode & 0o777, 0o600, "{name}: mode {mode:o}");
        names.push(name);
    }
    names.sort();
    let subscription =
        DirectoryStorage::file_name(&format!("{KEY_PREFIX}{SUBSCRIPTION_KEYS_START}")).unwrap();
    assert!(
        names.contains(&subscription),
        "the subscription is not stored: {names:?}"
    );
    // The key rs-matter would keep resumable sessions under, with their shared secrets.
    let sessions = DirectoryStorage::file_name(&format!(
        "{KEY_PREFIX}{}",
        rs_matter::persist::CASE_RESUMPTION_KEY
    ))
    .unwrap();
    assert!(!names.contains(&sessions), "sessions are stored: {names:?}");
    world.end();
    let _ = std::fs::remove_dir_all(&directory);
}

/// A record of a subscription that is damaged, cut short or not a record at all does not
/// stop the node from starting, and neither does it stop the records after it.
#[test]
fn damaged_stored_subscriptions_do_not_stop_the_start() {
    let storage = Arc::new(MemoryStorage::new());
    let world = World::new(NodeId::new(0xB21_0006), storage.clone());
    world.subscribe();
    let key = format!("{KEY_PREFIX}{SUBSCRIPTION_KEYS_START}");
    let record = stored_subscription(storage.as_ref());
    world.light.stop_cleanly();

    let mut flipped = record.clone();
    for byte in &mut flipped {
        *byte ^= 0x5A;
    }
    let damaged: [Vec<u8>; 6] = [
        Vec::new(),
        record[..record.len() / 2].to_vec(),
        record[..1].to_vec(),
        flipped,
        vec![0xFF; 4096],
        vec![0x15; 70_000],
    ];
    for (round, bytes) in damaged.iter().enumerate() {
        storage.store(&key, bytes).unwrap();
        // The record after the damaged one is a good one.
        storage
            .store(
                &format!("{KEY_PREFIX}{}", SUBSCRIPTION_KEYS_START + 1),
                &record,
            )
            .unwrap();
        world
            .light
            .try_start_again()
            .unwrap_or_else(|error| panic!("damaged record {round} stops the start: {error}"));
        world.toggle().0.unwrap_or_else(|error| {
            panic!("the light with the damaged record {round} does not answer: {error}")
        });
        world.light.stop_cleanly();
    }
    world.end();
}
