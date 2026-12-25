//! The driver of the subscription state machine for an async product.

use alloc::vec::Vec;
use core::future::poll_fn;
use core::task::{Context, Poll};
use core::time::Duration;

use matter_rs_engine::{
    BoxFuture, ControllerEvent, ControllerRunning, NodeId, SubscribeRequest, SubscriptionId,
};

use super::machine::{Action, AttemptId, SubscriptionMachine};
use super::{HandleInfo, ManagerEvent, SubscriptionHandle};
use crate::backoff::RandomSource;
use crate::error::Error;

type EngineError = matter_rs_engine::Error;

/// The time, and a way to wait for it: what a product injects so that the manager names
/// neither a clock nor an executor.
///
/// A moment is a [`Duration`] since an origin of the timer's choosing. The clock must never
/// go back.
pub trait Timer: Send + Sync {
    /// The current moment.
    fn now(&self) -> Duration;

    /// A future that completes once [`now`](Self::now) has reached `moment`. It may be
    /// dropped before.
    fn sleep_until(&self, moment: Duration) -> BoxFuture<'_, ()>;
}

/// Keeps subscriptions alive on a running controller. See the [parent module](super) for the
/// rules and the events.
///
/// The manager does its work inside [`next`](Self::next) (or [`poll_next`](Self::poll_next)):
/// it starts the attempts that are due, takes in their results and the engine's events and
/// sleeps until the next attempt. Nothing happens while `next` is not awaited. Attempts and
/// engine events are kept in the manager, not in the future `next` returns, so that future
/// may be dropped at any time and nothing is lost: a consumer can wait for `next` and for its
/// own commands at once and call [`subscribe`](Self::subscribe) in between.
///
/// Dropping the manager ends nothing on the engine: unsubscribe the handles first, or stop
/// the controller, which ends its subscriptions.
pub struct SubscriptionManager<'a, R> {
    engine: &'a dyn ControllerRunning,
    timer: &'a dyn Timer,
    machine: SubscriptionMachine<R>,
    attempts: Vec<(
        AttemptId,
        BoxFuture<'a, Result<SubscriptionId, EngineError>>,
    )>,
    /// Calls that end subscriptions on the engine; their results are not needed.
    endings: Vec<BoxFuture<'a, Result<(), EngineError>>>,
    engine_event: Option<BoxFuture<'a, Result<ControllerEvent, EngineError>>>,
    sleep: Option<(Duration, BoxFuture<'a, ()>)>,
    /// The engine's error once its event stream has ended.
    ended: Option<EngineError>,
}

