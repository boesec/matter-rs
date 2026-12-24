//! What counts as a device's echo of a command, for devices in confirm mode.
//!
//! A device in confirm mode (`confirm_commands`) gets an answer to a typed command only when its
//! source shows on a status topic that the device took it. What the adapter waits for depends on
//! the command, and is the public contract in `doc/mqtt.md`:
//!
//! - a switch, a setpoint or a system mode: the commanded value;
//! - a level or a colour, which a device may move to over a transition: the commanded value, or
//!   a value on the way to it from where the device was;
//! - a window covering, which takes long to arrive: a position on the way to the target (or the
//!   target itself), or a `moving` report in the direction of the target; a stop: `moving` says
//!   stopped.
//!
//! The commanded value is compared as the source would echo it: sent through the item's
//! transform and read back, so that a scale that rounds does not turn an echo into a failure. A
//! requirement the device meets already when the command arrives (a lamp told to switch on that
//! is on) counts as met. A command for which the mapping has no status item to watch is
//! answered at once, as without confirm mode.

use matter_rs_bridge::{Attribute, DeviceCommand, DeviceKind, PartFeature, PartIndex, SystemMode};
use matter_rs_engine::Value;

use crate::attributes::SYSTEM_MODE;
use crate::mapping::{ResolvedDevice, ResolvedItem};

/// The movement field of the Window Covering cluster's `OperationalStatus` for the covering as
/// a whole: stopped.
const STOPPED: u8 = 0b00;
/// The movement field: opening.
const OPENING: u8 = 0b01;
/// The movement field: closing.
const CLOSING: u8 = 0b10;
/// The mask of the movement field of the covering as a whole.
const MOVEMENT_MASK: u8 = 0b11;

/// What a report must show.
#[derive(Debug, Clone, PartialEq)]
enum Check {
    /// Exactly this value.
    Equals(Value),
    /// This value, or one strictly between where the device was and this value.
    Toward {
        /// Where the device was when the command arrived, when it was known.
        from: Option<f64>,
        /// The commanded value as the source echoes it.
        target: f64,
    },
    /// A movement report: this movement, or any movement when `None`.
    Movement(Option<u8>),
}

/// One report that counts: an attribute of a part and what its value must show.
#[derive(Debug, Clone, PartialEq)]
struct Expectation {
    part: PartIndex,
    attribute: Attribute,
    check: Check,
}

impl Expectation {
    fn matches(&self, part: PartIndex, attribute: Attribute, value: &Value) -> bool {
        if part != self.part || attribute != self.attribute {
            return false;
        }
        match &self.check {
            Check::Equals(expected) => value == expected,
            Check::Toward { from, target } => {
                let Some(reported) = number(value) else {
                    return false;
                };
                if reported == *target {
                    return true;
                }
                from.is_some_and(|from| {
                    let (low, high) = if from < *target {
                        (from, *target)
                    } else {
                        (*target, from)
                    };
                    reported > low && reported < high
                })
            }
            Check::Movement(wanted) => {
                let Some(field) = movement(value) else {
                    return false;
                };
                match wanted {
                    Some(wanted) => field == *wanted,
                    None => field != STOPPED,
                }
            }
        }
    }

    /// Whether the value the device had when the command arrived meets the expectation
    /// already. A movement that is under way says nothing about a new command; only a stop
    /// that finds the covering stopped is met.
    fn met_by(&self, current: Option<&Value>) -> bool {
        let Some(current) = current else {
            return false;
        };
        match &self.check {
            Check::Equals(expected) => current == expected,
            Check::Toward { target, .. } => number(current) == Some(*target),
            Check::Movement(Some(STOPPED)) => movement(current) == Some(STOPPED),
            Check::Movement(_) => false,
        }
    }
}

/// What a command waits for: every requirement is met by a report that matches one of its
/// expectations.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Echo {
    requirements: Vec<Vec<Expectation>>,
}

impl Echo {
    /// Whether every requirement is met.
    pub(crate) fn is_met(&self) -> bool {
        self.requirements.is_empty()
    }

    /// Takes a report: the requirements it meets are met. Returns whether the report met any.
    pub(crate) fn report(&mut self, part: PartIndex, attribute: Attribute, value: &Value) -> bool {
        let before = self.requirements.len();
        self.requirements.retain(|alternatives| {
            !alternatives
                .iter()
                .any(|expectation| expectation.matches(part, attribute, value))
        });
        self.requirements.len() != before
    }
}

