//! The `mapping` of a `[devices.<id>]` table whose adapter is of kind `mqtt`, and its resolution
//! into topics and transforms.
//!
//! The mqtt-smarthome convention is the default: a device of source `<adapter>/<device>` reads
//! attribute `x` from `<adapter>/status/<device>/<item>` and controls it through
//! `<adapter>/set/<device>/<item>`, where `<item>` is the attribute's `snake_case` name. Only
//! deviations are spelled out in `items`. Composed devices map every part under `parts`, with
//! the part's index (or a `prefix`) as an item level.
//!
//! A `generic-switch` part has no attributes to map: its presses are events. It names an
//! `events` table instead, the topic of the source's action value and what each value means
//! (see [`crate::events`]).
//!
//! A `window-covering` part is told to open, close and stop through its `command` item, which
//! is always there and has a `set` topic only. Its `position`, `tilt` and `moving` items exist
//! only when `items` names them, and what is named decides what the covering can do: without a
//! `position` it only opens, closes and stops (see [`crate::attributes`]).

use core::fmt;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;

use matter_rs_bridge::{
    DeviceKey, DeviceKind, DeviceSpec, Layout, PartFeature, PartIndex, PartSpec,
};
use matter_rs_engine::Value;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value as Json;

use crate::attributes::{self, MappableAttribute, NAME_ITEM};
use crate::availability::Availability;
use crate::config::check_topic_level;
use crate::events::{Switch, SwitchEvent};
use crate::transform::{Scale, Transform};

/// The `mapping` table of a device on an `mqtt` adapter.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Where the device lives on the broker: its `source`, the two leading topic \
                   levels `<adapter>/<device>` of an mqtt-smarthome source, and the deviations \
                   from the convention."
)]
pub struct Mapping {
    /// The source adapter instance and the device's name on it, `<adapter>/<device>`: the device
    /// reads `<adapter>/status/<device>/<item>` and writes `<adapter>/set/<device>/<item>`, and
    /// is reachable while `<adapter>/connected` is `2` (unless `source_availability` names
    /// another topic for that).
    #[schemars(length(min = 3))]
    pub source: String,
    /// For a source adapter that is no mqtt-smarthome instance: the topic on which it says
    /// whether it runs, and the payloads that say so. It replaces the `<adapter>/connected`
    /// check for this device; the device is unreachable until the topic says "available".
    #[serde(default)]
    pub source_availability: Option<AvailabilityMapping>,
    /// The topic on which the source says whether this device is there, and the payloads that
    /// say so. The device is reachable only while its source is available and this topic says
    /// "available"; it is unreachable until the topic has said so. Not read when absent.
    #[serde(default)]
    pub availability: Option<AvailabilityMapping>,
    /// The item that reports whether the device itself is reachable
    /// (`<adapter>/status/<device>/<online>`, a boolean); the device is unreachable while it is
    /// false. Not read when absent.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub online: Option<String>,
    /// A message that makes the source publish the device's current state. The bridge sends
    /// it once after every connect to the broker and when a reload adds the device, as soon
    /// as the device's source is available, so that a source that does not retain its state
    /// is known without waiting for its next report. Nothing is asked when absent.
    #[serde(default)]
    pub query: Option<QueryMapping>,
    /// Deviations per attribute, by the attribute's name (`on-off`, `level`, `temperature`, ...,
    /// and `name` for the device label). For a composed device only `name` may appear here;
    /// its parts map their attributes in `parts`. A `window-covering` has `position`, `tilt`
    /// and `moving` only when they are named here (an empty table `{}` takes the convention's
    /// topics), and can do what is named. A `thermostat` heats with `heating-setpoint` and
    /// cools with `cooling-setpoint`, each with its `-min` and `-max` limits, and has an auto
    /// mode with `dead-band` and the word `auto` among those of `system-mode`.
    #[serde(default)]
    pub items: BTreeMap<String, ItemMapping>,
    /// For a single `generic-switch` device: where the source publishes the button's action
    /// value and which values are which presses. A composed device names the table of each
    /// switch part in `parts`.
    #[serde(default)]
    pub events: Option<EventsMapping>,
    /// For a `window-covering` part without a `moving` item: how many seconds, from 1 to 3600,
    /// the covering may move after a command or its last position report before it is shown
    /// as stopped. 120 when absent. The target then follows the last reported position, or
    /// stays as commanded when no position was reported.
    #[serde(default)]
    #[schemars(range(min = 1, max = 3600))]
    pub travel_timeout: Option<u32>,
    /// For a composed device: one entry per part, in the order of the device's `parts`. The
    /// default item of attribute `x` of part `i` is `<i>/<x>`, or `<prefix>/<x>`.
    #[serde(default)]
    pub parts: Vec<PartMapping>,
    /// Whether a controller's command for this device is answered only once the device
    /// confirmed it on its status topic; overrides `confirm_commands` of the adapter for this
    /// device. The adapter's setting when absent.
    #[serde(default)]
    pub confirm_commands: Option<bool>,
}

/// The events table of a `generic-switch` part: the topic on which the source publishes an
/// action value when the button is used, and what each value means. A message is one event; a
/// retained message, a message without an action value and a value the `map` does not list
/// are none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventsMapping {
    /// The item name of the action value under the convention
    /// (`<adapter>/status/<device>/<item>`, below the part's prefix for a composed device);
    /// `action` when absent.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub item: Option<String>,
    /// The full topic of the action value, replacing the convention's.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub status: Option<String>,
    /// A JSON pointer (`/action`) to the action value inside a payload that is a JSON
    /// document. Without it the payload is the value, plain or as the mqtt-smarthome object
    /// (its `val`).
    #[serde(default)]
    pub path: Option<String>,
    /// Action value to event, for example `{ single = "press", double = "multi-press-2",
    /// hold = "long-press", release = "long-release" }`. The events are `press`,
    /// `multi-press-<n>` (n from 2 to 255), `long-press` and `long-release`; action values
    /// are matched case-insensitively. At least one entry.
    pub map: BTreeMap<String, String>,
}

/// The message that asks a source for the current state of a device. The answer is whatever
/// the source then publishes on the device's status topics; the bridge does not wait for it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueryMapping {
    /// The full topic the message is published to, for example `zigbee/<device>/get`.
    #[schemars(length(min = 1))]
    pub topic: String,
    /// The payload, published as it is, for example `{"state":""}`; empty when absent.
    #[serde(default)]
    pub payload: String,
}

/// The message that asks the source for a device's state, as the adapter publishes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// The topic.
    pub topic: String,
    /// The payload.
    pub payload: String,
}

/// An availability topic: where a source adapter or a device says whether it is there, and
/// which payloads mean what. A payload the `map` does not list changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AvailabilityMapping {
    /// The full topic the availability is published on.
    #[schemars(length(min = 1))]
    pub topic: String,
    /// A JSON pointer (`/state`) to the value inside a payload that is a JSON object. A payload
    /// that is a plain value is still matched as it is, so one mapping reads both forms.
    /// Without it an object is read as the mqtt-smarthome form (its `val`).
    #[serde(default)]
    pub path: Option<String>,
    /// Payload text to available (`true`) or unavailable (`false`), for example
    /// `{ online = true, offline = false }`; matched case-insensitively. At least one payload
    /// must map to `true`.
    pub map: BTreeMap<String, bool>,
}

impl AvailabilityMapping {
    fn resolve(&self) -> Availability {
        Availability {
            topic: self.topic.clone(),
            path: self.path.clone(),
            map: self
                .map
                .iter()
                .map(|(text, available)| (text.clone(), *available))
                .collect(),
        }
    }
}

/// The mapping of one part of a composed device.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartMapping {
    /// The item level of this part's attributes; the part's index when absent.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub prefix: Option<String>,
    /// Deviations per attribute of this part, as in the device's `items`.
    #[serde(default)]
    pub items: BTreeMap<String, ItemMapping>,
    /// For a `generic-switch` part: its events table, as the `events` of a single device.
    #[serde(default)]
    pub events: Option<EventsMapping>,
    /// For a `window-covering` part without a `moving` item: how many seconds, from 1 to 3600,
    /// the covering may move after a command or its last position report before it is shown
    /// as stopped. 120 when absent. The target then follows the last reported position, or
    /// stays as commanded when no position was reported.
    #[serde(default)]
    #[schemars(range(min = 1, max = 3600))]
    pub travel_timeout: Option<u32>,
}

/// How one attribute deviates from the convention: another item name or topic, a fixed value,
/// or a transform (see the transforms table of the contract).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ItemMapping {
    /// The item name under the convention, replacing the attribute's `snake_case` name.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub item: Option<String>,
    /// The full status topic, replacing `<adapter>/status/<device>/<item>`.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub status: Option<String>,
    /// The full `set` topic, replacing `<adapter>/set/<device>/<item>`.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub set: Option<String>,
    /// A fixed value instead of a topic; the attribute is never read from or written to the
    /// broker.
    #[serde(default)]
    pub value: Option<Json>,
    /// The payload range `[min, max]`, mapped linearly onto the attribute's range.
    #[serde(default)]
    pub scale: Option<[f64; 2]>,
    /// Negate a boolean, or reverse the direction of `scale`.
    #[serde(default)]
    pub invert: bool,
    /// Payload text to attribute value, for example `{ "ON" = true, "OFF" = false }`; matched
    /// case-insensitively, the key is published for a `set`.
    #[serde(default)]
    pub map: Option<BTreeMap<String, Json>>,
    /// A JSON pointer into the payload (`/state/on`), instead of the `val` unwrapping.
    #[serde(default)]
    pub path: Option<String>,
    /// Attribute value = payload × factor (`100` turns degrees into hundredths).
    #[serde(default)]
    pub factor: Option<f64>,
}

impl ItemMapping {
    fn transform(&self) -> Transform {
        Transform {
            path: self.path.clone(),
            map: self
                .map
                .iter()
                .flat_map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())))
                .collect(),
            factor: self.factor,
            scale: self.scale.map(|[min, max]| Scale { min, max }),
            invert: self.invert,
        }
    }

    fn has_transform(&self) -> bool {
        self.scale.is_some()
            || self.invert
            || self.map.is_some()
            || self.path.is_some()
            || self.factor.is_some()
    }
}

