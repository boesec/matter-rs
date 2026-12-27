//! The device kinds the bridge serves and the clusters each kind requires.
//!
//! Every kind is one device type of the Matter 1.6 device library with the server clusters that
//! library makes mandatory, read from the `data_model/1.6` directory of
//! <https://github.com/project-chip/connectedhomeip> (`device_types/*.xml` for the device type
//! ids, revisions and cluster requirements; `clusters/*.xml` for the attributes, their defaults,
//! commands and events). The Groups cluster, mandatory for the lights and the plug-in unit, is
//! the engine's: the bridge asks for it on those endpoints when the engine serves groups (see
//! [`DeviceKind::serves_groups`]) and keeps no group table itself. One mandatory cluster is left
//! out on purpose: Scenes Management needs a scene table inside the engine, which the engine
//! facade does not offer, and no ecosystem requires it of bridged devices.
//!
//! Every attribute a kind lists has either a default the cluster specification names or is
//! required from the adapter when the device is added; the bridge invents no value. The tables
//! below say which is which.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use matter_rs_engine::{AttributeId, ClusterId, CommandId, DeviceType, EventId, Kind, Value};

use crate::ids::{
    boolean_state, color_control, device_type, identify, illuminance_measurement, level_control,
    occupancy_sensing, on_off, pressure_measurement, relative_humidity_measurement, switch,
    temperature_measurement, thermostat, window_covering,
};
use crate::model::{Attribute, Features, PartFeature};

/// A kind of bridged device: a device type with its mandatory clusters.
///
/// | Kind | Device type | Clusters besides Identify | Required from the adapter |
/// |---|---|---|---|
/// | [`OnOffLight`](Self::OnOffLight) | On/Off Light `0x0100` rev 3 | On/Off (Lighting) | `OnOff` |
/// | [`DimmableLight`](Self::DimmableLight) | Dimmable Light `0x0101` rev 3 | On/Off, Level Control (`OnOff`, Lighting) | `OnOff`, `CurrentLevel` |
/// | [`ColorTemperatureLight`](Self::ColorTemperatureLight) | Color Temperature Light `0x010C` rev 4 | On/Off, Level Control, Color Control (CT) | `OnOff`, `CurrentLevel`, `ColorTemperatureMireds`, `ColorTempPhysicalMinMireds`, `ColorTempPhysicalMaxMireds` |
/// | [`ExtendedColorLight`](Self::ExtendedColorLight) | Extended Color Light `0x010D` rev 4 | On/Off, Level Control, Color Control (HS, XY, CT) | as the colour temperature light |
/// | [`OnOffPlugInUnit`](Self::OnOffPlugInUnit) | On/Off Plug-in Unit `0x010A` rev 4 | On/Off (Lighting) | `OnOff` |
/// | [`ContactSensor`](Self::ContactSensor) | Contact Sensor `0x0015` rev 2 | Boolean State | `StateValue` |
/// | [`TemperatureSensor`](Self::TemperatureSensor) | Temperature Sensor `0x0302` rev 3 | Temperature Measurement | `Temperature` |
/// | [`HumiditySensor`](Self::HumiditySensor) | Humidity Sensor `0x0307` rev 3 | Relative Humidity Measurement | `Humidity` |
/// | [`PressureSensor`](Self::PressureSensor) | Pressure Sensor `0x0305` rev 3 | Pressure Measurement | `Pressure` |
/// | [`LightSensor`](Self::LightSensor) | Light Sensor `0x0106` rev 4 | Illuminance Measurement | `Illuminance` |
/// | [`OccupancySensor`](Self::OccupancySensor) | Occupancy Sensor `0x0107` rev 4 | Occupancy Sensing (Other) | `Occupancy` |
/// | [`GenericSwitch`](Self::GenericSwitch) | Generic Switch `0x000F` rev 3 | Switch (momentary; more by the part's features) | none |
/// | [`WindowCovering`](Self::WindowCovering) | Window Covering `0x0202` rev 6 | Window Covering (Lift; more by the part's features) | none |
///
/// A window covering always opens, closes and stops. What else it serves follows from the
/// [features](PartFeature) of its part:
///
/// | Part feature | Cluster features | Attributes | Commands |
/// |---|---|---|---|
/// | none | Lift | `OperationalStatus` | `UpOrOpen`, `DownOrClose`, `StopMotion` |
/// | [`LiftPosition`](PartFeature::LiftPosition) | and `PositionAwareLift` | and the current and the target lift position | and `GoToLiftPercentage` |
/// | [`TiltPosition`](PartFeature::TiltPosition) | and Tilt, `PositionAwareTilt` | and the current and the target tilt position | and `GoToTiltPercentage` |
/// | [`MovementReports`](PartFeature::MovementReports) | – | `OperationalStatus` comes from the adapter | – |
/// | [`Thermostat`](Self::Thermostat) | Thermostat `0x0301` rev 6 | Thermostat (Heating, Cooling, `AutoMode` by the part's features) | `LocalTemperature`, `SystemMode`, and what the features add |
///
/// A thermostat heats, cools or both, as the [features](PartFeature) of its part say; at least
/// one of the two is required:
///
/// | Part feature | Cluster features | Attributes | Required from the adapter |
/// |---|---|---|---|
/// | [`Heating`](PartFeature::Heating) | Heating | `OccupiedHeatingSetpoint`, the four heating limits | the setpoint, `AbsMinHeatSetpointLimit`, `AbsMaxHeatSetpointLimit` |
/// | [`Cooling`](PartFeature::Cooling) | Cooling | `OccupiedCoolingSetpoint`, the four cooling limits | the setpoint, `AbsMinCoolSetpointLimit`, `AbsMaxCoolSetpointLimit` |
/// | [`AutoMode`](PartFeature::AutoMode) | `AutoMode` | `MinSetpointDeadBand` | the dead band |
/// | [`RunningState`](PartFeature::RunningState) | – | `ThermostatRunningState` | the running state |
/// | [`SystemModeOff`](PartFeature::SystemModeOff), [`SystemModeHeat`](PartFeature::SystemModeHeat), [`SystemModeCool`](PartFeature::SystemModeCool) | – | – (a controller may write that `SystemMode`) | – |
///
/// `ControlSequenceOfOperation` says what the thermostat can do and follows from the features:
/// heating only, cooling only, or cooling and heating. The command `SetpointRaiseLower` is
/// always there.
///
/// A generic switch always reports the start of a press. What else it reports follows from
/// the [features](PartFeature) of its part; a long press and a multi-press need the release,
/// as the Switch cluster prescribes:
///
/// | Part feature | Cluster features | Attributes | Events |
/// |---|---|---|---|
/// | none | `MomentarySwitch` | `NumberOfPositions`, `CurrentPosition` | `InitialPress` |
/// | [`SwitchRelease`](PartFeature::SwitchRelease) | and `MomentarySwitchRelease` | – | and `ShortRelease` |
/// | [`SwitchLongPress`](PartFeature::SwitchLongPress) | and `MomentarySwitchLongPress` | – | and `LongPress`, `LongRelease` |
/// | [`SwitchMultiPress`](PartFeature::SwitchMultiPress) | and `MomentarySwitchMultiPress` | and `MultiPressMax` | and `MultiPressOngoing`, `MultiPressComplete` |
///
/// Every kind also serves the Identify cluster (`IdentifyTime` 0, `IdentifyType` none), and the
/// top endpoint of every device carries the Bridged Node device type with the Bridged Device
/// Basic Information cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DeviceKind {
    /// A light that is on or off.
    OnOffLight,
    /// A light with a brightness level.
    DimmableLight,
    /// A dimmable light with an adjustable colour temperature.
    ColorTemperatureLight,
    /// A dimmable light with colour (hue and saturation, x and y) and colour temperature.
    ExtendedColorLight,
    /// A mains socket that is on or off.
    OnOffPlugInUnit,
    /// A sensor with a boolean state, such as a door or window contact.
    ContactSensor,
    /// A temperature sensor.
    TemperatureSensor,
    /// A relative humidity sensor.
    HumiditySensor,
    /// A pressure sensor.
    PressureSensor,
    /// An illuminance sensor.
    LightSensor,
    /// An occupancy sensor; its sensing modality is reported as "other" unless the adapter
    /// supplies the sensor type attributes.
    OccupancySensor,
    /// A momentary switch with two positions that reports its presses as events (see
    /// [`DeviceEvent`](crate::DeviceEvent)): the start of every press, and with the
    /// [features](PartFeature) of its part its releases, long presses and multi-presses.
    GenericSwitch,
    /// A roller shutter, blind, curtain or awning: it opens, closes and stops, and with the
    /// [features](PartFeature) of its part it reports and takes a lift and a tilt position.
    /// Positions are hundredths of a percent, `0` fully open and `10000` fully closed.
    WindowCovering,
    /// A room thermostat, radiator valve or air conditioner: it measures a temperature and
    /// heats, cools or both to a setpoint, as the [features](PartFeature) of its part say.
    /// Temperatures are hundredths of a degree Celsius.
    Thermostat,
}

impl DeviceKind {
    /// Every kind, in the order of the table.
    pub const ALL: [Self; 14] = [
        Self::OnOffLight,
        Self::DimmableLight,
        Self::ColorTemperatureLight,
        Self::ExtendedColorLight,
        Self::OnOffPlugInUnit,
        Self::ContactSensor,
        Self::TemperatureSensor,
        Self::HumiditySensor,
        Self::PressureSensor,
        Self::LightSensor,
        Self::OccupancySensor,
        Self::GenericSwitch,
        Self::WindowCovering,
        Self::Thermostat,
    ];

