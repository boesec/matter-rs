//! The endpoint table: the facade's endpoint descriptions as rs-matter node metadata, with the
//! values the product set and a data version per cluster.
//!
//! rs-matter borrows every endpoint's device types and cluster metadata for the node's
//! lifetime, so the table turns each description into `'static` metadata once and keeps it in a
//! cache keyed by shape. A shape is the full set of ids of a cluster or of an endpoint's cluster
//! list, so the leaked memory is bounded by the number of distinct shapes the product uses, not
//! by the number of endpoints added over time. Removing and re-adding an endpoint with the same
//! shape costs nothing new.
//!
//! The table holds the root endpoint (rs-matter's own system clusters), the aggregator and the
//! product's endpoints, each with a Descriptor cluster the engine serves itself. An endpoint
//! described with semantic tags gets rs-matter's Descriptor metadata with `TagList` and the
//! `TagList` feature; every other endpoint gets the plain one, so that `TagList` is never
//! advertised empty. An endpoint described with groups gets the Groups cluster as well, with
//! rs-matter's metadata of it (the access rules of its commands, their responses), the
//! `GroupNames` feature and `NameSupport` as a value of the table like any other; its commands
//! never reach the product, the handler hands them to rs-matter's group table.
//!
//! An endpoint id keeps its shape while it is present: a second `add` of a present id is a
//! duplicate whatever its description says. Once removed, the id may come back with any shape.
//! rs-matter's path expansion keeps positional cursors across its lock releases and recovers by
//! endpoint id, so an expansion that straddles a removal and a re-add may skip or repeat an
//! item of that endpoint but never fails; the re-added endpoint gets fresh random data versions
//! and the node's configuration version is bumped, so subscribers re-read it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};

use matter_rs_engine::{
    AttributeId, AttributeValue, ClusterDescription, ClusterId, EndpointDescription, EndpointId,
    Error, EventId, ROOT_ENDPOINT, Value, descriptor, groups,
};
use rs_matter::dm::clusters::decl;
use rs_matter::dm::clusters::desc::{CLUSTER_TAG_LIST, ClusterHandler as _, DescHandler};
use rs_matter::dm::devices::DEV_TYPE_AGGREGATOR;
use rs_matter::dm::{
    ACCEPTED_COMMAND_LIST, ATTRIBUTE_LIST, Access, Attribute, CLUSTER_REVISION, Cluster, Command,
    Dataver, DeviceType, DmError, DmErrorCode, Endpoint, Event, FEATURE_MAP,
    GENERATED_COMMAND_LIST, ImStatusErrorCode, Quality,
};

use crate::sorted::SortedMap;

/// The Descriptor cluster every endpoint carries; the engine serves it.
pub(crate) const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
/// `Descriptor::DeviceTypeList`.
const DEVICE_TYPE_LIST: AttributeId = AttributeId::new(0x0000);
/// `Descriptor::ServerList`.
const SERVER_LIST: AttributeId = AttributeId::new(0x0001);
/// `Descriptor::ClientList`.
const CLIENT_LIST: AttributeId = AttributeId::new(0x0002);
/// `Descriptor::PartsList`; the one attribute of an ancestor that an add or a removal changes.
pub(crate) const PARTS_LIST: AttributeId = AttributeId::new(0x0003);
/// `Descriptor::TagList`, served for endpoints described with semantic tags.
const TAG_LIST: AttributeId = descriptor::TAG_LIST;

/// Whether this build serves groups.
pub(crate) const GROUPS: bool = cfg!(feature = "groups");

/// The Groups cluster as the engine serves it, in the shape of a product's cluster, so that
/// its metadata, its data version and its one attribute are kept like those of the others.
fn groups_cluster() -> ClusterDescription {
    ClusterDescription {
        id: groups::CLUSTER,
        revision: groups::REVISION,
        feature_map: groups::FEATURE_GROUP_NAMES,
        attributes: vec![groups::NAME_SUPPORT],
        accepted_commands: groups::ACCEPTED_COMMANDS.to_vec(),
        generated_commands: groups::GENERATED_COMMANDS.to_vec(),
        events: vec![],
        manage_writes: vec![],
    }
}

/// What an add or a removal changed, for the interaction model's subscribers.
///
/// The added or removed endpoints changed as a whole: every attribute of every cluster is new
/// or gone. Their ancestors did not change shape; only their Descriptor `PartsList` lists one
/// endpoint more or less. Telling the interaction model that an ancestor changed as a whole
/// would bump every cluster's data version on it and make every subscriber re-read all of it,
/// which on the root endpoint is every system cluster; the reference SDK marks only `PartsList`
/// of each parent and of the root dirty, and so does this engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Changed {
    /// The endpoints that were added or removed, the removed subtree included.
    pub(crate) endpoints: Vec<EndpointId>,
    /// The endpoints whose Descriptor `PartsList` changed: the parents up to the aggregator,
    /// the aggregator and the root.
    pub(crate) parts_lists: Vec<EndpointId>,
}

/// The root endpoint with rs-matter's system clusters for an Ethernet (IP only) node.
const ROOT: Endpoint<'static> = rs_matter::root_endpoint!(eth);

/// The clusters of the root endpoint without `attributes` of Basic Information. rs-matter wants
/// them for ever, so they are built once for each set of attributes and kept: a process that
/// starts nodes again and again leaks no more than there are sets.
fn root_clusters_without(attributes: &[AttributeId]) -> &'static [Cluster<'static>] {
    static BUILT: Mutex<BTreeMap<Vec<AttributeId>, &'static [Cluster<'static>]>> =
        Mutex::new(BTreeMap::new());

    let mut left_out = attributes.to_vec();
    left_out.sort_unstable();
    left_out.dedup();
    if left_out.is_empty() {
        return ROOT.clusters;
    }
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(clusters) = built.get(&left_out) {
        return clusters;
    }
    let clusters: Vec<Cluster<'static>> = ROOT
        .clusters
        .iter()
        .cloned()
        .map(|cluster| {
            if cluster.id != decl::basic_information::FULL_CLUSTER.id {
                return cluster;
            }
            let kept: Vec<Attribute> = cluster
                .attributes
                .iter()
                .filter(|attribute| !left_out.contains(&AttributeId::new(attribute.id)))
                .cloned()
                .collect();
            Cluster {
                attributes: kept.leak(),
                ..cluster
            }
        })
        .collect();
    let clusters: &'static [Cluster<'static>] = clusters.leak();
    built.insert(left_out, clusters);
    clusters
}

/// The clusters of the root endpoint of a node on Wi-Fi, made from `ethernet`, those of the
/// same node on Ethernet: Network Commissioning is the one for a Wi-Fi interface, in the
/// same place, and the Ethernet diagnostics are gone. The Wi-Fi diagnostics, which the Root
/// Node device type leaves to the node, are not served: what they report is the business of
/// the network service of the host. Built once for each list and kept, as the lists
/// themselves are.
#[cfg(feature = "host-wifi")]
fn root_clusters_on_wifi(ethernet: &'static [Cluster<'static>]) -> &'static [Cluster<'static>] {
    use rs_matter::dm::clusters::net_comm;
    use rs_matter::dm::clusters::net_comm::NetworkType;

    static BUILT: Mutex<BTreeMap<usize, &'static [Cluster<'static>]>> = Mutex::new(BTreeMap::new());

    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    built.entry(ethernet.as_ptr() as usize).or_insert_with(|| {
        let on_ethernet = net_comm::cluster(NetworkType::Ethernet).id;
        let diagnostics = decl::ethernet_network_diagnostics::FULL_CLUSTER.id;
        let clusters: Vec<Cluster<'static>> = ethernet
            .iter()
            .filter(|cluster| cluster.id != diagnostics)
            .cloned()
            .map(|cluster| {
                if cluster.id == on_ethernet {
                    net_comm::cluster(NetworkType::Wifi)
                } else {
                    cluster
                }
            })
            .collect();
        clusters.leak()
    })
}

/// `base` with `extra` behind it, for a root endpoint that serves one cluster more than its
/// kind of node has. Built once for each pair and kept, as the lists themselves are.
#[cfg(any(feature = "controller", feature = "self-update"))]
fn root_clusters_with(
    base: &'static [Cluster<'static>],
    extra: &[Cluster<'static>],
) -> &'static [Cluster<'static>] {
    /// The lists that were built, by the list they extend and the ids they add.
    type Built = BTreeMap<(usize, Vec<u32>), &'static [Cluster<'static>]>;
    static BUILT: Mutex<Built> = Mutex::new(BTreeMap::new());

    if extra.is_empty() {
        return base;
    }
    let key = (
        base.as_ptr() as usize,
        extra.iter().map(|cluster| cluster.id).collect(),
    );
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    built.entry(key).or_insert_with(|| {
        let clusters: Vec<Cluster<'static>> = base.iter().chain(extra).cloned().collect();
        clusters.leak()
    })
}

/// The device types of the aggregator endpoint.
const AGGREGATOR_DEVICE_TYPES: &[DeviceType] = &[DEV_TYPE_AGGREGATOR];

