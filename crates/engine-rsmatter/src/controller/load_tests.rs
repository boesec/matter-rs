//! The controller's turns and its liveness watch under load, without a network: the
//! controller of the engine thread with its tasks, driven on the test's thread, and devices
//! that are futures on embassy's timers, as the exchanges with real devices are.
//!
//! The timer queue is one for the process. What these tests count therefore also shows
//! whether the other tests of this binary, which run real nodes at the same time, leave the
//! queue alone.

use std::cell::Cell;
use std::future::Future;
use std::pin::{Pin, pin};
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
use super::super::{EXCHANGE_SLOTS, SETUP_SLOTS, SUBSCRIBE_SLOTS};
use super::Controller;
use super::tests::Bench;
use crate::channel::{Reply, ReplyFuture};
use crate::tasks::LocalTasks;

/// How long a test waits for something that has to happen. Far more than it takes: only a
/// defect makes a test wait this long.
const PATIENCE: Duration = Duration::from_secs(120);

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
    tasks.spawn(0, async move {
        controller.subscribe(node, id, &end, reply, attempt).await;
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
    assert!(busy.0 <= 20_000, "{} polls of the thread", busy.0);
    assert!(busy.1 <= 20_000, "{} polls of tasks", busy.1);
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
        .map(|_| {
            let (reply, future) = Reply::new();
            let answer = Rc::clone(&busy.answer);
            tasks.spawn(0, async move {
                let work = async {
                    answer.wait().await;
                    Ok(1_u8)
                };
                controller.interact(reply, work).await;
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
        controller.interact(reply, work).await;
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
    // A report is waited for where a device is being asked, not where a request waits.
    assert!(controller.is_establishing_on(node(0)));
    assert!(!controller.is_establishing_on(node(100)));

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
        controller.interact(reply, async { Ok(1_u8) }).await;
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
