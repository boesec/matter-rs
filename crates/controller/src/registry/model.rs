//! The registry's state and its rules, without a clock and without an engine: what a node
//! is known to have, what a subscription event changes, what is written when.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributeReport, ClusterId, ConcreteAttributePath, EndpointId,
    EventOutcome, EventReport, NodeId, Storage, StorageError, Value,
};

use super::exposure::{self, Exposure, ExposureChange};
use super::fabric_label;
use super::record::{
    self, ClusterKey, INDEX_KEY, RecordError, RecordKind, StoredCluster, StoredValues,
};
use super::structure::{self, NodeStructure, StructureDiff, is_structural};
use super::{
    AttributeView, FabricRemoval, Freshness, NodeState, Problem, RecordProblem, RegistryEvent,
    VALUE_SAVE_INTERVAL,
};
use crate::error::Error;
use crate::subscription::SubscriptionEvent;

/// Where a node's subscription stands, as far as the values are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No subscription: every value is last known.
    Idle,
    /// The primed reports of a new subscription arrive. Values not reported yet are still
    /// the old ones; nothing is dropped before the device confirmed the subscription.
    Priming,
    /// The subscription is established: the values are the device's.
    Live,
}

#[derive(Debug, Clone, PartialEq)]
struct Stored {
    value: Value,
    /// Whether the value was reported since the current priming began.
    primed: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
struct ClusterData {
    data_version: Option<u32>,
    attributes: BTreeMap<AttributeId, Stored>,
}

#[derive(Debug)]
pub(crate) struct Entry {
    label: Option<String>,
    state: NodeState,
    phase: Phase,
    /// Counts the establishments, so that the answer to a read that was asked under an
    /// earlier subscription is not taken for current.
    epoch: u64,
    clusters: BTreeMap<ClusterKey, ClusterData>,
    structure: NodeStructure,
    watermark: Option<u64>,
    /// Whether an attribute appeared or disappeared, or a structural one changed, since the
    /// structure was last computed.
    shape_changed: bool,
    /// Whether a structural attribute changed since the structure record was written.
    structure_unsaved: bool,
    /// When the first change since the values record was written happened.
    values_unsaved_since: Option<Duration>,
    /// The establishment whose fabric label was asked to be changed, so that one
    /// subscription asks once at most.
    label_asked: Option<u64>,
    /// How the node is shown to the outside.
    exposure: Exposure,
    /// Whether the exposure differs from its record: a default that could not be written
    /// yet. A record that could not be read is not replaced by a default and does not count.
    exposure_unsaved: bool,
}

impl Entry {
    fn new(label: Option<String>) -> Self {
        Self {
            exposure: Exposure::with_topic(String::new()),
            exposure_unsaved: false,
            label,
            state: NodeState::Subscribing,
            phase: Phase::Idle,
            epoch: 0,
            label_asked: None,
            clusters: BTreeMap::new(),
            structure: NodeStructure::default(),
            watermark: None,
            shape_changed: false,
            structure_unsaved: false,
            values_unsaved_since: None,
        }
    }

    pub(crate) fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub(crate) const fn state(&self) -> NodeState {
        self.state
    }

    pub(crate) const fn exposure(&self) -> &Exposure {
        &self.exposure
    }

    pub(crate) const fn structure(&self) -> &NodeStructure {
        &self.structure
    }

    pub(crate) const fn watermark(&self) -> Option<u64> {
        self.watermark
    }

    pub(crate) const fn freshness(&self) -> Freshness {
        match self.phase {
            Phase::Live => Freshness::Current,
            Phase::Idle | Phase::Priming => Freshness::LastKnown,
        }
    }

    pub(crate) fn attribute(&self, path: &ConcreteAttributePath) -> Option<AttributeView<'_>> {
        let cluster = self.clusters.get(&(path.endpoint, path.cluster))?;
        let stored = cluster.attributes.get(&path.attribute)?;
        Some(AttributeView {
            path: *path,
            value: &stored.value,
            data_version: cluster.data_version,
            freshness: self.freshness(),
        })
    }

