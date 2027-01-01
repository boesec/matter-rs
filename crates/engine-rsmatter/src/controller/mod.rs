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
//! - [`commission`], [`interact`], [`admin`] and [`discovery`] are what the controller does on
//!   the wire.
//!   Each request of the product runs as a task of its own (see [`crate::tasks`]), so a device
//!   that does not answer holds up nobody else for longer than its own timeout.
//! - [`gate`] bounds how many of those tasks talk to devices at the same time; the others
//!   wait for their turn. It is also what keeps the engine's timers within embassy's timer
//!   queue, see [`MAX_TIMERS`].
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
    AttestationPolicy, AttestationTrust, AttributePath, AttributeReport, AttributeWrite,
    BluetoothState, BoxFuture, CommandPath, Commissionable, CommissionableFilter, CommissionedNode,
    CommissioningOptions, ControllerCapabilities, ControllerEvent, ControllerFabricInfo,
    ControllerIdentity, ControllerRunning, Error, FabricIndex, InvokeResult, NodeFabric, NodeId,
    OpenedWindow, PairingTarget, SearchOver, StopReason, SubscribeRequest, SubscriptionId,
    UpdateEnd, UpdateRequest, Value, WriteResult,
};

#[cfg(feature = "groups")]
use matter_rs_engine::{GroupCommand, GroupId, GroupKey};

use crate::channel::{Reply, Request, Shared};

pub(crate) mod admin;
pub(crate) mod attestation;
#[cfg(feature = "ble-transport")]
pub(crate) mod bluetooth;
pub(crate) mod commission;
pub(crate) mod discovery;
pub(crate) mod fabric;
pub(crate) mod gate;
#[cfg(feature = "groups")]
pub(crate) mod groups;
pub(crate) mod interact;
#[cfg(feature = "ble-transport")]
pub(crate) mod network_setup;
#[cfg(test)]
mod own_fabric_tests;
#[cfg(test)]
mod removal_tests;
pub(crate) mod signal;
pub(crate) mod state;
pub(crate) mod update;
#[cfg(test)]
pub(crate) mod update_device;
#[cfg(test)]
mod update_tests;

/// How many paths one read, write or subscribe request may name: what fits one request
/// message with room to spare. rs-matter sends a request in one message.
pub(crate) const MAX_PATHS_PER_REQUEST: usize = 32;

/// How many interactions with devices the controller has in progress at the same time: reads,
/// writes, commands, subscribe requests and removals of its fabric from a device. Further
/// ones wait for their turn in the order they were asked for.
///
/// Why 16. Each interaction in progress is an exchange the controller opened, most of them on
/// a session it has to establish first after a start. The node has one receive and one send
/// buffer and a few responders for what devices open themselves, and after a power cut every
/// device does open a session of its own to resume its subscription while the controller
/// subscribes to all of them again
/// (<https://github.com/project-chip/rs-matter/issues/721>). Devices that answer are served
/// in milliseconds each, so the number of slots hardly matters for them: the report above has
/// 50 devices subscribed again in under six seconds one after the other. The slots are there
/// for the devices that do not answer, each of which holds one until its timeout: with 16 a
/// dozen dead devices at the head of the queue delay nobody else. At the same time 16
/// handshakes in flight take 16 of the 256 sessions of a controller build while they last,
/// and leave the thread, the buffers and the timer queue (see [`MAX_TIMERS`]) to the
/// sessions and reports that come in.
pub(crate) const EXCHANGE_SLOTS: usize = 16;

/// How many of the [`EXCHANGE_SLOTS`] the subscriptions being established hold at most. The
/// rest is left to reads, writes and commands, which therefore never wait behind
/// subscriptions only: a command to a lamp is not held up by two hundred subscriptions that
/// are being renewed.
pub(crate) const SUBSCRIBE_SLOTS: usize = 12;

