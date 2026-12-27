//! From a device specification to the endpoints the engine gets.
//!
//! A device with one part becomes one endpoint that carries the part's device type and the
//! Bridged Node device type, with the Bridged Device Basic Information cluster next to the
//! part's clusters. A device with several parts becomes a Bridged Node parent endpoint (Bridged
//! Device Basic Information only) and one child endpoint per part. Children that share a kind, or
//! that have a label, get a semantic tag of the `Common Number` namespace unless the part names
//! its own tags. A device with several parts in the split layout becomes one endpoint per part,
//! each planned like a device with one part, with the part's own name and unique id.
//!
//! Every attribute of every cluster gets its initial value here: the value the adapter supplied,
//! else the value a controller wrote earlier and the bridge persisted, else the default the
//! cluster specification names. An attribute with none of the three is an error that names it.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use matter_rs_engine::{
    AttributeId, ClusterDescription, ClusterId, DeviceType, EndpointDescription, EndpointId, Kind,
    Value, bridged_device,
};

use crate::error::Error;
use crate::ids::{
    bridged_device_basic_information as bdbi, color_control, descriptor, device_type,
};
use crate::kinds::{Access, AttributeSpec, ClusterSpec, DeviceKind, Initial, following_limit};
use crate::model::{
    Attribute, DeviceKey, DeviceSpec, Features, InitialValues, MAX_PARTS, PartIndex, PartSpec,
    SemanticTag,
};
use crate::numbering::Slot;
use crate::values::Values;

/// One endpoint of a bridged device, as the bridge describes it to the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointPlan {
    /// The endpoint number.
    pub endpoint: EndpointId,
    /// The part this endpoint serves, or `None` for the parent endpoint of a composed device.
    pub part: Option<PartIndex>,
    /// The device kind of the part; `None` for the parent endpoint.
    pub kind: Option<DeviceKind>,
    /// The semantic tags of the endpoint's Descriptor `TagList`; the description the engine
    /// receives carries them, and the engine serves them.
    pub tags: Vec<SemanticTag>,
}

/// The cluster specifications the bridge builds once and every endpoint shares: the clusters
/// of each device kind with each set of part features, built when the first such part is
/// planned, and the Bridged Device Basic Information cluster of every device's top endpoint.
///
/// A specification says what a cluster looks like, not what a device reports, so it is the
/// same for every endpoint of a kind with the same features. An endpoint holds a reference;
/// only the extra clusters a device's configuration names are allocated for the endpoint
/// itself.
#[derive(Debug)]
pub(crate) struct SharedSpecs {
    kinds: BTreeMap<(DeviceKind, Features), Arc<[ClusterSpec]>>,
    bridged_device: Arc<[ClusterSpec]>,
    /// Whether the engine serves the Groups cluster: the endpoints of the kinds that owe it
    /// ask for it then.
    groups: bool,
}

impl SharedSpecs {
    pub(crate) fn new() -> Self {
        Self {
            kinds: BTreeMap::new(),
            bridged_device: Arc::from(alloc::vec![bdbi_cluster()]),
            groups: false,
        }
    }

    /// The specifications for a node whose engine serves the Groups cluster, or does not.
    pub(crate) fn with_groups(mut self, groups: bool) -> Self {
        self.groups = groups;
        self
    }

    /// The clusters of a part: those of its kind with its features, the Identify cluster
    /// first.
    pub(crate) fn part(&mut self, part: &PartSpec) -> Arc<[ClusterSpec]> {
        let features = Features::of(&part.features);
        Arc::clone(
            self.kinds
                .entry((part.kind, features))
                .or_insert_with(|| Arc::from(part.kind.clusters_with(features))),
        )
    }

    /// The Bridged Device Basic Information cluster, as a list of one.
    pub(crate) fn bridged_device(&self) -> Arc<[ClusterSpec]> {
        Arc::clone(&self.bridged_device)
    }
}

/// The clusters of one endpoint, in the order the engine lists them: those of the part's
/// kind, the extra clusters of the part, the Bridged Device Basic Information cluster.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Clusters {
    /// The clusters of the part's kind, shared with every endpoint of that kind; `None` for
    /// the parent endpoint of a composed device.
    kind: Option<Arc<[ClusterSpec]>>,
    /// The extra clusters the device's specification names for the part; empty, and without
    /// an allocation, for a part that names none.
    extra: Vec<ClusterSpec>,
    /// The Bridged Device Basic Information cluster on a device's top endpoint, shared with
    /// every device.
    device: Option<Arc<[ClusterSpec]>>,
}

impl Clusters {
    /// The clusters in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ClusterSpec> {
        shared(&self.kind)
            .iter()
            .chain(&self.extra)
            .chain(shared(&self.device))
    }

    /// The specification of a cluster.
    pub(crate) fn get(&self, cluster: ClusterId) -> Option<&ClusterSpec> {
        self.iter().find(|c| c.id == cluster)
    }

    fn len(&self) -> usize {
        self.iter().count()
    }
}

/// The clusters behind a shared reference; none when there is no reference.
fn shared(clusters: &Option<Arc<[ClusterSpec]>>) -> &[ClusterSpec] {
    clusters.as_deref().unwrap_or(&[])
}

/// An endpoint with the specifications the bridge keeps for it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedEndpoint {
    /// The public view.
    pub plan: EndpointPlan,
    /// The part value of the endpoint's slot, for storage keys.
    pub slot_part: u16,
    /// The clusters with their attribute specifications.
    pub clusters: Clusters,
    /// The features of the part; none for the parent endpoint of a composed device.
    pub features: Features,
    /// The current values.
    pub values: Values,
}

impl PlannedEndpoint {
    /// The specification of an attribute on this endpoint.
    pub(crate) fn attribute(&self, attribute: Attribute) -> Option<&AttributeSpec> {
        let (cluster, _) = attribute.path();
        self.clusters
            .get(cluster)
            .and_then(|c| c.attribute(attribute))
    }

    /// The cluster specification of a cluster on this endpoint.
    pub(crate) fn cluster(&self, cluster: ClusterId) -> Option<&ClusterSpec> {
        self.clusters.get(cluster)
    }
}

/// The endpoint numbers a device was assigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Numbers {
    /// The parent endpoint of a composed device.
    pub parent: Option<EndpointId>,
    /// One endpoint per part.
    pub parts: Vec<EndpointId>,
}

/// A source of persisted attribute values: the slot part, the attribute, the value if any.
pub(crate) type Persisted<'a> = &'a dyn Fn(u16, Attribute) -> Option<Value>;

/// What the storage holds for a device that is planned.
#[derive(Clone, Copy)]
pub(crate) struct Stored<'a> {
    /// The values controllers wrote.
    pub persisted: Persisted<'a>,
    /// The values the adapter reported last, for the attributes it adds as unknown.
    pub remembered: Persisted<'a>,
}

/// The endpoints of a device as [`plan_device`] plans them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DevicePlan {
    /// What the bridge keeps for each endpoint, the parent of a composed device first.
    pub endpoints: Vec<PlannedEndpoint>,
    /// The description the engine receives for each endpoint, in the same order. The bridge
    /// hands them over and keeps no copy: the engine is the one place that holds them.
    pub descriptions: Vec<EndpointDescription>,
    /// The required, non-nullable attributes the adapter added as unknown, each with whether
    /// a remembered value stands in its place; without one the adapter's stand-in does.
    pub unknown: Vec<(PartIndex, Attribute, bool)>,
}

