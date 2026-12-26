//! A controller with many devices, in process: how long the devices that are there wait for
//! their subscriptions behind those that are gone when the controller starts, what the
//! reports of an earlier run cost at that moment, and what a burst of commands to one device
//! does.
//!
//! The lights are real nodes of this engine, commissioned by the engine's controller over
//! the loopback of the test interface. The devices that are gone are node ids nobody
//! answers for: the controller looks for each of them over DNS-SD, as it does for a device
//! that is switched off, and finds out after the five seconds a lookup lasts.

use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::{
    BoxFuture, CommandId, CommandPath, ConcreteAttributePath, ControllerEvent, ControllerRunning,
    Error, MemoryStorage, NodeId, Running, Storage, SubscribeRequest, SubscriptionId, Value,
};

use crate::contract_on_rsmatter::capture;
use crate::controller::held_up_by;
use crate::controller_on_rsmatter::{Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting};
use crate::flood::Floods;

const TOGGLE: CommandId = CommandId::new(0x02);

/// How long one step of the preparation may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// How many lights are there.
const PRESENT: u64 = 3;

/// How many devices are gone: more than three times the subscriptions the controller
/// establishes at the same time, so that a wait of one lookup for every round of them
/// would show as fifteen seconds.
const ABSENT: u32 = 40;

/// How long the lights may wait for their subscriptions behind the devices that are gone:
/// what the controller promises for this number of absent devices, 7.5 seconds, and as much
/// again for the handshakes and the subscriptions of the lights themselves, which take well
/// under a second together, on a slow machine.
///
/// Measured on a desktop: 4.8 seconds. With one lookup for every twelve absent devices, the
/// subscriptions the controller establishes at once, it was 15 seconds, and 200 seconds
/// while rs-matter looked for one node at a time.
const BOUND: Duration = Duration::from_secs(15);

const _: () = assert!(held_up_by(ABSENT).as_millis() * 2 == BOUND.as_millis());

fn present(number: u64) -> NodeId {
    NodeId::new(0x7000 + number)
}

fn absent(number: u64) -> NodeId {
    NodeId::new(0x7100 + number)
}

fn request() -> SubscribeRequest {
    SubscribeRequest {
        attributes: vec![ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE).into()],
        events: vec![],
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(600),
        event_min: None,
        keep_subscriptions: false,
    }
}

/// Wakes the thread of the test.
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// One subscribe request on its way and when it was answered.
struct Call<'a> {
    node: NodeId,
    future: Option<BoxFuture<'a, Result<SubscriptionId, Error>>>,
    answer: Option<(Result<SubscriptionId, Error>, Duration)>,
}

/// Polls `calls` on this thread until `done` says so or `limit` has passed.
fn drive(
    calls: &mut [Call<'_>],
    started: Instant,
    limit: Duration,
    done: impl Fn(&[Call]) -> bool,
) {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        for call in calls.iter_mut() {
            if let Some(future) = &mut call.future
                && let Poll::Ready(answer) = future.as_mut().poll(&mut context)
            {
                call.answer = Some((answer, started.elapsed()));
                call.future = None;
            }
        }
        if done(calls) {
            return;
        }
        let Some(left) = limit.checked_sub(started.elapsed()) else {
            return;
        };
        thread::park_timeout(left.min(Duration::from_millis(100)));
    }
}