    pub(crate) fn attributes(&self) -> impl Iterator<Item = AttributeView<'_>> {
        let freshness = self.freshness();
        self.clusters
            .iter()
            .flat_map(move |((endpoint, cluster), content)| {
                content
                    .attributes
                    .iter()
                    .map(move |(attribute, stored)| AttributeView {
                        path: ConcreteAttributePath::new(*endpoint, *cluster, *attribute),
                        value: &stored.value,
                        data_version: content.data_version,
                        freshness,
                    })
            })
    }

    pub(crate) fn attribute_count(&self) -> usize {
        self.clusters
            .values()
            .map(|cluster| cluster.attributes.len())
            .sum()
    }

    /// Whether the node reports another label than `wanted` for the controller's fabric.
    fn label_differs(&self, wanted: &str) -> bool {
        let of =
            |path: ConcreteAttributePath| self.value(path.endpoint, path.cluster, path.attribute);
        of(fabric_label::FABRICS)
            .zip(of(fabric_label::CURRENT_FABRIC_INDEX))
            .and_then(|(fabrics, current)| fabric_label::own_label(fabrics, current))
            .is_some_and(|label| label != wanted)
    }

    fn value(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<&Value> {
        self.clusters
            .get(&(endpoint, cluster))?
            .attributes
            .get(&attribute)
            .map(|stored| &stored.value)
    }

    fn derive(&self) -> NodeStructure {
        let clusters: BTreeMap<ClusterKey, Vec<AttributeId>> = self
            .clusters
            .iter()
            .filter(|(_, content)| !content.attributes.is_empty())
            .map(|(key, content)| (*key, content.attributes.keys().copied().collect()))
            .collect();
        structure::derive(|e, c, a| self.value(e, c, a), &clusters)
    }

    fn touch_values(&mut self, now: Duration) {
        self.values_unsaved_since.get_or_insert(now);
    }

    /// Notes that the attribute at `path` appeared, changed or disappeared.
    fn touch(&mut self, path: &ConcreteAttributePath, now: Duration, shape: bool) {
        if is_structural(path) {
            self.structure_unsaved = true;
            self.shape_changed = true;
        } else {
            self.touch_values(now);
            self.shape_changed |= shape;
        }
    }

    /// Takes in reported attributes and returns the paths whose value changed, appeared or
    /// disappeared. A status in place of a value means there is none: what was known for
    /// the path is dropped, never kept as if it still held.
    fn apply(
        &mut self,
        node: NodeId,
        reports: Vec<AttributeReport>,
        now: Duration,
    ) -> Vec<ConcreteAttributePath> {
        let mut changed = Vec::new();
        for AttributeReport { path, outcome } in reports {
            let key = (path.endpoint, path.cluster);
            match outcome {
                AttributeOutcome::Value {
                    value,
                    data_version,
                } => {
                    let cluster = self.clusters.entry(key).or_default();
                    let version_changed = cluster.data_version != Some(data_version);
                    cluster.data_version = Some(data_version);
                    let (differs, appeared) = match cluster.attributes.get_mut(&path.attribute) {
                        Some(stored) => {
                            stored.primed = true;
                            let differs = stored.value != value;
                            if differs {
                                stored.value = value;
                            }
                            (differs, false)
                        }
                        None => {
                            cluster.attributes.insert(
                                path.attribute,
                                Stored {
                                    value,
                                    primed: true,
                                },
                            );
                            (true, true)
                        }
                    };
                    if version_changed {
                        self.touch_values(now);
                    }
                    if differs {
                        self.touch(&path, now, appeared);
                        changed.push(path);
                    }
                }
                AttributeOutcome::Status(status) => {
                    log::debug!(
                        "node {node}: endpoint {} cluster {} attribute {} has no value: {status}",
                        path.endpoint,
                        path.cluster,
                        path.attribute
                    );
                    if self.drop_attribute(&path) {
                        self.touch(&path, now, true);
                        changed.push(path);
                    }
                }
            }
        }
        changed
    }

    /// Drops the value at `path`; `false` when there was none.
    fn drop_attribute(&mut self, path: &ConcreteAttributePath) -> bool {
        let key = (path.endpoint, path.cluster);
        let Some(cluster) = self.clusters.get_mut(&key) else {
            return false;
        };
        let dropped = cluster.attributes.remove(&path.attribute).is_some();
        if cluster.attributes.is_empty() {
            self.clusters.remove(&key);
        }
        dropped
    }

    fn begin_priming(&mut self) {
        self.phase = Phase::Priming;
        for cluster in self.clusters.values_mut() {
            for stored in cluster.attributes.values_mut() {
                stored.primed = false;
            }
        }
    }

    /// Drops every value the finished priming did not report: the device does not have it
    /// any more.
    fn sweep(&mut self, now: Duration) {
        let mut structural = false;
        let mut plain = false;
        self.clusters.retain(|(endpoint, cluster), content| {
            content.attributes.retain(|attribute, stored| {
                if !stored.primed {
                    let path = ConcreteAttributePath::new(*endpoint, *cluster, *attribute);
                    if is_structural(&path) {
                        structural = true;
                    } else {
                        plain = true;
                    }
                }
                stored.primed
            });
            !content.attributes.is_empty()
        });
        if structural {
            self.structure_unsaved = true;
        }
        if plain {
            self.touch_values(now);
        }
        self.shape_changed |= structural || plain;
    }

    /// Drops the values of what `new` no longer has compared with `old`: removed endpoints,
    /// removed clusters, attributes a cluster no longer lists. Returns whether a value went.
    ///
    /// Only what a list named before and names no longer is dropped. A value of something
    /// no list has named yet stays: a device may report the attributes of a new endpoint
    /// before the list that names the endpoint.
    fn prune(&mut self, old: &NodeStructure, new: &NodeStructure, now: Duration) -> bool {
        let before = self.attribute_count();
        let mut structural = false;
        self.clusters.retain(|(endpoint, cluster), content| {
            let Some(was) = old.endpoints.get(endpoint) else {
                return true;
            };
            let Some(is) = new.endpoints.get(endpoint) else {
                structural = true;
                return false;
            };
            let Some(was_cluster) = was.clusters.get(cluster) else {
                return true;
            };
            let Some(is_cluster) = is.clusters.get(cluster) else {
                structural = true;
                return false;
            };
            content.attributes.retain(|attribute, _| {
                let listed = is_cluster.attributes.contains(attribute);
                let gone = !listed && was_cluster.attributes.contains(attribute);
                if gone {
                    let path = ConcreteAttributePath::new(*endpoint, *cluster, *attribute);
                    structural |= is_structural(&path);
                }
                !gone
            });
            !content.attributes.is_empty()
        });
        let pruned = self.attribute_count() != before;
        if pruned {
            self.touch_values(now);
            self.structure_unsaved |= structural;
        }
        pruned
    }

    /// Drops the values the structure does not cover. For a node that was just loaded: its
    /// values record may be older than its structure record.
    fn prune_uncovered(&mut self) -> bool {
        let before = self.attribute_count();
        let structure = &self.structure;
        self.clusters.retain(|(endpoint, cluster), content| {
            let covering = structure
                .endpoints
                .get(endpoint)
                .and_then(|endpoint| endpoint.clusters.get(cluster));
            content.attributes.retain(|attribute, _| {
                let path = ConcreteAttributePath::new(*endpoint, *cluster, *attribute);
                is_structural(&path)
                    || covering.is_some_and(|cluster| cluster.attributes.contains(attribute))
            });
            !content.attributes.is_empty()
        });
        self.attribute_count() != before
    }

    fn structure_record(&self) -> Vec<u8> {
        record::encode_structure(self.attributes().filter_map(|view| {
            is_structural(&view.path).then_some((
                view.path.endpoint,
                view.path.cluster,
                view.path.attribute,
                view.value,
            ))
        }))
    }

    fn values_record(&self) -> Vec<u8> {
        let clusters = self
            .clusters
            .iter()
            .map(|((endpoint, cluster), content)| {
                let attributes = content
                    .attributes
                    .iter()
                    .filter(|(attribute, _)| {
                        !is_structural(&ConcreteAttributePath::new(
                            *endpoint,
                            *cluster,
                            **attribute,
                        ))
                    })
                    .map(|(attribute, stored)| (*attribute, stored.value.clone()))
                    .collect();
                (
                    (*endpoint, *cluster),
                    StoredCluster {
                        data_version: content.data_version,
                        attributes,
                    },
                )
            })
            .collect();
        record::encode_values(&StoredValues {
            watermark: self.watermark,
            clusters,
        })
    }
}

