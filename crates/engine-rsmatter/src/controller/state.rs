//! The controller's state on the engine thread, and the handling of the product's commands.
//!
//! One [`Controller`] exists for the life of a node, started or not: it knows which fabric of
//! the node's table is the controller's, so that the node hides that fabric from the product's
//! view of its own commissioning even before the controller is started. While the controller
//! is started it holds the fabric's certificate authority, the commissionings in progress and
//! the subscriptions.
//!
//! Everything here runs on the engine thread. The cells are borrowed for single statements
//! only and never across an await.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::num::NonZeroU8;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use embassy_time::{Instant, Timer};
use matter_rs_engine::{
    AttestationTrust, ControllerEvent, ControllerFabricInfo, ControllerIdentity, Error, NodeId,
    StopReason, Storage, SubscriptionId, SubscriptionLossCause,
};
use rs_matter::Matter;
use rs_matter::crypto::{CanonPkcSecretKey, Crypto};
use rs_matter::im::{ImStatusErrorCode, ReportContext, ReportDataHandler, ReportDataResp};
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::transport::network::MatterLocalService;

use super::commission::{self, Pairing};
use super::discovery::Discovery;
use super::fabric::{self, Authority, is_operational_node_id};
use super::interact::{Gathered, LIVENESS_ALLOWANCE, Link, report_event};
use super::signal::Signal;
use super::{Command, ControllerOptions, ControllerShared, MAX_PATHS_PER_REQUEST};
use crate::channel::{Reply, Shared};
use crate::tasks::LocalTasks;

/// How long a stopping controller gives its commissionings to roll their devices back.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long the report handler waits for a subscription that is just being established to
/// be registered, and how often it looks.
const REGISTRATION_WAIT: Duration = Duration::from_secs(2);
const REGISTRATION_STEP: Duration = Duration::from_millis(10);

/// One subscription the controller holds or is establishing.
struct Subscription {
    node: NodeId,
    /// The id the device gave the subscription; `None` while it is being established.
    peer_id: Option<u32>,
    /// Raised to end the task that watches the subscription.
    end: Rc<Signal>,
    /// When the subscription counts as lost unless a report arrives before.
    deadline: Instant,
    /// The maximum interval the device agreed to.
    max_interval: Duration,
    /// The chunks of a report that is still arriving.
    arriving: Gathered,
}

/// The controller while it is started.
struct Active {
    shared: Arc<ControllerShared>,
    options: ControllerOptions,
    authority: Authority,
    info: ControllerFabricInfo,
    /// The commissionings in progress by the node id the device is to get, each with the
    /// signal that cancels it.
    commissionings: BTreeMap<u64, Rc<Signal>>,
    subscriptions: BTreeMap<u64, Subscription>,
    next_subscription: u64,
}

/// The controller of a node, on the engine thread.
pub(crate) struct Controller {
    storage: Arc<dyn Storage>,
    /// The index of the controller's fabric in the node's fabric table, when the table has
    /// it; known from the node's start, whether or not the controller is started.
    fabric: Cell<Option<NonZeroU8>>,
    active: RefCell<Option<Active>>,
    /// The reply of a stop the product asked for, until [`supervise`] has carried it out.
    stopping: RefCell<Option<Reply<Result<(), Error>>>>,
    supervisor: RefCell<Option<Waker>>,
    pub(crate) discovery: Discovery,
}

/// Marks a node as being looked for on the network for as long as it lives.
pub(crate) struct Looking<'a> {
    controller: &'a Controller,
    node: NodeId,
}

impl Drop for Looking<'_> {
    fn drop(&mut self) {
        self.controller.discovery.stop_looking_for(self.node);
    }
}

impl Controller {
    /// The controller of a node that starts: not started, with the stored fabric's place in
    /// the node's fabric table.
    pub(crate) fn new(
        matter: &Matter<'_>,
        storage: Arc<dyn Storage>,
        ipv6_scope: Option<u32>,
    ) -> Self {
        Self {
            fabric: Cell::new(fabric::stored_index(matter, &storage)),
            storage,
            active: RefCell::new(None),
            stopping: RefCell::new(None),
            supervisor: RefCell::new(None),
            discovery: Discovery::new(ipv6_scope),
        }
    }

