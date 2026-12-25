//! The controller side of the engine: the facade's controller contract on rs-matter.
//!
//! The controller is no node of its own. It is one more fabric in the fabric table of the node
//! the engine runs, the fabric this node administers: the node commissions devices into it and
//! reaches them over it, on the node's own UDP port and with the node's own mDNS responder.
//! Everything of it lives on the engine thread, next to the node:
//!
//! - [`state::Controller`] is the controller's state on the engine thread: the fabric, the
//!   commissionings in progress and the subscriptions. It also receives the reports devices
//!   send for subscriptions, as the report handler of the node's interaction model.
//! - [`fabric`] creates the fabric with its certificate authority, keeps both in the node's
//!   storage and finds them again.
//! - [`commission`], [`interact`] and [`discovery`] are what the controller does on the wire.
//!   Each request of the product runs as a task of its own (see [`crate::tasks`]), so a device
//!   that does not answer holds up nobody else.
//!
//! This module is the product side: the [`ControllerHandle`] turns every call into a
//! [`Command`] for the engine thread, and [`ControllerShared`] is the queue the thread fills
//! with [`ControllerEvent`]s.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_engine::{
    AttestationPolicy, AttestationTrust, AttributePath, AttributeReport, AttributeWrite, BoxFuture,
    CommandPath, Commissionable, CommissionableFilter, CommissionedNode, ControllerCapabilities,
    ControllerEvent, ControllerFabricInfo, ControllerIdentity, ControllerRunning, Error,
    InvokeResult, NodeId, PairingTarget, StopReason, SubscribeRequest, SubscriptionId, Value,
    WriteResult,
};

use crate::channel::{Reply, Request, Shared};

pub(crate) mod attestation;
pub(crate) mod commission;
pub(crate) mod discovery;
pub(crate) mod fabric;
pub(crate) mod interact;
pub(crate) mod signal;
pub(crate) mod state;

/// How many paths one read, write or subscribe request may name: what fits one request
/// message with room to spare. rs-matter sends a request in one message.
pub(crate) const MAX_PATHS_PER_REQUEST: usize = 32;

/// The default number of subscriptions the controller holds at once.
pub const DEFAULT_CONTROLLER_SUBSCRIPTIONS: usize = 64;

/// What the engine is configured with for its controller.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControllerOptions {
    pub(crate) max_subscriptions: usize,
}

impl ControllerOptions {
    pub(crate) fn capabilities(self) -> ControllerCapabilities {
        ControllerCapabilities {
            // Sessions are established on demand and the oldest gives way to a new one, so
            // the session table bounds the nodes talked to at the same moment, not the nodes
            // the controller can reach.
            max_nodes: None,
            max_subscriptions: Some(self.max_subscriptions),
            max_paths_per_request: Some(MAX_PATHS_PER_REQUEST),
        }
    }
}

/// The event queue of one controller, shared by its handle and the engine thread.
pub(crate) struct ControllerShared {
    state: Mutex<QueueState>,
}

struct QueueState {
    /// Whether the controller runs: cleared when it stops, by request or with its node.
    running: bool,
    /// Events for the product, in order; the stop event is the last one.
    events: VecDeque<ControllerEvent>,
    /// The waker of the product task that pulls events.
    waker: Option<Waker>,
}

impl ControllerShared {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                running: true,
                events: VecDeque::new(),
                waker: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the controller runs.
    pub(crate) fn is_running(&self) -> bool {
        self.lock().running
    }

