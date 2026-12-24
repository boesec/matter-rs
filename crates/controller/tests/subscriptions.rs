//! The subscription manager on the fake controller engine, with the fake's clock as the
//! manager's timer: every rule about time is checked exactly and takes no time.
//!
//! The bench polls the manager by hand. Time moves only in [`Bench::advance`], which stops at
//! every moment the manager waits for, so an attempt happens at exactly the time it is due.

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use matter_rs_controller::backoff::{MAX_WAIT_MS, RandomSource, resubscribe_delay};
use matter_rs_controller::subscription::MAX_INTERVAL_CEILING;
use matter_rs_controller::{
    Error, ManagerEvent, SubscriptionEvent, SubscriptionHandle, SubscriptionManager, Timer,
};
use matter_rs_engine::testing::{
    FakeCluster, FakeControllerEngine, FakeDevice, FakeDeviceConfig, LIVENESS_ALLOWANCE, block_on,
    light,
};
use matter_rs_engine::{
    AttestationPolicy, AttestationTrust, AttributeOutcome, AttributePath, BoxFuture, ClusterId,
    ConcreteAttributePath, ConcreteEventPath, ControllerCapabilities, ControllerEngine,
    ControllerEvent, ControllerIdentity, ControllerRunning, EventId, EventOutcome, EventPath,
    EventPriority, MemoryStorage, NodeId, PairingTarget, PeerStatus, StopReason, SubscribeRequest,
    SubscriptionLossCause, Value, VendorId,
};

const NODE: NodeId = NodeId::new(0x11);
const OTHER: NodeId = NodeId::new(0x22);
const ON_OFF: ConcreteAttributePath =
    ConcreteAttributePath::new(light::ENDPOINT, light::ON_OFF, light::ON_OFF_ATTRIBUTE);
const SWITCH: ClusterId = ClusterId::new(0x003B);
const PRESSED: EventId = EventId::new(0x01);
const PRESS: ConcreteEventPath = ConcreteEventPath {
    endpoint: light::ENDPOINT,
    cluster: SWITCH,
    event: PRESSED,
};
const SECOND: Duration = Duration::from_secs(1);
const MILLISECOND: Duration = Duration::from_millis(1);

/// A fixed sequence of random numbers, so that a test can compute the waits the manager
/// must use.
#[derive(Debug, Clone)]
struct Sequence(u32);

impl RandomSource for Sequence {
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }
}

const SEED: u32 = 0x5EED;

/// The fake engine's clock as the manager's timer.
struct Clock {
    fake: FakeControllerEngine,
    sleepers: Mutex<Vec<Waker>>,
}

impl Clock {
    fn wake(&self) {
        let sleepers =
            std::mem::take(&mut *self.sleepers.lock().unwrap_or_else(PoisonError::into_inner));
        for sleeper in sleepers {
            sleeper.wake();
        }
    }
}

impl Timer for Clock {
    fn now(&self) -> Duration {
        self.fake.now()
    }

    fn sleep_until(&self, moment: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::poll_fn(move |cx| {
            // Registered before the clock is read, so a move of the clock in between wakes.
            self.sleepers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(cx.waker().clone());
            if self.fake.now() >= moment {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }))
    }
}

/// A fake engine with a running controller, and its clock.
struct Bench {
    fake: FakeControllerEngine,
    controller: Box<dyn ControllerRunning>,
    clock: Clock,
}

type Manager<'a> = SubscriptionManager<'a, Sequence>;

/// An event with the time it was handed out at.
type Timed = (Duration, ManagerEvent);

impl Bench {
    fn new() -> Self {
        Self::with(FakeControllerEngine::new())
    }

    fn with(fake: FakeControllerEngine) -> Self {
        fake.start_node(Arc::new(MemoryStorage::new()))
            .expect("the node starts");
        let controller = block_on(fake.start_controller(
            ControllerIdentity {
                fabric_id: 1,
                node_id: NodeId::new(0x0001_B669),
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("test"),
            },
            AttestationTrust::default(),
        ))
        .expect("the controller starts");
        let clock = Clock {
            fake: fake.clone(),
            sleepers: Mutex::new(Vec::new()),
        };
        Self {
            fake,
            controller,
            clock,
        }
    }

