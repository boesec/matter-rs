//! The controller's turns and its liveness watch under load, without a network: the
//! controller of the engine thread with its tasks, driven on the test's thread, and devices
//! that are futures on embassy's timers, as the exchanges with real devices are.
//!
//! The timer queue is one for the process, sized for one engine. The other tests of this
//! binary run real nodes at the same time, whose timers stay in the queue until their time has
//! come; once it is full, timers push each other out and wake their tasks over and over, as
//! many times as the queue's other users make them. The tests that count polls therefore run
//! [in a process of their own](runs_alone): what they count is then the doing of the controller
//! alone.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::{Pin, pin};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use embassy_time::Timer;
use matter_rs_engine::{ControllerEvent, Error, NodeId, SubscriptionId, SubscriptionLossCause};
use rs_matter::utils::futures::select;

use super::super::interact::{Gathered, Primed};
use super::super::signal::Signal;
use super::super::{ABSENT_SLOTS, EXCHANGE_SLOTS, NODE_SLOTS, SETUP_SLOTS, SUBSCRIBE_SLOTS};
use super::Controller;
use super::tests::Bench;
use crate::channel::{Reply, ReplyFuture};
use crate::tasks::LocalTasks;

/// How long a test waits for something that has to happen. Far more than it takes: only a
/// defect makes a test wait this long.
const PATIENCE: Duration = Duration::from_secs(120);

/// How often the thread and the tasks may be polled until 200 subscriptions asked for at once
/// are answered. Measured in a process of their own, debug and release, idle and on a busy
/// machine: fewer than 400 polls of the thread and 588 of tasks. A thread that spins is polled
/// hundreds of thousands of times.
const BUSY_POLLS: u64 = 20_000;

/// Names the test that a process was started for, which then runs it.
const ALONE: &str = "MATTER_RS_TEST_ALONE";

/// Whether the test `name` of this module is to run here, in a process that runs nothing else.
/// Elsewhere this runs the test binary once more for that one test, fails when the test fails
/// there, and says no.
fn runs_alone(name: &str) -> bool {
    if std::env::var_os(ALONE).is_some_and(|started_for| started_for == name) {
        return true;
    }
    let module = module_path!();
    let module = module.split_once("::").map_or(module, |(_, path)| path);
    let output = Command::new(std::env::current_exe().expect("the test binary"))
        .args([&format!("{module}::{name}"), "--exact", "--nocapture"])
        .env(ALONE, name)
        .output()
        .expect("the test binary starts");
    let said = String::from_utf8_lossy(&output.stdout);
    print!("{said}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{name} failed, see above");
    assert!(said.contains("1 passed"), "{name} did not run");
    false
}

/// How often the controller's jobs and tasks may be polled in a second in which nothing
/// happens. One timer is due in such a second at most; a thread that spins is polled
/// hundreds of thousands of times.
const IDLE_POLLS: u64 = 50;

/// The maximum interval of the subscriptions that are to stay alive during a test.
const LONG: Duration = Duration::from_secs(3600);

fn node(number: u64) -> NodeId {
    NodeId::new(0x6000 + number)
}

/// Polls a future on this thread the way the engine thread polls its jobs: again when the
/// thread's waker was woken, and counted.
struct Driver {
    waker: Waker,
    polls: u64,
}

impl Driver {
    fn new() -> Self {
        struct Unpark(Thread);

        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        Self {
            waker: Waker::from(Arc::new(Unpark(thread::current()))),
            polls: 0,
        }
    }

    /// Polls `jobs`, which never complete, until `done` says so or `limit` has passed, and
    /// returns whether `done` said so.
    fn run<F: Future>(
        &mut self,
        mut jobs: Pin<&mut F>,
        limit: Duration,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let started = Instant::now();
        let mut cx = Context::from_waker(&self.waker);
        loop {
            assert!(jobs.as_mut().poll(&mut cx).is_pending());
            self.polls += 1;
            if done() {
                return true;
            }
            let Some(left) = limit.checked_sub(started.elapsed()) else {
                return false;
            };
            thread::park_timeout(left);
        }
    }

    /// Polls `jobs` for `time` and returns how often.
    fn count<F: Future>(&mut self, jobs: Pin<&mut F>, time: Duration) -> u64 {
        let before = self.polls;
        self.run(jobs, time, || false);
        self.polls - before
    }
}

/// The reply of a request that is on its way, as the product holds it.
struct Pending<T> {
    future: Option<ReplyFuture<T>>,
    answer: Option<Option<T>>,
}

impl<T> Pending<T> {
    fn new(future: ReplyFuture<T>) -> Self {
        Self {
            future: Some(future),
            answer: None,
        }
    }

    /// Whether the reply is in: `Some(None)` is a reply that was dropped.
    fn arrived(&mut self) -> bool {
        if self.answer.is_none()
            && let Some(future) = &mut self.future
            && let Poll::Ready(answer) =
                Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
        {
            self.answer = Some(answer);
        }
        self.answer.is_some()
    }

    /// Gives the request up, as dropping its future does.
    fn give_up(&mut self) {
        self.future = None;
    }
}

fn primed(peer_id: u32, max_interval: Duration) -> Primed {
    Primed {
        gathered: Gathered::default(),
        peer_id,
        max_interval,
        session: peer_id,
    }
}

/// A device that answers a subscribe request after `after`.
async fn answering(after: Duration, peer_id: u32) -> Result<Primed, Error> {
    Timer::after(embassy_time::Duration::from_micros(
        u64::try_from(after.as_micros()).unwrap(),
    ))
    .await;
    Ok(primed(peer_id, LONG))
}