/// How many interactions the controller has in progress with one and the same node; further
/// ones with that node wait for their turn in the order they were asked for, and hold no
/// slot while they wait.
///
/// The specification asks a node for five exchanges at a time in a session, counted over both
/// directions, and many devices have no more. Measured with a light of this engine when its
/// sessions carried five and it held a subscription of the controller: of six and more
/// commands sent to it at the same moment, five were carried out and every further one failed
/// at once with `NoSpaceExchanges`; and with five of the controller's exchanges open, the
/// light's next report found no room, which made rs-matter close the session, and the
/// subscription was lost. The sessions of this engine carry more now, those of other devices
/// do not. A burst like that is what a scene makes of a bridge with a dozen lamps behind one
/// node. With three, two exchanges of every session are left to what the device opens
/// itself, the reports of two subscriptions at the same moment. The interactions with a
/// device take milliseconds each, so the ones that wait lose next to nothing.
///
/// Commissionings are not counted: a commissioning has a session of its own with its
/// device and asks one thing at a time.
pub(crate) const NODE_SLOTS: usize = 3;

/// How many of the [`SUBSCRIBE_SLOTS`] the subscriptions of absent nodes hold at most: of the
/// nodes that were not found on the network when the controller last looked for them.
///
/// **What it is for.** After a start the controller asks every device for its subscriptions
/// at once. A device that is gone answers nothing, and the DNS-SD lookup for it lasts five
/// seconds (rs-matter's `RESOLVE_TIMEOUT_MS`); the device is asked for again after
/// about 1 and 3 seconds of it. If such lookups could hold every slot, the devices that are
/// there would wait five seconds for every twelve that are not: 15 s behind 40 absent
/// devices in this crate's test with real nodes, and 200 s while rs-matter looked for one
/// node at a time.
///
/// **The rule.** A subscription whose node is looked for and not found within
/// [`LOOKUP_PATIENCE`] gives its slot up: the lookup is abandoned, the node counts as absent
/// and the subscription goes to the end of a queue of its own, from which at most this many
/// are in progress at a time. There it gets the whole time of a lookup and of a handshake,
/// and only then is the request answered as for a node that is not reached. A node stays
/// absent until a subscription on it is established or it announces itself over DNS-SD; a
/// subscription that waits in the queue of the absent leaves it in that moment and is
/// established among the others. A request to a node that failed last therefore never
/// stands before the nodes that may be there.
///
/// **The bound.** [`held_up_by`]: the other slots change hands after [`LOOKUP_PATIENCE`] at
/// the latest while absent nodes hold them, so `n` nodes that turn out to be absent hold up
/// a node that is there for one such time for every `SUBSCRIBE_SLOTS - ABSENT_SLOTS` of them
/// (7.5 s for 40), once: a node known as absent holds up nobody. What the nodes that are there
/// need themselves, a handshake and the primed reports each, comes on top with and without
/// absent nodes.
///
/// **Why not otherwise.** No number of slots removes the wait: rs-matter has 16 lookups in
/// progress at most, and each slot is one entry of the timer queue ([`MAX_TIMERS`]). The
/// order in which nodes are asked cannot help at a start, when nothing is known about
/// any of them; remembering the absent nodes over a restart would describe the time before
/// a power cut, not after it. So the first lookup is short and the patient one comes last.
/// A short lookup costs a node that is there nothing but a further question: it is asked
/// again from the queue of the absent. It must not be so short that a node whose question
/// or answer was lost on the way ends up there, behind all the nodes that are gone, so
/// [`LOOKUP_PATIENCE`] covers rs-matter's first repeat of the question; the patient lookup
/// sends up to three.
///
/// **Why 4.** The queue of the absent is worked off at four nodes in five seconds, and a
/// node in it that is there after all, because its first answer took longer than
/// [`LOOKUP_PATIENCE`], waits for that. More slots shorten that wait and lengthen the one
/// of everybody else in [`held_up_by`]; with 4 of 12 a third of the slots goes to the nodes
/// that most likely do not answer.
///
/// **What it does not cover.** Only the lookup is cut short, never a handshake: a node that
/// is found has its slot for as long as the handshake and the subscription take. A device
/// that is advertised by someone else while it is off, as a Thread border router does for a
/// device whose registration has not expired, holds a slot for the retransmissions of the
/// handshake the first time, and counts as absent afterwards. Reads, writes and commands
/// are not sorted: one to a device that is gone holds one of the [`EXCHANGE_SLOTS`] for its
/// lookup, and four of those slots are never taken by subscriptions.
pub(crate) const ABSENT_SLOTS: usize = 4;

