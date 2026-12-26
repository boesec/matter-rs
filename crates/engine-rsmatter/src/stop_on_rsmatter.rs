//! What a node keeps of its subscribers when it is stopped in the middle of a report, in
//! process: a light of this engine reports to the engine's controller, which has the report
//! and does not answer yet, and is stopped then.
//!
//! A long report to a controller that takes its time lasts seconds, so a service that is
//! updated or restarted meets one easily. The report cannot arrive any more, but that says
//! nothing about the subscriber: the node has to come back to it after its next start, as it
//! does to every other one. A subscriber that does not answer a node that goes on running is
//! another matter; that one is given up.

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::DeviceUnderControl;
use matter_rs_engine::{
    ConcreteAttributePath, ControllerEvent, ControllerRunning, MIN_WINDOW_TIMEOUT, MemoryStorage,
    NodeId, PairingTarget, Running, Storage, SubscribeRequest, SubscriptionId, Value,
};

use crate::contract_on_rsmatter::capture;
use crate::controller_on_rsmatter::{
    Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting, started,
};
use crate::store::KEY_PREFIX;

/// How long one step of a test may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a stop may take: the grace period and the goodbyes, half a second each at most,
/// and what a loaded machine adds. Far less than a report waits for its answer.
const STOP_LIMIT: Duration = Duration::from_secs(3);

/// The first key of the records rs-matter keeps of its subscriptions, one key per
/// subscription.
const SUBSCRIPTION_KEYS_START: u16 = rs_matter::persist::PERSISTENT_SUBSCRIPTIONS_START;

/// Holds the thread of a controller's node from its next event on: the node has received the
/// report the event is about and has not answered it, and it answers nothing else either.
///
/// The event queue wakes the product on the node's thread, before the report is answered.
/// While the node is held, nothing may be asked of its controller. The light has to run
/// already: one that starts announces itself, which is an event of the controller too.
#[derive(Default)]
struct Busy {
    held: Mutex<bool>,
    changed: Condvar,
    let_go: AtomicBool,
}