/// A read the model asks its driver for: the attributes of endpoints that appeared while
/// the subscription was live and that the device did not report by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WantedRead {
    pub(crate) node: NodeId,
    /// The establishment the read belongs to; see [`Model::read_result`].
    pub(crate) epoch: u64,
    pub(crate) endpoints: Vec<EndpointId>,
}

/// The registry without input or output of its own, except for the storage.
pub(crate) struct Model {
    storage: Arc<dyn Storage>,
    nodes: BTreeMap<NodeId, Entry>,
    events: VecDeque<RegistryEvent>,
    reads: Vec<WantedRead>,
    /// The label the controller's fabric is to have on the nodes; `None` leaves it alone.
    fabric_label: Option<String>,
    /// The nodes whose label is to be set.
    labels: Vec<NodeId>,
}

impl core::fmt::Debug for Model {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Model")
            .field("nodes", &self.nodes.len())
            .finish_non_exhaustive()
    }
}

fn problem(problems: &mut Vec<RecordProblem>, node: NodeId, record: RecordKind, problem: Problem) {
    log::warn!(
        "the stored {} of node {node} cannot be read ({problem}); it is replaced when the node reports",
        record.name()
    );
    problems.push(RecordProblem {
        node,
        record,
        problem,
    });
}

/// Loads one record of a node and reads it with `decode`; a record that is missing is
/// `None`, one that cannot be loaded or read is a problem and `None`.
fn load_record<T>(
    storage: &dyn Storage,
    problems: &mut Vec<RecordProblem>,
    node: NodeId,
    kind: RecordKind,
    decode: impl FnOnce(&[u8]) -> Result<T, RecordError>,
) -> Option<T> {
    match storage.load(&kind.key(node)) {
        Ok(None) => None,
        Ok(Some(bytes)) => match decode(&bytes) {
            Ok(content) => Some(content),
            Err(error) => {
                problem(problems, node, kind, Problem::Record(error));
                None
            }
        },
        Err(error) => {
            problem(problems, node, kind, Problem::Storage(error));
            None
        }
    }
}