/// How long the DNS-SD lookup of a node may take a subscription that is not in the queue of
/// the absent (see [`ABSENT_SLOTS`]).
///
/// **Why 1.5 s.** rs-matter sends its question up to 120 ms after the lookup began and repeats
/// it a second later, so the repeat goes out after about 1.1 s and this leaves some 400 ms
/// for its answer. With one second the lookup was abandoned just before the repeat, and a
/// single lost packet made a node that is there wait in the queue of the absent.
///
/// **Measured** with the controller of the service and 128 simulated devices: the time after
/// a restart until all devices that are there are subscribed, median of three runs, with a
/// share of all DNS-SD packets dropped on arrival.
///
/// | Devices gone | Packets lost | 1 s | 1.5 s | 2 s |
/// |---|---|---|---|---|
/// | none | 0 % | 7.7 s | 6.0 s | 6.2 s |
/// | none | 10 % | 6.4 s | 6.3 s | 6.3 s |
/// | none | 30 % | 14.6 s | 7.8 s | 19.1 s |
/// | 13 | 0 % | 7.7 s | 6.5 s | 7.0 s |
/// | 13 | 10 % | 20.8 s | 8.7 s | 7.2 s |
/// | 13 | 30 % | 20.5 s | 22.6 s | 22.4 s |
/// | 64 | 0 % | 7.7 s | 10.2 s | 13.1 s |
/// | 64 | 10 % | 87 s | 10.6 s | 13.6 s |
/// | 64 | 30 % | 88 s | 90 s | 94 s |
///
/// The price is the longer wait behind absent devices when nothing is lost ([`held_up_by`]):
/// 2.5 s more with half of the devices gone. 2 s costs twice that for little more: the next
/// repeat is only after about 3 s. Where a question and its repeat are both lost, the node
/// still waits among the absent ones.
pub(crate) const LOOKUP_PATIENCE: Duration = Duration::from_millis(1500);

/// How many nodes are remembered as absent at most. A product subscribes to the nodes it
/// has commissioned; the bound is for one that asks for node ids without end. A node beyond
/// it is looked for with [`LOOKUP_PATIENCE`] every time.
pub(crate) const MAX_ABSENT_NODES: usize = 1024;

/// How long `absent` nodes that are asked for their subscriptions before a node that is
/// there hold that node up at most, while nothing is known about any of them yet: see
/// [`ABSENT_SLOTS`]. It does not contain what the nodes that are there need themselves.
pub(crate) const fn held_up_by(absent: u32) -> Duration {
    /// The slots that are never held by the subscriptions of nodes known as absent.
    const OTHERS: u32 = 8;
    const _: () = assert!(OTHERS as usize == SUBSCRIBE_SLOTS - ABSENT_SLOTS);

    LOOKUP_PATIENCE.saturating_mul(absent.div_ceil(OTHERS))
}

/// How many commissionings and discoveries are in progress at the same time; further ones
/// wait for their turn. They have slots of their own, so that pairing a device never waits
/// behind the interactions with the devices there are. rs-matter browses over DNS-SD one
/// request at a time anyway, and a commissioning takes its device tens of seconds.
pub(crate) const SETUP_SLOTS: usize = 4;