    /// Queues an event for the product. Nothing is queued after the stop event.
    pub(crate) fn push_event(&self, event: ControllerEvent) {
        let mut state = self.lock();
        if !state.running {
            return;
        }
        state.events.push_back(event);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn poll_event(&self, cx: &mut Context<'_>) -> Poll<Result<ControllerEvent, Error>> {
        let mut state = self.lock();
        if let Some(event) = state.events.pop_front() {
            return Poll::Ready(Ok(event));
        }
        if !state.running {
            return Poll::Ready(Err(Error::NotRunning));
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Ends the controller: the stop event becomes the last event. Does nothing when the
    /// controller has ended already.
    pub(crate) fn finish(&self, reason: StopReason) {
        let mut state = self.lock();
        if !state.running {
            return;
        }
        state.running = false;
        state.events.push_back(ControllerEvent::Stopped(reason));
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }
}

/// A request of the product to the controller on the engine thread, with the slot for its
/// reply.
pub(crate) enum Command {
    Start {
        identity: ControllerIdentity,
        trust: AttestationTrust,
        shared: Arc<ControllerShared>,
        options: ControllerOptions,
        reply: Reply<Result<(), Error>>,
    },
    Fabric(Reply<Result<ControllerFabricInfo, Error>>),
    Discover {
        filter: CommissionableFilter,
        window: Duration,
        reply: Reply<Result<Vec<Commissionable>, Error>>,
    },
    Commission {
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        reply: Reply<Result<CommissionedNode, Error>>,
    },
    CancelCommissioning(NodeId, Reply<Result<(), Error>>),
    Decommission(NodeId, Reply<Result<(), Error>>),
    Forget(NodeId, Reply<Result<(), Error>>),
    Read {
        node: NodeId,
        attributes: Vec<AttributePath>,
        reply: Reply<Result<Vec<AttributeReport>, Error>>,
    },
    Write {
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
        reply: Reply<Result<Vec<WriteResult>, Error>>,
    },
    Invoke {
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
        reply: Reply<Result<InvokeResult, Error>>,
    },
    Subscribe {
        node: NodeId,
        request: SubscribeRequest,
        reply: Reply<Result<SubscriptionId, Error>>,
    },
    Unsubscribe(SubscriptionId, Reply<Result<(), Error>>),
    Stop(Reply<Result<(), Error>>),
}

impl Command {
    /// Fails the command with `error`, for commands that never reach the engine thread or
    /// that meet no running controller there.
    pub(crate) fn fail(self, error: Error) {
        match self {
            Self::Start { reply, .. }
            | Self::CancelCommissioning(_, reply)
            | Self::Decommission(_, reply)
            | Self::Forget(_, reply)
            | Self::Unsubscribe(_, reply)
            | Self::Stop(reply) => reply.complete(Err(error)),
            Self::Fabric(reply) => reply.complete(Err(error)),
            Self::Discover { reply, .. } => reply.complete(Err(error)),
            Self::Commission { reply, .. } => reply.complete(Err(error)),
            Self::Read { reply, .. } => reply.complete(Err(error)),
            Self::Write { reply, .. } => reply.complete(Err(error)),
            Self::Invoke { reply, .. } => reply.complete(Err(error)),
            Self::Subscribe { reply, .. } => reply.complete(Err(error)),
        }
    }
}

/// The running controller as the product holds it: every method queues a command for the
/// engine thread.
pub(crate) struct ControllerHandle {
    node: Arc<Shared>,
    shared: Arc<ControllerShared>,
    capabilities: ControllerCapabilities,
}

impl ControllerHandle {
    pub(crate) fn new(
        node: Arc<Shared>,
        shared: Arc<ControllerShared>,
        capabilities: ControllerCapabilities,
    ) -> Self {
        Self {
            node,
            shared,
            capabilities,
        }
    }

    fn command<T>(
        &self,
        make: impl FnOnce(Reply<Result<T, Error>>) -> Command,
    ) -> BoxFuture<'_, Result<T, Error>>
    where
        T: Send + 'static,
    {
        let (reply, future) = Reply::new();
        // A handle of a controller that stopped answers for itself: the node may run another
        // controller by now, which this handle must not reach.
        let queued = if self.shared.is_running() {
            self.node.enqueue(Request::Controller(make(reply)))
        } else {
            Err(Error::NotRunning)
        };
        Box::pin(async move {
            queued?;
            // A reply that was dropped belongs to a task that ended with its controller.
            future.await.unwrap_or(Err(Error::NotRunning))
        })
    }
}

impl ControllerRunning for ControllerHandle {
    fn fabric(&self) -> BoxFuture<'_, Result<ControllerFabricInfo, Error>> {
        self.command(Command::Fabric)
    }

    fn discover(
        &self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        self.command(|reply| Command::Discover {
            filter,
            window,
            reply,
        })
    }

    fn commission(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        self.command(|reply| Command::Commission {
            target,
            node,
            policy,
            reply,
        })
    }

    fn cancel_commissioning(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::CancelCommissioning(node, reply))
    }

    fn decommission(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::Decommission(node, reply))
    }

    fn forget(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::Forget(node, reply))
    }

    fn read(
        &self,
        node: NodeId,
        attributes: Vec<AttributePath>,
    ) -> BoxFuture<'_, Result<Vec<AttributeReport>, Error>> {
        self.command(|reply| Command::Read {
            node,
            attributes,
            reply,
        })
    }

    fn write(
        &self,
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<Vec<WriteResult>, Error>> {
        self.command(|reply| Command::Write {
            node,
            writes,
            timed,
            reply,
        })
    }

    fn invoke(
        &self,
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<InvokeResult, Error>> {
        self.command(|reply| Command::Invoke {
            node,
            command,
            fields,
            timed,
            reply,
        })
    }

    fn subscribe(
        &self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> BoxFuture<'_, Result<SubscriptionId, Error>> {
        self.command(|reply| Command::Subscribe {
            node,
            request,
            reply,
        })
    }

    fn unsubscribe(&self, subscription: SubscriptionId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::Unsubscribe(subscription, reply))
    }

    fn capabilities(&self) -> ControllerCapabilities {
        self.capabilities
    }

    fn next_event(&self) -> BoxFuture<'_, Result<ControllerEvent, Error>> {
        Box::pin(poll_fn(move |cx| self.shared.poll_event(cx)))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.command(Command::Stop)
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use matter_rs_engine::{ControllerEvent, Error, NodeId, StopReason};

    use super::ControllerShared;

    #[test]
    fn events_end_with_the_stop_event_and_nothing_follows() {
        let shared = ControllerShared::new();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(shared.poll_event(&mut cx).is_pending());
        let announced = ControllerEvent::NodeAnnounced {
            node: NodeId::new(7),
        };
        shared.push_event(announced.clone());
        shared.finish(StopReason::Requested);
        // Neither a second stop nor a late event gets behind the stop event.
        shared.finish(StopReason::Failed(String::from("late")));
        shared.push_event(announced.clone());
        assert!(!shared.is_running());
        assert_eq!(shared.poll_event(&mut cx), Poll::Ready(Ok(announced)));
        assert_eq!(
            shared.poll_event(&mut cx),
            Poll::Ready(Ok(ControllerEvent::Stopped(StopReason::Requested)))
        );
        assert_eq!(
            shared.poll_event(&mut cx),
            Poll::Ready(Err(Error::NotRunning))
        );
    }
}