/// A device that does not answer: the request to it times out after `timeout`.
async fn silent(node: NodeId, timeout: Duration) -> Result<Primed, Error> {
    Timer::after(embassy_time::Duration::from_micros(
        u64::try_from(timeout.as_micros()).unwrap(),
    ))
    .await;
    Err(Error::NodeUnreachable(node))
}

/// A device that answers when `answer` is raised, and notes in `begun` that it was asked.
async fn held(answer: Rc<Signal>, begun: Rc<Cell<usize>>, peer_id: u32) -> Result<Primed, Error> {
    begun.set(begun.get() + 1);
    answer.wait().await;
    Ok(primed(peer_id, LONG))
}

/// Starts a subscription on `node` the way the command of the product does, with `attempt`
/// in place of the exchange with the device.
fn subscribe<'a>(
    controller: &'a Controller,
    tasks: &LocalTasks<'a>,
    node: NodeId,
    attempt: impl Future<Output = Result<Primed, Error>> + 'a,
) -> Pending<Result<SubscriptionId, Error>> {
    let (id, end) = controller.reserve_subscription(node).unwrap();
    let (reply, future) = Reply::new();
    // A device that is asked once: nothing looks for it, so its turn is never given up.
    let attempt = RefCell::new(Some(attempt));
    tasks.spawn(0, async move {
        let once = || {
            let attempt = attempt.borrow_mut().take();
            async move { attempt.expect("the device is asked once").await }
        };
        controller
            .subscribe(node, id, &end, reply, once, || None)
            .await;
    });
    Pending::new(future)
}

fn held_subscriptions(controller: &Controller) -> usize {
    controller
        .active
        .borrow()
        .as_ref()
        .map_or(0, |active| active.subscriptions.len())
}

/// Two hundred subscriptions that are established and quiet cost the engine thread nothing:
/// its jobs and tasks are not polled, in the first second or in the second one.
#[test]
fn established_subscriptions_are_not_polled_while_nothing_happens() {
    if !runs_alone("established_subscriptions_are_not_polled_while_nothing_happens") {
        return;
    }
    let bench = Bench::holding(256, None);
    let tasks = LocalTasks::new();
    for number in 0..200 {
        bench.subscribe_over(node(number), u32::try_from(number).unwrap(), 1);
    }
    let _ = bench.events();
    let mut jobs = pin!(select(tasks.run(), bench.controller.watch()));
    let mut driver = Driver::new();

    let first = driver.count(jobs.as_mut(), Duration::from_secs(1));
    let second = driver.count(jobs.as_mut(), Duration::from_secs(1));

    println!(
        "200 idle subscriptions: {first} polls in the first second, {second} in the second, \
         {} polls of tasks",
        tasks.polls()
    );
    assert!(first <= IDLE_POLLS, "{first} polls in the first second");
    assert!(second <= IDLE_POLLS, "{second} polls in the second second");
    assert!(tasks.polls() <= IDLE_POLLS, "{} task polls", tasks.polls());
    assert_eq!(bench.losses(), vec![], "nothing was lost meanwhile");
    assert_eq!(held_subscriptions(&bench.controller), 200);
}

