//! The messages of the process adapter protocol, version 1: what a program may send, parsed
//! from one line, and what the service sends, written as one line.
//!
//! The contract is `doc/process-adapter.md`; this module is its implementation and holds the
//! names the contract lists. Everything a program sends is external input: [`parse`] takes any
//! bytes, never panics, ignores fields it does not know and answers a line it cannot use with
//! a [`Refusal`] whose text is bounded and safe to print.

use core::fmt;

use matter_rs_bridge::{
    Attribute, DeviceCommand, DeviceEvent, DeviceKey, DeviceKind, DeviceSpec, InitialValues,
    Layout, MAX_PARTS, PartFeature, PartIndex, PartSpec, SystemMode,
};
use matter_rs_engine::{Status, Value};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

use crate::text::excerpt;

/// The version of the protocol this module speaks.
pub const PROTOCOL_VERSION: u64 = 1;

/// The longest line a program may send, in bytes, without its line end.
pub const MAX_LINE_BYTES: usize = 65_536;

/// The longest text of a `health` message that is kept, in characters; the rest is cut.
pub const MAX_HEALTH_CHARS: usize = 200;

/// The longest text of a [`Refusal`], in characters.
pub const MAX_REFUSAL_CHARS: usize = 300;

/// Why a line of a program was not used. The text is at most [`MAX_REFUSAL_CHARS`] characters
/// long and holds no control character, whatever the line was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String);

impl Refusal {
    /// A refusal with this reason, cut and escaped.
    #[must_use]
    pub fn new(reason: impl AsRef<str>) -> Self {
        Self(excerpt(reason.as_ref(), MAX_REFUSAL_CHARS))
    }

    /// The reason.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A device as a program announces it.
#[derive(Debug, Clone, PartialEq)]
pub struct Announcement {
    /// The device.
    pub spec: DeviceSpec,
    /// Its values, with those the program does not know yet marked as unknown.
    pub initial: InitialValues,
    /// Whether the program answers the commands of the device (`confirm`).
    pub confirm: bool,
    /// Whether the program can reach the device (`reachable`, `true` when absent).
    pub reachable: bool,
}

/// The health a program reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramHealth {
    /// The program serves its devices.
    Healthy,
    /// The program runs with a problem it describes; the text is cut to
    /// [`MAX_HEALTH_CHARS`] characters and escaped.
    Degraded(String),
}

/// One message of a program.
#[derive(Debug, Clone, PartialEq)]
pub enum ProgramMessage {
    /// The greeting, with the protocol version the program speaks.
    Hello {
        /// The version.
        protocol: u64,
    },
    /// A device: new, or in place of the one with the same key.
    Device(Box<Announcement>),
    /// New values of a part of a device.
    Values {
        /// The device.
        key: DeviceKey,
        /// The part; `0` when absent.
        part: PartIndex,
        /// The values.
        values: Vec<(Attribute, Value)>,
    },
    /// Something a part of a device did: a press of a button.
    Event {
        /// The device.
        key: DeviceKey,
        /// The part; `0` when absent.
        part: PartIndex,
        /// What happened.
        event: DeviceEvent,
    },
    /// Whether the program can reach a device.
    Reachable {
        /// The device.
        key: DeviceKey,
        /// Whether it can be reached.
        reachable: bool,
    },
    /// A device is gone.
    Remove {
        /// The device.
        key: DeviceKey,
        /// Whether it is gone for good: its endpoint numbers and remembered values are given
        /// up. Without it the device comes back as it was when it is announced again.
        forget: bool,
    },
    /// The program has announced every device it has right now.
    Ready,
    /// The health of the program.
    Health(ProgramHealth),
    /// The answer to a command that carried an `id`.
    Result {
        /// The `id` of the command.
        id: u64,
        /// [`Status::Success`] when the device took the command.
        status: Status,
    },
    /// The answer to a `ping`.
    Pong {
        /// The `id` of the ping.
        id: u64,
    },
    /// A blank line, or a message of a type this version does not know: to be ignored.
    Ignored,
}

/// The typed attributes with their names in the protocol and whether their numbers are signed.
///
/// The names are those of the MQTT adapter's device mappings where an attribute has one there.
const ATTRIBUTES: [(Attribute, &str, bool); 56] = [
    (Attribute::OnOff, "on-off", false),
    (Attribute::OnTime, "on-time", false),
    (Attribute::OffWaitTime, "off-wait-time", false),
    (Attribute::StartUpOnOff, "start-up-on-off", false),
    (Attribute::CurrentLevel, "level", false),
    (Attribute::LevelRemainingTime, "level-remaining-time", false),
    (Attribute::OnLevel, "on-level", false),
    (Attribute::LevelOptions, "level-options", false),
    (Attribute::StartUpCurrentLevel, "start-up-level", false),
    (Attribute::CurrentHue, "hue", false),
    (Attribute::CurrentSaturation, "saturation", false),
    (Attribute::ColorRemainingTime, "color-remaining-time", false),
    (Attribute::CurrentX, "color-x", false),
    (Attribute::CurrentY, "color-y", false),
    (
        Attribute::ColorTemperatureMireds,
        "color-temperature",
        false,
    ),
    (Attribute::ColorMode, "color-mode", false),
    (Attribute::ColorOptions, "color-options", false),
    (
        Attribute::ColorTempPhysicalMinMireds,
        "color-temperature-min",
        false,
    ),
    (
        Attribute::ColorTempPhysicalMaxMireds,
        "color-temperature-max",
        false,
    ),
    (
        Attribute::StartUpColorTemperatureMireds,
        "start-up-color-temperature",
        false,
    ),
    (Attribute::StateValue, "state", false),
    (Attribute::Temperature, "temperature", true),
    (Attribute::TemperatureMin, "temperature-min", true),
    (Attribute::TemperatureMax, "temperature-max", true),
    (Attribute::Humidity, "humidity", false),
    (Attribute::HumidityMin, "humidity-min", false),
    (Attribute::HumidityMax, "humidity-max", false),
    (Attribute::Pressure, "pressure", true),
    (Attribute::PressureMin, "pressure-min", true),
    (Attribute::PressureMax, "pressure-max", true),
    (Attribute::Illuminance, "illuminance", false),
    (Attribute::IlluminanceMin, "illuminance-min", false),
    (Attribute::IlluminanceMax, "illuminance-max", false),
    (Attribute::Occupancy, "occupancy", false),
    (
        Attribute::OccupancySensorType,
        "occupancy-sensor-type",
        false,
    ),
    (
        Attribute::OccupancySensorTypeBitmap,
        "occupancy-sensor-type-bitmap",
        false,
    ),
    (Attribute::NumberOfPositions, "number-of-positions", false),
    (Attribute::CurrentPosition, "current-position", false),
    (Attribute::MultiPressMax, "multi-press-max", false),
    (Attribute::LiftPosition, "position", false),
    (Attribute::TiltPosition, "tilt", false),
    (Attribute::TargetLiftPosition, "target-position", false),
    (Attribute::TargetTiltPosition, "target-tilt", false),
    (
        Attribute::CoveringOperationalStatus,
        "operational-status",
        false,
    ),
    (Attribute::LocalTemperature, "local-temperature", true),
    (Attribute::OccupiedHeatingSetpoint, "heating-setpoint", true),
    (Attribute::OccupiedCoolingSetpoint, "cooling-setpoint", true),
    (
        Attribute::AbsMinHeatSetpointLimit,
        "heating-setpoint-min",
        true,
    ),
    (
        Attribute::AbsMaxHeatSetpointLimit,
        "heating-setpoint-max",
        true,
    ),
    (
        Attribute::AbsMinCoolSetpointLimit,
        "cooling-setpoint-min",
        true,
    ),
    (
        Attribute::AbsMaxCoolSetpointLimit,
        "cooling-setpoint-max",
        true,
    ),
    (Attribute::MinSetpointDeadBand, "dead-band", true),
    (Attribute::SystemMode, "system-mode", false),
    (Attribute::ThermostatRunningState, "running-state", false),
    (Attribute::IdentifyTime, "identify-time", false),
    (Attribute::IdentifyType, "identify-type", false),
];

