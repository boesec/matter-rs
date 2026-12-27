//! The Electrical Sensor of a part, as the bridge passes it on.
//!
//! A device that measures on the endpoint of one of its [parts](super::ControlledPart) (a
//! plug that reports power and energy) lists the Electrical Sensor device type there beside
//! the device type of the part, with the Power Topology cluster and the Electrical Power
//! Measurement cluster, the Electrical Energy Measurement cluster, or both. A part that is
//! bridged on serves the same on its own endpoint of the product's node. Other than the
//! [readings](super::readings), which are a handful of numbers for the adapters, the sensor
//! is the device's clusters as they are: nothing of them is a typed attribute of the
//! bridge, so they are extra clusters of the part with
//! [raw attributes](Attribute::Raw) and [raw events](DeviceEvent::Raw).
//!
//! # What is the device's, and what is not
//!
//! Everything the bridge serves in the two measurement clusters is the device's own: the
//! revision, the feature map, every attribute its `AttributeList` names (a newer one this
//! module has never heard of included) with the value the device reported, unchanged, and
//! every event. Nothing is added, converted or given a default. The events a cluster lists
//! are no attribute a device reports; they follow from its feature map and attributes, as
//! the cluster specifications say: `CumulativeEnergyMeasured` with the feature
//! `CumulativeEnergy`, `PeriodicEnergyMeasured` with `PeriodicEnergy`,
//! `MeasurementPeriodRanges` with the attribute `Ranges`.
//!
//! One cluster cannot be the device's as it is. The Power Topology says which endpoints
//! the measured power flows to, in the endpoints of the device's own node, and the part is
//! one endpoint of another node:
//!
//! | The device says | The part says | When |
//! |---|---|---|
//! | `TreeTopology`: the endpoint and those below it | the same | the endpoint has none below it |
//! | `NodeTopology`: the whole node | `TreeTopology` | the part is the only part of the device: its endpoint is all there is of that node here |
//! | `SetTopology`: the endpoints it lists | – | never: they are no endpoints of this node |
//!
//! # What is left out
//!
//! The product's node must serve what it lists correctly, so a cluster the device does not
//! serve completely is not passed on, and neither is anything in its place:
//!
//! - A measurement cluster is left out when the device did not report its revision or its
//!   feature map, when its feature map is none the cluster allows, or when the device does
//!   not list an attribute that is mandatory with its features ([`SensorCluster::required`]).
//! - The sensor as a whole is left out ([`Electrical::LeftOut`]) when the Power Topology
//!   cannot be said for the part, or when neither measurement cluster is left.
//! - When it comes to the values ([`ElectricalSensor::served`]): a mandatory attribute the
//!   device has not reported leaves its cluster out, any other one only itself.
//!
//! The part itself is not concerned: it is bridged on as its kind, as if it did not measure.
//!
//! The ids are those of the Matter 1.6 data model
//! (<https://github.com/project-chip/connectedhomeip>, `data_model/1.6`):
//! `device_types/ElectricalSensor.xml`, `clusters/PowerTopology.xml`,
//! `clusters/ElectricalPowerMeasurement.xml`, `clusters/ElectricalEnergyMeasurement.xml`.

use alloc::vec::Vec;

use matter_rs_bridge::ids::{
    device_type, electrical_energy_measurement as energy, electrical_power_measurement as power,
    power_topology,
};
use matter_rs_bridge::{Attribute, DeviceEvent};
use matter_rs_controller::NodeStructure;
use matter_rs_controller::registry::{ClusterStructure, EndpointStructure};
use matter_rs_engine::{
    AttributeId, ClusterDescription, ClusterId, DeviceType, EndpointId, EventId, Value,
};