/// What the device must report for `command` of `part` to count as taken; `None` when the
/// mapping has no status item that could show it. `current` is the value the bridge serves for
/// an attribute of a part right now: in confirm mode the bridge sets no target before the
/// confirmation, so that is what the device reported last.
pub(crate) fn expect(
    device: &ResolvedDevice,
    part: PartIndex,
    command: &DeviceCommand,
    current: &dyn Fn(PartIndex, Attribute) -> Option<Value>,
) -> Option<Echo> {
    let watch = |name: &str| watched(device, part, name);
    let equals = |name: &str, value: Value| {
        watch(name).map(|(item, attribute)| Expectation {
            part,
            attribute,
            check: Check::Equals(round_trip(item, value)),
        })
    };
    let toward = |name: &str, value: Value| {
        watch(name).and_then(|(item, attribute)| {
            let target = number(&round_trip(item, value))?;
            let from = current(part, attribute).as_ref().and_then(number);
            Some(Expectation {
                part,
                attribute,
                check: Check::Toward { from, target },
            })
        })
    };
    let moving = |wanted: Option<u8>| {
        watch("moving").map(|(_, attribute)| Expectation {
            part,
            attribute,
            check: Check::Movement(wanted),
        })
    };
    let one = |expectation: Option<Expectation>| vec![expectation];
    let requirements: Vec<Vec<Option<Expectation>>> = match command {
        DeviceCommand::SetOnOff { on } => vec![one(equals("on-off", Value::Bool(*on)))],
        // A light that a level command switches off need not report a level: its state is
        // the echo, where the source reports it.
        DeviceCommand::SetLevel {
            on_off: Some(false),
            ..
        } if watch("on-off").is_some() => vec![one(equals("on-off", Value::Bool(false)))],
        DeviceCommand::SetLevel { level, on_off, .. } => {
            let mut requirements = vec![one(toward("level", Value::U8(*level)))];
            if let Some(on) = on_off {
                requirements.push(one(equals("on-off", Value::Bool(*on))));
            }
            requirements
        }
        DeviceCommand::SetColorTemperature { mireds, .. } => {
            vec![one(toward("color-temperature", Value::U16(*mireds)))]
        }
        DeviceCommand::SetHue { hue, .. } => vec![one(toward("hue", Value::U8(*hue)))],
        DeviceCommand::SetSaturation { saturation, .. } => {
            vec![one(toward("saturation", Value::U8(*saturation)))]
        }
        DeviceCommand::SetHueAndSaturation {
            hue, saturation, ..
        } => vec![
            one(toward("hue", Value::U8(*hue))),
            one(toward("saturation", Value::U8(*saturation))),
        ],
        DeviceCommand::SetColorXy { x, y, .. } => vec![
            one(toward("color-x", Value::U16(*x))),
            one(toward("color-y", Value::U16(*y))),
        ],
        DeviceCommand::OpenCovering => vec![vec![
            toward("position", Value::U16(0)),
            moving(Some(OPENING)),
        ]],
        DeviceCommand::CloseCovering => vec![vec![
            toward("position", Value::U16(10000)),
            moving(Some(CLOSING)),
        ]],
        DeviceCommand::StopCovering => vec![one(moving(Some(STOPPED)))],
        DeviceCommand::SetLiftPosition { percent100ths } => {
            let from = current(part, Attribute::LiftPosition)
                .as_ref()
                .and_then(number);
            let direction = from.map(|from| {
                if f64::from(*percent100ths) < from {
                    OPENING
                } else {
                    CLOSING
                }
            });
            vec![vec![
                toward("position", Value::U16(*percent100ths)),
                moving(direction),
            ]]
        }
        DeviceCommand::SetTiltPosition { percent100ths } => vec![vec![
            toward("tilt", Value::U16(*percent100ths)),
            // A source reports the movement of the covering, not of its tilt.
            moving(None),
        ]],
        DeviceCommand::SetHeatingSetpoint { temperature } => {
            vec![one(equals("heating-setpoint", Value::I16(*temperature)))]
        }
        DeviceCommand::SetCoolingSetpoint { temperature } => {
            vec![one(equals("cooling-setpoint", Value::I16(*temperature)))]
        }
        DeviceCommand::SetSystemMode { mode } => {
            vec![one(equals(SYSTEM_MODE, Value::U8(mode.value())))]
        }
        // Identification is not mapped to MQTT; the bridge keeps renames and written options.
        _ => Vec::new(),
    };
    // A requirement without a status item to watch cannot be checked and is left out; a
    // command left without any has nothing to wait for.
    let requirements: Vec<Vec<Expectation>> = requirements
        .into_iter()
        .map(|alternatives| alternatives.into_iter().flatten().collect::<Vec<_>>())
        .filter(|alternatives| !alternatives.is_empty())
        .collect();
    if requirements.is_empty() {
        return None;
    }
    let requirements = requirements
        .into_iter()
        .filter(|alternatives| {
            !alternatives.iter().any(|expectation| {
                expectation.met_by(current(expectation.part, expectation.attribute).as_ref())
            })
        })
        .collect();
    Some(Echo { requirements })
}