/// The features of a part with their names in the protocol.
const FEATURES: [(PartFeature, &str); 13] = [
    (PartFeature::LiftPosition, "lift-position"),
    (PartFeature::TiltPosition, "tilt-position"),
    (PartFeature::MovementReports, "movement-reports"),
    (PartFeature::Heating, "heating"),
    (PartFeature::Cooling, "cooling"),
    (PartFeature::AutoMode, "auto-mode"),
    (PartFeature::RunningState, "running-state"),
    (PartFeature::SystemModeOff, "system-mode-off"),
    (PartFeature::SystemModeHeat, "system-mode-heat"),
    (PartFeature::SystemModeCool, "system-mode-cool"),
    (PartFeature::SwitchRelease, "switch-release"),
    (PartFeature::SwitchLongPress, "switch-long-press"),
    (PartFeature::SwitchMultiPress, "switch-multi-press"),
];

/// The names of the attributes a program can give values for, in the order of the contract.
pub fn attribute_names() -> impl Iterator<Item = &'static str> {
    ATTRIBUTES.iter().map(|(_, name, _)| *name)
}

/// The names of the features a part can have, in the order of the contract.
pub fn feature_names() -> impl Iterator<Item = &'static str> {
    FEATURES.iter().map(|(_, name)| *name)
}

/// The attribute with this name in the protocol.
#[must_use]
pub fn attribute_from_name(name: &str) -> Option<Attribute> {
    ATTRIBUTES
        .iter()
        .find(|(_, known, _)| *known == name)
        .map(|(attribute, _, _)| *attribute)
}

/// The name of a typed attribute in the protocol; `None` for [`Attribute::Raw`] and for an
/// attribute this version of the protocol has no name for.
#[must_use]
pub fn attribute_name(attribute: Attribute) -> Option<&'static str> {
    ATTRIBUTES
        .iter()
        .find(|(known, _, _)| *known == attribute)
        .map(|(_, name, _)| *name)
}

/// Whether the numbers of an attribute are signed.
fn is_signed(attribute: Attribute) -> bool {
    ATTRIBUTES
        .iter()
        .any(|(known, _, signed)| *known == attribute && *signed)
}

/// The feature with this name in the protocol.
#[must_use]
pub fn feature_from_name(name: &str) -> Option<PartFeature> {
    FEATURES
        .iter()
        .find(|(_, known)| *known == name)
        .map(|(feature, _)| *feature)
}

/// The value of an attribute from its JSON form: `true`, `false`, `null` or a whole number.
fn value_from_json(attribute: Attribute, name: &str, json: &Json) -> Result<Value, Refusal> {
    match json {
        Json::Null => Ok(Value::Null),
        Json::Bool(value) => Ok(Value::Bool(*value)),
        Json::Number(number) => {
            // The bridge takes a number in any width, but not in the other signedness.
            if is_signed(attribute) {
                number.as_i64().map(Value::I64)
            } else {
                number.as_u64().map(Value::U64)
            }
            .ok_or_else(|| {
                Refusal::new(format!(
                    "the value of `{name}` is not a whole number the attribute can have"
                ))
            })
        }
        Json::String(_) | Json::Array(_) | Json::Object(_) => Err(Refusal::new(format!(
            "the value of `{name}` must be true, false, null or a whole number"
        ))),
    }
}

/// The values of a `values` or `unknown` object.
fn values_from_json(values: &Map<String, Json>) -> Result<Vec<(Attribute, Value)>, Refusal> {
    values
        .iter()
        .map(|(name, json)| {
            let attribute = attribute_from_name(name)
                .ok_or_else(|| Refusal::new(format!("`{name}` is not an attribute")))?;
            Ok((attribute, value_from_json(attribute, name, json)?))
        })
        .collect()
}

/// A value as JSON, for the `written` command. Numbers, booleans and null are themselves; the
/// forms a typed attribute never has are written so that nothing is lost: an octet string as
/// an array of numbers, a structure as an object from field tag to value.
fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(value) => json!(value),
        Value::U8(value) => json!(value),
        Value::U16(value) => json!(value),
        Value::U32(value) => json!(value),
        Value::U64(value) => json!(value),
        Value::I8(value) => json!(value),
        Value::I16(value) => json!(value),
        Value::I32(value) => json!(value),
        Value::I64(value) => json!(value),
        // A number that JSON cannot write becomes null.
        Value::F32(value) => json!(value),
        Value::F64(value) => json!(value),
        Value::Utf8(value) => json!(value),
        Value::Octets(value) => json!(value),
        Value::List(values) => Json::Array(values.iter().map(value_to_json).collect()),
        Value::Struct(fields) => Json::Object(
            fields
                .iter()
                .map(|(tag, value)| (tag.to_string(), value_to_json(value)))
                .collect(),
        ),
    }
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct HelloWire {
    protocol: u64,
}