/// Whether `value` has the shape the specification gives the attribute `attribute` of a
/// measuring cluster: a number where a number belongs, a structure or a list where one
/// belongs, a null only where the attribute may be null. A value of another shape is no
/// value of the attribute: it is not passed on, and the attribute counts as not reported.
///
/// Only the shape of the value itself is looked at, not what is inside a structure or a
/// list, and an attribute this crate does not know (of a later revision) fits whatever it
/// holds.
#[must_use]
pub fn fits(cluster: ClusterId, attribute: AttributeId, value: &Value) -> bool {
    let integer = matches!(
        value,
        Value::U8(_)
            | Value::U16(_)
            | Value::U32(_)
            | Value::U64(_)
            | Value::I8(_)
            | Value::I16(_)
            | Value::I32(_)
            | Value::I64(_)
    );
    let null = matches!(value, Value::Null);
    let list = matches!(value, Value::List(_));
    let structure = matches!(value, Value::Struct(_));
    match (cluster, attribute.raw()) {
        // PowerMode, NumberOfMeasurementTypes.
        (power::CLUSTER, 0x0000 | 0x0001) => integer,
        // Accuracy, Ranges.
        (power::CLUSTER, 0x0002 | 0x0003) => list,
        // Voltage to Frequency, PowerFactor, NeutralCurrent.
        (power::CLUSTER, 0x0004..=0x000E | 0x0011 | 0x0012) => integer || null,
        // HarmonicCurrents, HarmonicPhases.
        (power::CLUSTER, 0x000F | 0x0010) => list || null,
        // Accuracy.
        (energy::CLUSTER, 0x0000) => structure,
        // The four energies, CumulativeEnergyReset.
        (energy::CLUSTER, 0x0001..=0x0005) => structure || null,
        _ => true,
    }
}

/// What a part has of the Electrical Sensor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Electrical {
    /// The endpoint of the part does not list the device type.
    #[default]
    None,
    /// The endpoint lists it, and the part passes it on.
    Sensor(ElectricalSensor),
    /// The endpoint lists it, and it cannot be passed on; the text says why, as a sentence
    /// fragment for the operator.
    LeftOut(&'static str),
}

impl Electrical {
    /// The sensor the part passes on.
    #[must_use]
    pub const fn sensor(&self) -> Option<&ElectricalSensor> {
        match self {
            Self::Sensor(sensor) => Some(sensor),
            _ => None,
        }
    }
}

/// One cluster of an [`ElectricalSensor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorCluster {
    /// The cluster as the bridge serves it when the device has reported a value for every
    /// attribute: revision, feature map and attributes are the device's (the Power
    /// Topology's feature map is the part's, see the [module](self)).
    pub description: ClusterDescription,
    /// The listed attributes the cluster specification makes mandatory with the features
    /// of the device. Without a value for each of them the cluster is not served.
    pub required: Vec<AttributeId>,
}

/// The Electrical Sensor of a part; see the [module documentation](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElectricalSensor {
    /// The device type, with the revision the device lists.
    pub device_type: DeviceType,
    /// The clusters: the Power Topology first, then the measurement clusters in the order
    /// of their ids.
    pub clusters: Vec<SensorCluster>,
}

/// The attributes of a cluster as the device lists them, without the global ones.
fn listed(cluster: &ClusterStructure) -> Vec<AttributeId> {
    cluster
        .attributes
        .iter()
        .copied()
        .filter(|attribute| !attribute.is_global())
        .collect()
}

fn describe(
    id: ClusterId,
    revision: u16,
    feature_map: u32,
    attributes: Vec<AttributeId>,
    events: Vec<EventId>,
) -> ClusterDescription {
    ClusterDescription {
        id,
        revision,
        feature_map,
        attributes,
        accepted_commands: Vec::new(),
        generated_commands: Vec::new(),
        events,
        manage_writes: Vec::new(),
    }
}