    /// Whether an endpoint of the kind serves the Groups cluster where the engine has groups.
    ///
    /// The device library makes the cluster mandatory for the lights and the plug-in unit. For
    /// the window covering and the thermostat it is owed only by a device that is active in
    /// groups, which a bridged one is not asked to be; sensors and switches have none.
    #[must_use]
    pub const fn serves_groups(self) -> bool {
        matches!(
            self,
            Self::OnOffLight
                | Self::DimmableLight
                | Self::ColorTemperatureLight
                | Self::ExtendedColorLight
                | Self::OnOffPlugInUnit
        )
    }

    /// The device type and revision of the kind.
    #[must_use]
    pub const fn device_type(self) -> DeviceType {
        let (id, revision) = match self {
            Self::OnOffLight => device_type::ON_OFF_LIGHT,
            Self::DimmableLight => device_type::DIMMABLE_LIGHT,
            Self::ColorTemperatureLight => device_type::COLOR_TEMPERATURE_LIGHT,
            Self::ExtendedColorLight => device_type::EXTENDED_COLOR_LIGHT,
            Self::OnOffPlugInUnit => device_type::ON_OFF_PLUG_IN_UNIT,
            Self::ContactSensor => device_type::CONTACT_SENSOR,
            Self::TemperatureSensor => device_type::TEMPERATURE_SENSOR,
            Self::HumiditySensor => device_type::HUMIDITY_SENSOR,
            Self::PressureSensor => device_type::PRESSURE_SENSOR,
            Self::LightSensor => device_type::LIGHT_SENSOR,
            Self::OccupancySensor => device_type::OCCUPANCY_SENSOR,
            Self::GenericSwitch => device_type::GENERIC_SWITCH,
            Self::WindowCovering => device_type::WINDOW_COVERING,
            Self::Thermostat => device_type::THERMOSTAT,
        };
        DeviceType { id, revision }
    }

    /// The kebab-case name of the kind, as a configuration would spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OnOffLight => "on-off-light",
            Self::DimmableLight => "dimmable-light",
            Self::ColorTemperatureLight => "color-temperature-light",
            Self::ExtendedColorLight => "extended-color-light",
            Self::OnOffPlugInUnit => "on-off-plug-in-unit",
            Self::ContactSensor => "contact-sensor",
            Self::TemperatureSensor => "temperature-sensor",
            Self::HumiditySensor => "humidity-sensor",
            Self::PressureSensor => "pressure-sensor",
            Self::LightSensor => "light-sensor",
            Self::OccupancySensor => "occupancy-sensor",
            Self::GenericSwitch => "generic-switch",
            Self::WindowCovering => "window-covering",
            Self::Thermostat => "thermostat",
        }
    }

    /// The kind with this [`name`](Self::name).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// Whether a part of this kind can have the feature.
    #[must_use]
    pub const fn has_feature(self, feature: PartFeature) -> bool {
        match feature {
            PartFeature::LiftPosition
            | PartFeature::TiltPosition
            | PartFeature::MovementReports => matches!(self, Self::WindowCovering),
            PartFeature::Heating
            | PartFeature::Cooling
            | PartFeature::AutoMode
            | PartFeature::RunningState
            | PartFeature::SystemModeOff
            | PartFeature::SystemModeHeat
            | PartFeature::SystemModeCool => matches!(self, Self::Thermostat),
            PartFeature::SwitchRelease
            | PartFeature::SwitchLongPress
            | PartFeature::SwitchMultiPress => matches!(self, Self::GenericSwitch),
        }
    }

    /// Checks that the features of a part of this kind fit each other.
    ///
    /// # Errors
    ///
    /// What is wrong, as a sentence fragment: a feature the kind does not have, a thermostat
    /// that neither heats nor cools, a feature without the one it needs.
    pub fn check_features(self, features: &[PartFeature]) -> Result<(), String> {
        if let Some(feature) = features.iter().find(|feature| !self.has_feature(**feature)) {
            return Err(alloc::format!(
                "names the feature {feature:?}, which its kind `{}` does not have",
                self.name()
            ));
        }
        let set = Features::of(features);
        if self == Self::GenericSwitch {
            // The Switch cluster allows a long press and a multi-press only on a switch that
            // reports its releases (the conformance of `MSL` and `MSM`).
            let release = set.has(PartFeature::SwitchRelease);
            for feature in [PartFeature::SwitchLongPress, PartFeature::SwitchMultiPress] {
                if set.has(feature) && !release {
                    return Err(alloc::format!(
                        "names the feature {feature:?}, which needs SwitchRelease"
                    ));
                }
            }
            return Ok(());
        }
        if self != Self::Thermostat {
            return Ok(());
        }
        let heating = set.has(PartFeature::Heating);
        let cooling = set.has(PartFeature::Cooling);
        if !heating && !cooling {
            return Err(String::from(
                "is a thermostat that neither heats nor cools: it needs the feature Heating, \
                 Cooling or both",
            ));
        }
        for (feature, needs, has) in [
            (PartFeature::SystemModeHeat, "Heating", heating),
            (PartFeature::SystemModeCool, "Cooling", cooling),
            (
                PartFeature::AutoMode,
                "Heating and Cooling",
                heating && cooling,
            ),
        ] {
            if set.has(feature) && !has {
                return Err(alloc::format!(
                    "names the feature {feature:?}, which needs {needs}"
                ));
            }
        }
        Ok(())
    }

    /// The attributes an adapter must supply when it adds a device of this kind, whatever the
    /// features of its part; see [`required_attributes_with`](Self::required_attributes_with).
    #[must_use]
    pub fn required_attributes(self) -> Vec<Attribute> {
        self.required_attributes_with(&[])
    }

    /// The attributes an adapter must supply when it adds a part of this kind with these
    /// features.
    #[must_use]
    pub fn required_attributes_with(self, features: &[PartFeature]) -> Vec<Attribute> {
        self.clusters_with(Features::of(features))
            .iter()
            .flat_map(|cluster| cluster.attributes.iter())
            .filter(|attribute| matches!(attribute.initial, Initial::Required))
            .map(|attribute| attribute.attribute)
            .collect()
    }

    /// The typed attributes a part of this kind with these features serves, the ones the
    /// kind has a default for included: what [`DeviceHandle::set`](crate::DeviceHandle::set)
    /// takes for such a part. The attributes of the Identify cluster and the untyped ones
    /// the bridge fills in itself are left out.
    #[must_use]
    pub fn attributes_with(self, features: &[PartFeature]) -> Vec<Attribute> {
        self.clusters_with(Features::of(features))
            .iter()
            .skip(1)
            .flat_map(|cluster| cluster.attributes.iter())
            .map(|attribute| attribute.attribute)
            .filter(|attribute| !matches!(attribute, Attribute::Raw(..)))
            .collect()
    }

    /// The clusters of the kind without any part feature, the Identify cluster first.
    #[cfg(test)]
    pub(crate) fn clusters(self) -> Vec<ClusterSpec> {
        self.clusters_with(Features::NONE)
    }

    /// The clusters of a part of this kind with these features, the Identify cluster first.
    pub(crate) fn clusters_with(self, features: Features) -> Vec<ClusterSpec> {
        let mut clusters = vec![identify_cluster()];
        match self {
            Self::OnOffLight | Self::OnOffPlugInUnit => clusters.push(on_off_cluster()),
            Self::DimmableLight => {
                clusters.push(on_off_cluster());
                clusters.push(level_control_cluster());
            }
            Self::ColorTemperatureLight => {
                clusters.push(on_off_cluster());
                clusters.push(level_control_cluster());
                clusters.push(color_control_cluster(
                    color_control::FEATURE_COLOR_TEMPERATURE,
                ));
            }
            Self::ExtendedColorLight => {
                clusters.push(on_off_cluster());
                clusters.push(level_control_cluster());
                clusters.push(color_control_cluster(
                    color_control::FEATURE_HUE_SATURATION
                        | color_control::FEATURE_XY
                        | color_control::FEATURE_COLOR_TEMPERATURE,
                ));
            }
            Self::ContactSensor => clusters.push(boolean_state_cluster()),
            Self::TemperatureSensor => clusters.push(temperature_cluster()),
            Self::HumiditySensor => clusters.push(humidity_cluster()),
            Self::PressureSensor => clusters.push(pressure_cluster()),
            Self::LightSensor => clusters.push(illuminance_cluster()),
            Self::OccupancySensor => clusters.push(occupancy_cluster()),
            Self::GenericSwitch => clusters.push(switch_cluster(features)),
            Self::WindowCovering => clusters.push(window_covering_cluster(features)),
            Self::Thermostat => clusters.push(thermostat_cluster(features)),
        }
        clusters
    }
}

/// Where the initial value of an attribute comes from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Initial {
    /// The default the cluster specification names.
    Default(Value),
    /// The adapter supplies it when the device is added.
    Required,
    /// It follows from the device itself: its name, its key, whether it is reachable. The
    /// specification is the same for every device, so that all of them share it.
    Device,
}

/// Whether and how a controller may write the attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// Read-only for controllers; the adapter sets it.
    ReadOnly,
    /// Writable; the bridge keeps the written value while it runs.
    Writable,
    /// Writable; the bridge keeps the written value across restarts.
    Persisted,
}

/// One attribute a kind serves: its type, range, initial value and access.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AttributeSpec {
    /// The attribute.
    pub attribute: Attribute,
    /// The value kind; `None` for an attribute of an extra cluster, whose type the bridge does
    /// not know.
    pub kind: Option<Kind>,
    /// Whether null is a valid value.
    pub nullable: bool,
    /// The inclusive range of an integer attribute.
    pub range: Option<(i64, i64)>,
    /// The initial value.
    pub initial: Initial,
    /// The access controllers have.
    pub access: Access,
    /// Whether a controller needs the Manage privilege to write it (`writePrivilege="manage"`
    /// in the cluster's 1.6 data model definition) instead of Operate. Set for every such
    /// attribute the bridge serves, read-only ones included: the privilege is checked before
    /// the bridge decides whether a write is supported.
    pub manage_writes: bool,
}