/// The clusters of the aggregator endpoint: the Descriptor only.
const AGGREGATOR_CLUSTERS: &[Cluster<'static>] = &[DescHandler::CLUSTER];

/// Generated cluster metadata rs-matter ships, by cluster id: the access rules and qualities of
/// known attributes, the response ids of known commands. A cluster the product describes with
/// one of these ids gets rs-matter's metadata for the ids it lists.
const KNOWN_CLUSTERS: &[&Cluster<'static>] = &[
    &decl::identify::FULL_CLUSTER,
    &decl::groups::FULL_CLUSTER,
    &decl::on_off::FULL_CLUSTER,
    &decl::level_control::FULL_CLUSTER,
    &decl::basic_information::FULL_CLUSTER,
    &decl::power_source::FULL_CLUSTER,
    &decl::fixed_label::FULL_CLUSTER,
    &decl::user_label::FULL_CLUSTER,
    &decl::boolean_state::FULL_CLUSTER,
    &decl::mode_select::FULL_CLUSTER,
    &decl::bridged_device_basic_information::FULL_CLUSTER,
    &decl::switch::FULL_CLUSTER,
    &decl::air_quality::FULL_CLUSTER,
    &decl::smoke_co_alarm::FULL_CLUSTER,
    &decl::door_lock::FULL_CLUSTER,
    &decl::window_covering::FULL_CLUSTER,
    &decl::thermostat::FULL_CLUSTER,
    &decl::fan_control::FULL_CLUSTER,
    &decl::color_control::FULL_CLUSTER,
    &decl::illuminance_measurement::FULL_CLUSTER,
    &decl::temperature_measurement::FULL_CLUSTER,
    &decl::pressure_measurement::FULL_CLUSTER,
    &decl::flow_measurement::FULL_CLUSTER,
    &decl::relative_humidity_measurement::FULL_CLUSTER,
    &decl::occupancy_sensing::FULL_CLUSTER,
    &decl::carbon_dioxide_concentration_measurement::FULL_CLUSTER,
    &decl::electrical_power_measurement::FULL_CLUSTER,
    &decl::electrical_energy_measurement::FULL_CLUSTER,
];

/// rs-matter's metadata of a cluster id, if it ships one.
pub(crate) fn known_cluster(id: ClusterId) -> Option<&'static Cluster<'static>> {
    KNOWN_CLUSTERS
        .iter()
        .copied()
        .find(|cluster| cluster.id == id.raw())
}

/// Why a path does not reach a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathError {
    Endpoint,
    Cluster,
    Attribute,
    Command,
}

impl From<PathError> for DmError {
    fn from(error: PathError) -> Self {
        DmErrorCode::Status(match error {
            PathError::Endpoint => ImStatusErrorCode::UnsupportedEndpoint,
            PathError::Cluster => ImStatusErrorCode::UnsupportedCluster,
            PathError::Attribute => ImStatusErrorCode::UnsupportedAttribute,
            PathError::Command => ImStatusErrorCode::UnsupportedCommand,
        })
        .into()
    }
}

/// The shape of a cluster: everything that decides its metadata.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClusterShape {
    id: u32,
    revision: u16,
    feature_map: u32,
    /// The attributes in id order.
    attributes: Vec<AttributeShape>,
    commands: Vec<u32>,
    events: Vec<u32>,
}

/// What decides the metadata of one attribute the product lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct AttributeShape {
    id: u32,
    /// Whether its value is a list.
    is_list: bool,
    /// Whether its writes need the Manage privilege.
    manage_writes: bool,
}

/// The leaked, shape-keyed metadata.
#[derive(Default)]
struct ShapeCache {
    clusters: HashMap<ClusterShape, Cluster<'static>>,
    /// Keyed by whether the Descriptor carries `TagList`, and the product's cluster shapes.
    cluster_lists: HashMap<(bool, Vec<ClusterShape>), &'static [Cluster<'static>]>,
    device_types: HashMap<Vec<(u16, u16)>, &'static [DeviceType]>,
}

impl ShapeCache {
    fn cluster(&mut self, shape: ClusterShape) -> Cluster<'static> {
        if let Some(cluster) = self.clusters.get(&shape) {
            return cluster.clone();
        }
        let known = known_cluster(ClusterId::new(shape.id));
        let mut attributes: Vec<Attribute> = shape
            .attributes
            .iter()
            .map(|attribute| attribute_metadata(known, *attribute))
            .collect();
        attributes.extend([
            GENERATED_COMMAND_LIST,
            ACCEPTED_COMMAND_LIST,
            ATTRIBUTE_LIST,
            FEATURE_MAP,
            CLUSTER_REVISION,
        ]);
        let commands: Vec<Command> = shape
            .commands
            .iter()
            .map(|id| command_metadata(known, *id))
            .collect();
        let events: Vec<Event> = shape
            .events
            .iter()
            .map(|id| event_metadata(known, *id))
            .collect();
        let cluster = Cluster::new(
            shape.id,
            shape.revision,
            shape.feature_map,
            Vec::leak(attributes),
            Vec::leak(commands),
            Vec::leak(events),
            |_, _, _| true,
            |_, _, _| true,
            |_, _, _| true,
        );
        self.clusters.insert(shape, cluster.clone());
        cluster
    }

    /// The cluster list of an endpoint: the Descriptor (with `TagList` when `tagged`), then the
    /// product's clusters.
    fn cluster_list(
        &mut self,
        tagged: bool,
        shapes: Vec<ClusterShape>,
    ) -> &'static [Cluster<'static>] {
        let key = (tagged, shapes);
        if let Some(list) = self.cluster_lists.get(&key) {
            return list;
        }
        let descriptor = if tagged {
            CLUSTER_TAG_LIST
        } else {
            DescHandler::CLUSTER
        };
        let mut clusters = vec![descriptor];
        clusters.extend(key.1.iter().cloned().map(|shape| self.cluster(shape)));
        let list: &'static [Cluster<'static>] = Vec::leak(clusters);
        self.cluster_lists.insert(key, list);
        list
    }

    fn device_types(&mut self, types: Vec<(u16, u16)>) -> &'static [DeviceType] {
        if let Some(list) = self.device_types.get(&types) {
            return list;
        }
        let list: &'static [DeviceType] = Vec::leak(
            types
                .iter()
                .map(|(dtype, drev)| DeviceType {
                    dtype: *dtype,
                    drev: *drev,
                })
                .collect(),
        );
        self.device_types.insert(types, list);
        list
    }
}

/// The access of an attribute rs-matter has no metadata for: readable with View, writable
/// with Operate; the product decides on every write.
const DEFAULT_ATTRIBUTE_ACCESS: Access = Access::READ
    .union(Access::WRITE)
    .union(Access::NEED_VIEW)
    .union(Access::NEED_OPERATE);

/// The access of an attribute rs-matter has no metadata for and the product lists as needing
/// Manage to write: readable with View, writable with Manage (or Administer, which includes
/// it); the product decides on every write.
const MANAGE_WRITE_ATTRIBUTE_ACCESS: Access = Access::READ
    .union(Access::WRITE)
    .union(Access::NEED_VIEW)
    .union(Access::NEED_MANAGE);

/// The metadata of an attribute: rs-matter's own when its cluster definition knows the
/// attribute (its access rules come from the specification, the product's manage list does not
/// change them), otherwise built from the description.
fn attribute_metadata(known: Option<&Cluster<'static>>, attribute: AttributeShape) -> Attribute {
    if let Some(known) = known.and_then(|c| c.attributes.iter().find(|a| a.id == attribute.id)) {
        return known.clone();
    }
    let quality = if attribute.is_list {
        Quality::A
    } else {
        Quality::NONE
    };
    let access = if attribute.manage_writes {
        MANAGE_WRITE_ATTRIBUTE_ACCESS
    } else {
        DEFAULT_ATTRIBUTE_ACCESS
    };
    Attribute::new(attribute.id, access, quality)
}

fn command_metadata(known: Option<&Cluster<'static>>, id: u32) -> Command {
    if let Some(command) = known.and_then(|c| c.commands.iter().find(|c| c.id == id)) {
        return command.clone();
    }
    Command::new(id, None, Access::WO)
}

fn event_metadata(known: Option<&Cluster<'static>>, id: u32) -> Event {
    if let Some(event) = known.and_then(|c| c.events.iter().find(|e| e.id == id)) {
        return event.clone();
    }
    Event::new(id, Access::RV)
}

/// An attribute of an endpoint of the node.
pub(crate) type ValuePath = (EndpointId, ClusterId, AttributeId);

/// An endpoint the product added.
pub(crate) struct ProductEndpoint {
    /// The description as the product gave it, without its initial values: those live in
    /// `values` and nowhere else. An endpoint described with groups lists the Groups cluster
    /// here as well.
    pub(crate) description: EndpointDescription,
    /// The value of every listed attribute. Their number is fixed by the description, so they
    /// sit in one allocation of exactly that size.
    pub(crate) values: SortedMap<(ClusterId, AttributeId), Value>,
    /// One data version per cluster, the Descriptor included.
    datavers: SortedMap<ClusterId, Dataver>,
}

/// The endpoint table.
pub(crate) struct Table {
    aggregator: EndpointId,
    capacity: usize,
    /// Every endpoint of the node in id order: root, aggregator and the product's.
    endpoints: Vec<Endpoint<'static>>,
    product: BTreeMap<EndpointId, ProductEndpoint>,
    aggregator_dataver: Dataver,
    shapes: ShapeCache,
    /// The clusters of the root endpoint while the node is one on Ethernet.
    #[cfg(feature = "host-wifi")]
    root_on_ethernet: &'static [Cluster<'static>],
    /// The clusters of the root endpoint for its kind of node, without the further ones.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    root_base: &'static [Cluster<'static>],
    /// The further clusters the root endpoint serves at the moment, by their ids.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    root_extra: Vec<Cluster<'static>>,
}

fn new_dataver() -> Dataver {
    Dataver::new(rand::random())
}