/// A measurement cluster of the device as the bridge serves it; `None` when it cannot be
/// served correctly. `rules` says, for the feature map, whether the cluster allows it,
/// which attributes are mandatory and which events it emits.
fn measurement(
    id: ClusterId,
    endpoint: &EndpointStructure,
    rules: impl Fn(u32, &[AttributeId]) -> Option<(Vec<AttributeId>, Vec<EventId>)>,
) -> Option<SensorCluster> {
    let cluster = endpoint.clusters.get(&id)?;
    let (revision, feature_map) = (cluster.revision?, cluster.feature_map?);
    let attributes = listed(cluster);
    let (required, events) = rules(feature_map, &attributes)?;
    if !required
        .iter()
        .all(|attribute| attributes.contains(attribute))
    {
        return None;
    }
    Some(SensorCluster {
        description: describe(id, revision, feature_map, attributes, events),
        required,
    })
}

/// The rules of the Electrical Power Measurement cluster.
fn power_rules(
    features: u32,
    attributes: &[AttributeId],
) -> Option<(Vec<AttributeId>, Vec<EventId>)> {
    let has = |feature: u32| features & feature != 0;
    // Direct current, alternating current or both.
    if !has(power::FEATURE_DIRECT_CURRENT) && !has(power::FEATURE_ALTERNATING_CURRENT) {
        return None;
    }
    let mut required = alloc::vec![
        power::POWER_MODE,
        power::NUMBER_OF_MEASUREMENT_TYPES,
        power::ACCURACY,
        power::ACTIVE_POWER,
    ];
    if has(power::FEATURE_HARMONICS) {
        required.push(power::HARMONIC_CURRENTS);
    }
    if has(power::FEATURE_POWER_QUALITY) {
        required.push(power::HARMONIC_PHASES);
    }
    let events = if attributes.contains(&power::RANGES) {
        alloc::vec![power::MEASUREMENT_PERIOD_RANGES]
    } else {
        Vec::new()
    };
    Some((required, events))
}

/// The rules of the Electrical Energy Measurement cluster.
fn energy_rules(features: u32, _: &[AttributeId]) -> Option<(Vec<AttributeId>, Vec<EventId>)> {
    let has = |feature: u32| features & feature != 0;
    let (imported, exported) = (has(energy::FEATURE_IMPORTED), has(energy::FEATURE_EXPORTED));
    let (cumulative, periodic) = (
        has(energy::FEATURE_CUMULATIVE),
        has(energy::FEATURE_PERIODIC),
    );
    // Imported, exported or both; cumulative, periodic or both.
    if !(imported || exported) || !(cumulative || periodic) {
        return None;
    }
    let mut required = alloc::vec![energy::ACCURACY];
    let mut events = Vec::new();
    for (with, attribute) in [
        (imported && cumulative, energy::CUMULATIVE_ENERGY_IMPORTED),
        (exported && cumulative, energy::CUMULATIVE_ENERGY_EXPORTED),
        (imported && periodic, energy::PERIODIC_ENERGY_IMPORTED),
        (exported && periodic, energy::PERIODIC_ENERGY_EXPORTED),
    ] {
        if with {
            required.push(attribute);
        }
    }
    if cumulative {
        events.push(energy::CUMULATIVE_ENERGY_MEASURED);
    }
    if periodic {
        events.push(energy::PERIODIC_ENERGY_MEASURED);
    }
    Some((required, events))
}

/// The Power Topology of the part; why it cannot be said otherwise. See the table of the
/// [module](self).
fn topology(endpoint: &EndpointStructure, alone: bool) -> Result<SensorCluster, &'static str> {
    let cluster = endpoint
        .clusters
        .get(&power_topology::CLUSTER)
        .ok_or("the endpoint lists the Electrical Sensor without the Power Topology cluster")?;
    let (Some(revision), Some(features)) = (cluster.revision, cluster.feature_map) else {
        return Err(
            "the device did not report the revision and the features of its Power Topology",
        );
    };
    let tree = if features == power_topology::FEATURE_TREE {
        endpoint.parts.is_empty()
    } else {
        features == power_topology::FEATURE_NODE && alone
    };
    if !tree {
        return Err(
            "what its Power Topology says of the device's endpoints cannot be said of this node's",
        );
    }
    Ok(SensorCluster {
        description: describe(
            power_topology::CLUSTER,
            revision,
            power_topology::FEATURE_TREE,
            Vec::new(),
            Vec::new(),
        ),
        required: Vec::new(),
    })
}