/// Plans the endpoints of a device.
///
/// # Errors
///
/// [`Error::InvalidSpec`] for an inconsistent specification, [`Error::UnknownPart`] and
/// [`Error::UnknownAttribute`] for an initial value that addresses nothing,
/// [`Error::MissingInitialValue`] for a required value that is missing, [`Error::InvalidValue`]
/// for a value that does not fit its attribute.
#[cfg(test)]
pub(crate) fn plan_device(
    spec: &DeviceSpec,
    initial: &InitialValues,
    numbers: &Numbers,
    persisted: Persisted<'_>,
    specs: &mut SharedSpecs,
) -> Result<DevicePlan, Error> {
    let stored = Stored {
        persisted,
        remembered: &|_, _| None,
    };
    plan_device_with(spec, initial, numbers, stored, specs)
}

/// Plans the endpoints of a device with what the storage holds for it: the values controllers
/// wrote and the values the adapter reported last.
///
/// # Errors
///
/// As [`plan_device`].
pub(crate) fn plan_device_with(
    spec: &DeviceSpec,
    initial: &InitialValues,
    numbers: &Numbers,
    stored: Stored<'_>,
    specs: &mut SharedSpecs,
) -> Result<DevicePlan, Error> {
    validate_spec(spec, specs)?;
    debug_assert_eq!(numbers.parts.len(), spec.parts.len());
    let composed = spec.is_composed();
    let mut parts: Vec<Clusters> = spec
        .parts
        .iter()
        .map(|part| Clusters {
            kind: Some(specs.part(part)),
            extra: extra_cluster_specs(part),
            device: (!composed).then(|| specs.bridged_device()),
        })
        .collect();
    for (part, attribute, _) in initial.iter() {
        let clusters = parts.get(usize::from(part)).ok_or(Error::UnknownPart {
            key: spec.key.clone(),
            part,
        })?;
        // The Bridged Device Basic Information cluster is the bridge's: its values come from
        // the device, not from the adapter's initial values.
        let known = clusters
            .iter()
            .filter(|cluster| cluster.id != bdbi::CLUSTER)
            .any(|cluster| cluster.attribute(canonical(attribute)).is_some());
        if !known {
            return Err(Error::UnknownAttribute {
                key: spec.key.clone(),
                part,
                attribute,
            });
        }
    }

    // Exactly one endpoint per part, and the parent of a composed device.
    let count = spec.parts.len() + usize::from(numbers.parent.is_some());
    let mut plan = DevicePlan {
        endpoints: Vec::with_capacity(count),
        descriptions: Vec::with_capacity(count),
        unknown: Vec::new(),
    };
    if let Some(parent) = numbers.parent {
        let clusters = Clusters {
            kind: None,
            extra: Vec::new(),
            device: Some(specs.bridged_device()),
        };
        let values = resolve_values(
            spec,
            None,
            Slot::PARENT,
            &clusters,
            initial,
            stored,
            &mut plan.unknown,
        )?;
        plan.push(assemble(
            parent,
            None,
            None,
            Slot::PARENT,
            alloc::vec![bridged_node()],
            None,
            Vec::new(),
            clusters,
            Features::NONE,
            values,
            false,
        ));
    }
    for (index, (part, clusters)) in spec.parts.iter().zip(parts.drain(..)).enumerate() {
        // Parts are bounded by `MAX_PARTS`, so the index fits.
        let part_index = PartIndex::try_from(index).unwrap_or(PartIndex::MAX);
        // The kind, what the part carries beside it, and on a top endpoint the Bridged Node.
        let mut device_types =
            Vec::with_capacity(1 + part.device_types.len() + usize::from(!composed));
        device_types.push(part.kind.device_type());
        device_types.extend(part.device_types.iter().copied());
        if !composed {
            device_types.push(bridged_node());
        }
        let values = resolve_values(
            spec,
            Some(part_index),
            part_index,
            &clusters,
            initial,
            stored,
            &mut plan.unknown,
        )?;
        let tags = if composed {
            tags_of(spec, index)
        } else {
            Vec::new()
        };
        plan.push(assemble(
            numbers.parts[index],
            Some(part_index),
            Some(part.kind),
            part_index,
            device_types,
            numbers.parent,
            tags,
            clusters,
            Features::of(&part.features),
            values,
            specs.groups && part.kind.serves_groups(),
        ));
    }
    Ok(plan)
}

impl DevicePlan {
    fn push(&mut self, (endpoint, description): (PlannedEndpoint, EndpointDescription)) {
        self.endpoints.push(endpoint);
        self.descriptions.push(description);
    }
}

fn validate_spec(spec: &DeviceSpec, specs: &mut SharedSpecs) -> Result<(), Error> {
    let invalid = |reason: &str| Error::InvalidSpec {
        key: spec.key.clone(),
        reason: String::from(reason),
    };
    if spec.parts.is_empty() {
        return Err(invalid("a device needs at least one part"));
    }
    if spec.parts.len() > MAX_PARTS {
        return Err(invalid("a device has at most 64 parts"));
    }
    check_name(&spec.key, &spec.name)?;
    for (index, part) in spec.parts.iter().enumerate() {
        if part
            .label
            .as_ref()
            .is_some_and(|label| label.chars().count() > bdbi::MAX_LABEL_LENGTH)
        {
            return Err(Error::InvalidSpec {
                key: spec.key.clone(),
                reason: alloc::format!("the label of part {index} is longer than 32 characters"),
            });
        }
        if part
            .name
            .as_ref()
            .is_some_and(|name| name.chars().count() > bdbi::MAX_LABEL_LENGTH)
        {
            return Err(Error::InvalidSpec {
                key: spec.key.clone(),
                reason: alloc::format!("the name of part {index} is longer than 32 characters"),
            });
        }
        if let Err(reason) = part.kind.check_features(&part.features) {
            return Err(Error::InvalidSpec {
                key: spec.key.clone(),
                reason: alloc::format!("part {index} {reason}"),
            });
        }
        for (i, further) in part.device_types.iter().enumerate() {
            let reserved = further.id == part.kind.device_type().id
                || further.id == device_type::BRIDGED_NODE.0;
            if reserved {
                return Err(Error::InvalidSpec {
                    key: spec.key.clone(),
                    reason: alloc::format!(
                        "part {index} lists device type {} as a further device type, but the \
                         bridge gives it to the endpoint itself",
                        further.id
                    ),
                });
            }
            if part.device_types[..i].iter().any(|d| d.id == further.id) {
                return Err(Error::InvalidSpec {
                    key: spec.key.clone(),
                    reason: alloc::format!("part {index} lists device type {} twice", further.id),
                });
            }
        }
        let own = specs.part(part);
        for (i, extra) in part.extra_clusters.iter().enumerate() {
            let reserved = extra.id == descriptor::CLUSTER
                || extra.id == bridged_device::CLUSTER
                || own.iter().any(|cluster| cluster.id == extra.id);
            if reserved {
                return Err(Error::InvalidSpec {
                    key: spec.key.clone(),
                    reason: alloc::format!(
                        "part {index} lists cluster {} as an extra cluster, but the bridge serves it",
                        extra.id
                    ),
                });
            }
            if part.extra_clusters[..i].iter().any(|c| c.id == extra.id) {
                return Err(Error::InvalidSpec {
                    key: spec.key.clone(),
                    reason: alloc::format!("part {index} lists extra cluster {} twice", extra.id),
                });
            }
            if let Some(problem) = extra.manage_write_problem() {
                return Err(Error::InvalidSpec {
                    key: spec.key.clone(),
                    reason: alloc::format!("part {index}: {problem}"),
                });
            }
        }
    }
    Ok(())
}