impl Table {
    /// A table with the root endpoint and the aggregator, room for `capacity` product endpoints.
    pub(crate) fn new(aggregator: EndpointId, capacity: usize) -> Self {
        let mut endpoints = vec![
            ROOT,
            Endpoint::new(
                aggregator.raw(),
                AGGREGATOR_DEVICE_TYPES,
                AGGREGATOR_CLUSTERS,
            ),
        ];
        endpoints.sort_by_key(|endpoint| endpoint.id);
        Self {
            aggregator,
            capacity,
            endpoints,
            product: BTreeMap::new(),
            aggregator_dataver: new_dataver(),
            shapes: ShapeCache::default(),
            #[cfg(feature = "host-wifi")]
            root_on_ethernet: ROOT.clusters,
            #[cfg(any(feature = "controller", feature = "self-update"))]
            root_base: ROOT.clusters,
            #[cfg(any(feature = "controller", feature = "self-update"))]
            root_extra: Vec::new(),
        }
    }

    /// Gives the root endpoint the clusters of its kind of node, `clusters`, and the
    /// further ones it serves. Returns whether that changed it.
    fn set_root_clusters(&mut self, clusters: &'static [Cluster<'static>]) -> bool {
        #[cfg(any(feature = "controller", feature = "self-update"))]
        let clusters = {
            self.root_base = clusters;
            root_clusters_with(clusters, &self.root_extra)
        };
        let Some(root) = self
            .endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == ROOT.id)
        else {
            return false;
        };
        let changed = !core::ptr::eq(root.clusters, clusters);
        root.clusters = clusters;
        changed
    }

    /// Makes the root endpoint serve `cluster` beside the clusters of its kind of node, or
    /// no longer. Returns whether that changed it.
    #[cfg(any(feature = "controller", feature = "self-update"))]
    pub(crate) fn set_root_cluster(&mut self, cluster: &Cluster<'static>, served: bool) -> bool {
        let at = self
            .root_extra
            .iter()
            .position(|extra| extra.id == cluster.id);
        match (at, served) {
            (Some(_), true) | (None, false) => return false,
            (Some(at), false) => {
                self.root_extra.remove(at);
            }
            (None, true) => {
                self.root_extra.push(cluster.clone());
                self.root_extra.sort_by_key(|extra| extra.id);
            }
        }
        self.set_root_clusters(self.root_base)
    }

    /// Makes the root endpoint that of a node that takes updates of its own software, an
    /// OTA Requestor beside the Root Node: the device type, and the cluster `requestor`.
    #[cfg(feature = "self-update")]
    pub(crate) fn set_ota_requestor(&mut self, requestor: &Cluster<'static>) {
        const TYPES: &[DeviceType] = &[
            rs_matter::dm::devices::DEV_TYPE_ROOT_NODE,
            rs_matter::dm::devices::DEV_TYPE_OTA_REQUESTOR,
        ];
        self.set_root_cluster(requestor, true);
        if let Some(root) = self
            .endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == ROOT.id)
        {
            root.device_types = TYPES;
        }
    }

    /// Makes the root endpoint that of a node on Wi-Fi, or of a node on Ethernet again.
    /// Returns whether that changed it.
    #[cfg(feature = "host-wifi")]
    pub(crate) fn set_on_wifi(&mut self, wifi: bool) -> bool {
        let clusters = if wifi {
            root_clusters_on_wifi(self.root_on_ethernet)
        } else {
            self.root_on_ethernet
        };
        self.set_root_clusters(clusters)
    }

    /// The table with these attributes of Basic Information left out of the root endpoint's
    /// metadata: a client finds them neither in `AttributeList` nor by reading them.
    pub(crate) fn leaving_out(mut self, attributes: &[AttributeId]) -> Self {
        let clusters = root_clusters_without(attributes);
        #[cfg(feature = "host-wifi")]
        {
            self.root_on_ethernet = clusters;
        }
        self.set_root_clusters(clusters);
        self
    }

    /// The node's endpoints, for the metadata view.
    pub(crate) fn endpoints(&self) -> &[Endpoint<'static>] {
        &self.endpoints
    }

    /// The ids of the product's endpoints, in order.
    #[cfg(test)]
    pub(crate) fn product_ids(&self) -> Vec<EndpointId> {
        self.product.keys().copied().collect()
    }

    fn validate(&self, description: &EndpointDescription) -> Result<(), Error> {
        let id = description.id;
        let invalid = |reason: String| Error::InvalidDescription {
            endpoint: id,
            reason,
        };
        if id == ROOT_ENDPOINT {
            return Err(invalid(String::from(
                "endpoint 0 is the root endpoint and belongs to the engine",
            )));
        }
        if self.product.contains_key(&id) || self.aggregator == id {
            return Err(Error::DuplicateEndpoint(id));
        }
        if description.device_types.is_empty() {
            return Err(invalid(String::from("no device type")));
        }
        if let Some(problem) = description.tag_problem() {
            return Err(invalid(problem));
        }
        if let Some(problem) = description.groups_problem() {
            return Err(invalid(problem));
        }
        if description.groups && !GROUPS {
            return Err(Error::Unsupported {
                operation: "groups",
            });
        }
        for device_type in &description.device_types {
            if u16::try_from(device_type.id.raw()).is_err() {
                return Err(invalid(format!(
                    "device type {} does not fit the 16 bits this engine supports",
                    device_type.id
                )));
            }
        }
        for (i, cluster) in description.clusters.iter().enumerate() {
            if cluster.id == DESCRIPTOR {
                return Err(invalid(String::from(
                    "the Descriptor cluster is served by the engine and must not be listed",
                )));
            }
            if description.clusters[..i].iter().any(|c| c.id == cluster.id) {
                return Err(invalid(format!("cluster {} is listed twice", cluster.id)));
            }
            for (j, attribute) in cluster.attributes.iter().enumerate() {
                if attribute.is_global() {
                    return Err(invalid(format!(
                        "global attribute {attribute} of cluster {} is derived by the engine and must not be listed",
                        cluster.id
                    )));
                }
                if cluster.attributes[..j].contains(attribute) {
                    return Err(invalid(format!(
                        "attribute {attribute} of cluster {} is listed twice",
                        cluster.id
                    )));
                }
            }
            if let Some(problem) = cluster.manage_write_problem() {
                return Err(invalid(problem));
            }
        }
        if let Some(parent) = description.parent
            && self.aggregator != parent
            && !self.product.contains_key(&parent)
        {
            return Err(Error::UnknownEndpoint(parent));
        }
        for (i, (cluster, attribute, _)) in description.initial_values.iter().enumerate() {
            let listed = description
                .cluster(*cluster)
                .is_some_and(|c| c.has_attribute(*attribute));
            if !listed {
                return Err(invalid(format!(
                    "initial value for attribute {attribute} of cluster {cluster}, which is not listed"
                )));
            }
            if description.initial_values[..i]
                .iter()
                .any(|(c, a, _)| c == cluster && a == attribute)
            {
                return Err(invalid(format!(
                    "attribute {attribute} of cluster {cluster} has two initial values"
                )));
            }
        }
        for cluster in &description.clusters {
            for attribute in &cluster.attributes {
                let present = description
                    .initial_values
                    .iter()
                    .any(|(c, a, _)| *c == cluster.id && a == attribute);
                if !present {
                    return Err(invalid(format!(
                        "attribute {attribute} of cluster {} has no initial value",
                        cluster.id
                    )));
                }
            }
        }
        if self.product.len() >= self.capacity {
            return Err(Error::CapacityExceeded { what: "endpoints" });
        }
        Ok(())
    }

    /// Adds an endpoint. Returns what changed: the new endpoint as a whole, and the `PartsList`
    /// of its ancestors up to the aggregator and of the root.
    ///
    /// # Errors
    ///
    /// As [`matter_rs_engine::Running::add_endpoint`].
    pub(crate) fn add(&mut self, mut description: EndpointDescription) -> Result<Changed, Error> {
        self.validate(&description)?;
        if description.groups {
            // Never listed by the product (validated above).
            description.clusters.push(groups_cluster());
            description.initial_values.push((
                groups::CLUSTER,
                groups::NAME_SUPPORT,
                Value::U8(groups::NAME_SUPPORT_GROUP_NAMES),
            ));
        }
        let shapes: Vec<ClusterShape> = description
            .clusters
            .iter()
            .map(|cluster| {
                let mut attributes: Vec<AttributeShape> = cluster
                    .attributes
                    .iter()
                    .map(|attribute| {
                        let is_list = description.initial_values.iter().any(|(c, a, v)| {
                            *c == cluster.id && a == attribute && matches!(v, Value::List(_))
                        });
                        AttributeShape {
                            id: attribute.raw(),
                            is_list,
                            manage_writes: cluster.write_needs_manage(*attribute),
                        }
                    })
                    .collect();
                attributes.sort_unstable();
                let mut commands: Vec<u32> =
                    cluster.accepted_commands.iter().map(|c| c.raw()).collect();
                commands.sort_unstable();
                commands.dedup();
                let mut events: Vec<u32> = cluster.events.iter().map(|e| e.raw()).collect();
                events.sort_unstable();
                events.dedup();
                ClusterShape {
                    id: cluster.id.raw(),
                    revision: cluster.revision,
                    feature_map: cluster.feature_map,
                    attributes,
                    commands,
                    events,
                }
            })
            .collect();
        let device_types: Vec<(u16, u16)> = description
            .device_types
            .iter()
            .map(|device_type| {
                let dtype = u16::try_from(device_type.id.raw()).expect("validated above");
                (dtype, device_type.revision)
            })
            .collect();
        let clusters = self
            .shapes
            .cluster_list(!description.tags.is_empty(), shapes);
        let device_types = self.shapes.device_types(device_types);

        let id = description.id;
        let endpoint = Endpoint::new(id.raw(), device_types, clusters);
        let position = self
            .endpoints
            .iter()
            .position(|e| e.id > id.raw())
            .unwrap_or(self.endpoints.len());
        self.endpoints.insert(position, endpoint);

        // The initial values move into the value map; the kept description holds none.
        let values = SortedMap::from_unique(
            core::mem::take(&mut description.initial_values)
                .into_iter()
                .map(|(c, a, v)| ((c, a), v))
                .collect(),
        );
        // The Descriptor is never listed (validated above), so every key is named once.
        let mut datavers = Vec::with_capacity(description.clusters.len() + 1);
        datavers.push((DESCRIPTOR, new_dataver()));
        datavers.extend(
            description
                .clusters
                .iter()
                .map(|cluster| (cluster.id, new_dataver())),
        );
        let datavers = SortedMap::from_unique(datavers);
        let parent = description.parent;
        self.product.insert(
            id,
            ProductEndpoint {
                description,
                values,
                datavers,
            },
        );

        Ok(Changed {
            endpoints: vec![id],
            parts_lists: self.ancestors(parent),
        })
    }

    /// The chain from `parent` up to the aggregator, then the root. `None` means directly
    /// under the aggregator.
    fn ancestors(&self, parent: Option<EndpointId>) -> Vec<EndpointId> {
        let mut chain = Vec::new();
        let mut current = parent;
        while let Some(id) = current {
            if id == self.aggregator || chain.contains(&id) {
                break;
            }
            chain.push(id);
            current = self.product.get(&id).and_then(|e| e.description.parent);
        }
        chain.push(self.aggregator);
        chain.push(ROOT_ENDPOINT);
        chain
    }

    /// Removes an endpoint and every endpoint composed under it. Returns what changed: the
    /// removed endpoints as a whole, and the `PartsList` of the removed endpoint's ancestors
    /// and of the root.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownEndpoint`] when the product did not add `id`.
    pub(crate) fn remove(&mut self, id: EndpointId) -> Result<Changed, Error> {
        let Some(removed) = self.product.get(&id) else {
            return Err(Error::UnknownEndpoint(id));
        };
        let parent = removed.description.parent;
        let mut doomed = vec![id];
        loop {
            let more: Vec<EndpointId> = self
                .product
                .values()
                .filter(|e| {
                    e.description.parent.is_some_and(|p| doomed.contains(&p))
                        && !doomed.contains(&e.description.id)
                })
                .map(|e| e.description.id)
                .collect();
            if more.is_empty() {
                break;
            }
            doomed.extend(more);
        }
        for doomed_id in &doomed {
            self.product.remove(doomed_id);
            self.endpoints.retain(|e| e.id != doomed_id.raw());
        }
        Ok(Changed {
            endpoints: doomed,
            parts_lists: self.ancestors(parent),
        })
    }

    /// Checks that `endpoint` lists `attribute` in `cluster`.
    fn check_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Result<(), Error> {
        let Some(e) = self.product.get(&endpoint) else {
            return Err(Error::UnknownEndpoint(endpoint));
        };
        let listed = e
            .description
            .cluster(cluster)
            .is_some_and(|c| c.has_attribute(attribute));
        if listed {
            Ok(())
        } else {
            Err(Error::UnknownAttribute {
                endpoint,
                cluster,
                attribute,
            })
        }
    }

    /// Checks that `endpoint` lists `event` in `cluster`.
    pub(crate) fn check_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
    ) -> Result<(), Error> {
        let Some(e) = self.product.get(&endpoint) else {
            return Err(Error::UnknownEndpoint(endpoint));
        };
        let listed = e
            .description
            .cluster(cluster)
            .is_some_and(|c| c.has_event(event));
        if listed {
            Ok(())
        } else {
            Err(Error::UnknownEvent {
                endpoint,
                cluster,
                event,
            })
        }
    }

    /// Sets attribute values, all or none, and returns the attributes that have another value
    /// than before: those are the ones to report. A value that is the same for a client is
    /// stored as well, in the form the product gave it.
    ///
    /// # Errors
    ///
    /// As [`matter_rs_engine::Running::set_attributes`].
    pub(crate) fn set_values(
        &mut self,
        values: Vec<AttributeValue>,
    ) -> Result<Vec<ValuePath>, Error> {
        for value in &values {
            self.check_attribute(value.endpoint, value.cluster, value.attribute)?;
        }
        // What a path had before the batch, which may name it more than once.
        let mut before = BTreeMap::new();
        for value in values {
            let path = (value.endpoint, value.cluster, value.attribute);
            let replaced = self.store(path.0, path.1, path.2, value.value);
            before.entry(path).or_insert(replaced);
        }
        Ok(before
            .into_iter()
            .filter(|((endpoint, cluster, attribute), before)| {
                let now = self
                    .product
                    .get(endpoint)
                    .and_then(|e| e.values.get(&(*cluster, *attribute)));
                match (before, now) {
                    (Some(before), Some(now)) => !before.is_same_as(now),
                    _ => true,
                }
            })
            .map(|(path, _)| path)
            .collect())
    }

    /// Stores a value the path of which was checked already and returns the one it replaces.
    pub(crate) fn store(
        &mut self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> Option<Value> {
        self.product
            .get_mut(&endpoint)?
            .values
            .insert((cluster, attribute), value)
    }

    /// The data version of a cluster on an endpoint the engine serves (aggregator or product).
    /// Whether the engine serves the Groups cluster on `endpoint`.
    #[cfg(feature = "groups")]
    pub(crate) fn serves_groups(&self, endpoint: u16) -> bool {
        self.product
            .get(&EndpointId::new(endpoint))
            .is_some_and(|endpoint| endpoint.description.groups)
    }

    /// Whether `endpoint` is identifying itself: its Identify cluster has an `IdentifyTime`
    /// above zero. An endpoint without the cluster never is.
    #[cfg(feature = "groups")]
    pub(crate) fn identifying(&self, endpoint: u16) -> bool {
        /// The Identify cluster and its `IdentifyTime` attribute.
        const IDENTIFY_TIME: (ClusterId, AttributeId) =
            (ClusterId::new(0x0003), AttributeId::new(0x0000));
        self.product
            .get(&EndpointId::new(endpoint))
            .and_then(|endpoint| endpoint.values.get(&IDENTIFY_TIME))
            // By number: a written value keeps the width it travelled in, the smallest one.
            .is_some_and(|time| !time.is_null() && !time.is_same_as(&Value::U16(0)))
    }

    pub(crate) fn dataver(&self, endpoint: u16, cluster: u32) -> Result<u32, PathError> {
        if endpoint == self.aggregator.raw() {
            return if cluster == DESCRIPTOR.raw() {
                Ok(self.aggregator_dataver.get())
            } else {
                Err(PathError::Cluster)
            };
        }
        let e = self
            .product
            .get(&EndpointId::new(endpoint))
            .ok_or(PathError::Endpoint)?;
        e.datavers
            .get(&ClusterId::new(cluster))
            .map(Dataver::get)
            .ok_or(PathError::Cluster)
    }

    /// Bumps the data versions matching the context: a cluster on an endpoint, or every
    /// cluster of every endpoint when both are unspecified.
    pub(crate) fn bump(&self, endpoint: Option<u16>, cluster: Option<u32>) {
        let matches = |e: u16, c: u32| {
            endpoint.is_none_or(|wanted| wanted == e) && cluster.is_none_or(|wanted| wanted == c)
        };
        if matches(self.aggregator.raw(), DESCRIPTOR.raw()) {
            self.aggregator_dataver.changed();
        }
        for (id, e) in &self.product {
            for (cluster_id, dataver) in e.datavers.iter() {
                if matches(id.raw(), cluster_id.raw()) {
                    dataver.changed();
                }
            }
        }
    }

    /// The value the engine reports for an attribute of a served endpoint: a Descriptor
    /// attribute is computed, everything else comes from the value map.
    pub(crate) fn read(
        &self,
        endpoint: u16,
        cluster: u32,
        attribute: u32,
    ) -> Result<Value, PathError> {
        let endpoint_id = EndpointId::new(endpoint);
        let cluster_id = ClusterId::new(cluster);
        let attribute_id = AttributeId::new(attribute);
        if endpoint == self.aggregator.raw() {
            if cluster_id != DESCRIPTOR {
                return Err(PathError::Cluster);
            }
            return self.descriptor(endpoint_id, attribute_id);
        }
        let e = self.product.get(&endpoint_id).ok_or(PathError::Endpoint)?;
        if cluster_id == DESCRIPTOR {
            return self.descriptor(endpoint_id, attribute_id);
        }
        if e.description.cluster(cluster_id).is_none() {
            return Err(PathError::Cluster);
        }
        e.values
            .get(&(cluster_id, attribute_id))
            .cloned()
            .ok_or(PathError::Attribute)
    }

    fn descriptor(&self, endpoint: EndpointId, attribute: AttributeId) -> Result<Value, PathError> {
        let node_endpoint = self
            .endpoints
            .iter()
            .find(|e| e.id == endpoint.raw())
            .ok_or(PathError::Endpoint)?;
        let value = match attribute {
            DEVICE_TYPE_LIST => Value::List(
                node_endpoint
                    .device_types
                    .iter()
                    .map(|device_type| {
                        Value::Struct(vec![
                            (0, Value::U32(u32::from(device_type.dtype))),
                            (1, Value::U16(device_type.drev)),
                        ])
                    })
                    .collect(),
            ),
            SERVER_LIST => Value::List(
                node_endpoint
                    .clusters
                    .iter()
                    .map(|cluster| Value::U32(cluster.id))
                    .collect(),
            ),
            CLIENT_LIST => Value::List(Vec::new()),
            TAG_LIST => self
                .product
                .get(&endpoint)
                .and_then(|e| e.description.tag_list())
                .ok_or(PathError::Attribute)?,
            PARTS_LIST => {
                let parts: Vec<Value> = if endpoint == self.aggregator {
                    self.product.keys().map(|id| Value::U16(id.raw())).collect()
                } else {
                    self.product
                        .values()
                        .filter(|e| e.description.parent == Some(endpoint))
                        .map(|e| Value::U16(e.description.id.raw()))
                        .collect()
                };
                Value::List(parts)
            }
            _ => return Err(PathError::Attribute),
        };
        Ok(value)
    }

    /// The value a client would read for an attribute of a served endpoint, global attributes
    /// included, or `None` when there is none: the in-process view the engine-agnostic suite
    /// reads through. Global attributes come from the cluster metadata, as rs-matter serves
    /// them; only `FeatureMap` and `AttributeList` are answered, the others are not needed.
    #[cfg(test)]
    pub(crate) fn reported(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Value> {
        const FEATURE_MAP_ID: u32 = 0xFFFC;
        const ATTRIBUTE_LIST_ID: u32 = 0xFFFB;
        if attribute.is_global() {
            let node_endpoint = self.endpoints.iter().find(|e| e.id == endpoint.raw())?;
            if endpoint != self.aggregator && !self.product.contains_key(&endpoint) {
                return None;
            }
            let metadata = node_endpoint.cluster(cluster.raw())?;
            return match attribute.raw() {
                FEATURE_MAP_ID => Some(Value::U32(metadata.feature_map)),
                ATTRIBUTE_LIST_ID => Some(Value::List(
                    metadata.attributes().map(|a| Value::U32(a.id)).collect(),
                )),
                _ => None,
            };
        }
        self.read(endpoint.raw(), cluster.raw(), attribute.raw())
            .ok()
    }

    /// Checks that a write may reach the product: the endpoint is the product's and lists the
    /// attribute.
    pub(crate) fn check_write(
        &self,
        endpoint: u16,
        cluster: u32,
        attribute: u32,
    ) -> Result<(), PathError> {
        let e = self
            .product
            .get(&EndpointId::new(endpoint))
            .ok_or(PathError::Endpoint)?;
        let cluster_id = ClusterId::new(cluster);
        if cluster_id == DESCRIPTOR {
            return Err(PathError::Attribute);
        }
        let c = e
            .description
            .cluster(cluster_id)
            .ok_or(PathError::Cluster)?;
        if c.has_attribute(AttributeId::new(attribute)) {
            Ok(())
        } else {
            Err(PathError::Attribute)
        }
    }

    /// Checks that a command may reach the product and returns the id of its response command
    /// when rs-matter's metadata knows one.
    pub(crate) fn check_command(
        &self,
        endpoint: u16,
        cluster: u32,
        command: u32,
    ) -> Result<Option<u32>, PathError> {
        let e = self
            .product
            .get(&EndpointId::new(endpoint))
            .ok_or(PathError::Endpoint)?;
        let cluster_id = ClusterId::new(cluster);
        let c = e
            .description
            .cluster(cluster_id)
            .ok_or(PathError::Cluster)?;
        if !c.accepts_command(matter_rs_engine::CommandId::new(command)) {
            return Err(PathError::Command);
        }
        let response = known_cluster(cluster_id)
            .and_then(|known| known.commands.iter().find(|k| k.id == command))
            .and_then(|k| k.resp_id);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{
        AttributeId, AttributeValue, ClusterDescription, ClusterId, CommandId, DeviceType,
        DeviceTypeId, EndpointDescription, EndpointId, Error, EventId, SemanticTag, Value,
        bridged_device,
    };
    use rs_matter::dm::Metadata as _;
    use rs_matter::dm::{Access, Privilege};

    use super::{Changed, DESCRIPTOR, PathError, ROOT, Table, known_cluster};

    const AGGREGATOR: EndpointId = EndpointId::new(1);
    const ROOT_ID: EndpointId = EndpointId::new(0);
    const LIGHT: EndpointId = EndpointId::new(2);
    const ON_OFF: ClusterId = ClusterId::new(0x0006);
    const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0);
    const TOGGLE: CommandId = CommandId::new(2);
    const VENDOR: ClusterId = ClusterId::new(0xFFF1_FC01);

    fn light(id: EndpointId) -> EndpointDescription {
        EndpointDescription {
            id,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x0100),
                revision: 3,
            }],
            clusters: vec![
                ClusterDescription {
                    id: ON_OFF,
                    revision: 6,
                    feature_map: 0,
                    attributes: vec![ON_OFF_ATTRIBUTE],
                    accepted_commands: vec![CommandId::new(0), CommandId::new(1), TOGGLE],
                    generated_commands: vec![],
                    events: vec![],
                    manage_writes: vec![],
                },
                ClusterDescription {
                    id: VENDOR,
                    revision: 1,
                    feature_map: 0,
                    attributes: vec![AttributeId::new(1), AttributeId::new(2)],
                    accepted_commands: vec![CommandId::new(7)],
                    generated_commands: vec![],
                    events: vec![EventId::new(3)],
                    manage_writes: vec![],
                },
            ],
            parent: None,
            initial_values: vec![
                (ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(false)),
                (VENDOR, AttributeId::new(1), Value::U8(1)),
                (
                    VENDOR,
                    AttributeId::new(2),
                    Value::List(vec![Value::U8(1), Value::U8(2)]),
                ),
            ],
            tags: vec![],
            groups: false,
        }
    }

    #[test]
    fn root_and_aggregator_are_present() {
        let table = Table::new(AGGREGATOR, 4);
        let ids: Vec<u16> = table.endpoints().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![0, 1]);
        assert_eq!(ROOT.id, 0);
        assert_eq!(table.read(1, DESCRIPTOR.raw(), 3), Ok(Value::List(vec![])));
        assert_eq!(table.read(1, ON_OFF.raw(), 0), Err(PathError::Cluster));
        assert_eq!(table.read(5, ON_OFF.raw(), 0), Err(PathError::Endpoint));
    }

    #[test]
    fn attributes_left_out_are_not_in_the_metadata() {
        const BASIC_INFORMATION: u32 = 0x0028;
        let attributes = |table: &Table| -> Vec<u32> {
            table.endpoints()[0]
                .clusters
                .iter()
                .find(|cluster| cluster.id == BASIC_INFORMATION)
                .expect("the root endpoint has Basic Information")
                .attributes()
                .map(|attribute| attribute.id)
                .collect()
        };
        let all = attributes(&Table::new(AGGREGATOR, 4));
        assert!(all.contains(&0x0B) && all.contains(&0x0F), "{all:?}");
        let left_out = [AttributeId::new(0x0F), AttributeId::new(0x0B)];
        let table = Table::new(AGGREGATOR, 4).leaving_out(&left_out);
        let expected: Vec<u32> = all
            .iter()
            .copied()
            .filter(|id| !matches!(id, 0x0B | 0x0F))
            .collect();
        assert_eq!(attributes(&table), expected);
        // The other clusters are those of the root endpoint, and the metadata is built once.
        assert_eq!(table.endpoints()[0].clusters.len(), ROOT.clusters.len());
        let again = Table::new(AGGREGATOR, 4).leaving_out(&left_out);
        assert!(std::ptr::eq(
            table.endpoints()[0].clusters,
            again.endpoints()[0].clusters
        ));
    }

    #[test]
    fn add_builds_metadata_and_notifies_the_chain() {
        let mut table = Table::new(AGGREGATOR, 4);
        let changed = table.add(light(LIGHT)).unwrap();
        assert_eq!(
            changed,
            Changed {
                endpoints: vec![LIGHT],
                parts_lists: vec![AGGREGATOR, ROOT_ID],
            }
        );
        let ids: Vec<u16> = table.endpoints().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![0, 1, 2]);

        let endpoint = &table.endpoints()[2];
        let clusters: Vec<u32> = endpoint.clusters.iter().map(|c| c.id).collect();
        assert_eq!(clusters, vec![DESCRIPTOR.raw(), ON_OFF.raw(), VENDOR.raw()]);
        let on_off = endpoint.cluster(ON_OFF.raw()).unwrap();
        // The known On/Off attribute carries rs-matter's metadata; the globals follow.
        let on_off_attrs: Vec<u32> = on_off.attributes.iter().map(|a| a.id).collect();
        assert_eq!(
            on_off_attrs,
            vec![0, 0xFFF8, 0xFFF9, 0xFFFB, 0xFFFC, 0xFFFD]
        );
        assert!(
            !on_off.attributes[0]
                .access
                .contains(rs_matter::dm::Access::WRITE)
        );
        let vendor = endpoint.cluster(VENDOR.raw()).unwrap();
        assert!(
            vendor.attributes[0]
                .access
                .contains(rs_matter::dm::Access::WRITE)
        );
        assert!(
            vendor.attributes[1]
                .quality
                .contains(rs_matter::dm::Quality::A)
        );
        assert_eq!(vendor.commands.len(), 1);
        assert_eq!(vendor.events.len(), 1);

        // Descriptor values are computed.
        assert_eq!(
            table.read(2, DESCRIPTOR.raw(), 0),
            Ok(Value::List(vec![Value::Struct(vec![
                (0, Value::U32(0x0100)),
                (1, Value::U16(3))
            ])]))
        );
        assert_eq!(
            table.read(2, DESCRIPTOR.raw(), 1),
            Ok(Value::List(vec![
                Value::U32(DESCRIPTOR.raw()),
                Value::U32(ON_OFF.raw()),
                Value::U32(VENDOR.raw())
            ]))
        );
        assert_eq!(
            table.read(1, DESCRIPTOR.raw(), 3),
            Ok(Value::List(vec![Value::U16(2)]))
        );
        assert_eq!(table.read(2, ON_OFF.raw(), 0), Ok(Value::Bool(false)));
        assert_eq!(table.read(2, ON_OFF.raw(), 9), Err(PathError::Attribute));
        assert_eq!(table.check_command(2, ON_OFF.raw(), 2), Ok(None));
        assert_eq!(
            table.check_command(2, ON_OFF.raw(), 9),
            Err(PathError::Command)
        );
        assert_eq!(
            table.check_write(2, DESCRIPTOR.raw(), 1),
            Err(PathError::Attribute)
        );
        assert!(table.check_write(2, VENDOR.raw(), 1).is_ok());
    }

    /// The table keeps the description it is given and moves the initial values out of it
    /// into the value map, so that every value is held once.
    #[test]
    fn the_kept_description_holds_no_initial_values() {
        let mut table = Table::new(AGGREGATOR, 4);
        let given = light(LIGHT);
        table.add(given.clone()).unwrap();
        let kept = &table.product[&LIGHT];
        assert!(kept.description.initial_values.is_empty());
        assert_eq!(kept.description.initial_values.capacity(), 0);
        assert_eq!(kept.description.clusters, given.clusters);
        assert_eq!(kept.description.device_types, given.device_types);
        assert_eq!(kept.description.parent, given.parent);
        assert_eq!(kept.description.tags, given.tags);
        // Every initial value is served from the value map, which is exactly as large as the
        // values; the data versions likewise, one per cluster and one for the Descriptor.
        assert_eq!(kept.values.len(), given.initial_values.len());
        assert_eq!(kept.values.capacity(), kept.values.len());
        assert_eq!(kept.datavers.len(), given.clusters.len() + 1);
        assert_eq!(kept.datavers.capacity(), kept.datavers.len());
        for (cluster, attribute, value) in &given.initial_values {
            assert_eq!(
                table.read(LIGHT.raw(), cluster.raw(), attribute.raw()),
                Ok(value.clone())
            );
        }
    }

    /// An endpoint without semantic tags gets rs-matter's plain Descriptor: no `TagList`
    /// (`0x0004`) in its attribute list, no feature, and a read of `TagList` is refused.
    #[test]
    fn untagged_descriptor_has_no_tag_list() {
        const TAG_LIST: u32 = 0x0004;
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        for endpoint in [1, 2] {
            let node_endpoint = table.endpoints().iter().find(|e| e.id == endpoint).unwrap();
            let descriptor = node_endpoint.cluster(DESCRIPTOR.raw()).unwrap();
            assert_eq!(descriptor.feature_map, 0, "endpoint {endpoint}");
            // The served attributes are those the metadata's filter lets through.
            let attributes: Vec<u32> = descriptor.attributes().map(|a| a.id).collect();
            assert!(
                !attributes.contains(&TAG_LIST),
                "endpoint {endpoint}: {attributes:?}"
            );
            assert_eq!(
                table.read(endpoint, DESCRIPTOR.raw(), TAG_LIST),
                Err(PathError::Attribute)
            );
        }
    }

    /// An endpoint with semantic tags gets rs-matter's Descriptor with `TagList` and the
    /// `TagList` feature, and `TagList` reads the tags; an untagged endpoint of the same shape
    /// next to it keeps the plain Descriptor, because the cluster list cache tells them apart.
    #[test]
    fn tagged_descriptor_serves_the_tag_list() {
        const TAG_LIST: u32 = 0x0004;
        let mut table = Table::new(AGGREGATOR, 4);
        let tagged = light(LIGHT)
            .with_tag(SemanticTag::standard(0x07, 1))
            .with_tag(SemanticTag::standard(0x07, 2).with_label("Left"));
        table.add(tagged.clone()).unwrap();
        table.add(light(EndpointId::new(3))).unwrap();

        let descriptor_of = |endpoint: u16| {
            let node_endpoint = table.endpoints().iter().find(|e| e.id == endpoint).unwrap();
            let descriptor = node_endpoint.cluster(DESCRIPTOR.raw()).unwrap();
            let attributes: Vec<u32> = descriptor.attributes().map(|a| a.id).collect();
            (descriptor.feature_map, attributes)
        };
        let (features, attributes) = descriptor_of(2);
        assert_eq!(features, 1, "the TagList feature is bit 0");
        assert!(attributes.contains(&TAG_LIST), "{attributes:?}");
        assert_eq!(
            table.read(2, DESCRIPTOR.raw(), TAG_LIST),
            Ok(tagged.tag_list().unwrap())
        );
        assert_eq!(
            table.reported(LIGHT, DESCRIPTOR, AttributeId::new(0xFFFC)),
            Some(Value::U32(1))
        );

        let (features, attributes) = descriptor_of(3);
        assert_eq!(features, 0);
        assert!(!attributes.contains(&TAG_LIST), "{attributes:?}");
        assert_eq!(
            table.read(3, DESCRIPTOR.raw(), TAG_LIST),
            Err(PathError::Attribute)
        );
        assert_eq!(table.shapes.cluster_lists.len(), 2);
    }

    /// Tags the Descriptor cannot carry are refused with the reason; tags on the root endpoint
    /// are refused with the root endpoint.
    #[test]
    fn invalid_tags_are_refused() {
        let mut table = Table::new(AGGREGATOR, 4);
        let mut seven = light(LIGHT);
        for tag in 0..7 {
            seven = seven.with_tag(SemanticTag::standard(0x07, tag));
        }
        assert!(matches!(
            table.add(seven),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("at most 6")
        ));
        let long_label =
            light(LIGHT).with_tag(SemanticTag::standard(0x07, 1).with_label("x".repeat(65)));
        assert!(matches!(
            table.add(long_label),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("label")
        ));
        let root = light(ROOT_ID).with_tag(SemanticTag::standard(0x07, 1));
        assert!(matches!(
            table.add(root),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("root")
        ));
        assert!(table.product_ids().is_empty());
    }

    #[test]
    fn shapes_are_shared_between_endpoints() {
        let mut table = Table::new(AGGREGATOR, 8);
        table.add(light(LIGHT)).unwrap();
        table.add(light(EndpointId::new(3))).unwrap();
        let a = table.endpoints()[2].clusters.as_ptr();
        let b = table.endpoints()[3].clusters.as_ptr();
        assert_eq!(a, b, "the same shape leaks one cluster list");
        table.remove(LIGHT).unwrap();
        table.add(light(LIGHT)).unwrap();
        assert_eq!(table.endpoints()[2].clusters.as_ptr(), a);
        assert_eq!(table.shapes.cluster_lists.len(), 1);
        assert_eq!(table.shapes.clusters.len(), 2);
    }

    #[test]
    fn composed_endpoints_list_their_parts_and_go_together() {
        let mut table = Table::new(AGGREGATOR, 8);
        table.add(light(LIGHT)).unwrap();
        let part = EndpointId::new(3);
        let changed = table
            .add(EndpointDescription {
                parent: Some(LIGHT),
                ..light(part)
            })
            .unwrap();
        // The part is new as a whole; its parent, the aggregator and the root only list it.
        assert_eq!(
            changed,
            Changed {
                endpoints: vec![part],
                parts_lists: vec![LIGHT, AGGREGATOR, ROOT_ID],
            }
        );
        assert_eq!(
            table.read(2, DESCRIPTOR.raw(), 3),
            Ok(Value::List(vec![Value::U16(3)]))
        );
        assert_eq!(
            table.read(1, DESCRIPTOR.raw(), 3),
            Ok(Value::List(vec![Value::U16(2), Value::U16(3)]))
        );
        let changed = table.remove(LIGHT).unwrap();
        assert_eq!(
            changed,
            Changed {
                endpoints: vec![LIGHT, part],
                parts_lists: vec![AGGREGATOR, ROOT_ID],
            }
        );
        assert!(table.product_ids().is_empty());
        assert_eq!(table.endpoints().len(), 2);
        assert_eq!(table.remove(LIGHT), Err(Error::UnknownEndpoint(LIGHT)));
    }

    #[test]
    fn descriptions_are_validated() {
        let mut table = Table::new(AGGREGATOR, 1);
        assert_eq!(
            table.add(light(AGGREGATOR)),
            Err(Error::DuplicateEndpoint(AGGREGATOR))
        );
        let mut with_descriptor = light(LIGHT);
        with_descriptor.clusters.push(ClusterDescription {
            id: DESCRIPTOR,
            revision: 2,
            feature_map: 0,
            attributes: vec![],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        });
        assert!(matches!(
            table.add(with_descriptor),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("Descriptor")
        ));
        let mut wide = light(LIGHT);
        wide.device_types[0].id = DeviceTypeId::new(0x1_0000);
        assert!(matches!(
            table.add(wide),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("16 bits")
        ));
        table.add(light(LIGHT)).unwrap();
        assert_eq!(
            table.add(light(EndpointId::new(3))),
            Err(Error::CapacityExceeded { what: "endpoints" })
        );
    }

    /// A light with another shape under the same id: one cluster less and a sensor device
    /// type, so that the cluster list, the device types and the data versions all differ.
    fn sensor_shaped(id: EndpointId) -> EndpointDescription {
        EndpointDescription {
            id,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x0015),
                revision: 2,
            }],
            clusters: vec![ClusterDescription {
                id: ClusterId::new(0x0045),
                revision: 3,
                feature_map: 0,
                attributes: vec![AttributeId::new(0)],
                accepted_commands: vec![],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![],
            }],
            parent: None,
            initial_values: vec![(
                ClusterId::new(0x0045),
                AttributeId::new(0),
                Value::Bool(true),
            )],
            tags: vec![],
            groups: false,
        }
    }

    /// While an endpoint id is present its shape is fixed: a second description under the
    /// same id is a duplicate even when it describes other clusters, and the metadata, the
    /// values and the data versions of the present endpoint stay untouched.
    #[test]
    fn re_add_same_id_while_present_is_duplicate() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let clusters_before = table.endpoints()[2].clusters.as_ptr();
        let dataver_before = table.dataver(2, ON_OFF.raw()).unwrap();

        assert_eq!(
            table.add(sensor_shaped(LIGHT)),
            Err(Error::DuplicateEndpoint(LIGHT))
        );

        let ids: Vec<u16> = table.endpoints().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![0, 1, 2]);
        assert_eq!(table.endpoints()[2].clusters.as_ptr(), clusters_before);
        assert_eq!(table.dataver(2, ON_OFF.raw()), Ok(dataver_before));
        assert_eq!(table.read(2, ON_OFF.raw(), 0), Ok(Value::Bool(false)));
        assert_eq!(table.read(2, 0x0045, 0), Err(PathError::Cluster));
        assert_eq!(table.product_ids(), vec![LIGHT]);
    }

    /// Once removed, an id may come back with any shape: the metadata follows the new
    /// description, the old values are gone, and the data versions are fresh.
    #[test]
    fn re_add_with_different_shape_after_remove_is_fine() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let light_clusters = table.endpoints()[2].clusters.as_ptr();
        let shapes_before = table.shapes.cluster_lists.len();
        table.remove(LIGHT).unwrap();

        let changed = table.add(sensor_shaped(LIGHT)).unwrap();
        assert_eq!(
            changed,
            Changed {
                endpoints: vec![LIGHT],
                parts_lists: vec![AGGREGATOR, ROOT_ID],
            }
        );

        let endpoint = &table.endpoints()[2];
        assert_eq!(endpoint.id, 2);
        assert_ne!(endpoint.clusters.as_ptr(), light_clusters);
        let clusters: Vec<u32> = endpoint.clusters.iter().map(|c| c.id).collect();
        assert_eq!(clusters, vec![DESCRIPTOR.raw(), 0x0045]);
        assert_eq!(endpoint.device_types[0].dtype, 0x0015);
        assert_eq!(table.shapes.cluster_lists.len(), shapes_before + 1);
        assert_eq!(table.read(2, 0x0045, 0), Ok(Value::Bool(true)));
        assert_eq!(table.read(2, ON_OFF.raw(), 0), Err(PathError::Cluster));
        assert!(table.dataver(2, 0x0045).is_ok());
        assert_eq!(table.dataver(2, ON_OFF.raw()), Err(PathError::Cluster));
        assert_eq!(
            table.read(1, DESCRIPTOR.raw(), 3),
            Ok(Value::List(vec![Value::U16(2)]))
        );
    }

    #[test]
    fn datavers_bump_by_context() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let before = table.dataver(2, ON_OFF.raw()).unwrap();
        let descriptor_before = table.dataver(2, DESCRIPTOR.raw()).unwrap();
        table.bump(Some(2), Some(ON_OFF.raw()));
        assert_eq!(
            table.dataver(2, ON_OFF.raw()).unwrap(),
            before.wrapping_add(1)
        );
        assert_eq!(
            table.dataver(2, DESCRIPTOR.raw()).unwrap(),
            descriptor_before
        );
        let aggregator_before = table.dataver(1, DESCRIPTOR.raw()).unwrap();
        table.bump(None, None);
        assert_eq!(
            table.dataver(1, DESCRIPTOR.raw()).unwrap(),
            aggregator_before.wrapping_add(1)
        );
        assert_eq!(
            table.dataver(2, DESCRIPTOR.raw()).unwrap(),
            descriptor_before.wrapping_add(1)
        );
        assert_eq!(table.dataver(9, 0), Err(PathError::Endpoint));
    }

    /// Only what changed is named, once and by the value after the batch; a value of another
    /// width is the same and still kept as it was given.
    #[test]
    fn set_values_names_what_changed_and_stores_everything() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let any = |value| AttributeValue {
            endpoint: LIGHT,
            cluster: ON_OFF,
            attribute: ON_OFF_ATTRIBUTE,
            value,
        };
        let path = (LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);

        assert_eq!(table.set_values(vec![any(Value::U8(1))]), Ok(vec![path]));
        assert_eq!(table.set_values(vec![any(Value::U16(1))]), Ok(vec![]));
        assert_eq!(table.read(2, ON_OFF.raw(), 0), Ok(Value::U16(1)));
        assert_eq!(
            table.set_values(vec![any(Value::U16(1)), any(Value::U16(2))]),
            Ok(vec![path])
        );
        assert_eq!(
            table.set_values(vec![any(Value::Null), any(Value::U16(2))]),
            Ok(vec![])
        );
        assert_eq!(table.set_values(vec![any(Value::Null)]), Ok(vec![path]));
        assert_eq!(table.read(2, ON_OFF.raw(), 0), Ok(Value::Null));
    }

    #[test]
    fn metadata_view_sees_the_table() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let view = crate::handler::TableMetadata(std::rc::Rc::new(std::cell::RefCell::new(table)));
        let count = view.access(|node| node.endpoints.len());
        assert_eq!(count, 3);
    }

    /// The write access a node serves for `attribute` of `cluster` on endpoint `endpoint`.
    fn write_access(
        table: &Table,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Access {
        table
            .endpoints()
            .iter()
            .find(|e| e.id == endpoint.raw())
            .and_then(|e| e.cluster(cluster.raw()))
            .and_then(|c| c.attributes.iter().find(|a| a.id == attribute.raw()))
            .map(|a| a.access)
            .expect("the attribute is served")
    }

    /// Whether rs-matter lets a controller with `privilege` write an attribute with `access`.
    fn writable_with(access: Access, privilege: Privilege) -> bool {
        access.is_ok(Access::WRITE, privilege)
    }

    /// An attribute of a cluster rs-matter does not know gets its write privilege from the
    /// description: Manage for the attributes in the manage list, Operate for every other one.
    #[test]
    fn manage_list_decides_the_write_privilege_of_unknown_attributes() {
        let mut description = light(LIGHT);
        description.clusters[1].manage_writes = vec![AttributeId::new(2)];
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(description).unwrap();

        let managed = write_access(&table, LIGHT, VENDOR, AttributeId::new(2));
        assert!(!writable_with(managed, Privilege::VIEW));
        assert!(!writable_with(managed, Privilege::OPERATE));
        assert!(writable_with(managed, Privilege::MANAGE));
        assert!(writable_with(managed, Privilege::ADMIN));
        assert!(
            managed.is_ok(Access::READ, Privilege::VIEW),
            "still readable with View"
        );

        // Not in the list: Operate, as before.
        let operated = write_access(&table, LIGHT, VENDOR, AttributeId::new(1));
        assert!(!writable_with(operated, Privilege::VIEW));
        assert!(writable_with(operated, Privilege::OPERATE));
        assert!(writable_with(operated, Privilege::MANAGE));
    }

    /// The manage list is part of a cluster's shape: the same cluster with and without it gets
    /// two sets of metadata, never the cached one of the other.
    #[test]
    fn manage_list_is_part_of_the_shape() {
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT)).unwrap();
        let mut managed = light(EndpointId::new(3));
        managed.clusters[1].manage_writes = vec![AttributeId::new(1)];
        table.add(managed).unwrap();
        table.add(light(EndpointId::new(4))).unwrap();

        let attribute = AttributeId::new(1);
        assert!(writable_with(
            write_access(&table, LIGHT, VENDOR, attribute),
            Privilege::OPERATE
        ));
        assert!(!writable_with(
            write_access(&table, EndpointId::new(3), VENDOR, attribute),
            Privilege::OPERATE
        ));
        assert!(writable_with(
            write_access(&table, EndpointId::new(4), VENDOR, attribute),
            Privilege::OPERATE
        ));
    }

    /// An attribute rs-matter knows keeps rs-matter's metadata whatever the manage list says:
    /// On/Off `OnTime` is written with Operate by the specification and stays so when listed.
    #[test]
    fn known_attributes_keep_rs_matters_access() {
        let on_time = AttributeId::new(0x4001);
        let start_up = AttributeId::new(0x4003);
        let mut description = light(LIGHT);
        description.clusters[0].attributes = vec![ON_OFF_ATTRIBUTE, on_time, start_up];
        description.clusters[0].manage_writes = vec![on_time];
        description
            .initial_values
            .push((ON_OFF, on_time, Value::U16(0)));
        description
            .initial_values
            .push((ON_OFF, start_up, Value::Null));
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(description).unwrap();

        assert!(writable_with(
            write_access(&table, LIGHT, ON_OFF, on_time),
            Privilege::OPERATE
        ));
        // And `StartUpOnOff` needs Manage by rs-matter's metadata, listed or not.
        assert!(!writable_with(
            write_access(&table, LIGHT, ON_OFF, start_up),
            Privilege::OPERATE
        ));
        assert!(writable_with(
            write_access(&table, LIGHT, ON_OFF, start_up),
            Privilege::MANAGE
        ));
    }

    /// The writable attributes of the clusters the bridge serves, with the write privilege the
    /// Matter 1.6 data model gives them (`writePrivilege` in `data_model/1.6/clusters/*.xml` of
    /// <https://github.com/project-chip/connectedhomeip>), checked against the metadata
    /// rs-matter ships for those clusters. rs-matter's metadata wins over a product's manage
    /// list for the attributes it knows, so a disagreement here would let a product's list be
    /// ignored; there is none.
    #[test]
    fn rs_matters_metadata_agrees_with_the_specification() {
        const MANAGE: bool = true;
        const OPERATE: bool = false;
        let audited: &[(u32, u32, bool)] = &[
            // Identify: IdentifyTime.
            (0x0003, 0x0000, OPERATE),
            // On/Off: OnTime, OffWaitTime, StartUpOnOff.
            (0x0006, 0x4001, OPERATE),
            (0x0006, 0x4002, OPERATE),
            (0x0006, 0x4003, MANAGE),
            // Level Control: Options, OnLevel, StartUpCurrentLevel.
            (0x0008, 0x000F, OPERATE),
            (0x0008, 0x0011, OPERATE),
            (0x0008, 0x4000, MANAGE),
            // Color Control: Options, StartUpColorTemperatureMireds.
            (0x0300, 0x000F, OPERATE),
            (0x0300, 0x4010, MANAGE),
            // Window Covering: Mode.
            (0x0102, 0x0017, MANAGE),
            // Thermostat: the occupied setpoints, the setpoint limits, the dead band,
            // ControlSequenceOfOperation, SystemMode.
            (0x0201, 0x0011, OPERATE),
            (0x0201, 0x0012, OPERATE),
            (0x0201, 0x0015, MANAGE),
            (0x0201, 0x0016, MANAGE),
            (0x0201, 0x0017, MANAGE),
            (0x0201, 0x0018, MANAGE),
            (0x0201, 0x0019, MANAGE),
            (0x0201, 0x001B, MANAGE),
            (0x0201, 0x001C, MANAGE),
            // Bridged Device Basic Information: NodeLabel.
            (0x0039, 0x0005, MANAGE),
        ];
        for &(cluster, attribute, manage) in audited {
            let access = known_cluster(ClusterId::new(cluster))
                .and_then(|c| c.attributes.iter().find(|a| a.id == attribute))
                .map(|a| a.access)
                .unwrap_or_else(|| panic!("rs-matter knows {cluster:#06X}/{attribute:#06X}"));
            assert_eq!(
                writable_with(access, Privilege::OPERATE),
                !manage,
                "{cluster:#06X}/{attribute:#06X} with Operate"
            );
            assert!(
                writable_with(access, Privilege::MANAGE),
                "{cluster:#06X}/{attribute:#06X} with Manage"
            );
        }
    }

    #[test]
    fn manage_list_must_name_listed_attributes() {
        let mut description = light(LIGHT);
        description.clusters[1].manage_writes = vec![AttributeId::new(9)];
        let mut table = Table::new(AGGREGATOR, 4);
        assert!(matches!(
            table.add(description),
            Err(Error::InvalidDescription { reason, .. }) if reason.contains("not listed")
        ));
        assert!(table.add(light(LIGHT)).is_ok(), "nothing was added");
    }

    /// Zero is zero in every width: a controller's write arrives in the smallest one, a
    /// product may set any.
    #[cfg(feature = "groups")]
    #[test]
    fn identify_time_zero_of_any_width_is_not_identifying() {
        const IDENTIFY: ClusterId = ClusterId::new(0x0003);
        const IDENTIFY_TIME: AttributeId = AttributeId::new(0);
        let mut description = light(LIGHT);
        description.clusters.push(ClusterDescription {
            id: IDENTIFY,
            revision: 4,
            feature_map: 0,
            attributes: vec![IDENTIFY_TIME],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        });
        description
            .initial_values
            .push((IDENTIFY, IDENTIFY_TIME, Value::U16(0)));
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(description).expect("the light is added");

        let not = [
            Value::U8(0),
            Value::U16(0),
            Value::U32(0),
            Value::U64(0),
            Value::Null,
        ];
        let is = [
            Value::U8(1),
            Value::U16(1),
            Value::U16(u16::MAX),
            Value::U32(1),
            Value::U64(1),
        ];
        let cases = not.map(|time| (time, false));
        for (time, identifying) in cases.into_iter().chain(is.map(|time| (time, true))) {
            table.store(LIGHT, IDENTIFY, IDENTIFY_TIME, time.clone());
            assert_eq!(table.identifying(LIGHT.raw()), identifying, "{time:?}");
        }
        assert!(!table.identifying(ROOT_ID.raw()), "no Identify cluster");
    }

    #[test]
    fn known_clusters_carry_rs_matters_response_ids() {
        assert!(known_cluster(ON_OFF).is_some());
        assert!(known_cluster(bridged_device::CLUSTER).is_some());
        assert!(known_cluster(VENDOR).is_none());
    }
}