    /// The fabric of the node's table that is the controller's and not part of the node's
    /// own commissioning.
    pub(crate) fn hidden_fabric(&self) -> Option<NonZeroU8> {
        self.fabric.get()
    }

    /// Whether the controller is started.
    pub(crate) fn is_active(&self) -> bool {
        self.active.borrow().is_some()
    }

    /// The index of the controller's fabric, for a started controller.
    pub(crate) fn fabric_index(&self) -> Result<NonZeroU8, Error> {
        match (self.is_active(), self.fabric.get()) {
            (true, Some(index)) => Ok(index),
            _ => Err(Error::NotRunning),
        }
    }

    /// Queues an event for the product.
    pub(crate) fn emit(&self, event: ControllerEvent) {
        if let Some(active) = &*self.active.borrow() {
            active.shared.push_event(event);
        }
    }

    /// The compressed fabric id of the controller's fabric and the controller's node id in
    /// it, while the controller is started.
    fn operational_identity(&self) -> Option<(u64, u64)> {
        self.active
            .borrow()
            .as_ref()
            .map(|active| (active.info.compressed_fabric_id, active.info.node_id.raw()))
    }

    /// What signing an operational certificate needs: the signing key, the root and the
    /// intermediate certificate. The key is a copy for one commissioning.
    pub(crate) fn signing_material(&self) -> Result<(CanonPkcSecretKey, Vec<u8>, Vec<u8>), Error> {
        let active = self.active.borrow();
        let authority = &active.as_ref().ok_or(Error::NotRunning)?.authority;
        Ok((
            authority.signing_key(),
            authority.record.rcac.clone(),
            authority.record.icac.clone(),
        ))
    }