/// Two hundred subscriptions asked for at the same moment, as after a power cut, a quarter
/// of them on devices that do not answer: they take turns, every device that answers is
/// subscribed to, every other one is reported, and the thread does not spin, neither while
/// the requests are served nor afterwards.
#[test]
fn subscriptions_started_at_once_take_turns_without_a_spin() {
    if !runs_alone("subscriptions_started_at_once_take_turns_without_a_spin") {
        return;
    }
    const DEVICES: u64 = 200;
    let is_silent = |number: u64| number.is_multiple_of(4);

    let bench = Bench::holding(256, None);
    let controller = &bench.controller;
    let in_flight = Rc::new(Cell::new(0_usize));
    let peak = Rc::new(Cell::new(0_usize));
    let tasks = LocalTasks::new();
    let mut requests: Vec<_> = (0..DEVICES)
        .map(|number| {
            let (in_flight, peak) = (Rc::clone(&in_flight), Rc::clone(&peak));
            let attempt = async move {
                in_flight.set(in_flight.get() + 1);
                peak.set(peak.get().max(in_flight.get()));
                let answer = if is_silent(number) {
                    silent(node(number), Duration::from_millis(400)).await
                } else {
                    let after = Duration::from_millis(5 + number % 7);
                    answering(after, u32::try_from(number).unwrap()).await
                };
                in_flight.set(in_flight.get() - 1);
                answer
            };
            subscribe(controller, &tasks, node(number), attempt)
        })
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();

    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        requests.iter_mut().all(|request| request.arrived())
    });
    assert!(answered, "every request is answered");
    let busy = (driver.polls, tasks.polls());
    let idle = driver.count(jobs.as_mut(), Duration::from_secs(1));
    println!(
        "200 subscriptions at once: {} polls of the thread and {} of tasks until all were \
         answered, {idle} polls in the second after, {} at a time",
        busy.0,
        busy.1,
        peak.get()
    );

    let mut established = Vec::new();
    for (number, request) in (0..DEVICES).zip(&mut requests) {
        match request.answer.take().flatten() {
            Some(Err(Error::NodeUnreachable(unreached))) => {
                assert!(is_silent(number), "node {number} answers");
                assert_eq!(unreached, node(number));
            }
            Some(Ok(id)) => {
                assert!(!is_silent(number), "node {number} does not answer");
                established.push((id, node(number)));
            }
            other => panic!("node {number}: {other:?}"),
        }
    }
    assert_eq!(established.len(), 150);
    let mut reported: Vec<_> = bench
        .events()
        .into_iter()
        .map(|event| match event {
            ControllerEvent::SubscriptionEstablished {
                subscription, node, ..
            } => (subscription, node),
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    reported.sort_by_key(|(id, _)| id.raw());
    assert_eq!(reported, established, "each one is reported established");
    assert_eq!(held_subscriptions(controller), 150);

    // They took turns, as many at a time as there are slots for subscriptions.
    assert_eq!(peak.get(), SUBSCRIBE_SLOTS);
    assert_eq!(
        (
            controller.exchanges.in_use(),
            controller.exchanges.waiting()
        ),
        (0, 0)
    );
    assert_eq!(
        (
            controller.subscribing.in_use(),
            controller.subscribing.waiting()
        ),
        (0, 0)
    );
    // A request is polled a handful of times; a spin shows as hundreds of thousands.
    assert!(busy.0 <= BUSY_POLLS, "{} polls of the thread", busy.0);
    assert!(busy.1 <= BUSY_POLLS, "{} polls of tasks", busy.1);
    assert!(idle <= IDLE_POLLS, "{idle} polls in the second after");
}

/// A subscription whose reports stay away is reported lost when its deadline has come, not
/// before, and once.
#[test]
fn a_loss_is_reported_once_and_not_before_the_deadline() {
    let bench = Bench::holding(4, Some(Duration::from_millis(200)));
    let tasks = LocalTasks::new();
    let mut jobs = pin!(select(tasks.run(), bench.controller.watch()));
    let mut driver = Driver::new();
    let other = bench.subscribe_for(node(2), 2, 2, LONG);
    let established = Instant::now();
    let lost = bench.subscribe_for(node(1), 1, 1, Duration::from_millis(400));
    let _ = bench.events();

    let mut losses = Vec::new();
    let reported = driver.run(jobs.as_mut(), PATIENCE, || {
        losses.extend(bench.losses());
        !losses.is_empty()
    });
    let after = established.elapsed();
    assert!(reported, "the loss is reported");
    assert!(
        after >= Duration::from_millis(599),
        "reported after {after:?}, before the deadline"
    );

    // Nothing more follows: watched for longer than the deadline was away.
    driver.run(jobs.as_mut(), Duration::from_millis(800), || false);
    losses.extend(bench.losses());
    assert_eq!(losses, vec![(lost, SubscriptionLossCause::LivenessTimeout)]);
    assert!(bench.controller.subscription_deadline(lost).is_none());
    assert!(bench.controller.subscription_deadline(other).is_some());
}

/// A report moves the deadline, also while the watch already sleeps until the old one.
#[test]
fn a_report_moves_the_deadline() {
    let wait = Duration::from_millis(1000);
    let bench = Bench::holding(4, Some(Duration::from_millis(200)));
    let tasks = LocalTasks::new();
    let mut jobs = pin!(select(tasks.run(), bench.controller.watch()));
    let mut driver = Driver::new();
    let id = bench.subscribe_for(node(1), 1, 1, wait - Duration::from_millis(200));
    let _ = bench.events();
    // The watch goes to sleep until the deadline.
    driver.run(jobs.as_mut(), Duration::ZERO, || false);

    // The report arrives when half of the time is over; the watch does not run meanwhile, so
    // however late this thread is, the report finds the subscription.
    thread::sleep(wait / 2);
    let reported = Instant::now();
    bench.report_over(id, 1);

    let mut losses = Vec::new();
    let lost = driver.run(jobs.as_mut(), PATIENCE, || {
        losses.extend(bench.losses());
        !losses.is_empty()
    });
    let after = reported.elapsed();
    assert!(lost, "the loss is reported in the end");
    assert_eq!(losses, vec![(id, SubscriptionLossCause::LivenessTimeout)]);
    assert!(
        after >= wait - Duration::from_millis(1),
        "lost {after:?} after its report, before the moved deadline"
    );
}

/// A subscription that is due before the one the watch sleeps for is not overslept.
#[test]
fn a_subscription_due_earlier_wakes_the_watch() {
    let bench = Bench::holding(4, Some(Duration::from_millis(100)));
    let tasks = LocalTasks::new();
    let mut jobs = pin!(select(tasks.run(), bench.controller.watch()));
    let mut driver = Driver::new();
    let late = bench.subscribe_for(node(1), 1, 1, LONG);
    driver.run(jobs.as_mut(), Duration::ZERO, || false);

    let early = bench.subscribe_for(node(2), 2, 2, Duration::from_millis(100));
    let _ = bench.events();
    let mut losses = Vec::new();
    let lost = driver.run(jobs.as_mut(), PATIENCE, || {
        losses.extend(bench.losses());
        !losses.is_empty()
    });

    assert!(lost, "the earlier deadline is noticed");
    assert_eq!(
        losses,
        vec![(early, SubscriptionLossCause::LivenessTimeout)]
    );
    assert!(bench.controller.subscription_deadline(late).is_some());
}

/// What the tests below have in common: every slot for subscriptions is held by a device
/// that answers when the test says so.
struct Busy {
    answer: Rc<Signal>,
    begun: Rc<Cell<usize>>,
}

impl Busy {
    fn new() -> Self {
        Self {
            answer: Rc::new(Signal::new()),
            begun: Rc::new(Cell::new(0)),
        }
    }

    /// A subscribe request to a device that answers when the test says so.
    fn attempt(&self, peer_id: u32) -> impl Future<Output = Result<Primed, Error>> + 'static {
        held(Rc::clone(&self.answer), Rc::clone(&self.begun), peer_id)
    }

    /// Fills the slots for subscriptions.
    fn fill<'a>(
        &self,
        controller: &'a Controller,
        tasks: &LocalTasks<'a>,
    ) -> Vec<Pending<Result<SubscriptionId, Error>>> {
        (0..SUBSCRIBE_SLOTS)
            .map(|number| {
                let number = u32::try_from(number).unwrap();
                subscribe(
                    controller,
                    tasks,
                    node(u64::from(number)),
                    self.attempt(number),
                )
            })
            .collect()
    }
}

