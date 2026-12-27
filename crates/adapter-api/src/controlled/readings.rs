//! What a controlled device measures of the electricity that flows through it.
//!
//! A device that measures serves the Electrical Power Measurement cluster, the Electrical
//! Energy Measurement cluster, or both, on one of its endpoints: the endpoint of a plug
//! itself, or one of its own that carries nothing but the electrical sensor. Neither is a
//! device kind of the bridge, so the measurements are no [attributes](matter_rs_bridge::Attribute)
//! of a [part](super::ControlledPart). They are [`Reading`]s of a [`Meter`]: an endpoint
//! that serves at least one of them, whether it is a part or not.
//!
//! | Reading | Cluster | Attribute | Unit |
//! |---|---|---|---|
//! | [`Reading::Power`] | Electrical Power Measurement (`0x0090`) | `ActivePower` (`0x0008`) | mW |
//! | [`Reading::Voltage`] | | `Voltage` (`0x0004`) | mV |
//! | [`Reading::Current`] | | `ActiveCurrent` (`0x0005`) | mA |
//! | [`Reading::EnergyImported`] | Electrical Energy Measurement (`0x0091`) | `Energy` of `CumulativeEnergyImported` (`0x0001`) | mWh |
//! | [`Reading::EnergyExported`] | | `Energy` of `CumulativeEnergyExported` (`0x0002`) | mWh |
//!
//! The ids and types are those of the Matter 1.6 data model
//! (<https://github.com/project-chip/connectedhomeip>, `data_model/1.6/clusters`,
//! `ElectricalPowerMeasurement.xml` and `ElectricalEnergyMeasurement.xml`).
//!
//! # Values
//!
//! Every reading is a signed 64-bit integer in the unit of its cluster, or null: the device
//! says that it cannot measure right now ([`Measured`]). What a device reports is read
//! tolerantly ([`Reading::read`]): any integer that fits, null, and for the energies a
//! structure with an integer in its `Energy` field, whatever else it holds. Anything else
//! is no value: the reading is then not known, exactly as if the device had not reported
//! it. Nothing is ever filled in, bent into a range or replaced by a default.

use alloc::string::String;
use alloc::vec::Vec;

use matter_rs_controller::NodeStructure;
use matter_rs_engine::{AttributeId, ClusterId, EndpointId, Value};

/// The Electrical Power Measurement cluster.
const POWER_MEASUREMENT: ClusterId = ClusterId::new(0x0090);
/// The Electrical Energy Measurement cluster.
const ENERGY_MEASUREMENT: ClusterId = ClusterId::new(0x0091);
/// The field of an `EnergyMeasurementStruct` that holds the energy.
const ENERGY: u64 = 0;

/// What a device reports for a reading: a number in the unit of the reading, or `None`
/// when it reports null.
pub type Measured = Option<i64>;

/// One thing a device measures; see the [module documentation](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Reading {
    /// The active power, in milliwatts. Negative when the power flows out.
    Power,
    /// The voltage, in millivolts.
    Voltage,
    /// The active current, in milliamperes.
    Current,
    /// The energy taken in since the device began to count, in milliwatt hours.
    EnergyImported,
    /// The energy given out since the device began to count, in milliwatt hours.
    EnergyExported,
}

impl Reading {
    /// Every reading, in the order of the table of the [module](self).
    pub const ALL: [Self; 5] = [
        Self::Power,
        Self::Voltage,
        Self::Current,
        Self::EnergyImported,
        Self::EnergyExported,
    ];

    /// The cluster and the attribute of the device the reading is read from.
    #[must_use]
    pub const fn path(self) -> (ClusterId, AttributeId) {
        match self {
            Self::Power => (POWER_MEASUREMENT, AttributeId::new(0x0008)),
            Self::Voltage => (POWER_MEASUREMENT, AttributeId::new(0x0004)),
            Self::Current => (POWER_MEASUREMENT, AttributeId::new(0x0005)),
            Self::EnergyImported => (ENERGY_MEASUREMENT, AttributeId::new(0x0001)),
            Self::EnergyExported => (ENERGY_MEASUREMENT, AttributeId::new(0x0002)),
        }
    }