    /// A commissioned light with a switch cluster that has an event.
    fn device(&self, node: NodeId, discriminator: u16) -> FakeDevice {
        let mut config = FakeDeviceConfig::light(discriminator);
        config.endpoints[1].clusters.push(FakeCluster {
            id: SWITCH,
            attributes: Vec::new(),
            commands: Vec::new(),
            events: vec![PRESSED],
        });
        let device = self.fake.add_device(config);
        block_on(self.controller.commission(
            PairingTarget::Code(device.manual_code()),
            node,
            AttestationPolicy::strict(),
        ))
        .expect("the device is commissioned");
        device
    }

    /// The manager; it takes over the engine's events, those of the commissionings included.
    fn manager(&self) -> Manager<'_> {
        let mut manager = SubscriptionManager::new(&*self.controller, &self.clock, Sequence(SEED));
        self.drain(&mut manager);
        manager
    }

    fn now(&self) -> Duration {
        self.fake.now()
    }

    /// Every event the manager has right now.
    fn drain(&self, manager: &mut Manager<'_>) -> Vec<Timed> {
        let mut events = Vec::new();
        let mut context = Context::from_waker(Waker::noop());
        while let Poll::Ready(event) = manager.poll_next(&mut context) {
            events.push((self.now(), event.expect("the manager runs")));
        }
        events
    }

    /// Moves the clock forward by `duration`, in steps of at most a second that stop at
    /// every moment the manager waits for, and returns what the manager handed out.
    fn advance(&self, manager: &mut Manager<'_>, duration: Duration) -> Vec<Timed> {
        let target = self.now() + duration;
        let mut events = self.drain(manager);
        while self.now() < target {
            let now = self.now();
            let mut step = target.min(now + SECOND);
            if let Some(deadline) = manager.next_deadline()
                && deadline > now
            {
                step = step.min(deadline);
            }
            self.fake.advance(step - now);
            self.clock.wake();
            events.extend(self.drain(manager));
        }
        events
    }
}

fn request(max_interval: u64) -> SubscribeRequest {
    SubscribeRequest {
        attributes: vec![ON_OFF.into()],
        events: vec![EventPath::ALL],
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(max_interval),
        event_min: None,
        keep_subscriptions: true,
    }
}

/// The events of `handle` among `events`; any event of another handle fails the test.
fn of_handle(events: &[Timed], handle: SubscriptionHandle) -> Vec<SubscriptionEvent> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            ManagerEvent::Subscription { handle: of, event } => {
                assert_eq!(*of, handle, "an event of a handle nobody asked for");
                Some(event.clone())
            }
            ManagerEvent::Engine(_) => None,
        })
        .collect()
}

fn any_handle(events: &[Timed]) -> Vec<(SubscriptionHandle, SubscriptionEvent)> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            ManagerEvent::Subscription { handle, event } => Some((*handle, event.clone())),
            ManagerEvent::Engine(_) => None,
        })
        .collect()
}

/// The event numbers the reports among `events` carry, in order.
fn event_numbers(events: &[SubscriptionEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            SubscriptionEvent::Report { events, .. } => Some(events),
            _ => None,
        })
        .flatten()
        .filter_map(|report| match &report.outcome {
            EventOutcome::Event(record) => Some(record.number),
            EventOutcome::Status(_) => None,
        })
        .collect()
}

/// The values of `OnOff` the reports among `events` carry, in order.
fn on_off_values(events: &[SubscriptionEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event {
            SubscriptionEvent::Report { attributes, .. } => Some(attributes),
            _ => None,
        })
        .flatten()
        .filter_map(|report| match &report.outcome {
            AttributeOutcome::Value {
                value: Value::Bool(on),
                ..
            } if report.path == ON_OFF => Some(*on),
            _ => None,
        })
        .collect()
}

fn established(max_interval: u64) -> SubscriptionEvent {
    SubscriptionEvent::Established {
        max_interval: Duration::from_secs(max_interval),
    }
}

/// Subscribes and takes the handle through its first establishment.
fn subscribed(bench: &Bench, manager: &mut Manager<'_>, node: NodeId) -> SubscriptionHandle {
    let handle = manager.subscribe(node, request(60)).unwrap();
    let events = of_handle(&bench.drain(manager), handle);
    assert_eq!(on_off_values(&events), [false], "the primed value");
    assert_eq!(events.last(), Some(&established(60)));
    handle
}

