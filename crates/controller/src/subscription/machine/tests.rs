//! Tests of the state machine alone: every input is passed in by hand, so each rule is
//! checked exactly and without an engine.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, AttributeReport, ClusterId,
    ConcreteAttributePath, ConcreteEventPath, ControllerEvent, EndpointId, EventId, EventOutcome,
    EventPath, EventPriority, EventRecord, EventReport, EventTimestamp, NodeId, PeerStatus, Status,
    StopReason, SubscribeRequest, SubscriptionId, SubscriptionLossCause, Value,
};

use super::{Action, AttemptId, SubscriptionMachine};
use crate::backoff::{MAX_WAIT_MS, RandomSource, resubscribe_delay, resubscribe_window};
use crate::error::Error;
use crate::subscription::{
    MAX_INTERVAL_CEILING, ManagerEvent, SubscriptionEvent, SubscriptionHandle,
};

type EngineError = matter_rs_engine::Error;

const NODE: NodeId = NodeId::new(0x11);
const OTHER: NodeId = NodeId::new(0x22);
const T0: Duration = Duration::from_secs(1000);

/// A fixed sequence of random numbers: the same seed gives the same sequence, so a test can
/// compute the waits the machine must use.
#[derive(Debug, Clone)]
struct Sequence(u32);

impl RandomSource for Sequence {
    fn next_u32(&mut self) -> u32 {
        // A linear congruential generator (Numerical Recipes); spread is all that matters.
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }
}

fn machine() -> SubscriptionMachine<Sequence> {
    SubscriptionMachine::new(Sequence(7))
}

fn request(max_interval: u64) -> SubscribeRequest {
    SubscribeRequest {
        attributes: vec![AttributePath::ALL],
        events: vec![EventPath::ALL],
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(max_interval),
        event_min: None,
        keep_subscriptions: true,
    }
}

fn on_off() -> ConcreteAttributePath {
    ConcreteAttributePath::new(EndpointId::new(1), ClusterId::new(6), AttributeId::new(0))
}

fn attribute(on: bool) -> AttributeReport {
    AttributeReport {
        path: on_off(),
        outcome: AttributeOutcome::Value {
            value: Value::Bool(on),
            data_version: 1,
        },
    }
}

fn event(number: u64) -> EventReport {
    EventReport {
        path: ConcreteEventPath {
            endpoint: EndpointId::new(0),
            cluster: ClusterId::new(0x28),
            event: EventId::new(0),
        },
        outcome: EventOutcome::Event(EventRecord {
            number,
            priority: EventPriority::Info,
            timestamp: EventTimestamp::System(number),
            payload: Value::Null,
        }),
    }
}

fn report(subscription: u64, node: NodeId, events: Vec<EventReport>) -> ControllerEvent {
    ControllerEvent::Report {
        subscription: SubscriptionId::new(subscription),
        node,
        attributes: Vec::new(),
        events,
    }
}

fn established(subscription: u64, node: NodeId) -> ControllerEvent {
    ControllerEvent::SubscriptionEstablished {
        subscription: SubscriptionId::new(subscription),
        node,
        max_interval: Duration::from_secs(60),
    }
}

fn lost(subscription: u64, node: NodeId) -> ControllerEvent {
    ControllerEvent::SubscriptionLost {
        subscription: SubscriptionId::new(subscription),
        node,
        cause: SubscriptionLossCause::LivenessTimeout,
    }
}

fn unreachable() -> EngineError {
    EngineError::NodeUnreachable(NODE)
}

/// The one subscribe action that is due at `now`.
fn attempt(
    machine: &mut SubscriptionMachine<Sequence>,
    now: Duration,
) -> (AttemptId, NodeId, SubscribeRequest) {
    match machine.poll_action(now) {
        Some(Action::Subscribe {
            attempt,
            node,
            request,
        }) => (attempt, node, request),
        other => panic!("expected a subscribe action, got {other:?}"),
    }
}

