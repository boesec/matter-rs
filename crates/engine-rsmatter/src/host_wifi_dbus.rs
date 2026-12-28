//! What the Wi-Fi backends that talk to a network service over D-Bus have in common: the
//! queue that sees every call through, the times they wait, and the way to the bus.
//!
//! **Every call is seen through by a task of its own.** What is asked of a backend is
//! queued ([`Job`]) and done by one worker, one after the other, whoever waits for the
//! answer ([`Asked`]). A join whose caller gave up is taken back by the worker like one
//! that failed.
//!
//! **Tests have no way to the system bus.** The network service of the machine the tests
//! run on is somebody's network: in the tests of this crate [`system_bus`] finds no
//! service, and a bus that is named must be a socket a test made
//! ([`only_a_bus_of_a_test`]).

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use async_io::Timer;
use futures_lite::future::or;
use matter_rs_engine::{JoinedWifi, WifiBand, WifiCredentials, WifiFault, WifiLimits, WifiNetwork};
use rs_matter::utils::zbus::{self, Connection};
use zruntime::SharedRuntime;

/// How long the backend waits, and how often it looks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Times {
    /// For the answer to one call.
    pub(crate) call: Duration,
    /// For a join, from the call of the node to the address on the network.
    /// `NetworkManager` itself waits 45 seconds for an address.
    pub(crate) join: Duration,
    /// For a scan.
    pub(crate) scan: Duration,
    /// How often the state of a join and the end of a scan are looked up.
    pub(crate) look: Duration,
}

impl Times {
    pub(crate) const DEFAULT: Self = Self {
        call: Duration::from_secs(10),
        join: Duration::from_secs(80),
        scan: Duration::from_secs(20),
        look: Duration::from_millis(500),
    };

    /// What a commissioner is told: the join and the calls around it.
    pub(crate) fn limits(&self, bands: Vec<WifiBand>) -> WifiLimits {
        WifiLimits {
            connect_time: whole_seconds(self.join + self.call),
            scan_time: whole_seconds(self.scan + self.call),
            bands,
        }
    }
}

/// `time` in whole seconds, rounded up, at least 1 and at most 255.
pub(crate) fn whole_seconds(time: Duration) -> Duration {
    let seconds = time.as_secs() + u64::from(time.subsec_nanos() > 0);
    Duration::from_secs(seconds.clamp(1, 255))
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The name of a D-Bus error, or what kind of error it is: what is logged of it. The text
/// of an error is left out, because `NetworkManager` may quote a setting in it.
pub(crate) fn error_name(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        zbus::Error::InputOutput(_) => String::from("input/output"),
        zbus::Error::Failure(_) => String::from("failure"),
        _ => String::from("other"),
    }
}

/// The band and the channel of a frequency in MHz; channel 0 for one that is no Wi-Fi
/// channel.
pub(crate) fn band_and_channel(frequency: u32) -> (WifiBand, u16) {
    let channel = |first: u32| u16::try_from((frequency - first) / 5).unwrap_or(0);
    match frequency {
        2484 => (WifiBand::Band2G4, 14),
        2412..=2472 => (WifiBand::Band2G4, channel(2407)),
        5160..=5885 => (WifiBand::Band5G, channel(5000)),
        5955..=7115 => (WifiBand::Band6G, channel(5950)),
        4000..=5924 => (WifiBand::Band5G, 0),
        5925.. => (WifiBand::Band6G, 0),
        _ => (WifiBand::Band2G4, 0),
    }
}

/// One-shot answer of the worker to a caller.
pub(crate) struct Slot<T> {
    state: Mutex<(Option<T>, Option<Waker>)>,
    /// The caller does not wait any more.
    given_up: AtomicBool,
}

impl<T> Slot<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, None)),
            given_up: AtomicBool::new(false),
        })
    }

    pub(crate) fn answer(&self, answer: T) {
        let mut state = lock(&self.state);
        state.0 = Some(answer);
        let waiter = state.1.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    pub(crate) fn given_up(&self) -> bool {
        self.given_up.load(Ordering::SeqCst)
    }
}

pub(crate) type Done = Arc<Slot<Result<(), WifiFault>>>;

pub(crate) enum Job {
    Probe(Done),
    Rights(Arc<Slot<Vec<String>>>),
    Scan(
        Option<Vec<u8>>,
        Arc<Slot<Result<Vec<WifiNetwork>, WifiFault>>>,
    ),
    Connect(WifiCredentials, Done),
    Commit(Done),
    Revert(Done),
    Forget(Done),
    Joined(Arc<Slot<Result<Option<JoinedWifi>, WifiFault>>>),
    /// Whether the network service of the backend runs the Wi-Fi interface.
    Runs(Arc<Slot<Result<bool, WifiFault>>>),
}

#[derive(Default)]
pub(crate) struct Jobs {
    queue: VecDeque<Job>,
    waiter: Option<Waker>,
    ended: bool,
}

/// What the backend and its worker share.
pub(crate) struct Shared {
    pub(crate) jobs: Mutex<Jobs>,
    /// Whether the worker runs.
    pub(crate) running: Mutex<bool>,
    /// The bands of the Wi-Fi device, as the last probe found them.
    pub(crate) bands: Mutex<Vec<WifiBand>>,
}