impl AttributeSpec {
    const fn new(attribute: Attribute, kind: Kind, initial: Initial, access: Access) -> Self {
        Self {
            attribute,
            kind: Some(kind),
            nullable: false,
            range: None,
            initial,
            access,
            manage_writes: false,
        }
    }

    /// Marks the attribute as written with the Manage privilege.
    const fn manage_writes(mut self) -> Self {
        self.manage_writes = true;
        self
    }

    const fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    const fn range(mut self, min: i64, max: i64) -> Self {
        self.range = Some((min, max));
        self
    }

    /// An attribute of an extra cluster: any kind, every value accepted, written values go to
    /// the adapter; written with Manage when the adapter says so.
    pub(crate) const fn raw(attribute: Attribute, manage_writes: bool) -> Self {
        Self {
            attribute,
            kind: None,
            nullable: true,
            range: None,
            initial: Initial::Required,
            access: Access::ReadOnly,
            manage_writes,
        }
    }

    /// Checks a value against the type, nullability and range of the attribute and returns it
    /// in the attribute's integer width.
    ///
    /// Integers arrive in whatever width the sender chose (a Matter client encodes `5` in one
    /// byte for a 16-bit attribute); the result carries the attribute's width.
    pub(crate) fn check(&self, value: &Value) -> Result<Value, String> {
        let Some(kind) = self.kind else {
            return Ok(value.clone());
        };
        if value.is_null() {
            return if self.nullable {
                Ok(Value::Null)
            } else {
                Err(String::from("null is not allowed"))
            };
        }
        let normalised = normalise(kind, value)?;
        if let Some((min, max)) = self.range {
            let within = match integer(&normalised) {
                Some(n) => n >= min && n <= max,
                None => true,
            };
            if !within {
                return Err(alloc::format!("outside {min}..={max}"));
            }
        }
        Ok(normalised)
    }
}

/// Converts `value` to `kind`, accepting any integer width of the same signedness that fits.
fn normalise(kind: Kind, value: &Value) -> Result<Value, String> {
    let mismatch = || alloc::format!("expected {kind}, found {}", value.kind());
    let value = value.clone();
    let converted = match kind {
        Kind::Bool => Value::Bool(bool::try_from(value).map_err(|_| mismatch())?),
        Kind::U8 => Value::U8(u8::try_from(value).map_err(|_| mismatch())?),
        Kind::U16 => Value::U16(u16::try_from(value).map_err(|_| mismatch())?),
        Kind::U32 => Value::U32(u32::try_from(value).map_err(|_| mismatch())?),
        Kind::U64 => Value::U64(u64::try_from(value).map_err(|_| mismatch())?),
        Kind::I8 => Value::I8(i8::try_from(value).map_err(|_| mismatch())?),
        Kind::I16 => Value::I16(i16::try_from(value).map_err(|_| mismatch())?),
        Kind::I32 => Value::I32(i32::try_from(value).map_err(|_| mismatch())?),
        Kind::I64 => Value::I64(i64::try_from(value).map_err(|_| mismatch())?),
        Kind::Utf8 => Value::Utf8(String::try_from(value).map_err(|_| mismatch())?),
        other => {
            if value.kind() == other {
                value
            } else {
                return Err(mismatch());
            }
        }
    };
    Ok(converted)
}

/// The value of an integer as `i64`; `None` for other kinds (and for `u64` beyond `i64`).
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::U8(v) => Some(i64::from(*v)),
        Value::U16(v) => Some(i64::from(*v)),
        Value::U32(v) => Some(i64::from(*v)),
        Value::U64(v) => i64::try_from(*v).ok(),
        Value::I8(v) => Some(i64::from(*v)),
        Value::I16(v) => Some(i64::from(*v)),
        Value::I32(v) => Some(i64::from(*v)),
        Value::I64(v) => Some(*v),
        _ => None,
    }
}

/// One cluster a kind serves.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClusterSpec {
    /// The cluster id.
    pub id: ClusterId,
    /// The cluster revision.
    pub revision: u16,
    /// The feature map.
    pub feature_map: u32,
    /// The attributes, without the global ones.
    pub attributes: Vec<AttributeSpec>,
    /// The accepted commands.
    pub commands: Vec<CommandId>,
    /// The events the cluster emits.
    pub events: Vec<EventId>,
}

impl ClusterSpec {
    /// The specification of an attribute of this cluster.
    pub(crate) fn attribute(&self, attribute: Attribute) -> Option<&AttributeSpec> {
        self.attributes.iter().find(|a| a.attribute == attribute)
    }
}

fn identify_cluster() -> ClusterSpec {
    ClusterSpec {
        id: identify::CLUSTER,
        revision: identify::REVISION,
        feature_map: 0,
        attributes: vec![
            AttributeSpec::new(
                Attribute::IdentifyTime,
                Kind::U16,
                Initial::Default(Value::U16(0)),
                Access::Writable,
            ),
            AttributeSpec::new(
                Attribute::IdentifyType,
                Kind::U8,
                Initial::Default(Value::U8(identify::IDENTIFY_TYPE_NONE)),
                Access::ReadOnly,
            )
            .range(0, 5),
        ],
        commands: vec![identify::IDENTIFY, identify::TRIGGER_EFFECT],
        events: vec![],
    }
}

fn on_off_cluster() -> ClusterSpec {
    ClusterSpec {
        id: on_off::CLUSTER,
        revision: on_off::REVISION,
        feature_map: on_off::FEATURE_LIGHTING,
        attributes: vec![
            AttributeSpec::new(
                Attribute::OnOff,
                Kind::Bool,
                Initial::Required,
                Access::ReadOnly,
            ),
            AttributeSpec::new(
                Attribute::Raw(on_off::CLUSTER, on_off::GLOBAL_SCENE_CONTROL),
                Kind::Bool,
                Initial::Default(Value::Bool(true)),
                Access::ReadOnly,
            ),
            AttributeSpec::new(
                Attribute::OnTime,
                Kind::U16,
                Initial::Default(Value::U16(0)),
                Access::Writable,
            ),
            AttributeSpec::new(
                Attribute::OffWaitTime,
                Kind::U16,
                Initial::Default(Value::U16(0)),
                Access::Writable,
            ),
            AttributeSpec::new(
                Attribute::StartUpOnOff,
                Kind::U8,
                Initial::Default(Value::Null),
                Access::Persisted,
            )
            .nullable()
            .range(0, 2)
            .manage_writes(),
        ],
        commands: vec![
            on_off::OFF,
            on_off::ON,
            on_off::TOGGLE,
            on_off::OFF_WITH_EFFECT,
            on_off::ON_WITH_RECALL_GLOBAL_SCENE,
            on_off::ON_WITH_TIMED_OFF,
        ],
        events: vec![],
    }
}

fn level_control_cluster() -> ClusterSpec {
    let min = i64::from(level_control::LIGHTING_MIN_LEVEL);
    let max = i64::from(level_control::LIGHTING_MAX_LEVEL);
    ClusterSpec {
        id: level_control::CLUSTER,
        revision: level_control::REVISION,
        feature_map: level_control::FEATURE_ON_OFF | level_control::FEATURE_LIGHTING,
        attributes: vec![
            AttributeSpec::new(
                Attribute::CurrentLevel,
                Kind::U8,
                Initial::Required,
                Access::ReadOnly,
            )
            .nullable()
            .range(min, max),
            AttributeSpec::new(
                Attribute::LevelRemainingTime,
                Kind::U16,
                Initial::Default(Value::U16(0)),
                Access::ReadOnly,
            ),
            AttributeSpec::new(
                Attribute::Raw(level_control::CLUSTER, level_control::MIN_LEVEL),
                Kind::U8,
                Initial::Default(Value::U8(level_control::LIGHTING_MIN_LEVEL)),
                Access::ReadOnly,
            ),
            AttributeSpec::new(
                Attribute::Raw(level_control::CLUSTER, level_control::MAX_LEVEL),
                Kind::U8,
                Initial::Default(Value::U8(level_control::LIGHTING_MAX_LEVEL)),
                Access::ReadOnly,
            ),
            AttributeSpec::new(
                Attribute::LevelOptions,
                Kind::U8,
                Initial::Default(Value::U8(0)),
                Access::Persisted,
            ),
            AttributeSpec::new(
                Attribute::OnLevel,
                Kind::U8,
                Initial::Default(Value::Null),
                Access::Persisted,
            )
            .nullable()
            .range(min, max),
            AttributeSpec::new(
                Attribute::StartUpCurrentLevel,
                Kind::U8,
                Initial::Default(Value::Null),
                Access::Persisted,
            )
            .nullable()
            .manage_writes(),
        ],
        commands: vec![
            level_control::MOVE_TO_LEVEL,
            level_control::MOVE,
            level_control::STEP,
            level_control::STOP,
            level_control::MOVE_TO_LEVEL_WITH_ON_OFF,
            level_control::MOVE_WITH_ON_OFF,
            level_control::STEP_WITH_ON_OFF,
            level_control::STOP_WITH_ON_OFF,
        ],
        events: vec![],
    }
}

