//! What crosses between the product side and the engine thread: requests with their replies,
//! the event queue and the responses the product gives to commands and writes.
//!
//! Everything here is plain standard-library synchronisation: a mutex around the queues and
//! `Waker`s for the two sides. The product side's futures therefore hold nothing but an
//! `Arc<Shared>` and are `Send`; the engine thread registers the waker of its single-threaded
//! executor and is woken from the product side through it.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_engine::{
    AttributeValue, BluetoothAdvertising, ClusterId, CommissioningState, Correlation,
    EndpointDescription, EndpointId, Error, Event, EventId, FabricIndex, FabricInfo, PairingInfo,
    Response, StopReason, Value, Window,
};

/// The reply slot of one request: the engine thread completes it, the product side awaits it.
pub(crate) struct Reply<T> {
    inner: Arc<Mutex<ReplyInner<T>>>,
    completed: bool,
}

struct ReplyInner<T> {
    value: Option<T>,
    closed: bool,
    waker: Option<Waker>,
    /// Whether the future was dropped: nobody waits for the reply any more. Only the
    /// controller's requests can wait long enough on the engine thread for that to matter.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    abandoned: bool,
    /// The waker of the engine-side task that waits to learn that.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    engine: Option<Waker>,
}

impl<T> Reply<T> {
    /// A new slot and the future that waits for it.
    pub(crate) fn new() -> (Self, ReplyFuture<T>) {
        let inner = Arc::new(Mutex::new(ReplyInner {
            value: None,
            closed: false,
            waker: None,
            #[cfg(any(feature = "controller", feature = "self-update"))]
            abandoned: false,
            #[cfg(any(feature = "controller", feature = "self-update"))]
            engine: None,
        }));
        (
            Self {
                inner: Arc::clone(&inner),
                completed: false,
            },
            ReplyFuture(inner),
        )
    }

    /// Completes the slot with `value` and wakes the waiting side.
    pub(crate) fn complete(mut self, value: T) {
        self.completed = true;
        let mut inner = lock(&self.inner);
        inner.value = Some(value);
        inner.closed = true;
        if let Some(waker) = inner.waker.take() {
            waker.wake();
        }
    }

    /// Resolves when the waiting side has dropped its future: the request was given up, and
    /// work for it that has not begun need not begin.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    pub(crate) fn abandoned(&self) -> impl Future<Output = ()> + '_ {
        std::future::poll_fn(move |cx| {
            let mut inner = lock(&self.inner);
            if inner.abandoned {
                return Poll::Ready(());
            }
            inner.engine = Some(cx.waker().clone());
            Poll::Pending
        })
    }
}

impl<T> Drop for Reply<T> {
    /// A slot dropped without a value closes the future with `None`, so that the waiting side
    /// never hangs when the engine thread goes away.
    fn drop(&mut self) {
        if !self.completed {
            let mut inner = lock(&self.inner);
            inner.closed = true;
            if let Some(waker) = inner.waker.take() {
                waker.wake();
            }
        }
    }
}

/// The future side of a [`Reply`]: `None` when the slot was dropped without a value.
pub(crate) struct ReplyFuture<T>(Arc<Mutex<ReplyInner<T>>>);

impl<T> Future for ReplyFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = lock(&self.0);
        if let Some(value) = inner.value.take() {
            return Poll::Ready(Some(value));
        }
        if inner.closed {
            return Poll::Ready(None);
        }
        inner.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[cfg(any(feature = "controller", feature = "self-update"))]
