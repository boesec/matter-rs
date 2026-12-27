//! The registry for an async product: the model driven by the subscription manager, the
//! engine and the injected timer.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::poll_fn;
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use matter_rs_engine::{
    AttributePath, AttributeReport, BoxFuture, ConcreteAttributePath, ControllerEvent,
    ControllerRunning, EventPath, NodeId, Storage, SubscribeRequest,
};

use super::exposure::{Exposure, ExposureChange};
use super::model::{Entry, Model};
use super::structure::NodeStructure;
use super::{AttributeView, FabricRemoval, Freshness, NodeState, RecordProblem, RegistryEvent};
use crate::backoff::RandomSource;
use crate::error::Error;
use crate::node_id::NodeIdAllocator;
use crate::subscription::{
    MAX_INTERVAL_CEILING, ManagerEvent, SubscriptionHandle, SubscriptionManager, Timer,
};

type EngineError = matter_rs_engine::Error;

/// A read in flight, with the node and the establishment it belongs to.
struct PendingRead<'a> {
    node: NodeId,
    epoch: u64,
    call: BoxFuture<'a, Result<Vec<AttributeReport>, EngineError>>,
}

/// A change of a node's fabric label in flight.
struct PendingLabel<'a> {
    node: NodeId,
    call: BoxFuture<'a, Result<(), EngineError>>,
}

/// Whether the node itself refused the label. Anything else, a node that is not reached
/// above all, says nothing about the next attempt.
const fn refused(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::FabricLabelConflict(_)
            | EngineError::FabricLabelRefused { .. }
            | EngineError::InteractionRefused { .. }
    )
}

/// A removal in flight: the device is asked to drop the fabric, then the engine forgets the
/// node.
struct Removal<'a> {
    node: NodeId,
    /// What the device answered, once it has: the rest is the engine forgetting the node.
    told: Option<Result<(), EngineError>>,
    call: BoxFuture<'a, Result<(), EngineError>>,
}

impl<'a> Removal<'a> {
    /// Drives the removal; the device's answer once the engine has forgotten the node.
    fn poll(
        &mut self,
        engine: &'a dyn ControllerRunning,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), EngineError>> {
        loop {
            let Poll::Ready(result) = self.call.as_mut().poll(cx) else {
                return Poll::Pending;
            };
            match self.told.take() {
                // Whatever the engine said to forgetting: it holds nothing for the node
                // that will outlive it.
                Some(told) => return Poll::Ready(told),
                None => {
                    self.told = Some(result);
                    self.call = engine.forget(self.node);
                }
            }
        }
    }
}

/// How the registry subscribes to its nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryConfig {
    /// The shortest time between two reports the registry asks a device for.
    pub min_interval: Duration,
    /// The longest time without a report the registry asks a device for. A device that
    /// stops answering is noticed after this time plus the engine's allowance. The
    /// subscription manager lowers a longer one to its ceiling
    /// ([`MAX_INTERVAL_CEILING`](crate::subscription::MAX_INTERVAL_CEILING)).
    pub max_interval: Duration,
}

impl Default for RegistryConfig {
    /// At most one report per second, and one at least every five minutes: the ceiling of
    /// the subscription manager
    /// ([`MAX_INTERVAL_CEILING`](crate::subscription::MAX_INTERVAL_CEILING)), which is
    /// gentle on battery-powered devices. A device that falls silent is noticed that much
    /// later.
    fn default() -> Self {
        Self {
            min_interval: Duration::from_secs(1),
            max_interval: MAX_INTERVAL_CEILING,
        }
    }
}

/// What the registry knows about one node.
#[derive(Debug, Clone, Copy)]
pub struct NodeView<'a> {
    id: NodeId,
    entry: &'a Entry,
}

