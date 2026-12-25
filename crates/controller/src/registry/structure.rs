//! The structure of a node, read from what its Descriptor clusters and the global attribute
//! lists report.
//!
//! The structure is a function of the node's values and nothing else: [`derive`] computes it
//! from the attributes of [`is_structural`] paths. It is tolerant of what a device leaves
//! out. A list that was reported is believed; where one is missing, the structure falls back
//! on what has values.
//!
//! | What | Source | Without it |
//! |---|---|---|
//! | The endpoints | Endpoint 0 and the `PartsList` of its Descriptor cluster | Every endpoint with a value |
//! | An endpoint's device types, client clusters and parts | `DeviceTypeList`, `ClientList`, `PartsList` of its Descriptor cluster | Empty |
//! | An endpoint's clusters | `ServerList` of its Descriptor cluster | Every cluster of the endpoint with a value |
//! | A cluster's attributes | Its `AttributeList` | Every attribute of the cluster with a value |
//! | A cluster's commands, features and revision | `AcceptedCommandList`, `GeneratedCommandList`, `FeatureMap`, `ClusterRevision` | Empty, unknown |
//!
//! The ids are those of the Matter Core Specification: the Descriptor cluster in "Descriptor
//! Cluster", the global attributes in "Global Elements".

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use matter_rs_engine::{
    AttributeId, ClusterId, CommandId, ConcreteAttributePath, DeviceType, DeviceTypeId, EndpointId,
    Value,
};

/// The root endpoint, whose Descriptor cluster lists every other endpoint of the node.
const ROOT: EndpointId = EndpointId::new(0);
/// The Descriptor cluster.
pub const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
/// `DeviceTypeList` of the Descriptor cluster.
pub const DEVICE_TYPE_LIST: AttributeId = AttributeId::new(0x0000);
/// `ServerList` of the Descriptor cluster.
pub const SERVER_LIST: AttributeId = AttributeId::new(0x0001);
/// `ClientList` of the Descriptor cluster.
pub const CLIENT_LIST: AttributeId = AttributeId::new(0x0002);
/// `PartsList` of the Descriptor cluster.
pub const PARTS_LIST: AttributeId = AttributeId::new(0x0003);
/// The global attribute `GeneratedCommandList`.
pub const GENERATED_COMMAND_LIST: AttributeId = AttributeId::new(0xFFF8);
/// The global attribute `AcceptedCommandList`.
pub const ACCEPTED_COMMAND_LIST: AttributeId = AttributeId::new(0xFFF9);
/// The global attribute `AttributeList`.
pub const ATTRIBUTE_LIST: AttributeId = AttributeId::new(0xFFFB);
/// The global attribute `FeatureMap`.
pub const FEATURE_MAP: AttributeId = AttributeId::new(0xFFFC);
/// The global attribute `ClusterRevision`.
pub const CLUSTER_REVISION: AttributeId = AttributeId::new(0xFFFD);

/// Whether the structure of a node is read from this attribute: the four lists of a
/// Descriptor cluster and the global attributes of any cluster that say what the cluster
/// has. These attributes are stored with the structure, at once, not with the last values.
#[must_use]
pub fn is_structural(path: &ConcreteAttributePath) -> bool {
    let attribute = path.attribute;
    attribute == GENERATED_COMMAND_LIST
        || attribute == ACCEPTED_COMMAND_LIST
        || attribute == ATTRIBUTE_LIST
        || attribute == FEATURE_MAP
        || attribute == CLUSTER_REVISION
        || (path.cluster == DESCRIPTOR
            && (attribute == DEVICE_TYPE_LIST
                || attribute == SERVER_LIST
                || attribute == CLIENT_LIST
                || attribute == PARTS_LIST))
}

/// The structure of a node: its endpoints and what is on them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NodeStructure {
    /// The endpoints by their ids.
    pub endpoints: BTreeMap<EndpointId, EndpointStructure>,
}

impl NodeStructure {
    /// Whether nothing is known about the node's structure.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }
}

/// An endpoint of a node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EndpointStructure {
    /// The device types of the endpoint.
    pub device_types: Vec<DeviceType>,
    /// The endpoints below this one (the bridged devices of an aggregator, the parts of a
    /// composed device; every other endpoint for the root endpoint).
    pub parts: Vec<EndpointId>,
    /// The clusters the endpoint is a client of.
    pub client_clusters: Vec<ClusterId>,
    /// The clusters the endpoint serves.
    pub clusters: BTreeMap<ClusterId, ClusterStructure>,
}