/// `IdentifyTime` as a controller writes it, between two nodes of this engine over real
/// sockets, and what `AddGroupIfIdentifying` makes of it.
#[cfg(all(test, feature = "controller", feature = "groups"))]
mod identify_over_the_wire {
    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::{
        AttributeId, AttributeWrite, ClusterDescription, ClusterId, CommandId, CommandPath,
        ConcreteAttributePath, DeviceType, DeviceTypeId, EndpointDescription, EndpointId,
        InvokeResult, PeerStatus, Value,
    };

    use crate::controller_on_rsmatter::AGGREGATOR;
    use crate::electrical_on_rsmatter::{NODE, PLUG, STEP_TIMEOUT, World};

    const ROOT: EndpointId = EndpointId::new(0);
    const IDENTIFY: ClusterId = ClusterId::new(0x0003);
    const IDENTIFY_TIME: AttributeId = AttributeId::new(0x0000);
    const GROUPS: ClusterId = ClusterId::new(0x0004);
    const VIEW_GROUP: CommandId = CommandId::new(0x01);
    const ADD_GROUP_IF_IDENTIFYING: CommandId = CommandId::new(0x05);
    const GROUP_KEY_MANAGEMENT: ClusterId = ClusterId::new(0x003F);
    const KEY_SET_WRITE: CommandId = CommandId::new(0x00);
    const GROUP_KEY_MAP: AttributeId = AttributeId::new(0x0000);
    const KEY_SET: u16 = 0x01A1;
    const FIRST: u16 = 0x0101;
    const SECOND: u16 = 0x0102;
    const SUCCESS: u64 = 0x00;
    const NOT_FOUND: u64 = 0x8B;