impl<'a> NodeView<'a> {
    /// The node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.id
    }

    /// The label the node was given, if any.
    #[must_use]
    pub fn label(&self) -> Option<&'a str> {
        self.entry.label()
    }

    /// Where the node stands.
    #[must_use]
    pub const fn state(&self) -> NodeState {
        self.entry.state()
    }

    /// How the node is shown to the outside: the stored settings, or the defaults while
    /// the node's record cannot be read (see [`Registry::load_problems`]).
    #[must_use]
    pub const fn exposure(&self) -> &'a Exposure {
        self.entry.exposure()
    }

    /// Whether the node's values are current or last known.
    #[must_use]
    pub const fn freshness(&self) -> Freshness {
        self.entry.freshness()
    }

    /// The structure of the node; empty while nothing is known about it.
    #[must_use]
    pub const fn structure(&self) -> &'a NodeStructure {
        self.entry.structure()
    }

    /// The value of one attribute; `None` when the registry has none for it.
    #[must_use]
    pub fn attribute(&self, path: &ConcreteAttributePath) -> Option<AttributeView<'a>> {
        self.entry.attribute(path)
    }

    /// Every attribute the registry has a value for, in the order of their paths.
    pub fn attributes(&self) -> impl Iterator<Item = AttributeView<'a>> + use<'a> {
        self.entry.attributes()
    }

    /// How many attributes the registry has a value for.
    #[must_use]
    pub fn attribute_count(&self) -> usize {
        self.entry.attribute_count()
    }

    /// The highest event number the node reported, when it reported an event.
    #[must_use]
    pub const fn event_watermark(&self) -> Option<u64> {
        self.entry.watermark()
    }
}

/// The registry of commissioned nodes on a running controller. The
/// [parent module](super) says what it keeps and by which rules.
///
/// The registry does its work inside [`next`](Self::next) (or
/// [`poll_next`](Self::poll_next)); nothing happens while it is not awaited. The future
/// `next` returns may be dropped at any time and nothing is lost, so a consumer can wait for
/// `next` and for its own commands at once and call [`add`](Self::add) or
/// [`remove`](Self::remove) in between.
///
/// The registry is the one consumer of the engine's events: it owns the subscription manager
/// of the controller. Events that are not about its subscriptions come out unchanged as
/// [`RegistryEvent::Engine`].
pub struct Registry<'a, R> {
    engine: &'a dyn ControllerRunning,
    timer: &'a dyn Timer,
    manager: SubscriptionManager<'a, R>,
    model: Model,
    ids: NodeIdAllocator,
    config: RegistryConfig,
    handles: BTreeMap<SubscriptionHandle, NodeId>,
    subscribed: BTreeMap<NodeId, SubscriptionHandle>,
    /// Removals in flight: the device is asked to drop the fabric, then the engine forgets
    /// the node.
    removals: Vec<Removal<'a>>,
    /// Reads of endpoints that appeared without their content.
    reads: Vec<PendingRead<'a>>,
    /// Changes of fabric labels in flight.
    labels: Vec<PendingLabel<'a>>,
    /// The nodes that refused the label: they are not asked again.
    label_refused: BTreeSet<NodeId>,
    /// The nodes a failed change of the label was logged for.
    label_warned: BTreeSet<NodeId>,
    sleep: Option<(Duration, BoxFuture<'a, ()>)>,
    problems: Vec<RecordProblem>,
    /// The error once the engine's event stream has ended.
    ended: Option<Error>,
}

impl<R> core::fmt::Debug for Registry<'_, R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Registry")
            .field("model", &self.model)
            .field("subscribed", &self.subscribed.len())
            .field("removals", &self.removals.len())
            .finish_non_exhaustive()
    }
}

impl<'a, R: RandomSource> Registry<'a, R> {
    /// Reads the registry from `storage` and takes over the events of the running
    /// controller `engine`, whose own node id is `own`. No device is contacted: every stored
    /// node is served at once with its last known structure and values, and is subscribed to
    /// with the first [`next`](Self::next).
    ///
    /// `random` spreads the waits of the resubscription schedule; it needs to be uniform,
    /// not secret.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] when the list of nodes or the node id record cannot be loaded,
    /// [`Error::CorruptRecord`] when one of them cannot be read (it is left untouched),
    /// [`Error::InvalidNodeId`] when `own` is no operational node id. A record of a single
    /// node that cannot be read is no error; see [`load_problems`](Self::load_problems).
    pub fn load(
        engine: &'a dyn ControllerRunning,
        timer: &'a dyn Timer,
        random: R,
        storage: Arc<dyn Storage>,
        own: NodeId,
        config: RegistryConfig,
    ) -> Result<Self, Error> {
        let mut ids = NodeIdAllocator::load(Arc::clone(&storage), own)?;
        let (model, problems) = Model::load(storage, timer.now())?;
        for (node, _) in model.nodes() {
            // A list of nodes that is ahead of the id record (restored from a backup, say)
            // must not lead to an id being handed out twice.
            ids.mark_used(node)?;
        }
        let mut registry = Self {
            engine,
            timer,
            manager: SubscriptionManager::new(engine, timer, random),
            model,
            ids,
            config,
            handles: BTreeMap::new(),
            subscribed: BTreeMap::new(),
            removals: Vec::new(),
            reads: Vec::new(),
            labels: Vec::new(),
            label_refused: BTreeSet::new(),
            label_warned: BTreeSet::new(),
            sleep: None,
            problems,
            ended: None,
        };
        registry.fill_slots();
        Ok(registry)
    }