/// How many entries of embassy's timer queue one engine thread needs at most.
///
/// The queue has one entry for every waker that sleeps on a timer, and an entry stays until
/// its time has come. The wakers of an engine thread that ever sleep on a timer are:
///
/// - the thread's own, with which the node's jobs, the responders, the liveness watch of all
///   subscriptions ([`state::Controller::watch`]) and the supervision of a stop are polled:
///   one entry, whatever the number of jobs, because they share the waker;
/// - one for each slot of the interactions ([`EXCHANGE_SLOTS`]);
/// - one for each slot of the commissionings and discoveries ([`SETUP_SLOTS`]);
/// - one for the task of the firmware update in progress, of which there is one at most
///   ([`update`]): it waits for its device for minutes, and holds no slot meanwhile,
/// - one for the device of the last update while it may still say that it is updated.
///
/// The other tasks of the controller have wakers of their own, but none of them sleeps on a
/// timer outside a slot: a task that waits for its turn waits for the slot, and an
/// established subscription has no task. A node without a controller needs the first entry
/// only.
///
/// That is 23 entries of the 128 a build with the feature `controller` has
/// ([`TIMER_QUEUE`]), and it does not grow with the number of devices, subscriptions or
/// requests. The queue is one for the process: the rest is room for further nodes in the
/// same process, as in this crate's tests.
pub(crate) const MAX_TIMERS: usize = 1 + EXCHANGE_SLOTS + SETUP_SLOTS + 2;

/// The size of embassy's timer queue in a build with the feature `controller`: the Cargo
/// feature `generic-queue-128` of `embassy-time-queue-utils`, which this crate's feature
/// selects. A build without it keeps the queue's default of 64.
pub(crate) const TIMER_QUEUE: usize = 128;

// One engine must leave most of the queue free.
const _: () = assert!(SUBSCRIBE_SLOTS < EXCHANGE_SLOTS && MAX_TIMERS * 4 <= TIMER_QUEUE);

// With every device of a controller of the default size absent but one, that one waits a
// quarter of a minute, where it waited more than ten for one lookup after the other.
const _: () = assert!(held_up_by(127).as_secs() == 24);

// Most slots of the subscriptions are for the nodes that may be there, and every interaction
// in progress can have its lookup: rs-matter makes a further one wait without a limit of
// its own.
const _: () =
    assert!(ABSENT_SLOTS * 2 < SUBSCRIBE_SLOTS && EXCHANGE_SLOTS <= crate::matter::LOOKUP_CAPACITY);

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
    /// Replaces what the running controller trusts when it attests devices.
    SetTrust(AttestationTrust, Reply<Result<(), Error>>),
    Fabric(Reply<Result<ControllerFabricInfo, Error>>),
    Discover {
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
        reply: Reply<Result<Vec<Commissionable>, Error>>,
    },
    /// Whether the controller can use Bluetooth right now.
    Bluetooth(Reply<Result<BluetoothState, Error>>),
    Commission {
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        options: CommissioningOptions,
        reply: Reply<Result<CommissionedNode, Error>>,
    },
    CancelCommissioning(NodeId, Reply<Result<(), Error>>),
    Decommission(NodeId, Reply<Result<(), Error>>),
    Forget(NodeId, Reply<Result<(), Error>>),
    OpenWindow {
        node: NodeId,
        timeout: Duration,
        reply: Reply<Result<OpenedWindow, Error>>,
    },
    CloseWindow(NodeId, Reply<Result<(), Error>>),
    Fabrics(NodeId, Reply<Result<Vec<NodeFabric>, Error>>),
    RemoveFabric {
        node: NodeId,
        fabric: FabricIndex,
        reply: Reply<Result<(), Error>>,
    },
    UpdateFabricLabel {
        node: NodeId,
        label: String,
        reply: Reply<Result<(), Error>>,
    },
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
    /// Keeps the key of a group with the controller's fabric.
    #[cfg(feature = "groups")]
    SetGroupKey {
        group: GroupId,
        key: GroupKey,
        reply: Reply<Result<(), Error>>,
    },
    /// Sends a command to a group.
    #[cfg(feature = "groups")]
    InvokeGroup {
        group: GroupId,
        command: GroupCommand,
        fields: Value,
        reply: Reply<Result<(), Error>>,
    },
    Update {
        node: NodeId,
        request: UpdateRequest,
        reply: Reply<Result<UpdateEnd, Error>>,
    },
    CancelUpdate(NodeId, Reply<Result<(), Error>>),
    Stop(Reply<Result<(), Error>>),
}

