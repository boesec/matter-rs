//! The attributes a device mapping can name, with their default item names and types.
//!
//! A mapping addresses an attribute by its kebab-case name (`on-off`, `level`); the default item
//! name on the broker is the same word in `snake_case` (`on_off`, `level`). The types and ranges
//! are those of the bridge's device kinds; the table says which kinds each attribute belongs to.
//! Attributes a source rarely publishes (the physical colour temperature bounds) have no default
//! item and must be given a topic or a fixed `value`.
//!
//! A window covering shows the two ways an item can differ from a plain attribute. Its
//! `command` is no attribute at all: it carries what the covering is told to do (`open`,
//! `close`, `stop`), has a `set` topic only and is always there. Its `position`, `tilt` and
//! `moving` exist only when the mapping names them, and naming one switches the matching
//! [feature](PartFeature) of the part on: a covering whose mapping has no `position` only
//! opens, closes and stops.
//!
//! A thermostat goes one step further: it is nothing until its mapping names a setpoint.
//! `heating-setpoint` and `cooling-setpoint` switch heating and cooling on, each brings its
//! two limits (`-min`, `-max`) with it, which the mapping must then give, and `dead-band`
//! switches the auto mode on. The words its `system-mode` can carry are the modes a
//! controller may set (see [`crate::mapping`]).

use matter_rs_bridge::{Attribute, DeviceKind, PartFeature};

use crate::transform::{Choice, IntKind, ValueType};

/// One attribute a mapping can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappableAttribute {
    /// The kebab-case name used in `mapping.items`.
    pub name: &'static str,
    /// The default item name on the broker, in `snake_case`.
    pub item: &'static str,
    /// The bridge attribute; `None` for an item that carries commands and has no value to
    /// report (the `command` of a window covering). Such an item has a `set` topic only.
    pub attribute: Option<Attribute>,
    /// The type and range.
    pub value_type: ValueType,
    /// The kinds that serve the attribute.
    pub kinds: &'static [DeviceKind],
    /// Whether the attribute is mapped by default (to `<source>/status/<device>/<item>` and the
    /// matching `set` topic). Without it, the item exists only when the mapping names it.
    pub by_default: bool,
    /// The feature of the part that mapping this attribute switches on.
    pub feature: Option<PartFeature>,
    /// The feature the attribute belongs to: it exists only on a part where another item
    /// switched that feature on (the limits of a thermostat's setpoint), and is required
    /// there when the bridge says so.
    pub needs: Option<PartFeature>,
}

impl MappableAttribute {
    /// Whether the item only carries commands: it has no status and no value.
    #[must_use]
    pub const fn is_command(&self) -> bool {
        self.attribute.is_none()
    }
}

const LIGHTS: &[DeviceKind] = &[
    DeviceKind::OnOffLight,
    DeviceKind::DimmableLight,
    DeviceKind::ColorTemperatureLight,
    DeviceKind::ExtendedColorLight,
    DeviceKind::OnOffPlugInUnit,
];
const DIMMABLE: &[DeviceKind] = &[
    DeviceKind::DimmableLight,
    DeviceKind::ColorTemperatureLight,
    DeviceKind::ExtendedColorLight,
];
const COLOR_TEMPERATURE: &[DeviceKind] = &[
    DeviceKind::ColorTemperatureLight,
    DeviceKind::ExtendedColorLight,
];
const COLOR: &[DeviceKind] = &[DeviceKind::ExtendedColorLight];

const fn integer(kind: IntKind, min: i64, max: i64, nullable: bool) -> ValueType {
    ValueType::Integer {
        kind,
        min,
        max,
        nullable,
    }
}

const COVERING: &[DeviceKind] = &[DeviceKind::WindowCovering];

/// A position of a window covering: hundredths of a percent, `0` fully open, `10000` fully
/// closed, null while it is not known.
const COVERING_POSITION: ValueType = integer(IntKind::U16, 0, 10000, true);

/// What a window covering is told to do. The values are those the adapter publishes for the
/// bridge's three commands, see [`COMMAND_OPEN`].
const COVERING_COMMAND: ValueType = ValueType::Choice(&[
    Choice {
        name: "open",
        value: COMMAND_OPEN,
    },
    Choice {
        name: "close",
        value: COMMAND_CLOSE,
    },
    Choice {
        name: "stop",
        value: COMMAND_STOP,
    },
]);