    /// Marks `node` as being looked for: what it answers meanwhile is no announcement.
    pub(crate) fn looking_for(&self, node: NodeId) -> Looking<'_> {
        self.discovery.start_looking_for(node);
        Looking {
            controller: self,
            node,
        }
    }

    /// Takes in a packet the node's mDNS responder received.
    pub(crate) fn observe_mdns(&self, packet: &[u8], matter: &Matter<'_>) {
        // The instance the node itself announces while its commissioning window is open.
        let own = || {
            let mut own = None;
            let _ = matter.mdns_services(|service| {
                if let MatterLocalService::Commissionable { id, .. } = service {
                    own = Some(id);
                }
                Ok(())
            });
            own
        };
        let announced = self
            .discovery
            .observe(packet, self.operational_identity(), own);
        if let Some(node) = announced {
            log::debug!("node {node} announced itself");
            self.emit(ControllerEvent::NodeAnnounced { node });
        }
    }

    fn start<C, K>(
        &self,
        matter: &Matter<'_>,
        crypto: &C,
        kv: K,
        identity: &ControllerIdentity,
        shared: Arc<ControllerShared>,
        options: ControllerOptions,
    ) -> Result<(), Error>
    where
        C: Crypto,
        K: KvBlobStoreAccess,
    {
        if self.is_active() {
            return Err(Error::AlreadyRunning);
        }
        fabric::validate(identity)?;
        let authority = Authority::load_or_create(crypto, &*self.storage, identity)?;
        let index = match authority.find(matter) {
            Some(index) => index,
            None => authority.install(matter, crypto, kv)?,
        };
        // Hidden before anything looks at the fabric table again.
        self.fabric.set(Some(index));
        let info = authority.info(matter, index)?;
        log::info!(
            "controller started on fabric {:#x} as node {}",
            info.fabric_id,
            info.node_id
        );
        *self.active.borrow_mut() = Some(Active {
            shared,
            options,
            authority,
            info,
            commissionings: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            next_subscription: 1,
        });
        Ok(())
    }

    /// Ends the controller with the factory reset of its node. The reset removes every fabric
    /// and everything the engine keeps, and the controller is part of the engine: its fabric
    /// and its certificate authority go too, and the devices it commissioned are no longer
    /// its own.
    pub(crate) fn factory_reset(&self) -> Result<(), Error> {
        self.finish(StopReason::Requested);
        if let Some(reply) = self.stopping.borrow_mut().take() {
            reply.complete(Ok(()));
        }
        self.fabric.set(None);
        fabric::remove(&*self.storage)
    }

    /// Asks every commissioning in progress to stop and roll its device back.
    pub(crate) fn cancel_all_commissionings(&self) {
        if let Some(active) = &*self.active.borrow() {
            for cancel in active.commissionings.values() {
                cancel.raise();
            }
        }
    }

    /// Begins the stop the product asked for: the commissionings are asked to roll their
    /// devices back, and [`supervise`] ends the controller when they have, or did not in
    /// time.
    fn begin_stop(&self, reply: Reply<Result<(), Error>>) {
        self.cancel_all_commissionings();
        *self.stopping.borrow_mut() = Some(reply);
        if let Some(waker) = self.supervisor.borrow_mut().take() {
            waker.wake();
        }
    }

    fn is_stopping(&self) -> bool {
        self.stopping.borrow().is_some()
    }

    fn commissionings_in_progress(&self) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|active| !active.commissionings.is_empty())
    }

    /// Ends the controller: its subscriptions end without an event and the stop event is the
    /// last one. The fabric stays where it is.
    fn finish(&self, reason: StopReason) {
        if let Some(active) = self.active.borrow_mut().take() {
            for subscription in active.subscriptions.values() {
                subscription.end.raise();
            }
            active.shared.finish(reason);
            log::info!("controller stopped");
        }
    }

    fn begin_commissioning(&self, node: NodeId) -> Result<Rc<Signal>, Error> {
        let mut active = self.active.borrow_mut();
        let active = active.as_mut().ok_or(Error::NotRunning)?;
        if active.commissionings.contains_key(&node.raw()) {
            return Err(Error::CommissioningInProgress(node));
        }
        let cancel = Rc::new(Signal::new());
        active.commissionings.insert(node.raw(), Rc::clone(&cancel));
        Ok(cancel)
    }

    fn end_commissioning(&self, node: NodeId) {
        if let Some(active) = self.active.borrow_mut().as_mut() {
            active.commissionings.remove(&node.raw());
        }
    }

    fn cancel_commissioning(&self, node: NodeId) -> Result<(), Error> {
        let active = self.active.borrow();
        let active = active.as_ref().ok_or(Error::NotRunning)?;
        match active.commissionings.get(&node.raw()) {
            // A commissioning that was cancelled already is on its way out.
            Some(cancel) if !cancel.is_raised() => {
                cancel.raise();
                Ok(())
            }
            _ => Err(Error::NoCommissioning(node)),
        }
    }

    /// Takes a place for a subscription on `node` that is about to be established.
    fn reserve_subscription(&self, node: NodeId) -> Result<(SubscriptionId, Rc<Signal>), Error> {
        let mut active = self.active.borrow_mut();
        let active = active.as_mut().ok_or(Error::NotRunning)?;
        if active.subscriptions.len() >= active.options.max_subscriptions {
            return Err(Error::CapacityExceeded {
                what: "subscriptions",
            });
        }
        let id = active.next_subscription;
        active.next_subscription += 1;
        let end = Rc::new(Signal::new());
        active.subscriptions.insert(
            id,
            Subscription {
                node,
                peer_id: None,
                end: Rc::clone(&end),
                deadline: Instant::MAX,
                max_interval: Duration::ZERO,
                arriving: Gathered::default(),
            },
        );
        Ok((SubscriptionId::new(id), end))
    }

    /// Gives up the place of a subscription that was not established.
    pub(crate) fn release_subscription(&self, id: SubscriptionId) {
        if let Some(active) = self.active.borrow_mut().as_mut() {
            active.subscriptions.remove(&id.raw());
        }
    }

    /// Records that the device established the subscription and queues the primed report and
    /// the established event. `false` when the subscription was taken out meanwhile.
    pub(crate) fn establish_subscription(
        &self,
        id: SubscriptionId,
        peer_id: u32,
        max_interval: Duration,
        primed: Gathered,
    ) -> bool {
        let mut active = self.active.borrow_mut();
        let Some(active) = active.as_mut() else {
            return false;
        };
        let Some(subscription) = active.subscriptions.get_mut(&id.raw()) else {
            return false;
        };
        subscription.peer_id = Some(peer_id);
        subscription.max_interval = max_interval;
        subscription.deadline = deadline_after(max_interval);
        let node = subscription.node;
        if let Some(report) = report_event(id, node, primed) {
            active.shared.push_event(report);
        }
        active
            .shared
            .push_event(ControllerEvent::SubscriptionEstablished {
                subscription: id,
                node,
                max_interval,
            });
        true
    }

    /// When the subscription counts as lost; `None` when it is over.
    pub(crate) fn subscription_deadline(&self, id: SubscriptionId) -> Option<Instant> {
        self.active
            .borrow()
            .as_ref()?
            .subscriptions
            .get(&id.raw())
            .map(|subscription| subscription.deadline)
    }

    /// Ends a subscription: with `cause` it is reported lost, without it ends silently.
    /// `false` when there is no such subscription.
    fn end_subscription(&self, id: SubscriptionId, cause: Option<SubscriptionLossCause>) -> bool {
        let mut active = self.active.borrow_mut();
        let Some(active) = active.as_mut() else {
            return false;
        };
        let Some(subscription) = active.subscriptions.remove(&id.raw()) else {
            return false;
        };
        subscription.end.raise();
        if let Some(cause) = cause
            && subscription.peer_id.is_some()
        {
            log::info!(
                "subscription {id} on node {} lost: {cause:?}",
                subscription.node
            );
            active.shared.push_event(ControllerEvent::SubscriptionLost {
                subscription: id,
                node: subscription.node,
                cause,
            });
        }
        true
    }

    /// Reports the subscription lost because no report arrived in time.
    pub(crate) fn lose_subscription(&self, id: SubscriptionId) {
        self.end_subscription(id, Some(SubscriptionLossCause::LivenessTimeout));
    }

    fn subscriptions_of(&self, node: NodeId) -> Vec<SubscriptionId> {
        self.active
            .borrow()
            .as_ref()
            .map(|active| {
                active
                    .subscriptions
                    .iter()
                    .filter(|(_, subscription)| subscription.node == node)
                    .map(|(id, _)| SubscriptionId::new(*id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Reports the established subscriptions on `node` lost with its session. A subscription
    /// that is being established is left to its own attempt.
    pub(crate) fn lose_subscriptions_of(&self, node: NodeId) {
        for id in self.subscriptions_of(node) {
            let established = self
                .active
                .borrow()
                .as_ref()
                .and_then(|active| active.subscriptions.get(&id.raw()))
                .is_some_and(|subscription| subscription.peer_id.is_some());
            if established {
                self.end_subscription(id, Some(SubscriptionLossCause::SessionLost));
            }
        }
    }

    /// Drops what the controller holds for `node`: its subscriptions, silently, and the
    /// session with it.
    fn forget(&self, matter: &Matter<'_>, node: NodeId) {
        for id in self.subscriptions_of(node) {
            self.end_subscription(id, None);
        }
        if let Some(index) = self.fabric.get() {
            matter.with_state(|state| {
                state.sessions.remove_case_for_peer(index, node.raw());
            });
            matter.transport().notify_session_removed();
        }
    }

    /// The subscription a report of `node` with the device's id `peer_id` belongs to.
    fn subscription_for(&self, node: NodeId, peer_id: u32) -> Option<SubscriptionId> {
        self.active
            .borrow()
            .as_ref()?
            .subscriptions
            .iter()
            .find(|(_, subscription)| {
                subscription.node == node && subscription.peer_id == Some(peer_id)
            })
            .map(|(id, _)| SubscriptionId::new(*id))
    }

    fn is_establishing_on(&self, node: NodeId) -> bool {
        self.active.borrow().as_ref().is_some_and(|active| {
            active
                .subscriptions
                .values()
                .any(|subscription| subscription.node == node && subscription.peer_id.is_none())
        })
    }

    /// Takes in one chunk of a report of the subscription `id`; the report is queued for the
    /// product when its last chunk is in.
    fn take_report(&self, id: SubscriptionId, report: &ReportDataResp<'_>) -> Result<(), ()> {
        let mut active = self.active.borrow_mut();
        let active = active.as_mut().ok_or(())?;
        let subscription = active.subscriptions.get_mut(&id.raw()).ok_or(())?;
        // Any report shows that the device and the subscription are alive.
        subscription.deadline = deadline_after(subscription.max_interval);
        if let Err(error) = subscription.arriving.add(report) {
            log::warn!(
                "report of subscription {id} on node {} not decoded: {:?}",
                subscription.node,
                error.code()
            );
            subscription.arriving = Gathered::default();
            return Ok(());
        }
        if !report.more_chunks.unwrap_or(false) {
            let gathered = std::mem::take(&mut subscription.arriving);
            if let Some(event) = report_event(id, subscription.node, gathered) {
                active.shared.push_event(event);
            }
        }
        Ok(())
    }
}

fn deadline_after(max_interval: Duration) -> Instant {
    let wait = max_interval + LIVENESS_ALLOWANCE;
    Instant::now()
        .checked_add(embassy_time::Duration::from_millis(
            u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        ))
        .unwrap_or(Instant::MAX)
}

impl ReportDataHandler for Controller {
    /// A report a device sent for a subscription. A report of a subscription the controller
    /// does not hold is answered `InvalidSubscription`, which makes the device drop it: that
    /// is how a subscription the product ended, or one of an earlier run, ends on the device.
    async fn handle_report(
        &self,
        ctx: impl ReportContext,
        report: &ReportDataResp<'_>,
    ) -> Result<(), ImStatusErrorCode> {
        let origin = ctx.subscription();
        let unknown = Err(ImStatusErrorCode::InvalidSubscription);
        if self.fabric_index().ok() != Some(origin.fabric_idx) {
            return unknown;
        }
        let Some(peer_id) = origin.subscription_id else {
            return unknown;
        };
        let node = NodeId::new(origin.peer_node_id);
        // The first report after the priming may overtake the registration of a subscription
        // whose establishment this thread has not finished handling yet.
        let waited = Instant::now();
        let id = loop {
            if let Some(id) = self.subscription_for(node, peer_id) {
                break id;
            }
            let elapsed = Instant::now().saturating_duration_since(waited);
            if !self.is_establishing_on(node)
                || elapsed.as_millis() >= u64::try_from(REGISTRATION_WAIT.as_millis()).unwrap_or(0)
            {
                return unknown;
            }
            Timer::after(embassy_time::Duration::from_millis(
                u64::try_from(REGISTRATION_STEP.as_millis()).unwrap_or(10),
            ))
            .await;
        };
        self.take_report(id, report)
            .or(Err(ImStatusErrorCode::InvalidSubscription))
    }
}

/// What handling the product's commands needs on the engine thread.
pub(crate) struct Context<'x, 't, C> {
    pub(crate) link: Link<'t, C>,
    pub(crate) tasks: &'x LocalTasks<'t>,
    pub(crate) node: &'x Arc<Shared>,
}

fn invalid(reason: &str) -> Error {
    Error::InvalidRequest {
        reason: String::from(reason),
    }
}

fn check_paths(count: usize) -> Result<(), Error> {
    if count == 0 {
        return Err(invalid("the request names no path"));
    }
    if count > MAX_PATHS_PER_REQUEST {
        return Err(Error::CapacityExceeded {
            what: "paths in one request",
        });
    }
    Ok(())
}

/// Handles one command of the product: what is answered from the controller's state is
/// answered at once, what talks to a device becomes a task that completes the reply.
pub(crate) async fn handle_command<'t, C, K>(command: Command, ctx: &Context<'_, 't, C>, kv: K)
where
    C: Crypto,
    K: KvBlobStoreAccess,
{
    let link = ctx.link;
    let controller = link.controller;
    let command = match command {
        Command::Start {
            identity,
            // Nothing is verified against trust roots yet, so there is nothing to trust.
            trust: AttestationTrust { .. },
            shared,
            options,
            reply,
        } => {
            let started = controller.start(
                link.matter,
                link.crypto,
                kv,
                &identity,
                Arc::clone(&shared),
                options,
            );
            if started.is_ok() {
                ctx.node.set_controller(Some(shared));
            }
            reply.complete(started);
            return;
        }
        other => other,
    };
    if !controller.is_active() || controller.is_stopping() {
        command.fail(Error::NotRunning);
        return;
    }
    match command {
        Command::Start { reply, .. } => reply.complete(Err(Error::AlreadyRunning)),
        Command::Fabric(reply) => {
            let info = controller
                .active
                .borrow()
                .as_ref()
                .map(|active| active.info.clone());
            reply.complete(info.ok_or(Error::NotRunning));
        }
        Command::Discover {
            filter,
            window,
            reply,
        } => ctx.tasks.spawn(0, async move {
            reply.complete(Ok(link.discover(filter, window).await));
        }),
        Command::Commission {
            target,
            node,
            policy,
            reply,
        } => {
            let prepared = if is_operational_node_id(node) {
                Pairing::parse(&target)
                    .and_then(|pairing| Ok((pairing, controller.begin_commissioning(node)?)))
            } else {
                Err(invalid("the node id is no operational node id"))
            };
            match prepared {
                Err(error) => reply.complete(Err(error)),
                Ok((pairing, cancel)) => ctx.tasks.spawn(0, async move {
                    let result =
                        commission::commission(link, pairing, node, &policy, &cancel).await;
                    controller.end_commissioning(node);
                    reply.complete(result);
                }),
            }
        }
        Command::CancelCommissioning(node, reply) => {
            reply.complete(controller.cancel_commissioning(node));
        }
        Command::Decommission(node, reply) => ctx.tasks.spawn(0, async move {
            let result = commission::decommission(link, node).await;
            if result.is_ok() {
                controller.forget(link.matter, node);
            }
            reply.complete(result);
        }),
        Command::Forget(node, reply) => {
            controller.forget(link.matter, node);
            reply.complete(Ok(()));
        }
        Command::Read {
            node,
            attributes,
            reply,
        } => match check_paths(attributes.len()) {
            Err(error) => reply.complete(Err(error)),
            Ok(()) => ctx.tasks.spawn(0, async move {
                reply.complete(link.read(node, &attributes).await);
            }),
        },
        Command::Write {
            node,
            writes,
            timed,
            reply,
        } => match check_paths(writes.len()) {
            Err(error) => reply.complete(Err(error)),
            Ok(()) => ctx.tasks.spawn(0, async move {
                reply.complete(link.write(node, &writes, timed).await);
            }),
        },
        Command::Invoke {
            node,
            command,
            fields,
            timed,
            reply,
        } => ctx.tasks.spawn(0, async move {
            reply.complete(link.invoke(node, command, &fields, timed).await);
        }),
        Command::Subscribe {
            node,
            request,
            reply,
        } => {
            let reserved =
                check_paths(request.attributes.len() + request.events.len()).and_then(|()| {
                    if request.min_interval > request.max_interval {
                        Err(invalid("the minimum interval exceeds the maximum interval"))
                    } else {
                        controller.reserve_subscription(node)
                    }
                });
            match reserved {
                Err(error) => reply.complete(Err(error)),
                Ok((id, end)) => ctx.tasks.spawn(0, async move {
                    link.subscribe(node, id, &request, &end, |result| reply.complete(result))
                        .await;
                }),
            }
        }
        Command::Unsubscribe(id, reply) => {
            reply.complete(if controller.end_subscription(id, None) {
                Ok(())
            } else {
                Err(Error::UnknownSubscription(id))
            });
        }
        Command::Stop(reply) => controller.begin_stop(reply),
    }
}

/// Carries out the stops the product asks for; never completes. A stop gives the
/// commissionings in progress the time to leave their devices commissionable; whatever else
/// is in flight ends where it stands.
pub(crate) async fn supervise<C>(ctx: &Context<'_, '_, C>) {
    let controller = ctx.link.controller;
    loop {
        poll_fn(|cx| {
            if controller.is_stopping() {
                Poll::Ready(())
            } else {
                *controller.supervisor.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
        let grace =
            embassy_time::Duration::from_millis(u64::try_from(STOP_GRACE.as_millis()).unwrap_or(0));
        let waited = Instant::now();
        while controller.commissionings_in_progress()
            && Instant::now().saturating_duration_since(waited) < grace
        {
            Timer::after(embassy_time::Duration::from_millis(10)).await;
        }
        ctx.tasks.abort(0);
        controller.finish(StopReason::Requested);
        ctx.node.set_controller(None);
        if let Some(reply) = controller.stopping.borrow_mut().take() {
            reply.complete(Ok(()));
        }
    }
}