    /// Sets the label the controller's fabric is to have on the nodes
    /// ([the rule](super#the-controllers-name-on-a-node)); an empty one leaves their labels
    /// alone. Call it before the first [`next`](Self::next): a node whose subscription stands
    /// already is looked at with its next one.
    pub fn set_fabric_label(&mut self, label: String) {
        self.model.set_fabric_label(label);
    }

    /// The records that could not be read when the registry was loaded. Each cost its node
    /// what it held and nothing else.
    #[must_use]
    pub fn load_problems(&self) -> &[RecordProblem] {
        &self.problems
    }

    /// Hands out the node id for the next device to commission: one that was never handed
    /// out before, also not to a node that was removed since.
    ///
    /// # Errors
    ///
    /// As [`NodeIdAllocator::allocate`].
    pub fn allocate_node_id(&mut self) -> Result<NodeId, Error> {
        self.ids.allocate()
    }

    /// Makes the device that was commissioned as `node` a node of the registry, with an
    /// optional label. The node is written to the storage before the call returns and is
    /// subscribed to with the next [`next`](Self::next).
    ///
    /// # Errors
    ///
    /// [`Error::NodeAlreadyKnown`] for a node the registry has, [`Error::InvalidNodeId`]
    /// when `node` is no operational node id, [`Error::Storage`] when the node cannot be
    /// written; the registry is unchanged then.
    pub fn add(&mut self, node: NodeId, label: Option<String>) -> Result<(), Error> {
        self.ids.mark_used(node)?;
        self.model.add(node, label)?;
        self.fill_slots();
        Ok(())
    }

    /// As [`add`](Self::add), with the settings the node starts with
    /// ([`exposure`](super::exposure)); what `exposure` leaves out gets its default. A
    /// topic name that another node has taken since it was checked
    /// ([`check_exposure`](Self::check_exposure)) is replaced by a derived one.
    ///
    /// # Errors
    ///
    /// As [`add`](Self::add).
    pub fn add_exposed(
        &mut self,
        node: NodeId,
        label: Option<String>,
        exposure: &ExposureChange,
    ) -> Result<(), Error> {
        self.ids.mark_used(node)?;
        self.model.add_exposed(node, label, exposure)?;
        self.fill_slots();
        Ok(())
    }

    /// Checks a change of the settings of `node` without making it, or with `None` the
    /// settings of a device that is still to be commissioned.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidTopic`] for a topic that is no topic name, [`Error::TopicTaken`]
    /// when another node has it.
    pub fn check_exposure(
        &self,
        node: Option<NodeId>,
        change: &ExposureChange,
    ) -> Result<(), Error> {
        self.model.check_exposure(node, change)
    }

    /// Changes how a node is shown to the outside; what `change` leaves out stays. The
    /// settings are written before the call returns, which returns the settings before.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownNode`], what [`check_exposure`](Self::check_exposure) refuses, and
    /// [`Error::Storage`] when the settings cannot be written; they are unchanged then.
    pub fn set_exposure(
        &mut self,
        node: NodeId,
        change: &ExposureChange,
    ) -> Result<Exposure, Error> {
        self.model.set_exposure(node, change)
    }

    /// Sets or clears the label of a node; it is written before the call returns.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownNode`] for a node the registry does not have, [`Error::Storage`]
    /// when the label cannot be written; the label is unchanged then.
    pub fn set_label(&mut self, node: NodeId, label: Option<String>) -> Result<(), Error> {
        self.model.set_label(node, label)
    }