/// A request whose future is dropped while it waits for its turn never reaches its device
/// and holds no place: neither in the queue nor among the subscriptions.
#[test]
fn a_request_given_up_while_it_waits_is_never_carried_out() {
    let bench = Bench::holding(64, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let busy = Busy::new();
    let mut in_progress = busy.fill(controller, &tasks);
    // The other slots are held by commands that wait for the same devices.
    let mut commands: Vec<_> = (SUBSCRIBE_SLOTS..EXCHANGE_SLOTS)
        .map(|slot| {
            let slot = u64::try_from(slot).unwrap();
            let (reply, future) = Reply::new();
            let answer = Rc::clone(&busy.answer);
            tasks.spawn(0, async move {
                let work = async {
                    answer.wait().await;
                    Ok(1_u8)
                };
                controller.interact(node(200 + slot), reply, work).await;
            });
            Pending::new(future)
        })
        .collect();
    // One subscription and one command more than there are slots.
    let waiting = Busy::new();
    let mut subscription = subscribe(controller, &tasks, node(100), waiting.attempt(100));
    let carried_out = Rc::new(Cell::new(false));
    let (reply, future) = Reply::new();
    let flag = Rc::clone(&carried_out);
    tasks.spawn(0, async move {
        let work = async move {
            flag.set(true);
            Ok(2_u8)
        };
        controller.interact(node(300), reply, work).await;
    });
    let mut command = Pending::new(future);
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(busy.begun.get(), SUBSCRIBE_SLOTS);
    assert_eq!(
        (
            controller.exchanges.in_use(),
            controller.exchanges.waiting()
        ),
        (EXCHANGE_SLOTS, 1)
    );
    assert_eq!(controller.subscribing.waiting(), 1);
    assert_eq!(held_subscriptions(controller), SUBSCRIBE_SLOTS + 1);

    subscription.give_up();
    command.give_up();
    let gone = driver.run(jobs.as_mut(), PATIENCE, || {
        controller.exchanges.waiting() == 0 && controller.subscribing.waiting() == 0
    });
    assert!(gone, "the places in the queue are given up");
    assert_eq!(held_subscriptions(controller), SUBSCRIBE_SLOTS);

    // The devices answer, the slots are free: the requests that were given up do not run.
    busy.answer.raise();
    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        let subscribed = in_progress.iter_mut().all(|request| request.arrived());
        let commanded = commands.iter_mut().all(|request| request.arrived());
        subscribed && commanded
    });
    assert!(answered);
    assert!(
        in_progress
            .iter()
            .all(|request| matches!(request.answer, Some(Some(Ok(_)))))
    );
    assert!(
        commands
            .iter()
            .all(|request| request.answer == Some(Some(Ok(1))))
    );
    assert_eq!(waiting.begun.get(), 0, "the subscription was not asked for");
    assert!(!carried_out.get(), "the command was not carried out");
    assert_eq!(controller.exchanges.in_use(), 0);
    assert_eq!(held_subscriptions(controller), SUBSCRIBE_SLOTS);
}

/// Forgetting a node answers the subscriptions on it that wait for their turn or for their
/// device, as for a node that is not reached, without an event, and frees their places.
#[test]
fn forgetting_a_node_answers_the_subscriptions_it_was_asked_for() {
    let bench = Bench::holding(64, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let busy = Busy::new();
    let mut in_progress = busy.fill(controller, &tasks);
    let waiting = Busy::new();
    let mut queued = subscribe(controller, &tasks, node(100), waiting.attempt(100));
    let mut behind = subscribe(controller, &tasks, node(101), waiting.attempt(101));
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(controller.subscribing.waiting(), 2);
    // A report is waited for where a device has named the subscription it is being asked
    // for, and for that name alone: not where it is only being asked, not where a request
    // waits, and not for a subscription of an earlier run that the device still reports.
    assert!(!controller.is_priming(node(0), 7));
    let asked = controller.subscriptions_of(node(0));
    controller.note_priming(asked[0], Some(7));
    assert!(controller.is_priming(node(0), 7));
    assert!(!controller.is_priming(node(0), 8));
    assert!(!controller.is_priming(node(1), 7));
    assert!(!controller.is_priming(node(100), 7));

    // One that waits for its turn, and one that waits for its device.
    controller.forget(&bench.matter, node(100));
    controller.forget(&bench.matter, node(0));
    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        queued.arrived() && in_progress[0].arrived()
    });
    assert!(answered, "both are answered");
    assert_eq!(
        queued.answer,
        Some(Some(Err(Error::NodeUnreachable(node(100)))))
    );
    assert_eq!(
        in_progress[0].answer,
        Some(Some(Err(Error::NodeUnreachable(node(0)))))
    );
    assert_eq!(bench.events(), vec![], "forgetting reports nothing");

    // The slot of the forgotten device went to the next in the queue, which is not the
    // forgotten one.
    let next = driver.run(jobs.as_mut(), PATIENCE, || waiting.begun.get() == 1);
    assert!(next, "the next one got its turn");
    assert_eq!(controller.subscribing.waiting(), 0);
    waiting.answer.raise();
    assert!(driver.run(jobs.as_mut(), PATIENCE, || behind.arrived()));
    assert!(matches!(behind.answer, Some(Some(Ok(_)))));
    assert_eq!(held_subscriptions(controller), SUBSCRIBE_SLOTS);
}