impl Shared {
    /// For a backend nothing was asked of yet.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            jobs: Mutex::new(Jobs::default()),
            running: Mutex::new(false),
            bands: Mutex::new(vec![WifiBand::Band2G4]),
        })
    }

    pub(crate) fn push(&self, job: Job) {
        let mut jobs = lock(&self.jobs);
        jobs.queue.push_back(job);
        let waiter = jobs.waiter.take();
        drop(jobs);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    /// The next job; `None` once the backend is gone and everything it asked for is done.
    pub(crate) async fn next(&self) -> Option<Job> {
        poll_fn(|context| {
            let mut jobs = lock(&self.jobs);
            if let Some(job) = jobs.queue.pop_front() {
                return Poll::Ready(Some(job));
            }
            if jobs.ended {
                return Poll::Ready(None);
            }
            jobs.waiter = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// A backend whose calls go through a queue.
pub(crate) trait Queued: Sync {
    /// What the backend and its worker share.
    fn shared(&self) -> &Arc<Shared>;

    /// The task that does the jobs of the queue, one after the other, until the queue ends
    /// ([`Shared::next`] gives `None`).
    fn worker(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

/// Hands `job` to the worker of `backend`, which is started when it is first needed.
/// `false` when there is no worker to be had.
fn submit(backend: &dyn Queued, job: Job) -> bool {
    let shared = backend.shared();
    let mut running = lock(&shared.running);
    if !*running {
        let worker = backend.worker();
        let ended = Arc::clone(shared);
        let task = async move {
            worker.await;
            *lock(&ended.running) = false;
        };
        match SharedRuntime::current() {
            Ok(runtime) => {
                runtime.spawn("matter-rs-host-wifi", task).detach();
                *running = true;
            }
            Err(error) => {
                log::warn!("cannot run the task that sets up the Wi-Fi of the host: {error}");
                return false;
            }
        }
    }
    drop(running);
    shared.push(job);
    true
}

/// Asks the worker of `backend` for something. `failed` is the answer when there is no
/// worker.
pub(crate) fn ask<T: Send + 'static>(
    backend: &dyn Queued,
    failed: T,
    job: impl FnOnce(Arc<Slot<T>>) -> Job,
) -> Asked<'_, T> {
    let slot = Slot::new();
    Asked {
        backend,
        job: Some(job(Arc::clone(&slot))),
        slot,
        failed: Some(failed),
        done: false,
        take_back: false,
    }
}

/// Ends the queue: the worker ends once it has done what was asked.
pub(crate) fn end(shared: &Shared) {
    let mut jobs = lock(&shared.jobs);
    jobs.ended = true;
    let waiter = jobs.waiter.take();
    drop(jobs);
    if let Some(waiter) = waiter {
        waiter.wake();
    }
}

/// A call that waits for the worker. The worker does what was asked whether or not this
/// is waited for, once it was polled.
pub(crate) struct Asked<'a, T> {
    backend: &'a dyn Queued,
    slot: Arc<Slot<T>>,
    /// The job, until it is handed to the worker.
    job: Option<Job>,
    failed: Option<T>,
    /// Whether the caller has its answer.
    done: bool,
    /// Whether a call that is given up is taken back.
    take_back: bool,
}

impl<T> Asked<'_, T> {
    pub(crate) fn taken_back_when_given_up(mut self) -> Self {
        self.take_back = true;
        self
    }
}

// Nothing in it is pinned: the answer is moved out of the slot.
impl<T> Unpin for Asked<'_, T> {}

impl<T> Future for Asked<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let asked = &mut *self;
        if let Some(job) = asked.job.take()
            && !submit(asked.backend, job)
        {
            asked.done = true;
            if let Some(failed) = asked.failed.take() {
                return Poll::Ready(failed);
            }
        }
        let mut state = lock(&asked.slot.state);
        if let Some(answer) = state.0.take() {
            drop(state);
            asked.done = true;
            return Poll::Ready(answer);
        }
        state.1 = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for Asked<'_, T> {
    /// A call nobody waits for any more: the worker is told, and a join is taken back
    /// whether the worker was still at it or had just answered.
    fn drop(&mut self) {
        if self.done || self.job.is_some() {
            return;
        }
        self.slot.given_up.store(true, Ordering::SeqCst);
        if self.take_back {
            self.backend.shared().push(Job::Revert(Slot::new()));
        }
    }
}

/// In the tests of this crate a bus is a socket a test made in the temporary directory,
/// and nothing else.
#[cfg(test)]
pub(crate) fn only_a_bus_of_a_test(address: &str) {
    let own = format!("unix:path={}/mrs-", std::env::temp_dir().display());
    let made_by_a_test = address
        .strip_prefix(&own)
        .is_some_and(|rest| rest.starts_with("nm-") || rest.starts_with("wpa-"));
    assert!(made_by_a_test, "a test names a bus that is not its own");
}

/// The system bus.
#[cfg(not(test))]
pub(crate) async fn system_bus() -> zbus::Result<Connection> {
    Connection::system().await
}

/// The tests of this crate have no way to the system bus: the network service of the
/// machine they run on is somebody's network. A backend that was given no bus of a test
/// finds no service.
#[cfg(test)]
#[allow(clippy::unused_async)]
pub(crate) async fn system_bus() -> zbus::Result<Connection> {
    Err(zbus::Error::Failure(String::from(
        "org.freedesktop.DBus.Error.ServiceUnknown: tests do not use the system bus",
    )))
}

/// A connection to the bus at `address`, or to the system bus when none is named; `None`
/// when it takes longer than `time`.
pub(crate) async fn connect(
    address: Option<&str>,
    time: Duration,
) -> Option<zbus::Result<Connection>> {
    let connecting = async {
        match address {
            None => system_bus().await,
            Some(address) => zbus::connection::Builder::address(address).build().await,
        }
    };
    within(time, connecting).await
}

/// `future`, or `None` when it takes longer than `time`.
pub(crate) async fn within<T>(time: Duration, future: impl Future<Output = T>) -> Option<T> {
    or(async { Some(future.await) }, async {
        Timer::after(time).await;
        None
    })
    .await
}