impl Command {
    /// Fails the command with `error`, for commands that never reach the engine thread or
    /// that meet no running controller there.
    pub(crate) fn fail(self, error: Error) {
        match self {
            Self::Start { reply, .. }
            | Self::SetTrust(_, reply)
            | Self::CancelCommissioning(_, reply)
            | Self::Decommission(_, reply)
            | Self::Forget(_, reply)
            | Self::CloseWindow(_, reply)
            | Self::RemoveFabric { reply, .. }
            | Self::UpdateFabricLabel { reply, .. }
            | Self::Unsubscribe(_, reply)
            | Self::CancelUpdate(_, reply)
            | Self::Stop(reply) => reply.complete(Err(error)),
            Self::Update { reply, .. } => reply.complete(Err(error)),
            Self::Fabric(reply) => reply.complete(Err(error)),
            Self::OpenWindow { reply, .. } => reply.complete(Err(error)),
            Self::Fabrics(_, reply) => reply.complete(Err(error)),
            Self::Discover { reply, .. } => reply.complete(Err(error)),
            Self::Bluetooth(reply) => reply.complete(Err(error)),
            Self::Commission { reply, .. } => reply.complete(Err(error)),
            Self::Read { reply, .. } => reply.complete(Err(error)),
            Self::Write { reply, .. } => reply.complete(Err(error)),
            Self::Invoke { reply, .. } => reply.complete(Err(error)),
            Self::Subscribe { reply, .. } => reply.complete(Err(error)),
            #[cfg(feature = "groups")]
            Self::SetGroupKey { reply, .. } | Self::InvokeGroup { reply, .. } => {
                reply.complete(Err(error));
            }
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

    fn discover_over(
        &self,
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        self.command(move |reply| Command::Discover {
            filter,
            window,
            search,
            reply,
        })
    }

    fn bluetooth(&self) -> BoxFuture<'_, Result<BluetoothState, Error>> {
        self.command(Command::Bluetooth)
    }

    fn commission_with(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        options: CommissioningOptions,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        self.command(move |reply| Command::Commission {
            target,
            node,
            policy,
            options,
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

    fn open_commissioning_window(
        &self,
        node: NodeId,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenedWindow, Error>> {
        self.command(|reply| Command::OpenWindow {
            node,
            timeout,
            reply,
        })
    }

    fn close_commissioning_window(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::CloseWindow(node, reply))
    }

    fn fabrics(&self, node: NodeId) -> BoxFuture<'_, Result<Vec<NodeFabric>, Error>> {
        self.command(|reply| Command::Fabrics(node, reply))
    }

    fn remove_fabric(&self, node: NodeId, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::RemoveFabric {
            node,
            fabric,
            reply,
        })
    }

    fn update_fabric_label(&self, node: NodeId, label: String) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::UpdateFabricLabel { node, label, reply })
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

    #[cfg(feature = "groups")]
    fn set_group_key(&self, group: GroupId, key: GroupKey) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::SetGroupKey { group, key, reply })
    }

    #[cfg(feature = "groups")]
    fn invoke_group(
        &self,
        group: GroupId,
        command: GroupCommand,
        fields: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::InvokeGroup {
            group,
            command,
            fields,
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

    fn update(
        &self,
        node: NodeId,
        request: UpdateRequest,
    ) -> BoxFuture<'_, Result<UpdateEnd, Error>> {
        let (reply, future) = Reply::new();
        let queued = if self.shared.is_running() {
            self.node.enqueue(Request::Controller(Command::Update {
                node,
                request,
                reply,
            }))
        } else {
            Err(Error::NotRunning)
        };
        Box::pin(async move {
            queued?;
            // A reply that was dropped belongs to an update that ended with its controller.
            future.await.unwrap_or(Ok(UpdateEnd::Interrupted))
        })
    }

    fn cancel_update(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.command(|reply| Command::CancelUpdate(node, reply))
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