/// Every event that is ready, those of handles as `(handle, event)`.
fn drain(machine: &mut SubscriptionMachine<Sequence>) -> Vec<ManagerEvent> {
    core::iter::from_fn(|| machine.poll_event()).collect()
}

fn of_handle(events: Vec<ManagerEvent>, handle: SubscriptionHandle) -> Vec<SubscriptionEvent> {
    events
        .into_iter()
        .map(|event| match event {
            ManagerEvent::Subscription { handle: of, event } => {
                assert_eq!(of, handle, "an event of another handle");
                event
            }
            ManagerEvent::Engine(event) => panic!("unexpected engine event {event:?}"),
        })
        .collect()
}

/// A handle on [`NODE`] that is established as the engine's subscription `subscription`.
fn established_handle(
    machine: &mut SubscriptionMachine<Sequence>,
    subscription: u64,
) -> SubscriptionHandle {
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (attempt, ..) = attempt(machine, T0);
    machine.attempt_succeeded(T0, attempt, SubscriptionId::new(subscription));
    machine.handle_event(T0, established(subscription, NODE));
    drain(machine);
    handle
}

#[test]
fn waits_equal_the_schedule_for_every_retry_index_and_stay_capped() {
    let mut machine = machine();
    // The same sequence the machine draws from.
    let mut expected_random = Sequence(7);
    let handle = established_handle(&mut machine, 1);
    let mut now = T0;
    machine.handle_event(now, lost(1, NODE));

    let cap = Duration::from_millis(u64::from(MAX_WAIT_MS));
    for retry in 0..=40_u32 {
        let expected = resubscribe_delay(retry, &mut expected_random, Duration::ZERO);
        let events = of_handle(drain(&mut machine), handle);
        assert_eq!(
            events.last(),
            Some(&SubscriptionEvent::Resubscribing {
                attempt: retry,
                wait: expected
            }),
            "retry index {retry}"
        );
        assert_eq!(machine.next_deadline(), Some(now + expected));
        assert!(expected < cap, "the wait of index {retry} is below the cap");
        if retry > 14 {
            assert_eq!(resubscribe_window(retry).max, cap);
            assert!(expected >= cap * 30 / 100);
        }
        if !expected.is_zero() {
            // Not a millisecond early.
            let early = now + expected - Duration::from_millis(1);
            assert_eq!(machine.poll_action(early), None, "retry index {retry}");
        }
        now += expected;
        let (attempt, ..) = attempt(&mut machine, now);
        assert_eq!(machine.next_deadline(), None, "no timer while attempting");
        machine.attempt_failed(now, attempt, unreachable(), Duration::ZERO);
    }
}

#[test]
fn the_retry_index_starts_again_with_every_establishment() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, lost(1, NODE));
    let (first, ..) = attempt(&mut machine, T0);
    machine.attempt_failed(T0, first, unreachable(), Duration::ZERO);
    let wait = machine.next_deadline().unwrap();
    let (second, ..) = attempt(&mut machine, wait);
    machine.attempt_succeeded(wait, second, SubscriptionId::new(2));
    machine.handle_event(wait, established(2, NODE));
    drain(&mut machine);

    machine.handle_event(wait, lost(2, NODE));
    assert_eq!(
        of_handle(drain(&mut machine), handle),
        vec![
            SubscriptionEvent::Lost {
                cause: SubscriptionLossCause::LivenessTimeout
            },
            SubscriptionEvent::Resubscribing {
                attempt: 0,
                wait: Duration::ZERO
            },
        ]
    );
    assert_eq!(machine.next_deadline(), Some(wait));
}