/// A controller that stops drops the requests that wait and those in progress: their
/// replies close, which the product's handle reports as a controller that does not run.
#[test]
fn a_stop_closes_the_requests_that_wait() {
    let bench = Bench::holding(64, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let busy = Busy::new();
    let mut requests = busy.fill(controller, &tasks);
    requests.extend((100..120).map(|number| {
        subscribe(
            controller,
            &tasks,
            node(u64::from(number)),
            busy.attempt(number),
        )
    }));
    {
        let mut jobs = pin!(select(tasks.run(), controller.watch()));
        Driver::new().run(jobs.as_mut(), Duration::ZERO, || false);
    }
    assert_eq!(controller.subscribing.waiting(), 20);

    // What the supervision of a stop does.
    tasks.abort(0);
    controller.finish(matter_rs_engine::StopReason::Requested);

    assert!(
        requests
            .iter_mut()
            .all(|request| request.arrived() && request.answer == Some(None))
    );
    assert_eq!(busy.begun.get(), SUBSCRIBE_SLOTS);
    assert_eq!(
        (
            controller.subscribing.in_use(),
            controller.subscribing.waiting()
        ),
        (0, 0)
    );
    assert_eq!(
        (
            controller.exchanges.in_use(),
            controller.exchanges.waiting()
        ),
        (0, 0)
    );
}

/// A command and a commissioning get their turn at once while subscriptions fill their
/// slots and a queue of further ones waits.
#[test]
fn commands_and_commissionings_do_not_wait_behind_subscriptions() {
    let bench = Bench::holding(256, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let busy = Busy::new();
    let _in_progress = busy.fill(controller, &tasks);
    let _waiting: Vec<_> = (100..200)
        .map(|number| {
            subscribe(
                controller,
                &tasks,
                node(u64::from(number)),
                busy.attempt(number),
            )
        })
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(controller.subscribing.waiting(), 100);

    let (reply, future) = Reply::new();
    tasks.spawn(0, async move {
        controller
            .interact(node(300), reply, async { Ok(1_u8) })
            .await;
    });
    let mut command = Pending::new(future);
    let (reply, future) = Reply::new();
    tasks.spawn(0, async move {
        controller
            .set_up(reply, std::future::pending(), async { Ok(2_u8) })
            .await;
    });
    let mut commissioning = Pending::new(future);

    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        command.arrived() && commissioning.arrived()
    });
    assert!(answered, "both had their turn");
    assert_eq!(command.answer, Some(Some(Ok(1))));
    assert_eq!(commissioning.answer, Some(Some(Ok(2))));
    assert_eq!(controller.subscribing.waiting(), 100, "nobody else moved");
    assert_eq!(busy.begun.get(), SUBSCRIBE_SLOTS);
}

/// A commissioning that is cancelled while it waits for its turn is answered as cancelled
/// without having begun, and one that is given up leaves the queue.
#[test]
fn a_commissioning_that_waits_can_be_cancelled_or_given_up() {
    let bench = Bench::holding(4, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let finish = Rc::new(Signal::new());
    let mut in_progress: Vec<_> = (0..SETUP_SLOTS)
        .map(|_| {
            let (reply, future) = Reply::new();
            let finish = Rc::clone(&finish);
            tasks.spawn(0, async move {
                let work = async {
                    finish.wait().await;
                    Ok(1_u8)
                };
                controller.set_up(reply, std::future::pending(), work).await;
            });
            Pending::new(future)
        })
        .collect();
    let begun = Rc::new(Cell::new(0_usize));
    let cancel = Rc::new(Signal::new());
    let mut waiting: Vec<_> = (0..2)
        .map(|_| {
            let (reply, future) = Reply::new();
            let (begun, cancel) = (Rc::clone(&begun), Rc::clone(&cancel));
            tasks.spawn(0, async move {
                let cancelled = async {
                    cancel.wait().await;
                    Error::CommissioningCancelled(node(9))
                };
                let work = async {
                    begun.set(begun.get() + 1);
                    Ok(2_u8)
                };
                controller.set_up(reply, cancelled, work).await;
            });
            Pending::new(future)
        })
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(
        (controller.setup.in_use(), controller.setup.waiting()),
        (SETUP_SLOTS, 2)
    );

    waiting[1].give_up();
    assert!(driver.run(jobs.as_mut(), PATIENCE, || {
        controller.setup.waiting() == 1
    }));
    cancel.raise();
    assert!(driver.run(jobs.as_mut(), PATIENCE, || waiting[0].arrived()));
    assert_eq!(
        waiting[0].answer,
        Some(Some(Err(Error::CommissioningCancelled(node(9)))))
    );
    assert_eq!(controller.setup.waiting(), 0);

    finish.raise();
    let finished = driver.run(jobs.as_mut(), PATIENCE, || {
        in_progress.iter_mut().all(|request| request.arrived())
    });
    assert!(finished);
    assert_eq!(begun.get(), 0, "neither of the two began");
    assert_eq!(controller.setup.in_use(), 0);
}

/// How long the lookup of a node on the [`Site`] may take a subscription outside the queue
/// of the absent: the controller's patience, shortened for the tests.
const SHORT_PATIENCE: Duration = Duration::from_millis(100);

/// How a device of the [`Site`] takes a subscribe request.
#[derive(Clone, Copy)]
enum Device {
    /// Found at once; answers the request.
    There,
    /// Not on the network: the lookup for it ends without an answer.
    Gone,
    /// Found only when it is looked for the second time.
    Late,
}

/// A network of devices that are looked for before they are asked, as real ones are. A
/// lookup lasts `lookup` when nothing answers; a device that is there is found after 20 ms
/// and answers the request after 10 more.
struct Site {
    lookup: Duration,
    /// The lookups in progress, with their beginning.
    looking: RefCell<BTreeMap<u64, embassy_time::Instant>>,
    /// How often each device was asked: lookups begun.
    asked: RefCell<BTreeMap<u64, usize>>,
    /// The requests in progress, the most there were at once, and the same for the devices
    /// that are gone.
    in_progress: Cell<usize>,
    peak: Cell<usize>,
    gone_in_progress: Cell<usize>,
    gone_peak: Cell<usize>,
}

/// One request to a device of the [`Site`] in progress; counted off when it ends or is
/// dropped.
struct Asking<'a> {
    site: &'a Site,
    node: NodeId,
    gone: bool,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let site = self.site;
        site.looking.borrow_mut().remove(&self.node.raw());
        site.in_progress.set(site.in_progress.get() - 1);
        if self.gone {
            site.gone_in_progress.set(site.gone_in_progress.get() - 1);
        }
    }
}

