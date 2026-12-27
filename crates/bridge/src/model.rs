//! The device model adapters work with: keys, specifications, typed attributes and events.
//!
//! Adapters describe a device as a [`DeviceSpec`] (a stable key, a name and one part per device
//! kind), feed values through typed [`Attribute`]s and report switch input as [`DeviceEvent`]s.
//! None of this names a cluster or an attribute id; the [`Attribute::Raw`] and
//! [`DeviceEvent::Raw`] escapes exist for the clusters a part lists on top of its kind.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use matter_rs_engine::{
    AttributeId, ClusterDescription, ClusterId, DeviceType, EventId, Value, VendorId,
};

use crate::error::Error;
use crate::ids::{
    boolean_state, color_control, identify, illuminance_measurement, level_control,
    occupancy_sensing, on_off, pressure_measurement, relative_humidity_measurement, switch,
    temperature_measurement, thermostat, window_covering,
};
use crate::kinds::DeviceKind;

/// The longest device key, in bytes.
///
/// The key is part of every storage key of the device (`bridge/attributes/<key>/...`), and a
/// storage back-end may limit the length of a key; 64 bytes leave room for the rest.
pub const MAX_DEVICE_KEY_LENGTH: usize = 64;

/// The stable identity of a bridged device: the id the configuration gives it.
///
/// The key decides which endpoint numbers a device gets back after a restart and under which
/// storage keys its persisted attributes live, so it must not change for the lifetime of the
/// device. It is a non-empty string of at most [`MAX_DEVICE_KEY_LENGTH`] bytes without control
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceKey(String);

impl DeviceKey {
    /// Validates and wraps a key.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidKey`] when the key is empty, longer than [`MAX_DEVICE_KEY_LENGTH`] bytes
    /// or contains a control character.
    pub fn new(key: impl Into<String>) -> Result<Self, Error> {
        let key = key.into();
        if key.is_empty() {
            return Err(Error::InvalidKey {
                reason: "the key is empty",
            });
        }
        if key.len() > MAX_DEVICE_KEY_LENGTH {
            return Err(Error::InvalidKey {
                reason: "the key is longer than 64 bytes",
            });
        }
        if key.chars().any(char::is_control) {
            return Err(Error::InvalidKey {
                reason: "the key contains a control character",
            });
        }
        Ok(Self(key))
    }

    /// The key as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<&str> for DeviceKey {
    type Error = Error;

    fn try_from(key: &str) -> Result<Self, Self::Error> {
        Self::new(key)
    }
}

impl TryFrom<String> for DeviceKey {
    type Error = Error;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        Self::new(key)
    }
}

/// The index of a part within a device, in the order of [`DeviceSpec::parts`].
pub type PartIndex = u16;

/// The most parts a device may have.
pub const MAX_PARTS: usize = 64;

/// How many endpoints a device with `parts` parts takes on the node in the
/// [`Composed`](Layout::Composed) layout: one for a device with a single part, and the Bridged
/// Node parent endpoint plus one endpoint per part for a composed device. A device has at least
/// one part, so `0` counts as one. [`Layout::endpoint_count`] counts for either layout.
///
/// This is the rule the bridge plans its endpoints by; whoever sizes the node for a set of
/// devices (the configuration does, for the engine's endpoint capacity) uses it instead of
/// repeating it.
#[must_use]
pub const fn endpoint_count(parts: usize) -> usize {
    Layout::Composed.endpoint_count(parts)
}

/// How a device with several parts is shown to controllers.
///
/// A device with a single part is one bridged device in either layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layout {
    /// One bridged device: a Bridged Node parent endpoint with the device's name, and one child
    /// endpoint per part.
    #[default]
    Composed,
    /// One bridged device per part, each with its own name ([`DeviceSpec::part_name`]) and
    /// unique id ([`part_unique_id`](crate::part_unique_id)), and no parent endpoint. The
    /// parts still belong to one device: they share its reachability and its key.
    Split,
}

impl Layout {
    /// Every layout.
    pub const ALL: [Self; 2] = [Self::Composed, Self::Split];

    /// How many endpoints a device with `parts` parts takes on the node: one per part, plus
    /// the parent endpoint of a composed device. A device has at least one part, so `0` counts
    /// as one.
    #[must_use]
    pub const fn endpoint_count(self, parts: usize) -> usize {
        match self {
            _ if parts <= 1 => 1,
            Self::Composed => parts + 1,
            Self::Split => parts,
        }
    }

    /// The name of the layout in the configuration: `composed` or `split`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Composed => "composed",
            Self::Split => "split",
        }
    }

    /// The layout of a name as [`name`](Self::name) gives it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|layout| layout.name() == name)
    }
}

/// What an adapter adds to the bridge: a device with one or more parts.
///
/// A device with one part is a plain bridged device: one endpoint that carries the part's device
/// type and the Bridged Node device type. A device with several parts is composed by default: a
/// Bridged Node endpoint as parent and one child endpoint per part, with semantic tags on
/// children that share a kind (see [`PartSpec::tags`]). In the [`Split`](Layout::Split) layout
/// each part is a plain bridged device of its own instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSpec {
    /// The stable key of the device.
    pub key: DeviceKey,
    /// The user-visible name, served as the `NodeLabel` of the device until a controller renames
    /// it.
    pub name: String,
    /// The parts of the device, at least one and at most [`MAX_PARTS`].
    pub parts: Vec<PartSpec>,
    /// How a device with several parts is shown; meaningless for a single part.
    pub layout: Layout,
}

impl DeviceSpec {
    /// A device with one part of the given kind.
    #[must_use]
    pub fn single(key: DeviceKey, name: impl Into<String>, kind: DeviceKind) -> Self {
        Self {
            key,
            name: name.into(),
            parts: alloc::vec![PartSpec::new(kind)],
            layout: Layout::Composed,
        }
    }

    /// Whether the device is composed of several parts under a parent endpoint.
    #[must_use]
    pub fn is_composed(&self) -> bool {
        self.parts.len() > 1 && self.layout == Layout::Composed
    }

    /// Whether the device's several parts are bridged devices of their own.
    #[must_use]
    pub fn is_split(&self) -> bool {
        self.parts.len() > 1 && self.layout == Layout::Split
    }

    /// How many endpoints the device takes on the node, see [`Layout::endpoint_count`].
    #[must_use]
    pub fn endpoint_count(&self) -> usize {
        self.layout.endpoint_count(self.parts.len())
    }