impl Electrical {
    /// What the part on `endpoint` has of the Electrical Sensor, from the structure of its
    /// node. `alone` says that the part is the only part of the device.
    #[must_use]
    pub fn of(structure: &NodeStructure, endpoint: EndpointId, alone: bool) -> Self {
        let Some(endpoint) = structure.endpoints.get(&endpoint) else {
            return Self::None;
        };
        let Some(device_type) = endpoint
            .device_types
            .iter()
            .find(|listed| listed.id == device_type::ELECTRICAL_SENSOR.0)
        else {
            return Self::None;
        };
        let topology = match topology(endpoint, alone) {
            Ok(topology) => topology,
            Err(why) => return Self::LeftOut(why),
        };
        let mut clusters = alloc::vec![topology];
        clusters.extend(measurement(power::CLUSTER, endpoint, power_rules));
        clusters.extend(measurement(energy::CLUSTER, endpoint, energy_rules));
        if clusters.len() == 1 {
            return Self::LeftOut(
                "the device serves neither the power nor the energy measurement completely",
            );
        }
        Self::Sensor(ElectricalSensor {
            device_type: *device_type,
            clusters,
        })
    }
}

impl ElectricalSensor {
    /// The attributes of the sensor, as raw attributes of the part: every attribute of
    /// every cluster.
    pub fn attributes(&self) -> impl Iterator<Item = Attribute> + '_ {
        self.clusters.iter().flat_map(|cluster| {
            cluster
                .description
                .attributes
                .iter()
                .map(|attribute| Attribute::Raw(cluster.description.id, *attribute))
        })
    }

    /// The attribute of the sensor that is the device's attribute `attribute` of
    /// `cluster`: the one to look at again when the device reports it.
    #[must_use]
    pub fn attribute_from(&self, cluster: ClusterId, attribute: AttributeId) -> Option<Attribute> {
        self.clusters
            .iter()
            .find(|listed| listed.description.id == cluster)
            .filter(|listed| listed.description.has_attribute(attribute))
            .map(|_| Attribute::Raw(cluster, attribute))
    }

    /// The event of the bridge that an event of the device is: an event one of the
    /// clusters lists, with the fields the device gave it. `None` for every other event.
    #[must_use]
    pub fn event(
        &self,
        cluster: ClusterId,
        event: EventId,
        payload: &Value,
    ) -> Option<DeviceEvent> {
        self.clusters
            .iter()
            .find(|listed| listed.description.id == cluster)
            .filter(|listed| listed.description.has_event(event))
            .map(|_| DeviceEvent::Raw {
                cluster,
                event,
                payload: payload.clone(),
            })
    }

    /// The clusters to serve with the values that are known: `known` says whether the
    /// device has reported a value for a raw attribute of the sensor. A cluster with a
    /// mandatory attribute that is not known is left out; another attribute that is not
    /// known is left out of its cluster. `None` when neither measurement cluster is left:
    /// then the part has no sensor.
    #[must_use]
    pub fn served(&self, known: impl Fn(Attribute) -> bool) -> Option<Vec<ClusterDescription>> {
        let served: Vec<ClusterDescription> = self
            .clusters
            .iter()
            .filter(|cluster| {
                cluster
                    .required
                    .iter()
                    .all(|attribute| known(Attribute::Raw(cluster.description.id, *attribute)))
            })
            .map(|cluster| {
                let mut description = cluster.description.clone();
                description
                    .attributes
                    .retain(|attribute| known(Attribute::Raw(description.id, *attribute)));
                // `MeasurementPeriodRanges` is the event of the attribute `Ranges`.
                if description.id == power::CLUSTER && !description.has_attribute(power::RANGES) {
                    description.events.clear();
                }
                description
            })
            .collect();
        served
            .iter()
            .any(|cluster| cluster.id != power_topology::CLUSTER)
            .then_some(served)
    }
}