impl Site {
    fn new(lookup: Duration) -> Self {
        Self {
            lookup,
            looking: RefCell::new(BTreeMap::new()),
            asked: RefCell::new(BTreeMap::new()),
            in_progress: Cell::new(0),
            peak: Cell::new(0),
            gone_in_progress: Cell::new(0),
            gone_peak: Cell::new(0),
        }
    }

    fn asked(&self, node: NodeId) -> usize {
        self.asked.borrow().get(&node.raw()).copied().unwrap_or(0)
    }

    /// One subscribe request to `node`: the lookup and, for a device that is found, the
    /// exchange.
    async fn attempt(&self, node: NodeId, device: Device) -> Result<Primed, Error> {
        let sleep = |time: Duration| {
            Timer::after(embassy_time::Duration::from_micros(
                u64::try_from(time.as_micros()).unwrap(),
            ))
        };
        let asked = {
            let mut asked = self.asked.borrow_mut();
            let asked = asked.entry(node.raw()).or_insert(0);
            *asked += 1;
            *asked
        };
        let gone = matches!(device, Device::Gone);
        self.in_progress.set(self.in_progress.get() + 1);
        self.peak.set(self.peak.get().max(self.in_progress.get()));
        if gone {
            self.gone_in_progress.set(self.gone_in_progress.get() + 1);
            self.gone_peak
                .set(self.gone_peak.get().max(self.gone_in_progress.get()));
        }
        let asking = Asking {
            site: self,
            node,
            gone,
        };
        self.looking
            .borrow_mut()
            .insert(node.raw(), embassy_time::Instant::now());
        let found = match device {
            Device::There => true,
            Device::Gone => false,
            Device::Late => asked > 1,
        };
        if !found {
            sleep(self.lookup).await;
            return Err(Error::NodeUnreachable(node));
        }
        sleep(Duration::from_millis(20)).await;
        self.looking.borrow_mut().remove(&node.raw());
        sleep(Duration::from_millis(10)).await;
        drop(asking);
        Ok(primed(u32::try_from(node.raw() & 0xFFFF).unwrap(), LONG))
    }

    /// Starts a subscription on `node` the way the command of the product does.
    fn subscribe<'a>(
        &'a self,
        controller: &'a Controller,
        tasks: &LocalTasks<'a>,
        node: NodeId,
        device: Device,
    ) -> Pending<Result<SubscriptionId, Error>> {
        let (id, end) = controller.reserve_subscription(node).unwrap();
        let (reply, future) = Reply::new();
        tasks.spawn(0, async move {
            let attempt = || self.attempt(node, device);
            let lookup = || self.looking.borrow().get(&node.raw()).copied();
            controller
                .subscribe(node, id, &end, reply, attempt, lookup)
                .await;
        });
        Pending::new(future)
    }
}

fn impatient(subscriptions: usize) -> Bench {
    let mut bench = Bench::holding(subscriptions, None);
    bench.controller.patience = SHORT_PATIENCE;
    bench
}

/// The start of a controller with 128 devices of which 60 are gone, the worst way round: the
/// subscriptions of those that are gone are asked for first. The devices that are there are
/// subscribed after the short lookups of the absent ones, not after their whole ones, and
/// none of them is asked twice. The absent ones wait for their patient lookup meanwhile, a
/// few at a time.
#[test]
fn absent_devices_ahead_cost_the_others_a_short_lookup_each_round() {
    const GONE: u64 = 60;
    const THERE: u64 = 68;
    // Twelve times the patience. Without the rule the devices that are there would wait
    // for five rounds of whole lookups, six seconds.
    let site = Site::new(SHORT_PATIENCE * 12);
    let bench = impatient(256);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let started = Instant::now();
    let mut gone: Vec<_> = (0..GONE)
        .map(|number| site.subscribe(controller, &tasks, node(number), Device::Gone))
        .collect();
    let mut there: Vec<_> = (GONE..GONE + THERE)
        .map(|number| site.subscribe(controller, &tasks, node(number), Device::There))
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();

    let subscribed = driver.run(jobs.as_mut(), PATIENCE, || {
        there.iter_mut().all(|request| request.arrived())
    });
    let took = started.elapsed();
    assert!(subscribed, "every device that is there is subscribed");
    println!(
        "{THERE} devices behind {GONE} absent ones, lookups of {:?} cut after \
         {SHORT_PATIENCE:?}: all subscribed after {took:?}",
        site.lookup
    );
    for request in &mut there {
        assert!(matches!(request.answer.take().flatten(), Some(Ok(_))));
    }
    for number in GONE..GONE + THERE {
        assert_eq!(site.asked(node(number)), 1, "node {number} is asked once");
    }
    // One short lookup for every round of absent devices, and what the devices that are
    // there need themselves: under a second here. The bound leaves three seconds for a
    // machine that is busy and still tells the rule from its absence.
    let rounds =
        u32::try_from(GONE.div_ceil(u64::try_from(SUBSCRIBE_SLOTS - ABSENT_SLOTS).unwrap()))
            .unwrap();
    let bound = SHORT_PATIENCE * rounds + Duration::from_secs(3);
    assert!(bound < site.lookup * 5);
    assert!(took <= bound, "{took:?} behind {GONE} absent devices");

    // The absent ones are not answered yet: they have their patient lookups before them,
    // as many at a time as there are slots for them.
    assert!(gone.iter_mut().all(|request| !request.arrived()));
    assert_eq!(site.peak.get(), SUBSCRIBE_SLOTS);
    assert_eq!(controller.absent.in_use(), ABSENT_SLOTS);
    assert_eq!(
        controller.absent.waiting(),
        usize::try_from(GONE).unwrap() - ABSENT_SLOTS
    );
    assert_eq!(site.gone_in_progress.get(), ABSENT_SLOTS);
}