#[test]
fn a_new_handle_primes_then_is_established_and_follows_changes() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = manager.subscribe(NODE, request(60)).unwrap();
    assert!(!manager.info(handle).unwrap().established);

    let events = of_handle(&bench.drain(&mut manager), handle);
    assert!(matches!(events[0], SubscriptionEvent::Report { .. }));
    assert_eq!(events[1], established(60));
    assert_eq!(events.len(), 2);
    let info = manager.info(handle).unwrap();
    assert!(info.established && info.reachable);
    assert_eq!(info.node, NODE);

    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(on_off_values(&events), [true]);
    assert_eq!(manager.handles().collect::<Vec<_>>(), [handle]);
}

#[test]
fn the_loss_fires_at_the_maximum_interval_plus_the_allowance_and_not_before() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    let subscribed_at = bench.now();

    // The device forgets the subscription and goes silent; its last report was the priming.
    device.restart();
    device.go_offline();
    let silence = Duration::from_secs(60) + LIVENESS_ALLOWANCE;
    let before = bench.advance(&mut manager, silence - MILLISECOND);
    assert_eq!(
        of_handle(&before, handle),
        [],
        "nothing before the deadline"
    );
    assert!(manager.info(handle).unwrap().established);

    let after = bench.advance(&mut manager, MILLISECOND);
    assert_eq!(bench.now(), subscribed_at + silence);
    let events = of_handle(&after, handle);
    assert_eq!(
        events[0],
        SubscriptionEvent::Lost {
            cause: SubscriptionLossCause::LivenessTimeout
        }
    );
    assert!(after.iter().all(|(at, _)| *at == subscribed_at + silence));
    assert!(!manager.info(handle).unwrap().established);
}

#[test]
fn a_lost_subscription_continues_on_the_same_handle() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);

    // The device restarts: it forgets the subscription, which the engine notices by its
    // liveness.
    device.restart();
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    let events = bench.advance(&mut manager, Duration::from_secs(70));
    let of = of_handle(&events, handle);
    assert_eq!(
        of[..2],
        [
            SubscriptionEvent::Lost {
                cause: SubscriptionLossCause::LivenessTimeout
            },
            SubscriptionEvent::Resubscribing {
                attempt: 0,
                wait: Duration::ZERO
            },
        ]
    );
    assert_eq!(on_off_values(&of), [true], "primed with the value of today");
    assert_eq!(of.last(), Some(&established(60)));
    assert_eq!(of.len(), 4, "lost, resubscribing, report, established");
    // One handle before and after, and one subscription on the engine.
    assert_eq!(manager.handles().collect::<Vec<_>>(), [handle]);
    assert_eq!(bench.fake.subscription_count(), 1);
    assert_eq!(device.subscription_count(), 1);

    // Reports go on, on the same handle.
    device.set_attribute(ON_OFF, Value::Bool(false)).unwrap();
    assert_eq!(
        on_off_values(&of_handle(&bench.drain(&mut manager), handle)),
        [false]
    );
}

#[test]
fn every_cause_of_a_loss_leads_to_a_new_subscription() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    let ended = PeerStatus::new(0x7D);

    device.drop_sessions();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(
        events[0],
        SubscriptionEvent::Lost {
            cause: SubscriptionLossCause::SessionLost
        }
    );
    assert_eq!(events.last(), Some(&established(60)));

    device.end_subscriptions(ended);
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(
        events[0],
        SubscriptionEvent::Lost {
            cause: SubscriptionLossCause::Peer(ended)
        }
    );
    assert_eq!(events.last(), Some(&established(60)));
    assert_eq!(bench.fake.subscription_count(), 1);
}