impl<T> Drop for ReplyFuture<T> {
    /// Tells the engine thread that nobody waits for the reply any more.
    fn drop(&mut self) {
        let waker = {
            let mut inner = lock(&self.0);
            inner.abandoned = true;
            inner.engine.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// A request from the product side to the engine thread, with the slot for its reply.
pub(crate) enum Request {
    AddEndpoint(EndpointDescription, Reply<Result<(), Error>>),
    RemoveEndpoint(EndpointId, Reply<Result<(), Error>>),
    /// The product has added its endpoints: the node may answer.
    EndpointsReady(Reply<Result<(), Error>>),
    SetAttributes(Vec<AttributeValue>, Reply<Result<(), Error>>),
    EmitEvent {
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
        reply: Reply<Result<(), Error>>,
    },
    SetReachable(EndpointId, bool, Reply<Result<(), Error>>),
    CommissioningState(Reply<Result<CommissioningState, Error>>),
    OpenWindow(Window, Duration, Reply<Result<(), Error>>),
    CloseWindow(Reply<Result<(), Error>>),
    Fabrics(Reply<Result<Vec<FabricInfo>, Error>>),
    RemoveFabric(FabricIndex, Reply<Result<(), Error>>),
    PairingInfo(Reply<Result<PairingInfo, Error>>),
    /// What the node does about advertising over Bluetooth.
    BluetoothAdvertising(Reply<Result<BluetoothAdvertising, Error>>),
    /// What the node says about the Wi-Fi of its host.
    HostWifi(Reply<Result<matter_rs_engine::HostWifiState, Error>>),
    FactoryReset(Reply<Result<(), Error>>),
    Stop(Reply<Result<(), Error>>),
    /// Ends the node at once and without a word to anybody, as a killed process ends: what a
    /// restart after a crash looks like to the peers, for the in-process tests.
    #[cfg(all(test, feature = "controller"))]
    Halt(Reply<Result<(), Error>>),
    /// A request to the controller on this node.
    #[cfg(feature = "controller")]
    Controller(crate::controller::Command),
    /// A request to the side of the node that takes updates of its own software.
    #[cfg(feature = "self-update")]
    SelfUpdate(crate::self_update::Command),
    /// The value a client would read, from the table; the in-process view of the tests.
    #[cfg(test)]
    Read {
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: matter_rs_engine::AttributeId,
        reply: Reply<Result<Option<Value>, Error>>,
    },
    /// The data version of a cluster, from the table; the in-process view of the tests.
    #[cfg(test)]
    DataVersion {
        endpoint: EndpointId,
        cluster: ClusterId,
        reply: Reply<Result<Option<u32>, Error>>,
    },
}

impl Request {
    /// Fails the request with `error`, for requests that never reach the engine thread.
    fn fail(self, error: Error) {
        match self {
            Self::AddEndpoint(_, reply)
            | Self::RemoveEndpoint(_, reply)
            | Self::EndpointsReady(reply)
            | Self::SetAttributes(_, reply)
            | Self::EmitEvent { reply, .. }
            | Self::SetReachable(_, _, reply)
            | Self::OpenWindow(_, _, reply)
            | Self::CloseWindow(reply)
            | Self::RemoveFabric(_, reply)
            | Self::FactoryReset(reply)
            | Self::Stop(reply) => reply.complete(Err(error)),
            #[cfg(all(test, feature = "controller"))]
            Self::Halt(reply) => reply.complete(Err(error)),
            Self::CommissioningState(reply) => reply.complete(Err(error)),
            Self::Fabrics(reply) => reply.complete(Err(error)),
            Self::PairingInfo(reply) => reply.complete(Err(error)),
            Self::BluetoothAdvertising(reply) => reply.complete(Err(error)),
            Self::HostWifi(reply) => reply.complete(Err(error)),
            #[cfg(feature = "controller")]
            Self::Controller(command) => command.fail(error),
            #[cfg(feature = "self-update")]
            Self::SelfUpdate(command) => command.fail(error),
            #[cfg(test)]
            Self::Read { reply, .. } => reply.complete(Err(error)),
            #[cfg(test)]
            Self::DataVersion { reply, .. } => reply.complete(Err(error)),
        }
    }
}

/// A command or write that waits for the product's response.
/// How many commands for a group may wait for the product's answer at the same time before
/// the oldest is forgotten. A group command is one command for every member, so this is room
/// for several commands to a group of a hundred endpoints.
#[cfg(feature = "groups")]
pub(crate) const UNAWAITED_ANSWERS: usize = 1024;

struct Pending {
    response: Option<Response>,
    waker: Option<Waker>,
}

/// The state shared by the product side and the engine thread.
pub(crate) struct Shared {
    state: Mutex<SharedState>,
}

struct SharedState {
    /// Whether the node runs: set at start, cleared when the engine thread finishes.
    running: bool,
    /// Requests from the product side, in order.
    requests: VecDeque<Request>,
    /// The waker of the engine thread's executor, registered by the request receiver.
    engine_waker: Option<Waker>,
    /// Events for the product side, in order; the stop event is the last one.
    events: VecDeque<Event>,
    /// The waker of the product task that pulls events.
    product_waker: Option<Waker>,
    /// Commands and writes that wait for the product's response, by correlation.
    pending: BTreeMap<u64, Pending>,
    /// Commands for a group that the product has not answered yet, oldest first. Nobody
    /// waits for their answers; the product gives them all the same.
    #[cfg(feature = "groups")]
    unawaited: VecDeque<u64>,
    /// The next correlation to issue.
    next_correlation: u64,
    /// What the node heard of providers of updates of its own software, once more and in
    /// order, for the part of the product that takes them.
    #[cfg(feature = "self-update")]
    update_signals: VecDeque<Event>,
    /// The waker of the task that pulls them.
    #[cfg(feature = "self-update")]
    update_waker: Option<Waker>,
    /// The event queue of the controller that runs on this node, which ends with the node.
    #[cfg(feature = "controller")]
    controller: Option<Arc<crate::controller::ControllerShared>>,
}

/// How many signals about providers wait for the product at most.
#[cfg(feature = "self-update")]
const UPDATE_SIGNALS: usize = 64;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Shared state of a node that is about to run.
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(SharedState {
                running: true,
                requests: VecDeque::new(),
                engine_waker: None,
                events: VecDeque::new(),
                product_waker: None,
                pending: BTreeMap::new(),
                #[cfg(feature = "groups")]
                unawaited: VecDeque::new(),
                next_correlation: 1,
                #[cfg(feature = "self-update")]
                update_signals: VecDeque::new(),
                #[cfg(feature = "self-update")]
                update_waker: None,
                #[cfg(feature = "controller")]
                controller: None,
            }),
        }
    }