    /// The name of a part as a bridged device of its own, which the [`Split`](Layout::Split)
    /// layout serves as the part's `NodeLabel`: the part's own [`name`](PartSpec::name) when it
    /// has one, else the device's name and the part's label (or, without a label, its position
    /// counted from 1), see [`part_name`]. `None` for a part the device does not have.
    #[must_use]
    pub fn part_name(&self, part: PartIndex) -> Option<String> {
        let spec = self.parts.get(usize::from(part))?;
        if let Some(name) = &spec.name {
            return Some(name.clone());
        }
        Some(match &spec.label {
            Some(label) => part_name(&self.name, label),
            None => part_name(&self.name, &alloc::format!("{}", u32::from(part) + 1)),
        })
    }
}

/// The longest `NodeLabel`, in characters.
const MAX_NAME_LENGTH: usize = 32;

/// A device name and a part label joined into one name of at most 32 characters.
///
/// The label is kept whole, because it is what tells the parts of one device apart; the device
/// name is cut at the last word boundary that leaves room for it (or within the word when its
/// first word alone is too long), and dropped when the label alone fills the 32 characters.
#[must_use]
pub fn part_name(device: &str, label: &str) -> String {
    let label = label.trim();
    let device = device.trim();
    let label_length = label.chars().count();
    if label_length >= MAX_NAME_LENGTH - 1 || device.is_empty() {
        return label.chars().take(MAX_NAME_LENGTH).collect();
    }
    if label.is_empty() {
        return device.chars().take(MAX_NAME_LENGTH).collect();
    }
    // Room for the device name: the label and one space take the rest.
    let room = MAX_NAME_LENGTH - 1 - label_length;
    let shortened = cut_at_word(device, room);
    let mut name = String::with_capacity(shortened.len() + 1 + label.len());
    name.push_str(shortened);
    name.push(' ');
    name.push_str(label);
    name
}

/// The longest prefix of `text` of at most `room` characters that ends at a word boundary,
/// without trailing white space; the first `room` characters when the first word is longer.
fn cut_at_word(text: &str, room: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(room) else {
        return text;
    };
    let (head, rest) = text.split_at(end);
    if rest.starts_with(char::is_whitespace) {
        return head.trim_end();
    }
    match head.rfind(char::is_whitespace) {
        Some(space) if !head[..space].trim_end().is_empty() => head[..space].trim_end(),
        _ => head,
    }
}

/// What a part can do beyond the least its kind does.
///
/// A kind is a device type with the clusters and features every device of the type has. Some
/// kinds have more to offer when the device behind them does: a window covering always opens,
/// closes and stops, and only some report and take a position. A part names what its device
/// has in [`PartSpec::features`]; the bridge then serves the attributes, commands and cluster
/// features that go with it. A feature the kind of the part does not have is an error when
/// the device is added (see [`DeviceKind::has_feature`]).
///
/// A thermostat is nothing without features: it heats, cools or both, and its part says which
/// ([`Heating`](Self::Heating), [`Cooling`](Self::Cooling)). The part also names the system
/// modes a controller may switch to, because devices differ in them: many radiator valves
/// cannot be switched off, and a mode the device does not have must be refused, not passed on.
///
/// A generic switch is a momentary switch that reports at least the start of a press
/// (`InitialPress`). What else its button reports is a feature of the part
/// ([`SwitchRelease`](Self::SwitchRelease), [`SwitchLongPress`](Self::SwitchLongPress),
/// [`SwitchMultiPress`](Self::SwitchMultiPress)), so that a controller never offers an
/// automation for a gesture the button cannot make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum PartFeature {
    /// A window covering that reports its lift position and moves to one: the Window Covering
    /// feature `PositionAwareLift` with [`Attribute::LiftPosition`],
    /// [`Attribute::TargetLiftPosition`] and the `GoToLiftPercentage` command.
    LiftPosition,
    /// A window covering whose slats tilt, with a tilt position it reports and moves to: the
    /// Window Covering features `Tilt` and `PositionAwareTilt` with
    /// [`Attribute::TiltPosition`], [`Attribute::TargetTiltPosition`] and the
    /// `GoToTiltPercentage` command.
    TiltPosition,
    /// A window covering whose adapter reports whether it moves, through
    /// [`Attribute::CoveringOperationalStatus`]. Without it the bridge derives the movement
    /// from the commands it passes on and the positions the adapter reports.
    MovementReports,
    /// A thermostat that heats to a setpoint: the Thermostat feature `Heating` with
    /// [`Attribute::OccupiedHeatingSetpoint`] and its limits,
    /// [`Attribute::AbsMinHeatSetpointLimit`] and [`Attribute::AbsMaxHeatSetpointLimit`], all
    /// of which the adapter supplies. A thermostat has this feature,
    /// [`Cooling`](Self::Cooling) or both.
    Heating,
    /// A thermostat that cools to a setpoint: the Thermostat feature `Cooling` with
    /// [`Attribute::OccupiedCoolingSetpoint`] and its limits,
    /// [`Attribute::AbsMinCoolSetpointLimit`] and [`Attribute::AbsMaxCoolSetpointLimit`].
    Cooling,
    /// A thermostat that heats or cools as needed on its own: the Thermostat feature
    /// `AutoMode` with the system mode `Auto` and [`Attribute::MinSetpointDeadBand`], which
    /// the adapter supplies and the bridge keeps between the two setpoints. Needs
    /// [`Heating`](Self::Heating) and [`Cooling`](Self::Cooling).
    AutoMode,
    /// A thermostat whose adapter reports whether it heats or cools right now, through
    /// [`Attribute::ThermostatRunningState`]. Without it the attribute is not served.
    RunningState,
    /// A thermostat that a controller may switch off (system mode `Off`).
    SystemModeOff,
    /// A thermostat that a controller may switch to heating only (system mode `Heat`). Needs
    /// [`Heating`](Self::Heating).
    SystemModeHeat,
    /// A thermostat that a controller may switch to cooling only (system mode `Cool`). Needs
    /// [`Cooling`](Self::Cooling).
    SystemModeCool,
    /// A generic switch that reports when it is released: the Switch feature
    /// `MomentarySwitchRelease` with the `ShortRelease` event.
    SwitchRelease,
    /// A generic switch that reports a long press: the Switch feature
    /// `MomentarySwitchLongPress` with the `LongPress` and `LongRelease` events. Needs
    /// [`SwitchRelease`](Self::SwitchRelease), as the Switch cluster prescribes.
    SwitchLongPress,
    /// A generic switch that counts presses in a row: the Switch feature
    /// `MomentarySwitchMultiPress` with [`Attribute::MultiPressMax`] and the
    /// `MultiPressOngoing` and `MultiPressComplete` events. Needs
    /// [`SwitchRelease`](Self::SwitchRelease), as the Switch cluster prescribes.
    SwitchMultiPress,
}

