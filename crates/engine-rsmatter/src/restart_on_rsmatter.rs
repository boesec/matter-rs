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
//!
//! A node that starts has no endpoints until the product has added them. Neither the first
//! report of a stored subscription nor the answer to a controller that asks by itself may show
//! the list of endpoints before it is complete.

use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::testing::block_on;
use matter_rs_engine::{
    AttributeReport, CommandId, CommandPath, ConcreteAttributePath, ControllerEvent,
    ControllerRunning, EndpointId, Error, EventPath, InvokeResult, MemoryStorage, NodeId, Running,
    Storage, SubscribeRequest, SubscriptionId, Value,
};

use crate::contract_on_rsmatter::capture;
use crate::controller_on_rsmatter::{
    AGGREGATOR, Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, light_endpoint,
};
use crate::store::KEY_PREFIX;
use crate::table::{DESCRIPTOR, PARTS_LIST};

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

/// How many endpoints the light has besides its own in the tests of a slow start.
const OTHERS: u16 = 60;

/// How long the product is held up with only half of its endpoints added. A node that is not
/// held back reports to its subscribers half a second after its start.
const HELD_UP: Duration = Duration::from_secs(3);

/// Adds `range` of the light's other endpoints.
fn add_others(node: &dyn Running, range: std::ops::Range<u16>) {
    for number in range {
        let id = EndpointId::new(LIGHT.raw() + 1 + number);
        block_on(node.add_endpoint(light_endpoint(id, false))).expect("an endpoint is added");
    }
}

/// The list of endpoints a controller knows of the light with all its endpoints.
fn all_endpoints() -> Vec<u16> {
    (LIGHT.raw()..=LIGHT.raw() + OTHERS).collect()
}

fn parts_list() -> ConcreteAttributePath {
    ConcreteAttributePath::new(AGGREGATOR, DESCRIPTOR, PARTS_LIST)
}

/// The endpoints a report of the aggregator's `PartsList` names; `None` for any other report.
fn reported_parts(report: &AttributeReport) -> Option<Vec<u16>> {
    if report.path != parts_list() {
        return None;
    }
    let Some(Value::List(parts)) = report.value() else {
        panic!("the list of parts is no list: {report:?}");
    };
    let mut parts: Vec<u16> = parts
        .iter()
        .map(|part| match part {
            Value::U8(id) => u16::from(*id),
            Value::U16(id) => *id,
            Value::U32(id) => u16::try_from(*id).expect("an endpoint number"),
            Value::U64(id) => u16::try_from(*id).expect("an endpoint number"),
            other => panic!("an endpoint number is {other:?}"),
        })
        .collect();
    parts.sort_unstable();
    Some(parts)
}

impl World {
    /// Every list of endpoints that is reported within `limit`, or until `enough` holds.
    fn reported_lists(
        &self,
        limit: Duration,
        enough: impl Fn(&[Vec<u16>]) -> bool,
    ) -> Vec<Vec<u16>> {
        let deadline = Instant::now() + limit;
        let mut lists = Vec::new();
        while !enough(&lists)
            && let Some(left) = deadline.checked_duration_since(Instant::now())
        {
            match self.event_within(left) {
                Some(ControllerEvent::Report { attributes, .. }) => {
                    lists.extend(attributes.iter().filter_map(reported_parts));
                }
                Some(_) => {}
                None => break,
            }
        }
        lists
    }

    /// The light's list of endpoints as the controller reads it.
    fn read_parts(&self) -> Vec<u16> {
        block_on_within(
            self.controller.read(self.id, vec![parts_list().into()]),
            STEP_TIMEOUT,
        )
        .expect("the list of endpoints is read")
        .iter()
        .find_map(reported_parts)
        .expect("the list of endpoints is in the answer")
    }
}