impl<R> core::fmt::Debug for SubscriptionManager<'_, R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SubscriptionManager")
            .field("attempts", &self.attempts.len())
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl<'a, R: RandomSource> SubscriptionManager<'a, R> {
    /// A manager without subscriptions on the running controller `engine`. From here on the
    /// manager is the consumer of the engine's events. `random` spreads the waits of the
    /// resubscription schedule; it needs to be uniform, not secret.
    pub fn new(engine: &'a dyn ControllerRunning, timer: &'a dyn Timer, random: R) -> Self {
        Self {
            engine,
            timer,
            machine: SubscriptionMachine::new(random),
            attempts: Vec::new(),
            endings: Vec::new(),
            engine_event: None,
            sleep: None,
            ended: None,
        }
    }

    /// Subscribes to `request` on `node` and keeps the subscription alive until
    /// [`unsubscribe`](Self::unsubscribe). The first attempt starts with the next
    /// [`next`](Self::next); whether the node answers is told by the handle's events, not
    /// here.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with the engine's `InvalidRequest` for a request without any path or
    /// with a minimum interval above its maximum interval, with `CapacityExceeded` for more
    /// paths than the engine takes in one request, and with `NotRunning` after the engine
    /// stopped.
    pub fn subscribe(
        &mut self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> Result<SubscriptionHandle, Error> {
        let paths = request.attributes.len() + request.events.len();
        if let Some(max) = self.engine.capabilities().max_paths_per_request
            && paths > max
        {
            return Err(Error::Engine(EngineError::CapacityExceeded {
                what: "paths in one request",
            }));
        }
        self.machine.subscribe(self.timer.now(), node, request)
    }

    /// Ends the handle, in whatever state it is. No event of it follows. The subscription
    /// ends on the engine with the next [`next`](Self::next).
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSubscriptionHandle`] when the handle is not, or no longer, the
    /// manager's.
    pub fn unsubscribe(&mut self, handle: SubscriptionHandle) -> Result<(), Error> {
        self.machine.unsubscribe(handle)
    }

    /// What the manager knows about `handle`; `None` when the handle is not the manager's.
    #[must_use]
    pub fn info(&self, handle: SubscriptionHandle) -> Option<HandleInfo> {
        self.machine.info(handle)
    }

    /// The manager's handles, in the order they were handed out.
    pub fn handles(&self) -> impl Iterator<Item = SubscriptionHandle> + '_ {
        self.machine.handles()
    }

    /// When the next attempt that waits is due, on the timer's clock; `None` while none
    /// waits.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.machine.next_deadline()
    }

    /// Waits for the next event: one of a handle, or one of the engine that is not about a
    /// subscription of the manager. The future may be dropped; nothing is lost.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with the engine's error (`NotRunning`) once the engine's stop event
    /// has been delivered.
    pub async fn next(&mut self) -> Result<ManagerEvent, Error> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// The poll form of [`next`](Self::next), for a consumer that polls it next to other
    /// sources by hand.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<ManagerEvent, Error>> {
        loop {
            if let Some(event) = self.machine.poll_event() {
                return Poll::Ready(Ok(event));
            }
            if let Some(error) = &self.ended {
                return Poll::Ready(Err(Error::Engine(error.clone())));
            }
            let now = self.timer.now();
            let mut progressed = self.start_actions(now);
            progressed |= self.poll_attempts(now, cx);
            self.endings
                .retain_mut(|ending| ending.as_mut().poll(cx).is_pending());
            progressed |= self.poll_engine(now, cx);
            progressed |= self.poll_timer(now, cx);
            if !progressed {
                return Poll::Pending;
            }
        }
    }

    /// Starts the engine calls that are due. `true` when one was started.
    fn start_actions(&mut self, now: Duration) -> bool {
        let engine = self.engine;
        let mut started = false;
        while let Some(action) = self.machine.poll_action(now) {
            started = true;
            match action {
                Action::Subscribe {
                    attempt,
                    node,
                    request,
                } => self
                    .attempts
                    .push((attempt, engine.subscribe(node, request))),
                Action::Unsubscribe { subscription } => {
                    self.endings.push(engine.unsubscribe(subscription));
                }
            }
        }
        started
    }

    /// Takes in the attempts that ended. `true` when one did.
    fn poll_attempts(&mut self, now: Duration, cx: &mut Context<'_>) -> bool {
        let mut ended = false;
        let machine = &mut self.machine;
        self.attempts.retain_mut(|(attempt, call)| {
            let Poll::Ready(result) = call.as_mut().poll(cx) else {
                return true;
            };
            ended = true;
            match result {
                Ok(subscription) => machine.attempt_succeeded(now, *attempt, subscription),
                // The engine contract carries no wait a busy device asks for.
                Err(error) => machine.attempt_failed(now, *attempt, error, Duration::ZERO),
            }
            false
        });
        ended
    }

    /// Takes in one event of the engine. `true` when there was one, or the stream ended.
    fn poll_engine(&mut self, now: Duration, cx: &mut Context<'_>) -> bool {
        let engine = self.engine;
        let call = self.engine_event.get_or_insert_with(|| engine.next_event());
        let Poll::Ready(result) = call.as_mut().poll(cx) else {
            return false;
        };
        self.engine_event = None;
        match result {
            Ok(event) => {
                self.machine.handle_event(now, event);
                if self.machine.is_stopped() {
                    // The attempts ended with the controller.
                    self.attempts.clear();
                    self.endings.clear();
                    self.sleep = None;
                }
            }
            Err(error) => self.ended = Some(error),
        }
        true
    }

    /// Sleeps until the next attempt is due. `true` when it is due now.
    fn poll_timer(&mut self, now: Duration, cx: &mut Context<'_>) -> bool {
        let Some(deadline) = self.machine.next_deadline() else {
            self.sleep = None;
            return false;
        };
        if deadline <= now {
            self.sleep = None;
            return true;
        }
        let timer = self.timer;
        if self
            .sleep
            .as_ref()
            .is_none_or(|(until, _)| *until != deadline)
        {
            self.sleep = Some((deadline, timer.sleep_until(deadline)));
        }
        let woke = self
            .sleep
            .as_mut()
            .is_some_and(|(_, sleep)| sleep.as_mut().poll(cx).is_ready());
        if woke {
            self.sleep = None;
        }
        woke
    }
}