impl PartFeature {
    /// Every feature.
    pub const ALL: [Self; 13] = [
        Self::LiftPosition,
        Self::TiltPosition,
        Self::MovementReports,
        Self::Heating,
        Self::Cooling,
        Self::AutoMode,
        Self::RunningState,
        Self::SystemModeOff,
        Self::SystemModeHeat,
        Self::SystemModeCool,
        Self::SwitchRelease,
        Self::SwitchLongPress,
        Self::SwitchMultiPress,
    ];

    const fn bit(self) -> u16 {
        match self {
            Self::LiftPosition => 1 << 0,
            Self::TiltPosition => 1 << 1,
            Self::MovementReports => 1 << 2,
            Self::Heating => 1 << 3,
            Self::Cooling => 1 << 4,
            Self::AutoMode => 1 << 5,
            Self::RunningState => 1 << 6,
            Self::SystemModeOff => 1 << 7,
            Self::SystemModeHeat => 1 << 8,
            Self::SystemModeCool => 1 << 9,
            Self::SwitchRelease => 1 << 10,
            Self::SwitchLongPress => 1 << 11,
            Self::SwitchMultiPress => 1 << 12,
        }
    }
}

/// The features of a part as a set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Features(u16);

impl Features {
    /// No feature.
    pub(crate) const NONE: Self = Self(0);

    /// The set of the listed features; one that is listed twice counts once.
    pub(crate) fn of(features: &[PartFeature]) -> Self {
        Self(
            features
                .iter()
                .fold(0, |bits, feature| bits | feature.bit()),
        )
    }

    /// Whether the set has the feature.
    pub(crate) const fn has(self, feature: PartFeature) -> bool {
        self.0 & feature.bit() != 0
    }

    /// The set as bits, one per feature; the same for the same set in every run.
    pub(crate) const fn bits(self) -> u16 {
        self.0
    }
}

/// One part of a device: a device kind with an optional label and semantic tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartSpec {
    /// The device kind of the part.
    pub kind: DeviceKind,
    /// What the part can do beyond the least its kind does; empty for most parts.
    pub features: Vec<PartFeature>,
    /// A label for the part of a composed device, served as the label of its semantic tag. In
    /// the [`Split`](Layout::Split) layout it is part of the part's name instead.
    pub label: Option<String>,
    /// The name of the part as a bridged device of its own, in the [`Split`](Layout::Split)
    /// layout; without it the part is named after the device and its label
    /// ([`DeviceSpec::part_name`]). Not served in the composed layout.
    pub name: Option<String>,
    /// Semantic tags of the part of a composed device. When empty, the bridge adds a `Common
    /// Number` tag (`One`, `Two`, ...) to every part that shares its kind with another part, and
    /// to every part with a label.
    pub tags: Vec<SemanticTag>,
    /// Clusters the part serves on top of those of its kind, for example a vendor cluster.
    ///
    /// Commands and writes on these clusters reach the adapter unchanged as
    /// [`DeviceCommand::Raw`](crate::DeviceCommand::Raw) and
    /// [`DeviceCommand::Write`](crate::DeviceCommand::Write); their values are set through
    /// [`Attribute::Raw`]. Every listed attribute needs an initial value; the clusters of the kind,
    /// the Descriptor and the Bridged Device Basic Information clusters cannot be listed here.
    pub extra_clusters: Vec<ClusterDescription>,
    /// Device types the endpoint of the part carries beside the one of its kind: utility
    /// device types such as the Electrical Sensor
    /// ([`ids::device_type::ELECTRICAL_SENSOR`](crate::ids::device_type::ELECTRICAL_SENSOR))
    /// of a plug that measures, which add something to an endpoint without saying what it
    /// is. The Descriptor lists them after the device type of the kind. The clusters such a
    /// device type requires are [`extra_clusters`](Self::extra_clusters) of the part: the
    /// bridge serves what the part lists and adds nothing of its own. Empty for most parts;
    /// the device type of the kind and the Bridged Node cannot be listed here.
    pub device_types: Vec<DeviceType>,
    /// How long a window covering whose movement the bridge derives may move without a position
    /// report before the bridge ends the movement; `None` is [`DEFAULT_TRAVEL_TIMEOUT`].
    /// Meaningless for other parts and for coverings with [`PartFeature::MovementReports`],
    /// whose adapter says itself when they stop.
    pub travel_timeout: Option<core::time::Duration>,
}

/// The time a covering whose movement the bridge derives may move without a position report.
pub const DEFAULT_TRAVEL_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(120);

impl PartSpec {
    /// A part of the given kind without label, tags or extra clusters.
    #[must_use]
    pub fn new(kind: DeviceKind) -> Self {
        Self {
            kind,
            features: Vec::new(),
            label: None,
            name: None,
            tags: Vec::new(),
            extra_clusters: Vec::new(),
            device_types: Vec::new(),
            travel_timeout: None,
        }
    }

    /// Sets the name the part has as a bridged device of its own.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets how long a derived movement may last without a position report.
    #[must_use]
    pub fn with_travel_timeout(mut self, timeout: core::time::Duration) -> Self {
        self.travel_timeout = Some(timeout);
        self
    }

    /// Adds a feature.
    #[must_use]
    pub fn with_feature(mut self, feature: PartFeature) -> Self {
        self.features.push(feature);
        self
    }

    /// Sets the label.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Adds a semantic tag.
    #[must_use]
    pub fn with_tag(mut self, tag: SemanticTag) -> Self {
        self.tags.push(tag);
        self
    }

    /// Adds an extra cluster.
    #[must_use]
    pub fn with_extra_cluster(mut self, cluster: ClusterDescription) -> Self {
        self.extra_clusters.push(cluster);
        self
    }

    /// Adds a device type the endpoint carries beside the one of its kind.
    #[must_use]
    pub fn with_device_type(mut self, device_type: DeviceType) -> Self {
        self.device_types.push(device_type);
        self
    }
}

/// A semantic tag of the Descriptor cluster's `TagList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticTag {
    /// The vendor that defines the namespace; `None` for a standard namespace.
    pub manufacturer_code: Option<VendorId>,
    /// The namespace id.
    pub namespace: u8,
    /// The tag within the namespace.
    pub tag: u8,
    /// A label, where the namespace allows one.
    pub label: Option<String>,
}

impl SemanticTag {
    /// A tag of a standard namespace.
    #[must_use]
    pub const fn standard(namespace: u8, tag: u8) -> Self {
        Self {
            manufacturer_code: None,
            namespace,
            tag,
            label: None,
        }
    }