#[test]
fn a_device_that_repeats_events_delivers_each_once() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    // The device primes every subscription with all it has, whatever it is asked for.
    device.set_repeats_events(true);
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(1))
        .unwrap();
    let mut manager = bench.manager();
    let handle = manager.subscribe(NODE, request(60)).unwrap();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(event_numbers(&events), [1]);
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(2))
        .unwrap();
    assert_eq!(
        event_numbers(&of_handle(&bench.drain(&mut manager), handle)),
        [2]
    );
    assert_eq!(manager.info(handle).unwrap().watermark, Some(2));

    for round in 0..3_u8 {
        device.drop_sessions();
        let events = of_handle(&bench.drain(&mut manager), handle);
        assert_eq!(events.last(), Some(&established(60)), "round {round}");
        assert_eq!(event_numbers(&events), [], "nothing is delivered again");
    }
    // What happened while the subscription was gone comes once, with the next priming.
    device.go_offline();
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(3))
        .unwrap();
    device.drop_sessions();
    bench.drain(&mut manager);
    device.go_online();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(event_numbers(&events), [3]);
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(4))
        .unwrap();
    assert_eq!(
        event_numbers(&of_handle(&bench.drain(&mut manager), handle)),
        [4]
    );
}

#[test]
fn a_device_that_honours_the_watermark_is_asked_from_it() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    for press in 1..=3 {
        device
            .emit_event(PRESS, EventPriority::Info, Value::U8(press))
            .unwrap();
    }
    let mut manager = bench.manager();
    let handle = manager.subscribe(NODE, request(60)).unwrap();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(event_numbers(&events), [1, 2, 3]);

    device.drop_sessions();
    let events = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(events.last(), Some(&established(60)));
    // The device was asked for events from 4 on and has none: the priming has no events.
    assert_eq!(event_numbers(&events), []);
}

#[test]
fn a_device_that_stays_away_is_retried_by_the_schedule_without_end() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    device.go_offline();

    // The loss, by liveness. Then the attempts: index 0 at once, each later one after the
    // wait of the schedule, drawn from the same sequence the manager draws from.
    let mut random = Sequence(SEED);
    let cap = Duration::from_millis(u64::from(MAX_WAIT_MS));
    let events = bench.advance(&mut manager, Duration::from_secs(60) + LIVENESS_ALLOWANCE);
    let mut log = events;
    const LAST: u32 = 20;
    let mut waits = Vec::new();
    for retry in 0..=LAST {
        let wait = resubscribe_delay(retry, &mut random, Duration::ZERO);
        assert!(wait < cap);
        waits.push(wait);
    }
    // Enough time for every attempt up to the last index.
    let total: Duration = waits.iter().sum();
    log.extend(bench.advance(&mut manager, total));

    let lost_at = log
        .iter()
        .find(|(_, event)| {
            matches!(
                event,
                ManagerEvent::Subscription {
                    event: SubscriptionEvent::Lost { .. },
                    ..
                }
            )
        })
        .map(|(at, _)| *at)
        .expect("the subscription is lost");
    let mut due = lost_at;
    for (retry, wait) in (0..=LAST).zip(&waits) {
        due += *wait;
        let planned = log.iter().any(|(_, event)| {
            *event
                == ManagerEvent::Subscription {
                    handle,
                    event: SubscriptionEvent::Resubscribing {
                        attempt: retry,
                        wait: *wait,
                    },
                }
        });
        assert!(
            planned,
            "attempt {retry} is planned with the schedule's wait"
        );
        let failed_at: Vec<Duration> = log
            .iter()
            .filter(|(_, event)| {
                matches!(
                    event,
                    ManagerEvent::Subscription {
                        event: SubscriptionEvent::AttemptFailed { attempt, .. },
                        ..
                    } if *attempt == retry
                )
            })
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(
            failed_at,
            [due],
            "attempt {retry} runs when it is due, once"
        );
    }
    // Beyond index 14 the wait stays in the capped window instead of growing.
    for wait in &waits[15..] {
        assert!(*wait >= cap * 30 / 100 && *wait < cap);
    }
    assert_eq!(waits[0], Duration::ZERO);

    let of = of_handle(&log, handle);
    let count = |wanted: &SubscriptionEvent| of.iter().filter(|event| *event == wanted).count();
    assert_eq!(count(&SubscriptionEvent::Unreachable), 1);
    assert_eq!(count(&SubscriptionEvent::Reachable), 0);
    assert!(!manager.info(handle).unwrap().reachable);

    // The device returns: the next attempt succeeds, on the same handle.
    device.go_online();
    let back = of_handle(&bench.drain(&mut manager), handle);
    assert_eq!(
        back[back.len() - 2..],
        [established(60), SubscriptionEvent::Reachable]
    );
    assert_eq!(
        back.iter()
            .filter(|event| **event == SubscriptionEvent::Reachable)
            .count(),
        1
    );
    assert!(manager.info(handle).unwrap().reachable);
    assert_eq!(bench.fake.subscription_count(), 1);
}