#[test]
fn a_busy_devices_minimum_wait_is_a_floor_for_the_next_attempt() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, ..) = attempt(&mut machine, T0);
    // Index 1 waits between 3 s and 10 s on its own.
    let busy = Duration::from_secs(45);
    machine.attempt_failed(
        T0,
        first,
        EngineError::InteractionRefused {
            node: NODE,
            status: Status::Busy.into(),
        },
        busy,
    );
    assert_eq!(machine.next_deadline(), Some(T0 + busy));
    let events = of_handle(drain(&mut machine), handle);
    assert_eq!(
        events.last(),
        Some(&SubscriptionEvent::Resubscribing {
            attempt: 1,
            wait: busy
        })
    );
    assert_eq!(
        machine.poll_action(T0 + busy - Duration::from_millis(1)),
        None
    );
    let (second, ..) = attempt(&mut machine, T0 + busy);
    // A minimum below the schedule's own wait changes nothing.
    machine.attempt_failed(T0 + busy, second, unreachable(), Duration::from_millis(1));
    let wait = machine.next_deadline().unwrap() - (T0 + busy);
    assert!(wait >= resubscribe_window(2).min && wait < resubscribe_window(2).max);
}

#[test]
fn events_are_delivered_once_and_asked_for_from_the_watermark() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, _, asked) = attempt(&mut machine, T0);
    assert_eq!(asked.event_min, None, "nothing delivered yet");
    machine.attempt_succeeded(T0, first, SubscriptionId::new(1));
    machine.handle_event(T0, report(1, NODE, vec![event(3), event(4)]));
    machine.handle_event(T0, established(1, NODE));
    machine.handle_event(T0, report(1, NODE, vec![event(5)]));
    assert_eq!(machine.info(handle).unwrap().watermark, Some(5));
    drain(&mut machine);

    machine.handle_event(T0, lost(1, NODE));
    let (second, _, asked) = attempt(&mut machine, T0);
    assert_eq!(asked.event_min, Some(6), "the watermark plus one");
    machine.attempt_succeeded(T0, second, SubscriptionId::new(2));
    drain(&mut machine);

    // The device repeats what it has, whatever it was asked for.
    machine.handle_event(
        T0,
        report(2, NODE, vec![event(3), event(4), event(5), event(6)]),
    );
    assert_eq!(
        of_handle(drain(&mut machine), handle),
        vec![SubscriptionEvent::Report {
            attributes: vec![],
            events: vec![event(6)]
        }]
    );
    // A report that repeats only is no report at all.
    machine.handle_event(T0, report(2, NODE, vec![event(5), event(6)]));
    assert_eq!(drain(&mut machine), vec![]);
    // Attributes come through whatever the events are, and a status has no number.
    let status = EventReport {
        outcome: EventOutcome::Status(PeerStatus::new(0x7E)),
        ..event(0)
    };
    machine.handle_event(
        T0,
        ControllerEvent::Report {
            subscription: SubscriptionId::new(2),
            node: NODE,
            attributes: vec![attribute(true)],
            events: vec![event(6), status.clone()],
        },
    );
    assert_eq!(
        of_handle(drain(&mut machine), handle),
        vec![SubscriptionEvent::Report {
            attributes: vec![attribute(true)],
            events: vec![status]
        }]
    );
    assert_eq!(machine.info(handle).unwrap().watermark, Some(6));
}

#[test]
fn the_requests_event_minimum_is_where_the_watermark_starts() {
    let mut machine = machine();
    let handle = machine
        .subscribe(
            T0,
            NODE,
            SubscribeRequest {
                event_min: Some(10),
                ..request(60)
            },
        )
        .unwrap();
    let (first, _, asked) = attempt(&mut machine, T0);
    assert_eq!(asked.event_min, Some(10));
    machine.attempt_succeeded(T0, first, SubscriptionId::new(1));
    machine.handle_event(T0, report(1, NODE, vec![event(9), event(10)]));
    assert_eq!(
        of_handle(drain(&mut machine), handle),
        vec![SubscriptionEvent::Report {
            attributes: vec![],
            events: vec![event(10)]
        }]
    );
    // A minimum of zero excludes nothing.
    let all = machine
        .subscribe(
            T0,
            OTHER,
            SubscribeRequest {
                event_min: Some(0),
                ..request(60)
            },
        )
        .unwrap();
    assert_eq!(machine.info(all).unwrap().watermark, None);
}