/// A cluster a node serves on an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClusterStructure {
    /// The attributes of the cluster, in ascending order.
    pub attributes: Vec<AttributeId>,
    /// The commands the cluster accepts.
    pub accepted_commands: Vec<CommandId>,
    /// The commands the cluster answers with.
    pub generated_commands: Vec<CommandId>,
    /// The feature map, when the device reported one.
    pub feature_map: Option<u32>,
    /// The revision of the cluster, when the device reported one.
    pub revision: Option<u16>,
}

/// The endpoints a change of structure concerns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StructureDiff {
    /// Endpoints that are new.
    pub added: Vec<EndpointId>,
    /// Endpoints that are gone.
    pub removed: Vec<EndpointId>,
    /// Endpoints that are still there with other content.
    pub changed: Vec<EndpointId>,
}

impl StructureDiff {
    /// What turns `old` into `new`.
    #[must_use]
    pub fn between(old: &NodeStructure, new: &NodeStructure) -> Self {
        let mut diff = Self::default();
        for (id, endpoint) in &new.endpoints {
            match old.endpoints.get(id) {
                None => diff.added.push(*id),
                Some(before) if before != endpoint => diff.changed.push(*id),
                Some(_) => {}
            }
        }
        diff.removed = old
            .endpoints
            .keys()
            .filter(|id| !new.endpoints.contains_key(id))
            .copied()
            .collect();
        diff
    }

    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::U8(v) => Some(u64::from(*v)),
        Value::U16(v) => Some(u64::from(*v)),
        Value::U32(v) => Some(u64::from(*v)),
        Value::U64(v) => Some(*v),
        _ => None,
    }
}

/// The ids of a list attribute, each once and in ascending order; `None` when the value is
/// no list. Items that are no ids of the wanted width are left out.
fn ids<T: TryFrom<u64> + Ord>(value: Option<&Value>) -> Option<Vec<T>> {
    let Value::List(items) = value? else {
        return None;
    };
    let ids: BTreeSet<T> = items
        .iter()
        .filter_map(unsigned)
        .filter_map(|id| T::try_from(id).ok())
        .collect();
    Some(ids.into_iter().collect())
}

/// The device types of a `DeviceTypeList`: structures with the type in field 0 and the
/// revision in field 1.
fn device_types(value: Option<&Value>) -> Vec<DeviceType> {
    let Some(Value::List(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let Value::Struct(fields) = item else {
                return None;
            };
            let field = |tag: u64| {
                fields
                    .iter()
                    .find(|(of, _)| *of == tag)
                    .and_then(|(_, value)| unsigned(value))
            };
            Some(DeviceType {
                id: DeviceTypeId::new(u32::try_from(field(0)?).ok()?),
                revision: u16::try_from(field(1)?).ok()?,
            })
        })
        .collect()
}