#[test]
fn an_announcement_while_waiting_starts_the_attempt_at_once() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    device.go_offline();
    // Lost, and far enough into the schedule for waits of minutes.
    bench.advance(&mut manager, Duration::from_secs(900));
    let deadline = manager.next_deadline().expect("an attempt waits");
    let now = bench.now();
    assert!(
        deadline > now + SECOND,
        "the next attempt is not due for a while"
    );

    // The device is back and announces itself: no time passes until it is subscribed.
    device.go_online();
    let events = bench.drain(&mut manager);
    assert!(events.iter().all(|(at, _)| *at == now));
    assert!(events.contains(&(
        now,
        ManagerEvent::Engine(ControllerEvent::NodeAnnounced { node: NODE })
    )));
    let of = of_handle(&events, handle);
    assert_eq!(
        of[of.len() - 2..],
        [established(60), SubscriptionEvent::Reachable]
    );
    assert_eq!(manager.next_deadline(), None);
}

#[test]
fn an_announcement_while_established_changes_nothing() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);

    device.announce();
    let events = bench.advance(&mut manager, Duration::from_secs(30));
    assert_eq!(
        events.iter().map(|(_, event)| event).collect::<Vec<_>>(),
        [&ManagerEvent::Engine(ControllerEvent::NodeAnnounced {
            node: NODE
        })],
        "the announcement is handed on and nothing else happens"
    );
    assert!(manager.info(handle).unwrap().established);
    assert_eq!(bench.fake.subscription_count(), 1);
    assert_eq!(device.subscription_count(), 1);
}

#[test]
fn the_maximum_interval_is_capped_at_the_ceiling() {
    let bench = Bench::new();
    let _device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    assert_eq!(MAX_INTERVAL_CEILING, Duration::from_secs(300));
    // The fake device agrees to what it is asked for.
    for (asked, agreed) in [(3600, 300), (301, 300), (300, 300), (120, 120), (2, 2)] {
        let handle = manager.subscribe(NODE, request(asked)).unwrap();
        let events = of_handle(&bench.drain(&mut manager), handle);
        assert_eq!(events.last(), Some(&established(agreed)), "asked {asked}");
        manager.unsubscribe(handle).unwrap();
    }
}

#[test]
fn unsubscribing_an_established_handle_ends_it_on_the_engine() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();

    // The report of the change is waiting in the engine; it is not delivered any more.
    manager.unsubscribe(handle).unwrap();
    assert_eq!(any_handle(&bench.drain(&mut manager)), []);
    assert_eq!(bench.fake.subscription_count(), 0);
    device.set_attribute(ON_OFF, Value::Bool(false)).unwrap();
    device.restart();
    assert_eq!(
        any_handle(&bench.advance(&mut manager, Duration::from_secs(7000))),
        []
    );
    assert_eq!(manager.info(handle), None);
    assert_eq!(
        manager.unsubscribe(handle),
        Err(Error::UnknownSubscriptionHandle(handle))
    );
}

#[test]
fn unsubscribing_a_waiting_handle_stops_its_timer_and_its_attempts() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = subscribed(&bench, &mut manager, NODE);
    device.go_offline();
    bench.advance(&mut manager, Duration::from_secs(200));
    assert!(manager.next_deadline().is_some(), "an attempt waits");

    manager.unsubscribe(handle).unwrap();
    assert_eq!(manager.next_deadline(), None);
    // Not even the device's return brings an attempt.
    device.go_online();
    let events = bench.advance(&mut manager, Duration::from_secs(7000));
    assert_eq!(any_handle(&events), []);
    assert_eq!(bench.fake.subscription_count(), 0);
}