#[test]
fn a_maximum_interval_above_the_ceiling_is_lowered_and_a_lower_one_kept() {
    assert_eq!(MAX_INTERVAL_CEILING, Duration::from_secs(300));
    for (asked, used) in [(301, 300), (3600, 300), (300, 300), (299, 299), (5, 5)] {
        let mut machine = machine();
        machine.subscribe(T0, NODE, request(asked)).unwrap();
        let (_, _, sent) = attempt(&mut machine, T0);
        assert_eq!(
            sent.max_interval,
            Duration::from_secs(used),
            "asked {asked}"
        );
    }
    // A minimum interval that the lowered maximum would fall below comes down with it.
    let mut machine = machine();
    machine
        .subscribe(
            T0,
            NODE,
            SubscribeRequest {
                min_interval: Duration::from_secs(400),
                ..request(600)
            },
        )
        .unwrap();
    let (_, _, sent) = attempt(&mut machine, T0);
    assert_eq!(sent.min_interval, Duration::from_secs(300));
    assert_eq!(sent.max_interval, Duration::from_secs(300));
}

#[test]
fn requests_that_can_never_succeed_are_refused_at_once() {
    let mut machine = machine();
    let nothing = SubscribeRequest {
        attributes: vec![],
        events: vec![],
        ..request(60)
    };
    let backwards = SubscribeRequest {
        min_interval: Duration::from_secs(61),
        ..request(60)
    };
    for bad in [nothing, backwards] {
        assert!(matches!(
            machine.subscribe(T0, NODE, bad),
            Err(Error::Engine(EngineError::InvalidRequest { .. }))
        ));
    }
    assert_eq!(machine.handles().count(), 0);
    assert_eq!(machine.poll_action(T0), None);
}

#[test]
fn an_announcement_starts_a_waiting_attempt_at_once_and_changes_nothing_else() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, ..) = attempt(&mut machine, T0);
    let announced = ControllerEvent::NodeAnnounced { node: NODE };

    // While the attempt is in flight: nothing.
    machine.handle_event(T0, announced.clone());
    assert_eq!(machine.poll_action(T0), None);
    machine.attempt_failed(T0, first, unreachable(), Duration::ZERO);
    let planned = machine.next_deadline().unwrap();
    assert!(planned >= T0 + Duration::from_secs(3));

    // Another node's announcement: nothing.
    let later = T0 + Duration::from_secs(1);
    machine.handle_event(later, ControllerEvent::NodeAnnounced { node: OTHER });
    assert_eq!(machine.next_deadline(), Some(planned));
    assert_eq!(machine.poll_action(later), None);

    // The node's own: the attempt is due now.
    machine.handle_event(later, announced.clone());
    assert_eq!(machine.next_deadline(), Some(later));
    let (second, ..) = attempt(&mut machine, later);
    machine.attempt_succeeded(later, second, SubscriptionId::new(1));
    machine.handle_event(later, established(1, NODE));
    drain(&mut machine);

    // While established: nothing, and the announcement is handed on.
    machine.handle_event(later, announced.clone());
    assert_eq!(drain(&mut machine), vec![ManagerEvent::Engine(announced)]);
    assert_eq!(machine.poll_action(later), None);
    assert_eq!(machine.next_deadline(), None);
    assert!(machine.info(handle).unwrap().established);
}

