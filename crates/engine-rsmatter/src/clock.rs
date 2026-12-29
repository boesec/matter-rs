//! The node's time: the clock of the host, as soon as that clock is plausible.
//!
//! rs-matter keeps the time of a node as one value and the moment it was set. By itself it
//! starts with the time it was built at and learns another one only when an administrator
//! sends `SetUTCTime`; nobody corrects it when that administrator's clock was wrong. The host
//! of this node usually has a synchronised clock, so [`HostClock`] puts the host's time in
//! that place.
//!
//! rs-matter has no hook to ask a clock with. Everything of the node runs on one thread and
//! in one future, though, so [`HostClock::before_every_poll`] sets the time before each poll
//! of it: whatever the node does with the time, the host was asked in the same poll. A
//! correction of the host's clock is followed that way too, forwards and backwards.
//!
//! A host clock before the build of the program is not the time: a board without a battery
//! starts in 1970, or with the last time it wrote down. The node is left alone then, and the
//! host takes over once its clock is set. The host's clock itself is only ever read.

use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::num::NonZeroU8;
use std::pin::pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rs_matter::Matter;
use rs_matter::dm::clusters::time_sync::{
    AttributeId, ClusterHandler as _, CommandId, HandlerAdaptor, SetUTCTimeRequest, StatusCode,
    TimeGranularity, TimeSource, TimeSyncHandler,
};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{
    AttrChangeNotifier, Dataver, DmError, DmErrorCode, Handler, HandlerContext, ImStatusErrorCode,
    InvokeContext, InvokeReply, LifecycleOp, MatchContext, NonBlockingHandler, ReadContext,
    ReadReply, WriteContext,
};
use rs_matter::utils::epoch::{FIRMWARE_BUILD_MATTER_US, MATTER_EPOCH_SECS};

/// The Time Synchronization cluster.
const TIME_SYNC: u32 = TimeSyncHandler::CLUSTER.id;

/// How the node says where its time comes from: the specification has no name for the clock of
/// a host, and this one stands for a source that is not in its list.
const SOURCE: TimeSource = TimeSource::Unknown;

/// How exact the node says its time is: the least it can say of a time it has. Whether the
/// host's clock is synchronised, and how well, is not known here.
const GRANULARITY: TimeGranularity = TimeGranularity::Minutes;

/// Reads the clock of the host. Tests move one of their own.
pub(crate) type ReadClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The clock of this machine.
pub(crate) fn system_clock() -> ReadClock {
    Arc::new(SystemTime::now)
}

/// The host's clock as the source of the node's time.
pub(crate) struct HostClock {
    read: ReadClock,
    /// Whether the clock was plausible when it was last read; `None` before the first time.
    plausible: Cell<Option<bool>>,
}

impl HostClock {
    pub(crate) fn new(read: ReadClock) -> Self {
        Self {
            read,
            plausible: Cell::new(None),
        }
    }

    /// The host's time in microseconds since the Matter epoch, unless it is before the build
    /// of the program.
    fn now(&self) -> Option<u64> {
        let since = (self.read)().duration_since(UNIX_EPOCH).ok()?;
        let unix = u64::try_from(since.as_micros()).ok()?;
        unix.checked_sub(MATTER_EPOCH_SECS * 1_000_000)
            .filter(|now| *now >= FIRMWARE_BUILD_MATTER_US)
    }

    /// Gives `matter` the time of the host and returns whether the host has one. A node whose
    /// host has none keeps the time it has.
    ///
    /// `notifier` hears of it when the node has its time from the host from now on, not every
    /// time the clock is read: subscribers are not told that time passes.
    pub(crate) fn follow(&self, matter: &Matter<'_>, notifier: &dyn AttrChangeNotifier) -> bool {
        let now = self.now();
        if self.plausible.replace(Some(now.is_some())) != Some(now.is_some()) {
            if now.is_some() {
                log::info!("the node takes its time from the clock of the host");
            } else {
                log::warn!(
                    "the clock of the host is before the build of this program: the node does \
                     not take its time from it until it is set"
                );
            }
        }
        let Some(now) = now else {
            return false;
        };
        let taken_over = matter.with_state(|state| {
            let before = state.rtc.utc_time_source();
            state.rtc.set_utc_time(now, GRANULARITY, SOURCE, &());
            before != SOURCE
        });
        if taken_over {
            for attribute in [
                AttributeId::UTCTime,
                AttributeId::Granularity,
                AttributeId::TimeSource,
            ] {
                notifier.notify_attr_changed(ROOT_ENDPOINT_ID, TIME_SYNC, attribute as _);
            }
        }
        true
    }