    /// Sets the label.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// The tag as the `SemanticTagStruct` value of the Descriptor cluster.
    #[must_use]
    pub fn to_value(&self) -> Value {
        use crate::ids::descriptor::{
            TAG_FIELD_LABEL, TAG_FIELD_MANUFACTURER_CODE, TAG_FIELD_NAMESPACE, TAG_FIELD_TAG,
        };
        let mut fields = alloc::vec![
            (
                TAG_FIELD_MANUFACTURER_CODE,
                Value::from(self.manufacturer_code.map(VendorId::raw)),
            ),
            (TAG_FIELD_NAMESPACE, Value::U8(self.namespace)),
            (TAG_FIELD_TAG, Value::U8(self.tag)),
        ];
        if let Some(label) = &self.label {
            fields.push((TAG_FIELD_LABEL, Value::from(label.as_str())));
        }
        Value::Struct(fields)
    }
}

/// A typed attribute of a bridged device.
///
/// Every variant names one attribute of one cluster a device kind serves; [`Attribute::path`]
/// gives the ids. Adapters use these to supply initial values and to report changes; the
/// [`Attribute::Raw`] escape addresses an attribute by its ids, for the extra clusters of a part
/// or for attributes without a typed name.
///
/// Measurement units are those of the Matter clusters: temperatures in hundredths of a degree
/// Celsius, humidity in hundredths of a percent, pressure in tenths of a kilopascal, illuminance
/// as `10000 * log10(lux) + 1`, colour temperature in mireds, the positions of a window covering
/// in hundredths of a percent with `0` fully open and `10000` fully closed, the temperatures of
/// a thermostat in hundredths of a degree Celsius and its dead band in tenths of a degree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Attribute {
    /// On/Off `OnOff`: whether the device is on.
    OnOff,
    /// On/Off `OnTime` in tenths of a second.
    OnTime,
    /// On/Off `OffWaitTime` in tenths of a second.
    OffWaitTime,
    /// On/Off `StartUpOnOff`: `0` off, `1` on, `2` toggle, null previous state.
    StartUpOnOff,
    /// Level Control `CurrentLevel`, `1..=254`, nullable.
    CurrentLevel,
    /// Level Control `RemainingTime` in tenths of a second.
    LevelRemainingTime,
    /// Level Control `OnLevel`, the level an `On` command sets, nullable.
    OnLevel,
    /// Level Control `Options` bitmap; bit 0 is `ExecuteIfOff`.
    LevelOptions,
    /// Level Control `StartUpCurrentLevel`: `0` minimum, `1..=254` that level, `255` or null
    /// the previous level.
    StartUpCurrentLevel,
    /// Color Control `CurrentHue`, `0..=254`.
    CurrentHue,
    /// Color Control `CurrentSaturation`, `0..=254`.
    CurrentSaturation,
    /// Color Control `RemainingTime` in tenths of a second.
    ColorRemainingTime,
    /// Color Control `CurrentX`, `0..=0xFEFF`.
    CurrentX,
    /// Color Control `CurrentY`, `0..=0xFEFF`.
    CurrentY,
    /// Color Control `ColorTemperatureMireds`.
    ColorTemperatureMireds,
    /// Color Control `ColorMode`: `0` hue and saturation, `1` x and y, `2` colour temperature.
    ColorMode,
    /// Color Control `Options` bitmap; bit 0 is `ExecuteIfOff`.
    ColorOptions,
    /// Color Control `ColorTempPhysicalMinMireds`: the coldest colour temperature the device
    /// can produce.
    ColorTempPhysicalMinMireds,
    /// Color Control `ColorTempPhysicalMaxMireds`: the warmest colour temperature the device
    /// can produce.
    ColorTempPhysicalMaxMireds,
    /// Color Control `StartUpColorTemperatureMireds`, nullable.
    StartUpColorTemperatureMireds,
    /// Boolean State `StateValue`: for a contact sensor, `true` means closed.
    StateValue,
    /// Temperature Measurement `MeasuredValue`, nullable.
    Temperature,
    /// Temperature Measurement `MinMeasuredValue`, nullable.
    TemperatureMin,
    /// Temperature Measurement `MaxMeasuredValue`, nullable.
    TemperatureMax,
    /// Relative Humidity Measurement `MeasuredValue`, nullable.
    Humidity,
    /// Relative Humidity Measurement `MinMeasuredValue`, nullable.
    HumidityMin,
    /// Relative Humidity Measurement `MaxMeasuredValue`, nullable.
    HumidityMax,
    /// Pressure Measurement `MeasuredValue`, nullable.
    Pressure,
    /// Pressure Measurement `MinMeasuredValue`, nullable.
    PressureMin,
    /// Pressure Measurement `MaxMeasuredValue`, nullable.
    PressureMax,
    /// Illuminance Measurement `MeasuredValue`, nullable.
    Illuminance,
    /// Illuminance Measurement `MinMeasuredValue`, nullable.
    IlluminanceMin,
    /// Illuminance Measurement `MaxMeasuredValue`, nullable.
    IlluminanceMax,
    /// Occupancy Sensing `Occupancy` bitmap; bit 0 is `Occupied`.
    Occupancy,
    /// Occupancy Sensing `OccupancySensorType`.
    OccupancySensorType,
    /// Occupancy Sensing `OccupancySensorTypeBitmap`.
    OccupancySensorTypeBitmap,
    /// Switch `NumberOfPositions`, at least 2.
    NumberOfPositions,
    /// Switch `CurrentPosition`.
    CurrentPosition,
    /// Switch `MultiPressMax`, at least 2.
    MultiPressMax,
    /// Window Covering `CurrentPositionLiftPercent100ths`, `0` (open) to `10000` (closed),
    /// nullable. Served by a part with [`PartFeature::LiftPosition`].
    LiftPosition,
    /// Window Covering `CurrentPositionTiltPercent100ths`, `0` (open) to `10000` (closed),
    /// nullable. Served by a part with [`PartFeature::TiltPosition`].
    TiltPosition,
    /// Window Covering `TargetPositionLiftPercent100ths`, nullable: where the last command
    /// sends the lift. The bridge sets it; it follows the reported position once the covering
    /// has stopped.
    TargetLiftPosition,
    /// Window Covering `TargetPositionTiltPercent100ths`, nullable; as the lift target.
    TargetTiltPosition,
    /// Window Covering `OperationalStatus` bitmap: two bits each for the covering as a whole
    /// (bits 0 and 1), its lift (bits 2 and 3) and its tilt (bits 4 and 5), each `0` stopped,
    /// `1` opening, `2` closing. The bridge derives it unless the part has
    /// [`PartFeature::MovementReports`], in which case the adapter reports it.
    CoveringOperationalStatus,
    /// Thermostat `LocalTemperature` in hundredths of a degree Celsius, nullable: the
    /// temperature the thermostat measures.
    LocalTemperature,
    /// Thermostat `OccupiedHeatingSetpoint` in hundredths of a degree Celsius. Served by a
    /// part with [`PartFeature::Heating`]. A controller writes it within the heating limits.
    OccupiedHeatingSetpoint,
    /// Thermostat `OccupiedCoolingSetpoint` in hundredths of a degree Celsius. Served by a
    /// part with [`PartFeature::Cooling`]. A controller writes it within the cooling limits.
    OccupiedCoolingSetpoint,
    /// Thermostat `AbsMinHeatSetpointLimit`: the lowest heating setpoint the device takes.
    /// The bridge serves the same value as `MinHeatSetpointLimit`: it has no narrower limit
    /// of its own.
    AbsMinHeatSetpointLimit,
    /// Thermostat `AbsMaxHeatSetpointLimit`: the highest heating setpoint the device takes;
    /// also served as `MaxHeatSetpointLimit`.
    AbsMaxHeatSetpointLimit,
    /// Thermostat `AbsMinCoolSetpointLimit`: the lowest cooling setpoint the device takes;
    /// also served as `MinCoolSetpointLimit`.
    AbsMinCoolSetpointLimit,
    /// Thermostat `AbsMaxCoolSetpointLimit`: the highest cooling setpoint the device takes;
    /// also served as `MaxCoolSetpointLimit`.
    AbsMaxCoolSetpointLimit,
    /// Thermostat `MinSetpointDeadBand` in tenths of a degree, `0..=127`: how far the cooling
    /// setpoint stays above the heating setpoint. Served by a part with
    /// [`PartFeature::AutoMode`].
    MinSetpointDeadBand,
    /// Thermostat `SystemMode`: `0` off, `1` auto, `3` cool, `4` heat (and the cluster's other
    /// modes up to `9`, which an adapter may report and no controller can set).
    SystemMode,
    /// Thermostat `ThermostatRunningState` bitmap: bit 0 heating, bit 1 cooling, bit 2 fan.
    /// Served by a part with [`PartFeature::RunningState`].
    ThermostatRunningState,
    /// Identify `IdentifyTime` in seconds.
    IdentifyTime,
    /// Identify `IdentifyType`: `0` none, `1` light output, `2` visible indicator, `3` audible
    /// beep, `4` display, `5` actuator.
    IdentifyType,
    /// An attribute by its ids.
    Raw(ClusterId, AttributeId),
}