/// Whether a device may have this name: the rule for a device that is added and for one that
/// gets another name.
pub(crate) fn check_name(key: &DeviceKey, name: &str) -> Result<(), Error> {
    if name.chars().count() > bdbi::MAX_LABEL_LENGTH {
        return Err(Error::InvalidSpec {
            key: key.clone(),
            reason: String::from("the name is longer than 32 characters"),
        });
    }
    Ok(())
}

/// Replaces a raw attribute that names a typed one with the typed one.
pub(crate) fn canonical(attribute: Attribute) -> Attribute {
    match attribute {
        Attribute::Raw(cluster, id) => Attribute::from_path(cluster, id),
        typed => typed,
    }
}

/// The specifications of the extra clusters of a part: every attribute raw and required.
fn extra_cluster_specs(part: &crate::model::PartSpec) -> Vec<ClusterSpec> {
    part.extra_clusters
        .iter()
        .map(|cluster| ClusterSpec {
            id: cluster.id,
            revision: cluster.revision,
            feature_map: cluster.feature_map,
            attributes: cluster
                .attributes
                .iter()
                .map(|attribute| {
                    AttributeSpec::raw(
                        Attribute::Raw(cluster.id, *attribute),
                        cluster.write_needs_manage(*attribute),
                    )
                })
                .collect(),
            commands: cluster.accepted_commands.clone(),
            events: cluster.events.clone(),
        })
        .collect()
}

fn bridged_node() -> DeviceType {
    let (id, revision) = device_type::BRIDGED_NODE;
    DeviceType { id, revision }
}

/// The Bridged Device Basic Information cluster of a device's top endpoint. Its values follow
/// from the device ([`device_value`]), so that one specification serves every device.
fn bdbi_cluster() -> ClusterSpec {
    ClusterSpec {
        id: bdbi::CLUSTER,
        revision: bdbi::REVISION,
        feature_map: 0,
        attributes: alloc::vec![
            AttributeSpec {
                attribute: Attribute::Raw(bdbi::CLUSTER, bdbi::NODE_LABEL),
                kind: Some(Kind::Utf8),
                nullable: false,
                range: None,
                initial: Initial::Device,
                access: Access::Persisted,
                manage_writes: true,
            },
            AttributeSpec {
                attribute: Attribute::Raw(bdbi::CLUSTER, bdbi::REACHABLE),
                kind: Some(Kind::Bool),
                nullable: false,
                range: None,
                initial: Initial::Device,
                access: Access::ReadOnly,
                manage_writes: false,
            },
            AttributeSpec {
                attribute: Attribute::Raw(bdbi::CLUSTER, bdbi::UNIQUE_ID),
                kind: Some(Kind::Utf8),
                nullable: false,
                range: None,
                initial: Initial::Device,
                access: Access::ReadOnly,
                manage_writes: false,
            },
        ],
        commands: Vec::new(),
        events: alloc::vec![bridged_device::REACHABLE_CHANGED],
    }
}

/// The name the specification gives a top endpoint of the device, served as its `NodeLabel`
/// unless a controller wrote one: the part's own on the endpoint of a part of a split device,
/// the device's otherwise.
pub(crate) fn top_name(spec: &DeviceSpec, part: Option<PartIndex>) -> Option<Value> {
    match part.filter(|_| spec.is_split()) {
        Some(part) => spec.part_name(part).map(Value::Utf8),
        None => Some(Value::from(spec.name.as_str())),
    }
}

/// The value of an attribute whose initial value follows from the device
/// ([`Initial::Device`]): the name as `NodeLabel`, the reachability the adapter starts with as
/// `Reachable`, the [`unique_id`] of the key as `UniqueID`. On the endpoint of a part of a
/// split device (`part` is set) the name is the part's ([`DeviceSpec::part_name`]) and the
/// unique id is [`part_unique_id`].
fn device_value(
    spec: &DeviceSpec,
    part: Option<PartIndex>,
    initial: &InitialValues,
    (cluster, attribute): (ClusterId, AttributeId),
) -> Option<Value> {
    if cluster != bdbi::CLUSTER {
        return None;
    }
    let split_part = part.filter(|_| spec.is_split());
    if attribute == bdbi::NODE_LABEL {
        top_name(spec, part)
    } else if attribute == bdbi::REACHABLE {
        Some(Value::Bool(initial.is_reachable()))
    } else if attribute == bdbi::UNIQUE_ID {
        Some(Value::Utf8(match split_part {
            Some(part) => part_unique_id(&spec.key, part),
            None => unique_id(&spec.key),
        }))
    } else {
        None
    }
}

/// The `UniqueID` of a device: the key itself when it fits the attribute (at most 32 bytes of
/// letters, digits, `-`, `_`, `.` and `:`), otherwise the 64-bit FNV-1a hash of the key as 16
/// hexadecimal digits. Both are stable for the lifetime of the key.
#[must_use]
pub fn unique_id(key: &DeviceKey) -> String {
    let text = key.as_str();
    let plain = text.len() <= bdbi::MAX_LABEL_LENGTH
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if plain {
        return String::from(text);
    }
    hex(fnv1a(0xcbf2_9ce4_8422_2325, text.as_bytes()))
}

/// The `UniqueID` of a part of a device in the [`Split`](crate::Layout::Split) layout: the
/// 64-bit FNV-1a hash of the key, a zero byte and the part's index in decimal, as 16
/// hexadecimal digits. It is stable for the lifetime of the key and the part's place in the
/// device; a key holds no zero byte, so no other key and part give the same input.
#[must_use]
pub fn part_unique_id(key: &DeviceKey, part: PartIndex) -> String {
    let hash = fnv1a(0xcbf2_9ce4_8422_2325, key.as_str().as_bytes());
    let hash = fnv1a(hash, &[0]);
    hex(fnv1a(hash, alloc::format!("{part}").as_bytes()))
}

/// Continues a 64-bit FNV-1a hash over `bytes`.
fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A hash as 16 hexadecimal digits.
fn hex(hash: u64) -> String {
    alloc::format!("{hash:016x}")
}