#[test]
fn unreachable_is_told_once_and_reachable_once() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    let mut now = T0;
    machine.handle_event(now, lost(1, NODE));
    let mut seen = Vec::new();
    for _ in 0..5 {
        now = machine.next_deadline().unwrap();
        let (failing, ..) = attempt(&mut machine, now);
        machine.attempt_failed(now, failing, unreachable(), Duration::ZERO);
        assert!(!machine.info(handle).unwrap().reachable);
    }
    now = machine.next_deadline().unwrap();
    let (last, ..) = attempt(&mut machine, now);
    machine.attempt_succeeded(now, last, SubscriptionId::new(2));
    machine.handle_event(now, established(2, NODE));
    seen.extend(of_handle(drain(&mut machine), handle));

    let count = |wanted: &SubscriptionEvent| seen.iter().filter(|event| *event == wanted).count();
    assert_eq!(count(&SubscriptionEvent::Unreachable), 1);
    assert_eq!(count(&SubscriptionEvent::Reachable), 1);
    let position = |wanted: &SubscriptionEvent| seen.iter().position(|event| event == wanted);
    // Unreachable right after the first failure, reachable right after the establishment.
    assert_eq!(
        seen[..4],
        [
            SubscriptionEvent::Lost {
                cause: SubscriptionLossCause::LivenessTimeout
            },
            SubscriptionEvent::Resubscribing {
                attempt: 0,
                wait: Duration::ZERO
            },
            SubscriptionEvent::AttemptFailed {
                attempt: 0,
                error: unreachable()
            },
            SubscriptionEvent::Unreachable,
        ]
    );
    assert_eq!(
        seen[seen.len() - 2..],
        [
            SubscriptionEvent::Established {
                max_interval: Duration::from_secs(60)
            },
            SubscriptionEvent::Reachable,
        ]
    );
    assert!(position(&SubscriptionEvent::Unreachable) < position(&SubscriptionEvent::Reachable));
    assert!(machine.info(handle).unwrap().reachable);

    // A loss that is mended at once tells neither.
    machine.handle_event(now, lost(2, NODE));
    let (again, ..) = attempt(&mut machine, now);
    machine.attempt_succeeded(now, again, SubscriptionId::new(3));
    machine.handle_event(now, established(3, NODE));
    let events = of_handle(drain(&mut machine), handle);
    assert!(!events.contains(&SubscriptionEvent::Unreachable));
    assert!(!events.contains(&SubscriptionEvent::Reachable));
}

#[test]
fn unsubscribing_while_waiting_removes_the_timer() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, ..) = attempt(&mut machine, T0);
    machine.attempt_failed(T0, first, unreachable(), Duration::ZERO);
    assert!(machine.next_deadline().is_some());

    machine.unsubscribe(handle).unwrap();
    assert_eq!(machine.next_deadline(), None);
    assert_eq!(
        drain(&mut machine),
        vec![],
        "events not handed out are gone"
    );
    assert_eq!(machine.poll_action(T0 + Duration::from_secs(10_000)), None);
    assert_eq!(machine.info(handle), None);
    assert_eq!(
        machine.unsubscribe(handle),
        Err(Error::UnknownSubscriptionHandle(handle))
    );
}

#[test]
fn unsubscribing_while_attempting_ends_the_subscription_the_attempt_brings() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, ..) = attempt(&mut machine, T0);
    // The engine queues the primed report before the call returns.
    machine.handle_event(T0, report(1, NODE, vec![event(1)]));
    machine.unsubscribe(handle).unwrap();
    assert_eq!(machine.poll_action(T0), None);

    machine.attempt_succeeded(T0, first, SubscriptionId::new(1));
    assert_eq!(
        machine.poll_action(T0),
        Some(Action::Unsubscribe {
            subscription: SubscriptionId::new(1)
        })
    );
    // What the engine still has queued for it goes nowhere.
    machine.handle_event(T0, established(1, NODE));
    machine.handle_event(T0, report(1, NODE, vec![event(2)]));
    assert_eq!(drain(&mut machine), vec![]);
    assert_eq!(machine.poll_action(T0), None);
    assert_eq!(machine.next_deadline(), None);

    // A failed attempt of a handle that is gone plans nothing.
    let gone = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (second, ..) = attempt(&mut machine, T0);
    machine.unsubscribe(gone).unwrap();
    machine.attempt_failed(T0, second, unreachable(), Duration::ZERO);
    assert_eq!(drain(&mut machine), vec![]);
    assert_eq!(machine.next_deadline(), None);
}