impl Attribute {
    /// The cluster and attribute id of the attribute.
    #[must_use]
    pub const fn path(self) -> (ClusterId, AttributeId) {
        match self {
            Self::OnOff => (on_off::CLUSTER, on_off::ON_OFF),
            Self::OnTime => (on_off::CLUSTER, on_off::ON_TIME),
            Self::OffWaitTime => (on_off::CLUSTER, on_off::OFF_WAIT_TIME),
            Self::StartUpOnOff => (on_off::CLUSTER, on_off::START_UP_ON_OFF),
            Self::CurrentLevel => (level_control::CLUSTER, level_control::CURRENT_LEVEL),
            Self::LevelRemainingTime => (level_control::CLUSTER, level_control::REMAINING_TIME),
            Self::OnLevel => (level_control::CLUSTER, level_control::ON_LEVEL),
            Self::LevelOptions => (level_control::CLUSTER, level_control::OPTIONS),
            Self::StartUpCurrentLevel => (
                level_control::CLUSTER,
                level_control::START_UP_CURRENT_LEVEL,
            ),
            Self::CurrentHue => (color_control::CLUSTER, color_control::CURRENT_HUE),
            Self::CurrentSaturation => (color_control::CLUSTER, color_control::CURRENT_SATURATION),
            Self::ColorRemainingTime => (color_control::CLUSTER, color_control::REMAINING_TIME),
            Self::CurrentX => (color_control::CLUSTER, color_control::CURRENT_X),
            Self::CurrentY => (color_control::CLUSTER, color_control::CURRENT_Y),
            Self::ColorTemperatureMireds => (
                color_control::CLUSTER,
                color_control::COLOR_TEMPERATURE_MIREDS,
            ),
            Self::ColorMode => (color_control::CLUSTER, color_control::COLOR_MODE),
            Self::ColorOptions => (color_control::CLUSTER, color_control::OPTIONS),
            Self::ColorTempPhysicalMinMireds => (
                color_control::CLUSTER,
                color_control::COLOR_TEMP_PHYSICAL_MIN_MIREDS,
            ),
            Self::ColorTempPhysicalMaxMireds => (
                color_control::CLUSTER,
                color_control::COLOR_TEMP_PHYSICAL_MAX_MIREDS,
            ),
            Self::StartUpColorTemperatureMireds => (
                color_control::CLUSTER,
                color_control::START_UP_COLOR_TEMPERATURE_MIREDS,
            ),
            Self::StateValue => (boolean_state::CLUSTER, boolean_state::STATE_VALUE),
            Self::Temperature => (
                temperature_measurement::CLUSTER,
                temperature_measurement::MEASURED_VALUE,
            ),
            Self::TemperatureMin => (
                temperature_measurement::CLUSTER,
                temperature_measurement::MIN_MEASURED_VALUE,
            ),
            Self::TemperatureMax => (
                temperature_measurement::CLUSTER,
                temperature_measurement::MAX_MEASURED_VALUE,
            ),
            Self::Humidity => (
                relative_humidity_measurement::CLUSTER,
                relative_humidity_measurement::MEASURED_VALUE,
            ),
            Self::HumidityMin => (
                relative_humidity_measurement::CLUSTER,
                relative_humidity_measurement::MIN_MEASURED_VALUE,
            ),
            Self::HumidityMax => (
                relative_humidity_measurement::CLUSTER,
                relative_humidity_measurement::MAX_MEASURED_VALUE,
            ),
            Self::Pressure => (
                pressure_measurement::CLUSTER,
                pressure_measurement::MEASURED_VALUE,
            ),
            Self::PressureMin => (
                pressure_measurement::CLUSTER,
                pressure_measurement::MIN_MEASURED_VALUE,
            ),
            Self::PressureMax => (
                pressure_measurement::CLUSTER,
                pressure_measurement::MAX_MEASURED_VALUE,
            ),
            Self::Illuminance => (
                illuminance_measurement::CLUSTER,
                illuminance_measurement::MEASURED_VALUE,
            ),
            Self::IlluminanceMin => (
                illuminance_measurement::CLUSTER,
                illuminance_measurement::MIN_MEASURED_VALUE,
            ),
            Self::IlluminanceMax => (
                illuminance_measurement::CLUSTER,
                illuminance_measurement::MAX_MEASURED_VALUE,
            ),
            Self::Occupancy => (occupancy_sensing::CLUSTER, occupancy_sensing::OCCUPANCY),
            Self::OccupancySensorType => (
                occupancy_sensing::CLUSTER,
                occupancy_sensing::OCCUPANCY_SENSOR_TYPE,
            ),
            Self::OccupancySensorTypeBitmap => (
                occupancy_sensing::CLUSTER,
                occupancy_sensing::OCCUPANCY_SENSOR_TYPE_BITMAP,
            ),
            Self::NumberOfPositions => (switch::CLUSTER, switch::NUMBER_OF_POSITIONS),
            Self::CurrentPosition => (switch::CLUSTER, switch::CURRENT_POSITION),
            Self::MultiPressMax => (switch::CLUSTER, switch::MULTI_PRESS_MAX),
            Self::LiftPosition => (
                window_covering::CLUSTER,
                window_covering::CURRENT_POSITION_LIFT_PERCENT_100THS,
            ),
            Self::TiltPosition => (
                window_covering::CLUSTER,
                window_covering::CURRENT_POSITION_TILT_PERCENT_100THS,
            ),
            Self::TargetLiftPosition => (
                window_covering::CLUSTER,
                window_covering::TARGET_POSITION_LIFT_PERCENT_100THS,
            ),
            Self::TargetTiltPosition => (
                window_covering::CLUSTER,
                window_covering::TARGET_POSITION_TILT_PERCENT_100THS,
            ),
            Self::CoveringOperationalStatus => (
                window_covering::CLUSTER,
                window_covering::OPERATIONAL_STATUS,
            ),
            Self::LocalTemperature => (thermostat::CLUSTER, thermostat::LOCAL_TEMPERATURE),
            Self::OccupiedHeatingSetpoint => {
                (thermostat::CLUSTER, thermostat::OCCUPIED_HEATING_SETPOINT)
            }
            Self::OccupiedCoolingSetpoint => {
                (thermostat::CLUSTER, thermostat::OCCUPIED_COOLING_SETPOINT)
            }
            Self::AbsMinHeatSetpointLimit => {
                (thermostat::CLUSTER, thermostat::ABS_MIN_HEAT_SETPOINT_LIMIT)
            }
            Self::AbsMaxHeatSetpointLimit => {
                (thermostat::CLUSTER, thermostat::ABS_MAX_HEAT_SETPOINT_LIMIT)
            }
            Self::AbsMinCoolSetpointLimit => {
                (thermostat::CLUSTER, thermostat::ABS_MIN_COOL_SETPOINT_LIMIT)
            }
            Self::AbsMaxCoolSetpointLimit => {
                (thermostat::CLUSTER, thermostat::ABS_MAX_COOL_SETPOINT_LIMIT)
            }
            Self::MinSetpointDeadBand => (thermostat::CLUSTER, thermostat::MIN_SETPOINT_DEAD_BAND),
            Self::SystemMode => (thermostat::CLUSTER, thermostat::SYSTEM_MODE),
            Self::ThermostatRunningState => {
                (thermostat::CLUSTER, thermostat::THERMOSTAT_RUNNING_STATE)
            }
            Self::IdentifyTime => (identify::CLUSTER, identify::IDENTIFY_TIME),
            Self::IdentifyType => (identify::CLUSTER, identify::IDENTIFY_TYPE),
            Self::Raw(cluster, attribute) => (cluster, attribute),
        }
    }