/// The initial value of every attribute of every cluster of an endpoint.
fn resolve_values(
    spec: &DeviceSpec,
    part: Option<PartIndex>,
    slot_part: u16,
    clusters: &Clusters,
    initial: &InitialValues,
    stored: Stored<'_>,
    unknown: &mut Vec<(PartIndex, Attribute, bool)>,
) -> Result<Values, Error> {
    // Every attribute gets exactly one value, so the vector never grows afterwards.
    let count = clusters.iter().map(|c| c.attributes.len()).sum();
    let mut values = Values::with_capacity(count);
    for cluster in clusters.iter() {
        for attribute in &cluster.attributes {
            let path = attribute.attribute.path();
            let supplied = part.and_then(|part| {
                initial
                    .iter()
                    .find(|(p, a, _)| *p == part && canonical(*a) == attribute.attribute)
                    .map(|(p, a, value)| (initial.is_unknown(p, a), value.clone()))
            });
            // A value the adapter does not know yet: null where the attribute allows it, else
            // what the adapter reported last, else the adapter's stand-in. Only for what the
            // kind requires from the adapter; an attribute of an extra cluster has no type the
            // bridge could check a remembered value against.
            let awaited = matches!(supplied, Some((true, _)))
                && attribute.initial == Initial::Required
                && attribute.kind.is_some();
            let supplied = match supplied {
                Some(_) if awaited && attribute.nullable => Some(Value::Null),
                Some((_, stand_in)) if awaited => {
                    let remembered = (stored.remembered)(slot_part, attribute.attribute)
                        .filter(|value| attribute.check(value).is_ok());
                    if let Some(part) = part {
                        unknown.push((part, attribute.attribute, remembered.is_some()));
                    }
                    Some(remembered.unwrap_or(stand_in))
                }
                Some((_, value)) => Some(value),
                None => None,
            };
            let written = if attribute.access == Access::Persisted {
                (stored.persisted)(slot_part, attribute.attribute)
            } else {
                None
            };
            let fallback = match &attribute.initial {
                Initial::Default(default) => Some(default.clone()),
                Initial::Device => device_value(spec, part, initial, path),
                Initial::Required => None,
            };
            let Some(value) = written.or(supplied).or(fallback) else {
                return Err(Error::MissingInitialValue {
                    key: spec.key.clone(),
                    part: part.unwrap_or(0),
                    attribute: attribute.attribute,
                });
            };
            let value = attribute
                .check(&value)
                .map_err(|reason| Error::InvalidValue {
                    key: spec.key.clone(),
                    part: part.unwrap_or(0),
                    attribute: attribute.attribute,
                    reason,
                })?;
            values.insert(path, value);
        }
    }
    // `CoupleColorTempToLevelMinMireds` is derived from the physical minimum.
    if let Some(min) = values
        .get(&(
            color_control::CLUSTER,
            color_control::COLOR_TEMP_PHYSICAL_MIN_MIREDS,
        ))
        .cloned()
    {
        values.insert(
            (
                color_control::CLUSTER,
                color_control::COUPLE_COLOR_TEMP_TO_LEVEL_MIN_MIREDS,
            ),
            min,
        );
    }
    // The limits a user could narrow are the absolute limits of the thermostat.
    for absolute in [
        Attribute::AbsMinHeatSetpointLimit,
        Attribute::AbsMaxHeatSetpointLimit,
        Attribute::AbsMinCoolSetpointLimit,
        Attribute::AbsMaxCoolSetpointLimit,
    ] {
        if let Some(limit) = values.get(&absolute.path()).cloned()
            && let Some(follower) = following_limit(absolute)
        {
            values.insert((absolute.path().0, follower), limit);
        }
    }
    Ok(values)
}

/// The semantic tags of a child endpoint of a composed device.
fn tags_of(spec: &DeviceSpec, index: usize) -> Vec<SemanticTag> {
    let part = &spec.parts[index];
    if !part.tags.is_empty() {
        return part.tags.clone();
    }
    let same_kind: Vec<usize> = spec
        .parts
        .iter()
        .enumerate()
        .filter(|(_, other)| other.kind == part.kind)
        .map(|(i, _)| i)
        .collect();
    if same_kind.len() < 2 && part.label.is_none() {
        return Vec::new();
    }
    let ordinal = same_kind.iter().position(|i| *i == index).unwrap_or(0) + 1;
    let tag = u8::try_from(ordinal)
        .unwrap_or(descriptor::MAX_NUMBER_TAG)
        .min(descriptor::MAX_NUMBER_TAG);
    let mut tag = SemanticTag::standard(descriptor::NAMESPACE_COMMON_NUMBER, tag);
    tag.label = part.label.clone();
    alloc::vec![tag]
}