/// The value of the `command` item that opens a window covering.
pub const COMMAND_OPEN: u8 = 0;
/// The value of the `command` item that closes a window covering.
pub const COMMAND_CLOSE: u8 = 1;
/// The value of the `command` item that stops a window covering.
pub const COMMAND_STOP: u8 = 2;

/// Whether a window covering moves, as the Window Covering cluster's `OperationalStatus`: the
/// movement of the covering as a whole (bits 0 and 1) and of its lift (bits 2 and 3). A source
/// says that the covering moves, not which part of it; the tilt field stays "stopped".
const COVERING_MOVEMENT: ValueType = ValueType::Choice(&[
    Choice {
        name: "stopped",
        value: 0b00_00,
    },
    Choice {
        name: "opening",
        value: 0b01_01,
    },
    Choice {
        name: "closing",
        value: 0b10_10,
    },
]);

const THERMOSTAT: &[DeviceKind] = &[DeviceKind::Thermostat];

/// A setpoint of a thermostat or one of its limits: hundredths of a degree Celsius.
const SETPOINT: ValueType = integer(IntKind::I16, -27315, 32767, false);

/// The name of the item that carries the system mode of a thermostat.
pub const SYSTEM_MODE: &str = "system-mode";
/// The name of the item that carries the dead band of a thermostat, and switches its auto
/// mode on.
pub const DEAD_BAND: &str = "dead-band";

/// The word for the system mode in which a thermostat is off.
pub const MODE_OFF: &str = "off";
/// The word for the system mode in which a thermostat heats or cools as needed.
pub const MODE_AUTO: &str = "auto";
/// The word for the system mode in which a thermostat only cools.
pub const MODE_COOL: &str = "cool";
/// The word for the system mode in which a thermostat only heats.
pub const MODE_HEAT: &str = "heat";

/// The system mode of a thermostat, as the Thermostat cluster's `SystemMode` values. `off`
/// is first: it is what a thermostat shows until its source has said its mode.
const THERMOSTAT_MODE: ValueType = ValueType::Choice(&[
    Choice {
        name: MODE_OFF,
        value: 0,
    },
    Choice {
        name: MODE_AUTO,
        value: 1,
    },
    Choice {
        name: MODE_COOL,
        value: 3,
    },
    Choice {
        name: MODE_HEAT,
        value: 4,
    },
]);

/// What a thermostat does right now, as the Thermostat cluster's `ThermostatRunningState`:
/// nothing, its heat stage on (bit 0) or its cool stage on (bit 1).
const THERMOSTAT_RUNNING_STATE: ValueType = ValueType::Choice(&[
    Choice {
        name: "idle",
        value: 0b00,
    },
    Choice {
        name: "heating",
        value: 0b01,
    },
    Choice {
        name: "cooling",
        value: 0b10,
    },
]);

/// Mireds as the Color Control cluster bounds them.
const MIREDS: ValueType = integer(IntKind::U16, 0, 0xFEFF, false);