/// The structure the values say the node has. `value` looks a value up; `clusters` are the
/// cluster instances with at least one value, each with the ids of its attributes that have
/// one.
pub(crate) fn derive<'v>(
    value: impl Fn(EndpointId, ClusterId, AttributeId) -> Option<&'v Value>,
    clusters: &BTreeMap<(EndpointId, ClusterId), Vec<AttributeId>>,
) -> NodeStructure {
    let endpoint_ids: BTreeSet<EndpointId> = match ids::<u16>(value(ROOT, DESCRIPTOR, PARTS_LIST)) {
        Some(parts) => core::iter::once(ROOT)
            .chain(parts.into_iter().map(EndpointId::new))
            .collect(),
        None => clusters.keys().map(|(endpoint, _)| *endpoint).collect(),
    };
    let mut structure = NodeStructure::default();
    for endpoint in endpoint_ids {
        let cluster_ids: Vec<ClusterId> = match ids::<u32>(value(endpoint, DESCRIPTOR, SERVER_LIST))
        {
            Some(servers) => servers.into_iter().map(ClusterId::new).collect(),
            None => clusters
                .range((endpoint, ClusterId::new(0))..=(endpoint, ClusterId::new(u32::MAX)))
                .map(|((_, cluster), _)| *cluster)
                .collect(),
        };
        let mut content = EndpointStructure {
            device_types: device_types(value(endpoint, DESCRIPTOR, DEVICE_TYPE_LIST)),
            parts: ids::<u16>(value(endpoint, DESCRIPTOR, PARTS_LIST))
                .unwrap_or_default()
                .into_iter()
                .map(EndpointId::new)
                .collect(),
            client_clusters: ids::<u32>(value(endpoint, DESCRIPTOR, CLIENT_LIST))
                .unwrap_or_default()
                .into_iter()
                .map(ClusterId::new)
                .collect(),
            clusters: BTreeMap::new(),
        };
        for cluster in cluster_ids {
            let global = |attribute| value(endpoint, cluster, attribute);
            let commands = |attribute| -> Vec<CommandId> {
                ids::<u32>(global(attribute))
                    .unwrap_or_default()
                    .into_iter()
                    .map(CommandId::new)
                    .collect()
            };
            let attributes = match ids::<u32>(global(ATTRIBUTE_LIST)) {
                Some(listed) => listed.into_iter().map(AttributeId::new).collect(),
                None => clusters
                    .get(&(endpoint, cluster))
                    .cloned()
                    .unwrap_or_default(),
            };
            content.clusters.insert(
                cluster,
                ClusterStructure {
                    attributes,
                    accepted_commands: commands(ACCEPTED_COMMAND_LIST),
                    generated_commands: commands(GENERATED_COMMAND_LIST),
                    feature_map: global(FEATURE_MAP)
                        .and_then(unsigned)
                        .and_then(|map| u32::try_from(map).ok()),
                    revision: global(CLUSTER_REVISION)
                        .and_then(unsigned)
                        .and_then(|revision| u16::try_from(revision).ok()),
                },
            );
        }
        structure.endpoints.insert(endpoint, content);
    }
    structure
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{
        AttributeId, ClusterId, CommandId, ConcreteAttributePath, DeviceType, DeviceTypeId,
        EndpointId, Value,
    };

    use super::{
        ACCEPTED_COMMAND_LIST, ATTRIBUTE_LIST, CLIENT_LIST, CLUSTER_REVISION, DESCRIPTOR,
        DEVICE_TYPE_LIST, FEATURE_MAP, NodeStructure, PARTS_LIST, SERVER_LIST, StructureDiff,
        derive, is_structural,
    };

    type Values = BTreeMap<(EndpointId, ClusterId, AttributeId), Value>;

    fn put(
        values: &mut Values,
        endpoint: u16,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) {
        values.insert((EndpointId::new(endpoint), cluster, attribute), value);
    }

    fn list(ids: &[u32]) -> Value {
        Value::List(ids.iter().map(|id| Value::U32(*id)).collect())
    }

    fn structure_of(values: &Values) -> NodeStructure {
        let mut clusters: BTreeMap<(EndpointId, ClusterId), Vec<AttributeId>> = BTreeMap::new();
        for (endpoint, cluster, attribute) in values.keys() {
            clusters
                .entry((*endpoint, *cluster))
                .or_default()
                .push(*attribute);
        }
        derive(|e, c, a| values.get(&(e, c, a)), &clusters)
    }

    const ON_OFF: ClusterId = ClusterId::new(6);

    #[test]
    fn lists_that_were_reported_are_believed() {
        let mut values = Values::new();
        put(&mut values, 0, DESCRIPTOR, PARTS_LIST, list(&[1, 2]));
        put(&mut values, 0, DESCRIPTOR, SERVER_LIST, list(&[0x1D, 0x28]));
        put(&mut values, 1, DESCRIPTOR, SERVER_LIST, list(&[0x1D, 6]));
        put(&mut values, 1, DESCRIPTOR, CLIENT_LIST, list(&[0x1E]));
        put(&mut values, 1, DESCRIPTOR, PARTS_LIST, list(&[]));
        put(
            &mut values,
            1,
            DESCRIPTOR,
            DEVICE_TYPE_LIST,
            Value::List(vec![Value::Struct(vec![
                (0, Value::U16(0x0100)),
                (1, Value::U8(3)),
            ])]),
        );
        put(
            &mut values,
            1,
            ON_OFF,
            ATTRIBUTE_LIST,
            list(&[0, 0xFFFB, 0xFFFD]),
        );
        put(
            &mut values,
            1,
            ON_OFF,
            ACCEPTED_COMMAND_LIST,
            list(&[0, 1, 2]),
        );
        put(&mut values, 1, ON_OFF, FEATURE_MAP, Value::U8(1));
        put(&mut values, 1, ON_OFF, CLUSTER_REVISION, Value::U8(6));
        put(
            &mut values,
            1,
            ON_OFF,
            AttributeId::new(0),
            Value::Bool(true),
        );
        // A value on an endpoint the root does not list is no part of the structure.
        put(
            &mut values,
            9,
            ON_OFF,
            AttributeId::new(0),
            Value::Bool(true),
        );

        let structure = structure_of(&values);
        let endpoints: Vec<u16> = structure.endpoints.keys().map(|id| id.raw()).collect();
        assert_eq!(endpoints, [0, 1, 2]);
        let root = &structure.endpoints[&EndpointId::new(0)];
        assert_eq!(root.parts, [EndpointId::new(1), EndpointId::new(2)]);
        assert_eq!(root.clusters.len(), 2);
        let light = &structure.endpoints[&EndpointId::new(1)];
        assert_eq!(
            light.device_types,
            [DeviceType {
                id: DeviceTypeId::new(0x0100),
                revision: 3
            }]
        );
        assert_eq!(light.client_clusters, [ClusterId::new(0x1E)]);
        let on_off = &light.clusters[&ON_OFF];
        assert_eq!(
            on_off.attributes,
            [
                AttributeId::new(0),
                AttributeId::new(0xFFFB),
                AttributeId::new(0xFFFD)
            ]
        );
        assert_eq!(
            on_off.accepted_commands,
            [CommandId::new(0), CommandId::new(1), CommandId::new(2)]
        );
        assert!(on_off.generated_commands.is_empty());
        assert_eq!((on_off.feature_map, on_off.revision), (Some(1), Some(6)));
        // Listed by the root, nothing reported yet: there, and empty.
        assert_eq!(structure.endpoints[&EndpointId::new(2)], Default::default());
    }

    #[test]
    fn without_lists_the_structure_is_what_has_values() {
        let mut values = Values::new();
        put(
            &mut values,
            3,
            ON_OFF,
            AttributeId::new(0),
            Value::Bool(false),
        );
        put(
            &mut values,
            3,
            ON_OFF,
            AttributeId::new(0x4000),
            Value::Bool(false),
        );
        let structure = structure_of(&values);
        assert_eq!(structure.endpoints.len(), 1);
        let cluster = &structure.endpoints[&EndpointId::new(3)].clusters[&ON_OFF];
        assert_eq!(
            cluster.attributes,
            [AttributeId::new(0), AttributeId::new(0x4000)]
        );
        assert_eq!((cluster.feature_map, cluster.revision), (None, None));
        assert!(structure_of(&Values::new()).is_empty());
    }

    #[test]
    fn values_of_the_wrong_shape_are_left_out_not_believed() {
        let mut values = Values::new();
        put(
            &mut values,
            0,
            DESCRIPTOR,
            PARTS_LIST,
            Value::Utf8("no list".into()),
        );
        put(
            &mut values,
            0,
            DESCRIPTOR,
            SERVER_LIST,
            Value::List(vec![Value::U8(0x1D), Value::Bool(true), Value::I8(-1)]),
        );
        put(
            &mut values,
            0,
            DESCRIPTOR,
            DEVICE_TYPE_LIST,
            Value::List(vec![
                Value::U8(1),
                Value::Struct(vec![(0, Value::U8(0x16))]),
                Value::Struct(vec![(0, Value::U8(0x16)), (1, Value::U32(70_000))]),
            ]),
        );
        put(
            &mut values,
            0,
            DESCRIPTOR,
            FEATURE_MAP,
            Value::Utf8("map".into()),
        );
        let structure = structure_of(&values);
        let root = &structure.endpoints[&EndpointId::new(0)];
        assert!(root.parts.is_empty());
        assert!(root.device_types.is_empty());
        assert_eq!(root.clusters.len(), 1);
        assert_eq!(root.clusters[&DESCRIPTOR].feature_map, None);
    }

    #[test]
    fn a_diff_names_added_removed_and_changed_endpoints() {
        let mut values = Values::new();
        put(&mut values, 0, DESCRIPTOR, PARTS_LIST, list(&[1, 2]));
        put(&mut values, 1, DESCRIPTOR, SERVER_LIST, list(&[6]));
        let old = structure_of(&values);
        put(&mut values, 0, DESCRIPTOR, PARTS_LIST, list(&[1, 3]));
        put(&mut values, 1, DESCRIPTOR, SERVER_LIST, list(&[6, 8]));
        let new = structure_of(&values);
        let diff = StructureDiff::between(&old, &new);
        assert_eq!(diff.added, [EndpointId::new(3)]);
        assert_eq!(diff.removed, [EndpointId::new(2)]);
        // The root's parts changed, and endpoint 1 got a cluster.
        assert_eq!(diff.changed, [EndpointId::new(0), EndpointId::new(1)]);
        assert!(StructureDiff::between(&new, &new).is_empty());
    }

    #[test]
    fn structural_attributes_are_the_descriptor_lists_and_the_global_lists() {
        let path = |cluster: ClusterId, attribute: u32| {
            ConcreteAttributePath::new(EndpointId::new(1), cluster, AttributeId::new(attribute))
        };
        for attribute in 0..=3 {
            assert!(is_structural(&path(DESCRIPTOR, attribute)));
            assert!(!is_structural(&path(ON_OFF, attribute)));
        }
        for attribute in [0xFFF8, 0xFFF9, 0xFFFB, 0xFFFC, 0xFFFD] {
            assert!(is_structural(&path(ON_OFF, attribute)));
        }
        // The deprecated event list is a value like any other.
        assert!(!is_structural(&path(ON_OFF, 0xFFFA)));
        assert!(!is_structural(&path(DESCRIPTOR, 4)));
    }
}