/// Devices that were not found last are asked from their own queue from the first moment:
/// they never hold more slots than that queue has, so the devices that are there do not
/// wait for them at all. Each of them is answered once, after a lookup that had its whole
/// time, and stays absent.
#[test]
fn devices_known_as_absent_hold_nobody_up() {
    const GONE: u64 = 12;
    const THERE: u64 = 68;
    // Without the rule the absent devices would hold every slot for this long.
    let site = Site::new(Duration::from_secs(4));
    let bench = impatient(256);
    let controller = &bench.controller;
    for number in 0..GONE {
        controller.note_absent(node(number));
    }
    let tasks = LocalTasks::new();
    let started = Instant::now();
    let mut gone: Vec<_> = (0..GONE)
        .map(|number| site.subscribe(controller, &tasks, node(number), Device::Gone))
        .collect();
    let mut there: Vec<_> = (GONE..GONE + THERE)
        .map(|number| site.subscribe(controller, &tasks, node(number), Device::There))
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();

    let subscribed = driver.run(jobs.as_mut(), PATIENCE, || {
        there.iter_mut().all(|request| request.arrived())
    });
    let took = started.elapsed();
    assert!(subscribed, "every device that is there is subscribed");
    println!(
        "{THERE} devices behind {GONE} devices known as absent: all subscribed after {took:?}"
    );
    // A quarter of a second of their own work; never a whole lookup.
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(site.gone_peak.get(), ABSENT_SLOTS);

    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        gone.iter_mut().all(|request| request.arrived())
    });
    assert!(answered, "every absent device is answered");
    for (number, request) in (0..GONE).zip(&mut gone) {
        assert_eq!(
            request.answer.take().flatten(),
            Some(Err(Error::NodeUnreachable(node(number))))
        );
        assert_eq!(site.asked(node(number)), 1, "node {number} is asked once");
        assert!(controller.absence_of(node(number)).is_some());
    }
    assert_eq!(site.gone_peak.get(), ABSENT_SLOTS);
    assert_eq!(
        held_subscriptions(controller),
        usize::try_from(THERE).unwrap()
    );
    assert_eq!(
        (controller.absent.in_use(), controller.absent.waiting()),
        (0, 0)
    );
    assert_eq!(
        (
            controller.subscribing.in_use(),
            controller.subscribing.waiting()
        ),
        (0, 0)
    );
}

/// What the product sees of a turn that is given up: nothing. A device that is gone is
/// answered once, as not reached, after the short lookup and the patient one; a device whose
/// first answer was lost is established by the second question, without an error on the way,
/// and does not count as absent afterwards.
#[test]
fn a_turn_given_up_is_no_answer_to_the_product() {
    let site = Site::new(SHORT_PATIENCE * 5);
    let bench = impatient(8);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let started = Instant::now();
    let mut gone = site.subscribe(controller, &tasks, node(1), Device::Gone);
    let mut late = site.subscribe(controller, &tasks, node(2), Device::Late);
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();

    assert!(driver.run(jobs.as_mut(), PATIENCE, || late.arrived()));
    assert!(matches!(late.answer.take().flatten(), Some(Ok(_))));
    assert!(started.elapsed() >= SHORT_PATIENCE);
    assert_eq!(site.asked(node(2)), 2);
    assert!(controller.absence_of(node(2)).is_none());

    assert!(driver.run(jobs.as_mut(), PATIENCE, || gone.arrived()));
    assert_eq!(
        gone.answer.take().flatten(),
        Some(Err(Error::NodeUnreachable(node(1))))
    );
    assert!(started.elapsed() >= SHORT_PATIENCE + site.lookup);
    assert_eq!(site.asked(node(1)), 2);
    assert!(controller.absence_of(node(1)).is_some());

    // One event for the device that is there, none for the other.
    let events = bench.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(matches!(
        events[0],
        ControllerEvent::SubscriptionEstablished { node: established, .. } if established == node(2)
    ));
    assert_eq!(held_subscriptions(controller), 1);
}