    /// Starts removing a node. Its subscription ends, the device is asked to drop the
    /// controller's fabric, and when that has succeeded or failed the node is forgotten by
    /// the engine and deleted from the storage. [`RegistryEvent::Removed`] reports the end
    /// and whether the fabric may remain on the device; until then the node is listed as
    /// [`NodeState::Removing`]. The removal runs inside [`next`](Self::next) and delays no
    /// other node.
    ///
    /// A removal that is in flight when the engine stops is ended at once: the node is
    /// deleted and reported with [`FabricRemoval::MayRemain`] before the engine's stop event.
    /// A product that stops without waiting for that event calls
    /// [`finish_removals`](Self::finish_removals) before it drops the registry.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownNode`] for a node the registry does not have or is removing already.
    pub fn remove(&mut self, node: NodeId) -> Result<(), Error> {
        self.model.begin_removal(node)?;
        if let Some(handle) = self.subscribed.remove(&node) {
            self.handles.remove(&handle);
            // The handle is the manager's unless the engine stopped, which ended it.
            let _ = self.manager.unsubscribe(handle);
        }
        self.reads.retain(|read| read.node != node);
        self.labels.retain(|label| label.node != node);
        self.removals.push(Removal {
            node,
            told: None,
            call: self.engine.decommission(node),
        });
        Ok(())
    }

