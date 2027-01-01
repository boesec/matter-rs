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
//!
//! **Turns.** What talks to a device does not start when the product asks for it but when its
//! turn comes: the controller has a fixed number of slots for interactions
//! ([`EXCHANGE_SLOTS`]) and for commissionings and discoveries ([`SETUP_SLOTS`]), and whatever
//! exceeds them waits in the order of arrival (see [`super::gate`]). Subscriptions being
//! established take at most [`SUBSCRIBE_SLOTS`] of the interaction slots, so that a read, a
//! write or a command never waits behind subscriptions only. A request that waits can still
//! be given up: its future is dropped, its node is forgotten or its commissioning cancelled,
//! and its place is free again at once. A node that does not answer holds its slot for no
//! longer than its own timeout.
//!
//! **Absent nodes.** A node that is not found on the network keeps its slot for the five
//! seconds of its lookup. So that the subscriptions of the nodes that are there do not wait
//! behind those of the nodes that are gone, a subscription gives its slot up when its node
//! is not found within [`LOOKUP_PATIENCE`] and is established from a queue of its own
//! instead, of which at most [`ABSENT_SLOTS`] are in progress ([`Controller::subscribe`]).
//! [`ABSENT_SLOTS`] has the reasons and the bound that follows.
//!
//! **One node.** Of all that, at most [`NODE_SLOTS`] interactions are in progress with one
//! and the same node, because a session carries only so many exchanges. Further ones wait
//! for their node first and take a slot afterwards.
//!
//! **The fabric.** The controller's fabric is a fabric of the node's table, so an
//! administrator of another fabric of the node can remove it. The node is looked at after
//! every poll of the engine thread ([`Controller::check_fabric`]): a fabric that is gone
//! ends every subscription and every commissioning in progress and is reported, and one job,
//! [`Controller::keep_fabric`], installs it again from its record as a start does. Until it
//! is back, whatever needs it fails with [`Error::FabricMissing`].
//!
//! **Liveness.** One job, [`Controller::watch`], sleeps until the earliest deadline of all
//! subscriptions and reports those whose reports stayed away. A subscription that is
//! established has no task and no timer of its own.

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
    StopReason, Storage, SubscriptionId, SubscriptionLossCause, UpdateStep,
};
#[cfg(not(feature = "ble-transport"))]
use matter_rs_engine::{BluetoothFault, BluetoothState};
use rs_matter::Matter;
use rs_matter::crypto::{CanonPkcSecretKey, Crypto};
use rs_matter::im::{ImStatusErrorCode, ReportContext, ReportDataHandler, ReportDataResp};
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::transport::network::MatterLocalService;
use rs_matter::transport::session::SessionMode;
use rs_matter::utils::futures::{Either, select};

use super::admin;
use super::attestation::TrustRoots;
use super::commission::{self, BusyRetry, Pairing};
use super::discovery::Discovery;
use super::fabric::{self, Authority, is_operational_node_id};
use super::gate::{Gate, NodeGate};
use super::interact::{Gathered, LIVENESS_ALLOWANCE, Link, Primed, report_event};
use super::signal::{Notice, Signal};
use super::update::{self, Updates};
use super::{
    ABSENT_SLOTS, Command, ControllerOptions, ControllerShared, EXCHANGE_SLOTS, LOOKUP_PATIENCE,
    MAX_ABSENT_NODES, MAX_PATHS_PER_REQUEST, NODE_SLOTS, SETUP_SLOTS, SUBSCRIBE_SLOTS,
};
use crate::channel::{Reply, Shared};
use crate::tasks::LocalTasks;

/// How long a stopping controller gives its commissionings to roll their devices back.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long the report handler waits for a subscription that is just being established to
/// be registered, and how often it looks. It waits only for a report that carries the id
/// the device named in the priming of that subscription: while it waits, the node receives
/// nothing from anybody.
const REGISTRATION_WAIT: Duration = Duration::from_secs(2);
const REGISTRATION_STEP: Duration = Duration::from_millis(10);

/// How long the controller waits before it installs its fabric again at the first step of
/// the delay; the wait doubles with every further step. A step is an attempt that failed, or
/// a removal that followed the last return of the fabric within [`RESTORE_SETTLED`]. The
/// first attempt after a removal out of the blue has no delay at all.
const RESTORE_DELAY: Duration = Duration::from_secs(1);

/// The longest wait before the fabric is installed again.
const MAX_RESTORE_DELAY: Duration = Duration::from_secs(300);

/// How long the fabric has to stay in the table for its next removal to count as a first
/// one again.
const RESTORE_SETTLED: Duration = Duration::from_secs(600);

/// The wait before the fabric is installed again at `step` of the delay.
fn restore_delay(step: u32) -> Duration {
    match step {
        0 => Duration::ZERO,
        step => RESTORE_DELAY
            .saturating_mul(1_u32.checked_shl(step - 1).unwrap_or(u32::MAX))
            .min(MAX_RESTORE_DELAY),
    }
}

/// How the controller's fabric came and went, for installing it again.
#[derive(Default)]
struct Recovery {
    /// How often the fabric was removed from the node. A request that began before a
    /// removal tells by it why it ended.
    losses: u64,
    /// How many removals in a row followed a return of the fabric within
    /// [`RESTORE_SETTLED`]: the step of the delay the next attempt begins at.
    streak: u32,
    /// When the fabric was last installed again.
    restored: Option<Instant>,
    /// Why the last attempt failed, once that was reported.
    reported: Option<Error>,
    /// How many fabrics the node's table held when an attempt found it full.
    full_at: Option<usize>,
}

/// One subscription the controller holds or is establishing.
struct Subscription {
    node: NodeId,
    /// The id the device gave the subscription; `None` while it is being established.
    peer_id: Option<u32>,
    /// The session the subscription reports over: the one it was established on, then the
    /// one its latest report came over. A device that restarted resumes its subscriptions
    /// over a session it opens itself.
    session: Option<u32>,
    /// The id the device gave the subscription in a priming report, while the subscription
    /// is not established yet: the one id a report of the device may carry that belongs
    /// to a subscription without a `peer_id`.
    priming: Option<u32>,
    /// Raised to end the task that establishes the subscription.
    end: Rc<Signal>,
    /// When the subscription counts as lost unless a report arrives before.
    deadline: Instant,
    /// The maximum interval the device agreed to.
    max_interval: Duration,
    /// The chunks of a report that is still arriving.
    arriving: Gathered,
}

/// Who a controller that starts is and what it trusts.
pub(crate) struct Settings<'a> {
    pub(crate) identity: &'a ControllerIdentity,
    pub(crate) trust: &'a AttestationTrust,
}