/// A device as the configuration defines it for this adapter: its key, label and parts, and
/// its mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceDefinition {
    /// The device key, the id of its `[devices.<id>]` table.
    pub key: DeviceKey,
    /// The label controllers show.
    pub name: String,
    /// The parts; one for a single device.
    pub parts: Vec<PartDefinition>,
    /// How a device with several parts is shown to controllers. The mapping is the same in
    /// either layout: it maps the source device, part by part.
    pub layout: Layout,
    /// The mapping. Shared: the configuration keeps it for the next reload, the supervisor for
    /// the next start of the adapter, and all of them hold this one allocation.
    pub mapping: Arc<Mapping>,
}

/// One part of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartDefinition {
    /// The kind.
    pub kind: DeviceKind,
    /// The label of the part, for composed devices.
    pub label: Option<String>,
    /// The name of the part as a device of its own, in the split layout.
    pub name: Option<String>,
}

/// A problem in a mapping: the key path below `mapping` it concerns (empty for the mapping as a
/// whole) and what is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingError {
    /// The keys below `mapping`, for example `["items", "level", "scale"]`.
    pub path: Vec<String>,
    /// What is wrong.
    pub message: String,
}

impl MappingError {
    fn new(path: &[&str], message: impl Into<String>) -> Self {
        Self {
            path: path.iter().map(|key| (*key).to_owned()).collect(),
            message: message.into(),
        }
    }
}

impl fmt::Display for MappingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            write!(f, "`mapping`: {}", self.message)
        } else {
            write!(f, "`mapping.{}`: {}", self.path.join("."), self.message)
        }
    }
}

/// One attribute of one part, resolved to its topics and transform.
///
/// The topics are shared strings: the adapter routes a status topic under the very string the
/// item holds, so that a topic is on the heap once however many places name it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedItem {
    /// The part.
    pub part: PartIndex,
    /// The attribute.
    pub attribute: &'static MappableAttribute,
    /// The topic the value is read from; `None` for a fixed value and for an item that only
    /// carries commands.
    pub status_topic: Option<Arc<str>>,
    /// The topic a `set` is published to; `None` for a fixed value.
    pub set_topic: Option<Arc<str>>,
    /// The fixed value, when the item has one.
    pub constant: Option<Value>,
    /// The transform the mapping names; `None` for an item that names none, which is most of
    /// them, so that such an item carries a pointer instead of an empty transform.
    transform: Option<Box<Transform>>,
    /// Whether the bridge requires the attribute when the device is added.
    pub required: bool,
}

/// The transform of an item whose mapping names none.
static IDENTITY: Transform = Transform {
    path: None,
    map: Vec::new(),
    factor: None,
    scale: None,
    invert: false,
};

impl ResolvedItem {
    /// The transform between payload and attribute value; the identity when the mapping names
    /// none.
    #[must_use]
    pub fn transform(&self) -> &Transform {
        self.transform.as_deref().unwrap_or(&IDENTITY)
    }
}

/// A transform as an item keeps it: nothing for the identity.
fn boxed(transform: Transform) -> Option<Box<Transform>> {
    (transform != IDENTITY).then(|| Box::new(transform))
}

/// A device with its mapping resolved: everything the adapter needs to subscribe, translate
/// and publish.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedDevice {
    /// The specification the device is added with. Shared with the bridge, which keeps it for
    /// as long as the device is added.
    pub spec: Arc<DeviceSpec>,
    /// The source, `<adapter>/<device>`.
    pub source: String,
    /// The `<adapter>/connected` topic of the source adapter. Not read when
    /// `source_availability` replaces it.
    pub connected_topic: Arc<str>,
    /// The availability topic of the source adapter, when the mapping names one; it replaces
    /// the `connected` check.
    pub source_availability: Option<Availability>,
    /// The availability topic of the device itself, when the mapping names one.
    pub availability: Option<Availability>,
    /// The topic of the device's own online flag, when configured.
    pub online_topic: Option<Arc<str>>,
    /// The topic a controller's rename is published to, when configured.
    pub rename_topic: Option<String>,
    /// The message that asks the source for the device's state, when configured.
    pub query: Option<Query>,
    /// The attributes, in a vector that is exactly as long as it needs to be.
    pub items: Vec<ResolvedItem>,
    /// The events tables of the `generic-switch` parts, in the order of the parts.
    pub switches: Vec<Switch>,
    /// Whether the device's commands wait for its confirmation, when the mapping says so; the
    /// adapter's `confirm_commands` otherwise.
    pub confirm_commands: Option<bool>,
}

impl ResolvedDevice {
    /// The device key.
    #[must_use]
    pub fn key(&self) -> &DeviceKey {
        &self.spec.key
    }

    /// The item of a part's attribute, by the attribute's name.
    #[must_use]
    pub fn item(&self, part: PartIndex, name: &str) -> Option<&ResolvedItem> {
        self.items
            .iter()
            .find(|item| item.part == part && item.attribute.name == name)
    }
}