#[test]
fn unsubscribing_while_established_ends_the_subscription_and_its_events() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, report(1, NODE, vec![event(1)]));
    machine.unsubscribe(handle).unwrap();
    assert_eq!(
        drain(&mut machine),
        vec![],
        "the report that was ready is gone"
    );
    assert_eq!(
        machine.poll_action(T0),
        Some(Action::Unsubscribe {
            subscription: SubscriptionId::new(1)
        })
    );
    machine.handle_event(T0, report(1, NODE, vec![event(2)]));
    machine.handle_event(T0, lost(1, NODE));
    assert_eq!(drain(&mut machine), vec![]);
    assert_eq!(machine.poll_action(T0), None);
    assert_eq!(machine.next_deadline(), None);
}

#[test]
fn events_that_overtake_the_attempts_result_are_kept_in_order() {
    let mut machine = machine();
    let handle = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, ..) = attempt(&mut machine, T0);
    machine.handle_event(T0, report(7, NODE, vec![event(1)]));
    machine.handle_event(T0, established(7, NODE));
    machine.handle_event(T0, report(7, NODE, vec![event(2)]));
    assert_eq!(drain(&mut machine), vec![], "not known whose they are yet");

    machine.attempt_succeeded(T0, first, SubscriptionId::new(7));
    assert_eq!(
        of_handle(drain(&mut machine), handle),
        vec![
            SubscriptionEvent::Report {
                attributes: vec![],
                events: vec![event(1)]
            },
            SubscriptionEvent::Established {
                max_interval: Duration::from_secs(60)
            },
            SubscriptionEvent::Report {
                attributes: vec![],
                events: vec![event(2)]
            },
        ]
    );
    assert!(machine.info(handle).unwrap().established);
}

#[test]
fn events_of_subscriptions_that_are_not_the_machines_are_handed_on() {
    let mut machine = machine();
    established_handle(&mut machine, 1);
    let foreign = report(99, NODE, vec![event(1)]);
    machine.handle_event(T0, foreign.clone());
    assert_eq!(
        drain(&mut machine),
        vec![ManagerEvent::Engine(foreign.clone())]
    );

    // While an attempt on the node is in flight they wait for its result, then go on.
    let second = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (flying, ..) = attempt(&mut machine, T0);
    machine.handle_event(T0, foreign.clone());
    machine.handle_event(T0, report(99, OTHER, vec![]));
    assert_eq!(
        drain(&mut machine),
        vec![ManagerEvent::Engine(report(99, OTHER, vec![]))],
        "another node's event does not wait"
    );
    machine.attempt_failed(T0, flying, unreachable(), Duration::ZERO);
    let events = drain(&mut machine);
    assert!(events.contains(&ManagerEvent::Engine(foreign)));
    assert!(events.contains(&ManagerEvent::Subscription {
        handle: second,
        event: SubscriptionEvent::Unreachable
    }));
}

#[test]
fn a_node_that_fails_does_not_hold_up_another() {
    let mut machine = machine();
    let failing = machine.subscribe(T0, NODE, request(60)).unwrap();
    let (first, node, _) = attempt(&mut machine, T0);
    assert_eq!(node, NODE);
    // The first node's attempt is still in flight when the second handle is made: its
    // attempt is due at once all the same.
    let healthy = machine.subscribe(T0, OTHER, request(60)).unwrap();
    let (second, node, _) = attempt(&mut machine, T0);
    assert_eq!(node, OTHER);
    machine.attempt_succeeded(T0, second, SubscriptionId::new(1));
    machine.handle_event(T0, established(1, OTHER));
    assert!(machine.info(healthy).unwrap().established);

    machine.attempt_failed(T0, first, unreachable(), Duration::ZERO);
    drain(&mut machine);
    // While the first node waits for its next attempt, the second loses and regains its
    // subscription without any wait.
    machine.handle_event(T0, lost(1, OTHER));
    let (third, node, _) = attempt(&mut machine, T0);
    assert_eq!(node, OTHER);
    machine.attempt_succeeded(T0, third, SubscriptionId::new(2));
    machine.handle_event(T0, established(2, OTHER));
    assert!(machine.info(healthy).unwrap().established);
    assert!(!machine.info(failing).unwrap().established);
    assert!(machine.next_deadline().unwrap() >= T0 + Duration::from_secs(3));
}