    /// The nodes of the registry in ascending order of their ids.
    pub fn nodes(&self) -> impl Iterator<Item = NodeView<'_>> {
        self.model.nodes().map(|(id, entry)| NodeView { id, entry })
    }

    /// One node; `None` when the registry does not have it.
    #[must_use]
    pub fn node(&self, node: NodeId) -> Option<NodeView<'_>> {
        self.model
            .node(node)
            .map(|entry| NodeView { id: node, entry })
    }

    /// The handle of the node's subscription at the subscription manager, for logs and
    /// diagnosis. It stays the same for as long as the node is subscribed to, across every
    /// loss and re-establishment. `None` for a node that has no subscription: one over the
    /// engine's capacity, one that is being removed, and every node once the engine stopped.
    #[must_use]
    pub fn subscription(&self, node: NodeId) -> Option<SubscriptionHandle> {
        self.subscribed.get(&node).copied()
    }

    /// Ends every removal in flight without waiting for its device: the nodes are deleted
    /// from the registry and from the storage now. Call it when the product stops cleanly
    /// and does not wait for the engine's stop event, before the registry is dropped;
    /// otherwise a node whose removal was in flight is still stored and is back after the
    /// next start. The registry does it itself when the engine reports its stop.
    ///
    /// Each node is reported with [`RegistryEvent::Removed`] by a later
    /// [`next`](Self::next): with what its device answered if it had answered, else with
    /// [`FabricRemoval::MayRemain`] and the engine's `NotRunning` as the reason, because the
    /// device was not told in time. The engine is not asked to forget such a node; what it
    /// holds for it ends with the engine.
    pub fn finish_removals(&mut self) {
        self.end_removals(&mut Context::from_waker(Waker::noop()));
    }

    /// Writes everything that is unsaved. Call it when the product stops cleanly; the
    /// registry does it itself when the engine reports its stop. It does not end a removal
    /// in flight: see [`finish_removals`](Self::finish_removals).
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] with the first failure; every node is tried.
    pub fn flush(&mut self) -> Result<(), Error> {
        self.model.flush().map_err(Error::from)
    }

    /// When the registry next has something to do by itself, on the timer's clock: an
    /// attempt to subscribe or a write of collected values. `None` while neither waits.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        match (self.manager.next_deadline(), self.model.next_save()) {
            (Some(attempt), Some(save)) => Some(attempt.min(save)),
            (attempt, save) => attempt.or(save),
        }
    }

    /// Waits for the next event. The future may be dropped; nothing is lost.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with the engine's error (`NotRunning`) once the engine's stop event
    /// has been delivered.
    pub async fn next(&mut self) -> Result<RegistryEvent, Error> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// The poll form of [`next`](Self::next), for a consumer that polls it next to other
    /// sources by hand.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<RegistryEvent, Error>> {
        loop {
            if let Some(event) = self.model.poll_event() {
                return Poll::Ready(Ok(event));
            }
            if let Some(error) = &self.ended {
                return Poll::Ready(Err(error.clone()));
            }
            let mut progressed = self.poll_removals(cx);
            progressed |= self.start_reads();
            progressed |= self.poll_reads(cx);
            progressed |= self.start_labels();
            progressed |= self.poll_labels(cx);
            progressed |= self.poll_manager(cx);
            progressed |= self.poll_save(cx);
            if !progressed {
                return Poll::Pending;
            }
        }
    }

    /// What the registry subscribes to on a node: everything, from the first event the
    /// node has not delivered yet. The device may drop what an earlier run of the controller
    /// subscribed to.
    fn request(&self, node: NodeId) -> SubscribeRequest {
        let watermark = self.model.node(node).and_then(Entry::watermark);
        SubscribeRequest {
            attributes: vec![AttributePath::ALL],
            events: vec![EventPath::ALL],
            min_interval: self.config.min_interval.min(self.config.max_interval),
            max_interval: self.config.max_interval,
            event_min: watermark.map(|seen| seen.saturating_add(1)),
            keep_subscriptions: false,
        }
    }

    /// Subscribes to the nodes that have no subscription, in ascending order of their ids,
    /// for as long as the engine has room; the others are over capacity. A removal in
    /// flight keeps its place until it has ended, because the engine may still hold the
    /// subscription of the node that is going.
    fn fill_slots(&mut self) {
        let capacity = self.engine.capabilities().max_subscriptions;
        let waiting: Vec<NodeId> = self
            .model
            .nodes()
            .filter(|(node, entry)| {
                entry.state() != NodeState::Removing && !self.subscribed.contains_key(node)
            })
            .map(|(node, _)| node)
            .collect();
        for node in waiting {
            let used = self.subscribed.len() + self.removals.len();
            if capacity.is_some_and(|max| used >= max) {
                self.model.set_unsubscribed(node, NodeState::OverCapacity);
                continue;
            }
            match self.manager.subscribe(node, self.request(node)) {
                Ok(handle) => {
                    self.handles.insert(handle, node);
                    self.subscribed.insert(node, handle);
                    self.model.set_unsubscribed(node, NodeState::Subscribing);
                }
                // The engine stopped; the node keeps its last known values.
                Err(error) => log::debug!("node {node}: not subscribed: {error}"),
            }
        }
    }

    /// Takes in the removals that ended. `true` when one did.
    fn poll_removals(&mut self, cx: &mut Context<'_>) -> bool {
        let mut ended = Vec::new();
        let engine = self.engine;
        self.removals.retain_mut(|removal| {
            let Poll::Ready(told) = removal.poll(engine, cx) else {
                return true;
            };
            ended.push((removal.node, told));
            false
        });
        let progressed = !ended.is_empty();
        for (node, told) in ended {
            let fabric = match told {
                Ok(()) => FabricRemoval::Removed,
                Err(reason) => FabricRemoval::MayRemain { reason },
            };
            self.model.finish_removal(node, fabric);
        }
        if progressed {
            self.fill_slots();
        }
        progressed
    }

    /// Ends every removal in flight now. One that has ended, or whose device has answered,
    /// is reported with its result; the others were not told in time.
    fn end_removals(&mut self, cx: &mut Context<'_>) {
        let engine = self.engine;
        for mut removal in core::mem::take(&mut self.removals) {
            let told = match removal.poll(engine, cx) {
                Poll::Ready(told) => told,
                Poll::Pending => removal.told.take().unwrap_or(Err(EngineError::NotRunning)),
            };
            let fabric = match told {
                Ok(()) => FabricRemoval::Removed,
                Err(reason) => FabricRemoval::MayRemain { reason },
            };
            self.model.finish_removal(removal.node, fabric);
        }
    }

    /// Starts the reads the model asked for. `true` when one was started.
    fn start_reads(&mut self) -> bool {
        let wanted = self.model.take_reads();
        let started = !wanted.is_empty();
        let engine = self.engine;
        let most = engine
            .capabilities()
            .max_paths_per_request
            .unwrap_or(usize::MAX)
            .max(1);
        for read in wanted {
            log::debug!(
                "node {}: reading {} new endpoints the device did not report",
                read.node,
                read.endpoints.len()
            );
            for endpoints in read.endpoints.chunks(most) {
                let paths = endpoints
                    .iter()
                    .map(|endpoint| AttributePath {
                        endpoint: Some(*endpoint),
                        cluster: None,
                        attribute: None,
                    })
                    .collect();
                self.reads.push(PendingRead {
                    node: read.node,
                    epoch: read.epoch,
                    call: engine.read(read.node, paths),
                });
            }
        }
        started
    }

    /// Takes in the reads that ended. `true` when one did.
    fn poll_reads(&mut self, cx: &mut Context<'_>) -> bool {
        let now = self.timer.now();
        let mut ended = false;
        let model = &mut self.model;
        self.reads.retain_mut(|read| {
            let Poll::Ready(result) = read.call.as_mut().poll(cx) else {
                return true;
            };
            ended = true;
            let node = read.node;
            match result {
                Ok(reports) => model.read_result(now, node, read.epoch, reports),
                // The subscription reports the endpoint's values when they change, and the
                // next priming brings them all.
                Err(error) => log::warn!("node {node}: reading new endpoints failed: {error}"),
            }
            false
        });
        ended
    }

    /// Starts the label changes the model asked for. `true` when one was started.
    fn start_labels(&mut self) -> bool {
        let wanted = self.model.take_labels();
        let engine = self.engine;
        let mut started = false;
        for node in wanted {
            if self.label_refused.contains(&node)
                || self.labels.iter().any(|label| label.node == node)
            {
                continue;
            }
            let Some(label) = self.model.fabric_label() else {
                continue;
            };
            self.labels.push(PendingLabel {
                node,
                call: engine.update_fabric_label(node, String::from(label)),
            });
            started = true;
        }
        started
    }

    /// Takes in the label changes that ended. `true` when one did.
    fn poll_labels(&mut self, cx: &mut Context<'_>) -> bool {
        let mut ended = false;
        let refused_by = &mut self.label_refused;
        let warned = &mut self.label_warned;
        self.labels.retain_mut(|pending| {
            let Poll::Ready(result) = pending.call.as_mut().poll(cx) else {
                return true;
            };
            ended = true;
            let node = pending.node;
            match result {
                Ok(()) => {
                    warned.remove(&node);
                }
                Err(error) if refused(&error) => {
                    refused_by.insert(node);
                    log::warn!(
                        "node {node}: the device refused the controller's fabric label, it is \
                         not asked again: {error}"
                    );
                }
                // The controller stopped or is without its fabric: nothing to tell about
                // the node.
                Err(EngineError::NotRunning | EngineError::FabricMissing) => {}
                Err(error) => {
                    if warned.insert(node) {
                        log::warn!(
                            "node {node}: the controller's fabric label was not set, it is tried \
                             again with the next subscription: {error}"
                        );
                    } else {
                        log::debug!("node {node}: the fabric label was not set: {error}");
                    }
                }
            }
            false
        });
        ended
    }

    /// Takes in one event of the subscription manager. `true` when there was one, or its
    /// stream ended.
    fn poll_manager(&mut self, cx: &mut Context<'_>) -> bool {
        let Poll::Ready(result) = self.manager.poll_next(cx) else {
            return false;
        };
        let now = self.timer.now();
        match result {
            Ok(ManagerEvent::Subscription { handle, event }) => {
                if let Some(node) = self.handles.get(&handle) {
                    self.model.subscription_event(now, *node, event);
                }
            }
            Ok(ManagerEvent::Engine(event)) => {
                match event {
                    ControllerEvent::Stopped(_) => self.stopped(now, cx),
                    ControllerEvent::FabricLost => self.model.fabric_lost(now),
                    _ => {}
                }
                self.model.push_event(RegistryEvent::Engine(event));
            }
            Err(error) => self.ended = Some(error),
        }
        true
    }

    /// The engine stopped: its subscriptions and requests ended with it. A removal in flight
    /// is ended here, so that its node is gone as it was asked, and what is unsaved is
    /// written now, because nothing more will change it.
    fn stopped(&mut self, now: Duration, cx: &mut Context<'_>) {
        self.handles.clear();
        self.subscribed.clear();
        self.end_removals(cx);
        self.reads.clear();
        self.labels.clear();
        self.sleep = None;
        self.model.engine_stopped(now);
        if let Err(error) = self.model.flush() {
            log::warn!("the registry could not write its state at the stop: {error}");
            self.model
                .push_event(RegistryEvent::StorageFailed { node: None, error });
        }
    }

    /// Writes the collected values that are due and sleeps until the next are. `true` when
    /// some were due or the sleep ended.
    fn poll_save(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(deadline) = self.model.next_save() else {
            self.sleep = None;
            return false;
        };
        let now = self.timer.now();
        if deadline <= now {
            self.sleep = None;
            self.model.save_due(now);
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