#[test]
fn unsubscribing_while_an_attempt_is_in_flight_ends_what_the_attempt_brings() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    device.set_response_delay(Duration::from_secs(5));
    let handle = manager.subscribe(NODE, request(60)).unwrap();
    assert_eq!(bench.advance(&mut manager, Duration::from_secs(2)), []);
    assert_eq!(
        bench.fake.subscription_count(),
        0,
        "still being established"
    );

    manager.unsubscribe(handle).unwrap();
    // The device answers: the subscription it made is ended, and nobody hears of it.
    let events = bench.advance(&mut manager, Duration::from_secs(10));
    assert_eq!(events, []);
    assert_eq!(bench.fake.subscription_count(), 0);
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    assert_eq!(bench.advance(&mut manager, Duration::from_secs(7000)), []);
}

#[test]
fn a_node_that_does_not_answer_delays_no_other_node() {
    let bench = Bench::new();
    let slow = bench.device(NODE, 3840);
    let healthy = bench.device(OTHER, 3841);
    let mut manager = bench.manager();
    // The first node takes an hour to answer anything.
    slow.set_response_delay(Duration::from_secs(3600));
    let stuck = manager.subscribe(NODE, request(60)).unwrap();
    let handle = manager.subscribe(OTHER, request(60)).unwrap();

    // The second node is subscribed, loses and regains its subscription and reports, all
    // without a moment passing, while the first node's attempt is in flight.
    let start = bench.now();
    let events = any_handle(&bench.drain(&mut manager));
    assert_eq!(events.last(), Some(&(handle, established(60))));
    healthy.drop_sessions();
    healthy.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    let events = bench.drain(&mut manager);
    assert_eq!(any_handle(&events).last(), Some(&(handle, established(60))));
    assert_eq!(bench.now(), start);
    assert!(
        any_handle(&events).iter().all(|(of, _)| *of == handle),
        "the first node's handle has said nothing"
    );
    assert!(!manager.info(stuck).unwrap().established);

    // A node that fails outright and waits for its next attempt holds nobody up either.
    slow.set_response_delay(Duration::ZERO);
    slow.go_offline();
    bench.advance(&mut manager, Duration::from_secs(3600));
    assert!(!manager.info(stuck).unwrap().reachable);
    let now = bench.now();
    assert!(manager.next_deadline().is_some_and(|due| due > now));
    healthy.end_subscriptions(PeerStatus::new(0x7D));
    let events = bench.drain(&mut manager);
    assert_eq!(any_handle(&events).last(), Some(&(handle, established(60))));
    assert!(events.iter().all(|(at, _)| *at == now));
}

#[test]
fn engine_events_that_are_not_the_managers_are_handed_on_and_the_stop_ends_it() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = SubscriptionManager::new(&*bench.controller, &bench.clock, Sequence(SEED));
    // The events of the commissioning were waiting in the engine.
    let events = bench.drain(&mut manager);
    assert!(!events.is_empty());
    assert!(events.iter().all(|(_, event)| matches!(
        event,
        ManagerEvent::Engine(ControllerEvent::CommissioningStep { .. })
    )));

    let handle = subscribed(&bench, &mut manager, NODE);
    block_on(bench.controller.stop()).unwrap();
    assert_eq!(
        bench
            .drain_until_end(&mut manager)
            .iter()
            .map(|(_, event)| event.clone())
            .collect::<Vec<_>>(),
        [ManagerEvent::Engine(ControllerEvent::Stopped(
            StopReason::Requested
        ))]
    );
    assert_eq!(manager.info(handle), None);
    assert_eq!(manager.next_deadline(), None);
    assert_eq!(
        manager.subscribe(NODE, request(60)),
        Err(Error::Engine(matter_rs_engine::Error::NotRunning))
    );
    drop(device);
}

impl Bench {
    /// Every event up to the end of the manager's stream, which must be the engine's
    /// `NotRunning`.
    fn drain_until_end(&self, manager: &mut Manager<'_>) -> Vec<Timed> {
        let mut events = Vec::new();
        let mut context = Context::from_waker(Waker::noop());
        loop {
            match manager.poll_next(&mut context) {
                Poll::Ready(Ok(event)) => events.push((self.now(), event)),
                Poll::Ready(Err(error)) => {
                    assert_eq!(error, Error::Engine(matter_rs_engine::Error::NotRunning));
                    // And it stays that way.
                    assert!(matches!(
                        manager.poll_next(&mut context),
                        Poll::Ready(Err(_))
                    ));
                    return events;
                }
                Poll::Pending => panic!("the manager's stream did not end"),
            }
        }
    }
}

