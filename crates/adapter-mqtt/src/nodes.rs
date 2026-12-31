//! The devices the controller commissioned, as topics of the instance: the pure part.
//!
//! In controller mode the instance mirrors every commissioned Matter device ("node") below
//! its own name, with fixed topic names:
//!
//! | Topic | Retained | Payload |
//! |---|---|---|
//! | `<name>/status/nodes/<node>/reachable` | yes | whether the device answers |
//! | `<name>/status/nodes/<node>/<endpoint>/<item>` | yes | a value of a part, in the unit of the item |
//! | `<name>/status/nodes/<node>/<endpoint>/<reading>` | yes | what the endpoint measures: `power`, `voltage`, `current`, `energy_imported`, `energy_exported` |
//! | `<name>/status/nodes/<node>/<endpoint>/action` | no | what a button did: `press`, `multi-press-<n>`, `long-press`, `long-release` |
//! | `<name>/status/nodes/<node>/update` | yes | the firmware of a device that takes updates: what it runs, what was found, what is in progress ([`json_of_update`]) |
//! | `<name>/set/nodes/<node>/update` | – | the number of the version to install, plain or `{"val": ...}` |
//! | `<name>/set/nodes/<node>/<endpoint>/<item>` | – | a value to set, plain or `{"val": ...}` |
//!
//! `<node>` is the node's topic name, `<endpoint>` the number of the part's endpoint on the
//! device; the endpoint level is always there. The items are those of the device mappings
//! ([`crate::attributes`]) with their default names, types and units, so a value reads the
//! same whether the device is controlled here or mapped from another source.
//!
//! This module computes what is to be published for a node ([`status_of`]), reads a `set`
//! message ([`parse_set_topic`], [`set_of`]) and names the topics. It does no input or
//! output; the adapter's runner does.
//!
//! # Values
//!
//! A value is published as the device reported it: null is `null`, and an attribute the
//! device never reported has no topic. Three items are not the raw attribute:
//!
//! - `moving` is the movement of the covering as a whole, the first two bits of
//!   `OperationalStatus`: `stopped`, `opening` or `closing`.
//! - `running_state` is `heating` when the heat stage is on, `cooling` when the cool stage
//!   is on, else `idle`.
//! - `occupancy` is the first bit of the bitmap, as a boolean.
//!
//! A `system_mode` the device reports that is none of `off`, `auto`, `cool`, `heat` is
//! published as `null`: the item has no word for it.
//!
//! # Readings
//!
//! What a device measures of its electricity
//! ([`readings`](matter_rs_adapter_api::controlled::readings)) is published below the
//! endpoint that measures, which may be a part (a plug that measures) or an endpoint
//! that has no other item (an electrical sensor of its own). A reading is an integer in
//! the unit of its cluster (mW, mV, mA, mWh), written out in full whatever its size: a
//! signed 64-bit number is never rounded here. It cannot be set.

use std::net::{IpAddr, SocketAddr};

use matter_rs_adapter_api::controlled::{
    ControlledPart, ControlledSet, ControlledState, FirmwareUpdate, FirmwareVersion, Measured,
    Reading, UpdateAvailability,
};
use matter_rs_bridge::{Attribute, DeviceKind};
use matter_rs_engine::{EndpointId, Value};
use serde_json::{Value as Json, json};

use crate::attributes::{self, MappableAttribute};
use crate::payload;
use crate::transform::{Transform, ValueType};

/// The topic level below `status` and `set` that holds the nodes.
pub const LEVEL: &str = "nodes";

/// The item of a node that says whether its device answers.
pub const REACHABLE: &str = "reachable";

/// The item of a node that shows its firmware and takes the version to install.
pub const UPDATE: &str = "update";

/// The item a button's actions are published on.
pub const ACTION: &str = "action";

/// The item a reading is published on.
#[must_use]
pub const fn reading_item(reading: Reading) -> &'static str {
    match reading {
        Reading::Power => "power",
        Reading::Voltage => "voltage",
        Reading::Current => "current",
        Reading::EnergyImported => "energy_imported",
        Reading::EnergyExported => "energy_exported",
        // A reading added later is published when this table names its item.
        _ => "",
    }
}

/// The JSON value of a reading: the integer as it is, with every digit, or null.
#[must_use]
pub fn json_of_reading(value: Measured) -> Json {
    value.map_or(Json::Null, Json::from)
}

/// The longest `failure` of an update in characters: what Home Assistant shows of a release
/// summary (<https://developers.home-assistant.io/docs/core/entity/update/>).
const FAILURE_MAX: usize = 255;