    /// Whether the node runs.
    pub(crate) fn is_running(&self) -> bool {
        lock(&self.state).running
    }

    /// Records the controller that runs on this node, or that none does any more.
    #[cfg(feature = "controller")]
    pub(crate) fn set_controller(
        &self,
        controller: Option<Arc<crate::controller::ControllerShared>>,
    ) {
        lock(&self.state).controller = controller;
    }

    /// Queues a request for the engine thread.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when the node does not run; the request's reply is failed too.
    pub(crate) fn enqueue(&self, request: Request) -> Result<(), Error> {
        let mut state = lock(&self.state);
        if !state.running {
            drop(state);
            request.fail(Error::NotRunning);
            return Err(Error::NotRunning);
        }
        state.requests.push_back(request);
        if let Some(waker) = state.engine_waker.take() {
            waker.wake();
        }
        Ok(())
    }

    /// Waits for the next request; for the engine thread.
    pub(crate) fn next_request(&self) -> impl Future<Output = Request> + '_ {
        std::future::poll_fn(move |cx| {
            let mut state = lock(&self.state);
            if let Some(request) = state.requests.pop_front() {
                Poll::Ready(request)
            } else {
                state.engine_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
    }

    /// Queues an event for the product side.
    pub(crate) fn push_event(&self, event: Event) {
        let mut state = lock(&self.state);
        #[cfg(feature = "self-update")]
        if matches!(
            event,
            Event::UpdateProviderAnnounced(_) | Event::UpdateProvidersChanged
        ) {
            // No more than a node has providers to hear of; the oldest goes first.
            if state.update_signals.len() >= UPDATE_SIGNALS {
                state.update_signals.pop_front();
            }
            state.update_signals.push_back(event.clone());
            if let Some(waker) = state.update_waker.take() {
                waker.wake();
            }
        }
        state.events.push_back(event);
        if let Some(waker) = state.product_waker.take() {
            waker.wake();
        }
    }

    /// Polls for what the node heard next of providers of updates of its own software.
    #[cfg(feature = "self-update")]
    pub(crate) fn poll_update_signal(&self, cx: &mut Context<'_>) -> Poll<Result<Event, Error>> {
        let mut state = lock(&self.state);
        if let Some(event) = state.update_signals.pop_front() {
            return Poll::Ready(Ok(event));
        }
        if !state.running {
            return Poll::Ready(Err(Error::NotRunning));
        }
        state.update_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Polls for the next event; for the product side.
    pub(crate) fn poll_event(&self, cx: &mut Context<'_>) -> Poll<Result<Event, Error>> {
        let mut state = lock(&self.state);
        if let Some(event) = state.events.pop_front() {
            return Poll::Ready(Ok(event));
        }
        if !state.running {
            return Poll::Ready(Err(Error::NotRunning));
        }
        state.product_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Issues a correlation for a command or write that the engine thread will wait on.
    pub(crate) fn issue(&self) -> Correlation {
        let mut state = lock(&self.state);
        let correlation = state.next_correlation;
        state.next_correlation += 1;
        state.pending.insert(
            correlation,
            Pending {
                response: None,
                waker: None,
            },
        );
        Correlation::new(correlation)
    }

    /// Issues the correlation of a command nobody waits for the answer to: a command for a
    /// group. The product's answer is taken once and dropped. The engine remembers the last
    /// [`UNAWAITED_ANSWERS`] such commands; the answer to an older one that comes only then
    /// is [`Error::UnknownCorrelation`], as it is for a command whose client gave up.
    #[cfg(feature = "groups")]
    pub(crate) fn issue_unawaited(&self) -> Correlation {
        let mut state = lock(&self.state);
        let correlation = state.next_correlation;
        state.next_correlation += 1;
        if state.unawaited.len() >= UNAWAITED_ANSWERS {
            state.unawaited.pop_front();
        }
        state.unawaited.push_back(correlation);
        Correlation::new(correlation)
    }

    /// Waits for the product's response to `correlation`; for the engine thread. `None` when
    /// the node stopped before the product answered.
    pub(crate) fn await_response(
        &self,
        correlation: Correlation,
    ) -> impl Future<Output = Option<Response>> + '_ {
        std::future::poll_fn(move |cx| {
            let mut state = lock(&self.state);
            let running = state.running;
            let Some(pending) = state.pending.get_mut(&correlation.raw()) else {
                return Poll::Ready(None);
            };
            let response = pending.response.take();
            if response.is_none() && running {
                pending.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.pending.remove(&correlation.raw());
            Poll::Ready(response)
        })
    }

    /// Forgets a pending correlation whose wait timed out; a response that arrives later is
    /// then [`Error::UnknownCorrelation`].
    pub(crate) fn forget(&self, correlation: Correlation) {
        lock(&self.state).pending.remove(&correlation.raw());
    }

    /// Records the product's response; for the product side.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when the node does not run, [`Error::UnknownCorrelation`] when
    /// nothing waits for `correlation` or it was answered already.
    pub(crate) fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> Result<(), Error> {
        let mut state = lock(&self.state);
        if !state.running {
            return Err(Error::NotRunning);
        }
        #[cfg(feature = "groups")]
        if let Some(position) = state
            .unawaited
            .iter()
            .position(|unawaited| *unawaited == correlation.raw())
        {
            state.unawaited.remove(position);
            return Ok(());
        }
        let Some(pending) = state.pending.get_mut(&correlation.raw()) else {
            return Err(Error::UnknownCorrelation(correlation));
        };
        if pending.response.is_some() {
            return Err(Error::UnknownCorrelation(correlation));
        }
        pending.response = Some(response);
        if let Some(waker) = pending.waker.take() {
            waker.wake();
        }
        Ok(())
    }

    /// Ends the node: the stop event becomes the last event, queued requests fail with
    /// [`Error::NotRunning`], and waiting responders are released.
    pub(crate) fn finish(&self, reason: StopReason) {
        let (requests, wakers) = {
            let mut state = lock(&self.state);
            state.running = false;
            // The controller ends with its node, and for the same reason.
            #[cfg(feature = "controller")]
            if let Some(controller) = state.controller.take() {
                controller.finish(reason.clone());
            }
            state.events.push_back(Event::Stopped(reason));
            let requests: Vec<Request> = state.requests.drain(..).collect();
            let mut wakers: Vec<Waker> = state
                .pending
                .values_mut()
                .filter_map(|pending| pending.waker.take())
                .collect();
            state.pending.clear();
            #[cfg(feature = "groups")]
            state.unawaited.clear();
            wakers.extend(state.product_waker.take());
            #[cfg(feature = "self-update")]
            wakers.extend(state.update_waker.take());
            wakers.extend(state.engine_waker.take());
            (requests, wakers)
        };
        for request in requests {
            request.fail(Error::NotRunning);
        }
        for waker in wakers {
            waker.wake();
        }
    }

    /// Marks a node that never started as not running, without a stop event.
    pub(crate) fn abort(&self) {
        let requests: Vec<Request> = {
            let mut state = lock(&self.state);
            state.running = false;
            state.requests.drain(..).collect()
        };
        for request in requests {
            request.fail(Error::NotRunning);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use matter_rs_engine::{Correlation, Error, Event, Response, StopReason};

    use super::{Reply, Request, Shared};

    fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        std::pin::Pin::new(future).poll(&mut cx)
    }

    #[test]
    fn reply_completes_and_closes() {
        let (reply, mut future) = Reply::new();
        assert!(poll_once(&mut future).is_pending());
        reply.complete(7);
        assert_eq!(poll_once(&mut future), Poll::Ready(Some(7)));

        let (reply, mut future) = Reply::<u8>::new();
        drop(reply);
        assert_eq!(poll_once(&mut future), Poll::Ready(None));
    }

    #[cfg(feature = "controller")]
    #[test]
    fn a_dropped_future_tells_the_engine_side() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct CountingWaker(AtomicUsize);
        impl Wake for CountingWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let woken = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        let (reply, future) = Reply::<u8>::new();
        {
            let mut abandoned = std::pin::pin!(reply.abandoned());
            assert!(abandoned.as_mut().poll(&mut cx).is_pending());
            drop(future);
            assert_eq!(woken.0.load(Ordering::SeqCst), 1);
            assert!(abandoned.as_mut().poll(&mut cx).is_ready());
        }
        // Completing a reply nobody waits for is harmless.
        reply.complete(1);
    }

    #[test]
    fn requests_fail_after_the_node_finished() {
        let shared = Shared::new();
        let (reply, mut future) = Reply::new();
        shared.enqueue(Request::CloseWindow(reply)).unwrap();
        shared.finish(StopReason::Requested);
        assert_eq!(
            poll_once(&mut future),
            Poll::Ready(Some(Err(Error::NotRunning)))
        );
        let (reply, mut future) = Reply::new();
        assert_eq!(
            shared.enqueue(Request::CloseWindow(reply)),
            Err(Error::NotRunning)
        );
        assert_eq!(
            poll_once(&mut future),
            Poll::Ready(Some(Err(Error::NotRunning)))
        );
    }

    #[test]
    fn events_end_with_stop() {
        let shared = Shared::new();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(shared.poll_event(&mut cx).is_pending());
        shared.finish(StopReason::Requested);
        assert_eq!(
            shared.poll_event(&mut cx),
            Poll::Ready(Ok(Event::Stopped(StopReason::Requested)))
        );
        assert_eq!(
            shared.poll_event(&mut cx),
            Poll::Ready(Err(Error::NotRunning))
        );
    }

    #[test]
    fn responses_are_matched_once() {
        let shared = Shared::new();
        let correlation = shared.issue();
        assert_eq!(
            shared.respond(Correlation::new(99), Response::success()),
            Err(Error::UnknownCorrelation(Correlation::new(99)))
        );
        shared.respond(correlation, Response::success()).unwrap();
        assert_eq!(
            shared.respond(correlation, Response::success()),
            Err(Error::UnknownCorrelation(correlation))
        );
        let mut future = std::pin::pin!(shared.await_response(correlation));
        assert_eq!(
            poll_once(&mut future),
            Poll::Ready(Some(Response::success()))
        );
        // Collected: answering again is unknown.
        assert_eq!(
            shared.respond(correlation, Response::success()),
            Err(Error::UnknownCorrelation(correlation))
        );

        let forgotten = shared.issue();
        shared.forget(forgotten);
        assert_eq!(
            shared.respond(forgotten, Response::success()),
            Err(Error::UnknownCorrelation(forgotten))
        );
    }
}