/// Resolves a device definition against the convention.
///
/// # Errors
///
/// Every problem found, each with its key path, so that the configuration report can show them
/// all with their locations.
pub fn resolve(definition: &DeviceDefinition) -> Result<ResolvedDevice, Vec<MappingError>> {
    let mapping = &definition.mapping;
    let mut errors = Vec::new();

    let (source_adapter, source_device) = match split_source(&mapping.source) {
        Ok(parts) => parts,
        Err(message) => {
            errors.push(MappingError::new(&["source"], message));
            ("", "")
        }
    };
    let status_prefix = format!("{source_adapter}/status/{source_device}");
    let set_prefix = format!("{source_adapter}/set/{source_device}");

    if definition.parts.is_empty() {
        errors.push(MappingError::new(&[], "the device has no part"));
    }
    let composed = definition.parts.len() > 1;
    if composed {
        if !mapping.parts.is_empty() && mapping.parts.len() != definition.parts.len() {
            errors.push(MappingError::new(
                &["parts"],
                format!(
                    "the device has {} parts, the mapping {}; list one entry per part or none",
                    definition.parts.len(),
                    mapping.parts.len()
                ),
            ));
        }
        for name in mapping.items.keys().filter(|name| *name != NAME_ITEM) {
            errors.push(MappingError::new(
                &["items", name],
                "a composed device maps the attributes of its parts in `parts`; only `name` \
                 belongs here",
            ));
        }
    } else if !mapping.parts.is_empty() {
        errors.push(MappingError::new(
            &["parts"],
            "`parts` is for composed devices; map a single device's attributes in `items`",
        ));
    }

    if let Some(online) = &mapping.online
        && let Err(reason) = check_topic_level(online)
    {
        errors.push(MappingError::new(
            &["online"],
            format!("the item name {reason}"),
        ));
    }

    let mut availability = |key: &'static str, mapping: Option<&AvailabilityMapping>| {
        let resolved = mapping?.resolve();
        if let Err(reason) = check_topic(&resolved.topic) {
            errors.push(MappingError::new(
                &[key, "topic"],
                format!("the topic {reason}"),
            ));
        }
        for (part, message) in resolved.problems() {
            errors.push(MappingError::new(&[key, part], message));
        }
        Some(resolved)
    };
    let source_availability =
        availability("source_availability", mapping.source_availability.as_ref());
    let device_availability = availability("availability", mapping.availability.as_ref());

    let query = mapping.query.as_ref().map(|query| {
        if let Err(reason) = check_topic(&query.topic) {
            errors.push(MappingError::new(
                &["query", "topic"],
                format!("the topic {reason}"),
            ));
        }
        Query {
            topic: query.topic.clone(),
            payload: query.payload.clone(),
        }
    });

    if composed && mapping.events.is_some() {
        errors.push(MappingError::new(
            &["events"],
            "a composed device names the events table of each switch part in `parts`",
        ));
    }

    if composed && mapping.travel_timeout.is_some() {
        errors.push(MappingError::new(
            &["travel_timeout"],
            "a composed device names the travel timeout of each covering part in `parts`",
        ));
    }

    let mut items = Vec::new();
    let mut travel_timeouts: Vec<Option<Duration>> = Vec::with_capacity(definition.parts.len());
    let mut part_features: Vec<Vec<PartFeature>> = Vec::with_capacity(definition.parts.len());
    let mut switches = Vec::new();
    let mut rename_topic = None;
    let empty = BTreeMap::new();
    for (index, part) in definition.parts.iter().enumerate() {
        let part_index = PartIndex::try_from(index).unwrap_or(PartIndex::MAX);
        let (overrides, events, item_prefix, path_prefix): (
            &BTreeMap<String, ItemMapping>,
            Option<&EventsMapping>,
            String,
            Vec<String>,
        ) = if composed {
            let part_mapping = mapping.parts.get(index);
            let prefix = part_mapping
                .and_then(|part| part.prefix.clone())
                .unwrap_or_else(|| index.to_string());
            if let Err(reason) = check_topic_level(&prefix) {
                errors.push(MappingError::new(
                    &["parts", &index.to_string(), "prefix"],
                    format!("the prefix {reason}"),
                ));
            }
            (
                part_mapping.map_or(&empty, |part| &part.items),
                part_mapping.and_then(|part| part.events.as_ref()),
                format!("{prefix}/"),
                vec![String::from("parts"), index.to_string()],
            )
        } else {
            (
                &mapping.items,
                mapping.events.as_ref(),
                String::new(),
                Vec::new(),
            )
        };
        let events_path = |keys: &[&str]| -> Vec<String> {
            let mut path = path_prefix.clone();
            path.push(String::from("events"));
            path.extend(keys.iter().map(|key| (*key).to_owned()));
            path
        };
        match (part.kind == DeviceKind::GenericSwitch, events) {
            (true, Some(events)) => {
                let topic = format!("{status_prefix}/{item_prefix}");
                switches.push(resolve_events(
                    events,
                    part_index,
                    &topic,
                    &events_path,
                    &mut errors,
                ));
            }
            (true, None) => errors.push(MappingError {
                path: events_path(&[]),
                message: format!(
                    "part {index} is a generic switch: its presses are events, so it needs an \
                     `events` table with the action values of its button, for example \
                     `events = {{ map = {{ single = \"press\" }} }}`"
                ),
            }),
            (false, Some(_)) => errors.push(MappingError {
                path: events_path(&[]),
                message: format!(
                    "part {index} is of kind `{}`, which reports values; only a \
                     `generic-switch` has `events`",
                    part.kind.name()
                ),
            }),
            (false, None) => {}
        }
        let travel_timeout = if composed {
            mapping
                .parts
                .get(index)
                .and_then(|part| part.travel_timeout)
        } else {
            mapping.travel_timeout
        };
        travel_timeouts.push(resolve_travel_timeout(
            travel_timeout,
            part,
            index,
            &path_prefix,
            overrides,
            &mut errors,
        ));
        let path_prefix = {
            let mut path = path_prefix;
            path.push(String::from("items"));
            path
        };
        let path = |name: &str, key: Option<&str>| -> Vec<String> {
            let mut path = path_prefix.clone();
            path.push(name.to_owned());
            path.extend(key.map(str::to_owned));
            path
        };

        let mut known: Vec<&str> = attributes::of_kind(part.kind).map(|a| a.name).collect();
        if !composed {
            known.push(NAME_ITEM);
        }
        for name in overrides.keys() {
            if !known.contains(&name.as_str()) {
                errors.push(MappingError {
                    path: path(name, None),
                    message: format!(
                        "`{name}` is not an attribute of kind `{}`; known: `{}`",
                        part.kind.name(),
                        known.join("`, `")
                    ),
                });
            }
        }
        // What the mapping names for the part is what the part can do, and with that what the
        // bridge requires of it.
        let mut features = features_of(part.kind, overrides);
        // A button's features follow from its events table.
        if let Some(switch) = switches.last().filter(|switch| switch.part == part_index) {
            features.extend(switch.features());
        }
        if part.kind == DeviceKind::Thermostat {
            for (keys, message) in thermostat_problems(overrides, &features) {
                let mut path = path_prefix.clone();
                path.extend(keys.iter().map(|key| (*key).to_owned()));
                errors.push(MappingError { path, message });
            }
        }
        let required = part.kind.required_attributes_with(&features);
        part_features.push(features);
        for attribute in attributes::of_kind(part.kind) {
            // An item that belongs to a feature exists only where the feature is on; one
            // that is named without it is reported above.
            if attribute
                .needs
                .is_some_and(|feature| !part_features[index].contains(&feature))
            {
                continue;
            }
            let item = overrides.get(attribute.name);
            let item_path = |key: Option<&str>| path(attribute.name, key);
            let is_required = attribute
                .attribute
                .is_some_and(|bridge_attribute| required.contains(&bridge_attribute));
            // An item that only carries commands has nothing to read.
            let reads = !attribute.is_command();
            let Some(item) = item else {
                if attribute.by_default {
                    items.push(ResolvedItem {
                        part: part_index,
                        attribute,
                        status_topic: reads.then(|| {
                            Arc::from(format!("{status_prefix}/{item_prefix}{}", attribute.item))
                        }),
                        set_topic: Some(Arc::from(format!(
                            "{set_prefix}/{item_prefix}{}",
                            attribute.item
                        ))),
                        constant: None,
                        transform: None,
                        required: is_required,
                    });
                } else if is_required {
                    errors.push(MappingError {
                        path: path_prefix.clone(),
                        message: format!(
                            "the required attribute `{}` of part {index} (`{}`) has no default \
                             item; map it with `{} = {{ status = \"<topic>\" }}` or give it a \
                             fixed `{} = {{ value = ... }}`",
                            attribute.name,
                            part.kind.name(),
                            attribute.name,
                            attribute.name
                        ),
                    });
                }
                continue;
            };
            if let Some(name) = &item.item
                && let Err(reason) = check_topic_level(name)
            {
                errors.push(MappingError {
                    path: item_path(Some("item")),
                    message: format!("the item name {reason}"),
                });
            }
            if !reads {
                for (key, present) in [
                    ("status", item.status.is_some()),
                    ("value", item.value.is_some()),
                ] {
                    if present {
                        errors.push(MappingError {
                            path: item_path(Some(key)),
                            message: format!(
                                "`{}` carries what the device is told to do ({}); it has no \
                                 value to read and takes only `item` or `set`, `path` and `map`",
                                attribute.name, attribute.value_type
                            ),
                        });
                    }
                }
                if item.value.is_some() {
                    continue;
                }
            }
            for (key, topic) in [("status", &item.status), ("set", &item.set)] {
                if let Some(topic) = topic
                    && let Err(reason) = check_topic(topic)
                {
                    errors.push(MappingError {
                        path: item_path(Some(key)),
                        message: format!("the topic {reason}"),
                    });
                }
            }
            if let Some(value) = &item.value {
                if item.item.is_some() || item.status.is_some() || item.set.is_some() {
                    errors.push(MappingError {
                        path: item_path(Some("value")),
                        message: String::from("a fixed value excludes `item`, `status` and `set`"),
                    });
                }
                if item.has_transform() {
                    errors.push(MappingError {
                        path: item_path(Some("value")),
                        message: String::from("a fixed value takes no transform"),
                    });
                }
                match attribute.value_type.constant(value) {
                    Ok(constant) => items.push(ResolvedItem {
                        part: part_index,
                        attribute,
                        status_topic: None,
                        set_topic: None,
                        constant: Some(constant),
                        transform: None,
                        required: is_required,
                    }),
                    Err(reason) => errors.push(MappingError {
                        path: item_path(Some("value")),
                        message: format!("the value {reason}"),
                    }),
                }
                continue;
            }
            let transform = item.transform();
            if let Err(message) = transform.validate(attribute.value_type) {
                let key = ["scale", "invert", "map", "path", "factor"]
                    .into_iter()
                    .find(|key| message.contains(&format!("`{key}`")));
                errors.push(MappingError {
                    path: item_path(key),
                    message,
                });
            }
            let item_name = item.item.as_deref().unwrap_or(attribute.item);
            items.push(ResolvedItem {
                part: part_index,
                attribute,
                status_topic: reads.then(|| match &item.status {
                    Some(topic) => Arc::from(topic.as_str()),
                    None => Arc::from(format!("{status_prefix}/{item_prefix}{item_name}")),
                }),
                set_topic: Some(match &item.set {
                    Some(topic) => Arc::from(topic.as_str()),
                    None => Arc::from(format!("{set_prefix}/{item_prefix}{item_name}")),
                }),
                constant: None,
                transform: boxed(transform),
                required: is_required,
            });
        }
    }

    if let Some(name) = mapping.items.get(NAME_ITEM) {
        let path = |key: &str| {
            vec![
                String::from("items"),
                String::from(NAME_ITEM),
                key.to_owned(),
            ]
        };
        if name.status.is_some() || name.value.is_some() || name.has_transform() {
            errors.push(MappingError {
                path: path("set"),
                message: String::from(
                    "`name` is the device label a controller sets; it takes only `item` or `set`",
                ),
            });
        }
        if let Some(topic) = &name.set
            && let Err(reason) = check_topic(topic)
        {
            errors.push(MappingError {
                path: path("set"),
                message: format!("the topic {reason}"),
            });
        }
        let item_name = name.item.as_deref().unwrap_or(NAME_ITEM);
        rename_topic = Some(
            name.set
                .clone()
                .unwrap_or_else(|| format!("{set_prefix}/{item_name}")),
        );
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    // The items live as long as the device: give back what growing the vector reserved.
    items.shrink_to_fit();
    switches.shrink_to_fit();
    let spec = DeviceSpec {
        layout: definition.layout,
        key: definition.key.clone(),
        name: definition.name.clone(),
        parts: definition
            .parts
            .iter()
            .zip(part_features)
            .zip(travel_timeouts)
            .map(|((part, features), travel_timeout)| {
                let mut spec = PartSpec::new(part.kind);
                spec.features = features;
                spec.travel_timeout = travel_timeout;
                spec.name.clone_from(&part.name);
                match &part.label {
                    Some(label) => spec.with_label(label.clone()),
                    None => spec,
                }
            })
            .collect(),
    };
    Ok(ResolvedDevice {
        spec: Arc::new(spec),
        source: mapping.source.clone(),
        connected_topic: Arc::from(format!("{source_adapter}/connected")),
        source_availability,
        availability: device_availability,
        online_topic: mapping
            .online
            .as_ref()
            .map(|online| Arc::from(format!("{status_prefix}/{online}"))),
        rename_topic,
        query,
        items,
        switches,
        confirm_commands: mapping.confirm_commands,
    })
}

/// The longest `travel_timeout` a mapping may name, in seconds.
const MAX_TRAVEL_TIMEOUT: u32 = 3600;

/// The travel timeout of a part: what the mapping names, checked. Only a window covering whose
/// movement the bridge derives (no `moving` item) has one.
fn resolve_travel_timeout(
    seconds: Option<u32>,
    part: &PartDefinition,
    index: usize,
    path_prefix: &[String],
    overrides: &BTreeMap<String, ItemMapping>,
    errors: &mut Vec<MappingError>,
) -> Option<Duration> {
    let seconds = seconds?;
    let mut path = path_prefix.to_vec();
    path.push(String::from("travel_timeout"));
    let message = if part.kind != DeviceKind::WindowCovering {
        Some(format!(
            "part {index} is of kind `{}`; only a `window-covering` has a `travel_timeout`",
            part.kind.name()
        ))
    } else if overrides.contains_key("moving") {
        Some(String::from(
            "the covering maps `moving`, so the source says when it stops; a `travel_timeout`              would never apply",
        ))
    } else if !(1..=MAX_TRAVEL_TIMEOUT).contains(&seconds) {
        Some(format!(
            "the travel timeout is {seconds} s; it must be from 1 to {MAX_TRAVEL_TIMEOUT} seconds"
        ))
    } else {
        None
    };
    if let Some(message) = message {
        errors.push(MappingError { path, message });
        return None;
    }
    Some(Duration::from_secs(u64::from(seconds)))
}

/// What a part of this kind can do, from the items its mapping lists: the feature of every
/// item that is there, and for a thermostat the system modes a controller may set.
fn features_of(kind: DeviceKind, overrides: &BTreeMap<String, ItemMapping>) -> Vec<PartFeature> {
    let mut features: Vec<PartFeature> = attributes::of_kind(kind)
        .filter(|attribute| attribute.by_default || overrides.contains_key(attribute.name))
        .filter_map(|attribute| attribute.feature)
        .collect();
    if kind == DeviceKind::Thermostat {
        let heating = features.contains(&PartFeature::Heating);
        let cooling = features.contains(&PartFeature::Cooling);
        let settable = |word: &str| match mode_words(overrides.get(attributes::SYSTEM_MODE)) {
            ModeWords::Fixed(_) => false,
            ModeWords::Every => true,
            ModeWords::Listed(words) => words.contains(&word),
        };
        for (word, feature, fits) in [
            (attributes::MODE_OFF, PartFeature::SystemModeOff, true),
            (attributes::MODE_HEAT, PartFeature::SystemModeHeat, heating),
            (attributes::MODE_COOL, PartFeature::SystemModeCool, cooling),
        ] {
            if fits && settable(word) {
                features.push(feature);
            }
        }
    }
    features
}