    /// Every typed attribute, for tables and tests.
    pub const TYPED: [Self; 56] = [
        Self::OnOff,
        Self::OnTime,
        Self::OffWaitTime,
        Self::StartUpOnOff,
        Self::CurrentLevel,
        Self::LevelRemainingTime,
        Self::OnLevel,
        Self::LevelOptions,
        Self::StartUpCurrentLevel,
        Self::CurrentHue,
        Self::CurrentSaturation,
        Self::ColorRemainingTime,
        Self::CurrentX,
        Self::CurrentY,
        Self::ColorTemperatureMireds,
        Self::ColorMode,
        Self::ColorOptions,
        Self::ColorTempPhysicalMinMireds,
        Self::ColorTempPhysicalMaxMireds,
        Self::StartUpColorTemperatureMireds,
        Self::StateValue,
        Self::Temperature,
        Self::TemperatureMin,
        Self::TemperatureMax,
        Self::Humidity,
        Self::HumidityMin,
        Self::HumidityMax,
        Self::Pressure,
        Self::PressureMin,
        Self::PressureMax,
        Self::Illuminance,
        Self::IlluminanceMin,
        Self::IlluminanceMax,
        Self::Occupancy,
        Self::OccupancySensorType,
        Self::OccupancySensorTypeBitmap,
        Self::NumberOfPositions,
        Self::CurrentPosition,
        Self::MultiPressMax,
        Self::LiftPosition,
        Self::TiltPosition,
        Self::TargetLiftPosition,
        Self::TargetTiltPosition,
        Self::CoveringOperationalStatus,
        Self::LocalTemperature,
        Self::OccupiedHeatingSetpoint,
        Self::OccupiedCoolingSetpoint,
        Self::AbsMinHeatSetpointLimit,
        Self::AbsMaxHeatSetpointLimit,
        Self::AbsMinCoolSetpointLimit,
        Self::AbsMaxCoolSetpointLimit,
        Self::MinSetpointDeadBand,
        Self::SystemMode,
        Self::ThermostatRunningState,
        Self::IdentifyTime,
        Self::IdentifyType,
    ];

    /// The typed attribute for a cluster and attribute id, or [`Attribute::Raw`] when none
    /// exists.
    #[must_use]
    pub fn from_path(cluster: ClusterId, attribute: AttributeId) -> Self {
        Self::TYPED
            .into_iter()
            .find(|typed| typed.path() == (cluster, attribute))
            .unwrap_or(Self::Raw(cluster, attribute))
    }
}

impl fmt::Display for Attribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raw(cluster, attribute) => {
                write!(f, "attribute {attribute} of cluster {cluster}")
            }
            typed => write!(f, "{typed:?}"),
        }
    }
}

/// The values an adapter supplies when it adds a device.
///
/// A value is addressed by the part it belongs to and its typed attribute. Every attribute a
/// kind requires from the adapter must be present; every other attribute may be present and
/// overrides the kind's default. Values are checked against the attribute's type and range when
/// the device is added.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InitialValues {
    values: BTreeMap<(PartIndex, Attribute), Value>,
    /// The attributes whose value is a stand-in, see [`InitialValues::unknown`].
    unknown: Vec<(PartIndex, Attribute)>,
    reachable: Option<bool>,
}

impl InitialValues {
    /// No values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a value for an attribute of a part.
    #[must_use]
    pub fn with(mut self, part: PartIndex, attribute: Attribute, value: impl Into<Value>) -> Self {
        self.values.insert((part, attribute), value.into());
        // A value that is known replaces an earlier stand-in.
        self.unknown.retain(|known| *known != (part, attribute));
        self
    }