    /// Runs `node`, everything that works with `matter`, and gives it the time of the host
    /// before every poll.
    pub(crate) async fn before_every_poll<F: Future>(
        &self,
        matter: &Matter<'_>,
        notifier: &dyn AttrChangeNotifier,
        node: F,
    ) -> F::Output {
        let mut node = pin!(node);
        poll_fn(|cx| {
            self.follow(matter, notifier);
            node.as_mut().poll(cx)
        })
        .await
    }
}

/// The Time Synchronization cluster of the node: rs-matter's, except that `SetUTCTime` does
/// not move a node that has its time from the host.
///
/// The specification lets a node decide whether it takes the time it is given, unless it has
/// none, and wants the cluster's status `TimeNotAccepted` from one that does not take it
/// (Matter Core Specification, section 11.17.9.1).
pub(crate) struct TimeSync<'a> {
    inner: HandlerAdaptor<TimeSyncHandler<'a>>,
    matter: &'a Matter<'a>,
    clock: &'a HostClock,
}

impl<'a> TimeSync<'a> {
    pub(crate) fn new(dataver: Dataver, matter: &'a Matter<'a>, clock: &'a HostClock) -> Self {
        Self {
            inner: TimeSyncHandler::new(dataver, matter).adapt(),
            matter,
            clock,
        }
    }

    /// Whether this handler serves `cluster` on `endpoint`.
    pub(crate) fn serves(endpoint: u16, cluster: u32) -> bool {
        endpoint == ROOT_ENDPOINT_ID && cluster == TIME_SYNC
    }
}

/// Whether `ctx` is a `SetUTCTime` that can be read. One that cannot is rs-matter's to refuse.
fn sets_time(ctx: &impl InvokeContext) -> bool {
    let request = SetUTCTimeRequest::new(ctx.data().clone());
    ctx.cmd().cmd_id == CommandId::SetUTCTime as u32
        && request.utc_time().is_ok()
        && request.granularity().is_ok()
}

impl Handler for TimeSync<'_> {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), DmError> {
        self.inner.read(ctx, reply)
    }

    fn write(&self, ctx: impl WriteContext) -> Result<(), DmError> {
        self.inner.write(ctx)
    }

    fn invoke(&self, ctx: impl InvokeContext, reply: impl InvokeReply) -> Result<(), DmError> {
        if sets_time(&ctx) && self.clock.follow(self.matter, &ctx) {
            log::debug!("SetUTCTime is not accepted: the node has its time from the host");
            ctx.cmd()
                .set_cluster_status(NonZeroU8::new(StatusCode::TimeNotAccepted as u8));
            return Err(DmErrorCode::Status(ImStatusErrorCode::Failure).into());
        }
        self.inner.invoke(ctx, reply)
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        self.inner.bump_dataver(ctx);
    }

    fn lifecycle(
        &self,
        ctx: impl HandlerContext,
        op: LifecycleOp,
    ) -> Result<(), rs_matter::error::Error> {
        self.inner.lifecycle(ctx, op)
    }

    fn run(
        &self,
        ctx: impl HandlerContext,
    ) -> impl Future<Output = Result<(), rs_matter::error::Error>> {
        self.inner.run(ctx)
    }
}

impl NonBlockingHandler for TimeSync<'_> {}

#[cfg(test)]
pub(crate) mod simulated {
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rs_matter::utils::epoch::{FIRMWARE_BUILD_MATTER_US, MATTER_EPOCH_SECS};

    use super::ReadClock;

    /// One day in seconds.
    pub(crate) const DAY: u64 = 24 * 60 * 60;