/// The controller while it is started.
struct Active {
    shared: Arc<ControllerShared>,
    options: ControllerOptions,
    authority: Authority,
    /// The roots device attestations are checked against.
    trust: Rc<TrustRoots>,
    info: ControllerFabricInfo,
    /// The commissionings in progress by the node id the device is to get, each with the
    /// signal that cancels it.
    commissionings: BTreeMap<u64, Rc<Signal>>,
    subscriptions: BTreeMap<u64, Subscription>,
    next_subscription: u64,
    /// The nodes that were not found when the controller last looked for them, each with
    /// the signal that is raised when it is absent no longer.
    absent: BTreeMap<u64, Rc<Signal>>,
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
    /// The slots of the interactions with devices: reads, writes, commands, subscribe
    /// requests and the removal of the fabric from a device.
    exchanges: Gate,
    /// How many of those slots subscriptions being established may hold together.
    subscribing: Gate,
    /// How many of those the subscriptions of absent nodes may hold together.
    absent: Gate,
    /// How many interactions are in progress with one node.
    per_node: NodeGate,
    /// The slots of commissionings and discoveries.
    setup: Gate,
    /// Given when a subscription got a deadline the watch may not know yet.
    deadlines: Notice,
    /// How long after its maximum interval a subscription's report may still arrive.
    allowance: Duration,
    /// How long the lookup of a node may take a subscription outside the queue of the
    /// absent.
    patience: Duration,
    /// How a commissioning comes back to a device that is busy.
    busy_retry: BusyRetry,
    /// Given when the fabric is to be installed again: it was removed, or the node's
    /// fabric table got room after an attempt that found it full.
    restore: Notice,
    recovery: RefCell<Recovery>,
    /// The firmware update in progress, which the node's provider cluster and its
    /// transfers answer from.
    pub(crate) updates: Rc<Updates>,
}

/// A commissioning in progress, waiting for its turn included: taken off the controller's
/// list when it is dropped.
struct Commissioning<'a> {
    controller: &'a Controller,
    node: NodeId,
}