/// Every mappable attribute, in the order of the contract's table.
pub const ALL: &[MappableAttribute] = &[
    MappableAttribute {
        name: "on-off",
        item: "on_off",
        attribute: Some(Attribute::OnOff),
        value_type: ValueType::Bool,
        kinds: LIGHTS,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "level",
        item: "level",
        attribute: Some(Attribute::CurrentLevel),
        value_type: integer(IntKind::U8, 1, 254, true),
        kinds: DIMMABLE,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "color-temperature",
        item: "color_temperature",
        attribute: Some(Attribute::ColorTemperatureMireds),
        value_type: MIREDS,
        kinds: COLOR_TEMPERATURE,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "color-temperature-min",
        item: "color_temperature_min",
        attribute: Some(Attribute::ColorTempPhysicalMinMireds),
        value_type: MIREDS,
        kinds: COLOR_TEMPERATURE,
        by_default: false,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "color-temperature-max",
        item: "color_temperature_max",
        attribute: Some(Attribute::ColorTempPhysicalMaxMireds),
        value_type: MIREDS,
        kinds: COLOR_TEMPERATURE,
        by_default: false,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "hue",
        item: "hue",
        attribute: Some(Attribute::CurrentHue),
        value_type: integer(IntKind::U8, 0, 254, false),
        kinds: COLOR,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "saturation",
        item: "saturation",
        attribute: Some(Attribute::CurrentSaturation),
        value_type: integer(IntKind::U8, 0, 254, false),
        kinds: COLOR,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "color-x",
        item: "color_x",
        attribute: Some(Attribute::CurrentX),
        value_type: integer(IntKind::U16, 0, 0xFEFF, false),
        kinds: COLOR,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "color-y",
        item: "color_y",
        attribute: Some(Attribute::CurrentY),
        value_type: integer(IntKind::U16, 0, 0xFEFF, false),
        kinds: COLOR,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "state",
        item: "state",
        attribute: Some(Attribute::StateValue),
        value_type: ValueType::Bool,
        kinds: &[DeviceKind::ContactSensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "temperature",
        item: "temperature",
        attribute: Some(Attribute::Temperature),
        value_type: integer(IntKind::I16, -27315, 32767, true),
        kinds: &[DeviceKind::TemperatureSensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "humidity",
        item: "humidity",
        attribute: Some(Attribute::Humidity),
        value_type: integer(IntKind::U16, 0, 10000, true),
        kinds: &[DeviceKind::HumiditySensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "pressure",
        item: "pressure",
        attribute: Some(Attribute::Pressure),
        value_type: integer(IntKind::I16, i16::MIN as i64, i16::MAX as i64, true),
        kinds: &[DeviceKind::PressureSensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "illuminance",
        item: "illuminance",
        attribute: Some(Attribute::Illuminance),
        value_type: integer(IntKind::U16, 0, 0xFFFE, true),
        kinds: &[DeviceKind::LightSensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "occupancy",
        item: "occupancy",
        attribute: Some(Attribute::Occupancy),
        value_type: integer(IntKind::U8, 0, 1, false),
        kinds: &[DeviceKind::OccupancySensor],
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "command",
        item: "command",
        attribute: None,
        value_type: COVERING_COMMAND,
        kinds: COVERING,
        by_default: true,
        feature: None,
        needs: None,
    },
    // Before the positions: a source that publishes one object with its movement and its
    // position has the movement read first, so that a position on the way is not taken for
    // the place where the covering came to rest.
    MappableAttribute {
        name: "moving",
        item: "moving",
        attribute: Some(Attribute::CoveringOperationalStatus),
        value_type: COVERING_MOVEMENT,
        kinds: COVERING,
        by_default: false,
        feature: Some(PartFeature::MovementReports),
        needs: None,
    },
    MappableAttribute {
        name: "position",
        item: "position",
        attribute: Some(Attribute::LiftPosition),
        value_type: COVERING_POSITION,
        kinds: COVERING,
        by_default: false,
        feature: Some(PartFeature::LiftPosition),
        needs: None,
    },
    MappableAttribute {
        name: "tilt",
        item: "tilt",
        attribute: Some(Attribute::TiltPosition),
        value_type: COVERING_POSITION,
        kinds: COVERING,
        by_default: false,
        feature: Some(PartFeature::TiltPosition),
        needs: None,
    },
    MappableAttribute {
        name: "local-temperature",
        item: "local_temperature",
        attribute: Some(Attribute::LocalTemperature),
        value_type: integer(IntKind::I16, -27315, 32767, true),
        kinds: THERMOSTAT,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: SYSTEM_MODE,
        item: "system_mode",
        attribute: Some(Attribute::SystemMode),
        value_type: THERMOSTAT_MODE,
        kinds: THERMOSTAT,
        by_default: true,
        feature: None,
        needs: None,
    },
    MappableAttribute {
        name: "running-state",
        item: "running_state",
        attribute: Some(Attribute::ThermostatRunningState),
        value_type: THERMOSTAT_RUNNING_STATE,
        kinds: THERMOSTAT,
        by_default: false,
        feature: Some(PartFeature::RunningState),
        needs: None,
    },
    MappableAttribute {
        name: "heating-setpoint",
        item: "heating_setpoint",
        attribute: Some(Attribute::OccupiedHeatingSetpoint),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: Some(PartFeature::Heating),
        needs: None,
    },
    MappableAttribute {
        name: "heating-setpoint-min",
        item: "heating_setpoint_min",
        attribute: Some(Attribute::AbsMinHeatSetpointLimit),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: None,
        needs: Some(PartFeature::Heating),
    },
    MappableAttribute {
        name: "heating-setpoint-max",
        item: "heating_setpoint_max",
        attribute: Some(Attribute::AbsMaxHeatSetpointLimit),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: None,
        needs: Some(PartFeature::Heating),
    },
    MappableAttribute {
        name: "cooling-setpoint",
        item: "cooling_setpoint",
        attribute: Some(Attribute::OccupiedCoolingSetpoint),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: Some(PartFeature::Cooling),
        needs: None,
    },
    MappableAttribute {
        name: "cooling-setpoint-min",
        item: "cooling_setpoint_min",
        attribute: Some(Attribute::AbsMinCoolSetpointLimit),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: None,
        needs: Some(PartFeature::Cooling),
    },
    MappableAttribute {
        name: "cooling-setpoint-max",
        item: "cooling_setpoint_max",
        attribute: Some(Attribute::AbsMaxCoolSetpointLimit),
        value_type: SETPOINT,
        kinds: THERMOSTAT,
        by_default: false,
        feature: None,
        needs: Some(PartFeature::Cooling),
    },
    MappableAttribute {
        name: DEAD_BAND,
        item: "dead_band",
        attribute: Some(Attribute::MinSetpointDeadBand),
        value_type: integer(IntKind::I8, 0, 127, false),
        kinds: THERMOSTAT,
        by_default: false,
        feature: Some(PartFeature::AutoMode),
        needs: None,
    },
];

/// The pseudo item for the device's label: a controller's rename is published to its `set`
/// topic when the mapping lists it. It is no attribute and has no status.
pub const NAME_ITEM: &str = "name";

/// The attribute with this kebab-case name.
#[must_use]
pub fn by_name(name: &str) -> Option<&'static MappableAttribute> {
    ALL.iter().find(|attribute| attribute.name == name)
}

/// The attributes of a kind, in table order.
pub fn of_kind(kind: DeviceKind) -> impl Iterator<Item = &'static MappableAttribute> {
    ALL.iter()
        .filter(move |attribute| attribute.kinds.contains(&kind))
}

/// The placeholder an attribute carries from the moment the device is added until its first
/// value arrives; the device is unreachable meanwhile. Null where the attribute allows it, the
/// cluster's own "off" value otherwise: the first word of a choice, which is "stopped" for the
/// movement of a covering.
#[must_use]
pub fn placeholder(attribute: &MappableAttribute) -> matter_rs_engine::Value {
    match attribute.value_type {
        ValueType::Bool => matter_rs_engine::Value::Bool(false),
        ValueType::Choice(_) => attribute.value_type.integer(0.0),
        ValueType::Integer { nullable: true, .. } => matter_rs_engine::Value::Null,
        ValueType::Integer { min, .. } => attribute.value_type.integer(min as f64),
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_bridge::{Attribute, DeviceKind, PartFeature};
    use matter_rs_engine::Value;

    use super::{ALL, by_name, of_kind, placeholder};
    use crate::transform::ValueType;

    #[test]
    fn names_and_items_are_unique_and_well_formed() {
        for (i, attribute) in ALL.iter().enumerate() {
            assert!(
                !ALL[..i].iter().any(|other| other.name == attribute.name
                    || other.item == attribute.item
                    || (other.attribute.is_some() && other.attribute == attribute.attribute)),
                "{} is listed twice",
                attribute.name
            );
            assert_eq!(attribute.item, attribute.name.replace('-', "_"));
            assert!(
                attribute
                    .name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-')
            );
            assert!(!attribute.kinds.is_empty());
        }
        assert_eq!(
            by_name("on-off").and_then(|a| a.attribute),
            Some(Attribute::OnOff)
        );
        assert!(by_name("brightness").is_none());
    }

    #[test]
    fn every_required_attribute_of_every_kind_is_mappable() {
        for kind in DeviceKind::ALL {
            if kind == DeviceKind::GenericSwitch {
                continue;
            }
            let mappable: Vec<Attribute> = of_kind(kind).filter_map(|a| a.attribute).collect();
            // Whatever the features of a part, what the bridge requires can be mapped.
            let features: Vec<PartFeature> = PartFeature::ALL
                .into_iter()
                .filter(|feature| kind.has_feature(*feature))
                .collect();
            for required in kind.required_attributes_with(&features) {
                assert!(
                    mappable.contains(&required),
                    "{kind:?} requires {required:?}, which the table does not map"
                );
            }
        }
        assert_eq!(of_kind(DeviceKind::GenericSwitch).count(), 0);
        assert_eq!(of_kind(DeviceKind::OnOffLight).count(), 1);
        assert_eq!(of_kind(DeviceKind::ExtendedColorLight).count(), 9);
    }

    #[test]
    fn a_window_covering_has_a_command_and_optional_positions() {
        let names: Vec<&str> = of_kind(DeviceKind::WindowCovering)
            .map(|a| a.name)
            .collect();
        // The movement comes before the positions it qualifies.
        assert_eq!(names, ["command", "moving", "position", "tilt"]);

        // The command is always there and is no attribute.
        let command = by_name("command").unwrap();
        assert!(command.is_command());
        assert!(command.by_default);
        assert_eq!(command.feature, None);
        assert_eq!(
            command.value_type.to_string(),
            "one of `open`, `close` or `stop`"
        );
        for (value, word) in [
            (super::COMMAND_OPEN, "open"),
            (super::COMMAND_CLOSE, "close"),
            (super::COMMAND_STOP, "stop"),
        ] {
            assert_eq!(command.value_type.word_of(&Value::U8(value)), Some(word));
        }

        // What the mapping names decides what the covering can do.
        for (name, attribute, feature) in [
            (
                "position",
                Attribute::LiftPosition,
                PartFeature::LiftPosition,
            ),
            ("tilt", Attribute::TiltPosition, PartFeature::TiltPosition),
            (
                "moving",
                Attribute::CoveringOperationalStatus,
                PartFeature::MovementReports,
            ),
        ] {
            let mappable = by_name(name).unwrap();
            assert!(!mappable.is_command());
            assert!(!mappable.by_default, "{name}");
            assert_eq!(mappable.attribute, Some(attribute));
            assert_eq!(mappable.feature, Some(feature));
            assert!(DeviceKind::WindowCovering.has_feature(feature));
        }
        for name in ["position", "tilt"] {
            assert_eq!(
                by_name(name).unwrap().value_type.range(),
                Some((0, 10000)),
                "{name}"
            );
            assert_eq!(placeholder(by_name(name).unwrap()), Value::Null);
        }
        // The movement is the cluster's status: the covering as a whole and its lift.
        let moving = by_name("moving").unwrap();
        assert_eq!(placeholder(moving), Value::U8(0));
        let ValueType::Choice(words) = moving.value_type else {
            panic!("a choice");
        };
        let words: Vec<(&str, u8)> = words.iter().map(|w| (w.name, w.value)).collect();
        assert_eq!(
            words,
            [("stopped", 0), ("opening", 0b0101), ("closing", 0b1010)]
        );
        // A feature is switched on for the kind that has it, and by one item only.
        for (index, attribute) in ALL.iter().enumerate() {
            for feature in attribute.feature.iter().chain(&attribute.needs) {
                assert!(
                    attribute.kinds.iter().all(|k| k.has_feature(*feature)),
                    "{}",
                    attribute.name
                );
            }
            if let Some(feature) = attribute.feature {
                assert!(
                    !ALL[..index].iter().any(|a| a.feature == Some(feature)),
                    "{}",
                    attribute.name
                );
            }
            // What an item belongs to is switched on by another item of the same kinds.
            if let Some(feature) = attribute.needs {
                assert!(
                    ALL.iter()
                        .any(|a| a.feature == Some(feature) && a.kinds == attribute.kinds),
                    "{}",
                    attribute.name
                );
            }
        }
    }

    #[test]
    fn a_thermostat_is_what_its_mapping_names() {
        let names: Vec<&str> = of_kind(DeviceKind::Thermostat).map(|a| a.name).collect();
        assert_eq!(
            names,
            [
                "local-temperature",
                "system-mode",
                "running-state",
                "heating-setpoint",
                "heating-setpoint-min",
                "heating-setpoint-max",
                "cooling-setpoint",
                "cooling-setpoint-min",
                "cooling-setpoint-max",
                "dead-band",
            ]
        );
        // The temperature and the mode are always there; everything else is named.
        for attribute in of_kind(DeviceKind::Thermostat) {
            assert_eq!(
                attribute.by_default,
                ["local-temperature", "system-mode"].contains(&attribute.name),
                "{}",
                attribute.name
            );
            assert!(!attribute.is_command());
        }
        for (name, attribute, feature, needs) in [
            (
                "heating-setpoint",
                Attribute::OccupiedHeatingSetpoint,
                Some(PartFeature::Heating),
                None,
            ),
            (
                "heating-setpoint-min",
                Attribute::AbsMinHeatSetpointLimit,
                None,
                Some(PartFeature::Heating),
            ),
            (
                "heating-setpoint-max",
                Attribute::AbsMaxHeatSetpointLimit,
                None,
                Some(PartFeature::Heating),
            ),
            (
                "cooling-setpoint",
                Attribute::OccupiedCoolingSetpoint,
                Some(PartFeature::Cooling),
                None,
            ),
            (
                "cooling-setpoint-min",
                Attribute::AbsMinCoolSetpointLimit,
                None,
                Some(PartFeature::Cooling),
            ),
            (
                "cooling-setpoint-max",
                Attribute::AbsMaxCoolSetpointLimit,
                None,
                Some(PartFeature::Cooling),
            ),
            (
                "dead-band",
                Attribute::MinSetpointDeadBand,
                Some(PartFeature::AutoMode),
                None,
            ),
            (
                "running-state",
                Attribute::ThermostatRunningState,
                Some(PartFeature::RunningState),
                None,
            ),
        ] {
            let mappable = by_name(name).unwrap();
            assert_eq!(mappable.attribute, Some(attribute), "{name}");
            assert_eq!(mappable.feature, feature, "{name}");
            assert_eq!(mappable.needs, needs, "{name}");
        }
        // Temperatures are hundredths of a degree; only the measured one may be unknown.
        assert_eq!(
            placeholder(by_name("local-temperature").unwrap()),
            Value::Null
        );
        for name in ["heating-setpoint", "cooling-setpoint-max"] {
            let ty = by_name(name).unwrap().value_type;
            assert_eq!(ty.range(), Some((-27315, 32767)), "{name}");
            assert!(!ty.is_nullable());
        }
        // The dead band is tenths of a degree in the cluster's signed byte.
        let dead_band = by_name("dead-band").unwrap();
        assert_eq!(dead_band.value_type.range(), Some((0, 127)));
        assert_eq!(dead_band.value_type.integer(25.0), Value::I8(25));
        assert_eq!(dead_band.value_type.integer(300.0), Value::I8(127));

        // The words are the cluster's values.
        let mode = by_name("system-mode").unwrap();
        assert_eq!(
            mode.value_type.to_string(),
            "one of `off`, `auto`, `cool` or `heat`"
        );
        for (value, word) in [(0, "off"), (1, "auto"), (3, "cool"), (4, "heat")] {
            assert_eq!(mode.value_type.word_of(&Value::U8(value)), Some(word));
        }
        assert_eq!(mode.value_type.word_of(&Value::U8(2)), None);
        assert_eq!(placeholder(mode), Value::U8(0));
        let running = by_name("running-state").unwrap();
        for (value, word) in [(0, "idle"), (1, "heating"), (2, "cooling")] {
            assert_eq!(running.value_type.word_of(&Value::U8(value)), Some(word));
        }
        assert_eq!(placeholder(running), Value::U8(0));
    }

    #[test]
    fn placeholders_are_null_or_off() {
        assert_eq!(placeholder(by_name("on-off").unwrap()), Value::Bool(false));
        assert_eq!(placeholder(by_name("level").unwrap()), Value::Null);
        assert_eq!(placeholder(by_name("occupancy").unwrap()), Value::U8(0));
        assert_eq!(
            placeholder(by_name("color-temperature").unwrap()),
            Value::U16(0)
        );
    }
}