/// The product adds the endpoints of a restarted node slowly, and a stored subscriber answers
/// at once: it is reported the whole list or nothing.
#[test]
fn a_stored_subscriber_is_never_reported_an_incomplete_list_of_endpoints() {
    let storage = Arc::new(MemoryStorage::new());
    let world = World::new(NodeId::new(0xB28_0001), storage.clone());
    add_others(&*world.light.node(), 0..OTHERS);
    block_on_within(
        world.controller.subscribe(
            world.id,
            SubscribeRequest {
                attributes: vec![parts_list().into()],
                events: vec![],
                min_interval: Duration::ZERO,
                max_interval: Duration::from_secs(600),
                event_min: None,
                keep_subscriptions: false,
            },
        ),
        STEP_TIMEOUT,
    )
    .expect("the light accepts the subscription");
    stored_subscription(storage.as_ref());
    world.settle();

    world.light.kill();
    let mut early = Vec::new();
    world.light.start_adding(|node| {
        add_others(node, 0..OTHERS / 2);
        early = world.reported_lists(HELD_UP, |lists| !lists.is_empty());
        add_others(node, OTHERS / 2..OTHERS);
    });
    assert_eq!(
        early,
        Vec::<Vec<u16>>::new(),
        "the subscriber is reported a node that has lost endpoints"
    );

    let lists = world.reported_lists(Duration::from_secs(60), |lists| !lists.is_empty());
    assert_eq!(
        lists,
        vec![all_endpoints()],
        "the first report after the restart does not have every endpoint"
    );

    // Endpoints that come and go while the node runs are reported as ever.
    block_on(world.light.node().remove_endpoint(EndpointId::new(3))).expect("removed");
    let shorter: Vec<u16> = all_endpoints().into_iter().filter(|id| *id != 3).collect();
    let lists = world.reported_lists(Duration::from_secs(60), |lists| lists.contains(&shorter));
    assert_eq!(
        lists,
        vec![shorter],
        "a removal at run time is not reported"
    );
    world.end();
}

/// The same for a controller that connects by itself while the endpoints are being added: its
/// request is answered once the list is complete.
#[test]
fn a_controller_that_asks_during_the_start_never_reads_an_incomplete_list_of_endpoints() {
    let world = World::new(NodeId::new(0xB28_0002), memory());
    add_others(&*world.light.node(), 0..OTHERS);
    assert_eq!(world.read_parts(), all_endpoints(), "before the restart");
    world.settle();

    // Told that its session is closed, the controller sets up a new one with its request.
    world.light.stop_cleanly();
    let (answered, answer) = std::sync::mpsc::channel();
    let read = std::thread::scope(|scope| {
        world.light.start_adding(|node| {
            add_others(node, 0..OTHERS / 2);
            scope.spawn(|| {
                let _ = answered.send(world.read_parts());
            });
            let early = answer.recv_timeout(HELD_UP);
            assert!(
                early.is_err(),
                "the controller reads a node that has lost endpoints: {early:?}"
            );
            add_others(node, OTHERS / 2..OTHERS);
        });
        answer
            .recv_timeout(STEP_TIMEOUT)
            .expect("the controller has its answer")
    });
    assert_eq!(read, all_endpoints());
    world.end();
}

/// A commissioned node whose product never says that its endpoints are there still does what
/// the product asks, and stops; one that nobody has commissioned is held back by nothing, as
/// every commissioning in these tests shows.
#[test]
fn a_node_that_is_held_back_serves_its_product_and_stops() {
    let world = World::new(NodeId::new(0xB28_0003), memory());
    world.light.stop_cleanly();
    world.light.start_adding(|node| {
        let state = block_on_within(node.commissioning_state(), STEP_TIMEOUT).unwrap();
        assert!(state.commissioned);
        block_on_within(
            node.set_attribute(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(true)),
            STEP_TIMEOUT,
        )
        .expect("a value is taken");
        block_on_within(node.stop(), STEP_TIMEOUT).expect("the node stops");
    });
    world.end();
}