    /// The clock of a host that shows what a test sets it to, and stands still in between.
    #[derive(Clone)]
    pub(crate) struct SimulatedClock(Arc<Mutex<SystemTime>>);

    impl SimulatedClock {
        /// A clock that starts with the Unix epoch, as that of a board without a battery.
        pub(crate) fn unset() -> Self {
            Self(Arc::new(Mutex::new(UNIX_EPOCH)))
        }

        /// A clock that shows `matter_us`.
        pub(crate) fn at(matter_us: u64) -> Self {
            let clock = Self::unset();
            clock.set(matter_us);
            clock
        }

        /// Sets the clock to `matter_us`, microseconds since the Matter epoch.
        pub(crate) fn set(&self, matter_us: u64) {
            self.show(
                UNIX_EPOCH
                    + Duration::from_secs(MATTER_EPOCH_SECS)
                    + Duration::from_micros(matter_us),
            );
        }

        pub(crate) fn show(&self, time: SystemTime) {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = time;
        }

        /// What the node reads this clock through.
        pub(crate) fn reader(&self) -> ReadClock {
            let clock = Arc::clone(&self.0);
            Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner))
        }
    }

    /// `days` after the build, in microseconds since the Matter epoch: a time no real clock
    /// had when the program was built.
    pub(crate) fn after_build(days: u64) -> u64 {
        FIRMWARE_BUILD_MATTER_US + days * DAY * 1_000_000
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::{Future as _, poll_fn};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, UNIX_EPOCH};

    use rs_matter::Matter;
    use rs_matter::dm::AttrChangeNotifier;
    use rs_matter::dm::clusters::time_sync::{TimeGranularity, TimeSource, UtcTime};
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::utils::epoch::FIRMWARE_BUILD_MATTER_US;

    use super::HostClock;
    use super::simulated::{DAY, SimulatedClock, after_build};
    use crate::matter::{OwnedMatter, new_matter};

    fn node() -> OwnedMatter<'static> {
        new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540)
    }

    /// Whether the node has the time `expected` and counts from there: less than a day passes
    /// while a test runs, and the times of a test are days apart.
    fn has_time(matter: &Matter<'_>, expected: u64) -> bool {
        match matter.with_state(|state| state.rtc.utc_time()) {
            UtcTime::Reliable(now) => (expected..expected + DAY * 1_000_000).contains(&now),
            UtcTime::LastKnown(_) => false,
        }
    }

    fn said(matter: &Matter<'_>) -> (TimeGranularity, TimeSource) {
        matter.with_state(|state| {
            (
                state.rtc.utc_time_granularity(),
                state.rtc.utc_time_source(),
            )
        })
    }

    /// The attributes that were reported as changed.
    #[derive(Default)]
    struct Recorder(RefCell<Vec<(u16, u32, u32)>>);

    impl AttrChangeNotifier for Recorder {
        fn notify_attr_changed(&self, endpoint: u16, cluster: u32, attribute: u32) {
            self.0.borrow_mut().push((endpoint, cluster, attribute));
        }

        fn notify_cluster_changed(&self, _: u16, _: u32) {
            panic!("only attributes change");
        }

        fn notify_endpoint_changed(&self, _: u16) {
            panic!("only attributes change");
        }

        fn notify_all_changed(&self) {
            panic!("only attributes change");
        }
    }

    #[test]
    fn the_build_of_the_program_is_the_earliest_plausible_time() {
        let host = SimulatedClock::unset();
        let clock = HostClock::new(host.reader());
        assert_eq!(clock.now(), None);
        host.show(UNIX_EPOCH - Duration::from_secs(1));
        assert_eq!(clock.now(), None);
        host.set(0);
        assert_eq!(clock.now(), None);
        host.set(FIRMWARE_BUILD_MATTER_US - 1);
        assert_eq!(clock.now(), None);
        host.set(FIRMWARE_BUILD_MATTER_US);
        assert_eq!(clock.now(), Some(FIRMWARE_BUILD_MATTER_US));
        host.set(after_build(4000) + 7);
        assert_eq!(clock.now(), Some(after_build(4000) + 7));
    }

    #[test]
    fn a_host_clock_before_the_build_changes_nothing() {
        let matter = node();
        let heard = Recorder::default();
        let clock = HostClock::new(SimulatedClock::unset().reader());

        assert!(!clock.follow(&matter, &heard));

        assert_eq!(
            matter.with_state(|state| state.rtc.utc_time()),
            UtcTime::LastKnown(FIRMWARE_BUILD_MATTER_US)
        );
        assert_eq!(said(&matter), (TimeGranularity::NoTime, TimeSource::None));
        assert!(heard.0.borrow().is_empty());
    }

    /// The node follows the host in both directions, and subscribers hear of the new source,
    /// not of every reading.
    #[test]
    fn a_plausible_host_clock_is_the_time_of_the_node() {
        let matter = node();
        let heard = Recorder::default();
        let host = SimulatedClock::at(after_build(30));
        let clock = HostClock::new(host.reader());

        assert!(clock.follow(&matter, &heard));
        assert!(has_time(&matter, after_build(30)));
        assert_eq!(
            said(&matter),
            (TimeGranularity::Minutes, TimeSource::Unknown)
        );
        assert_eq!(
            heard.0.take(),
            [(0, 0x0038, 0), (0, 0x0038, 1), (0, 0x0038, 2)]
        );

        for days in [40, 20] {
            host.set(after_build(days));
            assert!(clock.follow(&matter, &heard));
            assert!(has_time(&matter, after_build(days)), "{days} days");
        }
        assert!(heard.0.borrow().is_empty());
    }

    /// A host that loses its clock leaves the node with the time it had, which goes on.
    #[test]
    fn a_host_clock_that_becomes_implausible_is_left() {
        let matter = node();
        let host = SimulatedClock::at(after_build(30));
        let clock = HostClock::new(host.reader());
        assert!(clock.follow(&matter, &()));

        host.show(UNIX_EPOCH);
        assert!(!clock.follow(&matter, &()));
        assert!(has_time(&matter, after_build(30)));
    }

    /// The host takes over from an administrator as soon as its clock is set.
    #[test]
    fn the_host_takes_over_from_an_administrator() {
        let matter = node();
        let heard = Recorder::default();
        let host = SimulatedClock::unset();
        let clock = HostClock::new(host.reader());
        clock.follow(&matter, &heard);
        matter.with_state(|state| {
            state.rtc.set_utc_time(
                after_build(500),
                TimeGranularity::Milliseconds,
                TimeSource::Admin,
                &(),
            )
        });
        clock.follow(&matter, &heard);
        assert!(has_time(&matter, after_build(500)));
        assert_eq!(said(&matter), (TimeGranularity::Seconds, TimeSource::Admin));

        host.set(after_build(30));
        clock.follow(&matter, &heard);
        assert!(has_time(&matter, after_build(30)));
        assert_eq!(
            said(&matter),
            (TimeGranularity::Minutes, TimeSource::Unknown)
        );
        assert_eq!(heard.0.borrow().len(), 3);
    }

    /// Whatever a poll of the node does with the time, it is the host's at that poll.
    #[test]
    fn every_poll_of_the_node_has_the_time_of_the_host() {
        let matter = node();
        let host = SimulatedClock::unset();
        let clock = HostClock::new(host.reader());
        let seen = RefCell::new(Vec::new());
        let job = poll_fn(|_| {
            seen.borrow_mut().push(
                [30, 60]
                    .into_iter()
                    .find(|days| has_time(&matter, after_build(*days))),
            );
            Poll::<()>::Pending
        });
        let mut run = pin!(clock.before_every_poll(&matter, &(), job));
        let mut cx = Context::from_waker(Waker::noop());

        assert!(run.as_mut().poll(&mut cx).is_pending());
        host.set(after_build(30));
        assert!(run.as_mut().poll(&mut cx).is_pending());
        host.set(after_build(60));
        assert!(run.as_mut().poll(&mut cx).is_pending());

        assert_eq!(*seen.borrow(), [None, Some(30), Some(60)]);
    }
}