    /// Adds a value for an attribute of the first part, for single-part devices.
    #[must_use]
    pub fn value(self, attribute: Attribute, value: impl Into<Value>) -> Self {
        self.with(0, attribute, value)
    }

    /// Says that the adapter does not know the value of an attribute of a part yet, for an
    /// adapter that adds a device before its source has reported.
    ///
    /// For an attribute the kind requires from the adapter, the bridge then picks what it
    /// serves until the first report ([`DeviceHandle::set`](crate::DeviceHandle::set)):
    ///
    /// - null, when the attribute may be null; `stand_in` is not used;
    /// - otherwise the value the adapter reported last, which the bridge remembers across
    ///   restarts for exactly these attributes (see
    ///   [`REMEMBER_INTERVAL`](crate::REMEMBER_INTERVAL));
    /// - otherwise `stand_in`, which is no value of the device. The attribute is then listed
    ///   in [`DeviceHandle::awaited`](crate::DeviceHandle::awaited), and the adapter must keep
    ///   the device unreachable until nothing is awaited any more.
    ///
    /// For an attribute the kind does not require, `stand_in` is an ordinary initial value as
    /// [`with`](Self::with) supplies it.
    #[must_use]
    pub fn unknown(
        mut self,
        part: PartIndex,
        attribute: Attribute,
        stand_in: impl Into<Value>,
    ) -> Self {
        self.values.insert((part, attribute), stand_in.into());
        if !self.unknown.contains(&(part, attribute)) {
            self.unknown.push((part, attribute));
        }
        self
    }

    /// Whether any value was supplied as unknown.
    #[must_use]
    pub fn has_unknown(&self) -> bool {
        !self.unknown.is_empty()
    }

    /// Whether the value of an attribute of a part was supplied as unknown.
    #[must_use]
    pub fn is_unknown(&self, part: PartIndex, attribute: Attribute) -> bool {
        self.unknown.contains(&(part, attribute))
    }

    /// Sets whether the device is reachable when it is added; `true` when not set.
    #[must_use]
    pub fn reachable(mut self, reachable: bool) -> Self {
        self.reachable = Some(reachable);
        self
    }

    /// The value supplied for an attribute of a part.
    #[must_use]
    pub fn get(&self, part: PartIndex, attribute: Attribute) -> Option<&Value> {
        self.values.get(&(part, attribute))
    }

    /// Whether the device starts reachable.
    #[must_use]
    pub fn is_reachable(&self) -> bool {
        self.reachable.unwrap_or(true)
    }

    /// Every supplied value.
    pub fn iter(&self) -> impl Iterator<Item = (PartIndex, Attribute, &Value)> {
        self.values
            .iter()
            .map(|((part, attribute), value)| (*part, *attribute, value))
    }
}