/// Why the last update of a node did not succeed, in words, as long as that is what there is
/// to say: `None` when there was none or it succeeded, while another one runs, when the
/// device has that version or newer, and when nothing or a newer version is offered now.
fn failure_of(update: &FirmwareUpdate) -> Option<String> {
    let last = update.last.as_ref().filter(|last| last.end != "updated")?;
    let offered = match &update.availability {
        UpdateAvailability::NewerWithoutFile { version, .. } => Some(*version),
        other => other.found().map(|found| found.version.number),
    };
    if update.running.is_some()
        || update.availability == UpdateAvailability::UpToDate
        || offered.is_some_and(|offered| offered > last.version)
        || update
            .installed
            .as_ref()
            .is_some_and(|installed| installed.number >= last.version)
    {
        return None;
    }
    let text = format!(
        "The update to version {} did not succeed: {}",
        last.version, last.message
    );
    Some(plain_text(&text, FAILURE_MAX))
}

/// A text that may come from a device, a ledger or a file as one line of at most `max`
/// characters: without control and direction characters, and with `[removed]` for every
/// word that is an address or a path.
fn plain_text(text: &str, max: usize) -> String {
    let visible: String = text
        .chars()
        .map(|c| match c {
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let line = visible
        .split_whitespace()
        .map(|word| {
            if !is_address(word) {
                word
            } else if word.ends_with(':') {
                "[removed]:"
            } else {
                "[removed]"
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Whether a word names a place: a URL or a path, something with an `@`, an IP address or a
/// host with a port.
fn is_address(word: &str) -> bool {
    if word.contains(['/', '\\', '@']) {
        return true;
    }
    let core = word.trim_matches(|c: char| "()<>{},;.\"'`".contains(c));
    let core = core
        .strip_suffix(':')
        .filter(|c| !c.ends_with(':'))
        .unwrap_or(core);
    let bare = core.trim_start_matches('[').trim_end_matches(']');
    let unzoned = bare.split('%').next().unwrap_or_default();
    unzoned.parse::<IpAddr>().is_ok()
        || core.parse::<SocketAddr>().is_ok()
        || core.rsplit_once(':').is_some_and(|(host, port)| {
            host.contains('.') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The firmware of a node as its `update` item shows it. Every member is always there; what
/// is not known, or does not apply, is null.
///
/// The texts come from the device, a ledger or a file and are passed on as JSON strings. Times
/// are milliseconds since the Unix epoch, as `ts` and `lc` around them.
#[must_use]
pub fn json_of_update(update: &FirmwareUpdate) -> Json {
    let version = |version: &FirmwareVersion| json!({ "version": version.number, "version_string": version.text });
    let millis = |seconds: u64| seconds.saturating_mul(1000);
    let newer = match &update.availability {
        UpdateAvailability::NewerWithoutFile { version, reason } => {
            json!({ "version": version, "reason": reason })
        }
        _ => Json::Null,
    };
    json!({
        "installed": update.installed.as_ref().map(version),
        "availability": update.availability.name(),
        "found": update.availability.found().map(|found| json!({
            "version": found.version.number,
            "version_string": found.version.text,
            "source": found.source.name(),
            "size": found.size,
            "release_notes": found.release_notes,
        })),
        "newer": newer,
        "error": update.error,
        "failure": failure_of(update),
        "in_progress": update.running.as_ref().map(|running| json!({
            "version": running.version,
            "source": running.source.name(),
            "step": running.step,
            "percent": running.percent,
            "started": millis(running.started),
        })),
        "last": update.last.as_ref().map(|last| json!({
            "version": last.version,
            "source": last.source.name(),
            "from_version": last.from_version,
            "started": millis(last.started),
            "ended": millis(last.ended),
            "end": last.end,
            "message": last.message,
        })),
    })
}

/// The items a part of a node has: the ones of its kind whose attribute the device serves,
/// and the `command` of a window covering.
pub fn items_of(part: &ControlledPart) -> impl Iterator<Item = &'static MappableAttribute> + '_ {
    attributes::of_kind(part.kind).filter(|item| match item.attribute {
        Some(attribute) => part.has_attribute(attribute),
        None => part.kind == DeviceKind::WindowCovering,
    })
}

/// The item of a part with this name on the broker.
#[must_use]
pub fn item_of(part: &ControlledPart, name: &str) -> Option<&'static MappableAttribute> {
    items_of(part).find(|item| item.item == name)
}

/// The JSON value of an item for a value the device reported; `None` when the value is of
/// another type than the item's, which is then not published.
#[must_use]
pub fn json_of(item: &MappableAttribute, value: &Value) -> Option<Json> {
    if matches!(value, Value::Null) {
        return Some(Json::Null);
    }
    let bits = || -> Option<u64> {
        match value {
            Value::U8(n) => Some(u64::from(*n)),
            Value::U16(n) => Some(u64::from(*n)),
            Value::U32(n) => Some(u64::from(*n)),
            Value::U64(n) => Some(*n),
            _ => None,
        }
    };
    match item.attribute {
        Some(Attribute::CoveringOperationalStatus) => {
            return Some(match bits()? & 0b11 {
                0b00 => Json::from("stopped"),
                0b01 => Json::from("opening"),
                0b10 => Json::from("closing"),
                _ => Json::Null,
            });
        }
        Some(Attribute::ThermostatRunningState) => {
            let bits = bits()?;
            return Some(Json::from(if bits & 0b01 != 0 {
                "heating"
            } else if bits & 0b10 != 0 {
                "cooling"
            } else {
                "idle"
            }));
        }
        Some(Attribute::Occupancy) => return Some(Json::Bool(bits()? & 0b1 != 0)),
        _ => {}
    }
    match item.value_type {
        ValueType::Bool => bool::try_from(value.clone()).ok().map(Json::Bool),
        ValueType::Choice(_) => {
            bits()?;
            Some(
                item.value_type
                    .word_of(value)
                    .map_or(Json::Null, Json::from),
            )
        }
        ValueType::Integer { .. } => item.value_type.number_of(value).map(payload::number),
    }
}

/// The topic of a node's item below `<name>/status/` or `<name>/set/`.
#[must_use]
pub fn node_topic(topic: &str, item: &str) -> String {
    format!("{LEVEL}/{topic}/{item}")
}

/// The topic of a part's item below `<name>/status/` or `<name>/set/`.
#[must_use]
pub fn part_topic(topic: &str, endpoint: EndpointId, item: &str) -> String {
    format!("{LEVEL}/{topic}/{}/{item}", endpoint.raw())
}

/// The retained status items of a node, as topics below `<name>/status/` with their
/// values: `reachable`, `update` for a device that takes firmware updates, every item of
/// every part whose value is known, and every reading of every meter that is known. Nothing
/// for a node that is not mirrored.
#[must_use]
pub fn status_of(state: &ControlledState) -> Vec<(String, Json)> {
    let device = &state.device;
    if !device.mirrored {
        return Vec::new();
    }
    let mut items = vec![(
        node_topic(&device.topic, REACHABLE),
        Json::Bool(state.reachable),
    )];
    if let Some(update) = &state.update {
        items.push((node_topic(&device.topic, UPDATE), json_of_update(update)));
    }
    for part in &device.parts {
        for item in items_of(part) {
            let Some(attribute) = item.attribute else {
                continue;
            };
            let json = state
                .values
                .get(&(part.endpoint, attribute))
                .and_then(|value| json_of(item, value));
            if let Some(json) = json {
                items.push((part_topic(&device.topic, part.endpoint, item.item), json));
            }
        }
    }
    for meter in &device.meters {
        for reading in &meter.readings {
            let item = reading_item(*reading);
            let Some(value) = state.readings.get(&(meter.endpoint, *reading)) else {
                continue;
            };
            if !item.is_empty() {
                items.push((
                    part_topic(&device.topic, meter.endpoint, item),
                    json_of_reading(*value),
                ));
            }
        }
    }
    items
}

/// What a `set` topic names: the node's topic name, the endpoint and the item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetTopic<'a> {
    /// The node's topic name.
    pub node: &'a str,
    /// The endpoint of the part.
    pub endpoint: EndpointId,
    /// The item.
    pub item: &'a str,
}

/// Reads the part of a `set` topic behind `<name>/set/nodes/`: `<node>/<endpoint>/<item>`.
///
/// # Errors
///
/// What is wrong with the topic, for the log.
pub fn parse_set_topic(rest: &str) -> Result<SetTopic<'_>, &'static str> {
    let mut levels = rest.split('/');
    let (Some(node), Some(endpoint), Some(item), None) =
        (levels.next(), levels.next(), levels.next(), levels.next())
    else {
        return Err("the topic is not `<node>/<endpoint>/<item>`");
    };
    if node.is_empty() || item.is_empty() {
        return Err("the topic is not `<node>/<endpoint>/<item>`");
    }
    // The number as it is published: no sign, no leading zeros.
    let number = endpoint
        .parse::<u16>()
        .ok()
        .filter(|number| number.to_string() == endpoint)
        .ok_or("the endpoint is no endpoint number")?;
    Ok(SetTopic {
        node,
        endpoint: EndpointId::new(number),
        item,
    })
}

/// The node's topic name in the part of a `set` topic behind `<name>/set/nodes/`, when it
/// asks for a firmware update: `<node>/update`.
#[must_use]
pub fn update_topic(rest: &str) -> Option<&str> {
    let (node, item) = rest.split_once('/')?;
    (item == UPDATE && !node.is_empty()).then_some(node)
}

/// The version a `set` message asks to have installed: its number, plain or as
/// `{"val": ...}`, as a number or as its decimal digits.
///
/// Nothing is rounded, clamped or guessed: a payload that is not exactly the number of a
/// version names none, and there is no word for "the newest".
///
/// # Errors
///
/// Why the payload names no version; the reason never repeats the payload.
pub fn version_of(bytes: &[u8]) -> Result<u32, &'static str> {
    const NO_NUMBER: &str = "the payload is not the number of a version";
    let json = payload::parse(bytes)
        .map(payload::unwrap_val)
        .ok_or("the payload is empty")?;
    match &json {
        Json::Number(number) => number.as_u64(),
        Json::String(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    }
    .and_then(|number| u32::try_from(number).ok())
    .ok_or(NO_NUMBER)
}

/// What a `set` message asks a part for.
///
/// # Errors
///
/// Why the message sets nothing, for the log: an item the part does not have or that
/// cannot be set, a payload that is no value of the item. The reason never repeats the
/// payload.
pub fn set_of(part: &ControlledPart, item: &str, bytes: &[u8]) -> Result<ControlledSet, String> {
    let Some(item) = item_of(part, item) else {
        return Err(String::from("the part has no such item"));
    };
    let value = value_of(item, bytes)?;
    let Some(attribute) = item.attribute else {
        // The `command` of a window covering.
        return Ok(match u8::try_from(value) {
            Ok(attributes::COMMAND_OPEN) => ControlledSet::Open,
            Ok(attributes::COMMAND_CLOSE) => ControlledSet::Close,
            _ => ControlledSet::Stop,
        });
    };
    Ok(ControlledSet::Value { attribute, value })
}

/// The value a `set` payload carries for `item`.
///
/// # Errors
///
/// Why the payload is no value of the item; the reason never repeats the payload.
pub(crate) fn value_of(item: &MappableAttribute, bytes: &[u8]) -> Result<Value, String> {
    let Some(json) = payload::parse(bytes).map(payload::unwrap_val) else {
        return Err(String::from("the payload is empty"));
    };
    if json.is_null() {
        return Err(String::from("null cannot be set"));
    }
    // A number must be one of the item's range: a set is not bent into it.
    if let (ValueType::Integer { min, max, .. }, Some(number)) =
        (item.value_type, payload::to_f64(&json))
    {
        // Compared as numbers; the bounds are small integers.
        #[allow(clippy::cast_precision_loss)]
        let (low, high) = (min as f64, max as f64);
        if !number.is_finite() || number < low || number > high {
            return Err(format!("the value is not within {min} to {max}"));
        }
    }
    Transform::default()
        .inbound(item.value_type, Some(json))
        .map_err(|rejected| rejected.to_string())
}

/// Feeds arbitrary bytes to the readers of this module; for the fuzz target. `part` is a
/// part of a node, `data` a topic and a payload separated by the first line feed.
#[doc(hidden)]
pub fn fuzz_set(part: &ControlledPart, data: &[u8]) {
    let (topic, bytes) = match data.iter().position(|byte| *byte == b'\n') {
        Some(at) => (&data[..at], &data[at + 1..]),
        None => (data, &[][..]),
    };
    let topic = String::from_utf8_lossy(topic);
    if let Some(node) = update_topic(&topic) {
        assert_eq!(format!("{node}/{UPDATE}"), topic);
        assert!(!node.contains('/'));
        assert!(parse_set_topic(&topic).is_err());
    }
    if let Ok(version) = version_of(bytes) {
        // What was read as a version is that number, in digits.
        assert_eq!(version_of(version.to_string().as_bytes()), Ok(version));
    }
    if let Ok(set) = parse_set_topic(&topic) {
        // What was read names the same topic again.
        assert_eq!(
            format!("{}/{}/{}", set.node, set.endpoint.raw(), set.item),
            topic
        );
        if let Ok(set) = set_of(part, set.item, bytes) {
            // Whatever is read is something the part can be asked for or says why not.
            let _ = part
                .command_for(&set, |_| Some(Value::U16(0)))
                .and_then(|command| part.requests(&command));
        }
    }
    for item in items_of(part) {
        let _ = set_of(part, item.item, bytes);
    }
}