#[test]
fn the_engines_stop_ends_every_handle() {
    let mut machine = machine();
    let live = established_handle(&mut machine, 1);
    let waiting = machine.subscribe(T0, OTHER, request(60)).unwrap();
    let stopped = ControllerEvent::Stopped(StopReason::Requested);
    machine.handle_event(T0, stopped.clone());
    assert!(machine.is_stopped());
    assert_eq!(drain(&mut machine), vec![ManagerEvent::Engine(stopped)]);
    assert_eq!(machine.poll_action(T0), None);
    assert_eq!(machine.next_deadline(), None);
    for handle in [live, waiting] {
        assert_eq!(
            machine.unsubscribe(handle),
            Err(Error::UnknownSubscriptionHandle(handle))
        );
    }
    assert_eq!(
        machine.subscribe(T0, NODE, request(60)),
        Err(Error::Engine(EngineError::NotRunning))
    );
    assert_eq!(
        Error::UnknownSubscriptionHandle(live).to_string(),
        String::from("unknown subscription handle 1")
    );
}

#[test]
fn a_device_that_ends_the_subscription_is_subscribed_to_again() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    let cause = SubscriptionLossCause::Peer(PeerStatus::new(0x7D));
    machine.handle_event(
        T0,
        ControllerEvent::SubscriptionLost {
            subscription: SubscriptionId::new(1),
            node: NODE,
            cause,
        },
    );
    assert_eq!(
        of_handle(drain(&mut machine), handle)[0],
        SubscriptionEvent::Lost { cause }
    );
    let (_, node, sent) = attempt(&mut machine, T0);
    assert_eq!(node, NODE);
    assert!(sent.keep_subscriptions, "the request is the consumer's");
}

/// Drops the engine events of `events` and returns those of `handle`.
fn of_handle_only(events: Vec<ManagerEvent>, handle: SubscriptionHandle) -> Vec<SubscriptionEvent> {
    of_handle(
        events
            .into_iter()
            .filter(|event| matches!(event, ManagerEvent::Subscription { .. }))
            .collect(),
        handle,
    )
}

/// The controller's fabric is removed from its node: the attempt that follows the loss fails
/// for the missing fabric. It is not counted, no timer runs and nothing is tried, however
/// much time passes, until the engine reports the fabric back; then the attempt is due at
/// once, with the retry index of a first attempt.
#[test]
fn an_attempt_without_the_fabric_waits_for_the_fabric_and_not_for_a_timer() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, lost(1, NODE));
    machine.handle_event(T0, ControllerEvent::FabricLost);
    let (first, ..) = attempt(&mut machine, T0);
    machine.attempt_failed(T0, first, EngineError::FabricMissing, Duration::ZERO);

    assert_eq!(
        of_handle_only(drain(&mut machine), handle),
        [
            SubscriptionEvent::Lost {
                cause: SubscriptionLossCause::LivenessTimeout
            },
            SubscriptionEvent::Resubscribing {
                attempt: 0,
                wait: Duration::ZERO
            },
            SubscriptionEvent::AttemptFailed {
                attempt: 0,
                error: EngineError::FabricMissing
            },
            SubscriptionEvent::Unreachable,
        ]
    );
    assert_eq!(
        machine.next_deadline(),
        None,
        "no timer while the fabric is missing"
    );
    let much_later = T0 + Duration::from_secs(86_400);
    assert_eq!(machine.poll_action(much_later), None);
    // A failure to install the fabric again changes nothing, and neither does the node.
    machine.handle_event(
        much_later,
        ControllerEvent::FabricRestoreFailed {
            error: EngineError::CapacityExceeded { what: "fabrics" },
        },
    );
    machine.handle_event(much_later, ControllerEvent::NodeAnnounced { node: NODE });
    assert_eq!(machine.poll_action(much_later), None);
    assert!(!machine.info(handle).unwrap().reachable);
    drain(&mut machine);

    machine.handle_event(much_later, ControllerEvent::FabricRestored);

    assert_eq!(
        of_handle_only(drain(&mut machine), handle),
        [SubscriptionEvent::Resubscribing {
            attempt: 0,
            wait: Duration::ZERO
        }]
    );
    assert_eq!(machine.next_deadline(), Some(much_later));
    let (second, node, _) = attempt(&mut machine, much_later);
    assert_eq!(node, NODE);
    machine.attempt_succeeded(much_later, second, SubscriptionId::new(2));
    machine.handle_event(much_later, established(2, NODE));
    assert_eq!(
        of_handle_only(drain(&mut machine), handle),
        [
            SubscriptionEvent::Established {
                max_interval: Duration::from_secs(60)
            },
            SubscriptionEvent::Reachable,
        ]
    );
}