/// Input an adapter reports for a device part that produces events: the presses of a generic
/// switch, or a raw event of an extra cluster.
///
/// Positions are those of the Switch cluster: `0` is the idle position of a momentary switch,
/// `1` and up are the pressed positions.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DeviceEvent {
    /// The switch was pressed; `CurrentPosition` becomes `position`.
    InitialPress {
        /// The pressed position.
        position: u8,
    },
    /// The switch has been held long enough to count as a long press.
    LongPress {
        /// The pressed position.
        position: u8,
    },
    /// The switch was released after a short press; `CurrentPosition` returns to idle.
    ShortRelease {
        /// The position that was released.
        previous_position: u8,
    },
    /// The switch was released after a long press; `CurrentPosition` returns to idle.
    LongRelease {
        /// The position that was released.
        previous_position: u8,
    },
    /// Another press of a multi-press sequence was counted.
    MultiPressOngoing {
        /// The pressed position.
        position: u8,
        /// How many presses have been counted so far, at least 2.
        count: u8,
    },
    /// A multi-press sequence ended.
    MultiPressComplete {
        /// The position that was pressed.
        previous_position: u8,
        /// How many presses the sequence had.
        count: u8,
    },
    /// An event of an extra cluster, by its ids.
    Raw {
        /// The cluster.
        cluster: ClusterId,
        /// The event.
        event: EventId,
        /// The event fields.
        payload: Value,
    },
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use matter_rs_engine::{AttributeId, ClusterId, Value, VendorId};

    use super::{
        Attribute, DeviceKey, DeviceSpec, Features, InitialValues, Layout, MAX_PARTS, PartFeature,
        PartSpec, SemanticTag, endpoint_count, part_name,
    };
    use crate::error::Error;
    use crate::kinds::DeviceKind;

    #[test]
    fn endpoint_count_adds_a_parent_for_composed_devices_only() {
        assert_eq!(endpoint_count(0), 1);
        assert_eq!(endpoint_count(1), 1);
        assert_eq!(endpoint_count(2), 3);
        assert_eq!(endpoint_count(MAX_PARTS), MAX_PARTS + 1);

        let key = DeviceKey::new("strip").unwrap();
        let single = DeviceSpec::single(key.clone(), "Lamp", DeviceKind::OnOffLight);
        assert_eq!(single.endpoint_count(), 1);
        let composed = DeviceSpec {
            layout: crate::Layout::Composed,
            key,
            name: "Strip".into(),
            parts: vec![
                PartSpec::new(DeviceKind::OnOffPlugInUnit),
                PartSpec::new(DeviceKind::TemperatureSensor),
            ],
        };
        assert_eq!(composed.endpoint_count(), 3);
        let split = DeviceSpec {
            layout: Layout::Split,
            ..composed
        };
        assert_eq!(split.endpoint_count(), 2);
        assert!(split.is_split());
        assert!(!split.is_composed());
    }

    #[test]
    fn a_split_device_takes_one_endpoint_per_part() {
        for parts in [0, 1, 2, MAX_PARTS] {
            assert_eq!(
                Layout::Composed.endpoint_count(parts),
                endpoint_count(parts)
            );
        }
        assert_eq!(Layout::Split.endpoint_count(0), 1);
        assert_eq!(Layout::Split.endpoint_count(1), 1);
        assert_eq!(Layout::Split.endpoint_count(2), 2);
        assert_eq!(Layout::Split.endpoint_count(MAX_PARTS), MAX_PARTS);
        for layout in Layout::ALL {
            assert_eq!(Layout::from_name(layout.name()), Some(layout));
        }
        assert_eq!(Layout::from_name("Split"), None);
        assert_eq!(Layout::default(), Layout::Composed);
    }

    #[test]
    fn a_part_is_named_after_the_device_and_its_label() {
        let spec = DeviceSpec {
            key: DeviceKey::new("strip").unwrap(),
            name: "Kitchen strip".into(),
            parts: vec![
                PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Left"),
                PartSpec::new(DeviceKind::OnOffPlugInUnit),
                PartSpec::new(DeviceKind::TemperatureSensor)
                    .with_label("Sensor")
                    .with_name("Kitchen temperature"),
            ],
            layout: Layout::Split,
        };
        assert_eq!(spec.part_name(0).as_deref(), Some("Kitchen strip Left"));
        // Without a label, the part's position counted from 1.
        assert_eq!(spec.part_name(1).as_deref(), Some("Kitchen strip 2"));
        // The part's own name wins as it is.
        assert_eq!(spec.part_name(2).as_deref(), Some("Kitchen temperature"));
        assert_eq!(spec.part_name(3), None);
    }

    #[test]
    fn a_part_name_is_cut_to_32_characters_at_a_word_boundary() {
        // Fits: unchanged.
        assert_eq!(part_name("Living room", "Lamp"), "Living room Lamp");
        // 33 characters: the device name loses its last word, the label stays whole.
        assert_eq!(
            part_name("Living room power strip", "Socket 12"),
            "Living room power Socket 12"
        );
        assert_eq!(
            part_name("Living room power strip big", "Left"),
            "Living room power strip big Left"
        );
        assert_eq!(
            part_name("Living room power strip bigger", "Left"),
            "Living room power strip Left"
        );
        // A first word longer than the room is cut inside the word.
        assert_eq!(
            part_name("Wohnzimmersteckdosenleiste", "Lampe links"),
            "Wohnzimmersteckdosen Lampe links"
        );
        // A label that fills the name alone is the name.
        let long = "l".repeat(31);
        assert_eq!(part_name("Device", &long), long);
        assert_eq!(part_name("Device", &"l".repeat(40)), "l".repeat(32));
        // Characters, not bytes, are counted.
        let umlauts = "Ä".repeat(30);
        let name = part_name(&umlauts, "Öl");
        assert_eq!(name.chars().count(), 32);
        assert!(name.ends_with(" Öl"));
        assert_eq!(part_name("", "Left"), "Left");
        assert_eq!(part_name("Device", ""), "Device");
    }

    proptest::proptest! {
        /// Whatever the configuration names, a part name fits `NodeLabel` and keeps the label.
        #[test]
        fn a_part_name_always_fits(device in "\\PC{0,40}", label in "\\PC{0,40}") {
            let name = part_name(&device, &label);
            proptest::prop_assert!(name.chars().count() <= 32);
            let label = label.trim();
            if label.chars().count() <= 32 {
                proptest::prop_assert!(name.ends_with(label));
            }
        }
    }

    #[test]
    fn features_are_a_set() {
        assert_eq!(Features::of(&[]), Features::NONE);
        let set = Features::of(&[PartFeature::TiltPosition, PartFeature::TiltPosition]);
        assert_eq!(set, Features::of(&[PartFeature::TiltPosition]));
        assert!(set.has(PartFeature::TiltPosition));
        assert!(!set.has(PartFeature::LiftPosition));
        for (i, feature) in PartFeature::ALL.iter().enumerate() {
            for other in &PartFeature::ALL[i + 1..] {
                assert_ne!(Features::of(&[*feature]), Features::of(&[*other]));
            }
        }
        let part = PartSpec::new(DeviceKind::WindowCovering)
            .with_feature(PartFeature::LiftPosition)
            .with_feature(PartFeature::MovementReports);
        assert_eq!(
            part.features,
            vec![PartFeature::LiftPosition, PartFeature::MovementReports]
        );
        assert!(PartSpec::new(DeviceKind::OnOffLight).features.is_empty());
    }

    #[test]
    fn device_key_is_validated() {
        assert_eq!(DeviceKey::new("lamp-1").unwrap().as_str(), "lamp-1");
        assert_eq!(DeviceKey::new("lamp-1").unwrap().to_string(), "lamp-1");
        assert!(matches!(DeviceKey::new(""), Err(Error::InvalidKey { .. })));
        assert!(matches!(
            DeviceKey::new("a\nb"),
            Err(Error::InvalidKey { .. })
        ));
        assert!(matches!(
            DeviceKey::new("k".repeat(65)),
            Err(Error::InvalidKey { .. })
        ));
        assert!(DeviceKey::try_from("k".repeat(64).as_str()).is_ok());
    }

    #[test]
    fn typed_attributes_round_trip_through_their_path() {
        for attribute in Attribute::TYPED {
            let (cluster, id) = attribute.path();
            assert_eq!(Attribute::from_path(cluster, id), attribute);
        }
        let raw = Attribute::from_path(ClusterId::new(0xFC01), AttributeId::new(7));
        assert_eq!(
            raw,
            Attribute::Raw(ClusterId::new(0xFC01), AttributeId::new(7))
        );
        assert_eq!(raw.to_string(), "attribute 0x0007 of cluster 0xFC01");
        assert_eq!(Attribute::OnOff.to_string(), "OnOff");
    }

    #[test]
    fn typed_attribute_paths_are_unique() {
        let typed = Attribute::TYPED;
        for (i, a) in typed.iter().enumerate() {
            for b in &typed[i + 1..] {
                assert_ne!(a.path(), b.path(), "{a:?} and {b:?} share a path");
            }
        }
    }

    #[test]
    fn initial_values_are_addressed_by_part_and_attribute() {
        let values = InitialValues::new()
            .value(Attribute::OnOff, true)
            .with(1, Attribute::Temperature, Value::I16(2100))
            .reachable(false);
        assert_eq!(values.get(0, Attribute::OnOff), Some(&Value::Bool(true)));
        assert_eq!(
            values.get(1, Attribute::Temperature),
            Some(&Value::I16(2100))
        );
        assert_eq!(values.get(1, Attribute::OnOff), None);
        assert!(!values.is_reachable());
        assert!(InitialValues::new().is_reachable());
        assert_eq!(values.iter().count(), 2);
    }

    #[test]
    fn semantic_tag_encodes_as_struct() {
        let tag = SemanticTag::standard(7, 2).with_label("Left");
        assert_eq!(
            tag.to_value(),
            Value::Struct(vec![
                (0, Value::Null),
                (1, Value::U8(7)),
                (2, Value::U8(2)),
                (3, Value::from("Left")),
            ])
        );
        let vendor = SemanticTag {
            manufacturer_code: Some(VendorId::new(0xFFF1)),
            namespace: 1,
            tag: 2,
            label: None,
        };
        assert_eq!(
            vendor.to_value(),
            Value::Struct(vec![
                (0, Value::U16(0xFFF1)),
                (1, Value::U8(1)),
                (2, Value::U8(2)),
            ])
        );
    }
}