/// After a start of the controller the subscriptions of all devices are asked for at once,
/// those of the devices that are gone first. The lights are subscribed within a bound that
/// is far from one lookup for every absent device, or for every dozen of them. No absent
/// device is given up for that: the first of them is reported as not reached after a lookup
/// that had its whole time.
#[test]
fn absent_devices_do_not_hold_up_the_subscriptions_of_those_that_are_there() {
    capture();
    let fixture = Fixture::holding(usize::try_from(PRESENT + u64::from(ABSENT)).unwrap());
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let start = || -> (Box<dyn Running>, Box<dyn ControllerRunning>) {
        let node = fixture.start(Arc::clone(&storage));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(fixture.identity(), fixture.trust()),
            STEP_TIMEOUT,
        )
        .expect("the controller starts");
        (node, controller)
    };

    let (node, controller) = start();
    let lights: Vec<Light> = (0..PRESENT)
        .map(|number| {
            let light = Light::on_one_port(Arc::new(MemoryStorage::new()));
            block_on_within(
                controller.commission(light.pairing_target(), present(number), accepting()),
                STEP_TIMEOUT,
            )
            .expect("the light is commissioned");
            light
        })
        .collect();

    // The controller starts again, as after a power cut: it has no session with anybody.
    drop(controller);
    block_on_within(node.stop(), STEP_TIMEOUT).expect("the controller's node stops");
    let (node, controller) = start();

    let started = Instant::now();
    let mut calls: Vec<Call<'_>> = (0..u64::from(ABSENT))
        .map(absent)
        .chain((0..PRESENT).map(present))
        .map(|node| Call {
            node,
            future: Some(controller.subscribe(node, request())),
            answer: None,
        })
        .collect();
    let is_present = |call: &Call| (0..PRESENT).any(|number| call.node == present(number));

    drive(&mut calls, started, STEP_TIMEOUT, |calls| {
        calls
            .iter()
            .filter(|call| is_present(call))
            .all(|call| call.answer.is_some())
    });
    let mut slowest = Duration::ZERO;
    for call in calls.iter().filter(|call| is_present(call)) {
        let (answer, after) = call
            .answer
            .as_ref()
            .unwrap_or_else(|| panic!("node {} got no answer", call.node));
        assert!(answer.is_ok(), "node {}: {answer:?}", call.node);
        slowest = slowest.max(*after);
    }
    println!("{PRESENT} lights behind {ABSENT} absent devices: all subscribed after {slowest:?}");
    assert!(
        slowest <= BOUND,
        "the lights waited {slowest:?} behind {ABSENT} absent devices"
    );

    // Nobody was given up for it: the absent devices are still being looked for, and the
    // first answer about one of them comes after a whole lookup.
    let answered = |calls: &[Call]| {
        calls
            .iter()
            .filter(|call| !is_present(call))
            .filter_map(|call| call.answer.clone())
            .min_by_key(|(_, after)| *after)
    };
    assert_eq!(answered(&calls), None);
    drive(&mut calls, started, STEP_TIMEOUT, |calls| {
        answered(calls).is_some()
    });
    let (answer, after) = answered(&calls).expect("an absent device is answered");
    println!("the first absent device is reported as not reached after {after:?}");
    assert!(
        matches!(answer, Err(Error::NodeUnreachable(_))),
        "{answer:?}"
    );
    assert!(after >= Duration::from_secs(5), "given up after {after:?}");

    drop(calls);
    drop(controller);
    let _ = block_on_within(node.stop(), STEP_TIMEOUT);
    drop(lights);
}

/// How many commands go to the one light at the same moment: more than the controller has
/// slots for interactions, and five times what a session carries.
const BURST: usize = 24;