/// The Color Control cluster with the given features. The colour mode defaults to colour
/// temperature, because that is the one colour the adapter must supply; an adapter that knows
/// better overrides `ColorMode`.
fn color_control_cluster(features: u32) -> ClusterSpec {
    let max_coordinate = i64::from(color_control::MAX_COLOR_COORDINATE);
    let max_hue_saturation = i64::from(color_control::MAX_HUE_SATURATION);
    let mut attributes = vec![
        AttributeSpec::new(
            Attribute::ColorRemainingTime,
            Kind::U16,
            Initial::Default(Value::U16(0)),
            Access::ReadOnly,
        ),
        AttributeSpec::new(
            Attribute::ColorMode,
            Kind::U8,
            Initial::Default(Value::U8(color_control::MODE_COLOR_TEMPERATURE)),
            Access::ReadOnly,
        )
        .range(0, 2),
        AttributeSpec::new(
            Attribute::ColorOptions,
            Kind::U8,
            Initial::Default(Value::U8(0)),
            Access::Persisted,
        ),
        AttributeSpec::new(
            Attribute::Raw(color_control::CLUSTER, color_control::NUMBER_OF_PRIMARIES),
            Kind::U8,
            Initial::Default(Value::Null),
            Access::ReadOnly,
        )
        .nullable()
        .range(0, 6),
        AttributeSpec::new(
            Attribute::Raw(color_control::CLUSTER, color_control::ENHANCED_COLOR_MODE),
            Kind::U8,
            Initial::Default(Value::U8(color_control::MODE_COLOR_TEMPERATURE)),
            Access::ReadOnly,
        )
        .range(0, 3),
        AttributeSpec::new(
            Attribute::Raw(color_control::CLUSTER, color_control::COLOR_CAPABILITIES),
            Kind::U16,
            Initial::Default(Value::U16(u16::try_from(features).unwrap_or(0))),
            Access::ReadOnly,
        ),
    ];
    let mut commands = vec![color_control::STOP_MOVE_STEP];
    if features & color_control::FEATURE_HUE_SATURATION != 0 {
        attributes.push(
            AttributeSpec::new(
                Attribute::CurrentHue,
                Kind::U8,
                Initial::Default(Value::U8(0)),
                Access::ReadOnly,
            )
            .range(0, max_hue_saturation),
        );
        attributes.push(
            AttributeSpec::new(
                Attribute::CurrentSaturation,
                Kind::U8,
                Initial::Default(Value::U8(0)),
                Access::ReadOnly,
            )
            .range(0, max_hue_saturation),
        );
        commands.extend([
            color_control::MOVE_TO_HUE,
            color_control::MOVE_HUE,
            color_control::STEP_HUE,
            color_control::MOVE_TO_SATURATION,
            color_control::MOVE_SATURATION,
            color_control::STEP_SATURATION,
            color_control::MOVE_TO_HUE_AND_SATURATION,
        ]);
    }
    if features & color_control::FEATURE_XY != 0 {
        attributes.push(
            AttributeSpec::new(
                Attribute::CurrentX,
                Kind::U16,
                Initial::Default(Value::U16(color_control::DEFAULT_CURRENT_X)),
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        attributes.push(
            AttributeSpec::new(
                Attribute::CurrentY,
                Kind::U16,
                Initial::Default(Value::U16(color_control::DEFAULT_CURRENT_Y)),
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        commands.extend([
            color_control::MOVE_TO_COLOR,
            color_control::MOVE_COLOR,
            color_control::STEP_COLOR,
        ]);
    }
    if features & color_control::FEATURE_COLOR_TEMPERATURE != 0 {
        attributes.push(
            AttributeSpec::new(
                Attribute::ColorTemperatureMireds,
                Kind::U16,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        attributes.push(
            AttributeSpec::new(
                Attribute::ColorTempPhysicalMinMireds,
                Kind::U16,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        attributes.push(
            AttributeSpec::new(
                Attribute::ColorTempPhysicalMaxMireds,
                Kind::U16,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        // Derived from `ColorTempPhysicalMinMireds` when the device is added; the default here
        // is only a placeholder of the right type.
        attributes.push(
            AttributeSpec::new(
                Attribute::Raw(
                    color_control::CLUSTER,
                    color_control::COUPLE_COLOR_TEMP_TO_LEVEL_MIN_MIREDS,
                ),
                Kind::U16,
                Initial::Default(Value::U16(0)),
                Access::ReadOnly,
            )
            .range(0, max_coordinate),
        );
        attributes.push(
            AttributeSpec::new(
                Attribute::StartUpColorTemperatureMireds,
                Kind::U16,
                Initial::Default(Value::Null),
                Access::Persisted,
            )
            .nullable()
            .range(i64::from(color_control::MIN_MIREDS), max_coordinate)
            .manage_writes(),
        );
        commands.extend([
            color_control::MOVE_TO_COLOR_TEMPERATURE,
            color_control::MOVE_COLOR_TEMPERATURE,
            color_control::STEP_COLOR_TEMPERATURE,
        ]);
    }
    ClusterSpec {
        id: color_control::CLUSTER,
        revision: color_control::REVISION,
        feature_map: features,
        attributes,
        commands,
        events: vec![],
    }
}

fn boolean_state_cluster() -> ClusterSpec {
    ClusterSpec {
        id: boolean_state::CLUSTER,
        revision: boolean_state::REVISION,
        feature_map: 0,
        attributes: vec![AttributeSpec::new(
            Attribute::StateValue,
            Kind::Bool,
            Initial::Required,
            Access::ReadOnly,
        )],
        commands: vec![],
        events: vec![boolean_state::STATE_CHANGE],
    }
}

/// A measurement cluster: a nullable measured value the adapter supplies and nullable limits
/// that default to null, which the cluster specifications define as "not available".
fn measurement_cluster(
    id: ClusterId,
    revision: u16,
    kind: Kind,
    range: (i64, i64),
    measured: Attribute,
    min: Attribute,
    max: Attribute,
) -> ClusterSpec {
    ClusterSpec {
        id,
        revision,
        feature_map: 0,
        attributes: vec![
            AttributeSpec::new(measured, kind, Initial::Required, Access::ReadOnly)
                .nullable()
                .range(range.0, range.1),
            AttributeSpec::new(min, kind, Initial::Default(Value::Null), Access::ReadOnly)
                .nullable()
                .range(range.0, range.1),
            AttributeSpec::new(max, kind, Initial::Default(Value::Null), Access::ReadOnly)
                .nullable()
                .range(range.0, range.1),
        ],
        commands: vec![],
        events: vec![],
    }
}

fn temperature_cluster() -> ClusterSpec {
    measurement_cluster(
        temperature_measurement::CLUSTER,
        temperature_measurement::REVISION,
        Kind::I16,
        (-27315, 32767),
        Attribute::Temperature,
        Attribute::TemperatureMin,
        Attribute::TemperatureMax,
    )
}

fn humidity_cluster() -> ClusterSpec {
    measurement_cluster(
        relative_humidity_measurement::CLUSTER,
        relative_humidity_measurement::REVISION,
        Kind::U16,
        (0, 10000),
        Attribute::Humidity,
        Attribute::HumidityMin,
        Attribute::HumidityMax,
    )
}

fn pressure_cluster() -> ClusterSpec {
    measurement_cluster(
        pressure_measurement::CLUSTER,
        pressure_measurement::REVISION,
        Kind::I16,
        (i64::from(i16::MIN), i64::from(i16::MAX)),
        Attribute::Pressure,
        Attribute::PressureMin,
        Attribute::PressureMax,
    )
}

fn illuminance_cluster() -> ClusterSpec {
    measurement_cluster(
        illuminance_measurement::CLUSTER,
        illuminance_measurement::REVISION,
        Kind::U16,
        (0, 0xFFFE),
        Attribute::Illuminance,
        Attribute::IlluminanceMin,
        Attribute::IlluminanceMax,
    )
}

/// Occupancy Sensing with the `Other` modality: the cluster requires at least one sensing
/// feature, and `Other` is the one honest choice for a device the bridge knows nothing about.
/// The legacy sensor type attributes take the values the specification prescribes for
/// modalities without a value of their own (`PIR`); an adapter that knows its sensor overrides
/// them.
fn occupancy_cluster() -> ClusterSpec {
    ClusterSpec {
        id: occupancy_sensing::CLUSTER,
        revision: occupancy_sensing::REVISION,
        feature_map: occupancy_sensing::FEATURE_OTHER,
        attributes: vec![
            AttributeSpec::new(
                Attribute::Occupancy,
                Kind::U8,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, 1),
            AttributeSpec::new(
                Attribute::OccupancySensorType,
                Kind::U8,
                Initial::Default(Value::U8(occupancy_sensing::SENSOR_TYPE_PIR)),
                Access::ReadOnly,
            )
            .range(0, 3),
            AttributeSpec::new(
                Attribute::OccupancySensorTypeBitmap,
                Kind::U8,
                Initial::Default(Value::U8(occupancy_sensing::SENSOR_TYPE_BITMAP_PIR)),
                Access::ReadOnly,
            )
            .range(0, 7),
        ],
        commands: vec![],
        events: vec![],
    }
}

/// The Switch cluster of a momentary switch, with what the part's features add: releases,
/// long presses and multi-presses. Two positions and a multi-press maximum of two are the
/// smallest values the cluster allows; an adapter with more overrides them.
///
/// An attribute or event is served only where its conformance in the cluster specification
/// holds: `MultiPressMax` and the multi-press events with `MSM`, the long-press events with
/// `MSL`, `ShortRelease` with `MSR`.
fn switch_cluster(features: Features) -> ClusterSpec {
    let release = features.has(PartFeature::SwitchRelease);
    let long_press = features.has(PartFeature::SwitchLongPress);
    let multi_press = features.has(PartFeature::SwitchMultiPress);

    let mut feature_map = switch::FEATURE_MOMENTARY;
    if release {
        feature_map |= switch::FEATURE_MOMENTARY_RELEASE;
    }
    if long_press {
        feature_map |= switch::FEATURE_MOMENTARY_LONG_PRESS;
    }
    if multi_press {
        feature_map |= switch::FEATURE_MOMENTARY_MULTI_PRESS;
    }

    let mut attributes = vec![
        AttributeSpec::new(
            Attribute::NumberOfPositions,
            Kind::U8,
            Initial::Default(Value::U8(2)),
            Access::ReadOnly,
        )
        .range(2, 255),
        AttributeSpec::new(
            Attribute::CurrentPosition,
            Kind::U8,
            Initial::Default(Value::U8(switch::IDLE_POSITION)),
            Access::ReadOnly,
        ),
    ];
    if multi_press {
        attributes.push(
            AttributeSpec::new(
                Attribute::MultiPressMax,
                Kind::U8,
                Initial::Default(Value::U8(2)),
                Access::ReadOnly,
            )
            .range(2, 255),
        );
    }

    // In the order of the event ids.
    let mut events = vec![switch::INITIAL_PRESS];
    if long_press {
        events.push(switch::LONG_PRESS);
    }
    if release {
        events.push(switch::SHORT_RELEASE);
    }
    if long_press {
        events.push(switch::LONG_RELEASE);
    }
    if multi_press {
        events.push(switch::MULTI_PRESS_ONGOING);
        events.push(switch::MULTI_PRESS_COMPLETE);
    }
    ClusterSpec {
        id: switch::CLUSTER,
        revision: switch::REVISION,
        feature_map,
        attributes,
        commands: vec![],
        events,
    }
}

/// The Window Covering cluster of a covering with lift, and with what the part's features add:
/// the lift position, and the tilt with its position.
///
/// `Type` and `EndProductType` say what the covering is, which the bridge does not know. A
/// covering with lift only keeps the cluster's defaults (a roller shade); one with tilt is the
/// one type the cluster has for lift and tilt, of an unknown product. An adapter that knows
/// better overrides both. `Mode` is read-only: it would reverse or calibrate the motor, which
/// the bridge cannot do to a device behind an adapter.
fn window_covering_cluster(features: Features) -> ClusterSpec {
    let lift = features.has(PartFeature::LiftPosition);
    let tilt = features.has(PartFeature::TiltPosition);
    let closed = i64::from(window_covering::CLOSED);
    let position = |attribute: Attribute| {
        AttributeSpec::new(
            attribute,
            Kind::U16,
            Initial::Default(Value::Null),
            Access::ReadOnly,
        )
        .nullable()
        .range(0, closed)
    };
    let fixed = |id, value: u8| {
        AttributeSpec::new(
            Attribute::Raw(window_covering::CLUSTER, id),
            Kind::U8,
            Initial::Default(Value::U8(value)),
            Access::ReadOnly,
        )
    };

    let mut feature_map = window_covering::FEATURE_LIFT;
    let mut config = window_covering::CONFIG_OPERATIONAL | window_covering::CONFIG_ONLINE_RESERVED;
    if lift {
        feature_map |= window_covering::FEATURE_POSITION_AWARE_LIFT;
        config |= window_covering::CONFIG_LIFT_POSITION_AWARE;
    }
    if tilt {
        feature_map |= window_covering::FEATURE_TILT | window_covering::FEATURE_POSITION_AWARE_TILT;
        config |= window_covering::CONFIG_TILT_POSITION_AWARE;
    }
    let (covering_type, product) = if tilt {
        (
            window_covering::TYPE_TILT_BLIND_LIFT_AND_TILT,
            window_covering::END_PRODUCT_UNKNOWN,
        )
    } else {
        (
            window_covering::TYPE_ROLLER_SHADE,
            window_covering::END_PRODUCT_ROLLER_SHADE,
        )
    };

    // In the order of the attribute ids.
    let mut attributes = vec![
        fixed(window_covering::TYPE, covering_type),
        fixed(window_covering::CONFIG_STATUS, config),
        AttributeSpec::new(
            Attribute::CoveringOperationalStatus,
            Kind::U8,
            Initial::Default(Value::U8(0)),
            Access::ReadOnly,
        )
        .range(0, i64::from(window_covering::STATUS_MAX)),
    ];
    if lift {
        attributes.push(position(Attribute::TargetLiftPosition));
    }
    if tilt {
        attributes.push(position(Attribute::TargetTiltPosition));
    }
    attributes.push(fixed(window_covering::END_PRODUCT_TYPE, product));
    if lift {
        attributes.push(position(Attribute::LiftPosition));
    }
    if tilt {
        attributes.push(position(Attribute::TiltPosition));
    }
    // Read-only here, but the specification guards its writes with Manage.
    attributes.push(fixed(window_covering::MODE, 0).manage_writes());

    let mut commands = vec![
        window_covering::UP_OR_OPEN,
        window_covering::DOWN_OR_CLOSE,
        window_covering::STOP_MOTION,
    ];
    if lift {
        commands.push(window_covering::GO_TO_LIFT_PERCENTAGE);
    }
    if tilt {
        commands.push(window_covering::GO_TO_TILT_PERCENTAGE);
    }
    ClusterSpec {
        id: window_covering::CLUSTER,
        revision: window_covering::REVISION,
        feature_map,
        attributes,
        commands,
        events: vec![],
    }
}

/// The Thermostat cluster of a part that heats, cools or both, as its features say.
///
/// The limits of a setpoint are the device's: the adapter supplies the absolute ones, and the
/// bridge serves the same values as the limits a user could narrow (`MinHeatSetpointLimit` and
/// its siblings), which it keeps read-only: it has no limits of its own to add. The same goes
/// for `ControlSequenceOfOperation`, which follows from the features, and for the dead band.
/// The setpoints are not persisted: the device behind the adapter owns them.
fn thermostat_cluster(features: Features) -> ClusterSpec {
    let heating = features.has(PartFeature::Heating);
    let cooling = features.has(PartFeature::Cooling);
    let auto = features.has(PartFeature::AutoMode);
    let (lowest, highest) = (i64::from(thermostat::TEMPERATURE_MIN), i64::from(i16::MAX));
    let temperature = |attribute: Attribute, initial: Initial, access: Access| {
        AttributeSpec::new(attribute, Kind::I16, initial, access).range(lowest, highest)
    };
    let required =
        |attribute: Attribute| temperature(attribute, Initial::Required, Access::ReadOnly);
    // A limit a user could narrow: it starts as, and follows, the absolute limit. Read-only
    // here, but the specification guards its writes with Manage.
    let follower = |id| {
        temperature(
            Attribute::Raw(thermostat::CLUSTER, id),
            Initial::Default(Value::I16(0)),
            Access::ReadOnly,
        )
        .manage_writes()
    };
    let setpoint =
        |attribute: Attribute| temperature(attribute, Initial::Required, Access::Writable);

    let mut feature_map = 0;
    if heating {
        feature_map |= thermostat::FEATURE_HEATING;
    }
    if cooling {
        feature_map |= thermostat::FEATURE_COOLING;
    }
    if auto {
        feature_map |= thermostat::FEATURE_AUTO_MODE;
    }
    let sequence = match (heating, cooling) {
        (true, true) => thermostat::SEQUENCE_COOLING_AND_HEATING,
        (_, true) => thermostat::SEQUENCE_COOLING_ONLY,
        _ => thermostat::SEQUENCE_HEATING_ONLY,
    };

    // In the order of the attribute ids.
    let mut attributes = vec![required(Attribute::LocalTemperature).nullable()];
    if heating {
        attributes.push(required(Attribute::AbsMinHeatSetpointLimit));
        attributes.push(required(Attribute::AbsMaxHeatSetpointLimit));
    }
    if cooling {
        attributes.push(required(Attribute::AbsMinCoolSetpointLimit));
        attributes.push(required(Attribute::AbsMaxCoolSetpointLimit));
        attributes.push(setpoint(Attribute::OccupiedCoolingSetpoint));
    }
    if heating {
        attributes.push(setpoint(Attribute::OccupiedHeatingSetpoint));
        attributes.push(follower(thermostat::MIN_HEAT_SETPOINT_LIMIT));
        attributes.push(follower(thermostat::MAX_HEAT_SETPOINT_LIMIT));
    }
    if cooling {
        attributes.push(follower(thermostat::MIN_COOL_SETPOINT_LIMIT));
        attributes.push(follower(thermostat::MAX_COOL_SETPOINT_LIMIT));
    }
    if auto {
        attributes.push(
            AttributeSpec::new(
                Attribute::MinSetpointDeadBand,
                Kind::I8,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, i64::from(thermostat::DEAD_BAND_MAX))
            .manage_writes(),
        );
    }
    attributes.push(
        AttributeSpec::new(
            Attribute::Raw(
                thermostat::CLUSTER,
                thermostat::CONTROL_SEQUENCE_OF_OPERATION,
            ),
            Kind::U8,
            Initial::Default(Value::U8(sequence)),
            Access::ReadOnly,
        )
        .manage_writes(),
    );
    attributes.push(
        AttributeSpec::new(
            Attribute::SystemMode,
            Kind::U8,
            Initial::Required,
            Access::Writable,
        )
        .range(0, i64::from(thermostat::MODE_MAX))
        .manage_writes(),
    );
    if features.has(PartFeature::RunningState) {
        attributes.push(
            AttributeSpec::new(
                Attribute::ThermostatRunningState,
                Kind::U16,
                Initial::Required,
                Access::ReadOnly,
            )
            .range(0, i64::from(thermostat::RUNNING_STATE_MAX)),
        );
    }
    ClusterSpec {
        id: thermostat::CLUSTER,
        revision: thermostat::REVISION,
        feature_map,
        attributes,
        commands: vec![thermostat::SETPOINT_RAISE_LOWER],
        events: vec![],
    }
}

/// The limit a user could narrow that follows an absolute setpoint limit of a thermostat:
/// `MinHeatSetpointLimit` for `AbsMinHeatSetpointLimit`, and so on. `None` for every other
/// attribute.
pub(crate) fn following_limit(attribute: Attribute) -> Option<AttributeId> {
    match attribute {
        Attribute::AbsMinHeatSetpointLimit => Some(thermostat::MIN_HEAT_SETPOINT_LIMIT),
        Attribute::AbsMaxHeatSetpointLimit => Some(thermostat::MAX_HEAT_SETPOINT_LIMIT),
        Attribute::AbsMinCoolSetpointLimit => Some(thermostat::MIN_COOL_SETPOINT_LIMIT),
        Attribute::AbsMaxCoolSetpointLimit => Some(thermostat::MAX_COOL_SETPOINT_LIMIT),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use matter_rs_engine::{Kind, Value};

    use super::{Access, AttributeSpec, ClusterSpec, DeviceKind, Initial};
    use crate::ids::{
        color_control, identify, switch as sw, thermostat as th, window_covering as wc,
    };
    use crate::model::{Attribute, Features, PartFeature};

    #[test]
    fn the_attributes_of_a_kind_follow_its_features() {
        // The on/off light: its own cluster, nothing of Identify, nothing untyped.
        let light = DeviceKind::OnOffLight.attributes_with(&[]);
        assert!(light.contains(&Attribute::OnOff));
        for attribute in &light {
            assert_ne!(attribute.path().0, identify::CLUSTER);
            assert!(!matches!(attribute, Attribute::Raw(..)));
        }
        // A thermostat has the setpoint of what it does.
        let heating = DeviceKind::Thermostat.attributes_with(&[
            PartFeature::Heating,
            PartFeature::SystemModeOff,
            PartFeature::SystemModeHeat,
        ]);
        assert!(heating.contains(&Attribute::OccupiedHeatingSetpoint));
        assert!(!heating.contains(&Attribute::OccupiedCoolingSetpoint));
        // Every typed attribute a kind can have is one of its clusters'.
        for kind in DeviceKind::ALL {
            for attribute in kind.attributes_with(&[]) {
                assert!(
                    kind.clusters().iter().any(|c| c.id == attribute.path().0),
                    "{kind:?} {attribute:?}"
                );
            }
        }
    }

    #[test]
    fn names_round_trip() {
        for kind in DeviceKind::ALL {
            assert_eq!(DeviceKind::from_name(kind.name()), Some(kind));
        }
        assert_eq!(DeviceKind::from_name("toaster"), None);
    }

    #[test]
    fn every_kind_lists_identify_first_and_unique_clusters() {
        for kind in DeviceKind::ALL {
            let clusters = kind.clusters();
            assert_eq!(clusters[0].id, identify::CLUSTER, "{kind:?}");
            for (i, cluster) in clusters.iter().enumerate() {
                assert!(
                    !clusters[..i].iter().any(|c| c.id == cluster.id),
                    "{kind:?} lists cluster {} twice",
                    cluster.id
                );
                for (j, attribute) in cluster.attributes.iter().enumerate() {
                    let (cluster_id, _) = attribute.attribute.path();
                    assert_eq!(
                        cluster_id, cluster.id,
                        "{kind:?}: {:?}",
                        attribute.attribute
                    );
                    assert!(
                        !cluster.attributes[..j]
                            .iter()
                            .any(|a| a.attribute == attribute.attribute),
                        "{kind:?} lists {:?} twice",
                        attribute.attribute
                    );
                }
            }
        }
    }

    #[test]
    fn defaults_fit_their_own_specification() {
        for kind in DeviceKind::ALL {
            for cluster in kind.clusters() {
                for attribute in &cluster.attributes {
                    if let Initial::Default(value) = &attribute.initial {
                        attribute.check(value).unwrap_or_else(|reason| {
                            panic!("{kind:?}: default of {:?}: {reason}", attribute.attribute)
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn required_attributes_match_the_table() {
        assert_eq!(
            DeviceKind::OnOffLight.required_attributes(),
            vec![Attribute::OnOff]
        );
        assert_eq!(
            DeviceKind::DimmableLight.required_attributes(),
            vec![Attribute::OnOff, Attribute::CurrentLevel]
        );
        assert_eq!(
            DeviceKind::ColorTemperatureLight.required_attributes(),
            vec![
                Attribute::OnOff,
                Attribute::CurrentLevel,
                Attribute::ColorTemperatureMireds,
                Attribute::ColorTempPhysicalMinMireds,
                Attribute::ColorTempPhysicalMaxMireds,
            ]
        );
        assert_eq!(
            DeviceKind::ExtendedColorLight.required_attributes(),
            DeviceKind::ColorTemperatureLight.required_attributes()
        );
        assert_eq!(
            DeviceKind::ContactSensor.required_attributes(),
            vec![Attribute::StateValue]
        );
        assert_eq!(
            DeviceKind::TemperatureSensor.required_attributes(),
            vec![Attribute::Temperature]
        );
        assert_eq!(
            DeviceKind::HumiditySensor.required_attributes(),
            vec![Attribute::Humidity]
        );
        assert_eq!(
            DeviceKind::PressureSensor.required_attributes(),
            vec![Attribute::Pressure]
        );
        assert_eq!(
            DeviceKind::LightSensor.required_attributes(),
            vec![Attribute::Illuminance]
        );
        assert_eq!(
            DeviceKind::OccupancySensor.required_attributes(),
            vec![Attribute::Occupancy]
        );
        assert!(DeviceKind::GenericSwitch.required_attributes().is_empty());
        assert!(DeviceKind::WindowCovering.required_attributes().is_empty());
    }

    fn covering(features: &[PartFeature]) -> ClusterSpec {
        DeviceKind::WindowCovering
            .clusters_with(Features::of(features))
            .into_iter()
            .find(|cluster| cluster.id == wc::CLUSTER)
            .unwrap()
    }

    fn default_of(cluster: &ClusterSpec, id: matter_rs_engine::AttributeId) -> Value {
        match &cluster
            .attribute(Attribute::Raw(cluster.id, id))
            .unwrap()
            .initial
        {
            Initial::Default(value) => value.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_covering_without_features_has_lift_only() {
        let cluster = covering(&[]);
        assert_eq!(cluster, DeviceKind::WindowCovering.clusters()[1]);
        assert_eq!(cluster.revision, 8);
        assert_eq!(cluster.feature_map, 0b0_0001);
        assert_eq!(
            cluster.commands,
            vec![wc::UP_OR_OPEN, wc::DOWN_OR_CLOSE, wc::STOP_MOTION]
        );
        let ids: alloc::vec::Vec<u32> = cluster
            .attributes
            .iter()
            .map(|a| a.attribute.path().1.raw())
            .collect();
        assert_eq!(ids, vec![0x00, 0x07, 0x0A, 0x0D, 0x17]);
        assert_eq!(default_of(&cluster, wc::TYPE), Value::U8(0));
        assert_eq!(default_of(&cluster, wc::END_PRODUCT_TYPE), Value::U8(0));
        // Operational and the reserved online bit, no position awareness.
        assert_eq!(default_of(&cluster, wc::CONFIG_STATUS), Value::U8(0b0_0011));
        assert_eq!(default_of(&cluster, wc::MODE), Value::U8(0));
        assert!(cluster.events.is_empty());
    }

    #[test]
    fn a_lift_position_makes_the_covering_position_aware() {
        let cluster = covering(&[PartFeature::LiftPosition]);
        assert_eq!(cluster.feature_map, 0b0_0101);
        assert_eq!(
            cluster.commands,
            vec![
                wc::UP_OR_OPEN,
                wc::DOWN_OR_CLOSE,
                wc::STOP_MOTION,
                wc::GO_TO_LIFT_PERCENTAGE
            ]
        );
        let ids: alloc::vec::Vec<u32> = cluster
            .attributes
            .iter()
            .map(|a| a.attribute.path().1.raw())
            .collect();
        assert_eq!(ids, vec![0x00, 0x07, 0x0A, 0x0B, 0x0D, 0x0E, 0x17]);
        assert_eq!(default_of(&cluster, wc::CONFIG_STATUS), Value::U8(0b0_1011));
        assert_eq!(default_of(&cluster, wc::TYPE), Value::U8(0));
        for attribute in [Attribute::LiftPosition, Attribute::TargetLiftPosition] {
            let spec = cluster.attribute(attribute).unwrap();
            assert_eq!(spec.initial, Initial::Default(Value::Null));
            assert!(spec.nullable);
            assert_eq!(spec.range, Some((0, 10000)));
            assert_eq!(spec.access, Access::ReadOnly);
        }
        assert!(cluster.attribute(Attribute::TiltPosition).is_none());
        assert!(cluster.attribute(Attribute::TargetTiltPosition).is_none());
    }

    #[test]
    fn a_tilt_position_adds_tilt_to_lift() {
        let cluster = covering(&[PartFeature::LiftPosition, PartFeature::TiltPosition]);
        assert_eq!(cluster.feature_map, 0b1_0111);
        assert_eq!(
            cluster.commands,
            vec![
                wc::UP_OR_OPEN,
                wc::DOWN_OR_CLOSE,
                wc::STOP_MOTION,
                wc::GO_TO_LIFT_PERCENTAGE,
                wc::GO_TO_TILT_PERCENTAGE
            ]
        );
        let ids: alloc::vec::Vec<u32> = cluster
            .attributes
            .iter()
            .map(|a| a.attribute.path().1.raw())
            .collect();
        assert_eq!(
            ids,
            vec![0x00, 0x07, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x17]
        );
        assert_eq!(default_of(&cluster, wc::CONFIG_STATUS), Value::U8(0b1_1011));
        assert_eq!(default_of(&cluster, wc::TYPE), Value::U8(8));
        assert_eq!(default_of(&cluster, wc::END_PRODUCT_TYPE), Value::U8(255));

        // Tilt without a lift position: lift stays, without its position.
        let tilt_only = covering(&[PartFeature::TiltPosition]);
        assert_eq!(tilt_only.feature_map, 0b1_0011);
        assert!(tilt_only.attribute(Attribute::LiftPosition).is_none());
        assert!(tilt_only.attribute(Attribute::TiltPosition).is_some());
        assert!(!tilt_only.commands.contains(&wc::GO_TO_LIFT_PERCENTAGE));
        assert!(tilt_only.commands.contains(&wc::GO_TO_TILT_PERCENTAGE));
    }

    #[test]
    fn movement_reports_change_no_cluster_shape() {
        assert_eq!(
            covering(&[PartFeature::LiftPosition, PartFeature::MovementReports]),
            covering(&[PartFeature::LiftPosition])
        );
    }

    #[test]
    fn every_feature_belongs_to_one_kind() {
        for feature in PartFeature::ALL {
            let owner = match feature {
                PartFeature::LiftPosition
                | PartFeature::TiltPosition
                | PartFeature::MovementReports => DeviceKind::WindowCovering,
                PartFeature::SwitchRelease
                | PartFeature::SwitchLongPress
                | PartFeature::SwitchMultiPress => DeviceKind::GenericSwitch,
                _ => DeviceKind::Thermostat,
            };
            for kind in DeviceKind::ALL {
                assert_eq!(
                    kind.has_feature(feature),
                    kind == owner,
                    "{kind:?} {feature:?}"
                );
            }
        }
    }

    /// The attributes of every cluster the device kinds serve whose writes need Manage, with
    /// every feature of each kind on (the most attributes a part can have). The 1.6 data model
    /// (`data_model/1.6/clusters/*.xml` of <https://github.com/project-chip/connectedhomeip>)
    /// marks each of them `writePrivilege="manage"`; every other writable attribute these
    /// clusters serve is `writePrivilege="operate"`.
    #[test]
    fn manage_writes_per_cluster_follow_the_specification() {
        use alloc::collections::BTreeMap;
        use matter_rs_engine::{AttributeId, ClusterId};

        use crate::ids::{
            boolean_state, illuminance_measurement, level_control, occupancy_sensing, on_off,
            pressure_measurement, relative_humidity_measurement, temperature_measurement,
        };

        let mut served: BTreeMap<ClusterId, Vec<AttributeId>> = BTreeMap::new();
        for kind in DeviceKind::ALL {
            let features: Vec<PartFeature> = PartFeature::ALL
                .into_iter()
                .filter(|feature| kind.has_feature(*feature))
                .collect();
            for cluster in kind.clusters_with(Features::of(&features)) {
                let manage: Vec<AttributeId> = cluster
                    .attributes
                    .iter()
                    .filter(|a| a.manage_writes)
                    .map(|a| a.attribute.path().1)
                    .collect();
                let previous = served.insert(cluster.id, manage.clone());
                if let Some(previous) = previous {
                    assert_eq!(previous, manage, "{kind:?}: cluster {}", cluster.id);
                }
            }
        }
        let expected: BTreeMap<ClusterId, Vec<AttributeId>> = [
            (identify::CLUSTER, vec![]),
            // StartUpOnOff (OnOff.xml).
            (on_off::CLUSTER, vec![on_off::START_UP_ON_OFF]),
            // StartUpCurrentLevel (LevelControl.xml).
            (
                level_control::CLUSTER,
                vec![level_control::START_UP_CURRENT_LEVEL],
            ),
            // StartUpColorTemperatureMireds (ColorControl.xml).
            (
                color_control::CLUSTER,
                vec![color_control::START_UP_COLOR_TEMPERATURE_MIREDS],
            ),
            (boolean_state::CLUSTER, vec![]),
            (temperature_measurement::CLUSTER, vec![]),
            (relative_humidity_measurement::CLUSTER, vec![]),
            (pressure_measurement::CLUSTER, vec![]),
            (illuminance_measurement::CLUSTER, vec![]),
            // HoldTime and the sensor delays are Manage too, but not served.
            (occupancy_sensing::CLUSTER, vec![]),
            (sw::CLUSTER, vec![]),
            // Mode (WindowCovering.xml).
            (wc::CLUSTER, vec![wc::MODE]),
            // The setpoint limits, MinSetpointDeadBand, ControlSequenceOfOperation and
            // SystemMode (Thermostat.xml); the occupied setpoints are Operate.
            (
                th::CLUSTER,
                vec![
                    th::MIN_HEAT_SETPOINT_LIMIT,
                    th::MAX_HEAT_SETPOINT_LIMIT,
                    th::MIN_COOL_SETPOINT_LIMIT,
                    th::MAX_COOL_SETPOINT_LIMIT,
                    th::MIN_SETPOINT_DEAD_BAND,
                    th::CONTROL_SEQUENCE_OF_OPERATION,
                    th::SYSTEM_MODE,
                ],
            ),
        ]
        .into_iter()
        .collect();
        assert_eq!(served, expected);
    }

    fn thermostat(features: &[PartFeature]) -> ClusterSpec {
        DeviceKind::Thermostat
            .clusters_with(Features::of(features))
            .into_iter()
            .find(|cluster| cluster.id == th::CLUSTER)
            .unwrap()
    }

    fn ids_of(cluster: &ClusterSpec) -> alloc::vec::Vec<u32> {
        cluster
            .attributes
            .iter()
            .map(|a| a.attribute.path().1.raw())
            .collect()
    }

    #[test]
    fn a_thermostat_states_what_it_heats_and_cools() {
        use PartFeature::{AutoMode, Cooling, Heating};
        // Features, feature map, ControlSequenceOfOperation, attribute ids.
        let cases: [(&[PartFeature], u32, u8, &[u32]); 4] = [
            (
                &[Heating],
                0b00_0001,
                th::SEQUENCE_HEATING_ONLY,
                &[0x00, 0x03, 0x04, 0x12, 0x15, 0x16, 0x1B, 0x1C],
            ),
            (
                &[Cooling],
                0b00_0010,
                th::SEQUENCE_COOLING_ONLY,
                &[0x00, 0x05, 0x06, 0x11, 0x17, 0x18, 0x1B, 0x1C],
            ),
            (
                &[Heating, Cooling],
                0b00_0011,
                th::SEQUENCE_COOLING_AND_HEATING,
                &[
                    0x00, 0x03, 0x04, 0x05, 0x06, 0x11, 0x12, 0x15, 0x16, 0x17, 0x18, 0x1B, 0x1C,
                ],
            ),
            (
                &[Heating, Cooling, AutoMode],
                0b10_0011,
                th::SEQUENCE_COOLING_AND_HEATING,
                &[
                    0x00, 0x03, 0x04, 0x05, 0x06, 0x11, 0x12, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1B,
                    0x1C,
                ],
            ),
        ];
        for (features, feature_map, sequence, ids) in cases {
            let cluster = thermostat(features);
            assert_eq!(cluster.revision, 11);
            assert_eq!(cluster.feature_map, feature_map, "{features:?}");
            assert_eq!(
                default_of(&cluster, th::CONTROL_SEQUENCE_OF_OPERATION),
                Value::U8(sequence),
                "{features:?}"
            );
            assert_eq!(ids_of(&cluster), ids, "{features:?}");
            assert_eq!(cluster.commands, vec![th::SETPOINT_RAISE_LOWER]);
            assert!(cluster.events.is_empty());
            assert_eq!(
                cluster
                    .attribute(Attribute::Raw(
                        th::CLUSTER,
                        th::CONTROL_SEQUENCE_OF_OPERATION
                    ))
                    .unwrap()
                    .access,
                Access::ReadOnly
            );
        }
        assert_eq!(DeviceKind::Thermostat.device_type().id.raw(), 0x0301);
    }

    #[test]
    fn a_thermostat_requires_what_its_features_serve() {
        use PartFeature::{AutoMode, Cooling, Heating, RunningState};
        assert_eq!(
            DeviceKind::Thermostat.required_attributes(),
            vec![Attribute::LocalTemperature, Attribute::SystemMode]
        );
        assert_eq!(
            DeviceKind::Thermostat.required_attributes_with(&[Heating]),
            vec![
                Attribute::LocalTemperature,
                Attribute::AbsMinHeatSetpointLimit,
                Attribute::AbsMaxHeatSetpointLimit,
                Attribute::OccupiedHeatingSetpoint,
                Attribute::SystemMode,
            ]
        );
        assert_eq!(
            DeviceKind::Thermostat.required_attributes_with(&[
                Heating,
                Cooling,
                AutoMode,
                RunningState
            ]),
            vec![
                Attribute::LocalTemperature,
                Attribute::AbsMinHeatSetpointLimit,
                Attribute::AbsMaxHeatSetpointLimit,
                Attribute::AbsMinCoolSetpointLimit,
                Attribute::AbsMaxCoolSetpointLimit,
                Attribute::OccupiedCoolingSetpoint,
                Attribute::OccupiedHeatingSetpoint,
                Attribute::MinSetpointDeadBand,
                Attribute::SystemMode,
                Attribute::ThermostatRunningState,
            ]
        );
        // The features of another kind change nothing.
        assert_eq!(
            DeviceKind::OnOffLight.required_attributes_with(&[Heating]),
            DeviceKind::OnOffLight.required_attributes()
        );

        let cluster = thermostat(&[Heating, Cooling, AutoMode, RunningState]);
        let local = cluster.attribute(Attribute::LocalTemperature).unwrap();
        assert!(local.nullable);
        assert_eq!(local.range, Some((-27315, 32767)));
        assert_eq!(local.access, Access::ReadOnly);
        for attribute in [
            Attribute::OccupiedHeatingSetpoint,
            Attribute::OccupiedCoolingSetpoint,
            Attribute::SystemMode,
        ] {
            let spec = cluster.attribute(attribute).unwrap();
            // Writable, and the device's to keep: not persisted by the bridge.
            assert_eq!(spec.access, Access::Writable, "{attribute:?}");
            assert!(!spec.nullable);
        }
        let dead_band = cluster.attribute(Attribute::MinSetpointDeadBand).unwrap();
        assert_eq!(dead_band.kind, Some(Kind::I8));
        assert_eq!(dead_band.range, Some((0, 127)));
        assert_eq!(dead_band.access, Access::ReadOnly);
        let running = cluster
            .attribute(Attribute::ThermostatRunningState)
            .unwrap();
        assert_eq!(running.kind, Some(Kind::U16));
        assert_eq!(running.range, Some((0, 0x7F)));
        // The running state is served only when the adapter reports it, and the mode
        // features change no cluster shape.
        assert!(
            thermostat(&[Heating])
                .attribute(Attribute::ThermostatRunningState)
                .is_none()
        );
        assert_eq!(
            thermostat(&[
                Heating,
                PartFeature::SystemModeOff,
                PartFeature::SystemModeHeat
            ]),
            thermostat(&[Heating])
        );
    }

    #[test]
    fn the_features_of_a_thermostat_must_fit_each_other() {
        use PartFeature::{
            AutoMode, Cooling, Heating, LiftPosition, RunningState, SystemModeCool, SystemModeHeat,
            SystemModeOff,
        };
        let check = |features: &[PartFeature]| DeviceKind::Thermostat.check_features(features);
        for features in [
            &[Heating][..],
            &[Cooling],
            &[Heating, Cooling],
            &[Heating, Cooling, AutoMode],
            &[Heating, SystemModeOff, SystemModeHeat, RunningState],
            &[Cooling, SystemModeCool],
            &[Heating, Cooling, AutoMode, SystemModeHeat, SystemModeCool],
        ] {
            assert_eq!(check(features), Ok(()), "{features:?}");
        }
        for (features, text) in [
            (&[][..], "neither heats nor cools"),
            (&[SystemModeOff, RunningState], "neither heats nor cools"),
            (
                &[Heating, AutoMode],
                "AutoMode, which needs Heating and Cooling",
            ),
            (
                &[Cooling, AutoMode],
                "AutoMode, which needs Heating and Cooling",
            ),
            (
                &[Cooling, SystemModeHeat],
                "SystemModeHeat, which needs Heating",
            ),
            (
                &[Heating, SystemModeCool],
                "SystemModeCool, which needs Cooling",
            ),
            (
                &[Heating, LiftPosition],
                "LiftPosition, which its kind `thermostat`",
            ),
        ] {
            let reason = check(features).unwrap_err();
            assert!(reason.contains(text), "{features:?}: {reason}");
        }
        // Other kinds take their own features, or none.
        assert_eq!(DeviceKind::OnOffLight.check_features(&[]), Ok(()));
        assert_eq!(
            DeviceKind::WindowCovering.check_features(&[LiftPosition]),
            Ok(())
        );
        assert!(
            DeviceKind::WindowCovering
                .check_features(&[Heating])
                .unwrap_err()
                .contains("Heating, which its kind `window-covering`")
        );
    }

    fn switch(features: &[PartFeature]) -> ClusterSpec {
        DeviceKind::GenericSwitch
            .clusters_with(Features::of(features))
            .into_iter()
            .find(|c| c.id == sw::CLUSTER)
            .unwrap()
    }

    #[test]
    fn the_features_of_a_switch_select_its_feature_map_attributes_and_events() {
        use PartFeature::{SwitchLongPress, SwitchMultiPress, SwitchRelease};
        let attributes = |cluster: &ClusterSpec| -> vec::Vec<Attribute> {
            cluster.attributes.iter().map(|a| a.attribute).collect()
        };
        let positions = [Attribute::NumberOfPositions, Attribute::CurrentPosition];
        let with_max = [
            Attribute::NumberOfPositions,
            Attribute::CurrentPosition,
            Attribute::MultiPressMax,
        ];
        for (features, feature_map, expected_attributes, events) in [
            // Momentary only: the start of a press and nothing else.
            (&[][..], 0x02, &positions[..], &[sw::INITIAL_PRESS][..]),
            (
                &[SwitchRelease],
                0x06,
                &positions,
                &[sw::INITIAL_PRESS, sw::SHORT_RELEASE],
            ),
            (
                &[SwitchRelease, SwitchLongPress],
                0x0E,
                &positions,
                &[
                    sw::INITIAL_PRESS,
                    sw::LONG_PRESS,
                    sw::SHORT_RELEASE,
                    sw::LONG_RELEASE,
                ],
            ),
            (
                &[SwitchRelease, SwitchMultiPress],
                0x16,
                &with_max,
                &[
                    sw::INITIAL_PRESS,
                    sw::SHORT_RELEASE,
                    sw::MULTI_PRESS_ONGOING,
                    sw::MULTI_PRESS_COMPLETE,
                ],
            ),
            (
                &[SwitchRelease, SwitchLongPress, SwitchMultiPress],
                0x1E,
                &with_max,
                &[
                    sw::INITIAL_PRESS,
                    sw::LONG_PRESS,
                    sw::SHORT_RELEASE,
                    sw::LONG_RELEASE,
                    sw::MULTI_PRESS_ONGOING,
                    sw::MULTI_PRESS_COMPLETE,
                ],
            ),
        ] {
            assert_eq!(
                DeviceKind::GenericSwitch.check_features(features),
                Ok(()),
                "{features:?}"
            );
            let cluster = switch(features);
            assert_eq!(cluster.feature_map, feature_map, "{features:?}");
            assert_eq!(attributes(&cluster), expected_attributes, "{features:?}");
            assert_eq!(cluster.events, events, "{features:?}");
            assert!(cluster.commands.is_empty());
            // The adapter supplies nothing: every attribute has the cluster's default.
            assert!(
                DeviceKind::GenericSwitch
                    .required_attributes_with(features)
                    .is_empty()
            );
        }
        let multi = switch(&[SwitchRelease, SwitchMultiPress]);
        let max = multi.attribute(Attribute::MultiPressMax).unwrap();
        assert_eq!(max.initial, Initial::Default(Value::U8(2)));
        assert!(max.check(&Value::U8(1)).is_err());
        assert_eq!(max.check(&Value::U8(3)), Ok(Value::U8(3)));
    }

    #[test]
    fn a_switch_has_no_long_press_or_multi_press_without_its_release() {
        use PartFeature::{Heating, SwitchLongPress, SwitchMultiPress, SwitchRelease};
        let check = |features: &[PartFeature]| DeviceKind::GenericSwitch.check_features(features);
        for (features, text) in [
            (
                &[SwitchLongPress][..],
                "SwitchLongPress, which needs SwitchRelease",
            ),
            (
                &[SwitchMultiPress],
                "SwitchMultiPress, which needs SwitchRelease",
            ),
            (
                &[SwitchLongPress, SwitchMultiPress],
                "SwitchLongPress, which needs SwitchRelease",
            ),
            (
                &[SwitchRelease, Heating],
                "Heating, which its kind `generic-switch`",
            ),
        ] {
            let reason = check(features).unwrap_err();
            assert!(reason.contains(text), "{features:?}: {reason}");
        }
        assert!(
            DeviceKind::OnOffLight
                .check_features(&[SwitchRelease])
                .unwrap_err()
                .contains("SwitchRelease, which its kind `on-off-light`")
        );
    }

    #[test]
    fn color_features_select_attributes_and_commands() {
        let ct = DeviceKind::ColorTemperatureLight.clusters();
        let ct = ct.iter().find(|c| c.id == color_control::CLUSTER).unwrap();
        assert_eq!(ct.feature_map, color_control::FEATURE_COLOR_TEMPERATURE);
        assert!(ct.attribute(Attribute::CurrentHue).is_none());
        assert!(ct.attribute(Attribute::ColorTemperatureMireds).is_some());
        assert!(!ct.commands.contains(&color_control::MOVE_TO_HUE));
        assert!(
            ct.commands
                .contains(&color_control::MOVE_TO_COLOR_TEMPERATURE)
        );

        let extended = DeviceKind::ExtendedColorLight.clusters();
        let extended = extended
            .iter()
            .find(|c| c.id == color_control::CLUSTER)
            .unwrap();
        assert_eq!(extended.feature_map, 0x19);
        assert!(extended.attribute(Attribute::CurrentHue).is_some());
        assert!(extended.attribute(Attribute::CurrentX).is_some());
        assert!(extended.commands.contains(&color_control::MOVE_TO_COLOR));
        assert_eq!(
            extended
                .attribute(Attribute::Raw(
                    color_control::CLUSTER,
                    color_control::COLOR_CAPABILITIES
                ))
                .unwrap()
                .initial,
            Initial::Default(Value::U16(0x19))
        );
    }

    #[test]
    fn check_normalises_width_and_enforces_range_and_nullability() {
        let level = AttributeSpec::new(
            Attribute::CurrentLevel,
            Kind::U8,
            Initial::Required,
            Access::ReadOnly,
        )
        .nullable()
        .range(1, 254);
        assert_eq!(level.check(&Value::U16(7)), Ok(Value::U8(7)));
        assert_eq!(level.check(&Value::Null), Ok(Value::Null));
        assert!(level.check(&Value::U8(0)).unwrap_err().contains("1..=254"));
        assert!(level.check(&Value::U16(300)).unwrap_err().contains("u8"));
        assert!(level.check(&Value::I8(3)).unwrap_err().contains("i8"));
        assert!(
            level
                .check(&Value::Bool(true))
                .unwrap_err()
                .contains("bool")
        );

        let on = AttributeSpec::new(
            Attribute::OnOff,
            Kind::Bool,
            Initial::Required,
            Access::ReadOnly,
        );
        assert!(on.check(&Value::Null).unwrap_err().contains("null"));
        assert_eq!(on.check(&Value::Bool(true)), Ok(Value::Bool(true)));

        let raw = AttributeSpec::raw(
            Attribute::Raw(color_control::CLUSTER, identify::IDENTIFY_TIME),
            false,
        );
        assert_eq!(raw.check(&Value::List(vec![])), Ok(Value::List(vec![])));
    }
}