#[derive(Deserialize)]
struct DeviceWire {
    key: String,
    name: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    values: Map<String, Json>,
    #[serde(default)]
    unknown: Map<String, Json>,
    #[serde(default)]
    parts: Vec<PartWire>,
    #[serde(default)]
    layout: Option<String>,
    #[serde(default)]
    confirm: bool,
    #[serde(default = "default_true")]
    reachable: bool,
}

#[derive(Deserialize)]
struct PartWire {
    kind: String,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    values: Map<String, Json>,
    #[serde(default)]
    unknown: Map<String, Json>,
}

#[derive(Deserialize)]
struct ValuesWire {
    key: String,
    #[serde(default)]
    part: PartIndex,
    values: Map<String, Json>,
}

#[derive(Deserialize)]
struct EventWire {
    key: String,
    #[serde(default)]
    part: PartIndex,
    event: String,
    #[serde(default)]
    position: Option<u8>,
    #[serde(default)]
    previous_position: Option<u8>,
    #[serde(default)]
    count: Option<u8>,
}

#[derive(Deserialize)]
struct ReachableWire {
    key: String,
    reachable: bool,
}

#[derive(Deserialize)]
struct RemoveWire {
    key: String,
    #[serde(default)]
    forget: bool,
}

#[derive(Deserialize)]
struct HealthWire {
    state: String,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct ResultWire {
    id: u64,
    ok: bool,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct PongWire {
    id: u64,
}

/// The fields of a message of type `kind`, or why they cannot be used.
fn fields<T: serde::de::DeserializeOwned>(
    kind: &str,
    object: Map<String, Json>,
) -> Result<T, Refusal> {
    serde_json::from_value(Json::Object(object))
        .map_err(|error| Refusal::new(format!("`{kind}` message: {error}")))
}

fn device_key(key: String) -> Result<DeviceKey, Refusal> {
    DeviceKey::new(key).map_err(|error| Refusal::new(error.to_string()))
}

/// Parses one line of a program, without its line end.
///
/// # Errors
///
/// A [`Refusal`] when the line is no JSON object, has no `type`, or is a message of a known
/// type whose fields cannot be used. A message of an unknown type is no error: it is
/// [`ProgramMessage::Ignored`], as is a blank line.
pub fn parse(line: &[u8]) -> Result<ProgramMessage, Refusal> {
    if line.len() > MAX_LINE_BYTES {
        return Err(Refusal::new(format!(
            "the line is longer than {MAX_LINE_BYTES} bytes"
        )));
    }
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(ProgramMessage::Ignored);
    }
    let json: Json = serde_json::from_slice(line)
        .map_err(|error| Refusal::new(format!("the line is not JSON: {error}")))?;
    let Json::Object(mut object) = json else {
        return Err(Refusal::new("the line is not a JSON object"));
    };
    let Some(Json::String(kind)) = object.remove("type") else {
        return Err(Refusal::new("the message has no `type`"));
    };
    Ok(match kind.as_str() {
        "hello" => {
            let HelloWire { protocol } = fields(&kind, object)?;
            ProgramMessage::Hello { protocol }
        }
        "device" => ProgramMessage::Device(Box::new(announcement(fields(&kind, object)?)?)),
        "values" => {
            let ValuesWire { key, part, values } = fields(&kind, object)?;
            ProgramMessage::Values {
                key: device_key(key)?,
                part,
                values: values_from_json(&values)?,
            }
        }
        "event" => {
            let wire: EventWire = fields(&kind, object)?;
            ProgramMessage::Event {
                key: device_key(wire.key.clone())?,
                part: wire.part,
                event: event(&wire)?,
            }
        }
        "reachable" => {
            let ReachableWire { key, reachable } = fields(&kind, object)?;
            ProgramMessage::Reachable {
                key: device_key(key)?,
                reachable,
            }
        }
        "remove" => {
            let RemoveWire { key, forget } = fields(&kind, object)?;
            ProgramMessage::Remove {
                key: device_key(key)?,
                forget,
            }
        }
        "ready" => ProgramMessage::Ready,
        "health" => {
            let HealthWire { state, message } = fields(&kind, object)?;
            ProgramMessage::Health(match state.as_str() {
                "healthy" => ProgramHealth::Healthy,
                "degraded" => ProgramHealth::Degraded(excerpt(
                    message.as_deref().unwrap_or("the program gave no reason"),
                    MAX_HEALTH_CHARS,
                )),
                other => {
                    return Err(Refusal::new(format!(
                        "`{other}` is not a health state; they are `healthy` and `degraded`"
                    )));
                }
            })
        }
        "result" => {
            let ResultWire { id, ok, status } = fields(&kind, object)?;
            let status = if ok {
                Status::Success
            } else {
                // A status this version does not know is still a refusal by the device.
                match status.as_deref() {
                    Some("busy") => Status::Busy,
                    Some("timeout") => Status::Timeout,
                    Some("constraint-error") => Status::ConstraintError,
                    _ => Status::Failure,
                }
            };
            ProgramMessage::Result { id, status }
        }
        "pong" => {
            let PongWire { id } = fields(&kind, object)?;
            ProgramMessage::Pong { id }
        }
        _ => ProgramMessage::Ignored,
    })
}

/// The device of a `device` message.
fn announcement(wire: DeviceWire) -> Result<Announcement, Refusal> {
    let key = device_key(wire.key)?;
    let layout = match wire.layout.as_deref() {
        None => Layout::default(),
        Some(name) => Layout::from_name(name).ok_or_else(|| {
            Refusal::new(format!(
                "`{name}` is not a layout; they are `composed` and `split`"
            ))
        })?,
    };
    let parts = match (wire.kind, wire.parts.is_empty()) {
        (Some(kind), true) => vec![PartWire {
            kind,
            features: wire.features,
            label: None,
            name: None,
            values: wire.values,
            unknown: wire.unknown,
        }],
        (None, false) => wire.parts,
        _ => {
            return Err(Refusal::new(
                "a device has either a `kind` or `parts`, not both and not neither",
            ));
        }
    };
    if parts.len() > MAX_PARTS {
        return Err(Refusal::new(format!(
            "a device has at most {MAX_PARTS} parts"
        )));
    }
    let mut initial = InitialValues::new().reachable(wire.reachable);
    let mut specs = Vec::with_capacity(parts.len());
    for (index, part) in parts.into_iter().enumerate() {
        // At most `MAX_PARTS` parts, checked above.
        let index = PartIndex::try_from(index).unwrap_or(PartIndex::MAX);
        let kind = DeviceKind::from_name(&part.kind)
            .ok_or_else(|| Refusal::new(format!("`{}` is not a device kind", part.kind)))?;
        let mut spec = PartSpec::new(kind);
        for name in &part.features {
            let feature = feature_from_name(name)
                .ok_or_else(|| Refusal::new(format!("`{name}` is not a feature")))?;
            spec = spec.with_feature(feature);
        }
        if let Some(label) = part.label {
            spec = spec.with_label(label);
        }
        if let Some(name) = part.name {
            spec = spec.with_name(name);
        }
        specs.push(spec);
        for (attribute, value) in values_from_json(&part.values)? {
            initial = initial.with(index, attribute, value);
        }
        for (attribute, stand_in) in values_from_json(&part.unknown)? {
            if part_has(&initial, index, attribute) {
                return Err(Refusal::new(format!(
                    "`{}` is in `values` and in `unknown`",
                    attribute_name(attribute).unwrap_or("an attribute")
                )));
            }
            initial = initial.unknown(index, attribute, stand_in);
        }
    }
    Ok(Announcement {
        spec: DeviceSpec {
            key,
            name: wire.name,
            parts: specs,
            layout,
        },
        initial,
        confirm: wire.confirm,
        reachable: wire.reachable,
    })
}

fn part_has(initial: &InitialValues, part: PartIndex, attribute: Attribute) -> bool {
    initial.get(part, attribute).is_some()
}

/// The event of an `event` message.
fn event(wire: &EventWire) -> Result<DeviceEvent, Refusal> {
    let need = |field: Option<u8>, name: &str| {
        field.ok_or_else(|| Refusal::new(format!("the event `{}` needs `{name}`", wire.event)))
    };
    Ok(match wire.event.as_str() {
        "initial-press" => DeviceEvent::InitialPress {
            position: need(wire.position, "position")?,
        },
        "long-press" => DeviceEvent::LongPress {
            position: need(wire.position, "position")?,
        },
        "short-release" => DeviceEvent::ShortRelease {
            previous_position: need(wire.previous_position, "previous_position")?,
        },
        "long-release" => DeviceEvent::LongRelease {
            previous_position: need(wire.previous_position, "previous_position")?,
        },
        "multi-press-ongoing" => DeviceEvent::MultiPressOngoing {
            position: need(wire.position, "position")?,
            count: need(wire.count, "count")?,
        },
        "multi-press-complete" => DeviceEvent::MultiPressComplete {
            previous_position: need(wire.previous_position, "previous_position")?,
            count: need(wire.count, "count")?,
        },
        other => return Err(Refusal::new(format!("`{other}` is not an event"))),
    })
}

/// A message as the line the service writes, without the line end. A JSON object never
/// contains a line end: `serde_json` escapes them in strings.
fn line(message: &Json) -> String {
    message.to_string()
}

/// The greeting of the service: the versions it speaks and the instance the program runs as.
#[must_use]
pub fn hello(instance: &str) -> String {
    line(&json!({
        "type": "hello",
        "protocols": [PROTOCOL_VERSION],
        "instance": instance,
    }))
}

/// A `ping`; the program answers with a `pong` of the same `id`.
#[must_use]
pub fn ping(id: u64) -> String {
    line(&json!({ "type": "ping", "id": id }))
}

/// The request to stop; the standard input of the program is closed after it.
#[must_use]
pub fn stop() -> String {
    line(&json!({ "type": "stop" }))
}

/// The note that a line of the program was not used.
#[must_use]
pub fn error(refusal: &Refusal) -> String {
    line(&json!({ "type": "error", "message": refusal.message() }))
}

/// Milliseconds of a duration, for a field of the protocol.
fn millis(duration: core::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The name of a system mode in the protocol.
fn system_mode_name(mode: SystemMode) -> Option<&'static str> {
    Some(match mode {
        SystemMode::Off => "off",
        SystemMode::Auto => "auto",
        SystemMode::Cool => "cool",
        SystemMode::Heat => "heat",
        // A mode this version of the protocol has no name for.
        _ => return None,
    })
}

/// A command for a device as the line the service writes; `id` is there when the program has
/// to answer with a `result`. `None` for a command the protocol does not carry: the escapes
/// of extra clusters, which a device of a program never has, and commands that are newer than
/// this version.
#[must_use]
pub fn command(
    key: &DeviceKey,
    part: Option<PartIndex>,
    command: &DeviceCommand,
    id: Option<u64>,
) -> Option<String> {
    let (name, mut fields) = match command {
        DeviceCommand::SetOnOff { on } => ("set-on-off", json!({ "on": on })),
        DeviceCommand::SetLevel {
            level,
            transition,
            on_off,
        } => {
            let mut fields = json!({ "level": level });
            if let Some(on) = on_off {
                fields["on_off"] = json!(on);
            }
            with_transition("set-level", fields, *transition)
        }
        DeviceCommand::SetColorTemperature { mireds, transition } => with_transition(
            "set-color-temperature",
            json!({ "mireds": mireds }),
            *transition,
        ),
        DeviceCommand::SetHue { hue, transition } => {
            with_transition("set-hue", json!({ "hue": hue }), *transition)
        }
        DeviceCommand::SetSaturation {
            saturation,
            transition,
        } => with_transition(
            "set-saturation",
            json!({ "saturation": saturation }),
            *transition,
        ),
        DeviceCommand::SetHueAndSaturation {
            hue,
            saturation,
            transition,
        } => with_transition(
            "set-hue-and-saturation",
            json!({ "hue": hue, "saturation": saturation }),
            *transition,
        ),
        DeviceCommand::SetColorXy { x, y, transition } => {
            with_transition("set-color-xy", json!({ "x": x, "y": y }), *transition)
        }
        DeviceCommand::OpenCovering => ("open-covering", json!({})),
        DeviceCommand::CloseCovering => ("close-covering", json!({})),
        DeviceCommand::StopCovering => ("stop-covering", json!({})),
        DeviceCommand::SetLiftPosition { percent100ths } => (
            "set-lift-position",
            json!({ "percent100ths": percent100ths }),
        ),
        DeviceCommand::SetTiltPosition { percent100ths } => (
            "set-tilt-position",
            json!({ "percent100ths": percent100ths }),
        ),
        DeviceCommand::SetHeatingSetpoint { temperature } => (
            "set-heating-setpoint",
            json!({ "temperature": temperature }),
        ),
        DeviceCommand::SetCoolingSetpoint { temperature } => (
            "set-cooling-setpoint",
            json!({ "temperature": temperature }),
        ),
        DeviceCommand::SetSystemMode { mode } => (
            "set-system-mode",
            json!({ "mode": system_mode_name(*mode)? }),
        ),
        DeviceCommand::Identify { duration } => {
            ("identify", json!({ "duration_ms": millis(*duration) }))
        }
        DeviceCommand::TriggerEffect { effect, variant } => (
            "trigger-effect",
            json!({ "effect": effect, "variant": variant }),
        ),
        DeviceCommand::Rename(name) => ("rename", json!({ "name": name })),
        DeviceCommand::Written { attribute, value } => (
            "written",
            json!({
                "attribute": attribute_name(*attribute)?,
                "value": value_to_json(value),
            }),
        ),
        _ => return None,
    };
    fields["type"] = json!("command");
    fields["key"] = json!(key.as_str());
    fields["command"] = json!(name);
    if let Some(part) = part {
        fields["part"] = json!(part);
    }
    if let Some(id) = id {
        fields["id"] = json!(id);
    }
    Some(line(&fields))
}

fn with_transition(
    name: &'static str,
    mut fields: Json,
    transition: Option<core::time::Duration>,
) -> (&'static str, Json) {
    if let Some(transition) = transition {
        fields["transition_ms"] = json!(millis(transition));
    }
    (name, fields)
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use matter_rs_bridge::{
        Attribute, DeviceCommand, DeviceEvent, DeviceKey, DeviceKind, Layout, PartFeature,
        SystemMode,
    };
    use matter_rs_engine::{Status, Value};
    use proptest::prelude::*;
    use serde_json::{Value as Json, json};

    use super::{
        MAX_HEALTH_CHARS, MAX_LINE_BYTES, MAX_REFUSAL_CHARS, ProgramHealth, ProgramMessage,
        attribute_from_name, attribute_name, attribute_names, command, feature_from_name,
        feature_names, parse,
    };

    fn message(json: &Json) -> ProgramMessage {
        parse(json.to_string().as_bytes()).unwrap_or_else(|refusal| panic!("{json}: {refusal}"))
    }

    fn refusal(json: &Json) -> String {
        match parse(json.to_string().as_bytes()) {
            Ok(message) => panic!("{json} was taken as {message:?}"),
            Err(refusal) => refusal.message().to_owned(),
        }
    }

    fn key(key: &str) -> DeviceKey {
        DeviceKey::new(key).unwrap()
    }

    #[test]
    fn every_typed_attribute_has_one_name() {
        for attribute in Attribute::TYPED {
            let name = attribute_name(attribute)
                .unwrap_or_else(|| panic!("{attribute:?} has no name in the protocol"));
            assert_eq!(attribute_from_name(name), Some(attribute), "{name}");
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{name}"
            );
        }
        let mut names: Vec<&str> = attribute_names().collect();
        assert_eq!(names.len(), Attribute::TYPED.len());
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Attribute::TYPED.len(), "a name is used twice");
        assert_eq!(attribute_from_name("no-such"), None);
    }

    #[test]
    fn every_feature_has_one_name() {
        for feature in PartFeature::ALL {
            let found = feature_names()
                .filter(|name| feature_from_name(name) == Some(feature))
                .count();
            assert_eq!(found, 1, "{feature:?}");
        }
        assert_eq!(feature_names().count(), PartFeature::ALL.len());
    }

    #[test]
    fn the_greeting_and_the_small_messages_parse() {
        assert_eq!(
            message(&json!({ "type": "hello", "protocol": 1, "name": "lamp.py" })),
            ProgramMessage::Hello { protocol: 1 }
        );
        assert_eq!(message(&json!({ "type": "ready" })), ProgramMessage::Ready);
        assert_eq!(
            message(&json!({ "type": "pong", "id": 7 })),
            ProgramMessage::Pong { id: 7 }
        );
        assert_eq!(
            message(&json!({ "type": "reachable", "key": "lamp", "reachable": false })),
            ProgramMessage::Reachable {
                key: key("lamp"),
                reachable: false
            }
        );
        assert_eq!(
            message(&json!({ "type": "remove", "key": "lamp" })),
            ProgramMessage::Remove {
                key: key("lamp"),
                forget: false
            }
        );
        assert_eq!(
            message(&json!({ "type": "remove", "key": "lamp", "forget": true })),
            ProgramMessage::Remove {
                key: key("lamp"),
                forget: true
            }
        );
        assert_eq!(
            message(&json!({ "type": "health", "state": "healthy" })),
            ProgramMessage::Health(ProgramHealth::Healthy)
        );
    }

    #[test]
    fn unknown_types_fields_and_blank_lines_are_ignored() {
        assert_eq!(
            message(&json!({ "type": "from-the-future", "anything": [1, 2] })),
            ProgramMessage::Ignored
        );
        assert_eq!(
            message(&json!({ "type": "ready", "since": "version 9", "extra": { "a": 1 } })),
            ProgramMessage::Ready
        );
        for blank in [&b""[..], b"   ", b"\t\r"] {
            assert_eq!(parse(blank), Ok(ProgramMessage::Ignored));
        }
    }

    #[test]
    fn a_single_device_parses_with_its_values() {
        let ProgramMessage::Device(device) = message(&json!({
            "type": "device", "key": "lamp", "name": "Lamp", "kind": "dimmable-light",
            "values": { "on-off": false, "level": 10 },
            "unknown": { "on-level": null },
        })) else {
            panic!("not a device");
        };
        assert_eq!(device.spec.key, key("lamp"));
        assert_eq!(device.spec.name, "Lamp");
        assert_eq!(device.spec.parts.len(), 1);
        assert_eq!(device.spec.parts[0].kind, DeviceKind::DimmableLight);
        assert_eq!(device.spec.layout, Layout::Composed);
        assert!(device.reachable && !device.confirm);
        assert!(device.initial.is_reachable());
        assert_eq!(
            device.initial.get(0, Attribute::OnOff),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            device.initial.get(0, Attribute::CurrentLevel),
            Some(&Value::U64(10))
        );
        assert!(device.initial.is_unknown(0, Attribute::OnLevel));
        assert!(!device.initial.is_unknown(0, Attribute::OnOff));
    }

    #[test]
    fn a_device_with_parts_parses() {
        let ProgramMessage::Device(device) = message(&json!({
            "type": "device", "key": "strip", "name": "Strip", "layout": "split",
            "confirm": true, "reachable": false,
            "parts": [
                { "kind": "on-off-plug-in-unit", "label": "Left", "values": { "on-off": true } },
                { "kind": "temperature-sensor", "name": "Probe", "values": { "temperature": -550 } },
                { "kind": "thermostat", "features": ["heating", "system-mode-heat"],
                  "values": { "local-temperature": null } },
            ],
        })) else {
            panic!("not a device");
        };
        assert_eq!(device.spec.layout, Layout::Split);
        assert!(device.confirm && !device.reachable);
        assert!(!device.initial.is_reachable());
        assert_eq!(device.spec.parts.len(), 3);
        assert_eq!(device.spec.parts[0].label.as_deref(), Some("Left"));
        assert_eq!(device.spec.parts[1].name.as_deref(), Some("Probe"));
        assert_eq!(
            device.spec.parts[2].features,
            [PartFeature::Heating, PartFeature::SystemModeHeat]
        );
        assert_eq!(
            device.initial.get(1, Attribute::Temperature),
            Some(&Value::I64(-550))
        );
        assert_eq!(
            device.initial.get(2, Attribute::LocalTemperature),
            Some(&Value::Null)
        );
    }

    #[test]
    fn a_device_that_cannot_be_used_is_refused_with_the_reason() {
        let device = |change: &dyn Fn(&mut Json)| {
            let mut json = json!({
                "type": "device", "key": "lamp", "name": "Lamp", "kind": "on-off-light",
                "values": { "on-off": false },
            });
            change(&mut json);
            refusal(&json)
        };
        assert!(
            device(&|d| d["kind"] = json!("toaster")).contains("`toaster` is not a device kind")
        );
        assert!(device(&|d| d["features"] = json!(["wings"])).contains("`wings` is not a feature"));
        assert!(device(&|d| d["layout"] = json!("stacked")).contains("not a layout"));
        assert!(device(&|d| d["key"] = json!("")).contains("key"));
        assert!(
            device(&|d| d["values"] = json!({ "volume": 3 }))
                .contains("`volume` is not an attribute")
        );
        assert!(
            device(&|d| d["values"] = json!({ "on-off": "yes" })).contains("true, false, null")
        );
        assert!(device(&|d| d["values"] = json!({ "on-off": 1.5 })).contains("whole number"));
        assert!(device(&|d| d["values"] = json!({ "level": -1 })).contains("whole number"));
        assert!(
            device(&|d| d["unknown"] = json!({ "on-off": true }))
                .contains("in `values` and in `unknown`")
        );
        assert!(
            device(&|d| d["parts"] = json!([{ "kind": "on-off-light" }]))
                .contains("either a `kind` or `parts`")
        );
        assert!(
            device(&|d| {
                d.as_object_mut().unwrap().remove("kind");
            })
            .contains("either a `kind` or `parts`")
        );
        assert!(
            device(&|d| {
                d.as_object_mut().unwrap().remove("name");
            })
            .contains("missing field `name`")
        );
        let many: Vec<Json> = (0..65).map(|_| json!({ "kind": "on-off-light" })).collect();
        assert!(
            refusal(&json!({ "type": "device", "key": "big", "name": "Big", "parts": many }))
                .contains("at most 64 parts")
        );
    }

    #[test]
    fn values_parse_by_the_signedness_of_their_attribute() {
        let ProgramMessage::Values {
            key: device,
            part,
            mut values,
        } = message(&json!({
            "type": "values", "key": "t", "part": 2,
            "values": { "temperature": 2150, "humidity": 5000, "state": true, "pressure": null },
        }))
        else {
            panic!("not values");
        };
        assert_eq!((device, part), (key("t"), 2));
        values.sort_by_key(|(attribute, _)| *attribute);
        assert_eq!(
            values,
            [
                (Attribute::StateValue, Value::Bool(true)),
                (Attribute::Temperature, Value::I64(2150)),
                (Attribute::Humidity, Value::U64(5000)),
                (Attribute::Pressure, Value::Null),
            ]
        );
        assert!(
            refusal(&json!({ "type": "values", "key": "t" })).contains("missing field `values`")
        );
        assert!(
            refusal(&json!({ "type": "values", "key": "t", "part": 70000, "values": {} }))
                .contains("`values` message")
        );
        assert!(
            refusal(&json!({ "type": "values", "key": "t", "values": { "humidity": 1e40 } }))
                .contains("whole number")
        );
    }

    #[test]
    fn events_parse_with_the_fields_they_need() {
        let event = |json: Json| match message(&json) {
            ProgramMessage::Event { event, part, .. } => (part, event),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            event(json!({ "type": "event", "key": "b", "event": "initial-press", "position": 1 })),
            (0, DeviceEvent::InitialPress { position: 1 })
        );
        assert_eq!(
            event(
                json!({ "type": "event", "key": "b", "part": 1, "event": "long-press", "position": 1 })
            ),
            (1, DeviceEvent::LongPress { position: 1 })
        );
        assert_eq!(
            event(
                json!({ "type": "event", "key": "b", "event": "short-release", "previous_position": 1 })
            ),
            (
                0,
                DeviceEvent::ShortRelease {
                    previous_position: 1
                }
            )
        );
        assert_eq!(
            event(
                json!({ "type": "event", "key": "b", "event": "long-release", "previous_position": 2 })
            ),
            (
                0,
                DeviceEvent::LongRelease {
                    previous_position: 2
                }
            )
        );
        assert_eq!(
            event(
                json!({ "type": "event", "key": "b", "event": "multi-press-ongoing", "position": 1, "count": 2 })
            ),
            (
                0,
                DeviceEvent::MultiPressOngoing {
                    position: 1,
                    count: 2
                }
            )
        );
        assert_eq!(
            event(
                json!({ "type": "event", "key": "b", "event": "multi-press-complete", "previous_position": 1, "count": 3 })
            ),
            (
                0,
                DeviceEvent::MultiPressComplete {
                    previous_position: 1,
                    count: 3
                }
            )
        );
        assert!(
            refusal(&json!({ "type": "event", "key": "b", "event": "initial-press" }))
                .contains("needs `position`")
        );
        assert!(
            refusal(&json!({ "type": "event", "key": "b", "event": "wobble" }))
                .contains("`wobble` is not an event")
        );
    }

    #[test]
    fn health_keeps_a_bounded_reason() {
        let long = "x".repeat(5000);
        let ProgramMessage::Health(ProgramHealth::Degraded(reason)) =
            message(&json!({ "type": "health", "state": "degraded", "message": long }))
        else {
            panic!("not degraded");
        };
        assert!(
            reason.chars().count() <= MAX_HEALTH_CHARS + 1,
            "{}",
            reason.len()
        );
        let ProgramMessage::Health(ProgramHealth::Degraded(reason)) = message(
            &json!({ "type": "health", "state": "degraded", "message": "line\none\u{1b}[31m" }),
        ) else {
            panic!("not degraded");
        };
        assert!(
            !reason.contains('\n') && !reason.contains('\u{1b}'),
            "{reason:?}"
        );
        assert!(matches!(
            message(&json!({ "type": "health", "state": "degraded" })),
            ProgramMessage::Health(ProgramHealth::Degraded(_))
        ));
        assert!(
            refusal(&json!({ "type": "health", "state": "sleepy" })).contains("not a health state")
        );
    }

    #[test]
    fn results_carry_a_status() {
        let status = |json: Json| match message(&json) {
            ProgramMessage::Result { id: 3, status } => status,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": true })),
            Status::Success
        );
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": false })),
            Status::Failure
        );
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": false, "status": "busy" })),
            Status::Busy
        );
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": false, "status": "timeout" })),
            Status::Timeout
        );
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": false, "status": "constraint-error" })),
            Status::ConstraintError
        );
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": false, "status": "new-in-version-2" })),
            Status::Failure
        );
        // `ok` decides: a status next to `true` changes nothing.
        assert_eq!(
            status(json!({ "type": "result", "id": 3, "ok": true, "status": "busy" })),
            Status::Success
        );
        assert!(
            refusal(&json!({ "type": "result", "id": -1, "ok": true }))
                .contains("`result` message")
        );
    }

    #[test]
    fn junk_is_refused_with_a_bounded_text_that_is_safe_to_print() {
        for junk in [
            &b"hello"[..],
            b"{",
            b"[1, 2]",
            b"42",
            b"\"type\"",
            b"{\"key\": \"lamp\"}",
            b"{\"type\": 7}",
            b"\xff\xfe\x00",
            b"{\"type\": \"hello\"}",
            b"{\"type\": \"hello\", \"protocol\": \"one\"}",
        ] {
            let refusal = parse(junk).expect_err("junk is refused");
            assert!(!refusal.message().is_empty());
        }
        let hostile = format!(
            "{{\"type\": \"device\", \"key\": \"k\", \"name\": \"n\", \"kind\": \"{}\\u001b[2J\\n\"}}",
            "y".repeat(10_000)
        );
        let refusal = parse(hostile.as_bytes()).expect_err("no such kind");
        let text = refusal.to_string();
        assert!(
            text.chars().count() <= MAX_REFUSAL_CHARS + 1,
            "{}",
            text.len()
        );
        assert!(text.chars().all(|c| !c.is_control()), "{text:?}");
        let long = vec![b' '; MAX_LINE_BYTES + 1];
        assert!(parse(&long).unwrap_err().message().contains("longer than"));
    }

    #[test]
    fn nesting_without_end_is_refused_not_followed() {
        let deep = format!("{}{}", "[".repeat(50_000), "]".repeat(50_000));
        assert!(parse(deep.as_bytes()).is_err());
        let deep = format!(
            "{{\"type\":\"ready\",\"x\":{}1{}}}",
            "{\"a\":".repeat(5000),
            "}".repeat(5000)
        );
        assert!(parse(deep.as_bytes()).is_err());
    }

    fn sent(text: Option<String>) -> Json {
        let text = text.expect("the command has a line");
        assert!(!text.contains('\n'), "{text}");
        serde_json::from_str(&text).expect("the line is JSON")
    }

    #[test]
    fn the_messages_of_the_service_are_single_lines_of_json() {
        assert_eq!(
            sent(Some(super::hello("garden"))),
            json!({ "type": "hello", "protocols": [1], "instance": "garden" })
        );
        assert_eq!(
            sent(Some(super::ping(4))),
            json!({ "type": "ping", "id": 4 })
        );
        assert_eq!(sent(Some(super::stop())), json!({ "type": "stop" }));
        let refusal = parse(b"nonsense\n").unwrap_err();
        let error = sent(Some(super::error(&refusal)));
        assert_eq!(error["type"], "error");
        assert!(error["message"].as_str().unwrap().contains("not JSON"));
    }

    #[test]
    fn commands_are_written_with_their_fields() {
        let lamp = key("lamp");
        let write = |command: DeviceCommand| sent(command_line(&lamp, Some(0), &command, None));
        fn command_line(
            key: &DeviceKey,
            part: Option<u16>,
            command: &DeviceCommand,
            id: Option<u64>,
        ) -> Option<String> {
            super::command(key, part, command, id)
        }
        assert_eq!(
            write(DeviceCommand::SetOnOff { on: true }),
            json!({ "type": "command", "key": "lamp", "part": 0, "command": "set-on-off", "on": true })
        );
        assert_eq!(
            write(DeviceCommand::SetLevel {
                level: 128,
                transition: Some(Duration::from_millis(400)),
                on_off: Some(true),
            }),
            json!({ "type": "command", "key": "lamp", "part": 0, "command": "set-level",
                    "level": 128, "transition_ms": 400, "on_off": true })
        );
        assert_eq!(
            write(DeviceCommand::SetLevel {
                level: 1,
                transition: None,
                on_off: None
            }),
            json!({ "type": "command", "key": "lamp", "part": 0, "command": "set-level", "level": 1 })
        );
        assert_eq!(
            write(DeviceCommand::SetColorTemperature {
                mireds: 370,
                transition: None
            })["mireds"],
            370
        );
        assert_eq!(
            write(DeviceCommand::SetHue {
                hue: 9,
                transition: None
            })["hue"],
            9
        );
        assert_eq!(
            write(DeviceCommand::SetSaturation {
                saturation: 8,
                transition: None
            })["saturation"],
            8
        );
        let both = write(DeviceCommand::SetHueAndSaturation {
            hue: 1,
            saturation: 2,
            transition: Some(Duration::from_secs(1)),
        });
        assert_eq!(
            (&both["hue"], &both["saturation"], &both["transition_ms"]),
            (&json!(1), &json!(2), &json!(1000))
        );
        let xy = write(DeviceCommand::SetColorXy {
            x: 10,
            y: 20,
            transition: None,
        });
        assert_eq!(
            (&xy["command"], &xy["x"], &xy["y"]),
            (&json!("set-color-xy"), &json!(10), &json!(20))
        );
        assert_eq!(
            write(DeviceCommand::OpenCovering)["command"],
            "open-covering"
        );
        assert_eq!(
            write(DeviceCommand::CloseCovering)["command"],
            "close-covering"
        );
        assert_eq!(
            write(DeviceCommand::StopCovering)["command"],
            "stop-covering"
        );
        assert_eq!(
            write(DeviceCommand::SetLiftPosition {
                percent100ths: 5000
            })["percent100ths"],
            5000
        );
        assert_eq!(
            write(DeviceCommand::SetTiltPosition { percent100ths: 100 })["command"],
            "set-tilt-position"
        );
        assert_eq!(
            write(DeviceCommand::SetHeatingSetpoint { temperature: 2100 })["temperature"],
            2100
        );
        assert_eq!(
            write(DeviceCommand::SetCoolingSetpoint { temperature: -50 })["temperature"],
            -50
        );
        for (mode, name) in [
            (SystemMode::Off, "off"),
            (SystemMode::Auto, "auto"),
            (SystemMode::Cool, "cool"),
            (SystemMode::Heat, "heat"),
        ] {
            assert_eq!(write(DeviceCommand::SetSystemMode { mode })["mode"], name);
        }
        assert_eq!(
            write(DeviceCommand::Identify {
                duration: Duration::from_secs(5)
            })["duration_ms"],
            5000
        );
        let effect = write(DeviceCommand::TriggerEffect {
            effect: 1,
            variant: 0,
        });
        assert_eq!(
            (&effect["effect"], &effect["variant"]),
            (&json!(1), &json!(0))
        );
        let written = write(DeviceCommand::Written {
            attribute: Attribute::OnLevel,
            value: Value::U8(7),
        });
        assert_eq!(
            (&written["attribute"], &written["value"]),
            (&json!("on-level"), &json!(7))
        );

        // A rename of the device as a whole has no part; an awaited answer has an id.
        assert_eq!(
            sent(command(
                &lamp,
                None,
                &DeviceCommand::Rename("Desk \"lamp\"\n".into()),
                None
            )),
            json!({ "type": "command", "key": "lamp", "command": "rename", "name": "Desk \"lamp\"\n" })
        );
        assert_eq!(
            sent(command(
                &lamp,
                Some(2),
                &DeviceCommand::SetOnOff { on: false },
                Some(41)
            )),
            json!({ "type": "command", "key": "lamp", "part": 2, "command": "set-on-off",
                    "on": false, "id": 41 })
        );
    }

    #[test]
    fn a_write_of_an_attribute_without_a_name_has_no_line() {
        let raw = Attribute::Raw(
            matter_rs_engine::ClusterId::new(0xFFF1_FC00),
            matter_rs_engine::AttributeId::new(1),
        );
        assert_eq!(
            command(
                &key("lamp"),
                Some(0),
                &DeviceCommand::Written {
                    attribute: raw,
                    value: Value::Null
                },
                None
            ),
            None
        );
    }

    #[test]
    fn values_of_every_form_have_a_json_form() {
        assert_eq!(super::value_to_json(&Value::I16(-5)), json!(-5));
        assert_eq!(super::value_to_json(&Value::U64(u64::MAX)), json!(u64::MAX));
        assert_eq!(super::value_to_json(&Value::F32(f32::NAN)), Json::Null);
        assert_eq!(super::value_to_json(&Value::Utf8("a".into())), json!("a"));
        assert_eq!(
            super::value_to_json(&Value::Octets(vec![1, 255])),
            json!([1, 255])
        );
        assert_eq!(
            super::value_to_json(&Value::List(vec![Value::Null, Value::Bool(true)])),
            json!([null, true])
        );
        assert_eq!(
            super::value_to_json(&Value::Struct(vec![(0, Value::U8(1)), (2, Value::I8(-1))])),
            json!({ "0": 1, "2": -1 })
        );
    }

    proptest! {
        /// Whatever the bytes are, parsing answers; a refusal is short and printable.
        #[test]
        fn parse_takes_any_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            if let Err(refusal) = parse(&bytes) {
                prop_assert!(refusal.message().chars().count() <= MAX_REFUSAL_CHARS + 1);
                prop_assert!(refusal.message().chars().all(|c| !c.is_control()));
            }
        }

        /// The same for lines that are JSON objects with the fields of the protocol.
        #[test]
        fn parse_takes_any_object(
            kind in prop_oneof![
                Just("hello"), Just("device"), Just("values"), Just("event"), Just("reachable"),
                Just("remove"), Just("ready"), Just("health"), Just("result"), Just("pong"),
            ],
            fields in proptest::collection::vec(
                (
                    prop_oneof![
                        Just("key"), Just("name"), Just("kind"), Just("parts"), Just("values"),
                        Just("unknown"), Just("part"), Just("event"), Just("id"), Just("ok"),
                        Just("protocol"), Just("state"), Just("message"), Just("reachable"),
                        Just("features"), Just("layout"), Just("position"), Just("count"),
                    ],
                    prop_oneof![
                        Just(json!(null)), Just(json!(true)), Just(json!(1)), Just(json!(-1)),
                        Just(json!(1.5)), Just(json!("lamp")), Just(json!("on-off-light")),
                        Just(json!([])), Just(json!({})), Just(json!({ "on-off": true })),
                        Just(json!([{ "kind": "on-off-light", "values": { "on-off": 3 } }])),
                        Just(json!(["heating"])), Just(json!(u64::MAX)),
                    ],
                ),
                0..8,
            ),
        ) {
            let mut object = serde_json::Map::new();
            object.insert("type".into(), json!(kind));
            for (name, value) in fields {
                object.insert(name.into(), value);
            }
            let line = Json::Object(object).to_string();
            if let Err(refusal) = parse(line.as_bytes()) {
                prop_assert!(refusal.message().chars().count() <= MAX_REFUSAL_CHARS + 1);
            }
        }
    }
}