/// A scene on a bridge: many commands to one node at the same moment, while the node holds a
/// subscription of the controller. Every command is carried out, and the subscription is
/// still there afterwards.
///
/// A session carries five exchanges. Without turns for a node, five of such commands were
/// carried out and every further one failed with `NoSpaceExchanges`; and with five of the
/// controller's exchanges open, the light's report found no room for its own, which closed
/// the session and lost the subscription.
#[test]
fn a_burst_of_commands_to_one_node_is_carried_out_and_costs_no_subscription() {
    capture();
    let fixture = Fixture::holding(4);
    let node = fixture.start(Arc::new(MemoryStorage::new()));
    let controller = block_on_within(
        ControllerFixture::engine(&fixture).start_controller(fixture.identity(), fixture.trust()),
        STEP_TIMEOUT,
    )
    .expect("the controller starts");
    let light = Light::on_one_port(Arc::new(MemoryStorage::new()));
    let id = present(0);
    block_on_within(
        controller.commission(light.pairing_target(), id, accepting()),
        STEP_TIMEOUT,
    )
    .expect("the light is commissioned");
    let subscription = block_on_within(controller.subscribe(id, request()), STEP_TIMEOUT)
        .expect("the light accepts the subscription");

    // The next event of the controller within `limit`, if there is one.
    let event_within = |limit: Duration| {
        let deadline = Instant::now() + limit;
        let mut event = controller.next_event();
        let mut context = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(event) = event.as_mut().poll(&mut context) {
                return event.ok();
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    // What the subscription was primed with is of no interest below.
    while event_within(Duration::from_millis(300)).is_some() {}
    let before = light.on_off();

    // An odd number of toggles and one more: the light ends where it began, and then not.
    for commands in [BURST, 1] {
        let mut pending: Vec<_> = (0..commands)
            .map(|_| {
                Some(controller.invoke(
                    id,
                    CommandPath::new(LIGHT, ON_OFF, TOGGLE),
                    Value::Null,
                    None,
                ))
            })
            .collect();
        let started = Instant::now();
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut carried_out = 0;
        while pending.iter().any(Option::is_some) {
            for call in &mut pending {
                if let Some(future) = call
                    && let Poll::Ready(answer) = future.as_mut().poll(&mut context)
                {
                    let result = answer.expect("the command is carried out");
                    assert!(result.is_success(), "{result:?}");
                    carried_out += 1;
                    *call = None;
                }
            }
            assert!(
                started.elapsed() < STEP_TIMEOUT,
                "{carried_out} of {commands} commands were answered"
            );
            thread::park_timeout(Duration::from_millis(100));
        }
        println!(
            "{commands} commands to one node at once: all carried out after {:?}",
            started.elapsed()
        );
    }
    assert_eq!(light.on_off(), !before);

    // The subscription lived through it: it reports the state the light ended in, and
    // nothing was lost on the way.
    let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
    let mut last = None;
    while let Some(event) = event_within(Duration::from_secs(2)) {
        match event {
            ControllerEvent::Report {
                subscription: reporting,
                attributes,
                ..
            } => {
                assert_eq!(reporting, subscription);
                if let Some(report) = attributes.iter().find(|report| report.path == path) {
                    last = report.value().cloned();
                }
            }
            ControllerEvent::SubscriptionLost { cause, .. } => {
                panic!("the subscription was lost: {cause:?}")
            }
            _ => {}
        }
    }
    assert_eq!(last, Some(Value::Bool(!before)));

    drop(controller);
    let _ = block_on_within(node.stop(), STEP_TIMEOUT);
}

/// How many lights keep a subscription of the controller's earlier run.
const KEPT: u64 = 12;

/// How long the lights may take to be subscribed again when every one of them has a report
/// of the earlier run's subscription to send: three times what was measured, for a slow
/// machine.
///
/// Measured on a desktop in an unoptimized build: 1.8 and 1.9 seconds. While such a report
/// was waited for, for two seconds each and with no other device heard meanwhile, it was
/// 3.6 and 9.8 seconds, as many of the reports happened to arrive in that moment; the
/// service with 50 simulated devices took 17 to 25 seconds. The rule itself, which does not
/// depend on a clock, is pinned by `forgetting_a_node_answers_the_subscriptions_it_was_asked_for`
/// among the load tests.
const KEPT_BOUND: Duration = Duration::from_secs(6);

/// A controller that stops tells its devices, and they keep their subscriptions. A device
/// that has something to report meanwhile sends it as soon as it has a session with the
/// controller again, which is the session the controller opens for its new subscription:
/// the report arrives while that subscription is being established. It is of a subscription
/// the controller does not hold, is refused at once, and holds up nobody.
#[test]
fn reports_of_an_earlier_run_do_not_hold_up_the_subscriptions_after_a_start() {
    capture();
    let fixture = Fixture::holding(usize::try_from(KEPT).unwrap());
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let start = || -> (Box<dyn Running>, Box<dyn ControllerRunning>) {
        let node = fixture.start(Arc::clone(&storage));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(fixture.identity(), fixture.trust()),
            STEP_TIMEOUT,
        )
        .expect("the controller starts");
        (node, controller)
    };
    let (node, controller) = start();
    let lights: Vec<Light> = (0..KEPT)
        .map(|number| {
            let light = Light::on_one_port(Arc::new(MemoryStorage::new()));
            block_on_within(
                controller.commission(light.pairing_target(), present(number), accepting()),
                STEP_TIMEOUT,
            )
            .expect("the light is commissioned");
            block_on_within(
                controller.subscribe(present(number), request()),
                STEP_TIMEOUT,
            )
            .expect("the light is subscribed to");
            light
        })
        .collect();

    drop(controller);
    block_on_within(node.stop(), STEP_TIMEOUT).expect("the controller's node stops");
    // Every light is switched while the controller is away: each has a change to report.
    for light in &lights {
        light.set_on_off(true);
    }
    let (node, controller) = start();

    let started = Instant::now();
    let mut calls: Vec<Call<'_>> = (0..KEPT)
        .map(present)
        .map(|node| Call {
            node,
            future: Some(controller.subscribe(node, request())),
            answer: None,
        })
        .collect();
    drive(&mut calls, started, STEP_TIMEOUT, |calls| {
        calls.iter().all(|call| call.answer.is_some())
    });
    let mut slowest = Duration::ZERO;
    for call in &calls {
        let (answer, after) = call
            .answer
            .as_ref()
            .unwrap_or_else(|| panic!("node {} got no answer", call.node));
        assert!(answer.is_ok(), "node {}: {answer:?}", call.node);
        slowest = slowest.max(*after);
    }
    println!("{KEPT} lights that kept a subscription: all subscribed again after {slowest:?}");
    assert!(
        slowest <= KEPT_BOUND,
        "the lights waited {slowest:?} for their subscriptions"
    );

    drop(calls);
    drop(controller);
    let _ = block_on_within(node.stop(), STEP_TIMEOUT);
    drop(lights);
}

/// How many devices are gone while the lost question is asked: enough that a light that is
/// counted as absent waits for several rounds of whole lookups.
const ABSENT_AROUND_A_LOSS: u64 = 16;

/// How long the light may wait for its subscription then: one round of the first lookups of
/// the absent devices and its own, which covers the repeat of its question. Measured on a
/// desktop: 2.7 to 3.0 seconds. A light that is counted as absent waits behind the whole lookups of
/// all of them, four at a time: 20 seconds.
const LOSS_BOUND: Duration = Duration::from_secs(8);

/// The first question of the controller for a light is lost on the way. The first lookup
/// still finds the light, with the question that rs-matter repeats a second later, so the
/// light does not have to wait among the devices that are gone.
#[test]
fn a_lost_first_question_is_made_good_by_the_first_lookup() {
    capture();
    let fixture = Fixture::holding(usize::try_from(ABSENT_AROUND_A_LOSS + 1).unwrap());
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let start = || -> (Box<dyn Running>, Box<dyn ControllerRunning>) {
        let node = fixture.start(Arc::clone(&storage));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(fixture.identity(), fixture.trust()),
            STEP_TIMEOUT,
        )
        .expect("the controller starts");
        (node, controller)
    };

    let (node, controller) = start();
    let floods = Floods::default();
    let light = Light::flooded(floods.clone());
    block_on_within(
        controller.commission(light.pairing_target(), present(0), accepting()),
        STEP_TIMEOUT,
    )
    .expect("the light is commissioned");
    drop(controller);
    block_on_within(node.stop(), STEP_TIMEOUT).expect("the controller's node stops");
    let (node, controller) = start();

    // The light misses the next question for its operational instance name, which ends in
    // the node id.
    floods
        .mdns
        .lose_first_question_for(&format!("-{:016X}", present(0).raw()));
    let started = Instant::now();
    let mut calls: Vec<Call<'_>> = (0..ABSENT_AROUND_A_LOSS)
        .map(absent)
        .chain([present(0)])
        .map(|node| Call {
            node,
            future: Some(controller.subscribe(node, request())),
            answer: None,
        })
        .collect();
    drive(&mut calls, started, STEP_TIMEOUT, |calls| {
        calls.last().is_some_and(|call| call.answer.is_some())
    });
    let (answer, after) = calls
        .last()
        .and_then(|call| call.answer.clone())
        .expect("the light is answered");
    println!("a light whose first question was lost: subscribed after {after:?}");
    assert!(answer.is_ok(), "{answer:?}");
    assert!(floods.mdns.lost() >= 1, "no question was lost");
    assert!(after >= Duration::from_secs(1), "found after {after:?}");
    assert!(after <= LOSS_BOUND, "the light waited {after:?}");

    drop(calls);
    drop(controller);
    let _ = block_on_within(node.stop(), STEP_TIMEOUT);
    drop(light);
}