/// The system modes the `system-mode` item of a thermostat can carry.
enum ModeWords {
    /// The item has a fixed value: the thermostat is always in this mode, when the value is
    /// a mode at all, and a controller cannot set one.
    Fixed(Option<&'static str>),
    /// No `map`: the source uses the bridge's own words, all of them.
    Every,
    /// The modes the `map` lists.
    Listed(Vec<&'static str>),
}

fn mode_words(item: Option<&ItemMapping>) -> ModeWords {
    let Some(mode) = attributes::by_name(attributes::SYSTEM_MODE) else {
        return ModeWords::Every;
    };
    let word = |json: &Json| mode.value_type.word_in(json);
    match item {
        Some(ItemMapping {
            value: Some(value), ..
        }) => ModeWords::Fixed(word(value)),
        // An empty `map` is no map: the words are read as they are.
        Some(ItemMapping { map: Some(map), .. }) if !map.is_empty() => {
            ModeWords::Listed(map.values().filter_map(word).collect())
        }
        _ => ModeWords::Every,
    }
}

/// What is wrong with the items of a thermostat as a whole, each with the keys below `items`
/// it concerns: a thermostat that neither heats nor cools, a limit or a dead band without its
/// setpoints, and a system mode the setpoints do not allow. That a setpoint lacks a limit is
/// reported with the other required attributes.
fn thermostat_problems(
    overrides: &BTreeMap<String, ItemMapping>,
    features: &[PartFeature],
) -> Vec<(Vec<&'static str>, String)> {
    let has = |feature: PartFeature| features.contains(&feature);
    let heating = has(PartFeature::Heating);
    let cooling = has(PartFeature::Cooling);
    let auto = has(PartFeature::AutoMode);
    let mut problems = Vec::new();
    if !heating && !cooling {
        problems.push((
            Vec::new(),
            String::from(
                "a thermostat heats, cools or both: list `heating-setpoint`, `cooling-setpoint` \
                 or both, each with its limits (`heating-setpoint-min`, `heating-setpoint-max`)",
            ),
        ));
    }
    for attribute in attributes::of_kind(DeviceKind::Thermostat) {
        if let Some(feature) = attribute.needs
            && !has(feature)
            && overrides.contains_key(attribute.name)
        {
            let owner = attributes::of_kind(DeviceKind::Thermostat)
                .find(|other| other.feature == Some(feature))
                .map_or("its setpoint", |other| other.name);
            problems.push((
                vec![attribute.name],
                format!(
                    "`{}` is a limit of `{owner}`, which the mapping does not list",
                    attribute.name
                ),
            ));
        }
    }
    if auto && !(heating && cooling) {
        problems.push((
            vec![attributes::DEAD_BAND],
            String::from(
                "`dead-band` is the least distance between the two setpoints of a thermostat \
                 that heats and cools on its own (the mode `auto`); it needs \
                 `heating-setpoint` and `cooling-setpoint`",
            ),
        ));
    }
    let words = mode_words(overrides.get(attributes::SYSTEM_MODE));
    let (key, named): (&'static str, Vec<&'static str>) = match &words {
        ModeWords::Every => return problems,
        ModeWords::Fixed(word) => ("value", word.iter().copied().collect()),
        ModeWords::Listed(listed) => ("map", listed.clone()),
    };
    for (word, fits, needs) in [
        (attributes::MODE_HEAT, heating, "`heating-setpoint`"),
        (attributes::MODE_COOL, cooling, "`cooling-setpoint`"),
        (
            attributes::MODE_AUTO,
            auto,
            "`dead-band`, the least distance the thermostat keeps between its two setpoints",
        ),
    ] {
        if named.contains(&word) && !fits {
            problems.push((
                vec![attributes::SYSTEM_MODE, key],
                format!("the mode `{word}` needs {needs}"),
            ));
        }
    }
    if auto && heating && cooling && !named.contains(&attributes::MODE_AUTO) {
        problems.push((
            vec![attributes::DEAD_BAND],
            String::from(
                "`dead-band` belongs to the mode `auto`, which `system-mode` does not list",
            ),
        ));
    }
    problems
}

/// Resolves the events table of a switch part. `convention` is the convention's status topic
/// of the part up to the item name; every problem goes to `errors` with its key path.
fn resolve_events(
    events: &EventsMapping,
    part: PartIndex,
    convention: &str,
    path: &dyn Fn(&[&str]) -> Vec<String>,
    errors: &mut Vec<MappingError>,
) -> Switch {
    let mut error = |keys: &[&str], message: String| {
        errors.push(MappingError {
            path: path(keys),
            message,
        });
    };
    if let Some(item) = &events.item {
        if let Err(reason) = check_topic_level(item) {
            error(&["item"], format!("the item name {reason}"));
        }
        if events.status.is_some() {
            error(
                &["status"],
                String::from("a full topic excludes `item`; name one of them"),
            );
        }
    }
    if let Some(topic) = &events.status
        && let Err(reason) = check_topic(topic)
    {
        error(&["status"], format!("the topic {reason}"));
    }
    let mut table = Vec::with_capacity(events.map.len());
    for (action, name) in &events.map {
        match SwitchEvent::parse(name) {
            Ok(event) => table.push((action.clone(), event)),
            Err(reason) => error(&["map", action], format!("`{name}` {reason}")),
        }
    }
    let unreadable = table.len() != events.map.len();
    let switch = Switch {
        part,
        topic: match &events.status {
            Some(topic) => Arc::from(topic.as_str()),
            None => Arc::from(format!(
                "{convention}{}",
                events.item.as_deref().unwrap_or(ACTION_ITEM)
            )),
        },
        path: events.path.clone(),
        table,
    };
    for problem in switch.problems() {
        // An entry with an unreadable event is reported already; what follows from its
        // absence (an empty table, a release without its long press) would only mislead.
        if unreadable && problem.whole_table {
            continue;
        }
        match &problem.entry {
            Some(entry) => error(&[problem.key, entry], problem.message),
            None => error(&[problem.key], problem.message),
        }
    }
    switch
}

/// The item name of a switch part's action value under the convention.
const ACTION_ITEM: &str = "action";

/// Splits `<adapter>/<device>` into its two levels.
fn split_source(source: &str) -> Result<(&str, &str), String> {
    let Some((adapter, device)) = source.split_once('/') else {
        return Err(String::from(
            "must name the source adapter and the device as `<adapter>/<device>`",
        ));
    };
    for (what, level) in [("adapter", adapter), ("device", device)] {
        check_topic_level(level).map_err(|reason| format!("the {what} level {reason}"))?;
    }
    Ok((adapter, device))
}

/// Checks a full topic for publishing and subscribing: no wildcards, no empty levels.
fn check_topic(topic: &str) -> Result<(), &'static str> {
    if topic.is_empty() {
        return Err("must not be empty");
    }
    if topic.contains(['+', '#']) {
        return Err("must not contain the wildcards `+` or `#`");
    }
    if topic.contains('\0') {
        return Err("must not contain a NUL character");
    }
    if topic.split('/').any(str::is_empty) {
        return Err("must not have empty levels");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use matter_rs_bridge::{DeviceKey, DeviceKind, Layout, PartFeature};
    use matter_rs_engine::Value;

    use std::sync::Arc;

    use super::{DeviceDefinition, Mapping, MappingError, PartDefinition, resolve};
    use crate::events::SwitchEvent;
    use crate::transform::Transform;

    fn parsed(mapping: &str) -> Arc<Mapping> {
        Arc::new(toml::from_str(mapping).expect("the mapping parses"))
    }

    fn definition(kind: DeviceKind, mapping: &str) -> DeviceDefinition {
        DeviceDefinition {
            layout: Layout::Composed,
            key: DeviceKey::new("lamp").unwrap(),
            name: String::from("Lamp"),
            parts: vec![PartDefinition {
                kind,
                label: None,
                name: None,
            }],
            mapping: parsed(mapping),
        }
    }

    fn messages(errors: &[MappingError]) -> Vec<String> {
        errors.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn convention_gives_three_line_devices() {
        let resolved = resolve(&definition(
            DeviceKind::DimmableLight,
            "source = \"hue/lamp\"",
        ))
        .expect("resolves");
        assert_eq!(&*resolved.connected_topic, "hue/connected");
        assert_eq!(resolved.online_topic, None);
        assert_eq!(resolved.rename_topic, None);
        let on_off = resolved.item(0, "on-off").unwrap();
        assert_eq!(
            on_off.status_topic.as_deref(),
            Some("hue/status/lamp/on_off")
        );
        assert_eq!(on_off.set_topic.as_deref(), Some("hue/set/lamp/on_off"));
        assert!(on_off.required);
        let level = resolved.item(0, "level").unwrap();
        assert_eq!(level.status_topic.as_deref(), Some("hue/status/lamp/level"));
        assert_eq!(resolved.items.len(), 2);
        assert_eq!(resolved.spec.parts.len(), 1);
    }

    #[test]
    fn overrides_change_items_topics_and_transforms() {
        let mapping = "
source = \"tasmota/plug\"
online = \"online\"
[items.on-off]
item = \"power\"
map = { \"ON\" = true, \"OFF\" = false }
[items.level]
status = \"zigbee/lamp/brightness\"
scale = [0, 100]
[items.name]
";
        let resolved = resolve(&definition(DeviceKind::DimmableLight, mapping)).expect("resolves");
        assert_eq!(
            resolved.online_topic.as_deref(),
            Some("tasmota/status/plug/online")
        );
        assert_eq!(
            resolved.rename_topic.as_deref(),
            Some("tasmota/set/plug/name")
        );
        let on_off = resolved.item(0, "on-off").unwrap();
        assert_eq!(
            on_off.status_topic.as_deref(),
            Some("tasmota/status/plug/power")
        );
        assert_eq!(on_off.set_topic.as_deref(), Some("tasmota/set/plug/power"));
        assert_eq!(on_off.transform().map.len(), 2);
        let level = resolved.item(0, "level").unwrap();
        assert_eq!(
            level.status_topic.as_deref(),
            Some("zigbee/lamp/brightness")
        );
        assert_eq!(level.set_topic.as_deref(), Some("tasmota/set/plug/level"));
        assert!(level.transform().scale.is_some());
    }

    /// What an item keeps is as small as its mapping: no room for attributes the device does
    /// not have, and no transform where the mapping names none.
    #[test]
    fn items_hold_only_what_their_mapping_names() {
        let resolved = resolve(&definition(
            DeviceKind::DimmableLight,
            "source = \"hue/lamp\"",
        ))
        .expect("resolves");
        assert_eq!(resolved.items.capacity(), resolved.items.len());
        for item in &resolved.items {
            assert!(item.transform.is_none());
            assert_eq!(item.transform(), &Transform::default());
        }

        let mapping = "
source = \"tasmota/plug\"
[items.on-off]
map = { \"ON\" = true, \"OFF\" = false }
[items.level]
item = \"dimmer\"
";
        let resolved = resolve(&definition(DeviceKind::DimmableLight, mapping)).expect("resolves");
        assert_eq!(resolved.items.capacity(), resolved.items.len());
        let on_off = resolved.item(0, "on-off").unwrap();
        assert!(on_off.transform.is_some());
        assert_eq!(on_off.transform().map.len(), 2);
        // An override without a transform is still the identity, kept as nothing.
        let level = resolved.item(0, "level").unwrap();
        assert!(level.transform.is_none());
        assert_eq!(level.transform(), &Transform::default());
        assert_eq!(
            level.status_topic.as_deref(),
            Some("tasmota/status/plug/dimmer")
        );
    }

    #[test]
    fn fixed_values_replace_topics() {
        let mapping = "
source = \"hue/lamp\"
[items.color-temperature-min]
value = 153
[items.color-temperature-max]
value = 500
";
        let resolved =
            resolve(&definition(DeviceKind::ColorTemperatureLight, mapping)).expect("resolves");
        let min = resolved.item(0, "color-temperature-min").unwrap();
        assert_eq!(min.constant, Some(Value::U16(153)));
        assert_eq!(min.status_topic, None);
        assert!(min.required);
        assert_eq!(resolved.items.len(), 5);
    }

    #[test]
    fn a_covering_without_items_only_takes_commands() {
        let resolved = resolve(&definition(
            DeviceKind::WindowCovering,
            "source = \"hm/blind\"",
        ))
        .expect("resolves");
        assert_eq!(resolved.items.len(), 1);
        let command = resolved.item(0, "command").unwrap();
        // Nothing to read, only to tell.
        assert_eq!(command.status_topic, None);
        assert_eq!(command.set_topic.as_deref(), Some("hm/set/blind/command"));
        assert_eq!(command.constant, None);
        assert!(!command.required);
        assert_eq!(command.transform(), &Transform::default());
        assert!(resolved.spec.parts[0].features.is_empty());
        assert_eq!(resolved.spec.parts[0].kind, DeviceKind::WindowCovering);
    }

    #[test]
    fn what_a_covering_maps_is_what_it_can_do() {
        let resolved = resolve(&definition(
            DeviceKind::WindowCovering,
            r#"
            source = "hm/blind"
            [items]
            position = { scale = [0, 100], invert = true }
            "#,
        ))
        .expect("resolves");
        assert_eq!(
            resolved.spec.parts[0].features,
            vec![PartFeature::LiftPosition]
        );
        let position = resolved.item(0, "position").unwrap();
        assert_eq!(
            position.status_topic.as_deref(),
            Some("hm/status/blind/position")
        );
        assert_eq!(position.set_topic.as_deref(), Some("hm/set/blind/position"));
        assert!(!position.required);
        let ty = position.attribute.value_type;
        // The source counts 100 as open; Matter counts 0 as open, in hundredths.
        assert_eq!(
            position
                .transform()
                .inbound(ty, Some(serde_json::json!(100))),
            Ok(Value::U16(0))
        );
        assert_eq!(
            position
                .transform()
                .inbound(ty, Some(serde_json::json!(25))),
            Ok(Value::U16(7500))
        );
        assert_eq!(
            position.transform().outbound(ty, &Value::U16(10000)),
            Some(serde_json::json!(0))
        );
        assert!(resolved.item(0, "tilt").is_none());
        assert!(resolved.item(0, "moving").is_none());

        // An empty table takes the convention's topics and the Matter values as they are.
        let all = resolve(&definition(
            DeviceKind::WindowCovering,
            r#"
            source = "hm/blind"
            [items]
            position = {}
            tilt = {}
            moving = { map = { UP = "opening", DOWN = "closing", STOP = "stopped" } }
            command = { item = "move", map = { up = "open", down = "close", halt = "stop" } }
            "#,
        ))
        .expect("resolves");
        assert_eq!(
            all.spec.parts[0].features,
            vec![
                PartFeature::MovementReports,
                PartFeature::LiftPosition,
                PartFeature::TiltPosition
            ]
        );
        assert_eq!(
            all.item(0, "tilt").unwrap().status_topic.as_deref(),
            Some("hm/status/blind/tilt")
        );
        let moving = all.item(0, "moving").unwrap();
        assert_eq!(
            moving
                .transform()
                .inbound(moving.attribute.value_type, Some(serde_json::json!("down"))),
            Ok(Value::U8(0b1010))
        );
        let command = all.item(0, "command").unwrap();
        assert_eq!(command.status_topic, None);
        assert_eq!(command.set_topic.as_deref(), Some("hm/set/blind/move"));
        assert_eq!(
            command
                .transform()
                .outbound(command.attribute.value_type, &Value::U8(2)),
            Some(serde_json::json!("halt"))
        );
    }

    #[test]
    fn a_covering_command_has_no_value_to_read() {
        for (item, key) in [
            (r#"{ status = "hm/blind/state" }"#, "status"),
            (r#"{ value = "open" }"#, "value"),
        ] {
            let errors = resolve(&definition(
                DeviceKind::WindowCovering,
                &format!("source = \"hm/blind\"\n[items]\ncommand = {item}"),
            ))
            .unwrap_err();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].path, ["items", "command", key]);
            assert!(
                errors[0].message.contains("`open`, `close` or `stop`"),
                "{}",
                errors[0].message
            );
        }
        // Words the item does not have, and arithmetic on words.
        for (item, key, text) in [
            (r#"{ map = { UP = "up" } }"#, "map", "`UP`"),
            ("{ scale = [0, 100] }", "scale", "numeric"),
            ("{ invert = true }", "invert", "boolean"),
        ] {
            let errors = resolve(&definition(
                DeviceKind::WindowCovering,
                &format!("source = \"hm/blind\"\n[items]\ncommand = {item}"),
            ))
            .unwrap_err();
            assert_eq!(errors[0].path, ["items", "command", key], "{errors:?}");
            assert!(errors[0].message.contains(text), "{}", errors[0].message);
        }
        // The items of a covering belong to a covering only.
        let errors = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"hm/lamp\"\n[items]\nposition = {}",
        ))
        .unwrap_err();
        assert!(messages(&errors)[0].contains("`position` is not an attribute of kind"));
        let errors = resolve(&definition(
            DeviceKind::WindowCovering,
            "source = \"hm/blind\"\n[items]\nposition = { invert = true }",
        ))
        .unwrap_err();
        // The direction of a position is reversed with its scale.
        assert_eq!(errors[0].path[..2], ["items", "position"]);
        assert!(errors[0].message.contains("`invert`"));
    }

    fn covering_timeout(extra: &str) -> Result<Option<core::time::Duration>, Vec<MappingError>> {
        resolve(&definition(
            DeviceKind::WindowCovering,
            &format!("source = \"hm/blind\"\n{extra}"),
        ))
        .map(|resolved| resolved.spec.parts[0].travel_timeout)
    }

    #[test]
    fn a_covering_names_its_travel_timeout_in_seconds() {
        use core::time::Duration;
        // Absent: the bridge's default applies, the mapping invents no value.
        assert_eq!(covering_timeout(""), Ok(None));
        assert_eq!(
            covering_timeout("travel_timeout = 45"),
            Ok(Some(Duration::from_secs(45)))
        );
        assert_eq!(
            covering_timeout("travel_timeout = 1"),
            Ok(Some(Duration::from_secs(1)))
        );
        assert_eq!(
            covering_timeout("travel_timeout = 3600"),
            Ok(Some(Duration::from_secs(3600)))
        );
        // Outside 1 ... 3600 is an error at the key.
        for bad in ["0", "3601", "100000"] {
            let errors = covering_timeout(&format!("travel_timeout = {bad}")).unwrap_err();
            assert_eq!(errors[0].path, ["travel_timeout"], "{errors:?}");
            assert!(errors[0].message.contains("from 1 to 3600"));
        }
        // Not an integer, or negative: refused when the table is read.
        for bad in ["1.5", "\"60\"", "-5", "true"] {
            let text = format!("source = \"hm/blind\"\ntravel_timeout = {bad}");
            let error = toml::from_str::<Mapping>(&text).unwrap_err().to_string();
            assert!(error.contains("travel_timeout"), "{bad}: {error}");
        }
    }

    #[test]
    fn a_travel_timeout_needs_a_covering_whose_movement_is_derived() {
        // The source owns the status of a covering that maps `moving`.
        let errors = covering_timeout(
            "travel_timeout = 30\n[items]\nmoving = { map = { UP = \"opening\" } }",
        )
        .unwrap_err();
        assert_eq!(errors[0].path, ["travel_timeout"]);
        assert!(errors[0].message.contains("`moving`"));
        // Nothing else has a movement.
        let errors = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"hm/lamp\"\ntravel_timeout = 30",
        ))
        .unwrap_err();
        assert_eq!(errors[0].path, ["travel_timeout"]);
        assert!(errors[0].message.contains("window-covering"));
    }

    #[test]
    fn the_covering_parts_of_a_composed_device_have_their_own_travel_timeout() {
        use core::time::Duration;
        let covering = |label: &str| PartDefinition {
            kind: DeviceKind::WindowCovering,
            label: Some(String::from(label)),
            name: None,
        };
        let composed = |mapping: &str| {
            resolve(&DeviceDefinition {
                layout: Layout::Composed,
                key: DeviceKey::new("blinds").unwrap(),
                name: String::from("Blinds"),
                parts: vec![covering("Left"), covering("Right")],
                mapping: parsed(mapping),
            })
        };
        let resolved =
            composed("source = \"hm/blinds\"\n[[parts]]\ntravel_timeout = 30\n[[parts]]")
                .expect("resolves");
        assert_eq!(
            resolved.spec.parts[0].travel_timeout,
            Some(Duration::from_secs(30))
        );
        assert_eq!(resolved.spec.parts[1].travel_timeout, None);
        let errors = composed("source = \"hm/blinds\"\n[[parts]]\ntravel_timeout = 0\n[[parts]]")
            .unwrap_err();
        assert_eq!(errors[0].path, ["parts", "0", "travel_timeout"]);
        let errors = composed("source = \"hm/blinds\"\ntravel_timeout = 30").unwrap_err();
        assert_eq!(errors[0].path, ["travel_timeout"]);
    }

    #[test]
    fn coverings_of_a_composed_device_have_their_own_features() {
        let resolved = resolve(&DeviceDefinition {
            layout: Layout::Composed,
            key: DeviceKey::new("blinds").unwrap(),
            name: String::from("Blinds"),
            parts: vec![
                PartDefinition {
                    kind: DeviceKind::WindowCovering,
                    label: Some(String::from("Left")),
                    name: None,
                },
                PartDefinition {
                    kind: DeviceKind::WindowCovering,
                    label: None,
                    name: None,
                },
                PartDefinition {
                    kind: DeviceKind::OnOffLight,
                    label: None,
                    name: None,
                },
            ],
            mapping: parsed(
                r#"
                source = "hm/blinds"
                [[parts]]
                prefix = "left"
                items = { position = {}, tilt = {} }
                [[parts]]
                [[parts]]
                "#,
            ),
        })
        .expect("resolves");
        assert_eq!(
            resolved.spec.parts[0].features,
            vec![PartFeature::LiftPosition, PartFeature::TiltPosition]
        );
        assert!(resolved.spec.parts[1].features.is_empty());
        assert!(resolved.spec.parts[2].features.is_empty());
        assert_eq!(
            resolved.item(0, "command").unwrap().set_topic.as_deref(),
            Some("hm/set/blinds/left/command")
        );
        assert_eq!(
            resolved.item(1, "command").unwrap().set_topic.as_deref(),
            Some("hm/set/blinds/1/command")
        );
        assert_eq!(
            resolved
                .item(0, "position")
                .unwrap()
                .status_topic
                .as_deref(),
            Some("hm/status/blinds/left/position")
        );
        assert!(resolved.item(1, "position").is_none());
    }

    /// A thermostat of an mqtt-smarthome source in degrees, with the items the tests add.
    fn thermostat(items: &str) -> Result<super::ResolvedDevice, Vec<MappingError>> {
        resolve(&definition(
            DeviceKind::Thermostat,
            &format!(
                "source = \"hm/valve\"\n[items]\nlocal-temperature = {{ factor = 100 }}\n{items}"
            ),
        ))
    }

    const HEATING: &str = "heating-setpoint = { factor = 100 }
heating-setpoint-min = { value = 500 }
heating-setpoint-max = { value = 3000 }
";
    const COOLING: &str = "cooling-setpoint = { factor = 100 }
cooling-setpoint-min = { value = 1600 }
cooling-setpoint-max = { value = 3200 }
";

    #[test]
    fn a_thermostat_heats_and_cools_as_its_mapping_lists() {
        use PartFeature::{
            AutoMode, Cooling, Heating, RunningState, SystemModeCool, SystemModeHeat, SystemModeOff,
        };
        // Heating only: the setpoint, its limits, and the modes a heater has.
        let heat = thermostat(HEATING).expect("resolves");
        assert_eq!(
            heat.spec.parts[0].features,
            vec![Heating, SystemModeOff, SystemModeHeat]
        );
        assert_eq!(heat.spec.parts[0].kind, DeviceKind::Thermostat);
        let names: Vec<&str> = heat.items.iter().map(|item| item.attribute.name).collect();
        assert_eq!(
            names,
            [
                "local-temperature",
                "system-mode",
                "heating-setpoint",
                "heating-setpoint-min",
                "heating-setpoint-max"
            ]
        );
        // Everything the bridge requires of a heating thermostat waits for its value.
        assert!(heat.items.iter().all(|item| item.required));
        let setpoint = heat.item(0, "heating-setpoint").unwrap();
        assert_eq!(
            setpoint.status_topic.as_deref(),
            Some("hm/status/valve/heating_setpoint")
        );
        assert_eq!(
            setpoint.set_topic.as_deref(),
            Some("hm/set/valve/heating_setpoint")
        );
        let ty = setpoint.attribute.value_type;
        assert_eq!(
            setpoint
                .transform()
                .inbound(ty, Some(serde_json::json!(21.5))),
            Ok(Value::I16(2150))
        );
        assert_eq!(
            setpoint.transform().outbound(ty, &Value::I16(1950)),
            Some(serde_json::json!(19.5))
        );
        let min = heat.item(0, "heating-setpoint-min").unwrap();
        assert_eq!(min.constant, Some(Value::I16(500)));
        assert_eq!((&min.status_topic, &min.set_topic), (&None, &None));
        let mode = heat.item(0, "system-mode").unwrap();
        assert_eq!(
            mode.status_topic.as_deref(),
            Some("hm/status/valve/system_mode")
        );
        assert_eq!(
            mode.transform()
                .outbound(mode.attribute.value_type, &Value::U8(4)),
            Some(serde_json::json!("heat"))
        );

        // Cooling only, heating and cooling, and the auto mode with its dead band.
        let cool = thermostat(COOLING).expect("resolves");
        assert_eq!(
            cool.spec.parts[0].features,
            vec![Cooling, SystemModeOff, SystemModeCool]
        );
        assert!(cool.item(0, "heating-setpoint").is_none());
        let both = thermostat(&format!("{HEATING}{COOLING}")).expect("resolves");
        assert_eq!(
            both.spec.parts[0].features,
            vec![
                Heating,
                Cooling,
                SystemModeOff,
                SystemModeHeat,
                SystemModeCool
            ]
        );
        let auto = thermostat(&format!(
            "{HEATING}{COOLING}dead-band = {{ value = 20 }}\nrunning-state = {{}}\n"
        ))
        .expect("resolves");
        assert_eq!(
            auto.spec.parts[0].features,
            vec![
                RunningState,
                Heating,
                Cooling,
                AutoMode,
                SystemModeOff,
                SystemModeHeat,
                SystemModeCool
            ]
        );
        assert_eq!(
            auto.item(0, "dead-band").unwrap().constant,
            Some(Value::I8(20))
        );
        assert!(auto.item(0, "dead-band").unwrap().required);
        let running = auto.item(0, "running-state").unwrap();
        assert!(running.required);
        assert_eq!(
            running.transform().inbound(
                running.attribute.value_type,
                Some(serde_json::json!("Heating"))
            ),
            Ok(Value::U8(1))
        );
        // The bridge takes every one of these specifications.
        for resolved in [&heat, &cool, &both, &auto] {
            let part = &resolved.spec.parts[0];
            assert_eq!(part.kind.check_features(&part.features), Ok(()));
        }
    }

    #[test]
    fn the_modes_of_a_thermostat_are_the_words_its_mapping_lists() {
        use PartFeature::{Cooling, Heating, SystemModeCool, SystemModeHeat, SystemModeOff};
        let features = |items: &str| {
            thermostat(items).expect("resolves").spec.parts[0]
                .features
                .clone()
        };
        // A valve that cannot be switched off: only what the map lists can be set.
        assert_eq!(
            features(&format!(
                "{HEATING}system-mode = {{ path = \"/system_mode\", map = {{ heat = \"heat\" }} }}\n"
            )),
            vec![Heating, SystemModeHeat]
        );
        // The source's own words, in any case.
        assert_eq!(
            features(&format!(
                "{HEATING}{COOLING}system-mode = {{ map = {{ STANDBY = \"Off\", KUEHLEN = \"COOL\" }} }}\n"
            )),
            vec![Heating, Cooling, SystemModeOff, SystemModeCool]
        );
        // A source without a mode: the thermostat always heats, and no mode can be set.
        let fixed = thermostat(&format!("{HEATING}system-mode = {{ value = \"heat\" }}\n"))
            .expect("resolves");
        assert_eq!(fixed.spec.parts[0].features, vec![Heating]);
        assert_eq!(
            fixed.item(0, "system-mode").unwrap().constant,
            Some(Value::U8(4))
        );
        // An empty map lists nothing: read as written, like no map at all.
        assert_eq!(
            features(&format!("{HEATING}system-mode = {{ path = \"/mode\" }}\n")),
            vec![Heating, SystemModeOff, SystemModeHeat]
        );
    }

    #[test]
    fn a_thermostat_that_does_not_fit_is_an_error_at_its_key() {
        // Each case: the items, the path below `items`, a part of the message.
        let both = format!("{HEATING}{COOLING}");
        let cases: [(String, &[&str], &str); 13] = [
            (String::new(), &[], "a thermostat heats, cools or both"),
            (
                String::from("running-state = {}\n"),
                &[],
                "a thermostat heats, cools or both",
            ),
            (
                String::from("heating-setpoint = {}\n"),
                &[],
                "the required attribute `heating-setpoint-min`",
            ),
            (
                format!("{HEATING}cooling-setpoint-max = {{ value = 3000 }}\n"),
                &["cooling-setpoint-max"],
                "is a limit of `cooling-setpoint`, which the mapping does not list",
            ),
            (
                format!("{HEATING}dead-band = {{ value = 20 }}\n"),
                &["dead-band"],
                "it needs `heating-setpoint` and `cooling-setpoint`",
            ),
            (
                format!("{COOLING}system-mode = {{ map = {{ heat = \"heat\" }} }}\n"),
                &["system-mode", "map"],
                "the mode `heat` needs `heating-setpoint`",
            ),
            (
                format!("{HEATING}system-mode = {{ map = {{ kalt = \"cool\" }} }}\n"),
                &["system-mode", "map"],
                "the mode `cool` needs `cooling-setpoint`",
            ),
            (
                format!("{both}system-mode = {{ map = {{ auto = \"auto\" }} }}\n"),
                &["system-mode", "map"],
                "the mode `auto` needs `dead-band`",
            ),
            (
                format!("{HEATING}system-mode = {{ value = \"cool\" }}\n"),
                &["system-mode", "value"],
                "the mode `cool` needs `cooling-setpoint`",
            ),
            (
                format!(
                    "{both}dead-band = {{ value = 20 }}\nsystem-mode = {{ map = {{ heat = \"heat\" }} }}\n"
                ),
                &["dead-band"],
                "belongs to the mode `auto`, which `system-mode` does not list",
            ),
            (
                format!("{HEATING}system-mode = {{ map = {{ boost = \"boost\" }} }}\n"),
                &["system-mode", "map"],
                "must be `off`, `auto`, `cool` or `heat`",
            ),
            (
                format!("{HEATING}heating-setpoint-min = {{ value = 5.5 }}\n").replacen(
                    "heating-setpoint-min = { value = 500 }\n",
                    "",
                    1,
                ),
                &["heating-setpoint-min", "value"],
                "must be an integer from -27315 to 32767",
            ),
            (
                format!("{both}dead-band = {{ value = 200 }}\n"),
                &["dead-band", "value"],
                "must be an integer from 0 to 127",
            ),
        ];
        for (items, path, text) in cases {
            let errors = thermostat(&items).unwrap_err();
            let mut expected = vec![String::from("items")];
            expected.extend(path.iter().map(|key| (*key).to_owned()));
            assert!(
                errors
                    .iter()
                    .any(|error| error.path == expected && error.message.contains(text)),
                "{items}\n{errors:#?}"
            );
        }
        // One problem is reported once.
        let errors = thermostat(&format!(
            "{HEATING}cooling-setpoint-max = {{ value = 3000 }}\n"
        ))
        .unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:#?}");
        // The items of a thermostat belong to a thermostat only.
        let errors = resolve(&definition(
            DeviceKind::TemperatureSensor,
            "source = \"hm/sensor\"\n[items]\nheating-setpoint = {}",
        ))
        .unwrap_err();
        assert!(messages(&errors)[0].contains("`heating-setpoint` is not an attribute of kind"));
    }

    #[test]
    fn required_attribute_without_default_is_an_error() {
        let errors = resolve(&definition(
            DeviceKind::ColorTemperatureLight,
            "source = \"hue/lamp\"",
        ))
        .unwrap_err();
        let messages = messages(&errors);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[0].contains("`color-temperature-min`"),
            "{messages:?}"
        );
        assert!(messages[0].starts_with("`mapping.items`"), "{messages:?}");
        assert!(
            messages[1].contains("`color-temperature-max`"),
            "{messages:?}"
        );
    }

    #[test]
    fn errors_carry_their_key_path() {
        let mapping = "
source = \"hue\"
online = \"a/b\"
[items.on-off]
scale = [0, 1]
[items.brightness]
item = \"x\"
[items.level]
value = 5
scale = [0, 1]
";
        let errors = resolve(&definition(DeviceKind::DimmableLight, mapping)).unwrap_err();
        let paths: Vec<String> = errors.iter().map(|e| e.path.join(".")).collect();
        assert_eq!(
            paths,
            [
                "source",
                "online",
                "items.brightness",
                "items.on-off.scale",
                "items.level.value",
            ]
        );
        assert!(
            errors[2].message.contains("`on-off`, `level`, `name`"),
            "{}",
            errors[2]
        );
    }

    #[test]
    fn composed_devices_map_per_part() {
        let strip = DeviceDefinition {
            layout: Layout::Composed,
            key: DeviceKey::new("strip").unwrap(),
            name: String::from("Strip"),
            parts: vec![
                PartDefinition {
                    kind: DeviceKind::OnOffPlugInUnit,
                    label: Some(String::from("Left")),
                    name: None,
                },
                PartDefinition {
                    kind: DeviceKind::TemperatureSensor,
                    label: None,
                    name: None,
                },
            ],
            mapping: parsed(
                "source = \"strip/one\"\nparts = [{ prefix = \"left\" }, { items = { temperature = { factor = 100 } } }]\n[items.name]\n",
            ),
        };
        let resolved = resolve(&strip).expect("resolves");
        assert_eq!(
            resolved.item(0, "on-off").unwrap().status_topic.as_deref(),
            Some("strip/status/one/left/on_off")
        );
        assert_eq!(
            resolved
                .item(1, "temperature")
                .unwrap()
                .status_topic
                .as_deref(),
            Some("strip/status/one/1/temperature")
        );
        assert_eq!(
            resolved.item(1, "temperature").unwrap().transform().factor,
            Some(100.0)
        );
        assert_eq!(resolved.rename_topic.as_deref(), Some("strip/set/one/name"));
        assert_eq!(resolved.spec.parts[0].label.as_deref(), Some("Left"));

        let wrong = DeviceDefinition {
            layout: Layout::Composed,
            mapping: parsed("source = \"strip/one\"\n[items.on-off]\ninvert = true\n"),
            ..strip.clone()
        };
        let errors = resolve(&wrong).unwrap_err();
        assert!(errors[0].to_string().contains("composed"), "{}", errors[0]);

        let count = DeviceDefinition {
            layout: Layout::Composed,
            mapping: parsed("source = \"strip/one\"\nparts = [{}]\n"),
            ..strip
        };
        let errors = resolve(&count).unwrap_err();
        assert!(errors[0].to_string().contains("2 parts"), "{}", errors[0]);
    }

    #[test]
    fn single_devices_take_no_parts() {
        let errors = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"a/b\"\nparts = [{}]\n",
        ))
        .unwrap_err();
        assert_eq!(errors[0].path, ["parts"]);
    }

    fn paths(errors: &[MappingError]) -> Vec<String> {
        errors.iter().map(|error| error.path.join(".")).collect()
    }

    #[test]
    fn a_switch_resolves_its_events_table() {
        let mapping = "
source = \"zigbee2mqtt/0x00124b0000000002\"
[events]
status = \"zigbee2mqtt/Button\"
path = \"/action\"
map = { single = \"press\", double = \"multi-press-2\", triple = \"multi-press-3\", hold = \"long-press\", release = \"long-release\" }
";
        let resolved = resolve(&definition(DeviceKind::GenericSwitch, mapping)).expect("resolves");
        assert!(resolved.items.is_empty());
        assert_eq!(resolved.spec.parts[0].kind, DeviceKind::GenericSwitch);
        let [switch] = resolved.switches.as_slice() else {
            panic!("one switch: {:?}", resolved.switches);
        };
        assert_eq!(switch.part, 0);
        assert_eq!(&*switch.topic, "zigbee2mqtt/Button");
        assert_eq!(switch.path.as_deref(), Some("/action"));
        assert_eq!(switch.multi_press_max(), 3);
        // Every gesture of the table is a feature of the part.
        assert_eq!(
            resolved.spec.parts[0].features,
            [
                PartFeature::SwitchRelease,
                PartFeature::SwitchLongPress,
                PartFeature::SwitchMultiPress
            ]
        );
        // Each event kind, from the table.
        for (action, event) in [
            ("single", SwitchEvent::Press),
            ("double", SwitchEvent::MultiPress(2)),
            ("triple", SwitchEvent::MultiPress(3)),
            ("hold", SwitchEvent::LongPress),
            ("release", SwitchEvent::LongRelease),
        ] {
            let payload = format!("{{\"action\":\"{action}\",\"battery\":90}}");
            let read = switch.action(payload.as_bytes()).expect("an action");
            assert_eq!(switch.event(&read), Some(event), "{action}");
        }
        // A value the table does not list is no event; a message without a value has none.
        let unknown = switch.action(br#"{"action":"shake"}"#).expect("an action");
        assert_eq!(switch.event(&unknown), None);
        assert_eq!(switch.action(br#"{"action":""}"#), None);
        assert_eq!(switch.action(b""), None);
    }

    #[test]
    fn a_switch_follows_the_convention_by_default() {
        let resolved = resolve(&definition(
            DeviceKind::GenericSwitch,
            "source = \"knx/button\"\nevents = { map = { \"1\" = \"press\" } }\n",
        ))
        .expect("resolves");
        let switch = &resolved.switches[0];
        assert_eq!(&*switch.topic, "knx/status/button/action");
        assert_eq!(switch.path, None);
        assert_eq!(switch.multi_press_max(), 2);
        assert_eq!(switch.event("1"), Some(SwitchEvent::Press));
        // A press only: the release, and no long press or multi-press.
        assert_eq!(
            resolved.spec.parts[0].features,
            [PartFeature::SwitchRelease]
        );

        let resolved = resolve(&definition(
            DeviceKind::GenericSwitch,
            "source = \"knx/button\"\nevents = { item = \"click\", map = { \"1\" = \"press\" } }\n",
        ))
        .expect("resolves");
        assert_eq!(&*resolved.switches[0].topic, "knx/status/button/click");
    }

    #[test]
    fn a_remote_maps_one_table_per_button() {
        let remote = DeviceDefinition {
            layout: Layout::Composed,
            key: DeviceKey::new("remote").unwrap(),
            name: String::from("Remote"),
            parts: vec![
                PartDefinition {
                    kind: DeviceKind::GenericSwitch,
                    label: Some(String::from("1")),
                    name: None,
                },
                PartDefinition {
                    kind: DeviceKind::TemperatureSensor,
                    label: None,
                    name: None,
                },
                PartDefinition {
                    kind: DeviceKind::GenericSwitch,
                    label: Some(String::from("2")),
                    name: None,
                },
            ],
            mapping: parsed(
                "
source = \"z/remote\"
[[parts]]
events = { status = \"z/Remote\", path = \"/action\", map = { \"1_single\" = \"press\" } }
[[parts]]
[[parts]]
prefix = \"two\"
events = { map = { \"2_single\" = \"press\", \"2_double\" = \"multi-press-2\" } }
",
            ),
        };
        let resolved = resolve(&remote).expect("resolves");
        assert_eq!(resolved.items.len(), 1);
        let parts: Vec<(u16, &str)> = resolved
            .switches
            .iter()
            .map(|switch| (switch.part, &*switch.topic))
            .collect();
        assert_eq!(parts, [(0, "z/Remote"), (2, "z/status/remote/two/action")]);
        assert_eq!(
            resolved.switches[0].event("1_single"),
            Some(SwitchEvent::Press)
        );
        assert_eq!(resolved.switches[0].event("2_single"), None);
        assert_eq!(resolved.spec.parts[2].label.as_deref(), Some("2"));
        // Each button has the features of its own table; the thermometer has none.
        let features: Vec<&[PartFeature]> = resolved
            .spec
            .parts
            .iter()
            .map(|part| part.features.as_slice())
            .collect();
        assert_eq!(
            features,
            [
                &[PartFeature::SwitchRelease][..],
                &[],
                &[PartFeature::SwitchRelease, PartFeature::SwitchMultiPress],
            ]
        );

        // The device's own `events` is for a single switch.
        let wrong = DeviceDefinition {
            layout: Layout::Composed,
            mapping: parsed("source = \"z/remote\"\nevents = { map = { single = \"press\" } }\n"),
            ..remote
        };
        let errors = resolve(&wrong).unwrap_err();
        assert_eq!(
            paths(&errors),
            ["events", "parts.0.events", "parts.2.events"]
        );
        assert!(errors[0].message.contains("composed"), "{}", errors[0]);
    }

    #[test]
    fn a_switch_without_events_and_events_without_a_switch_are_errors() {
        let errors =
            resolve(&definition(DeviceKind::GenericSwitch, "source = \"a/b\"")).unwrap_err();
        assert_eq!(paths(&errors), ["events"]);
        assert!(
            errors[0].to_string().starts_with(
                "`mapping.events`: part 0 is a generic switch: its presses are events, so it \
                 needs an `events` table"
            ),
            "{}",
            errors[0]
        );

        let errors = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"a/b\"\nevents = { map = { single = \"press\" } }\n",
        ))
        .unwrap_err();
        assert_eq!(paths(&errors), ["events"]);
        assert!(
            errors[0]
                .message
                .contains("only a `generic-switch` has `events`"),
            "{}",
            errors[0]
        );

        // A switch has no attributes to map.
        let errors = resolve(&definition(
            DeviceKind::GenericSwitch,
            "source = \"a/b\"\nevents = { map = { single = \"press\" } }\n[items.on-off]\n",
        ))
        .unwrap_err();
        assert_eq!(paths(&errors), ["items.on-off"]);
    }

    #[test]
    fn invalid_events_tables_are_rejected_with_a_precise_error() {
        let errors_of = |events: &str| {
            let text = format!("source = \"a/b\"\n[events]\n{events}");
            let errors = resolve(&definition(DeviceKind::GenericSwitch, &text)).unwrap_err();
            messages(&errors)
        };
        // An unknown event name.
        assert_eq!(
            errors_of("map = { single = \"click\" }\n"),
            [
                "`mapping.events.map.single`: `click` is not an event; the events are `press`, \
              `multi-press-<n>` (n from 2 to 255), `long-press` and `long-release`"
            ]
        );
        // An empty table.
        assert_eq!(
            errors_of("map = {}\n"),
            [
                "`mapping.events.map`: must list at least one action value with its event, for \
              example `{ single = \"press\" }`"
            ]
        );
        // A multi-press of one press.
        assert_eq!(
            errors_of("map = { single = \"multi-press-1\" }\n"),
            [
                "`mapping.events.map.single`: `multi-press-1` is a single press, which is \
              `press`; a multi-press has 2 to 255 presses"
            ]
        );
        assert_eq!(
            errors_of(
                "map = { a = \"multi-press-0\", b = \"multi-press-256\", c = \"multi-press-x\" }\n"
            ),
            [
                "`mapping.events.map.a`: `multi-press-0` counts no press; a multi-press has 2 \
                 to 255 presses",
                "`mapping.events.map.b`: `multi-press-256` counts too many presses; a \
                 multi-press has 2 to 255 presses",
                "`mapping.events.map.c`: `multi-press-x` has no press count; the events are \
                 `press`, `multi-press-<n>` (n from 2 to 255), `long-press` and `long-release`",
            ]
        );
        // A release that ends nothing, an empty and a repeated action value.
        assert_eq!(
            errors_of("map = { release = \"long-release\", single = \"press\" }\n"),
            [
                "`mapping.events.map.release`: `long-release` ends a `long-press`, which no \
              action value of the table is"
            ]
        );
        assert_eq!(
            errors_of("map = { \"\" = \"press\", single = \"press\", \"SINGLE\" = \"press\" }\n"),
            [
                "`mapping.events.map.`: an empty action value is never an event and cannot \
                 be a key",
                "`mapping.events.map.single`: the action value is listed twice; action values \
                 are matched case-insensitively",
            ]
        );
        // The topic, the item name and the pointer.
        assert_eq!(
            errors_of("status = \"a/+/b\"\npath = \"action\"\nmap = { single = \"press\" }\n"),
            [
                "`mapping.events.status`: the topic must not contain the wildcards `+` or `#`",
                "`mapping.events.path`: must be a JSON pointer starting with `/`, for example \
                 `/action`",
            ]
        );
        let both = errors_of("item = \"a/b\"\nstatus = \"x/y\"\nmap = { single = \"press\" }\n");
        assert_eq!(both.len(), 2, "{both:?}");
        assert!(
            both[0].starts_with("`mapping.events.item`: the item name"),
            "{both:?}"
        );
        assert!(both[1].contains("excludes `item`"), "{both:?}");
        // An unreadable entry is reported alone, not as an empty table as well.
        assert_eq!(errors_of("map = { single = \"tap\" }\n").len(), 1);
    }

    #[test]
    fn events_take_only_their_keys() {
        let parse = |events: &str| {
            toml::from_str::<Mapping>(&format!("source = \"a/b\"\n[events]\n{events}"))
        };
        assert!(parse("map = { single = \"press\" }\n").is_ok());
        assert!(parse("status = \"a/b\"\n").is_err(), "no map");
        assert!(
            parse("map = { single = 1 }\n").is_err(),
            "an event is a name"
        );
        assert!(parse("map = { single = \"press\" }\nretain = true\n").is_err());
    }

    #[test]
    fn name_item_takes_only_a_topic() {
        let errors = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"a/b\"\n[items.name]\nvalue = 1\n",
        ))
        .unwrap_err();
        assert_eq!(errors[0].path, ["items", "name", "set"]);
        let resolved = resolve(&definition(
            DeviceKind::OnOffLight,
            "source = \"a/b\"\n[items.name]\nset = \"x/y/label\"\n",
        ))
        .unwrap();
        assert_eq!(resolved.rename_topic.as_deref(), Some("x/y/label"));
    }

    const Z2M: &str = "
source = \"zigbee2mqtt/0x00124b0000000001\"
[source_availability]
topic = \"zigbee2mqtt/bridge/state\"
path = \"/state\"
map = { online = true, offline = false }
[availability]
topic = \"zigbee2mqtt/Kitchen lamp/availability\"
map = { online = true, offline = false }
";

    #[test]
    fn availability_topics_resolve_with_their_payload_maps() {
        let resolved = resolve(&definition(DeviceKind::OnOffLight, Z2M)).expect("resolves");
        let source = resolved.source_availability.expect("the source's topic");
        assert_eq!(source.topic, "zigbee2mqtt/bridge/state");
        assert_eq!(source.path.as_deref(), Some("/state"));
        assert_eq!(source.read(b"{\"state\":\"online\"}"), Some(true));
        assert_eq!(source.read(b"offline"), Some(false));
        let device = resolved.availability.expect("the device's topic");
        assert_eq!(device.topic, "zigbee2mqtt/Kitchen lamp/availability");
        assert_eq!(device.path, None);
        assert_eq!(device.read(b"ONLINE"), Some(true));
        // The default topic is still named, for whoever asks; the adapter does not read it.
        assert_eq!(&*resolved.connected_topic, "zigbee2mqtt/connected");

        let plain = resolve(&definition(DeviceKind::OnOffLight, "source = \"a/b\"")).unwrap();
        assert_eq!(plain.source_availability, None);
        assert_eq!(plain.availability, None);
    }

    #[test]
    fn a_query_resolves_to_its_topic_and_payload() {
        let resolved = resolve(&definition(
            DeviceKind::OnOffPlugInUnit,
            "source = \"zigbee/plug\"\n\
             query = { topic = \"zigbee/Plug one/get\", payload = '{\"state\":\"\"}' }\n",
        ))
        .unwrap();
        let query = resolved.query.expect("the query");
        assert_eq!(query.topic, "zigbee/Plug one/get");
        assert_eq!(query.payload, r#"{"state":""}"#);

        // The payload is optional, and a device without the key asks nothing.
        let bare = resolve(&definition(
            DeviceKind::OnOffPlugInUnit,
            "source = \"zigbee/plug\"\nquery = { topic = \"zigbee/plug/get\" }\n",
        ))
        .unwrap();
        assert_eq!(bare.query.expect("the query").payload, "");
        let none = resolve(&definition(
            DeviceKind::OnOffPlugInUnit,
            "source = \"zigbee/plug\"",
        ))
        .unwrap();
        assert_eq!(none.query, None);
    }

    #[test]
    fn a_query_topic_is_checked_and_its_table_takes_no_other_key() {
        for topic in ["zigbee/+/get", "zigbee/#", "zigbee//get", ""] {
            let errors = resolve(&definition(
                DeviceKind::OnOffPlugInUnit,
                &format!("source = \"zigbee/plug\"\nquery = {{ topic = \"{topic}\" }}\n"),
            ))
            .unwrap_err();
            assert_eq!(paths(&errors), ["query.topic"], "{topic}");
        }
        let unknown: Result<Mapping, _> = toml::from_str(
            "source = \"zigbee/plug\"\nquery = { topic = \"zigbee/plug/get\", retain = true }\n",
        );
        assert!(unknown.is_err());
        let no_topic: Result<Mapping, _> =
            toml::from_str("source = \"zigbee/plug\"\nquery = { payload = \"x\" }\n");
        assert!(no_topic.is_err());
    }

    #[test]
    fn availability_errors_carry_their_key_path() {
        let mapping = "
source = \"a/b\"
[source_availability]
topic = \"a/+/state\"
path = \"state\"
map = { offline = false }
[availability]
topic = \"a//b\"
map = {}
";
        let errors = resolve(&definition(DeviceKind::OnOffLight, mapping)).unwrap_err();
        let paths: Vec<String> = errors.iter().map(|e| e.path.join(".")).collect();
        assert_eq!(
            paths,
            [
                "source_availability.topic",
                "source_availability.path",
                "source_availability.map",
                "availability.topic",
                "availability.map",
            ]
        );
        assert!(errors[0].to_string().contains("wildcards"), "{}", errors[0]);
        assert!(errors[2].to_string().contains("`true`"), "{}", errors[2]);
    }

    #[test]
    fn availability_takes_only_its_keys_and_booleans() {
        let parse = |table: &str| {
            toml::from_str::<Mapping>(&format!("source = \"a/b\"\n[availability]\n{table}"))
        };
        assert!(parse("topic = \"a/b/c\"\nmap = { on = true }\n").is_ok());
        assert!(parse("map = { on = true }\n").is_err(), "no topic");
        assert!(parse("topic = \"a/b/c\"\n").is_err(), "no map");
        assert!(parse("topic = \"a/b/c\"\nmap = { on = \"yes\" }\n").is_err());
        assert!(parse("topic = \"a/b/c\"\nmap = { on = true }\nretain = true\n").is_err());
    }

    #[test]
    fn unknown_mapping_keys_are_rejected() {
        assert!(toml::from_str::<Mapping>("source = \"a/b\"\ntopic = \"x\"\n").is_err());
        assert!(toml::from_str::<Mapping>("source = \"a/b\"\n[items.level]\nmin = 1\n").is_err());
    }
}