/// A device that counts as absent and shows up while its subscription waits among those of
/// the absent ones does not wait there any longer: it is established among the others, while
/// the queue of the absent is still full. Forgetting a node also ends what was known of it.
#[test]
fn a_device_that_shows_up_leaves_the_queue_of_the_absent() {
    let site = Site::new(Duration::from_secs(30));
    let bench = impatient(16);
    let controller = &bench.controller;
    for number in 0..=u64::try_from(ABSENT_SLOTS).unwrap() + 1 {
        controller.note_absent(node(number));
    }
    let tasks = LocalTasks::new();
    // The queue of the absent is full of devices that are gone; two more wait behind them.
    let _gone: Vec<_> = (0..u64::try_from(ABSENT_SLOTS).unwrap())
        .map(|number| site.subscribe(controller, &tasks, node(number), Device::Gone))
        .collect();
    let back = node(u64::try_from(ABSENT_SLOTS).unwrap());
    let forgotten = node(u64::try_from(ABSENT_SLOTS).unwrap() + 1);
    let mut returned = site.subscribe(controller, &tasks, back, Device::There);
    let mut other = site.subscribe(controller, &tasks, forgotten, Device::There);
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();

    assert!(!driver.run(jobs.as_mut(), SHORT_PATIENCE * 3, || {
        returned.arrived() || other.arrived()
    }));
    assert_eq!(controller.absent.waiting(), 2);
    assert_eq!((site.asked(back), site.asked(forgotten)), (0, 0));

    // It announces itself, as a device does that is switched on.
    controller.note_present(back);
    assert!(driver.run(jobs.as_mut(), PATIENCE, || returned.arrived()));
    assert!(matches!(returned.answer.take().flatten(), Some(Ok(_))));
    assert_eq!(controller.absent.in_use(), ABSENT_SLOTS);
    assert_eq!(controller.absent.waiting(), 1);
    assert!(controller.absence_of(back).is_none());

    // Forgetting a node ends its subscriptions, and nothing is remembered of it.
    controller.forget(&bench.matter, forgotten);
    assert!(driver.run(jobs.as_mut(), PATIENCE, || other.arrived()));
    assert_eq!(
        other.answer.take().flatten(),
        Some(Err(Error::NodeUnreachable(forgotten)))
    );
    assert!(controller.absence_of(forgotten).is_none());
    assert_eq!(controller.absent.waiting(), 0);
    assert_eq!(site.asked(forgotten), 0);
}

/// Many commands to one node at once take turns, [`NODE_SLOTS`] at a time, in the order
/// they were asked for; those that wait hold no slot, so a command to another node is
/// carried out at once, and one that is given up while it waits leaves nothing behind.
#[test]
fn commands_to_one_node_take_turns_and_hold_up_no_other_node() {
    const COMMANDS: usize = 40;
    let busy_node = node(1);
    let bench = Bench::holding(4, None);
    let controller = &bench.controller;
    let tasks = LocalTasks::new();
    let answer = Rc::new(Signal::new());
    let in_progress = Rc::new(Cell::new(0_usize));
    let peak = Rc::new(Cell::new(0_usize));
    let begun = Rc::new(RefCell::new(Vec::new()));
    let mut commands: Vec<_> = (0..COMMANDS)
        .map(|number| {
            let (reply, future) = Reply::new();
            let answer = Rc::clone(&answer);
            let (in_progress, peak) = (Rc::clone(&in_progress), Rc::clone(&peak));
            let begun = Rc::clone(&begun);
            tasks.spawn(0, async move {
                let work = async {
                    begun.borrow_mut().push(number);
                    in_progress.set(in_progress.get() + 1);
                    peak.set(peak.get().max(in_progress.get()));
                    answer.wait().await;
                    // An exchange with the node, as long as a real one.
                    Timer::after(embassy_time::Duration::from_millis(2)).await;
                    in_progress.set(in_progress.get() - 1);
                    Ok(number)
                };
                controller.interact(busy_node, reply, work).await;
            });
            Pending::new(future)
        })
        .collect();
    let mut jobs = pin!(select(tasks.run(), controller.watch()));
    let mut driver = Driver::new();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(*begun.borrow(), [0, 1, 2]);
    assert_eq!(controller.per_node.in_use(busy_node.raw()), NODE_SLOTS);
    assert_eq!(
        controller.per_node.waiting(busy_node.raw()),
        COMMANDS - NODE_SLOTS
    );
    // Those that wait for the node hold no slot.
    assert_eq!(
        (
            controller.exchanges.in_use(),
            controller.exchanges.waiting()
        ),
        (NODE_SLOTS, 0)
    );

    // Another node is not held up, and neither is a subscription on it.
    let (reply, future) = Reply::new();
    tasks.spawn(0, async move {
        controller
            .interact(node(2), reply, async { Ok(1_u8) })
            .await;
    });
    let mut elsewhere = Pending::new(future);
    let mut subscription = subscribe(controller, &tasks, node(2), answering(Duration::ZERO, 2));
    assert!(driver.run(jobs.as_mut(), PATIENCE, || {
        elsewhere.arrived() && subscription.arrived()
    }));
    assert_eq!(elsewhere.answer.take().flatten(), Some(Ok(1)));
    assert!(matches!(subscription.answer.take().flatten(), Some(Ok(_))));

    // The last one is given up while it waits: it is never carried out.
    commands[COMMANDS - 1].give_up();
    driver.run(jobs.as_mut(), Duration::ZERO, || false);
    assert_eq!(
        controller.per_node.waiting(busy_node.raw()),
        COMMANDS - NODE_SLOTS - 1
    );

    answer.raise();
    let answered = driver.run(jobs.as_mut(), PATIENCE, || {
        commands[..COMMANDS - 1]
            .iter_mut()
            .all(|command| command.arrived())
    });
    assert!(answered, "every command is carried out");
    for (number, command) in commands[..COMMANDS - 1].iter_mut().enumerate() {
        assert_eq!(command.answer.take().flatten(), Some(Ok(number)));
    }
    assert_eq!(peak.get(), NODE_SLOTS);
    assert_eq!(*begun.borrow(), (0..COMMANDS - 1).collect::<Vec<_>>());
    assert_eq!(controller.per_node.busy_nodes(), 0);
    assert_eq!(
        (
            controller.exchanges.in_use(),
            controller.exchanges.waiting()
        ),
        (0, 0)
    );
}