impl Wake for Busy {
    fn wake(self: Arc<Self>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        *held = true;
        self.changed.notify_all();
        while !self.let_go.load(Ordering::SeqCst) {
            held = self
                .changed
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Busy {
    /// Waits until the node is held.
    fn wait(&self) {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (held, _) = self
            .changed
            .wait_timeout_while(held, STEP_TIMEOUT, |held| !*held)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(*held, "the light reports nothing");
    }
}

/// Lets the node go when the test is done with it, or has failed.
struct Held(Arc<Busy>);

impl Drop for Held {
    fn drop(&mut self) {
        let _held = self.0.held.lock().unwrap_or_else(PoisonError::into_inner);
        self.0.let_go.store(true, Ordering::SeqCst);
        self.0.changed.notify_all();
    }
}

/// A controller of the light.
struct Subscriber {
    controller: Box<dyn ControllerRunning>,
    node: Box<dyn Running>,
    _fixture: Fixture,
    id: NodeId,
}

impl Subscriber {
    /// A controller that commissions the light at `target` as `id`.
    fn new(id: NodeId, target: PairingTarget) -> Self {
        // Kept for the failure message of a step that does not end.
        capture();
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        block_on_within(controller.commission(target, id, accepting()), STEP_TIMEOUT)
            .expect("the light is commissioned");
        Self {
            controller,
            node,
            _fixture: fixture,
            id,
        }
    }

    /// Subscribes to the light's on/off attribute.
    fn subscribe(&self) -> SubscriptionId {
        let subscription = block_on_within(
            self.controller.subscribe(
                self.id,
                SubscribeRequest {
                    attributes: vec![
                        ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE).into(),
                    ],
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
        self.settle();
        subscription
    }

    fn next_event(&self, limit: Duration) -> Option<ControllerEvent> {
        let deadline = Instant::now() + limit;
        let mut event = pin!(self.controller.next_event());
        loop {
            let mut context = Context::from_waker(Waker::noop());
            if let Poll::Ready(event) = event.as_mut().poll(&mut context) {
                return event.ok();
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until the light and the controller have nothing left to say to each other.
    fn settle(&self) {
        while self.next_event(Duration::from_millis(500)).is_some() {}
    }

    /// Makes the controller too busy to answer the next report it gets. Whatever it was
    /// told before has to be taken from it first, see [`Self::settle`].
    fn busy_from_the_next_report(&self) -> Held {
        let busy = Arc::new(Busy::default());
        let waker = Waker::from(Arc::clone(&busy));
        let mut event = pin!(self.controller.next_event());
        assert!(
            event
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending(),
            "the controller has an event already"
        );
        Held(busy)
    }

    /// Waits until the light's on/off attribute is reported as `on`, and returns the
    /// subscription that reported it.
    fn reported(&self, on: bool) -> Option<SubscriptionId> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if let ControllerEvent::Report {
                subscription,
                attributes,
                ..
            } = self.next_event(left)?
                && attributes
                    .iter()
                    .any(|report| report.path == path && report.value() == Some(&Value::Bool(on)))
            {
                return Some(subscription);
            }
        }
        None
    }

    fn end(&self) {
        let _ = block_on_within(self.node.stop(), STEP_TIMEOUT);
    }
}

/// How many subscriptions the light has stored.
fn stored(storage: &MemoryStorage) -> usize {
    storage
        .keys()
        .into_iter()
        .filter(|key| {
            key.strip_prefix(KEY_PREFIX)
                .and_then(|key| key.parse::<u16>().ok())
                .is_some_and(|key| (SUBSCRIPTION_KEYS_START..0x1000).contains(&key))
        })
        .count()
}

/// Waits until the light has stored `count` subscriptions.
fn wait_until_stored(storage: &MemoryStorage, count: usize, limit: Duration) {
    let deadline = Instant::now() + limit;
    while stored(storage) != count {
        assert!(
            Instant::now() < deadline,
            "{} instead of {count} subscription(s) stored; the latest log lines:\n{}",
            stored(storage),
            capture().recent()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stops the light as a service is stopped, and checks that nobody has to wait for it.
fn stop_in_time(light: &Light) {
    let begun = Instant::now();
    light.stop_cleanly();
    let took = begun.elapsed();
    eprintln!("the light stopped after {took:?}");
    assert!(took < STOP_LIMIT, "the stop took {took:?}");
}

/// Stops the light, whose report `slow` has and does not answer, and expects `count`
/// subscriptions to be stored then; starts it again and expects it to report to `slow` under
/// `subscription`.
fn slow_subscriber_survives_the_stop(
    light: &Light,
    storage: &MemoryStorage,
    count: usize,
    (slow, held, subscription): (&Subscriber, Held, SubscriptionId),
) {
    stop_in_time(light);
    assert_eq!(
        stored(storage),
        count,
        "the light has forgotten a subscriber"
    );

    drop(held);
    slow.settle();
    light.set_on_off(!light.on_off());
    light.start_again();
    assert_eq!(
        slow.reported(light.on_off()),
        Some(subscription),
        "the subscription is not resumed"
    );
}

/// The report is under way when the light is stopped, and nothing else happens.
#[test]
fn a_stop_during_a_report_keeps_the_subscription() {
    let _recording = capture().record();
    let storage = Arc::new(MemoryStorage::new());
    let light = Light::on_one_port(Arc::clone(&storage) as Arc<dyn Storage>);
    let slow = Subscriber::new(NodeId::new(0xB33_0001), light.pairing_target());
    let subscription = slow.subscribe();
    wait_until_stored(&storage, 1, STEP_TIMEOUT);

    let held = slow.busy_from_the_next_report();
    light.set_on_off(!light.on_off());
    held.0.wait();
    slow_subscriber_survives_the_stop(&light, &storage, 1, (&slow, held, subscription));
    slow.end();
}

/// Another controller subscribes while the report is under way, so the light writes down its
/// subscriptions in the middle of it: the one it is reporting to is still one of them. That is
/// common after a restart of a bridge in a home with several controllers, where one takes long
/// for its first report while others come and go.
#[test]
fn a_stop_during_a_report_keeps_the_subscription_when_another_one_came_meanwhile() {
    let _recording = capture().record();
    let storage = Arc::new(MemoryStorage::new());
    let light = Light::on_one_port(Arc::clone(&storage) as Arc<dyn Storage>);
    let slow = Subscriber::new(NodeId::new(0xB33_0002), light.pairing_target());
    let window = block_on_within(
        slow.controller
            .open_commissioning_window(slow.id, MIN_WINDOW_TIMEOUT),
        STEP_TIMEOUT,
    )
    .expect("the light opens a window");
    let other = Subscriber::new(NodeId::new(0xB33_0003), PairingTarget::Code(window.qr_text));
    let subscription = slow.subscribe();
    wait_until_stored(&storage, 1, STEP_TIMEOUT);

    let held = slow.busy_from_the_next_report();
    light.set_on_off(!light.on_off());
    held.0.wait();
    other.subscribe();
    wait_until_stored(&storage, 2, Duration::from_secs(30));
    slow_subscriber_survives_the_stop(&light, &storage, 2, (&slow, held, subscription));
    other.end();
    slow.end();
}

/// A subscriber that is gone when the light comes back to it is given up while the light
/// runs, with what is stored of it, and a stop afterwards does not bring it back.
#[test]
fn a_subscriber_that_is_gone_is_still_forgotten() {
    let _recording = capture().record();
    let storage = Arc::new(MemoryStorage::new());
    let light = Light::on_one_port(Arc::clone(&storage) as Arc<dyn Storage>);
    let subscriber = Subscriber::new(NodeId::new(0xB33_0004), light.pairing_target());
    subscriber.subscribe();
    wait_until_stored(&storage, 1, STEP_TIMEOUT);

    light.kill();
    subscriber.end();
    light.start_again();
    wait_until_stored(&storage, 0, STEP_TIMEOUT);
    stop_in_time(&light);
    assert_eq!(stored(&storage), 0, "the light remembers who is gone");
}