    fn endpoint() -> EndpointDescription {
        EndpointDescription {
            id: PLUG,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x010A),
                revision: 4,
            }],
            clusters: vec![ClusterDescription {
                id: IDENTIFY,
                revision: 4,
                feature_map: 0,
                attributes: vec![IDENTIFY_TIME],
                accepted_commands: vec![],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![],
            }],
            parent: Some(AGGREGATOR),
            initial_values: vec![(IDENTIFY, IDENTIFY_TIME, Value::U16(0))],
            tags: vec![],
            groups: true,
        }
    }

    fn invoke(
        world: &World,
        endpoint: EndpointId,
        cluster: ClusterId,
        command: CommandId,
        fields: Vec<(u64, Value)>,
    ) -> InvokeResult {
        block_on_within(
            world.controller.invoke(
                NODE,
                CommandPath::new(endpoint, cluster, command),
                Value::Struct(fields),
                None,
            ),
            STEP_TIMEOUT,
        )
        .expect("the node answers the command")
    }

    fn write(world: &World, path: ConcreteAttributePath, value: Value) {
        let results = block_on_within(
            world
                .controller
                .write(NODE, vec![AttributeWrite::new(path, value)], None),
            STEP_TIMEOUT,
        )
        .expect("the node answers the write");
        assert!(!results.is_empty());
        for result in results {
            assert_eq!(result.status, PeerStatus::SUCCESS, "{:?}", result.path);
        }
    }

    /// Writes a key set and maps the two groups of the test to it, as an administrator does:
    /// without a key no endpoint joins a group.
    fn provision(world: &World) {
        let key_set = Value::Struct(vec![
            (0, Value::U16(KEY_SET)),
            (1, Value::U8(0)),
            (2, Value::Octets(vec![0xA5; 16])),
            (3, Value::U64(1)),
            (4, Value::Null),
            (5, Value::Null),
            (6, Value::Null),
            (7, Value::Null),
            (8, Value::U8(0)),
        ]);
        let result = invoke(
            world,
            ROOT,
            GROUP_KEY_MANAGEMENT,
            KEY_SET_WRITE,
            vec![(0, key_set)],
        );
        assert!(result.is_success(), "{result:?}");
        let entries = [FIRST, SECOND]
            .map(|group| Value::Struct(vec![(1, Value::U16(group)), (2, Value::U16(KEY_SET))]));
        write(
            world,
            ConcreteAttributePath {
                endpoint: ROOT,
                cluster: GROUP_KEY_MANAGEMENT,
                attribute: GROUP_KEY_MAP,
            },
            Value::List(entries.to_vec()),
        );
    }

    fn set_identify_time(world: &World, seconds: u16) {
        write(
            world,
            ConcreteAttributePath {
                endpoint: PLUG,
                cluster: IDENTIFY,
                attribute: IDENTIFY_TIME,
            },
            Value::U16(seconds),
        );
    }

    fn add_group_if_identifying(world: &World, group: u16) {
        let fields = vec![(0, Value::U16(group)), (1, Value::Utf8(String::new()))];
        let result = invoke(world, PLUG, GROUPS, ADD_GROUP_IF_IDENTIFYING, fields);
        assert!(result.is_success(), "{result:?}");
    }

    /// The status `ViewGroup` answers: whether the endpoint is in `group`.
    fn view_group(world: &World, group: u16) -> u64 {
        let result = invoke(
            world,
            PLUG,
            GROUPS,
            VIEW_GROUP,
            vec![(0, Value::U16(group))],
        );
        let InvokeResult::Response {
            fields: Value::Struct(fields),
            ..
        } = result
        else {
            panic!("a response expected: {result:?}");
        };
        let status = fields.into_iter().find(|(tag, _)| *tag == 0);
        u64::try_from(status.expect("a status").1).expect("a number")
    }

    #[test]
    fn an_endpoint_whose_identify_time_was_written_to_zero_is_not_added() {
        let world = World::with(endpoint());
        provision(&world);

        // While it identifies itself it is added, so the command does what it says.
        set_identify_time(&world, 60);
        add_group_if_identifying(&world, FIRST);
        assert_eq!(view_group(&world, FIRST), SUCCESS);

        set_identify_time(&world, 0);
        add_group_if_identifying(&world, SECOND);
        assert_eq!(view_group(&world, SECOND), NOT_FOUND);
        world.end();
    }
}