impl Drop for Commissioning<'_> {
    fn drop(&mut self) {
        self.controller.end_commissioning(self.node);
    }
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
            exchanges: Gate::new(EXCHANGE_SLOTS),
            subscribing: Gate::new(SUBSCRIBE_SLOTS),
            absent: Gate::new(ABSENT_SLOTS),
            per_node: NodeGate::new(NODE_SLOTS),
            setup: Gate::new(SETUP_SLOTS),
            deadlines: Notice::new(),
            allowance: LIVENESS_ALLOWANCE,
            patience: LOOKUP_PATIENCE,
            busy_retry: BusyRetry::default(),
            restore: Notice::new(),
            recovery: RefCell::new(Recovery::default()),
            updates: Rc::new(Updates::new()),
        }
    }

    /// Makes the controller keep its update where the node's provider cluster looks.
    pub(crate) fn with_updates(mut self, updates: Rc<Updates>) -> Self {
        self.updates = updates;
        self
    }

    /// Sets how a commissioning comes back to a device that is busy.
    pub(crate) fn with_busy_retry(mut self, retry: BusyRetry) -> Self {
        self.busy_retry = retry;
        self
    }

    pub(crate) fn busy_retry(&self) -> BusyRetry {
        self.busy_retry
    }

    /// Notes that the node's mDNS responder listens on another interface now.
    pub(crate) fn listens_on(&self, ipv6_scope: Option<u32>) {
        self.discovery.listens_on(ipv6_scope);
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
    ///
    /// # Errors
    ///
    /// [`Error::FabricMissing`] while the fabric is not in the node's fabric table,
    /// [`Error::NotRunning`] for a controller that is not started.
    pub(crate) fn fabric_index(&self) -> Result<NonZeroU8, Error> {
        match (self.is_active(), self.fabric.get()) {
            (true, Some(index)) => Ok(index),
            (true, None) => Err(Error::FabricMissing),
            _ => Err(Error::NotRunning),
        }
    }

    /// Whether a started controller is without its fabric.
    fn fabric_missing(&self) -> bool {
        self.is_active() && self.fabric.get().is_none()
    }

    /// How often the fabric was removed from the node so far.
    fn losses(&self) -> u64 {
        self.recovery.borrow().losses
    }

    /// Looks whether the node's fabric table still holds the controller's fabric, and
    /// whether it got room while the fabric waits for some. Called after every poll of the
    /// engine thread, so a removal is noticed by the poll that carried it out.
    ///
    /// The fabric is known by its index: rs-matter hands an index out again only after all
    /// others were used, so the fabric at that index between two polls is the same one.
    pub(crate) fn check_fabric(&self, matter: &Matter<'_>) {
        let Some(index) = self.fabric.get() else {
            let full_at = self.recovery.borrow().full_at;
            if full_at.is_some_and(|full_at| fabric_count(matter) < full_at) {
                self.recovery.borrow_mut().full_at = None;
                self.restore.notify();
            }
            return;
        };
        if matter.with_state(|state| state.fabrics.get(index).is_some()) {
            return;
        }
        // Nothing of the table is hidden from the product's view of the node any more.
        self.fabric.set(None);
        self.fabric_lost();
    }

    /// The controller's fabric was removed from the node: nothing that was built on it
    /// stands any more. rs-matter dropped the sessions on the fabric with it.
    fn fabric_lost(&self) {
        let mut active = self.active.borrow_mut();
        let Some(active) = active.as_mut() else {
            log::debug!("the fabric of the controller, which is not started, was removed");
            return;
        };
        {
            let mut recovery = self.recovery.borrow_mut();
            recovery.losses += 1;
            let settled = embassy_time::Duration::from_secs(RESTORE_SETTLED.as_secs());
            if recovery
                .restored
                .is_none_or(|at| Instant::now().saturating_duration_since(at) >= settled)
            {
                recovery.streak = 0;
            }
            recovery.reported = None;
            recovery.full_at = None;
        }
        log::debug!(
            "the controller's fabric was removed from the node; {} subscription(s) and {} \
             commissioning(s) end with it",
            active.subscriptions.len(),
            active.commissionings.len()
        );
        for (id, subscription) in std::mem::take(&mut active.subscriptions) {
            subscription.end.raise();
            if subscription.peer_id.is_some() {
                active.shared.push_event(ControllerEvent::SubscriptionLost {
                    subscription: SubscriptionId::new(id),
                    node: subscription.node,
                    cause: SubscriptionLossCause::SessionLost,
                });
            }
        }
        // A commissioning names the fabric by its index from its first step on.
        for cancel in active.commissionings.values() {
            cancel.raise();
        }
        // So does an update, and its device reaches the provider over the fabric.
        self.updates.interrupt();
        active.shared.push_event(ControllerEvent::FabricLost);
        self.restore.notify();
    }

    /// Installs the controller's fabric again whenever a started controller is without it;
    /// never completes.
    ///
    /// The first attempt after a removal follows at once. An attempt that failed is repeated
    /// with a growing delay ([`restore_delay`]), and at once when the node's fabric table got
    /// room after it was found full. A fabric that is removed again shortly after it came
    /// back is installed again with a growing delay too, so that an administrator who
    /// removes it over and over does not make the node spin. Each reason for a failure is
    /// reported once.
    pub(crate) async fn keep_fabric<C, K>(&self, matter: &Matter<'_>, crypto: &C, kv: K)
    where
        C: Crypto,
        K: KvBlobStoreAccess + Copy,
    {
        loop {
            self.restore.wait().await;
            let streak = self.recovery.borrow().streak;
            let mut failures = 0_u32;
            while self.fabric_missing() {
                let wait = restore_delay(streak.saturating_add(failures));
                if !wait.is_zero() {
                    let wait = embassy_time::Duration::from_millis(
                        u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                    );
                    // Room in the table cuts the wait short.
                    select(Timer::after(wait), self.restore.wait()).await;
                    if !self.fabric_missing() {
                        break;
                    }
                }
                if self.restore_fabric(matter, crypto, kv) {
                    self.recovery.borrow_mut().streak = streak.saturating_add(1);
                } else {
                    failures = failures.saturating_add(1);
                }
            }
        }
    }

    /// Makes one attempt to install the fabric again from its record, as a start does.
    /// `true` when the table holds it afterwards.
    fn restore_fabric<C, K>(&self, matter: &Matter<'_>, crypto: &C, kv: K) -> bool
    where
        C: Crypto,
        K: KvBlobStoreAccess,
    {
        let mut active = self.active.borrow_mut();
        let Some(active) = active.as_mut() else {
            return false;
        };
        let authority = &active.authority;
        let installed = match authority.find(matter) {
            Some(index) => Ok(index),
            None => authority.install(matter, crypto, kv),
        }
        .and_then(|index| Ok((index, authority.info(matter, index)?)));
        let mut recovery = self.recovery.borrow_mut();
        match installed {
            Ok((index, info)) => {
                // Hidden before anything looks at the fabric table again.
                self.fabric.set(Some(index));
                active.info = info;
                recovery.restored = Some(Instant::now());
                recovery.reported = None;
                recovery.full_at = None;
                log::debug!("the controller's fabric is installed again, at index {index}");
                active.shared.push_event(ControllerEvent::FabricRestored);
                true
            }
            Err(error) => {
                recovery.full_at =
                    matches!(error, Error::CapacityExceeded { .. }).then(|| fabric_count(matter));
                if recovery.reported.as_ref() != Some(&error) {
                    log::debug!("the controller's fabric was not installed again: {error}");
                    recovery.reported = Some(error.clone());
                    active
                        .shared
                        .push_event(ControllerEvent::FabricRestoreFailed { error });
                }
                false
            }
        }
    }

    /// Replaces what a started controller trusts. A commissioning that has read the roots
    /// already finishes with the ones it read; the next one sees the new ones.
    pub(crate) fn set_trust(&self, trust: &AttestationTrust) -> Result<(), Error> {
        let mut active = self.active.borrow_mut();
        let active = active.as_mut().ok_or(Error::NotRunning)?;
        active.trust = Rc::new(TrustRoots::new(trust));
        Ok(())
    }

    /// What a started controller trusts.
    pub(crate) fn trust_roots(&self) -> Result<Rc<TrustRoots>, Error> {
        let active = self.active.borrow();
        let active = active.as_ref().ok_or(Error::NotRunning)?;
        Ok(Rc::clone(&active.trust))
    }

    /// Queues an event for the product.
    pub(crate) fn emit(&self, event: ControllerEvent) {
        if let Some(active) = &*self.active.borrow() {
            active.shared.push_event(event);
        }
    }

    /// What the controller is on its fabric, while it is started.
    pub(crate) fn fabric_info(&self) -> Option<ControllerFabricInfo> {
        self.active
            .borrow()
            .as_ref()
            .map(|active| active.info.clone())
    }

    /// The compressed fabric id of the controller's fabric and the controller's node id in
    /// it, while the controller is started.
    fn operational_identity(&self) -> Option<(u64, u64)> {
        self.active
            .borrow()
            .as_ref()
            .map(|active| (active.info.compressed_fabric_id, active.info.node_id.raw()))
    }

    /// The compressed fabric id of the controller's fabric, while the controller is started.
    pub(crate) fn compressed_fabric_id(&self) -> Option<u64> {
        self.operational_identity().map(|(fabric, _)| fabric)
    }

    /// The signal that is raised when `node` is absent no longer, while it counts as absent.
    fn absence_of(&self, node: NodeId) -> Option<Rc<Signal>> {
        self.active
            .borrow()
            .as_ref()
            .and_then(|active| active.absent.get(&node.raw()).cloned())
    }

    /// Notes that `node` was not found on the network.
    fn note_absent(&self, node: NodeId) {
        if let Some(active) = self.active.borrow_mut().as_mut()
            && (active.absent.len() < MAX_ABSENT_NODES || active.absent.contains_key(&node.raw()))
        {
            active.absent.entry(node.raw()).or_default();
        }
    }

    /// Notes that `node` is there, or that nothing is known about it any more: it answered,
    /// announced itself or was forgotten. A subscription that waits among those of the
    /// absent nodes goes on among the others.
    fn note_present(&self, node: NodeId) {
        let absence = self
            .active
            .borrow_mut()
            .as_mut()
            .and_then(|active| active.absent.remove(&node.raw()));
        if let Some(absence) = absence {
            absence.raise();
        }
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
            self.note_present(node);
            self.emit(ControllerEvent::NodeAnnounced { node });
        }
    }

    fn start<C, K>(
        &self,
        matter: &Matter<'_>,
        crypto: &C,
        kv: K,
        settings: Settings<'_>,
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
        let Settings { identity, trust } = settings;
        let trust = Rc::new(TrustRoots::new(trust));
        fabric::validate(identity)?;
        let authority = Authority::load_or_create(crypto, &*self.storage, identity)?;
        let index = match authority.find(matter) {
            Some(index) => index,
            None => authority.install(matter, crypto, kv)?,
        };
        // Hidden before anything looks at the fabric table again.
        self.fabric.set(Some(index));
        // No device is let in to the provider before an update of this controller.
        update::revoke(matter, index);
        {
            // What the controller before this one went through says nothing about this one.
            let mut recovery = self.recovery.borrow_mut();
            *recovery = Recovery {
                losses: recovery.losses,
                ..Recovery::default()
            };
        }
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
            trust,
            info,
            commissionings: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            next_subscription: 1,
            absent: BTreeMap::new(),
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
            // Its devices have nothing more to say to this node.
            self.updates.stop_waiting();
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
                session: None,
                priming: None,
                end: Rc::clone(&end),
                deadline: Instant::MAX,
                max_interval: Duration::ZERO,
                arriving: Gathered::default(),
            },
        );
        Ok((SubscriptionId::new(id), end))
    }

    /// Notes the id the device gave the subscription `id` in a priming report, or with
    /// `None` that an attempt to establish it begins or was given up. Until the subscription
    /// is established, a report of the device with that id waits for it.
    pub(crate) fn note_priming(&self, id: SubscriptionId, peer_id: Option<u32>) {
        if let Some(active) = self.active.borrow_mut().as_mut()
            && let Some(subscription) = active.subscriptions.get_mut(&id.raw())
        {
            subscription.priming = peer_id;
        }
    }

    /// Gives up the place of a subscription that was not established.
    pub(crate) fn release_subscription(&self, id: SubscriptionId) {
        if let Some(active) = self.active.borrow_mut().as_mut() {
            active.subscriptions.remove(&id.raw());
        }
    }

    /// Records that the device established the subscription over the session `session` and
    /// queues the primed report and the established event. `false` when the subscription was
    /// taken out meanwhile.
    pub(crate) fn establish_subscription(&self, id: SubscriptionId, primed: Primed) -> bool {
        let Primed {
            gathered: primed,
            peer_id,
            max_interval,
            session,
        } = primed;
        let mut active = self.active.borrow_mut();
        let Some(active) = active.as_mut() else {
            return false;
        };
        let Some(subscription) = active.subscriptions.get_mut(&id.raw()) else {
            return false;
        };
        subscription.peer_id = Some(peer_id);
        subscription.priming = None;
        subscription.session = Some(session);
        subscription.max_interval = max_interval;
        subscription.deadline = deadline_after(max_interval + self.allowance);
        // The watch may be asleep until a later deadline than this one.
        self.deadlines.notify();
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
    #[cfg(test)]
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

    /// The established subscriptions whose deadline has passed at `now`, and the earliest
    /// deadline of the others.
    fn deadlines_at(&self, now: Instant) -> (Vec<SubscriptionId>, Option<Instant>) {
        let mut overdue = Vec::new();
        let mut next: Option<Instant> = None;
        if let Some(active) = &*self.active.borrow() {
            for (id, subscription) in &active.subscriptions {
                if subscription.peer_id.is_none() {
                    continue;
                }
                if subscription.deadline <= now {
                    overdue.push(SubscriptionId::new(*id));
                } else if next.is_none_or(|earliest| subscription.deadline < earliest) {
                    next = Some(subscription.deadline);
                }
            }
        }
        (overdue, next)
    }

    /// Watches the liveness of all subscriptions; never completes. A subscription is lost
    /// when no report arrived by its deadline, and each report moves the deadline.
    ///
    /// This is the one timer all subscriptions share: the job sleeps until the earliest
    /// deadline. A report only ever moves a deadline away, so the job then wakes once for
    /// nothing and sleeps again; a subscription that is established while it sleeps may be
    /// due earlier and gives it notice.
    pub(crate) async fn watch(&self) {
        loop {
            let (overdue, next) = self.deadlines_at(Instant::now());
            for id in overdue {
                // Only this subscription is given up. The session may be fine, and when it is
                // not, the next request to the node finds that out and replaces it.
                self.end_subscription(id, Some(SubscriptionLossCause::LivenessTimeout));
            }
            match next {
                Some(deadline) if deadline < Instant::MAX => {
                    select(Timer::at(deadline), self.deadlines.wait()).await;
                }
                _ => self.deadlines.wait().await,
            }
        }
    }

    /// Runs one interaction with `node` when its turn comes and completes `reply` with what
    /// it gave: when fewer than [`NODE_SLOTS`] interactions are in progress with that node,
    /// and a slot is free. Nothing is done for a reply nobody waits for any more by then.
    pub(crate) async fn interact<T>(
        &self,
        node: NodeId,
        reply: Reply<Result<T, Error>>,
        work: impl Future<Output = Result<T, Error>>,
    ) {
        let turn = async {
            // The turn of the node first: an interaction that waits for its node holds no
            // slot another node could use.
            let of_node = self.per_node.acquire(node.raw()).await;
            let slot = self.exchanges.acquire().await;
            (of_node, slot)
        };
        // Whether the request was given up is looked at first: a request that is given up
        // in the moment its turn comes does not begin.
        let turn = select(reply.abandoned(), turn).await;
        let Either::Second((of_node, slot)) = turn else {
            return;
        };
        let result = slot.run(work).await;
        drop(slot);
        drop(of_node);
        reply.complete(result);
    }

    /// Runs `work` with `node` when its turn comes, as [`interact`](Self::interact) does,
    /// for a task that has more than one thing to ask and answers its product itself.
    pub(crate) async fn in_turn<T>(&self, node: NodeId, work: impl Future<Output = T>) -> T {
        let of_node = self.per_node.acquire(node.raw()).await;
        let slot = self.exchanges.acquire().await;
        let result = slot.run(work).await;
        drop(slot);
        drop(of_node);
        result
    }

    /// Runs a commissioning or a discovery when its turn comes and completes `reply` with
    /// what it gave. `cancelled` resolves with the answer of work that is cancelled while it
    /// waits; nothing is done for a reply nobody waits for any more by then.
    pub(crate) async fn set_up<T>(
        &self,
        reply: Reply<Result<T, Error>>,
        cancelled: impl Future<Output = Error>,
        work: impl Future<Output = Result<T, Error>>,
    ) {
        let given_up = select(cancelled, reply.abandoned());
        let turn = select(given_up, self.setup.acquire()).await;
        let slot = match turn {
            Either::Second(slot) => slot,
            Either::First(Either::First(error)) => {
                reply.complete(Err(error));
                return;
            }
            Either::First(Either::Second(())) => return,
        };
        let result = slot.run(work).await;
        drop(slot);
        reply.complete(result);
    }

    /// Resolves when the lookup of a node has lasted longer than the controller's patience.
    /// `lookup` says since when the node is being looked for without an answer, while it
    /// is. Sleeps on a timer: to be run in a slot.
    async fn out_of_patience(&self, lookup: impl Fn() -> Option<Instant>) {
        let patience = embassy_time::Duration::from_millis(
            u64::try_from(self.patience.as_millis()).unwrap_or(u64::MAX),
        );
        loop {
            let now = Instant::now();
            let since = lookup();
            // Without a lookup there is nothing to lose patience with; one that begins
            // later is seen at the next look and still gets its whole time.
            let due = since
                .unwrap_or(now)
                .checked_add(patience)
                .unwrap_or(Instant::MAX);
            if since.is_some() && due <= now {
                return;
            }
            Timer::at(due).await;
        }
    }

    /// Establishes the subscription `id` on `node` when its turn comes: `attempt` makes the
    /// one attempt on the wire, and `reply` gets its result. `lookup` says since when the
    /// node is being looked for on the network without an answer, while it is.
    ///
    /// A node that is not found within the controller's patience gives its turn up: the
    /// attempt is dropped, the node counts as absent and the subscription takes a turn among
    /// those of the absent nodes, where `attempt` is called once more and has all the time
    /// it needs. The product sees one request and one answer. See [`ABSENT_SLOTS`].
    ///
    /// The subscription can end before it is established: its node is forgotten, which
    /// answers the request as for a node that is not reached, or the request is given up
    /// while it waits for its turn. Its place among the subscriptions is free again then.
    pub(crate) async fn subscribe<A>(
        &self,
        node: NodeId,
        id: SubscriptionId,
        end: &Signal,
        reply: Reply<Result<SubscriptionId, Error>>,
        attempt: impl Fn() -> A,
        lookup: impl Fn() -> Option<Instant>,
    ) where
        A: Future<Output = Result<Primed, Error>>,
    {
        // Ended before it was established. Whoever ended it has taken the subscription out
        // already; a controller that ended altogether answers its requests itself. A
        // subscription that ended with the controller's fabric says so.
        let losses = self.losses();
        let ended = |reply: Reply<Result<SubscriptionId, Error>>| {
            if self.is_active() {
                reply.complete(Err(if self.losses() == losses {
                    Error::NodeUnreachable(node)
                } else {
                    Error::FabricMissing
                }));
            }
        };
        let result = loop {
            let turn = async {
                // A node that was not found last waits among its like, unless it shows up
                // while it waits.
                let lane = match self.absence_of(node) {
                    None => None,
                    Some(absence) => match select(absence.wait(), self.absent.acquire()).await {
                        Either::First(()) => None,
                        Either::Second(lane) => Some(lane),
                    },
                };
                let place = self.subscribing.acquire().await;
                let of_node = self.per_node.acquire(node.raw()).await;
                let slot = self.exchanges.acquire().await;
                (lane, place, of_node, slot)
            };
            let given_up = select(end.wait(), reply.abandoned());
            // Looked at before the turn: a subscription that ended in the moment its turn
            // comes does not ask its device.
            let waited = select(given_up, turn).await;
            let (lane, place, of_node, slot) = match waited {
                Either::Second(turn) => turn,
                Either::First(Either::First(())) => return ended(reply),
                Either::First(Either::Second(())) => {
                    self.release_subscription(id);
                    return;
                }
            };
            self.note_priming(id, None);
            let work = async {
                if lane.is_some() {
                    return Some(attempt().await);
                }
                match select(self.out_of_patience(&lookup), attempt()).await {
                    Either::First(()) => None,
                    Either::Second(result) => Some(result),
                }
            };
            let attempted = select(end.wait(), slot.run(work)).await;
            drop(slot);
            drop(of_node);
            drop(place);
            drop(lane);
            match attempted {
                Either::Second(Some(result)) => break result,
                Either::Second(None) => {
                    // Nothing was sent to the node: it was not found yet.
                    log::debug!("node {node} not found yet; its subscription waits");
                    self.note_priming(id, None);
                    self.note_absent(node);
                }
                Either::First(()) => return ended(reply),
            }
        };
        let primed = match result {
            Ok(primed) => primed,
            Err(error) => {
                if matches!(error, Error::NodeUnreachable(_)) {
                    self.note_absent(node);
                }
                self.release_subscription(id);
                reply.complete(Err(error));
                return;
            }
        };
        self.note_present(node);
        if self.establish_subscription(id, primed) {
            reply.complete(Ok(id));
        } else {
            // Taken out while the device answered.
            ended(reply);
        }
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

    /// Reports the established subscriptions on `node` that report over the session `session`
    /// lost with it. A subscription that reports over another session stays, and one that is
    /// being established is left to its own attempt.
    pub(crate) fn lose_subscriptions_over(&self, node: NodeId, session: u32) {
        for id in self.subscriptions_of(node) {
            let over = self
                .active
                .borrow()
                .as_ref()
                .and_then(|active| active.subscriptions.get(&id.raw()))
                .is_some_and(|subscription| {
                    subscription.peer_id.is_some() && subscription.session == Some(session)
                });
            if over {
                self.end_subscription(id, Some(SubscriptionLossCause::SessionLost));
            }
        }
    }

    /// Drops what the controller holds for `node`: its subscriptions, silently, and the
    /// sessions with it.
    ///
    /// The sessions are expired, not removed. A removal of the controller's fabric ends here
    /// with the acknowledgement of the device's answer still to be sent, and maybe with
    /// reports of the device still being handled: an expired session sends and finishes
    /// what is under way, takes nothing new and is never used for a request again.
    fn forget(&self, matter: &Matter<'_>, node: NodeId) {
        for id in self.subscriptions_of(node) {
            self.end_subscription(id, None);
        }
        self.note_present(node);
        self.updates.forget(node);
        if let Some(index) = self.fabric.get() {
            update::sweep(matter, index, &self.updates);
            matter.with_state(|state| {
                state.sessions.expire_where(|session| {
                    session.get_local_fabric_idx() == index.get()
                        && session.get_peer_node_id() == Some(node.raw())
                        && matches!(session.get_session_mode(), SessionMode::Case { .. })
                });
            });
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

    /// Whether a subscription on `node` is being established that the device has named
    /// `peer_id` in a priming report. Only such a one can be meant by a report with that id
    /// which finds no subscription: any other id is of a subscription the controller does
    /// not hold, however many it is establishing on the node at that moment.
    pub(crate) fn is_priming(&self, node: NodeId, peer_id: u32) -> bool {
        self.active.borrow().as_ref().is_some_and(|active| {
            active.subscriptions.values().any(|subscription| {
                subscription.node == node
                    && subscription.peer_id.is_none()
                    && subscription.priming == Some(peer_id)
            })
        })
    }

    /// Takes in one chunk of a report of the subscription `id`; the report is queued for the
    /// product when its last chunk is in.
    /// `session` is the session the chunk came over.
    fn take_report(
        &self,
        id: SubscriptionId,
        session: u32,
        report: &ReportDataResp<'_>,
    ) -> Result<(), ()> {
        let mut active = self.active.borrow_mut();
        let active = active.as_mut().ok_or(())?;
        let subscription = active.subscriptions.get_mut(&id.raw()).ok_or(())?;
        // Any report shows that the device and the subscription are alive, and over which
        // session the subscription goes on.
        subscription.deadline = deadline_after(subscription.max_interval + self.allowance);
        subscription.session = Some(session);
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

/// How many fabrics the node's fabric table holds.
fn fabric_count(matter: &Matter<'_>) -> usize {
    matter.with_state(|state| state.fabrics.iter().count())
}

fn deadline_after(wait: Duration) -> Instant {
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
        let session = ctx.exchange().id().session_id();
        // The first report after the priming may overtake the registration of a subscription
        // whose establishment this thread has not finished handling yet. Nothing else is
        // waited for: the report lies in the one buffer everything the node receives passes
        // through, so while this waits no other device is heard. A device that kept its
        // subscriptions of an earlier run reports them as soon as it has a session again,
        // which is while the controller establishes the new one; those are refused at once.
        let waited = Instant::now();
        let id = loop {
            if let Some(id) = self.subscription_for(node, peer_id) {
                break id;
            }
            let elapsed = Instant::now().saturating_duration_since(waited);
            if !self.is_priming(node, peer_id)
                || elapsed.as_millis() >= u64::try_from(REGISTRATION_WAIT.as_millis()).unwrap_or(0)
            {
                return unknown;
            }
            Timer::after(embassy_time::Duration::from_millis(
                u64::try_from(REGISTRATION_STEP.as_millis()).unwrap_or(10),
            ))
            .await;
        };
        self.take_report(id, session, report)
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
            trust,
            shared,
            options,
            reply,
        } => {
            let started = controller.start(
                link.matter,
                link.crypto,
                kv,
                Settings {
                    identity: &identity,
                    trust: &trust,
                },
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
        Command::SetTrust(trust, reply) => reply.complete(controller.set_trust(&trust)),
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
            search,
            reply,
        } => ctx.tasks.spawn(0, async move {
            let discovery = link.discover_over(filter, window, search);
            controller
                .set_up(reply, std::future::pending(), discovery)
                .await;
        }),
        #[cfg(feature = "ble-transport")]
        Command::Bluetooth(reply) => ctx.tasks.spawn(0, async move {
            // Asking the radio is no work for a slot: nothing is sent to any device.
            let state = select(link.bluetooth.state(), reply.abandoned()).await;
            if let Either::First(state) = state {
                reply.complete(Ok(state));
            }
        }),
        #[cfg(not(feature = "ble-transport"))]
        Command::Bluetooth(reply) => reply.complete(Ok(BluetoothState::Unavailable(
            BluetoothFault::NotSupported,
        ))),
        Command::Commission {
            target,
            node,
            policy,
            options,
            reply,
        } => {
            let prepared = if is_operational_node_id(node) {
                options
                    .check()
                    .and_then(|()| Pairing::parse(&target))
                    .and_then(|pairing| {
                        if pairing.is_address() && !options.search.network() {
                            return Err(invalid(
                                "a device at an address is not looked for over Bluetooth",
                            ));
                        }
                        Ok((pairing, controller.begin_commissioning(node)?))
                    })
            } else {
                Err(invalid("the node id is no operational node id"))
            };
            match prepared {
                Err(error) => reply.complete(Err(error)),
                Ok((pairing, cancel)) => ctx.tasks.spawn(0, async move {
                    // Gone from the commissionings in progress however the task ends.
                    let _in_progress = Commissioning { controller, node };
                    // A commissioning that the removal of the controller's fabric cancelled
                    // ends with that reason.
                    let losses = controller.losses();
                    let why = move |error: Error| match error {
                        Error::CommissioningCancelled(_) if controller.losses() != losses => {
                            Error::FabricMissing
                        }
                        other => other,
                    };
                    let cancelled = async {
                        cancel.wait().await;
                        why(Error::CommissioningCancelled(node))
                    };
                    let work = async {
                        commission::commission(link, pairing, node, &policy, &options, &cancel)
                            .await
                            .map_err(why)
                    };
                    controller.set_up(reply, cancelled, work).await;
                }),
            }
        }
        Command::CancelCommissioning(node, reply) => {
            reply.complete(controller.cancel_commissioning(node));
        }
        Command::Decommission(node, reply) => ctx.tasks.spawn(0, async move {
            let work = async {
                let result = commission::decommission(link, node).await;
                if result.is_ok() {
                    controller.forget(link.matter, node);
                }
                result
            };
            controller.interact(node, reply, work).await;
        }),
        Command::Forget(node, reply) => {
            controller.forget(link.matter, node);
            reply.complete(Ok(()));
        }
        Command::OpenWindow {
            node,
            timeout,
            reply,
        } => match admin::window_timeout(timeout) {
            // Refused before anything is drawn or sent.
            Err(error) => reply.complete(Err(error)),
            Ok(timeout) => ctx.tasks.spawn(0, async move {
                controller
                    .interact(node, reply, admin::open_window(link, node, timeout))
                    .await;
            }),
        },
        Command::CloseWindow(node, reply) => ctx.tasks.spawn(0, async move {
            controller
                .interact(node, reply, admin::close_window(link, node))
                .await;
        }),
        Command::Fabrics(node, reply) => {
            let own = controller
                .active
                .borrow()
                .as_ref()
                .map(|active| active.info.clone());
            match own {
                None => reply.complete(Err(Error::NotRunning)),
                Some(own) => ctx.tasks.spawn(0, async move {
                    controller
                        .interact(node, reply, admin::fabrics(link, node, &own))
                        .await;
                }),
            }
        }
        Command::RemoveFabric {
            node,
            fabric,
            reply,
        } => ctx.tasks.spawn(0, async move {
            controller
                .interact(node, reply, admin::remove_fabric(link, node, fabric))
                .await;
        }),
        Command::UpdateFabricLabel { node, label, reply } => match admin::check_label(&label) {
            // Refused before anything is sent.
            Err(error) => reply.complete(Err(error)),
            Ok(()) => ctx.tasks.spawn(0, async move {
                controller
                    .interact(node, reply, admin::update_label(link, node, label))
                    .await;
            }),
        },
        Command::Read {
            node,
            attributes,
            reply,
        } => match check_paths(attributes.len()) {
            Err(error) => reply.complete(Err(error)),
            Ok(()) => ctx.tasks.spawn(0, async move {
                controller
                    .interact(node, reply, link.read(node, &attributes))
                    .await;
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
                controller
                    .interact(node, reply, link.write(node, &writes, timed))
                    .await;
            }),
        },
        Command::Invoke {
            node,
            command,
            fields,
            timed,
            reply,
        } => ctx.tasks.spawn(0, async move {
            controller
                .interact(node, reply, link.invoke(node, command, &fields, timed))
                .await;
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
                    let priming = |peer_id| controller.note_priming(id, Some(peer_id));
                    let attempt = || link.subscribe_attempt(node, &request, &priming);
                    let lookup = || link.lookup_since(node);
                    controller
                        .subscribe(node, id, &end, reply, attempt, lookup)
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
        #[cfg(feature = "groups")]
        Command::SetGroupKey { group, key, reply } => {
            let set = controller
                .fabric_index()
                .and_then(|fabric| super::groups::set_key(link.matter, kv, fabric, group, &key));
            reply.complete(set);
        }
        #[cfg(feature = "groups")]
        Command::InvokeGroup {
            group,
            command,
            fields,
            reply,
        } => {
            // The exchange is opened here, where the storage is at hand; the message is
            // sent by a task, because it may wait for the node's send buffer.
            let opened = controller
                .fabric_index()
                .and_then(|fabric| super::groups::open(link, kv, fabric, group));
            match opened {
                Err(error) => reply.complete(Err(error)),
                Ok(exchange) => ctx.tasks.spawn(0, async move {
                    let sent = super::groups::send(exchange, command, &fields).await;
                    reply.complete(sent);
                }),
            }
        }
        Command::Update {
            node,
            request,
            reply,
        } => {
            // The fabric first: without it no device is reached, and none gets in.
            let begun = controller
                .fabric_index()
                .and_then(|_| controller.updates.begin(node));
            match begun {
                Err(error) => reply.complete(Err(error)),
                Ok(begun) => {
                    controller.emit(ControllerEvent::UpdateStep {
                        node,
                        step: UpdateStep::Checking,
                    });
                    ctx.tasks.spawn(0, async move {
                        // Dropped with the task, however it ends: the update is over then.
                        let ticket = update::Ticket::new(link, begun, node);
                        let work = update::run(&ticket, &request);
                        // An update nobody waits for any more is given up.
                        let ended = select(reply.abandoned(), work).await;
                        drop(ticket);
                        if let Either::Second(ended) = ended {
                            reply.complete(ended);
                        }
                    });
                }
            }
        }
        Command::CancelUpdate(node, reply) => reply.complete(controller.updates.cancel(node)),
        Command::Stop(reply) => controller.begin_stop(reply),
    }
}

/// The controller's jobs next to its tasks; never completes.
pub(crate) async fn run<C, K>(ctx: &Context<'_, '_, C>, kv: K)
where
    C: Crypto,
    K: KvBlobStoreAccess + Copy,
{
    let link = ctx.link;
    let controller = link.controller;
    let fabric = controller.keep_fabric(link.matter, link.crypto, kv);
    let access = update::watch(link);
    let jobs = select(supervise(ctx), controller.watch());
    select(select(jobs, access), fabric).await;
}

/// Carries out the stops the product asks for; never completes. A stop gives the
/// commissionings in progress the time to leave their devices commissionable; whatever else
/// is in flight ends where it stands.
async fn supervise<C>(ctx: &Context<'_, '_, C>) {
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

#[cfg(test)]
#[path = "load_tests.rs"]
mod load_tests;

#[cfg(test)]
#[path = "fabric_loss_tests.rs"]
mod fabric_loss_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use matter_rs_engine::{
        AttestationTrust, ControllerEvent, ControllerIdentity, Error, MemoryStorage, NodeId,
        StopReason, Storage, SubscriptionId, SubscriptionLossCause, VendorId,
    };
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::im::ReportDataResp;
    use rs_matter::transport::network::Address;
    use rs_matter::transport::session::{MAX_SESSIONS, ReservedSession, SessionMode};

    use super::super::interact::{Gathered, Link, Primed};
    use super::super::{ControllerOptions, ControllerShared};
    use super::{Controller, Settings};
    use crate::matter::{OwnedMatter, new_matter};
    use crate::store::{FacadeKvStore, KeyIndex};

    const DEVICE: NodeId = NodeId::new(0x4001);
    const MAX_INTERVAL: Duration = Duration::from_secs(60);

    /// A controller started on a node that runs nothing: the session table is filled by hand,
    /// as the handshakes with a device would fill it.
    pub(crate) struct Bench {
        pub(crate) matter: OwnedMatter<'static>,
        pub(crate) controller: Controller,
        shared: Arc<ControllerShared>,
        /// The storage of the node, for what is persisted after the start.
        pub(crate) storage: Arc<dyn Storage>,
    }

    impl Bench {
        fn new() -> Self {
            Self::trusting(&AttestationTrust::default())
        }

        fn trusting(trust: &AttestationTrust) -> Self {
            Self::with(trust, 4, None)
        }

        /// A controller that holds `subscriptions` subscriptions and gives a report
        /// `allowance` after its maximum interval, where that is not the engine's own time.
        pub(crate) fn holding(subscriptions: usize, allowance: Option<Duration>) -> Self {
            Self::with(&AttestationTrust::default(), subscriptions, allowance)
        }

        fn with(
            trust: &AttestationTrust,
            max_subscriptions: usize,
            allowance: Option<Duration>,
        ) -> Self {
            let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
            let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
            let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
            let kv = matter.kv(FacadeKvStore::new(Arc::clone(&storage), index));
            matter.startup(&kv).unwrap();
            let mut controller = Controller::new(&matter, Arc::clone(&storage), None);
            if let Some(allowance) = allowance {
                controller.allowance = allowance;
            }
            let shared = Arc::new(ControllerShared::new());
            let identity = ControllerIdentity {
                fabric_id: 0x2A,
                node_id: NodeId::new(0x1_B669),
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("home"),
            };
            controller
                .start(
                    &matter,
                    &test_only_crypto(),
                    &kv,
                    Settings {
                        identity: &identity,
                        trust,
                    },
                    Arc::clone(&shared),
                    ControllerOptions { max_subscriptions },
                )
                .unwrap();
            Self {
                matter,
                controller,
                shared,
                storage,
            }
        }

        /// Adds an established CASE session with `node` on the controller's fabric, as the
        /// controller's or the device's handshake leaves it, and returns its id.
        pub(crate) fn open_session(&self, node: NodeId) -> u32 {
            self.open_session_on(self.controller.fabric_index().unwrap(), node)
        }

        /// Adds an established CASE session with `node` on the fabric `fabric` of the node.
        pub(crate) fn open_session_on(&self, fabric: std::num::NonZeroU8, node: NodeId) -> u32 {
            let crypto = test_only_crypto();
            let mut reserved = ReservedSession::reserve_now(self.matter.transport(), &crypto)
                .expect("the session table has room");
            let id = reserved.id();
            let local = u16::try_from(id % 0xFFFF).unwrap() + 1;
            reserved
                .update(
                    0x1_B669,
                    node.raw(),
                    local,
                    local,
                    Address::default(),
                    SessionMode::Case {
                        fab_idx: fabric,
                        cat_ids: Default::default(),
                    },
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            reserved.complete();
            id
        }

        pub(crate) fn sessions(&self) -> Vec<u32> {
            self.matter
                .with_state(|state| state.sessions.iter().map(|session| session.id()).collect())
        }

        /// Establishes a subscription on `node` over `session`, as an answered subscribe
        /// request does.
        pub(crate) fn subscribe_over(
            &self,
            node: NodeId,
            peer_id: u32,
            session: u32,
        ) -> SubscriptionId {
            self.subscribe_for(node, peer_id, session, MAX_INTERVAL)
        }

        /// [`Self::subscribe_over`] with the maximum interval the device agreed to.
        pub(crate) fn subscribe_for(
            &self,
            node: NodeId,
            peer_id: u32,
            session: u32,
            max_interval: Duration,
        ) -> SubscriptionId {
            let (id, _end) = self.controller.reserve_subscription(node).unwrap();
            assert!(self.controller.establish_subscription(
                id,
                Primed {
                    gathered: Gathered::default(),
                    peer_id,
                    max_interval,
                    session,
                }
            ));
            id
        }

        /// A report without data of the subscription `id`, arriving over `session`.
        pub(crate) fn report_over(&self, id: SubscriptionId, session: u32) {
            let empty = ReportDataResp {
                subscription_id: None,
                attr_reports: None,
                event_reports: None,
                more_chunks: None,
                suppress_response: Some(true),
                interaction_model_revision: None,
            };
            self.controller.take_report(id, session, &empty).unwrap();
        }

        /// The events queued for the product so far.
        pub(crate) fn events(&self) -> Vec<ControllerEvent> {
            let mut context = Context::from_waker(Waker::noop());
            let mut events = Vec::new();
            while let Poll::Ready(Ok(event)) = self.shared.poll_event(&mut context) {
                events.push(event);
            }
            events
        }

        pub(crate) fn losses(&self) -> Vec<(SubscriptionId, SubscriptionLossCause)> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    ControllerEvent::SubscriptionLost {
                        subscription,
                        cause,
                        ..
                    } => Some((subscription, cause)),
                    _ => None,
                })
                .collect()
        }
    }

    /// A device that restarted resumes its subscription over a session it opens itself; the
    /// request still waiting on the session from before the restart then times out. Only that
    /// session goes: the newer one and the subscription on it stay, without a loss.
    #[test]
    fn a_timeout_on_an_older_session_keeps_the_newer_session_and_its_subscription() {
        let bench = Bench::new();
        let crypto = test_only_crypto();
        #[cfg(feature = "ble-transport")]
        let bluetooth = crate::controller::bluetooth::Bluetooth::new(
            None,
            crate::controller::bluetooth::BluetoothTimes::default(),
        );
        let link = Link {
            matter: &bench.matter,
            crypto: &crypto,
            controller: &bench.controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        };
        let older = bench.open_session(DEVICE);
        let subscription = bench.subscribe_over(DEVICE, 7, older);
        // The restart: the device opens a session of its own and resumes the subscription
        // over it with a report.
        let newer = bench.open_session(DEVICE);
        bench.report_over(subscription, newer);
        let _ = bench.events();

        link.drop_session(DEVICE, older);

        let sessions = bench.sessions();
        assert!(!sessions.contains(&older), "the stale session was dropped");
        assert!(sessions.contains(&newer), "the newer session stays");
        assert_eq!(
            bench.losses(),
            vec![],
            "the resumed subscription was not lost"
        );
        assert!(
            bench
                .controller
                .subscription_deadline(subscription)
                .is_some(),
            "the resumed subscription is still held"
        );
        // It goes on: the next report over the newer session is taken.
        bench.report_over(subscription, newer);
        assert!(
            bench
                .controller
                .subscription_deadline(subscription)
                .is_some()
        );
    }

    /// Of two subscriptions on one device, the one that reports over the session that timed
    /// out is lost, once; the one on the other session stays.
    #[test]
    fn a_timeout_loses_only_the_subscriptions_over_that_session() {
        let bench = Bench::new();
        let crypto = test_only_crypto();
        #[cfg(feature = "ble-transport")]
        let bluetooth = crate::controller::bluetooth::Bluetooth::new(
            None,
            crate::controller::bluetooth::BluetoothTimes::default(),
        );
        let link = Link {
            matter: &bench.matter,
            crypto: &crypto,
            controller: &bench.controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        };
        let older = bench.open_session(DEVICE);
        let newer = bench.open_session(DEVICE);
        let stale = bench.subscribe_over(DEVICE, 1, older);
        let alive = bench.subscribe_over(DEVICE, 2, newer);
        let _ = bench.events();

        link.drop_session(DEVICE, older);

        assert_eq!(
            bench.losses(),
            vec![(stale, SubscriptionLossCause::SessionLost)]
        );
        assert!(bench.controller.subscription_deadline(stale).is_none());
        assert!(bench.controller.subscription_deadline(alive).is_some());
        assert_eq!(bench.sessions(), vec![newer]);
    }

    /// A timeout on the only session with the device loses its subscriptions, each exactly
    /// once: a second failure on the session that is gone reports nothing more.
    #[test]
    fn a_timeout_on_the_only_session_loses_its_subscriptions_once() {
        let bench = Bench::new();
        let crypto = test_only_crypto();
        #[cfg(feature = "ble-transport")]
        let bluetooth = crate::controller::bluetooth::Bluetooth::new(
            None,
            crate::controller::bluetooth::BluetoothTimes::default(),
        );
        let link = Link {
            matter: &bench.matter,
            crypto: &crypto,
            controller: &bench.controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        };
        let only = bench.open_session(DEVICE);
        let first = bench.subscribe_over(DEVICE, 1, only);
        let second = bench.subscribe_over(DEVICE, 2, only);
        let _ = bench.events();

        link.drop_session(DEVICE, only);
        link.drop_session(DEVICE, only);

        let mut losses = bench.losses();
        losses.sort_by_key(|(id, _)| id.raw());
        assert_eq!(
            losses,
            vec![
                (first, SubscriptionLossCause::SessionLost),
                (second, SubscriptionLossCause::SessionLost),
            ]
        );
        assert_eq!(bench.sessions(), Vec::<u32>::new());
    }

    /// A failure on this device never takes another node's session or subscriptions with it,
    /// not even when it names a session that is not the device's.
    #[test]
    fn a_timeout_leaves_other_nodes_alone() {
        let bench = Bench::new();
        let crypto = test_only_crypto();
        #[cfg(feature = "ble-transport")]
        let bluetooth = crate::controller::bluetooth::Bluetooth::new(
            None,
            crate::controller::bluetooth::BluetoothTimes::default(),
        );
        let link = Link {
            matter: &bench.matter,
            crypto: &crypto,
            controller: &bench.controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        };
        let other_node = NodeId::new(0x3001);
        let other = bench.open_session(other_node);
        let theirs = bench.subscribe_over(other_node, 1, other);
        let _ = bench.events();

        link.drop_session(DEVICE, other);

        assert_eq!(bench.losses(), vec![]);
        assert_eq!(bench.sessions(), vec![other]);
        assert!(bench.controller.subscription_deadline(theirs).is_some());
    }

    /// The session table at its fullest: every device restarted while the controller went
    /// on, so the controller holds two sessions with each of 128 devices, the one from
    /// before, which is dead, and the one the device opened to resume its subscription. The
    /// table of 256 is full. The next session to come, a handshake with one more device,
    /// takes the place of the session that was used longest ago, a dead one: no session a
    /// subscription reports over is lost.
    #[test]
    fn a_full_session_table_gives_up_a_dead_session_for_a_new_one() {
        const DEVICES: u64 = 128;
        let bench = Bench::new();
        let device = |number: u64| NodeId::new(0x5000 + number);
        let dead: Vec<u32> = (0..DEVICES)
            .map(|number| bench.open_session(device(number)))
            .collect();
        // The sessions the devices opened are used later than the ones from before.
        std::thread::sleep(Duration::from_millis(5));
        let live: Vec<u32> = (0..DEVICES)
            .map(|number| bench.open_session(device(number)))
            .collect();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(bench.sessions().len(), MAX_SESSIONS);

        let crypto = test_only_crypto();
        let reserved = matter_rs_engine::testing::block_on(ReservedSession::reserve(
            bench.matter.transport(),
            &crypto,
        ))
        .expect("the table makes room");

        let left = bench.sessions();
        assert_eq!(left.len(), MAX_SESSIONS);
        assert!(left.contains(&reserved.id()));
        let gone: Vec<u32> = dead
            .iter()
            .chain(&live)
            .copied()
            .filter(|session| !left.contains(session))
            .collect();
        assert_eq!(
            gone,
            [dead[0]],
            "the dead session used longest ago is given up"
        );
    }

    #[test]
    fn the_trust_of_a_started_controller_is_the_one_it_was_started_with() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/interop/paa/Chip-Test-PAA-FFF1-Cert.der");
        let mut trust = AttestationTrust::default();
        trust.additional_roots.push(std::fs::read(path).unwrap());
        let bench = Bench::trusting(&trust);
        assert_eq!(bench.controller.trust_roots().unwrap().len(), 1);

        bench.controller.finish(StopReason::Requested);
        assert!(matches!(
            bench.controller.trust_roots(),
            Err(Error::NotRunning)
        ));
    }

    #[test]
    fn the_trust_of_a_running_controller_can_be_replaced() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/interop/paa/Chip-Test-PAA-FFF1-Cert.der");
        let mut trust = AttestationTrust::default();
        let bench = Bench::trusting(&trust);
        // What a commissioning in progress holds stays what it read.
        let before = bench.controller.trust_roots().unwrap();
        assert_eq!(before.len(), 0);

        trust.additional_roots.push(std::fs::read(path).unwrap());
        bench.controller.set_trust(&trust).unwrap();
        assert_eq!(bench.controller.trust_roots().unwrap().len(), 1);
        assert_eq!(before.len(), 0);

        bench
            .controller
            .set_trust(&AttestationTrust::default())
            .unwrap();
        assert_eq!(bench.controller.trust_roots().unwrap().len(), 0);

        bench.controller.finish(StopReason::Requested);
        assert!(matches!(
            bench.controller.set_trust(&trust),
            Err(Error::NotRunning)
        ));
    }
}