/// The fabric came back while the attempt that fails for it was in flight: the report of the
/// return is taken in first, the failure after it. The next attempt is due at once, and
/// nothing waits for a report that will not come a second time.
#[test]
fn an_attempt_that_fails_for_the_fabric_after_it_came_back_is_repeated_at_once() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, lost(1, NODE));
    let (first, ..) = attempt(&mut machine, T0);
    machine.handle_event(T0, ControllerEvent::FabricLost);
    machine.handle_event(T0, ControllerEvent::FabricRestored);
    drain(&mut machine);

    machine.attempt_failed(T0, first, EngineError::FabricMissing, Duration::ZERO);

    assert_eq!(
        of_handle_only(drain(&mut machine), handle),
        [
            SubscriptionEvent::AttemptFailed {
                attempt: 0,
                error: EngineError::FabricMissing
            },
            SubscriptionEvent::Unreachable,
            SubscriptionEvent::Resubscribing {
                attempt: 0,
                wait: Duration::ZERO
            },
        ]
    );
    let (second, ..) = attempt(&mut machine, T0);
    // Removed a second time before this attempt was answered: it waits for the second
    // return, not for the first one it has seen already.
    machine.attempt_failed(T0, second, EngineError::FabricMissing, Duration::ZERO);
    assert_eq!(machine.poll_action(T0 + Duration::from_secs(3600)), None);
    machine.handle_event(T0, ControllerEvent::FabricRestored);
    attempt(&mut machine, T0);
}

/// An attempt that failed for another reason while the fabric was missing waits by the
/// schedule; the return of the fabric starts it at once, as an announcement of the node does.
#[test]
fn the_return_of_the_fabric_starts_the_attempts_that_wait_for_a_timer() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, lost(1, NODE));
    let (first, ..) = attempt(&mut machine, T0);
    machine.attempt_failed(T0, first, unreachable(), Duration::ZERO);
    let due = machine
        .next_deadline()
        .expect("the next attempt is planned");
    assert!(due > T0);
    assert_eq!(machine.poll_action(T0), None);

    machine.handle_event(T0, ControllerEvent::FabricRestored);

    assert_eq!(machine.next_deadline(), Some(T0));
    attempt(&mut machine, T0);
    // The handle was told of the failure; the engine's event is handed on.
    let events = drain(&mut machine);
    assert!(events.contains(&ManagerEvent::Engine(ControllerEvent::FabricRestored)));
    assert!(events.contains(&ManagerEvent::Subscription {
        handle,
        event: SubscriptionEvent::Unreachable
    }));
}

/// A handle that waits for the fabric can be ended, and nothing of it follows.
#[test]
fn a_handle_that_waits_for_the_fabric_can_be_unsubscribed() {
    let mut machine = machine();
    let handle = established_handle(&mut machine, 1);
    machine.handle_event(T0, lost(1, NODE));
    let (first, ..) = attempt(&mut machine, T0);
    machine.attempt_failed(T0, first, EngineError::FabricMissing, Duration::ZERO);

    machine.unsubscribe(handle).unwrap();
    machine.handle_event(T0, ControllerEvent::FabricRestored);

    assert_eq!(machine.poll_action(T0), None);
    assert_eq!(
        drain(&mut machine),
        [ManagerEvent::Engine(ControllerEvent::FabricRestored)]
    );
}