/// A semantic tag of the bridge's model as the engine facade carries it.
fn engine_tag(tag: &SemanticTag) -> matter_rs_engine::SemanticTag {
    matter_rs_engine::SemanticTag {
        manufacturer_code: tag.manufacturer_code,
        namespace: tag.namespace,
        tag: tag.tag,
        label: tag.label.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn assemble(
    endpoint: EndpointId,
    part: Option<PartIndex>,
    kind: Option<DeviceKind>,
    slot_part: u16,
    device_types: Vec<DeviceType>,
    parent: Option<EndpointId>,
    tags: Vec<SemanticTag>,
    clusters: Clusters,
    features: Features,
    values: Values,
    groups: bool,
) -> (PlannedEndpoint, EndpointDescription) {
    let mut described = Vec::with_capacity(clusters.len());
    described.extend(clusters.iter().map(|cluster| {
        ClusterDescription {
            id: cluster.id,
            revision: cluster.revision,
            feature_map: cluster.feature_map,
            attributes: cluster
                .attributes
                .iter()
                .map(|a| a.attribute.path().1)
                .collect(),
            accepted_commands: cluster.commands.clone(),
            generated_commands: Vec::new(),
            events: cluster.events.clone(),
            manage_writes: cluster
                .attributes
                .iter()
                .filter(|a| a.manage_writes)
                .map(|a| a.attribute.path().1)
                .collect(),
        }
    }));
    let description = EndpointDescription {
        id: endpoint,
        device_types,
        clusters: described,
        parent,
        initial_values: values
            .iter()
            .map(|((cluster, attribute), value)| (*cluster, *attribute, value.clone()))
            .collect(),
        tags: tags.iter().map(engine_tag).collect(),
        groups,
    };
    let planned = PlannedEndpoint {
        plan: EndpointPlan {
            endpoint,
            part,
            kind,
            tags,
        },
        slot_part,
        clusters,
        features,
        values,
    };
    (planned, description)
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{AttributeId, ClusterDescription, ClusterId, EndpointId, Value};

    use super::{DevicePlan, Numbers, SharedSpecs, part_unique_id, plan_device, unique_id};
    use crate::error::Error;
    use crate::ids::{
        bridged_device_basic_information as bdbi, color_control, device_type, identify, on_off,
        window_covering,
    };
    use crate::kinds::DeviceKind;
    use crate::model::{
        Attribute, DeviceKey, DeviceSpec, Features, InitialValues, PartFeature, PartIndex,
        PartSpec, SemanticTag,
    };

    fn key(name: &str) -> DeviceKey {
        DeviceKey::new(name).unwrap()
    }

    fn none(_: u16, _: Attribute) -> Option<Value> {
        None
    }

    fn single(kind: DeviceKind, initial: InitialValues) -> Result<DevicePlan, Error> {
        plan_device(
            &DeviceSpec::single(key("dev"), "Device", kind),
            &initial,
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &none,
            &mut SharedSpecs::new(),
        )
    }

    #[test]
    fn single_part_device_is_one_endpoint_with_bridged_node() {
        let plan = single(
            DeviceKind::OnOffLight,
            InitialValues::new().value(Attribute::OnOff, true),
        )
        .unwrap();
        assert_eq!(plan.endpoints.len(), 1);
        assert_eq!(plan.descriptions.len(), 1);
        let light = &plan.endpoints[0];
        let description = &plan.descriptions[0];
        assert_eq!(description.id, light.plan.endpoint);
        assert_eq!(light.plan.endpoint, EndpointId::new(2));
        assert_eq!(light.plan.part, Some(0));
        assert_eq!(light.plan.kind, Some(DeviceKind::OnOffLight));
        assert!(light.plan.tags.is_empty());
        assert_eq!(description.parent, None);
        assert_eq!(
            description.device_types,
            vec![
                DeviceKind::OnOffLight.device_type(),
                matter_rs_engine::DeviceType {
                    id: device_type::BRIDGED_NODE.0,
                    revision: device_type::BRIDGED_NODE.1
                }
            ]
        );
        assert!(light.cluster(bdbi::CLUSTER).is_some());
        assert_eq!(
            light.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
            Some(&Value::from("Device"))
        );
        assert_eq!(
            light.values.get(&(bdbi::CLUSTER, bdbi::UNIQUE_ID)),
            Some(&Value::from("dev"))
        );
        assert_eq!(
            light.values.get(&Attribute::OnOff.path()),
            Some(&Value::Bool(true))
        );
        // Every listed attribute has a value and every value is listed.
        for cluster in &description.clusters {
            for attribute in &cluster.attributes {
                assert!(
                    description
                        .initial_values
                        .iter()
                        .any(|(c, a, _)| *c == cluster.id && a == attribute)
                );
            }
        }
        assert_eq!(
            description.initial_values.len(),
            description
                .clusters
                .iter()
                .map(|c| c.attributes.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn missing_required_value_names_the_attribute() {
        let error = single(
            DeviceKind::DimmableLight,
            InitialValues::new().value(Attribute::OnOff, false),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::MissingInitialValue {
                key: key("dev"),
                part: 0,
                attribute: Attribute::CurrentLevel,
            }
        );
    }

    #[test]
    fn wrong_or_unknown_values_are_rejected() {
        let error = single(
            DeviceKind::OnOffLight,
            InitialValues::new().value(Attribute::OnOff, Value::U8(1)),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidValue {
                attribute: Attribute::OnOff,
                ..
            }
        ));

        let error = single(
            DeviceKind::OnOffLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::Temperature, Value::I16(1)),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::UnknownAttribute {
                key: key("dev"),
                part: 0,
                attribute: Attribute::Temperature
            }
        );

        let error = single(
            DeviceKind::OnOffLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .with(1, Attribute::OnOff, true),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::UnknownPart {
                key: key("dev"),
                part: 1
            }
        );
    }

    #[test]
    fn raw_initial_values_address_typed_attributes_too() {
        let (cluster, attribute) = Attribute::OnOff.path();
        let endpoints = single(
            DeviceKind::OnOffLight,
            InitialValues::new().value(Attribute::Raw(cluster, attribute), true),
        )
        .unwrap()
        .endpoints;
        assert_eq!(
            endpoints[0].values.get(&(cluster, attribute)),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn persisted_values_win_over_supplied_and_defaults() {
        let persisted = |slot: u16, attribute: Attribute| {
            assert_eq!(slot, 0);
            match attribute {
                Attribute::OnLevel => Some(Value::U8(77)),
                Attribute::Raw(c, a) if (c, a) == (bdbi::CLUSTER, bdbi::NODE_LABEL) => {
                    Some(Value::from("Renamed"))
                }
                _ => None,
            }
        };
        let endpoints = plan_device(
            &DeviceSpec::single(key("dev"), "Device", DeviceKind::DimmableLight),
            &InitialValues::new()
                .value(Attribute::OnOff, false)
                .value(Attribute::CurrentLevel, Value::U8(10))
                .value(Attribute::OnLevel, Value::U8(5)),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &persisted,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints;
        let values = &endpoints[0].values;
        assert_eq!(values.get(&Attribute::OnLevel.path()), Some(&Value::U8(77)));
        assert_eq!(
            values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
            Some(&Value::from("Renamed"))
        );
        // A read-only attribute is never taken from the storage.
        assert_eq!(
            values.get(&Attribute::CurrentLevel.path()),
            Some(&Value::U8(10))
        );
    }

    #[test]
    fn couple_color_temp_follows_the_physical_minimum() {
        let endpoints = single(
            DeviceKind::ColorTemperatureLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::CurrentLevel, Value::U8(100))
                .value(Attribute::ColorTemperatureMireds, Value::U16(300))
                .value(Attribute::ColorTempPhysicalMinMireds, Value::U16(153))
                .value(Attribute::ColorTempPhysicalMaxMireds, Value::U16(500)),
        )
        .unwrap()
        .endpoints;
        assert_eq!(
            endpoints[0].values.get(&(
                color_control::CLUSTER,
                color_control::COUPLE_COLOR_TEMP_TO_LEVEL_MIN_MIREDS
            )),
            Some(&Value::U16(153))
        );
    }

    fn composed() -> DeviceSpec {
        DeviceSpec {
            layout: crate::Layout::Composed,
            key: key("strip"),
            name: String::from("Power strip"),
            parts: vec![
                PartSpec::new(DeviceKind::OnOffPlugInUnit),
                PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Lamp"),
                PartSpec::new(DeviceKind::TemperatureSensor),
                PartSpec::new(DeviceKind::ContactSensor).with_tag(SemanticTag::standard(0x08, 1)),
            ],
        }
    }

    fn composed_initial() -> InitialValues {
        InitialValues::new()
            .with(0, Attribute::OnOff, false)
            .with(1, Attribute::OnOff, true)
            .with(2, Attribute::Temperature, Value::I16(2000))
            .with(3, Attribute::StateValue, true)
    }

    #[test]
    fn composed_device_has_a_parent_and_one_child_per_part() {
        let DevicePlan {
            endpoints,
            descriptions,
            ..
        } = plan_device(
            &composed(),
            &composed_initial(),
            &Numbers {
                parent: Some(EndpointId::new(5)),
                parts: vec![
                    EndpointId::new(6),
                    EndpointId::new(7),
                    EndpointId::new(8),
                    EndpointId::new(9),
                ],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        assert_eq!(endpoints.len(), 5);
        let parent = &endpoints[0];
        assert_eq!(parent.plan.endpoint, EndpointId::new(5));
        assert_eq!(parent.plan.part, None);
        assert_eq!(parent.plan.kind, None);
        assert_eq!(descriptions.len(), 5);
        assert_eq!(descriptions[0].id, EndpointId::new(5));
        assert_eq!(descriptions[0].parent, None);
        assert_eq!(descriptions[0].device_types.len(), 1);
        assert_eq!(
            descriptions[0].device_types[0].id,
            device_type::BRIDGED_NODE.0
        );
        assert_eq!(descriptions[0].clusters.len(), 1);
        assert_eq!(descriptions[0].clusters[0].id, bdbi::CLUSTER);
        for (i, child) in endpoints[1..].iter().enumerate() {
            let description = &descriptions[i + 1];
            assert_eq!(description.id, child.plan.endpoint);
            assert_eq!(
                child.plan.endpoint,
                EndpointId::new(6 + u16::try_from(i).unwrap())
            );
            assert_eq!(child.plan.part, Some(u16::try_from(i).unwrap()));
            assert_eq!(description.parent, Some(EndpointId::new(5)));
            assert_eq!(description.device_types.len(), 1);
            assert!(child.cluster(bdbi::CLUSTER).is_none());
        }
    }

    #[test]
    fn same_kind_siblings_and_labelled_parts_get_number_tags() {
        let DevicePlan {
            endpoints,
            descriptions,
            ..
        } = plan_device(
            &composed(),
            &composed_initial(),
            &Numbers {
                parent: Some(EndpointId::new(5)),
                parts: vec![
                    EndpointId::new(6),
                    EndpointId::new(7),
                    EndpointId::new(8),
                    EndpointId::new(9),
                ],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        assert_eq!(endpoints[1].plan.tags, vec![SemanticTag::standard(0x07, 1)]);
        assert_eq!(
            endpoints[2].plan.tags,
            vec![SemanticTag::standard(0x07, 2).with_label("Lamp")]
        );
        // A lone kind without label has no tag.
        assert!(endpoints[3].plan.tags.is_empty());
        // Explicit tags are taken as given.
        assert_eq!(endpoints[4].plan.tags, vec![SemanticTag::standard(0x08, 1)]);
        // The description the engine receives carries the same tags.
        for (endpoint, description) in endpoints.iter().zip(&descriptions) {
            let expected: Vec<matter_rs_engine::SemanticTag> =
                endpoint.plan.tags.iter().map(super::engine_tag).collect();
            assert_eq!(description.tags, expected);
        }
        assert_eq!(
            descriptions[2].tags,
            vec![matter_rs_engine::SemanticTag::standard(0x07, 2).with_label("Lamp")]
        );
        assert!(descriptions[0].tags.is_empty());
    }

    #[test]
    fn invalid_specifications_are_refused() {
        let numbers = Numbers {
            parent: None,
            parts: vec![EndpointId::new(2)],
        };
        let mut spec = DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight);
        spec.parts.clear();
        assert!(matches!(
            plan_device(
                &spec,
                &InitialValues::new(),
                &numbers,
                &none,
                &mut SharedSpecs::new()
            ),
            Err(Error::InvalidSpec { reason, .. }) if reason.contains("at least one part")
        ));

        let spec = DeviceSpec::single(key("dev"), "n".repeat(33), DeviceKind::OnOffLight);
        assert!(matches!(
            plan_device(
                &spec,
                &InitialValues::new(),
                &numbers,
                &none,
                &mut SharedSpecs::new()
            ),
            Err(Error::InvalidSpec { reason, .. }) if reason.contains("32 characters")
        ));

        let on_off = ClusterDescription {
            id: Attribute::OnOff.path().0,
            revision: 6,
            feature_map: 0,
            attributes: vec![],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        };
        let mut spec = DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight);
        spec.parts[0].extra_clusters.push(on_off);
        assert!(matches!(
            plan_device(
                &spec,
                &InitialValues::new(),
                &numbers,
                &none,
                &mut SharedSpecs::new()
            ),
            Err(Error::InvalidSpec { reason, .. }) if reason.contains("bridge serves it")
        ));
    }

    /// Every cluster description of a device carries the attributes whose writes need Manage:
    /// the bridge's own clusters from their specification, an extra cluster as the adapter
    /// declared it.
    #[test]
    fn descriptions_carry_the_manage_writes() {
        let vendor = ClusterId::new(0xFFF1_FC01);
        let (managed, operated) = (AttributeId::new(1), AttributeId::new(2));
        let mut spec = DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight);
        spec.parts[0].extra_clusters.push(ClusterDescription {
            id: vendor,
            revision: 1,
            feature_map: 0,
            attributes: vec![managed, operated],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![managed],
        });
        let plan = plan_device(
            &spec,
            &InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::Raw(vendor, managed), Value::U8(1))
                .value(Attribute::Raw(vendor, operated), Value::U8(2)),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        let description = &plan.descriptions[0];
        let manage = |cluster: ClusterId| {
            description
                .cluster(cluster)
                .expect("the cluster is described")
                .manage_writes
                .clone()
        };
        assert_eq!(manage(identify::CLUSTER), vec![]);
        assert_eq!(manage(on_off::CLUSTER), vec![on_off::START_UP_ON_OFF]);
        assert_eq!(manage(bdbi::CLUSTER), vec![bdbi::NODE_LABEL]);
        assert_eq!(manage(vendor), vec![managed]);
        for cluster in &description.clusters {
            assert_eq!(cluster.manage_write_problem(), None, "{}", cluster.id);
        }

        // An extra cluster whose manage list names an attribute it does not list is refused.
        spec.parts[0].extra_clusters[0].manage_writes = vec![AttributeId::new(9)];
        assert!(matches!(
            plan_device(
                &spec,
                &InitialValues::new(),
                &Numbers {
                    parent: None,
                    parts: vec![EndpointId::new(2)],
                },
                &none,
                &mut SharedSpecs::new()
            ),
            Err(Error::InvalidSpec { reason, .. }) if reason.contains("not listed")
        ));
    }

    #[test]
    fn extra_clusters_need_raw_initial_values() {
        let vendor = ClusterId::new(0xFFF1_FC01);
        let extra = ClusterDescription {
            id: vendor,
            revision: 1,
            feature_map: 0,
            attributes: vec![AttributeId::new(0)],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        };
        let mut spec = DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight);
        spec.parts[0].extra_clusters.push(extra);
        let numbers = Numbers {
            parent: None,
            parts: vec![EndpointId::new(2)],
        };
        let error = plan_device(
            &spec,
            &InitialValues::new().value(Attribute::OnOff, true),
            &numbers,
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::MissingInitialValue {
                key: key("dev"),
                part: 0,
                attribute: Attribute::Raw(vendor, AttributeId::new(0)),
            }
        );
        let endpoints = plan_device(
            &spec,
            &InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::Raw(vendor, AttributeId::new(0)), Value::U32(9)),
            &numbers,
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints;
        assert_eq!(
            endpoints[0].values.get(&(vendor, AttributeId::new(0))),
            Some(&Value::U32(9))
        );
    }

    #[test]
    fn unique_id_is_the_key_when_it_fits_and_a_hash_otherwise() {
        assert_eq!(
            unique_id(&key("lamp-1.living:room_A")),
            "lamp-1.living:room_A"
        );
        let spaced = unique_id(&key("living room lamp"));
        assert_eq!(spaced.len(), 16);
        assert!(spaced.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(spaced, unique_id(&key("living room lamp")));
        let long = unique_id(&key(&"k".repeat(40)));
        assert_eq!(long.len(), 16);
        assert_ne!(long, spaced);
        // The hash is FNV-1a over the key's bytes; it must never change, or controllers see
        // new devices after an update.
        assert_eq!(spaced, "e99a43b6c5defbf7");
    }

    #[test]
    fn a_part_unique_id_is_a_fixed_hash_of_key_and_part() {
        // FNV-1a over the key, a zero byte and the part index in decimal.
        assert_eq!(part_unique_id(&key("strip"), 0), "29f7d4b1c7b1f969");
        assert_eq!(part_unique_id(&key("strip"), 1), "29f7d3b1c7b1f7b6");
        assert_eq!(part_unique_id(&key("strip"), 2), "29f7d2b1c7b1f603");
        // Never the id of the whole device, nor of a key that merely looks like key and part.
        assert_ne!(part_unique_id(&key("strip"), 0), unique_id(&key("strip")));
        assert_ne!(
            part_unique_id(&key("strip"), 1),
            part_unique_id(&key("strip1"), 0)
        );
        let long = part_unique_id(&key(&"k".repeat(64)), PartIndex::MAX);
        assert_eq!(long.len(), 16);
        assert!(long.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    fn split() -> DeviceSpec {
        DeviceSpec {
            layout: crate::Layout::Split,
            ..composed()
        }
    }

    fn split_numbers() -> Numbers {
        Numbers {
            parent: None,
            parts: vec![
                EndpointId::new(6),
                EndpointId::new(7),
                EndpointId::new(8),
                EndpointId::new(9),
            ],
        }
    }

    #[test]
    fn a_split_device_is_one_bridged_device_per_part_without_a_parent() {
        let mut spec = split();
        spec.parts[2] = PartSpec::new(DeviceKind::TemperatureSensor).with_name("Hall temperature");
        let DevicePlan {
            endpoints,
            descriptions,
            ..
        } = plan_device(
            &spec,
            &composed_initial().reachable(false),
            &split_numbers(),
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        assert_eq!(endpoints.len(), 4);
        assert_eq!(descriptions.len(), 4);
        let names = [
            "Power strip 1",
            "Power strip Lamp",
            "Hall temperature",
            "Power strip 4",
        ];
        for (index, (endpoint, description)) in endpoints.iter().zip(&descriptions).enumerate() {
            let part = PartIndex::try_from(index).unwrap();
            assert_eq!(endpoint.plan.part, Some(part));
            assert_eq!(endpoint.plan.endpoint, EndpointId::new(6 + part));
            assert_eq!(description.parent, None);
            assert_eq!(
                description.device_types,
                vec![
                    spec.parts[index].kind.device_type(),
                    matter_rs_engine::DeviceType {
                        id: device_type::BRIDGED_NODE.0,
                        revision: device_type::BRIDGED_NODE.1
                    }
                ]
            );
            // A device of its own carries no tags: they tell the parts of one device apart.
            assert!(endpoint.plan.tags.is_empty());
            assert_eq!(
                description.clusters.last().map(|c| c.id),
                Some(bdbi::CLUSTER)
            );
            assert_eq!(
                endpoint.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
                Some(&Value::from(names[index]))
            );
            assert_eq!(
                endpoint.values.get(&(bdbi::CLUSTER, bdbi::UNIQUE_ID)),
                Some(&Value::Utf8(part_unique_id(&spec.key, part)))
            );
            // The parts share the device's reachability.
            assert_eq!(
                endpoint.values.get(&(bdbi::CLUSTER, bdbi::REACHABLE)),
                Some(&Value::Bool(false))
            );
            // The device cluster is the one every device shares.
            assert!(endpoint.clusters.device.is_some());
        }
    }

    #[test]
    fn a_split_device_with_one_part_is_a_single_device() {
        let spec = DeviceSpec {
            layout: crate::Layout::Split,
            ..DeviceSpec::single(key("dev"), "Device", DeviceKind::OnOffLight)
        };
        assert!(!spec.is_split());
        assert_eq!(spec.endpoint_count(), 1);
        let plan = plan_device(
            &spec,
            &InitialValues::new().value(Attribute::OnOff, true),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        let light = &plan.endpoints[0];
        assert_eq!(
            light.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
            Some(&Value::from("Device"))
        );
        assert_eq!(
            light.values.get(&(bdbi::CLUSTER, bdbi::UNIQUE_ID)),
            Some(&Value::from("dev"))
        );
    }

    #[test]
    fn a_part_name_longer_than_a_label_is_refused() {
        let mut spec = split();
        spec.parts[0].name = Some("n".repeat(33));
        let error = plan_device(
            &spec,
            &composed_initial(),
            &split_numbers(),
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::InvalidSpec {
                key: key("strip"),
                reason: String::from("the name of part 0 is longer than 32 characters"),
            }
        );
    }

    #[test]
    fn a_plan_allocates_exactly_what_it_holds() {
        let plan = single(
            DeviceKind::OnOffLight,
            InitialValues::new().value(Attribute::OnOff, true),
        )
        .unwrap();
        assert_eq!(plan.endpoints.capacity(), 1);
        assert_eq!(plan.descriptions.capacity(), 1);
        let description = &plan.descriptions[0];
        assert_eq!(description.device_types.capacity(), 2);
        assert_eq!(description.clusters.capacity(), description.clusters.len());
        assert_eq!(
            description.initial_values.capacity(),
            description.initial_values.len()
        );

        let plan = plan_device(
            &composed(),
            &composed_initial(),
            &Numbers {
                parent: Some(EndpointId::new(5)),
                parts: vec![
                    EndpointId::new(6),
                    EndpointId::new(7),
                    EndpointId::new(8),
                    EndpointId::new(9),
                ],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        assert_eq!(plan.endpoints.capacity(), 5);
        assert_eq!(plan.descriptions.capacity(), 5);
        // The values of an endpoint sit in one allocation of exactly their number: one per
        // listed attribute.
        for (endpoint, description) in plan.endpoints.iter().zip(&plan.descriptions) {
            assert_eq!(endpoint.values.len(), description.initial_values.len());
            assert_eq!(endpoint.values.capacity(), endpoint.values.len());
        }
        let light = single(
            DeviceKind::ColorTemperatureLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::CurrentLevel, Value::U8(100))
                .value(Attribute::ColorTemperatureMireds, Value::U16(300))
                .value(Attribute::ColorTempPhysicalMinMireds, Value::U16(153))
                .value(Attribute::ColorTempPhysicalMaxMireds, Value::U16(500)),
        )
        .unwrap();
        assert_eq!(
            light.endpoints[0].values.capacity(),
            light.endpoints[0].values.len()
        );
        for description in &plan.descriptions {
            assert_eq!(
                description.device_types.capacity(),
                description.device_types.len()
            );
        }
    }

    fn covering(features: &[PartFeature], specs: &mut SharedSpecs) -> DevicePlan {
        let mut part = PartSpec::new(DeviceKind::WindowCovering);
        part.features = features.to_vec();
        plan_device(
            &DeviceSpec {
                layout: crate::Layout::Composed,
                key: key("blind"),
                name: String::from("Blind"),
                parts: vec![part],
            },
            &InitialValues::new(),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &none,
            specs,
        )
        .unwrap()
    }

    #[test]
    fn the_features_of_a_covering_select_its_feature_map() {
        let described = |features: &[PartFeature]| {
            let plan = covering(features, &mut SharedSpecs::new());
            assert_eq!(
                plan.descriptions[0].device_types[0],
                DeviceKind::WindowCovering.device_type()
            );
            plan.descriptions[0]
                .clusters
                .iter()
                .find(|cluster| cluster.id == window_covering::CLUSTER)
                .cloned()
                .unwrap()
        };
        let ids = |cluster: &ClusterDescription| -> Vec<u32> {
            cluster.attributes.iter().map(|id| id.raw()).collect()
        };
        let commands = |cluster: &ClusterDescription| -> Vec<u32> {
            cluster
                .accepted_commands
                .iter()
                .map(|id| id.raw())
                .collect()
        };

        // Lift only: open, close and stop.
        let lift = described(&[]);
        assert_eq!(lift.feature_map, 0x01);
        assert_eq!(ids(&lift), [0x00, 0x07, 0x0A, 0x0D, 0x17]);
        assert_eq!(commands(&lift), [0x00, 0x01, 0x02]);

        // Lift with a position.
        let aware = described(&[PartFeature::LiftPosition]);
        assert_eq!(aware.feature_map, 0x05);
        assert_eq!(ids(&aware), [0x00, 0x07, 0x0A, 0x0B, 0x0D, 0x0E, 0x17]);
        assert_eq!(commands(&aware), [0x00, 0x01, 0x02, 0x05]);

        // Lift and tilt, both with a position.
        let tilt = described(&[PartFeature::LiftPosition, PartFeature::TiltPosition]);
        assert_eq!(tilt.feature_map, 0x17);
        assert_eq!(
            ids(&tilt),
            [0x00, 0x07, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x17]
        );
        assert_eq!(commands(&tilt), [0x00, 0x01, 0x02, 0x05, 0x08]);
    }

    #[test]
    fn a_covering_starts_stopped_with_unknown_positions() {
        let plan = covering(
            &[PartFeature::LiftPosition, PartFeature::TiltPosition],
            &mut SharedSpecs::new(),
        );
        let endpoint = &plan.endpoints[0];
        for attribute in [
            Attribute::LiftPosition,
            Attribute::TiltPosition,
            Attribute::TargetLiftPosition,
            Attribute::TargetTiltPosition,
        ] {
            assert_eq!(endpoint.values.get(&attribute.path()), Some(&Value::Null));
        }
        assert_eq!(
            endpoint
                .values
                .get(&Attribute::CoveringOperationalStatus.path()),
            Some(&Value::U8(0))
        );
        // An adapter that knows the position supplies it; one without the feature cannot.
        let supplied = |features: &[PartFeature]| {
            let mut part = PartSpec::new(DeviceKind::WindowCovering);
            part.features = features.to_vec();
            plan_device(
                &DeviceSpec {
                    layout: crate::Layout::Composed,
                    key: key("blind"),
                    name: String::from("Blind"),
                    parts: vec![part],
                },
                &InitialValues::new().value(Attribute::LiftPosition, Value::U16(2500)),
                &Numbers {
                    parent: None,
                    parts: vec![EndpointId::new(2)],
                },
                &none,
                &mut SharedSpecs::new(),
            )
        };
        let plan = supplied(&[PartFeature::LiftPosition]).unwrap();
        assert_eq!(
            plan.endpoints[0]
                .values
                .get(&Attribute::LiftPosition.path()),
            Some(&Value::U16(2500))
        );
        assert!(matches!(
            supplied(&[]),
            Err(Error::UnknownAttribute {
                attribute: Attribute::LiftPosition,
                ..
            })
        ));
    }

    #[test]
    fn parts_share_a_specification_only_with_the_same_features() {
        let mut specs = SharedSpecs::new();
        let kind = |plan: &DevicePlan| plan.endpoints[0].clusters.kind.clone().unwrap();
        let plain = covering(&[], &mut specs);
        let aware = covering(&[PartFeature::LiftPosition], &mut specs);
        let again = covering(
            &[PartFeature::LiftPosition, PartFeature::LiftPosition],
            &mut specs,
        );
        assert!(!Arc::ptr_eq(&kind(&plain), &kind(&aware)));
        assert!(Arc::ptr_eq(&kind(&aware), &kind(&again)));
        assert_eq!(plain.endpoints[0].features, Features::NONE);
        assert_eq!(
            aware.endpoints[0].features,
            Features::of(&[PartFeature::LiftPosition])
        );
    }

    #[test]
    fn a_feature_of_another_kind_is_refused() {
        let error = plan_device(
            &DeviceSpec {
                layout: crate::Layout::Composed,
                key: key("lamp"),
                name: String::from("Lamp"),
                parts: vec![
                    PartSpec::new(DeviceKind::OnOffLight).with_feature(PartFeature::LiftPosition),
                ],
            },
            &InitialValues::new().value(Attribute::OnOff, true),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap_err();
        let Error::InvalidSpec { reason, .. } = error else {
            panic!("{error:?}");
        };
        assert!(reason.contains("LiftPosition"), "{reason}");
        assert!(reason.contains("on-off-light"), "{reason}");
    }

    #[test]
    fn endpoints_of_a_kind_share_one_specification() {
        let mut specs = SharedSpecs::new();
        let numbers = |endpoint: u16| Numbers {
            parent: None,
            parts: vec![EndpointId::new(endpoint)],
        };
        let plan = |name: &str, endpoint: u16, specs: &mut SharedSpecs| {
            plan_device(
                &DeviceSpec::single(key(name), name, DeviceKind::OnOffLight),
                &InitialValues::new().value(Attribute::OnOff, true),
                &numbers(endpoint),
                &none,
                specs,
            )
            .unwrap()
            .endpoints
            .remove(0)
        };
        let first = plan("first", 2, &mut specs);
        let second = plan("second", 3, &mut specs);
        // One allocation per kind and one for the cluster every device carries, whatever the
        // number of devices; nothing is allocated for the endpoint itself.
        let kind = |endpoint: &super::PlannedEndpoint| endpoint.clusters.kind.clone().unwrap();
        let device = |endpoint: &super::PlannedEndpoint| endpoint.clusters.device.clone().unwrap();
        assert!(Arc::ptr_eq(&kind(&first), &kind(&second)));
        assert!(Arc::ptr_eq(&device(&first), &device(&second)));
        assert!(Arc::ptr_eq(
            &kind(&first),
            &specs.part(&PartSpec::new(DeviceKind::OnOffLight))
        ));
        assert_eq!(first.clusters.extra.capacity(), 0);
        assert_eq!(*kind(&first), *DeviceKind::OnOffLight.clusters());
        // The shared specification carries no value of a device: each has its own.
        assert_eq!(
            first.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
            Some(&Value::from("first"))
        );
        assert_eq!(
            second.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL)),
            Some(&Value::from("second"))
        );
        assert_eq!(
            second.values.get(&(bdbi::CLUSTER, bdbi::UNIQUE_ID)),
            Some(&Value::from("second"))
        );
        assert_eq!(
            second.values.get(&(bdbi::CLUSTER, bdbi::REACHABLE)),
            Some(&Value::Bool(true))
        );
        // Another kind gets its own.
        let sensor = plan_device(
            &DeviceSpec::single(key("sensor"), "Sensor", DeviceKind::ContactSensor),
            &InitialValues::new()
                .value(Attribute::StateValue, true)
                .reachable(false),
            &numbers(4),
            &none,
            &mut specs,
        )
        .unwrap()
        .endpoints
        .remove(0);
        assert!(!Arc::ptr_eq(&kind(&first), &kind(&sensor)));
        assert_eq!(
            sensor.values.get(&(bdbi::CLUSTER, bdbi::REACHABLE)),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn only_extra_clusters_are_allocated_for_an_endpoint() {
        let vendor = ClusterId::new(0xFFF1_FC01);
        let mut spec = composed();
        spec.parts[1].extra_clusters.push(ClusterDescription {
            id: vendor,
            revision: 1,
            feature_map: 0,
            attributes: vec![AttributeId::new(0)],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        });
        let DevicePlan {
            endpoints,
            descriptions,
            ..
        } = plan_device(
            &spec,
            &composed_initial().with(1, Attribute::Raw(vendor, AttributeId::new(0)), Value::U8(1)),
            &Numbers {
                parent: Some(EndpointId::new(5)),
                parts: vec![
                    EndpointId::new(6),
                    EndpointId::new(7),
                    EndpointId::new(8),
                    EndpointId::new(9),
                ],
            },
            &none,
            &mut SharedSpecs::new(),
        )
        .unwrap();
        // The parent carries the shared device cluster only.
        assert!(endpoints[0].clusters.kind.is_none());
        assert!(endpoints[0].clusters.device.is_some());
        for (index, child) in endpoints[1..].iter().enumerate() {
            assert!(child.clusters.kind.is_some());
            assert!(child.clusters.device.is_none());
            assert_eq!(child.clusters.extra.len(), usize::from(index == 1));
        }
        // Both sockets share the kind's clusters; the extra cluster follows them in the
        // description the engine gets.
        assert!(Arc::ptr_eq(
            endpoints[1].clusters.kind.as_ref().unwrap(),
            endpoints[2].clusters.kind.as_ref().unwrap()
        ));
        let listed: Vec<ClusterId> = descriptions[2].clusters.iter().map(|c| c.id).collect();
        let mut expected: Vec<ClusterId> = DeviceKind::OnOffPlugInUnit
            .clusters()
            .iter()
            .map(|c| c.id)
            .collect();
        expected.push(vendor);
        assert_eq!(listed, expected);
        assert_eq!(descriptions[2].clusters.capacity(), listed.len());
    }

    #[test]
    fn the_adapter_cannot_supply_the_bridges_own_cluster() {
        let error = single(
            DeviceKind::OnOffLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::Raw(bdbi::CLUSTER, bdbi::NODE_LABEL), "Other"),
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::UnknownAttribute {
                key: key("dev"),
                part: 0,
                attribute: Attribute::Raw(bdbi::CLUSTER, bdbi::NODE_LABEL),
            }
        );
    }
}