/// The commands of the device that would be answered without waiting for an echo, because the
/// mapping has no status item that could show them, each as `<command>` or, for a composed
/// device, `<command> of part <n>`. Identification is never mapped and not listed.
#[must_use]
pub fn unconfirmable(device: &ResolvedDevice) -> Vec<String> {
    let composed = device.spec.parts.len() > 1;
    let mut found = Vec::new();
    for (index, part) in device.spec.parts.iter().enumerate() {
        let Ok(part_index) = PartIndex::try_from(index) else {
            break;
        };
        let has = |feature: PartFeature| part.features.contains(&feature);
        let mut commands: Vec<(&str, DeviceCommand)> = Vec::new();
        let light = matches!(
            part.kind,
            DeviceKind::OnOffLight
                | DeviceKind::DimmableLight
                | DeviceKind::ColorTemperatureLight
                | DeviceKind::ExtendedColorLight
                | DeviceKind::OnOffPlugInUnit
        );
        if light {
            commands.push(("on/off", DeviceCommand::SetOnOff { on: true }));
        }
        if matches!(
            part.kind,
            DeviceKind::DimmableLight
                | DeviceKind::ColorTemperatureLight
                | DeviceKind::ExtendedColorLight
        ) {
            commands.push((
                "level",
                DeviceCommand::SetLevel {
                    level: 1,
                    transition: None,
                    on_off: None,
                },
            ));
        }
        if matches!(
            part.kind,
            DeviceKind::ColorTemperatureLight | DeviceKind::ExtendedColorLight
        ) {
            commands.push((
                "colour temperature",
                DeviceCommand::SetColorTemperature {
                    mireds: 1,
                    transition: None,
                },
            ));
        }
        if part.kind == DeviceKind::ExtendedColorLight {
            commands.push((
                "hue",
                DeviceCommand::SetHue {
                    hue: 1,
                    transition: None,
                },
            ));
            commands.push((
                "saturation",
                DeviceCommand::SetSaturation {
                    saturation: 1,
                    transition: None,
                },
            ));
            commands.push((
                "colour xy",
                DeviceCommand::SetColorXy {
                    x: 1,
                    y: 1,
                    transition: None,
                },
            ));
        }
        if part.kind == DeviceKind::WindowCovering {
            commands.push(("open", DeviceCommand::OpenCovering));
            commands.push(("close", DeviceCommand::CloseCovering));
            commands.push(("stop", DeviceCommand::StopCovering));
            if has(PartFeature::LiftPosition) {
                commands.push((
                    "lift position",
                    DeviceCommand::SetLiftPosition { percent100ths: 1 },
                ));
            }
            if has(PartFeature::TiltPosition) {
                commands.push((
                    "tilt position",
                    DeviceCommand::SetTiltPosition { percent100ths: 1 },
                ));
            }
        }
        if part.kind == DeviceKind::Thermostat {
            if has(PartFeature::Heating) {
                commands.push((
                    "heating setpoint",
                    DeviceCommand::SetHeatingSetpoint { temperature: 1 },
                ));
            }
            if has(PartFeature::Cooling) {
                commands.push((
                    "cooling setpoint",
                    DeviceCommand::SetCoolingSetpoint { temperature: 1 },
                ));
            }
            commands.push((
                "system mode",
                DeviceCommand::SetSystemMode {
                    mode: SystemMode::Off,
                },
            ));
        }
        for (name, command) in commands {
            if expect(device, part_index, &command, &|_, _| None).is_none() {
                found.push(if composed {
                    format!("{name} of part {part_index}")
                } else {
                    String::from(name)
                });
            }
        }
    }
    found
}

/// The item of a part's attribute `name` when the source reports it on a status topic, with
/// its attribute.
fn watched<'d>(
    device: &'d ResolvedDevice,
    part: PartIndex,
    name: &str,
) -> Option<(&'d ResolvedItem, Attribute)> {
    let item = device.item(part, name)?;
    item.status_topic.as_ref()?;
    Some((item, item.attribute.attribute?))
}

/// The value as the source echoes it: through the item's transform out and back in. A value
/// that does not go through unchanged in form stays as it is.
fn round_trip(item: &ResolvedItem, value: Value) -> Value {
    let ty = item.attribute.value_type;
    item.transform()
        .outbound(ty, &value)
        .and_then(|wire| item.transform().inbound(ty, Some(wire)).ok())
        .unwrap_or(value)
}

/// A numeric value as a number; `None` for anything else, null among it.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::U8(n) => Some(f64::from(*n)),
        Value::U16(n) => Some(f64::from(*n)),
        Value::U32(n) => Some(f64::from(*n)),
        Value::I8(n) => Some(f64::from(*n)),
        Value::I16(n) => Some(f64::from(*n)),
        Value::I32(n) => Some(f64::from(*n)),
        _ => None,
    }
}

/// The movement field of the covering as a whole in an `OperationalStatus` value.
fn movement(value: &Value) -> Option<u8> {
    match value {
        Value::U8(status) => Some(status & MOVEMENT_MASK),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