impl Model {
    /// Reads the registry from `storage`. Without an index the registry is empty.
    ///
    /// A record of a node that cannot be read costs that node what the record held and
    /// nothing else; it is listed in the problems and stays in the storage until the node's
    /// next write replaces it. An index that cannot be read is an error: without it the
    /// registry does not know its nodes, and writing a new one would orphan them.
    pub(crate) fn load(
        storage: Arc<dyn Storage>,
        now: Duration,
    ) -> Result<(Self, Vec<RecordProblem>), Error> {
        let ids = match storage.load(INDEX_KEY)? {
            None => Vec::new(),
            Some(bytes) => {
                record::decode_index(&bytes).map_err(|_| Error::CorruptRecord { key: INDEX_KEY })?
            }
        };
        let mut problems = Vec::new();
        let mut nodes = BTreeMap::new();
        // The nodes whose exposure is to be derived, each with whether the default is to be
        // written: not when a record is there that could not be read.
        let mut underived = Vec::new();
        for node in ids {
            let mut entry = Entry::new(load_record(
                &*storage,
                &mut problems,
                node,
                RecordKind::Label,
                record::decode_label,
            ));
            let structural = load_record(
                &*storage,
                &mut problems,
                node,
                RecordKind::Structure,
                record::decode_structure,
            );
            for (endpoint, cluster, attribute, value) in structural.unwrap_or_default() {
                // A structure record holds structural attributes only; anything else in it
                // was not written by this registry and is left out.
                if is_structural(&ConcreteAttributePath::new(endpoint, cluster, attribute)) {
                    entry
                        .clusters
                        .entry((endpoint, cluster))
                        .or_default()
                        .attributes
                        .insert(
                            attribute,
                            Stored {
                                value,
                                primed: false,
                            },
                        );
                }
            }
            let values = load_record(
                &*storage,
                &mut problems,
                node,
                RecordKind::Values,
                record::decode_values,
            );
            if let Some(values) = values {
                entry.watermark = values.watermark;
                for ((endpoint, cluster), content) in values.clusters {
                    let known = entry.clusters.entry((endpoint, cluster)).or_default();
                    known.data_version = content.data_version;
                    for (attribute, value) in content.attributes {
                        let path = ConcreteAttributePath::new(endpoint, cluster, attribute);
                        if !is_structural(&path) {
                            known.attributes.insert(
                                attribute,
                                Stored {
                                    value,
                                    primed: false,
                                },
                            );
                        }
                    }
                }
                entry
                    .clusters
                    .retain(|_, content| !content.attributes.is_empty());
            }
            let known = problems.len();
            match load_record(
                &*storage,
                &mut problems,
                node,
                RecordKind::Exposure,
                record::decode_exposure,
            ) {
                Some(exposure) => entry.exposure = exposure,
                None => underived.push((node, problems.len() == known)),
            }
            entry.structure = entry.derive();
            if entry.prune_uncovered() {
                // The values record is older than the structure record: it still held values
                // of what the structure no longer has.
                entry.touch_values(now);
            }
            log::info!(
                "node {node} loaded: {} endpoints, {} attributes",
                entry.structure.endpoints.len(),
                entry.attribute_count()
            );
            nodes.insert(node, entry);
        }
        let mut model = Self {
            storage,
            nodes,
            events: VecDeque::new(),
            reads: Vec::new(),
            fabric_label: None,
            labels: Vec::new(),
        };
        // Two stored nodes with one topic: the later one gets a derived name.
        let mut seen: Vec<&str> = Vec::new();
        let mut doubles = Vec::new();
        for (node, entry) in &model.nodes {
            if underived.iter().any(|(other, _)| other == node) {
                continue;
            }
            if seen.contains(&entry.exposure.topic.as_str()) {
                doubles.push(*node);
            } else {
                seen.push(&entry.exposure.topic);
            }
        }
        for node in doubles {
            log::warn!("node {node} has the topic name of another node and gets a new one");
            if let Some(entry) = model.nodes.get_mut(&node) {
                entry.exposure.topic = String::new();
            }
            underived.push((node, true));
        }
        // Nodes without a record, from before these settings existed: the defaults, the
        // topic from the label they have now, written at once.
        for (node, store) in underived {
            let Some(entry) = model.nodes.get(&node) else {
                continue;
            };
            let topic = exposure::derive_topic(node, entry.label(), |topic| {
                model.topic_owner(topic).is_some()
            });
            let Some(entry) = model.nodes.get_mut(&node) else {
                continue;
            };
            entry.exposure.topic = topic;
            entry.exposure_unsaved = store;
            if store {
                model.save_exposure(node);
            }
        }
        Ok((model, problems))
    }