#[test]
fn requests_the_engine_cannot_take_are_refused_at_once() {
    let capabilities = ControllerCapabilities {
        max_paths_per_request: Some(2),
        ..ControllerCapabilities::unbounded()
    };
    let bench = Bench::with(FakeControllerEngine::with_capabilities(capabilities));
    let _device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let mut too_many = request(60);
    too_many.attributes.push(AttributePath::ALL);
    assert!(matches!(
        manager.subscribe(NODE, too_many),
        Err(Error::Engine(
            matter_rs_engine::Error::CapacityExceeded { .. }
        ))
    ));
    let mut nothing = request(60);
    nothing.attributes.clear();
    nothing.events.clear();
    assert!(matches!(
        manager.subscribe(NODE, nothing),
        Err(Error::Engine(
            matter_rs_engine::Error::InvalidRequest { .. }
        ))
    ));
    assert_eq!(manager.handles().count(), 0);
    assert_eq!(bench.advance(&mut manager, Duration::from_secs(60)), []);
}

/// The manager under a real executor: a consumer thread awaits [`SubscriptionManager::next`]
/// while this thread moves the clock. The consumer is woken by the manager's sleep and by the
/// engine's events alone; a wake-up that was not registered would leave it parked.
#[test]
fn a_consumer_that_awaits_next_is_woken_by_the_timer_and_by_the_engine() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    device.go_offline();
    let retried = AtomicBool::new(false);
    let done = AtomicBool::new(false);

    std::thread::scope(|scope| {
        let consumer = scope.spawn(|| {
            let mut manager = bench.manager();
            let handle = manager.subscribe(NODE, request(60)).unwrap();
            let mut seen = Vec::new();
            loop {
                let event = block_on(pin!(manager.next())).expect("the manager runs");
                let ManagerEvent::Subscription { handle: of, event } = event else {
                    continue;
                };
                assert_eq!(of, handle);
                match event {
                    // Two waits of the schedule have passed: the timer woke the consumer.
                    SubscriptionEvent::AttemptFailed { attempt: 2, .. } => {
                        retried.store(true, Ordering::SeqCst);
                    }
                    SubscriptionEvent::Reachable => {
                        done.store(true, Ordering::SeqCst);
                        return seen;
                    }
                    _ => {}
                }
                seen.push(event);
            }
        });

        // Time passes for as long as the consumer needs it; the bound only ends a test whose
        // consumer is never woken.
        let started = Instant::now();
        let mut back = false;
        while !done.load(Ordering::SeqCst) {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the consumer was not woken"
            );
            if retried.load(Ordering::SeqCst) && !back {
                back = true;
                // The engine's announcement wakes the consumer for the attempt that succeeds.
                device.go_online();
            }
            bench.fake.advance(Duration::from_millis(100));
            bench.clock.wake();
            std::thread::yield_now();
        }
        let seen = consumer.join().expect("the consumer ends");
        assert_eq!(
            seen.first(),
            Some(&SubscriptionEvent::AttemptFailed {
                attempt: 0,
                error: matter_rs_engine::Error::NodeUnreachable(NODE),
            })
        );
        assert_eq!(seen.last(), Some(&established(60)));
    });
}

/// `next` hands out a future that can be dropped without losing anything: what the manager
/// had taken in before is delivered by the next call.
#[test]
fn dropping_the_future_of_next_loses_nothing() {
    let bench = Bench::new();
    let device = bench.device(NODE, 3840);
    let mut manager = bench.manager();
    let handle = manager.subscribe(NODE, request(60)).unwrap();
    let mut context = Context::from_waker(Waker::noop());
    let mut seen = Vec::new();
    for round in 0..4 {
        // A fresh future each time, polled once and dropped.
        let mut next = pin!(manager.next());
        if let Poll::Ready(event) = next.as_mut().poll(&mut context) {
            seen.push(event.unwrap());
        }
        if round == 1 {
            device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
        }
    }
    let events: Vec<SubscriptionEvent> = seen
        .into_iter()
        .map(|event| match event {
            ManagerEvent::Subscription { handle: of, event } if of == handle => event,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(on_off_values(&events), [false, true]);
    assert_eq!(events[1], established(60));
    assert_eq!(events.len(), 3);
}