    /// The reading that is read from this attribute of a device.
    #[must_use]
    pub fn from_path(cluster: ClusterId, attribute: AttributeId) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|reading| reading.path() == (cluster, attribute))
    }

    /// Whether the reading is a count that only grows until the device resets it: the two
    /// energies. The others are the value of the moment.
    #[must_use]
    pub const fn is_cumulative(self) -> bool {
        matches!(self, Self::EnergyImported | Self::EnergyExported)
    }

    /// Reads what a device reported for the attribute of this reading. `None` for a value
    /// of another shape, which says nothing; `Some(None)` for null.
    #[must_use]
    pub fn read(self, reported: &Value) -> Option<Measured> {
        if matches!(reported, Value::Null) {
            return Some(None);
        }
        if !self.is_cumulative() {
            return integer(reported).map(Some);
        }
        let Value::Struct(fields) = reported else {
            return None;
        };
        // The first field with the tag counts; a device that sends it twice is not asked
        // which one it meant.
        let (_, energy) = fields.iter().find(|(tag, _)| *tag == ENERGY)?;
        integer(energy).map(Some)
    }
}

/// An integer of any width as a signed 64-bit one; `None` for one that does not fit and
/// for everything that is no integer.
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::U8(n) => Some(i64::from(*n)),
        Value::U16(n) => Some(i64::from(*n)),
        Value::U32(n) => Some(i64::from(*n)),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::I8(n) => Some(i64::from(*n)),
        Value::I16(n) => Some(i64::from(*n)),
        Value::I32(n) => Some(i64::from(*n)),
        Value::I64(n) => Some(*n),
        _ => None,
    }
}

/// An endpoint of a controlled device that measures: it serves at least one [`Reading`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meter {
    /// The endpoint of the device. It may be the endpoint of a
    /// [part](super::ControlledPart) (a plug that measures) or of none (an electrical
    /// sensor on an endpoint of its own).
    pub endpoint: EndpointId,
    /// The label of the endpoint, where the device gives one; as the label of a part.
    pub label: Option<String>,
    /// The readings the device serves on this endpoint, in the order of [`Reading::ALL`].
    pub readings: Vec<Reading>,
}

impl Meter {
    /// Whether the device serves the reading on this endpoint.
    #[must_use]
    pub fn has(&self, reading: Reading) -> bool {
        self.readings.contains(&reading)
    }

    /// The value of a reading of the meter, from what the device reported: `value` looks a
    /// reported value of the meter's endpoint up by cluster and attribute. `None` when the
    /// meter does not have the reading, the device has not reported it, or what it
    /// reported is no value of the reading.
    pub fn value<'v>(
        &self,
        reading: Reading,
        value: impl Fn(ClusterId, AttributeId) -> Option<&'v Value>,
    ) -> Option<Measured> {
        if !self.has(reading) {
            return None;
        }
        let (cluster, attribute) = reading.path();
        reading.read(value(cluster, attribute)?)
    }

    /// The reading of the meter that is read from the device's attribute `attribute` of
    /// `cluster`: the one to look at again when the device reports it.
    #[must_use]
    pub fn reading_from(&self, cluster: ClusterId, attribute: AttributeId) -> Option<Reading> {
        Reading::from_path(cluster, attribute).filter(|reading| self.has(*reading))
    }
}

/// The meters of a node, in ascending order of the endpoints: every endpoint that serves
/// an attribute a reading is read from. `value` looks up what the node reported; it is
/// asked for labels only.
pub fn meters<'v>(
    structure: &NodeStructure,
    value: impl Fn(EndpointId, ClusterId, AttributeId) -> Option<&'v Value>,
) -> Vec<Meter> {
    structure
        .endpoints
        .iter()
        .filter_map(|(id, endpoint)| {
            let readings: Vec<Reading> = Reading::ALL
                .into_iter()
                .filter(|reading| {
                    let (cluster, attribute) = reading.path();
                    endpoint
                        .clusters
                        .get(&cluster)
                        .is_some_and(|cluster| cluster.attributes.contains(&attribute))
                })
                .collect();
            (!readings.is_empty()).then(|| Meter {
                endpoint: *id,
                label: super::reverse::label_of(structure, *id, &value),
                readings,
            })
        })
        .collect()
}

/// Feeds an arbitrary value to the reader of every reading; for the fuzz target. Whatever
/// a device reports, reading it does not panic, and what is read is the same when it is
/// read again.
#[doc(hidden)]
pub fn fuzz_read(reported: &Value) {
    for reading in Reading::ALL {
        let read = reading.read(reported);
        assert_eq!(read, reading.read(reported));
        if matches!(reported, Value::Null) {
            assert_eq!(read, Some(None));
        }
    }
}