    /// The node that has this topic name.
    fn topic_owner(&self, topic: &str) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|(_, entry)| entry.exposure.topic == topic)
            .map(|(node, _)| *node)
    }

    /// Writes the exposure record of a node whose record is behind.
    fn save_exposure(&mut self, node: NodeId) {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        if !entry.exposure_unsaved {
            return;
        }
        match self.storage.store(
            &RecordKind::Exposure.key(node),
            &record::encode_exposure(&entry.exposure),
        ) {
            Ok(()) => entry.exposure_unsaved = false,
            Err(error) => self.storage_failed(Some(node), error),
        }
    }

    /// Checks a change of the exposure of `node`, or with `None` the settings of a node
    /// that is still to be added: the topic it names is a topic name and no other node has
    /// it.
    pub(crate) fn check_exposure(
        &self,
        node: Option<NodeId>,
        change: &ExposureChange,
    ) -> Result<(), Error> {
        let Some(topic) = &change.topic else {
            return Ok(());
        };
        exposure::check_topic(topic).map_err(Error::InvalidTopic)?;
        match self.topic_owner(topic) {
            Some(owner) if Some(owner) != node => Err(Error::TopicTaken { node: owner }),
            _ => Ok(()),
        }
    }

    /// Changes the exposure of a node; written at once. Returns the settings before.
    pub(crate) fn set_exposure(
        &mut self,
        node: NodeId,
        change: &ExposureChange,
    ) -> Result<Exposure, Error> {
        let Some(entry) = self.nodes.get(&node) else {
            return Err(Error::UnknownNode(node));
        };
        self.check_exposure(Some(node), change)?;
        let exposure = entry.exposure.changed(change);
        self.storage.store(
            &RecordKind::Exposure.key(node),
            &record::encode_exposure(&exposure),
        )?;
        let Some(entry) = self.nodes.get_mut(&node) else {
            return Err(Error::UnknownNode(node));
        };
        entry.exposure_unsaved = false;
        Ok(core::mem::replace(&mut entry.exposure, exposure))
    }

    pub(crate) fn nodes(&self) -> impl Iterator<Item = (NodeId, &Entry)> {
        self.nodes.iter().map(|(node, entry)| (*node, entry))
    }

    pub(crate) fn node(&self, node: NodeId) -> Option<&Entry> {
        self.nodes.get(&node)
    }

    fn store_index(&self) -> Result<(), StorageError> {
        self.storage
            .store(INDEX_KEY, &record::encode_index(self.nodes.keys().copied()))
    }

    fn store_label(&self, node: NodeId, label: Option<&str>) -> Result<(), StorageError> {
        let key = RecordKind::Label.key(node);
        match label {
            Some(label) => self.storage.store(&key, &record::encode_label(label)),
            None => self.storage.remove(&key),
        }
    }

    /// Adds a node with the default exposure.
    pub(crate) fn add(&mut self, node: NodeId, label: Option<String>) -> Result<(), Error> {
        self.add_exposed(node, label, &ExposureChange::default())
    }

    /// Adds a node. The index, the label and the exposure are written before the node counts
    /// as known. A topic `exposure` names is taken as it is when it is a topic name no other
    /// node has; otherwise, and without one, the topic is derived from the label.
    pub(crate) fn add_exposed(
        &mut self,
        node: NodeId,
        label: Option<String>,
        exposure: &ExposureChange,
    ) -> Result<(), Error> {
        if !node.is_operational() {
            return Err(Error::InvalidNodeId(node));
        }
        if self.nodes.contains_key(&node) {
            return Err(Error::NodeAlreadyKnown(node));
        }
        // Records a removal could not delete must not come back as this node's.
        for kind in [RecordKind::Structure, RecordKind::Values] {
            self.storage.remove(&kind.key(node))?;
        }
        let topic = match &exposure.topic {
            Some(topic) if self.check_exposure(None, exposure).is_ok() => topic.clone(),
            _ => exposure::derive_topic(node, label.as_deref(), |topic| {
                self.topic_owner(topic).is_some()
            }),
        };
        let exposure = Exposure::with_topic(topic).changed(&ExposureChange {
            topic: None,
            ..exposure.clone()
        });
        self.storage.store(
            &RecordKind::Exposure.key(node),
            &record::encode_exposure(&exposure),
        )?;
        self.store_label(node, label.as_deref())?;
        let mut entry = Entry::new(label);
        entry.exposure = exposure;
        self.nodes.insert(node, entry);
        if let Err(error) = self.store_index() {
            self.nodes.remove(&node);
            return Err(error.into());
        }
        log::info!("node {node} added to the registry");
        Ok(())
    }

    /// Sets or clears the label of a node; written at once.
    pub(crate) fn set_label(&mut self, node: NodeId, label: Option<String>) -> Result<(), Error> {
        if !self.nodes.contains_key(&node) {
            return Err(Error::UnknownNode(node));
        }
        self.store_label(node, label.as_deref())?;
        if let Some(entry) = self.nodes.get_mut(&node) {
            entry.label = label;
        }
        Ok(())
    }

    fn set_state(&mut self, node: NodeId, state: NodeState) {
        if let Some(entry) = self.nodes.get_mut(&node)
            && entry.state != state
        {
            entry.state = state;
            log::info!("node {node} is {state}");
            self.events
                .push_back(RegistryEvent::StateChanged { node, state });
        }
    }

    /// Sets the state of a node that has no subscription: it waits for one, or the engine
    /// has none left for it.
    pub(crate) fn set_unsubscribed(&mut self, node: NodeId, state: NodeState) {
        if let Some(entry) = self.nodes.get_mut(&node) {
            entry.phase = Phase::Idle;
        }
        self.set_state(node, state);
    }

    /// Computes the structure again when something it depends on changed, drops the values
    /// of what is gone, tells the consumer and writes the structure record. Returns the
    /// endpoints that are new and have reported nothing about themselves.
    fn reconcile(&mut self, node: NodeId, now: Duration) -> Vec<EndpointId> {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return Vec::new();
        };
        let mut unread = Vec::new();
        if core::mem::take(&mut entry.shape_changed) {
            let old = core::mem::take(&mut entry.structure);
            let mut new = entry.derive();
            if entry.prune(&old, &new, now) {
                new = entry.derive();
            }
            let diff = StructureDiff::between(&old, &new);
            entry.structure = new;
            if !diff.is_empty() {
                log::info!(
                    "node {node}: structure changed, endpoints added {:?}, removed {:?}, changed {:?}",
                    raw(&diff.added),
                    raw(&diff.removed),
                    raw(&diff.changed)
                );
                unread = diff
                    .added
                    .iter()
                    .copied()
                    .filter(|endpoint| {
                        entry
                            .value(*endpoint, structure::DESCRIPTOR, structure::SERVER_LIST)
                            .is_none()
                    })
                    .collect();
                self.events.push_back(RegistryEvent::StructureChanged {
                    node,
                    added: diff.added,
                    removed: diff.removed,
                    changed: diff.changed,
                });
            }
        }
        self.save_structure(node);
        unread
    }

    /// Writes the structure record of a node whose structural attributes changed.
    fn save_structure(&mut self, node: NodeId) {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        if !entry.structure_unsaved {
            return;
        }
        match self
            .storage
            .store(&RecordKind::Structure.key(node), &entry.structure_record())
        {
            Ok(()) => entry.structure_unsaved = false,
            Err(error) => self.storage_failed(Some(node), error),
        }
    }

    fn storage_failed(&mut self, node: Option<NodeId>, error: StorageError) {
        log::warn!("the registry could not write its state: {error}");
        self.events
            .push_back(RegistryEvent::StorageFailed { node, error });
    }

    /// Takes in what happened to the subscription of `node`.
    pub(crate) fn subscription_event(
        &mut self,
        now: Duration,
        node: NodeId,
        event: SubscriptionEvent,
    ) {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        if entry.state == NodeState::Removing {
            return;
        }
        match event {
            SubscriptionEvent::Report { attributes, events } => {
                if entry.phase == Phase::Idle {
                    entry.begin_priming();
                }
                let live = entry.phase == Phase::Live;
                let epoch = entry.epoch;
                let changed = entry.apply(node, attributes, now);
                let fabrics_changed = changed.contains(&fabric_label::FABRICS);
                let before = entry.watermark;
                for report in &events {
                    if let EventOutcome::Event(record) = &report.outcome {
                        entry.watermark = Some(
                            entry
                                .watermark
                                .map_or(record.number, |seen| seen.max(record.number)),
                        );
                    }
                }
                if entry.watermark != before {
                    entry.touch_values(now);
                }
                if live {
                    let endpoints = self.reconcile(node, now);
                    if !endpoints.is_empty() {
                        self.reads.push(WantedRead {
                            node,
                            epoch,
                            endpoints,
                        });
                    }
                }
                self.report(node, changed, events);
                if fabrics_changed {
                    self.check_label(node);
                }
            }
            SubscriptionEvent::Established { .. } => {
                if entry.phase == Phase::Idle {
                    // A device that primed nothing has nothing.
                    entry.begin_priming();
                }
                entry.sweep(now);
                entry.phase = Phase::Live;
                entry.epoch += 1;
                self.reconcile(node, now);
                self.set_state(node, NodeState::Subscribed);
                self.check_label(node);
            }
            SubscriptionEvent::Lost { .. } => self.unsubscribed(node, now, NodeState::Subscribing),
            SubscriptionEvent::AttemptFailed { error, .. } => {
                let state = if matches!(error, matter_rs_engine::Error::CapacityExceeded { .. }) {
                    NodeState::OverCapacity
                } else {
                    NodeState::Unreachable
                };
                log::debug!("node {node}: subscribing failed: {error}");
                self.unsubscribed(node, now, state);
            }
            _ => {}
        }
    }

    /// Sets the label the controller's fabric is to have; an empty one leaves the nodes'
    /// labels alone.
    pub(crate) fn set_fabric_label(&mut self, label: String) {
        self.fabric_label = Some(label).filter(|label| !label.is_empty());
    }

    /// The label the controller's fabric is to have.
    pub(crate) fn fabric_label(&self) -> Option<&str> {
        self.fabric_label.as_deref()
    }

    /// Notes that the label of `node` is to be set when its subscription stands and it
    /// reports another one. Once per subscription.
    fn check_label(&mut self, node: NodeId) {
        let Some(wanted) = self.fabric_label.as_deref() else {
            return;
        };
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        if entry.phase != Phase::Live
            || entry.label_asked == Some(entry.epoch)
            || !entry.label_differs(wanted)
        {
            return;
        }
        entry.label_asked = Some(entry.epoch);
        self.labels.push(node);
    }

    pub(crate) fn take_labels(&mut self) -> Vec<NodeId> {
        core::mem::take(&mut self.labels)
    }

    /// The subscription of `node` is gone. A priming it interrupted keeps what it brought
    /// and drops nothing.
    fn unsubscribed(&mut self, node: NodeId, now: Duration, state: NodeState) {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        let interrupted = entry.phase == Phase::Priming;
        entry.phase = Phase::Idle;
        if interrupted {
            self.reconcile(node, now);
        }
        self.set_state(node, state);
    }

    fn report(
        &mut self,
        node: NodeId,
        changed: Vec<ConcreteAttributePath>,
        events: Vec<EventReport>,
    ) {
        if !changed.is_empty() {
            self.events.push_back(RegistryEvent::ValuesChanged {
                node,
                paths: changed,
            });
        }
        if !events.is_empty() {
            self.events
                .push_back(RegistryEvent::Events { node, events });
        }
    }

    /// Takes in the answer to a [`WantedRead`]. It counts only while the subscription it was
    /// asked under is still the live one: otherwise a new priming brings the values.
    pub(crate) fn read_result(
        &mut self,
        now: Duration,
        node: NodeId,
        epoch: u64,
        reports: Vec<AttributeReport>,
    ) {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return;
        };
        if entry.phase != Phase::Live || entry.epoch != epoch {
            return;
        }
        let changed = entry.apply(node, reports, now);
        // What the read brought is all there is: no further read follows from it.
        self.reconcile(node, now);
        self.report(node, changed, Vec::new());
    }

    /// The engine stopped: nothing is subscribed any more and every value is last known.
    pub(crate) fn engine_stopped(&mut self, now: Duration) {
        let nodes: Vec<NodeId> = self.nodes.keys().copied().collect();
        for node in nodes {
            if let Some(entry) = self.nodes.get_mut(&node) {
                let interrupted = entry.phase == Phase::Priming;
                entry.phase = Phase::Idle;
                entry.state = NodeState::Stopped;
                if interrupted {
                    self.reconcile(node, now);
                }
            }
        }
        self.reads.clear();
    }

    /// The controller's fabric is gone from its node: no device knows the controller until
    /// it is back, so no node is subscribed and none answers. Each one is subscribed again
    /// by the events of its subscription.
    pub(crate) fn fabric_lost(&mut self, now: Duration) {
        let nodes: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, entry)| {
                matches!(entry.state, NodeState::Subscribed | NodeState::Subscribing)
            })
            .map(|(node, _)| *node)
            .collect();
        for node in nodes {
            self.unsubscribed(node, now, NodeState::Unreachable);
        }
    }

    /// Marks a node as being removed: its subscription events no longer count.
    pub(crate) fn begin_removal(&mut self, node: NodeId) -> Result<(), Error> {
        match self.nodes.get_mut(&node) {
            None => Err(Error::UnknownNode(node)),
            Some(entry) if entry.state == NodeState::Removing => Err(Error::UnknownNode(node)),
            Some(entry) => {
                entry.phase = Phase::Idle;
                self.reads.retain(|read| read.node != node);
                self.set_state(node, NodeState::Removing);
                Ok(())
            }
        }
    }

    /// Ends the removal of a node: its records go first, the index last. When a record could
    /// not be deleted the index keeps the node, so that it is known again after the next
    /// start and can be removed again; nothing of a removed node is left behind unnoticed.
    pub(crate) fn finish_removal(&mut self, node: NodeId, fabric: FabricRemoval) {
        if self.nodes.remove(&node).is_none() {
            return;
        }
        let mut failed = None;
        for kind in RecordKind::ALL {
            if let Err(error) = self.storage.remove(&kind.key(node)) {
                failed = Some(error);
            }
        }
        if failed.is_none()
            && let Err(error) = self.store_index()
        {
            failed = Some(error);
        }
        if let Some(error) = failed {
            self.storage_failed(Some(node), error);
        }
        match &fabric {
            FabricRemoval::Removed => log::info!("node {node} removed; it dropped our fabric"),
            FabricRemoval::MayRemain { reason } => log::warn!(
                "node {node} removed; our fabric may remain on the device until it is reset: {reason}"
            ),
        }
        self.events
            .push_back(RegistryEvent::Removed { node, fabric });
    }

    /// When the next values record is due; `None` while nothing changed.
    pub(crate) fn next_save(&self) -> Option<Duration> {
        self.nodes
            .values()
            .filter_map(|entry| entry.values_unsaved_since)
            .min()
            .map(|since| since.saturating_add(VALUE_SAVE_INTERVAL))
    }

    fn save_values(&mut self, node: NodeId) -> Result<(), StorageError> {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return Ok(());
        };
        self.storage
            .store(&RecordKind::Values.key(node), &entry.values_record())?;
        entry.values_unsaved_since = None;
        Ok(())
    }

    /// Writes the values of every node whose first unsaved change is
    /// [`VALUE_SAVE_INTERVAL`] old. A write that fails is tried again an interval later.
    pub(crate) fn save_due(&mut self, now: Duration) {
        let due: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, entry)| {
                entry
                    .values_unsaved_since
                    .is_some_and(|since| since.saturating_add(VALUE_SAVE_INTERVAL) <= now)
            })
            .map(|(node, _)| *node)
            .collect();
        for node in due {
            if let Err(error) = self.save_values(node) {
                if let Some(entry) = self.nodes.get_mut(&node) {
                    entry.values_unsaved_since = Some(now);
                }
                self.storage_failed(Some(node), error);
            }
        }
    }

    /// Writes everything that is unsaved, for a clean stop. Every node is tried; the first
    /// failure is returned.
    pub(crate) fn flush(&mut self) -> Result<(), StorageError> {
        let mut first = Ok(());
        let nodes: Vec<NodeId> = self.nodes.keys().copied().collect();
        for node in nodes {
            let Some(entry) = self.nodes.get_mut(&node) else {
                continue;
            };
            if entry.structure_unsaved {
                match self
                    .storage
                    .store(&RecordKind::Structure.key(node), &entry.structure_record())
                {
                    Ok(()) => entry.structure_unsaved = false,
                    Err(error) => first = first.and(Err(error)),
                }
            }
            if entry.exposure_unsaved {
                match self.storage.store(
                    &RecordKind::Exposure.key(node),
                    &record::encode_exposure(&entry.exposure),
                ) {
                    Ok(()) => entry.exposure_unsaved = false,
                    Err(error) => first = first.and(Err(error)),
                }
            }
            if entry.values_unsaved_since.is_some()
                && let Err(error) = self.save_values(node)
            {
                first = first.and(Err(error));
            }
        }
        first
    }

    /// The next event for the consumer, if any.
    pub(crate) fn poll_event(&mut self) -> Option<RegistryEvent> {
        self.events.pop_front()
    }

    /// Hands a passed-through event to the consumer, in order with the model's own.
    pub(crate) fn push_event(&mut self, event: RegistryEvent) {
        self.events.push_back(event);
    }

    /// The reads the model wants since the last call.
    pub(crate) fn take_reads(&mut self) -> Vec<WantedRead> {
        core::mem::take(&mut self.reads)
    }
}

fn raw(endpoints: &[EndpointId]) -> Vec<u16> {
    endpoints.iter().map(|endpoint| endpoint.raw()).collect()
}

#[cfg(test)]
mod tests;
