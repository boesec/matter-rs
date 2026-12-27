//! From the exposes of a `Zigbee2MQTT` device to a bridged device: its kind (or its parts) and a
//! [`Mapping`] built from the transforms the adapter already has.
//!
//! A `Zigbee2MQTT` device publishes one JSON object with all its values on
//! `<base>/<friendly name>` and takes a JSON object on `<base>/<friendly name>/set`. Every
//! mapped attribute therefore names these two topics in full and picks its value with a JSON
//! pointer (`path`); a `set` builds the same object back.
//!
//! | Expose | Device kind | Attributes and transforms |
//! |---|---|---|
//! | `light` with `state` | `on-off-light` | `on-off`: `map` from `value_on`/`value_off` |
//! | ... and `brightness` | `dimmable-light` | `level`: `scale` over the exposed range unless that is 0 or 1 to 254 |
//! | ... and `color_temp` | `color-temperature-light` | `color-temperature` in mireds; the physical bounds as fixed values from the exposed range |
//! | ... and `color_xy` or `color_hs` | `extended-color-light` | `color-x`, `color-y`: `factor` 65536; `hue`: `scale` 0 to 360; `saturation`: `scale` 0 to 100 |
//! | `switch` with `state` | `on-off-plug-in-unit` | `on-off` as for a light; not for the relay of a room thermostat, see below |
//! | binary `contact` | `contact-sensor` | `state`, the boolean as it is (true is closed) |
//! | binary `occupancy` or `presence` | `occupancy-sensor` | `occupancy` |
//! | numeric `temperature` in °C | `temperature-sensor` | `temperature`: `factor` 100 |
//! | numeric `humidity` in % | `humidity-sensor` | `humidity`: `factor` 100 |
//! | numeric `pressure` in hPa or kPa | `pressure-sensor` | `pressure`: as it is for hPa, `factor` 10 for kPa |
//! | numeric `illuminance_raw` | `light-sensor` | `illuminance`, the raw Zigbee value, which is the Matter value |
//! | enum `action` | one `generic-switch` per button | an `events` table per button, see below |
//! | `cover` with `state` | `window-covering` | `command`: `map` from the `OPEN`, `CLOSE` and `STOP` values of the state |
//! | ... and `position` | ... with a lift position | `position`: `scale` over the exposed range, `invert` unless `invert_cover` is set |
//! | ... and `tilt` | ... with a tilt position | `tilt`: as the position |
//! | ... and an enum `motor_state` or `moving` beside it | ... that reports its movement | `moving`: `map` from the words for opening, closing and stopped |
//! | `climate` with `local_temperature` and a setpoint | `thermostat` | `local-temperature` and the setpoints: `factor` 100; their limits as fixed values from the exposed ranges; `system-mode` and `running-state`: `map` from the values the exposes list |
//!
//! A room thermostat exposes its heating relay as a `switch` beside its `climate` (for example
//! <https://www.zigbee2mqtt.io/devices/BTH-RM230Z.html>, unless `expose_relay` is off). The
//! thermostat drives the relay itself, so a device with a thermostat and exactly one `switch`
//! without an endpoint gets no plug-in unit for it ([`Walk::leave_out_relay`]); the comment and
//! the report say so and how to add it by hand. Decided by what is exposed, not by model:
//! several switches, a switch of an endpoint and a `switch` beside a `climate` that cannot be
//! mapped are outputs of their own and stay.
//!
//! A `climate` heats when it exposes `occupied_heating_setpoint` (or `current_heating_setpoint`,
//! as many radiator valves call it) and cools when it exposes `occupied_cooling_setpoint`
//! ([`Walk::climate`]). Its system modes are mapped by name, `off`, `heat` and `cool`, as far
//! as the setpoints allow them. `auto` is mapped only for a device that heats and cools and
//! exposes its `min_setpoint_deadband`: on a radiator valve the word means "follow the
//! schedule", which Matter has no mode for, and without the dead band the auto mode of Matter
//! cannot be served truthfully. Every value that is not mapped is named in the comment.
//!
//! Whether a cover moves is not part of the `cover` expose: devices that report it expose an
//! enum beside it, `motor_state` (`opening`, `closing`, `stopped`) or `moving` (`UP`, `DOWN`,
//! `STOP`), on the cover's endpoint ([`Walk::movement`]). Where one is there, the covering
//! reports its movement, and the bridge does not have to derive it from the positions; a
//! value of the enum that is neither (`unknown`) is named in a note and not mapped.
//!
//! A cover of `Zigbee2MQTT` counts 100 as open and 0 as closed, the other way round than
//! Matter, unless the device's `invert_cover` option is set. The option is not in the device
//! list; where the import knows it ([`Device::invert_cover`]) the direction follows it, and
//! where it does not, the default is assumed. Either way the comment of the table says which
//! direction was taken, and what to change if it is the wrong one.
//!
//! Buttons and remotes expose one enum, `action`, whose values name what was done to which
//! button: `single`, `1_double`, `left_hold`, or, on remotes that send commands,
//! `on`. The import makes one part per button ([`buttons`]): the values that
//! are a gesture (`single`, `double`, `triple`, `quadruple`, `hold`, `long`, `release`,
//! `long_release`, `hold_release`, `hold_released`, `longpress`, `longpress_release`, `press`,
//! `click`, `press_release`, `press_released`), alone or with the button's name before or after, are
//! grouped by that name into one part with the matching events; every other value is a
//! command and becomes a part of its own that reports a single press. The exception are the
//! dimmer values of a remote (`brightness_move_up`, `brightness_move_down`, `brightness_stop`
//! and the like): they are no buttons but the long press and the long release of the up or
//! down button they belong to, and are left out, and named, where no button can be told. The
//! value `none` is the source's "no action": it is no button and is named in the note.
//!
//! Reachability comes from the two topics `Zigbee2MQTT` has for it: `<base>/bridge/state` for
//! the instance (the mapping's `source_availability`) and `<base>/<friendly name>/availability`
//! for the device (its `availability`), both read as `online` and `offline`, plain or in the
//! JSON object `{"state": ...}`. `Zigbee2MQTT` publishes the second only with its availability
//! feature on; when the import knows that it is off, the mapping has the first only.
//!
//! `Zigbee2MQTT` does not retain the state of its devices unless it is told to, so a bridge
//! that has just started knows nothing until a device reports again. The mapping's `query`
//! asks for the state instead ([`query`]): a message on `<base>/<friendly name>/get` that names
//! every mapped value the exposes mark as readable (access bit 4), each with an empty value, as
//! `{"state":""}` for a plug. A device none of whose mapped values can be read (most battery
//! sensors and buttons) gets no `query`.
//!
//! A device with several of these becomes a composed device with one part each. Everything
//! else is left out and named: nothing is guessed, and a value the exposes do not give (a
//! range, a unit) is never filled in.

use std::collections::BTreeMap;

use matter_rs_bridge::{DeviceKey, DeviceKind, Layout, MAX_PARTS};
use serde_json::Value as Json;

use super::info::AvailabilitySetting;
use super::parse::{Device, Expose};
use crate::attributes;
use crate::config::check_topic_level;
use crate::events::SwitchEvent;
use crate::mapping::{
    self, AvailabilityMapping, DeviceDefinition, EventsMapping, ItemMapping, Mapping,
    PartDefinition, PartMapping, QueryMapping,
};
use crate::payload;

/// The prefix of the ids of imported devices; the IEEE address follows.
pub const ID_PREFIX: &str = "z2m-";

/// The longest label a device or a part can carry, in bytes.
const MAX_LABEL_BYTES: usize = 32;

/// The largest value of the mireds attributes.
const MAX_MIREDS: f64 = 65279.0;

/// What an import run is for: the base topic of the `Zigbee2MQTT` instance and the id of the
/// `[adapters.<id>]` table the devices name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOptions<'a> {
    /// The base topic of `Zigbee2MQTT`, one topic level (`zigbee2mqtt`).
    pub base_topic: &'a str,
    /// The id of the adapter table the generated devices name.
    pub adapter: &'a str,
    /// Whether `Zigbee2MQTT` publishes the availability of its devices. Off: the mapping reads
    /// only the instance's `bridge/state`.
    pub availability: AvailabilitySetting,
    /// The layout of the devices with several parts the import writes: `Split` writes
    /// `layout = "split"` into their tables; devices with one part have no layout.
    pub layout: Layout,
}

impl ImportOptions<'_> {
    /// Checks the base topic: the mapping's `source` takes one topic level for it.
    ///
    /// # Errors
    ///
    /// A message when the base topic is empty, has several levels or contains a wildcard.
    pub fn check(&self) -> Result<(), String> {
        check_topic_level(self.base_topic).map_err(|reason| {
            format!(
                "the base topic {reason}: a device mapping names its source as \
                 `<adapter>/<device>` with one topic level each"
            )
        })
    }
}

/// A device the import can write.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedDevice {
    /// The id of its `[devices.<id>]` table: [`ID_PREFIX`] and the IEEE address.
    pub id: String,
    /// The IEEE address, lower case.
    pub ieee_address: String,
    /// The name of the device in `Zigbee2MQTT`.
    pub friendly_name: String,
    /// The label controllers show: the friendly name, shortened to 32 bytes when longer.
    pub name: String,
    /// The parts; one for a single device.
    pub parts: Vec<ImportedPart>,
    /// The layout of a device with several parts, as the import options ask for it; always
    /// `Composed` for a device with one part.
    pub layout: Layout,
    /// The mapping.
    pub mapping: Mapping,
    /// Vendor, model and description as `Zigbee2MQTT` gives them, for the comment.
    pub model: String,
    /// The exposes that are not mapped, by name.
    pub not_mapped: Vec<String>,
    /// What else the reader of the file should know, one sentence each.
    pub notes: Vec<String>,
    /// The `on-off` item of the heating relay of a room thermostat, which the import leaves
    /// out; `None` for every other device.
    pub relay: Option<ItemMapping>,
}

impl ImportedDevice {
    /// The device as the adapter takes it.
    ///
    /// # Panics
    ///
    /// Never: the id is a valid device key by construction.
    #[must_use]
    pub fn definition(&self) -> DeviceDefinition {
        DeviceDefinition {
            layout: self.layout,
            key: DeviceKey::new(self.id.as_str()).expect("an imported id is a valid device key"),
            name: self.name.clone(),
            parts: self
                .parts
                .iter()
                .map(|part| PartDefinition {
                    kind: part.kind,
                    label: part.label.clone(),
                    name: None,
                })
                .collect(),
            mapping: std::sync::Arc::new(self.mapping.clone()),
        }
    }

    /// The kinds of the parts, by name.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        self.parts.iter().map(|part| part.kind.name()).collect()
    }

    /// The parts in one line, for the report: the kinds, and for every button its label and
    /// the action values that are grouped into it.
    #[must_use]
    pub fn summary(&self) -> String {
        self.parts
            .iter()
            .map(|part| {
                if part.actions.is_empty() {
                    return part.kind.name().to_owned();
                }
                let actions: Vec<String> = part
                    .actions
                    .iter()
                    .map(|action| printable(action, 40))
                    .collect();
                let label = part
                    .label
                    .as_deref()
                    .map(|label| format!(" {}", quoted(label)))
                    .unwrap_or_default();
                format!("{}{label} ({})", part.kind.name(), list(&actions, 12))
            })
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

/// One part of an imported device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedPart {
    /// The device kind.
    pub kind: DeviceKind,
    /// The label, for a part of a composed device whose expose names an endpoint.
    pub label: Option<String>,
    /// Which expose it comes from and what of it is mapped, for the comment.
    pub from: String,
    /// For a button: the action values it reports, in the order of the exposes.
    pub actions: Vec<String>,
}

/// What the import makes of one entry of the device list.
#[derive(Debug, Clone, PartialEq)]
pub enum Mapped {
    /// A device to write.
    Imported(Box<ImportedDevice>),
    /// The coordinator, which is no device to bridge.
    Coordinator,
    /// A device that is left out, with the reason.
    NotImported(NotImported),
}

/// A device the import leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotImported {
    /// The id the device would have, when its IEEE address is usable.
    pub id: Option<String>,
    /// How the report names the device: its friendly name and address as far as known.
    pub label: String,
    /// Why it is left out.
    pub reason: String,
}

/// The id of the device with this IEEE address, or `None` when the address is not `0x` and
/// sixteen hexadecimal digits.
#[must_use]
pub fn device_id(ieee_address: &str) -> Option<String> {
    let digits = ieee_address
        .strip_prefix("0x")
        .or_else(|| ieee_address.strip_prefix("0X"))?;
    (digits.len() == 16 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| format!("{ID_PREFIX}0x{}", digits.to_ascii_lowercase()))
}

/// Maps one entry of the device list.
#[must_use]
pub fn map_device(device: &Device, options: &ImportOptions<'_>) -> Mapped {
    if device.device_type.as_deref() == Some("Coordinator") {
        return Mapped::Coordinator;
    }
    let id = device.ieee_address.as_deref().and_then(device_id);
    let label = match (&device.friendly_name, &device.ieee_address) {
        (Some(name), Some(address)) if name != address => {
            format!("{} ({})", quoted(name), printable(address, 40))
        }
        (Some(name), _) => quoted(name),
        (None, Some(address)) => printable(address, 40),
        (None, None) => String::from("an entry without name and address"),
    };
    let refuse = |reason: String| {
        Mapped::NotImported(NotImported {
            id: id.clone(),
            label: label.clone(),
            reason,
        })
    };

    let Some(id) = id.clone() else {
        return refuse(String::from(
            "it has no IEEE address of `0x` and sixteen hexadecimal digits, which the device id \
             is made from",
        ));
    };
    let ieee_address = id[ID_PREFIX.len()..].to_owned();
    let Some(friendly_name) = device.friendly_name.clone() else {
        return refuse(String::from("it has no friendly name, which its topic is"));
    };
    if let Err(reason) = check_friendly_name(&friendly_name) {
        return refuse(format!("its friendly name {reason}"));
    }
    if device.disabled == Some(true) {
        return refuse(String::from("it is disabled in Zigbee2MQTT"));
    }
    let Some(definition) = &device.definition else {
        return refuse(String::from(
            "Zigbee2MQTT has no definition for it (an unsupported device, or its interview is \
             not complete)",
        ));
    };

    let mut walk = Walk::new(options.base_topic, &friendly_name, device.invert_cover);
    // A thermostat's dead band is a setting of the device, exposed beside its `climate`.
    walk.dead_band = definition
        .exposes
        .iter()
        .find(|expose| is_dead_band(expose))
        .cloned();
    // Whether a cover moves is exposed beside it.
    walk.movements = definition
        .exposes
        .iter()
        .filter(|expose| is_movement(expose))
        .cloned()
        .collect();
    for expose in &definition.exposes {
        walk.expose(expose);
    }
    walk.skip_unused_movements();
    let relay = walk.leave_out_relay(&definition.exposes);
    if walk.parts.is_empty() {
        return refuse(walk.nothing_mapped());
    }
    if walk.parts.len() > MAX_PARTS {
        return refuse(format!(
            "its exposes map to {} parts, and a device has at most {MAX_PARTS}",
            walk.parts.len()
        ));
    }

    let query = query(
        options.base_topic,
        &friendly_name,
        &definition.exposes,
        walk.parts.iter().flat_map(|part| part.items.values()),
    );
    let (name, shortened) = shorten(&friendly_name);
    if shortened {
        walk.notes.push(format!(
            "The name is the friendly name shortened to {MAX_LABEL_BYTES} bytes, the longest \
             label a controller takes."
        ));
    }
    let composed = walk.parts.len() > 1;
    let mut parts = Vec::new();
    let mut part_mappings = Vec::new();
    let mut items = BTreeMap::new();
    let mut events = None;
    for draft in walk.parts {
        parts.push(ImportedPart {
            kind: draft.kind,
            label: if composed { draft.label } else { None },
            from: draft.from,
            actions: draft.actions,
        });
        if composed {
            part_mappings.push(PartMapping {
                prefix: None,
                items: draft.items,
                events: draft.events,
                travel_timeout: None,
            });
        } else {
            items = draft.items;
            events = draft.events;
        }
    }
    let imported = ImportedDevice {
        mapping: Mapping {
            source: format!("{}/{ieee_address}", options.base_topic),
            online: None,
            source_availability: Some(availability(bridge_state_topic(options.base_topic))),
            availability: (options.availability != AvailabilitySetting::Disabled)
                .then(|| availability(availability_topic(options.base_topic, &friendly_name))),
            query,
            items,
            events,
            travel_timeout: None,
            parts: part_mappings,
            confirm_commands: None,
        },
        id,
        ieee_address,
        friendly_name,
        name,
        layout: if parts.len() > 1 {
            options.layout
        } else {
            Layout::Composed
        },
        parts,
        model: model_text(definition),
        not_mapped: walk
            .not_mapped
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
        notes: walk.notes,
        relay,
    };
    // The mapping is built from the adapter's own rules; checking it against them keeps a
    // mistake of the import out of the file.
    if let Err(errors) = mapping::resolve(&imported.definition()) {
        let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
        return refuse(format!(
            "internal error: the generated mapping is not valid ({})",
            errors.join("; ")
        ));
    }
    Mapped::Imported(Box::new(imported))
}

/// The topic on which `Zigbee2MQTT` says whether it runs.
pub(super) fn bridge_state_topic(base_topic: &str) -> String {
    format!("{base_topic}/bridge/state")
}

/// The topic on which `Zigbee2MQTT` says whether a device is there, when its availability
/// feature is on.
pub(super) fn availability_topic(base_topic: &str, friendly_name: &str) -> String {
    format!("{base_topic}/{friendly_name}/availability")
}

/// An availability topic as `Zigbee2MQTT` publishes it: `online` or `offline`, as plain text
/// or as the JSON object `{"state": "online"}`, depending on its version and settings. The
/// pointer reads the object, and a plain payload is matched as it is, so the mapping takes
/// both.
fn availability(topic: String) -> AvailabilityMapping {
    AvailabilityMapping {
        topic,
        path: Some(pointer(&["state"])),
        map: BTreeMap::from([
            (String::from("online"), true),
            (String::from("offline"), false),
        ]),
    }
}

/// The topic on which `Zigbee2MQTT` takes the keys of the values it shall read from a device.
fn get_topic(base_topic: &str, friendly_name: &str) -> String {
    format!("{base_topic}/{friendly_name}/get")
}

/// The message that makes `Zigbee2MQTT` read the device's state: the keys of the mapped values
/// that can be asked for, each with an empty value, on the device's `get` topic. `None` when
/// none of the mapped values can be asked for.
///
/// A key is the first level of an item's `path` in the state message: `state`, `brightness`,
/// and `color` for the two coordinates below it. `Zigbee2MQTT` looks at the keys only.
fn query<'i>(
    base_topic: &str,
    friendly_name: &str,
    exposes: &[Expose],
    items: impl Iterator<Item = &'i ItemMapping>,
) -> Option<QueryMapping> {
    let mut readable = Vec::new();
    readable_keys(exposes, &mut readable);
    let mut keys: Vec<String> = items
        .filter_map(|item| item.path.as_deref().and_then(first_key))
        .filter(|key| readable.contains(key))
        .collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        return None;
    }
    let payload: serde_json::Map<String, Json> = keys
        .into_iter()
        .map(|key| (key, Json::String(String::new())))
        .collect();
    Some(QueryMapping {
        topic: get_topic(base_topic, friendly_name),
        payload: Json::Object(payload).to_string(),
    })
}

/// The keys of the state message whose values can be asked for. The features of a `light`, a
/// `switch`, a `cover` or a `climate` are keys of the state message themselves; those of a
/// `composite` or a `list` live below the key of their expose, which is the one to ask for.
fn readable_keys(exposes: &[Expose], keys: &mut Vec<String>) {
    for expose in exposes {
        let nested = matches!(expose.kind.as_deref(), Some("composite" | "list"));
        if !nested && !expose.features.is_empty() {
            readable_keys(&expose.features, keys);
        } else if expose.is_readable()
            && let Some(property) = expose.property.as_deref().filter(|key| !key.is_empty())
        {
            keys.push(property.to_owned());
        }
    }
}

/// The first key of a JSON pointer (RFC 6901), unescaped; `None` for the empty pointer.
fn first_key(pointer: &str) -> Option<String> {
    let first = pointer.strip_prefix('/')?.split('/').next()?;
    Some(first.replace("~1", "/").replace("~0", "~"))
}

/// The two availability keys of an imported mapping, with `<friendly name>` in place of a
/// device's name: what a table written before the import knew them lacks.
pub(super) fn availability_lines(base_topic: &str) -> [(&'static str, AvailabilityMapping); 2] {
    [
        (
            "source_availability",
            availability(bridge_state_topic(base_topic)),
        ),
        (
            "availability",
            availability(availability_topic(base_topic, "<friendly name>")),
        ),
    ]
}

/// A friendly name must work as the levels of a topic below the base topic.
fn check_friendly_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("is empty");
    }
    if name.contains(['+', '#']) {
        return Err("contains the wildcards `+` or `#`");
    }
    if name.chars().any(char::is_control) {
        return Err("contains a control character");
    }
    if name.split('/').any(str::is_empty) {
        return Err("has an empty topic level");
    }
    Ok(())
}

/// A part while its expose is read.
struct PartDraft {
    kind: DeviceKind,
    label: Option<String>,
    items: BTreeMap<String, ItemMapping>,
    /// The events table of a `generic-switch` part.
    events: Option<EventsMapping>,
    from: String,
    /// The action values of a `generic-switch` part.
    actions: Vec<String>,
}

/// Collects the parts, the exposes left out and the notes of one device.
struct Walk {
    status_topic: String,
    set_topic: String,
    /// The device's `invert_cover` option, as far as it is known.
    invert_cover: Option<bool>,
    /// The device's `min_setpoint_deadband` expose, when it has one beside its `climate`.
    dead_band: Option<Expose>,
    /// Whether that expose became the `dead-band` item of a thermostat.
    dead_band_mapped: bool,
    /// The device's `motor_state` and `moving` exposes beside its covers.
    movements: Vec<Expose>,
    /// The properties of those that became the `moving` item of a cover.
    movements_mapped: Vec<String>,
    parts: Vec<PartDraft>,
    /// The exposes left out, each with the reason when there is one worth telling.
    not_mapped: Vec<(String, Option<String>)>,
    notes: Vec<String>,
}

impl Walk {
    fn new(base_topic: &str, friendly_name: &str, invert_cover: Option<bool>) -> Self {
        Self {
            status_topic: format!("{base_topic}/{friendly_name}"),
            set_topic: format!("{base_topic}/{friendly_name}/set"),
            invert_cover,
            dead_band: None,
            dead_band_mapped: false,
            movements: Vec::new(),
            movements_mapped: Vec::new(),
            parts: Vec::new(),
            not_mapped: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn skip(&mut self, name: String, reason: Option<&str>) {
        if !self.not_mapped.iter().any(|(known, _)| *known == name) {
            self.not_mapped.push((name, reason.map(str::to_owned)));
        }
    }

    /// An item that reads `property` from the device's state message.
    fn read(&self, property: &str) -> ItemMapping {
        ItemMapping {
            status: Some(self.status_topic.clone()),
            path: Some(pointer(&[property])),
            ..ItemMapping::default()
        }
    }

    /// An item that also writes `property` through the device's `set` topic, when the expose
    /// can be set.
    fn read_write(&self, feature: &Expose, property: &str) -> ItemMapping {
        ItemMapping {
            set: feature.is_settable().then(|| self.set_topic.clone()),
            ..self.read(property)
        }
    }

    fn expose(&mut self, expose: &Expose) {
        let name = expose_name(expose);
        if self.dead_band_mapped && is_dead_band(expose) {
            // Mapped with the thermostat it belongs to.
            return;
        }
        if is_movement(expose) {
            // Mapped with the cover it belongs to, or left out once all covers are read.
            return;
        }
        // Zigbee2MQTT marks the `action` expose of every button as a diagnostic, yet it is the
        // very thing a button is made from.
        let is_action =
            expose.kind.as_deref() == Some("enum") && expose.name.as_deref() == Some("action");
        if expose.category.is_some() && !is_action {
            // Settings and diagnostics of the device, not what it measures or switches.
            self.skip(name, None);
            return;
        }
        let kind = expose.kind.as_deref().unwrap_or_default();
        let result = match (kind, expose.name.as_deref().unwrap_or_default()) {
            ("light", _) => self.light(expose),
            ("switch", _) => self.switch(expose),
            ("binary", "contact") => self.contact(expose),
            ("binary", "occupancy" | "presence") => self.occupancy(expose),
            ("numeric", "temperature") => {
                self.measurement(expose, DeviceKind::TemperatureSensor, "temperature")
            }
            ("numeric", "humidity") => {
                self.measurement(expose, DeviceKind::HumiditySensor, "humidity")
            }
            ("numeric", "pressure") => {
                self.measurement(expose, DeviceKind::PressureSensor, "pressure")
            }
            ("numeric", "illuminance_raw") => {
                self.measurement(expose, DeviceKind::LightSensor, "illuminance")
            }
            ("numeric", "illuminance") => Err(String::from(
                "illuminance in lux needs a logarithm to become the Matter value, which no \
                 transform has; switch on `illuminance_raw` for the device in Zigbee2MQTT to \
                 bridge it",
            )),
            ("enum", "action") => self.action(expose),
            ("cover", _) => self.cover(expose),
            ("climate", _) => self.climate(expose),
            ("lock" | "fan", _) => Err(format!("there is no device kind for a {kind} yet")),
            _ => {
                self.skip(name, None);
                return;
            }
        };
        if let Err(reason) = result {
            self.skip(name, Some(&reason));
        }
    }

    /// The `on-off` item of a `state` feature.
    fn on_off(&self, state: &Expose) -> Result<ItemMapping, String> {
        let property = published_property(state)?;
        let mut item = self.read_write(state, property);
        item.map = binary_map(state, Json::Bool(true), Json::Bool(false))?;
        Ok(item)
    }

    fn light(&mut self, expose: &Expose) -> Result<(), String> {
        let state = expose
            .feature("state")
            .ok_or_else(|| String::from("it has no `state` feature"))?;
        let mut items = BTreeMap::new();
        let mut mapped = vec!["state"];
        items.insert(String::from("on-off"), self.on_off(state)?);
        let mut kind = DeviceKind::OnOffLight;
        let mut notes = Vec::new();

        if let Some(brightness) = expose.feature("brightness") {
            match self.level(brightness) {
                Ok(item) => {
                    items.insert(String::from("level"), item);
                    mapped.push("brightness");
                    kind = DeviceKind::DimmableLight;
                }
                Err(reason) => notes.push(format!("Its brightness is not mapped: {reason}.")),
            }
        }

        if let Some(color_temp) = expose.feature("color_temp") {
            let result = if kind == DeviceKind::DimmableLight {
                self.color_temperature(color_temp)
            } else {
                Err(String::from(
                    "a `color-temperature-light` needs a brightness, which is not mapped",
                ))
            };
            match result {
                Ok(color_items) => {
                    items.extend(color_items);
                    mapped.push("color_temp");
                    kind = DeviceKind::ColorTemperatureLight;
                }
                Err(reason) => {
                    notes.push(format!("Its colour temperature is not mapped: {reason}."));
                }
            }
        }

        let xy = expose.feature("color_xy");
        let hs = expose.feature("color_hs");
        if xy.is_some() || hs.is_some() {
            if kind == DeviceKind::ColorTemperatureLight {
                let mut color_items = Vec::new();
                for (composite, name, axes) in [
                    (xy, "color_xy", [("x", "color-x"), ("y", "color-y")]),
                    (
                        hs,
                        "color_hs",
                        [("hue", "hue"), ("saturation", "saturation")],
                    ),
                ] {
                    let Some(composite) = composite else {
                        continue;
                    };
                    match self.color(composite, axes) {
                        Ok(axes_items) => {
                            color_items.extend(axes_items);
                            mapped.push(name);
                        }
                        Err(reason) => {
                            notes.push(format!("Its `{name}` is not mapped: {reason}."));
                        }
                    }
                }
                if !color_items.is_empty() {
                    kind = DeviceKind::ExtendedColorLight;
                    for (attributes, what) in [
                        (["color-x", "color-y"], "x and y"),
                        (["hue", "saturation"], "hue and saturation"),
                    ] {
                        if !color_items.iter().any(|(name, _)| *name == attributes[0]) {
                            notes.push(format!(
                                "The light does not expose its colour as {what}; these \
                                 attributes keep the default topics of the convention, which \
                                 Zigbee2MQTT does not serve."
                            ));
                        }
                    }
                    items.extend(
                        color_items
                            .into_iter()
                            .map(|(name, item)| (name.to_owned(), item)),
                    );
                }
            } else {
                notes.push(String::from(
                    "Its colour is not mapped: an `extended-color-light` needs a colour \
                     temperature, which is not mapped.",
                ));
            }
        }

        for feature in &expose.features {
            let name = feature.name.as_deref().unwrap_or_default();
            if !["state", "brightness", "color_temp", "color_xy", "color_hs"].contains(&name) {
                self.skip(expose_name(feature), None);
            }
        }
        self.notes.extend(notes);
        self.parts.push(PartDraft {
            kind,
            label: label(expose),
            items,
            events: None,
            from: format!("light ({})", mapped.join(", ")),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// The `level` item of a `brightness` feature: the exposed range scaled onto 1 to 254,
    /// unless it is that range already.
    fn level(&self, brightness: &Expose) -> Result<ItemMapping, String> {
        let property = published_property(brightness)?;
        let (Some(min), Some(max)) = (brightness.value_min, brightness.value_max) else {
            return Err(String::from("the exposes give no value range for it"));
        };
        if min >= max {
            return Err(String::from("its value range is empty"));
        }
        let mut item = self.read_write(brightness, property);
        // 0 to 254 is the Zigbee range; 0 is clamped to the smallest Matter level.
        if !((min == 0.0 || min == 1.0) && max == 254.0) {
            item.scale = Some([min, max]);
        }
        Ok(item)
    }

    /// The colour temperature in mireds and its physical bounds, which the bridge requires and
    /// the exposed range gives.
    fn color_temperature(&self, color_temp: &Expose) -> Result<Vec<(String, ItemMapping)>, String> {
        let property = published_property(color_temp)?;
        let (Some(min), Some(max)) = (color_temp.value_min, color_temp.value_max) else {
            return Err(String::from(
                "the exposes give no value range, which the physical bounds are taken from",
            ));
        };
        let whole = |value: f64| value.fract() == 0.0 && (0.0..=MAX_MIREDS).contains(&value);
        if !(whole(min) && whole(max) && min <= max) {
            return Err(String::from(
                "its value range is not a range of whole mireds from 0 to 65279",
            ));
        }
        let fixed = |value: f64| ItemMapping {
            value: Some(payload::number(value)),
            ..ItemMapping::default()
        };
        Ok(vec![
            (
                String::from("color-temperature"),
                self.read_write(color_temp, property),
            ),
            (String::from("color-temperature-min"), fixed(min)),
            (String::from("color-temperature-max"), fixed(max)),
        ])
    }

    /// The two axes of a colour composite (`color_xy` or `color_hs`).
    fn color(
        &self,
        composite: &Expose,
        axes: [(&'static str, &'static str); 2],
    ) -> Result<Vec<(&'static str, ItemMapping)>, String> {
        let property = published_property(composite)?;
        let mut items = Vec::new();
        for (axis, attribute) in axes {
            let feature = composite
                .feature(axis)
                .ok_or_else(|| format!("it has no `{axis}` feature"))?;
            let axis_property = feature.property.as_deref().unwrap_or(axis);
            let mut item = ItemMapping {
                status: Some(self.status_topic.clone()),
                set: composite.is_settable().then(|| self.set_topic.clone()),
                path: Some(pointer(&[property, axis_property])),
                ..ItemMapping::default()
            };
            match attribute {
                // Zigbee2MQTT publishes x and y from 0 to 1, Matter serves them times 65536.
                "color-x" | "color-y" => item.factor = Some(65536.0),
                // Degrees.
                "hue" => item.scale = Some([0.0, 360.0]),
                // Percent.
                _ => item.scale = Some([0.0, 100.0]),
            }
            items.push((attribute, item));
        }
        Ok(items)
    }

    fn switch(&mut self, expose: &Expose) -> Result<(), String> {
        let state = expose
            .feature("state")
            .ok_or_else(|| String::from("it has no `state` feature"))?;
        let item = self.on_off(state)?;
        for feature in &expose.features {
            if feature.name.as_deref() != Some("state") {
                self.skip(expose_name(feature), None);
            }
        }
        self.parts.push(PartDraft {
            kind: DeviceKind::OnOffPlugInUnit,
            label: label(expose),
            items: BTreeMap::from([(String::from("on-off"), item)]),
            events: None,
            from: String::from("switch (state)"),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// Takes the plug-in unit of a room thermostat's heating relay out again and returns its
    /// `on-off` item: the thermostat drives the relay itself. It is the relay only when the
    /// device became a thermostat and exposes exactly one `switch`, one without an endpoint.
    /// The order of the exposes is not fixed, so this runs after all of them are read.
    fn leave_out_relay(&mut self, exposes: &[Expose]) -> Option<ItemMapping> {
        let mut switches = exposes
            .iter()
            .filter(|expose| expose.kind.as_deref() == Some("switch") && expose.category.is_none());
        let (Some(switch), None) = (switches.next(), switches.next()) else {
            return None;
        };
        let of_an_endpoint = switch.endpoint.as_deref().is_some_and(|e| !e.is_empty());
        if of_an_endpoint
            || !self
                .parts
                .iter()
                .any(|part| part.kind == DeviceKind::Thermostat)
        {
            return None;
        }
        let at = self
            .parts
            .iter()
            .position(|part| part.kind == DeviceKind::OnOffPlugInUnit)?;
        let relay = self.parts.remove(at).items.remove("on-off")?;
        self.skip(expose_name(switch), None);
        Some(relay)
    }

    fn contact(&mut self, expose: &Expose) -> Result<(), String> {
        let property = published_property(expose)?;
        // Zigbee2MQTT publishes `true` for a closed contact, as the Boolean State cluster
        // does; `value_on` is `false` there because "on" is the open contact.
        let booleans = matches!(
            (&expose.value_on, &expose.value_off),
            (Some(Json::Bool(on)), Some(Json::Bool(off))) if on != off
        );
        if !booleans {
            return Err(String::from(
                "its values are not the booleans `true` (closed) and `false` (open)",
            ));
        }
        self.parts.push(PartDraft {
            kind: DeviceKind::ContactSensor,
            label: label(expose),
            items: BTreeMap::from([(String::from("state"), self.read(property))]),
            events: None,
            from: String::from("contact"),
            actions: Vec::new(),
        });
        Ok(())
    }

    fn occupancy(&mut self, expose: &Expose) -> Result<(), String> {
        let property = published_property(expose)?;
        let mut item = self.read(property);
        item.map = binary_map(expose, Json::from(1), Json::from(0))?;
        self.parts.push(PartDraft {
            kind: DeviceKind::OccupancySensor,
            label: label(expose),
            items: BTreeMap::from([(String::from("occupancy"), item)]),
            events: None,
            from: expose.name.clone().unwrap_or_default(),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// A cover: a `window-covering` that is told to open, close and stop through its `state`,
    /// with a lift position where it exposes `position` and a tilt position where it exposes
    /// `tilt`.
    fn cover(&mut self, expose: &Expose) -> Result<(), String> {
        const THROUGH: &str = "which open, close and stop are sent through";
        let state = expose
            .feature("state")
            .ok_or_else(|| format!("it has no `state` feature, {THROUGH}"))?;
        let property = state
            .property
            .as_deref()
            .filter(|property| !property.is_empty())
            .ok_or_else(|| String::from("its `state` names no property of the `set` message"))?;
        if !state.is_settable() {
            return Err(format!("its `state` cannot be set, {THROUGH}"));
        }
        // The words of the source, in its own spelling, for ours.
        let word = |ours: &str| {
            state
                .values
                .iter()
                .find(|value| value.eq_ignore_ascii_case(ours))
                .map(|value| (value.clone(), Json::from(ours)))
        };
        let (Some(open), Some(close)) = (word("open"), word("close")) else {
            return Err(String::from(
                "its `state` does not list the values `OPEN` and `CLOSE`",
            ));
        };
        let mut notes = Vec::new();
        let mut words = BTreeMap::from([open, close]);
        match word("stop") {
            Some(stop) => {
                words.insert(stop.0, stop.1);
            }
            None => notes.push(String::from(
                "Its `state` lists no `STOP` value: a stop from a controller is not sent on.",
            )),
        }
        let mut items = BTreeMap::from([(
            String::from("command"),
            ItemMapping {
                set: Some(self.set_topic.clone()),
                path: Some(pointer(&[property])),
                map: Some(words),
                ..ItemMapping::default()
            },
        )]);
        let mut mapped = vec![String::from("state")];
        for name in ["position", "tilt"] {
            let Some(feature) = expose.feature(name) else {
                continue;
            };
            match self.covering_position(feature) {
                Ok(item) => {
                    items.insert(name.to_owned(), item);
                    mapped.push(name.to_owned());
                }
                Err(reason) => notes.push(format!("Its {name} is not mapped: {reason}.")),
            }
        }
        if mapped
            .iter()
            .any(|name| name == "position" || name == "tilt")
        {
            notes.push(String::from(match self.invert_cover {
                Some(true) => {
                    "The cover's `invert_cover` option is set in Zigbee2MQTT: 0 is open, as in \
                     Matter, and the mapping keeps the direction. If the option is taken away, \
                     add `invert = true` to `position` and `tilt`."
                }
                Some(false) => {
                    "The cover's `invert_cover` option is not set in Zigbee2MQTT: 100 is open, \
                     and `invert = true` turns that into Matter's 0. If the option is set later, \
                     remove `invert = true` from `position` and `tilt`."
                }
                None => {
                    "The import could not read the cover's `invert_cover` option and assumes \
                     the default of Zigbee2MQTT: 100 is open, and `invert = true` turns that \
                     into Matter's 0. If the option is set for the device, remove \
                     `invert = true` from `position` and `tilt`."
                }
            }));
        }
        match self.movement(expose) {
            Some(Ok((name, item))) => {
                items.insert(String::from("moving"), item);
                mapped.push(name);
            }
            Some(Err(reason)) => notes.push(reason),
            None => {}
        }
        for feature in &expose.features {
            let name = feature.name.as_deref().unwrap_or_default();
            if !["state", "position", "tilt"].contains(&name) {
                self.skip(expose_name(feature), None);
            }
        }
        for note in notes {
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        self.parts.push(PartDraft {
            kind: DeviceKind::WindowCovering,
            label: label(expose),
            items,
            events: None,
            from: format!("cover ({})", mapped.join(", ")),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// The `moving` item of a cover, from the `motor_state` or `moving` enum exposed beside it
    /// on the same endpoint, with the name of that expose; an error is the note that says why
    /// it is not mapped. `None` when the device exposes none.
    ///
    /// The words are read without regard to case: `opening` and `up` open, `closing` and
    /// `down` close, `stopped`, `stop` and `idle` stand still. All three movements must have a
    /// word; other values are named in the note and not mapped, so that a report of one is
    /// refused instead of guessed.
    fn movement(&mut self, cover: &Expose) -> Option<Result<(String, ItemMapping), String>> {
        let endpoint = cover.endpoint.as_deref().filter(|e| !e.is_empty());
        let expose = self
            .movements
            .iter()
            .find(|candidate| candidate.endpoint.as_deref().filter(|e| !e.is_empty()) == endpoint)?
            .clone();
        let name = expose_name(&expose);
        let property = match published_property(&expose) {
            Ok(property) => property.to_owned(),
            Err(reason) => return Some(Err(format!("Its {name} is not mapped: {reason}."))),
        };
        let mut words = BTreeMap::new();
        let mut unknown = Vec::new();
        for value in &expose.values {
            match movement_word(value) {
                Some(ours) => {
                    words.insert(value.clone(), Json::from(ours));
                }
                None => unknown.push(format!("`{value}`")),
            }
        }
        let has = |ours: &str| words.values().any(|word| word == ours);
        if !(has("opening") && has("closing") && has("stopped")) {
            return Some(Err(format!(
                "Its {name} is not mapped: its values do not name opening, closing and stopped."
            )));
        }
        if !unknown.is_empty() {
            self.notes.push(format!(
                "The {name} value {} says nothing about the movement and is not mapped; a report \
                 of it is refused.",
                unknown.join(", ")
            ));
        }
        self.movements_mapped.push(property.clone());
        let item = ItemMapping {
            map: Some(words),
            ..self.read(&property)
        };
        Some(Ok((name, item)))
    }

    /// Names the `motor_state` and `moving` exposes no cover took as left out.
    fn skip_unused_movements(&mut self) {
        let unused: Vec<String> = self
            .movements
            .iter()
            .filter(|expose| {
                expose
                    .property
                    .as_ref()
                    .is_none_or(|property| !self.movements_mapped.contains(property))
            })
            .map(expose_name)
            .collect();
        for name in unused {
            self.skip(name, None);
        }
    }

    /// The `position` or `tilt` item of a cover: the exposed range scaled onto Matter's
    /// hundredths of a percent, in the direction the device's `invert_cover` option gives.
    fn covering_position(&self, feature: &Expose) -> Result<ItemMapping, String> {
        let property = published_property(feature)?;
        if !feature.is_settable() {
            return Err(String::from("it cannot be set"));
        }
        let (Some(min), Some(max)) = (feature.value_min, feature.value_max) else {
            return Err(String::from("the exposes give no value range for it"));
        };
        if min >= max {
            return Err(String::from("its value range is empty"));
        }
        let mut item = self.read_write(feature, property);
        item.scale = Some([min, max]);
        // Zigbee2MQTT counts the largest value as open unless the option reverses it; Matter
        // counts 0 as open.
        item.invert = self.invert_cover != Some(true);
        Ok(item)
    }

    /// A `climate` expose: a thermostat that reports its `local_temperature` and heats, cools
    /// or both to the setpoints it exposes.
    ///
    /// Without a local temperature or without any setpoint that can be mapped there is no
    /// thermostat to bridge, and the expose is left out with the reason. Everything else that
    /// is missing or unknown only narrows what the thermostat does, and is named in a note.
    fn climate(&mut self, expose: &Expose) -> Result<(), String> {
        let local = expose.feature("local_temperature").ok_or_else(|| {
            String::from("it exposes no `local_temperature`, which a thermostat reports")
        })?;
        let local_item = self
            .temperature(local)
            .map_err(|reason| format!("its `local_temperature` cannot be read: {reason}"))?;

        let mut notes = Vec::new();
        let mut items = BTreeMap::from([(String::from("local-temperature"), local_item)]);
        let mut mapped = vec![String::from("local_temperature")];
        let mut used = vec!["local_temperature"];
        let mut problems = Vec::new();

        // The setpoints: a radiator valve of Tuya names its heating setpoint
        // `current_heating_setpoint`.
        let mut setpoint = |ours: &str, names: &[&'static str], items: &mut BTreeMap<_, _>| {
            let Some((name, feature)) = names
                .iter()
                .find_map(|name| expose.feature(name).map(|feature| (*name, feature)))
            else {
                return false;
            };
            used.push(name);
            match self.setpoint(feature) {
                Ok((item, min, max)) => {
                    items.insert(format!("{ours}-setpoint"), item);
                    items.insert(format!("{ours}-setpoint-min"), fixed(min));
                    items.insert(format!("{ours}-setpoint-max"), fixed(max));
                    mapped.push(name.to_owned());
                    true
                }
                Err(reason) => {
                    problems.push(format!("`{name}`: {reason}"));
                    false
                }
            }
        };
        let heating = setpoint(
            "heating",
            &["occupied_heating_setpoint", "current_heating_setpoint"],
            &mut items,
        );
        let cooling = setpoint("cooling", &["occupied_cooling_setpoint"], &mut items);
        if !heating && !cooling {
            return Err(if problems.is_empty() {
                String::from(
                    "it exposes no setpoint (`occupied_heating_setpoint`, \
                     `current_heating_setpoint` or `occupied_cooling_setpoint`), which a \
                     thermostat is set through",
                )
            } else {
                format!(
                    "none of its setpoints can be mapped ({})",
                    problems.join("; ")
                )
            });
        }
        for problem in problems {
            notes.push(format!("Its setpoint {problem}; it is not mapped."));
        }

        // The dead band, which the auto mode needs.
        let dead_band = match (&self.dead_band, heating && cooling) {
            (Some(dead_band), true) => match self.dead_band_item(dead_band) {
                Ok(item) => Some(item),
                Err(reason) => {
                    notes.push(format!(
                        "Its `min_setpoint_deadband` is not mapped: {reason}."
                    ));
                    None
                }
            },
            _ => None,
        };

        // The system mode: the values the exposes list, as far as they are modes of Matter
        // that the setpoints allow.
        let mut mode_item = None;
        if let Some(feature) = expose.feature("system_mode") {
            used.push("system_mode");
            match self.system_mode(feature, heating, cooling, dead_band.is_some()) {
                Ok((item, left_out)) => {
                    mode_item = Some(item);
                    mapped.push(String::from("system_mode"));
                    notes.extend(left_out);
                }
                Err(reason) => notes.push(format!("Its `system_mode` is not mapped: {reason}.")),
            }
        }
        let auto = mode_item.as_ref().is_some_and(|item| {
            item.map
                .as_ref()
                .is_some_and(|map| map.values().any(|word| word == attributes::MODE_AUTO))
        });
        let mode_item = match (mode_item, heating, cooling) {
            (Some(item), _, _) => item,
            // A thermostat that only heats, or only cools, and has no mode to say so.
            (None, true, false) | (None, false, true) => {
                let word = if heating {
                    attributes::MODE_HEAT
                } else {
                    attributes::MODE_COOL
                };
                notes.push(format!(
                    "The device has no system mode that is mapped: the thermostat is always \
                     shown in the mode `{word}`, the one thing it does, and a controller \
                     cannot switch it."
                ));
                ItemMapping {
                    value: Some(Json::from(word)),
                    ..ItemMapping::default()
                }
            }
            (None, _, _) => {
                return Err(String::from(
                    "it heats and cools and has no `system_mode` that can be mapped, which \
                     says which of the two it does",
                ));
            }
        };
        items.insert(String::from(attributes::SYSTEM_MODE), mode_item);
        if auto && let Some(item) = dead_band {
            items.insert(String::from(attributes::DEAD_BAND), item);
            mapped.push(String::from("min_setpoint_deadband"));
            // Whichever of the two exposes the list names first.
            self.dead_band_mapped = true;
            self.not_mapped
                .retain(|(name, _)| name != "min_setpoint_deadband");
            notes.push(String::from(
                "The auto mode keeps the cooling setpoint at least the device's \
                 `min_setpoint_deadband` above the heating setpoint. The thermostat is \
                 unreachable until Zigbee2MQTT has published that value.",
            ));
        }

        // What the thermostat does right now.
        if let Some(feature) = expose.feature("running_state") {
            used.push("running_state");
            match self.running_state(feature) {
                Ok((item, left_out)) => {
                    items.insert(String::from("running-state"), item);
                    mapped.push(String::from("running_state"));
                    notes.extend(left_out);
                }
                Err(reason) => {
                    notes.push(format!("Its `running_state` is not mapped: {reason}."));
                }
            }
        }

        for feature in &expose.features {
            let name = feature.name.as_deref().unwrap_or_default();
            if !used.contains(&name) {
                self.skip(expose_name(feature), None);
            }
        }
        for note in notes {
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        self.parts.push(PartDraft {
            kind: DeviceKind::Thermostat,
            label: label(expose),
            items,
            events: None,
            from: format!("climate ({})", mapped.join(", ")),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// An item that reads a temperature in degrees Celsius as hundredths of a degree.
    fn temperature(&self, feature: &Expose) -> Result<ItemMapping, String> {
        let property = published_property(feature)?;
        check_celsius(feature)?;
        let mut item = self.read(property);
        item.factor = Some(100.0);
        Ok(item)
    }

    /// The item of a setpoint and its limits in hundredths of a degree, from the range the
    /// expose gives. A setpoint that cannot be set, or whose range is not known, is no
    /// setpoint a controller could use.
    fn setpoint(&self, feature: &Expose) -> Result<(ItemMapping, f64, f64), String> {
        let property = published_property(feature)?;
        if !feature.is_settable() {
            return Err(String::from("cannot be set"));
        }
        check_celsius(feature)?;
        let (Some(min), Some(max)) = (feature.value_min, feature.value_max) else {
            return Err(String::from(
                "has no value range in the exposes, which its limits are taken from",
            ));
        };
        let (min, max) = ((min * 100.0).round(), (max * 100.0).round());
        let valid = |limit: f64| (-27315.0..=32767.0).contains(&limit);
        if !(valid(min) && valid(max) && min < max) {
            return Err(String::from(
                "has a value range that is no range of temperatures",
            ));
        }
        let mut item = self.read_write(feature, property);
        item.factor = Some(100.0);
        Ok((item, min, max))
    }

    /// The `dead-band` item: the device's `min_setpoint_deadband` in degrees as tenths.
    fn dead_band_item(&self, feature: &Expose) -> Result<ItemMapping, String> {
        let property = published_property(feature)?;
        check_celsius(feature)?;
        let mut item = self.read(property);
        item.factor = Some(10.0);
        Ok(item)
    }

    /// The `system-mode` item with the modes of the expose that are mapped, and a note for
    /// those that are not.
    fn system_mode(
        &self,
        feature: &Expose,
        heating: bool,
        cooling: bool,
        dead_band: bool,
    ) -> Result<(ItemMapping, Vec<String>), String> {
        let property = published_property(feature)?;
        if !feature.is_settable() {
            return Err(String::from("it cannot be set"));
        }
        let mut words = BTreeMap::new();
        let mut unknown = Vec::new();
        let mut notes = Vec::new();
        for value in distinct(&feature.values) {
            let lower = value.to_ascii_lowercase();
            let (word, fits, missing) = match lower.as_str() {
                attributes::MODE_OFF => (attributes::MODE_OFF, true, ""),
                attributes::MODE_HEAT => (
                    attributes::MODE_HEAT,
                    heating,
                    "the device has no heating setpoint that is mapped",
                ),
                attributes::MODE_COOL => (
                    attributes::MODE_COOL,
                    cooling,
                    "the device has no cooling setpoint that is mapped",
                ),
                attributes::MODE_AUTO if !(heating && cooling) => (
                    attributes::MODE_AUTO,
                    false,
                    "the auto mode of Matter switches between heating and cooling, and the \
                     device has one setpoint; on such a device the word usually means that it \
                     follows its schedule, which Matter has no mode for",
                ),
                attributes::MODE_AUTO => (
                    attributes::MODE_AUTO,
                    dead_band,
                    "the auto mode of Matter needs the least distance between the two \
                     setpoints, and the device exposes no `min_setpoint_deadband` that can be \
                     read; add `dead-band` and the mode by hand where the distance is known",
                ),
                _ => {
                    unknown.push(format!("`{}`", printable(value, 40)));
                    continue;
                }
            };
            if fits {
                words.insert(value.clone(), Json::from(word));
            } else {
                notes.push(format!(
                    "Its system mode `{}` is not mapped: {missing}.",
                    printable(value, 40)
                ));
            }
        }
        if !unknown.is_empty() {
            notes.push(format!(
                "System modes that are not mapped: {} (Matter modes the bridge does not \
                 serve, or no modes of Matter at all). While the device is in one of them \
                 the thermostat shows the last mode that is mapped.",
                list(&unknown, 12)
            ));
        }
        if words.is_empty() {
            let mut reason = String::from("none of its values is a mode that can be mapped");
            for note in &notes {
                reason.push_str("; ");
                reason.push_str(note.trim_end_matches('.'));
            }
            return Err(reason);
        }
        let mut item = self.read_write(feature, property);
        item.map = Some(words);
        Ok((item, notes))
    }

    /// The `running-state` item: `idle`, `heat` and `cool` as the expose lists them.
    fn running_state(&self, feature: &Expose) -> Result<(ItemMapping, Vec<String>), String> {
        let property = published_property(feature)?;
        let mut words = BTreeMap::new();
        let mut unknown = Vec::new();
        for value in distinct(&feature.values) {
            let word = match value.to_ascii_lowercase().as_str() {
                "idle" => "idle",
                "heat" => "heating",
                "cool" => "cooling",
                _ => {
                    unknown.push(format!("`{}`", printable(value, 40)));
                    continue;
                }
            };
            words.insert(value.clone(), Json::from(word));
        }
        if words.is_empty() {
            return Err(String::from(
                "it lists none of the values `idle`, `heat` and `cool`",
            ));
        }
        let mut notes = Vec::new();
        if !unknown.is_empty() {
            notes.push(format!(
                "Running states that are not mapped: {}. While the device is in one of them \
                 the thermostat shows the last state that is mapped.",
                list(&unknown, 12)
            ));
        }
        let mut item = self.read(property);
        item.map = Some(words);
        Ok((item, notes))
    }

    /// The buttons of an `action` expose: one `generic-switch` part each, all reading the
    /// action value of the device's state message.
    fn action(&mut self, expose: &Expose) -> Result<(), String> {
        let property = published_property(expose)?;
        if expose.values.is_empty() {
            return Err(String::from(
                "the exposes list no action values, which the buttons are made from",
            ));
        }
        let (buttons, left_out, dimmers) = buttons(&expose.values);
        let (no_action, left_out): (Vec<String>, Vec<String>) = left_out
            .into_iter()
            .partition(|value| value.eq_ignore_ascii_case("none"));
        if buttons.is_empty() {
            return Err(String::from(
                "none of its action values can be the press of a button",
            ));
        }
        if self.parts.len() + buttons.len() > MAX_PARTS {
            return Err(format!(
                "its action values make {} buttons, and a device has at most {MAX_PARTS} parts",
                buttons.len()
            ));
        }
        if !no_action.is_empty() {
            let names: Vec<String> = no_action.iter().map(|value| format!("`{value}`")).collect();
            self.notes.push(format!(
                "Action values that are not mapped: {} (Zigbee2MQTT's \"no action\", no button).",
                list(&names, 12)
            ));
        }
        if !left_out.is_empty() {
            let names: Vec<String> = left_out
                .iter()
                .map(|value| format!("`{}`", printable(value, 40)))
                .collect();
            self.notes.push(format!(
                "Action values that are not mapped: {} (a release without a hold or long press \
                 of its button, or a value that cannot be a label).",
                list(&names, 12)
            ));
        }
        if !dimmers.is_empty() {
            let names: Vec<String> = dimmers
                .iter()
                .map(|value| format!("`{}`", printable(value, 40)))
                .collect();
            self.notes.push(format!(
                "Dimmer values that belong to no button: {} (no single button could be told \
                 whose up or down they are).",
                list(&names, 12)
            ));
        }
        for button in buttons {
            let names: Vec<String> = button
                .actions
                .iter()
                .map(|(value, _)| printable(value, 40))
                .collect();
            self.parts.push(PartDraft {
                kind: DeviceKind::GenericSwitch,
                label: Some(button.label),
                items: BTreeMap::new(),
                events: Some(EventsMapping {
                    item: None,
                    status: Some(self.status_topic.clone()),
                    path: Some(pointer(&[property])),
                    map: button
                        .actions
                        .iter()
                        .map(|(value, event)| (value.clone(), event.name()))
                        .collect(),
                }),
                from: format!("action ({})", list(&names, 12)),
                actions: button.actions.into_iter().map(|(value, _)| value).collect(),
            });
        }
        Ok(())
    }

    /// A measurement: the unit decides the factor to the Matter unit.
    fn measurement(
        &mut self,
        expose: &Expose,
        kind: DeviceKind,
        attribute: &str,
    ) -> Result<(), String> {
        let property = published_property(expose)?;
        let unit = expose.unit.as_deref();
        let factor = match (kind, unit) {
            // Hundredths of a degree Celsius; hundredths of a percent.
            (DeviceKind::TemperatureSensor, Some("°C"))
            | (DeviceKind::HumiditySensor, Some("%")) => Some(100.0),
            // Tenths of a kilopascal, which a hectopascal is. The raw illuminance of Zigbee is
            // `10000 * log10(lux) + 1`, as in Matter, and has no unit.
            (DeviceKind::PressureSensor, Some("hPa")) | (DeviceKind::LightSensor, None) => None,
            (DeviceKind::PressureSensor, Some("kPa")) => Some(10.0),
            (_, Some(unit)) => {
                return Err(format!(
                    "its unit `{}` is not one the import converts",
                    printable(unit, 16)
                ));
            }
            (_, None) => return Err(String::from("the exposes give no unit for it")),
        };
        let mut item = self.read(property);
        item.factor = factor;
        self.parts.push(PartDraft {
            kind,
            label: label(expose),
            items: BTreeMap::from([(attribute.to_owned(), item)]),
            events: None,
            from: expose.name.clone().unwrap_or_default(),
            actions: Vec::new(),
        });
        Ok(())
    }

    /// The reason for a device none of whose exposes is mapped.
    fn nothing_mapped(&self) -> String {
        if self.not_mapped.is_empty() {
            return String::from("it exposes nothing");
        }
        let mut names = Vec::new();
        let mut reasons = Vec::new();
        for (name, reason) in &self.not_mapped {
            names.push(format!("`{}`", printable(name, 40)));
            if let Some(reason) = reason {
                reasons.push(format!("`{}`: {reason}", printable(name, 40)));
            }
        }
        let mut text = format!(
            "none of its exposes maps to a supported device kind ({})",
            list(&names, 12)
        );
        if !reasons.is_empty() {
            text.push_str("; ");
            text.push_str(&reasons.join("; "));
        }
        text
    }
}

/// An item with a fixed value.
fn fixed(value: f64) -> ItemMapping {
    ItemMapping {
        value: Some(payload::number(value)),
        ..ItemMapping::default()
    }
}

/// Whether an expose says whether a cover moves: an enum `motor_state` or `moving` that is no
/// setting or diagnostic.
fn is_movement(expose: &Expose) -> bool {
    expose.kind.as_deref() == Some("enum")
        && matches!(expose.name.as_deref(), Some("motor_state" | "moving"))
        && expose.category.is_none()
}

/// The movement of a covering a word of `motor_state` or `moving` names, in the words of the
/// `moving` item.
fn movement_word(value: &str) -> Option<&'static str> {
    let value = value.to_ascii_lowercase();
    match value.as_str() {
        "opening" | "up" => Some("opening"),
        "closing" | "down" => Some("closing"),
        "stopped" | "stop" | "idle" => Some("stopped"),
        _ => None,
    }
}

/// Whether an expose is the dead band of a thermostat: the numeric `min_setpoint_deadband`.
fn is_dead_band(expose: &Expose) -> bool {
    expose.kind.as_deref() == Some("numeric")
        && expose.name.as_deref() == Some("min_setpoint_deadband")
}

/// A temperature the import converts is in degrees Celsius, and says so.
fn check_celsius(feature: &Expose) -> Result<(), String> {
    match feature.unit.as_deref() {
        Some("°C") => Ok(()),
        Some(unit) => Err(format!(
            "its unit `{}` is not one the import converts",
            printable(unit, 16)
        )),
        None => Err(String::from("the exposes give no unit for it")),
    }
}

/// The values of an enum that can be keys of a `map`: not empty, without control characters
/// or surrounding whitespace, and each once (keys are matched case-insensitively).
fn distinct(values: &[String]) -> Vec<&String> {
    let mut seen: Vec<&String> = Vec::new();
    for value in values {
        if value.is_empty()
            || value.trim() != value
            || value.chars().any(char::is_control)
            || seen.iter().any(|known| known.eq_ignore_ascii_case(value))
        {
            continue;
        }
        seen.push(value);
    }
    seen
}

/// One button of a device: its label and the action values that are its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Button {
    /// The label of its part: the button's name in the action values, `button` for the one
    /// button of a device whose values name none, or the command.
    pub(super) label: String,
    /// The action values of the button with their events, in the order of the exposes.
    pub(super) actions: Vec<(String, SwitchEvent)>,
}

/// The label of a button whose action values carry no name (`single`, `hold`).
const UNNAMED_BUTTON: &str = "button";

/// The gestures an action value can name, with their events. A longer word comes before the
/// words it ends or starts with, so that `long_release` is not read as a `release` of the
/// button `long`.
const GESTURES: [(&str, SwitchEvent); 16] = [
    ("longpress_release", SwitchEvent::LongRelease),
    ("long_release", SwitchEvent::LongRelease),
    ("hold_released", SwitchEvent::LongRelease),
    ("hold_release", SwitchEvent::LongRelease),
    ("press_released", SwitchEvent::Press),
    ("press_release", SwitchEvent::Press),
    ("quadruple", SwitchEvent::MultiPress(4)),
    ("release", SwitchEvent::LongRelease),
    ("single", SwitchEvent::Press),
    ("double", SwitchEvent::MultiPress(2)),
    ("triple", SwitchEvent::MultiPress(3)),
    ("hold", SwitchEvent::LongPress),
    ("longpress", SwitchEvent::LongPress),
    ("long", SwitchEvent::LongPress),
    ("press", SwitchEvent::Press),
    ("click", SwitchEvent::Press),
];

/// What an action value is: a gesture on a button, with the button's name (empty when the
/// value is the gesture alone) and the gesture's word, or `None` for a command.
///
/// The gesture is a word of its own, joined to the name with `_`: after it (`1_single`,
/// `button_2_double`) or before it (`single_left`).
fn gesture(value: &str) -> Option<(&str, SwitchEvent, &'static str)> {
    // ASCII lower case keeps every byte offset.
    let lower = value.to_ascii_lowercase();
    for (word, event) in GESTURES {
        if lower == word {
            return Some(("", event, word));
        }
    }
    for (word, event) in GESTURES {
        if let Some(name) = lower
            .strip_suffix(word)
            .and_then(|name| name.strip_suffix('_'))
            && !name.is_empty()
            // `long_press` is the button `press` held, not the button `long` pressed.
            && !GESTURES.iter().any(|(known, _)| *known == name)
        {
            return Some((&value[..name.len()], event, word));
        }
    }
    for (word, event) in GESTURES {
        if let Some(name) = lower
            .strip_prefix(word)
            .and_then(|name| name.strip_prefix('_'))
            && !name.is_empty()
        {
            return Some((&value[value.len() - name.len()..], event, word));
        }
    }
    None
}

/// The word of a gesture that is a plain release.
const PLAIN_RELEASE: &str = "release";

/// The words of the gestures that end a long press for certain.
const LONG_RELEASES: [&str; 4] = [
    "longpress_release",
    "long_release",
    "hold_release",
    "hold_released",
];

/// What a dimmer value of a remote does to the button it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dimming {
    /// `<stem>_move_up`: the up button is held.
    Up,
    /// `<stem>_move_down`: the down button is held.
    Down,
    /// `<stem>_move`, a movement without a direction: no button can be told.
    Undirected,
    /// `<stem>_stop`: whatever is held is released.
    Stop,
}

/// A dimmer value: the stem (`brightness`, `color_temperature`) and what it does. The stem
/// must not be empty, so a bare `stop` stays a command.
fn dimmer(value: &str) -> Option<(String, Dimming)> {
    let lower = value.to_ascii_lowercase();
    for (suffix, dimming) in [
        ("_move_up", Dimming::Up),
        ("_move_down", Dimming::Down),
        ("_move", Dimming::Undirected),
        ("_stop", Dimming::Stop),
    ] {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return Some((stem.to_owned(), dimming));
        }
    }
    None
}

/// The words of a button's label that make it the up or the down button of a dimmer.
const UP_WORDS: [&str; 5] = ["up", "on", "plus", "increase", "brighter"];
const DOWN_WORDS: [&str; 5] = ["down", "off", "minus", "decrease", "dimmer"];

/// The button a movement belongs to, as an index into `buttons`, or `None` when no single one
/// can be told. The first rule that finds buttons decides, and it must find exactly one:
///
/// 1. a button whose label starts with `<stem>_up` or `<stem>_down` (`brightness_up_click`
///    for `brightness_move_up`: its press values share the stem);
/// 2. a button whose label is one of the up words (`up`, `on`, `plus`, `increase`,
///    `brighter`) or down words (`down`, `off`, `minus`, `decrease`, `dimmer`);
/// 3. a button whose label has such a word among its words (`arrow_up_click`, `button_on`).
///
/// A button that already has a long press of its own is never the target: the remote reports
/// the hold there, and a second long press would be a guess.
fn dimmer_target(buttons: &[Button], stem: &str, up: bool) -> Option<usize> {
    let (direction, words) = if up {
        ("up", UP_WORDS)
    } else {
        ("down", DOWN_WORDS)
    };
    let eligible = |button: &Button| {
        !button
            .actions
            .iter()
            .any(|(_, event)| *event == SwitchEvent::LongPress)
    };
    let label = |button: &Button| button.label.to_ascii_lowercase();
    let words_of = |text: &str| -> Vec<String> {
        text.split(|c: char| c == '_' || c == '-' || c.is_whitespace())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let prefix = format!("{stem}_{direction}");
    let rules: [&dyn Fn(&Button) -> bool; 3] = [
        &|button| label(button).starts_with(&prefix),
        &|button| words.contains(&label(button).as_str()),
        &|button| {
            words_of(&label(button))
                .iter()
                .any(|word| words.contains(&word.as_str()))
        },
    ];
    for rule in rules {
        let found: Vec<usize> = buttons
            .iter()
            .enumerate()
            .filter(|(_, button)| eligible(button) && rule(button))
            .map(|(index, _)| index)
            .collect();
        match found.as_slice() {
            [] => {}
            [only] => return Some(*only),
            _ => return None,
        }
    }
    None
}

/// Attaches the dimmer values to the buttons they belong to, and returns the ones that belong
/// to none.
///
/// A `<stem>_move_up` or `<stem>_move_down` is a long press of its button. A `<stem>_stop` is
/// the long release of every button that got a movement of the same stem; the source sends one
/// stop for both directions, so the value is in the table of each, and the one that is held
/// reports the release (a button that is not held reports nothing). A stop without a movement
/// of its stem, and a movement without a direction, belong to no button.
fn attach_dimmers(buttons: &mut [Button], dimmers: Vec<(String, String, Dimming)>) -> Vec<String> {
    let mut unmatched = Vec::new();
    let mut moved: Vec<(String, usize)> = Vec::new();
    for (value, stem, dimming) in &dimmers {
        let up = match dimming {
            Dimming::Up => true,
            Dimming::Down => false,
            Dimming::Undirected | Dimming::Stop => continue,
        };
        match dimmer_target(buttons, stem, up) {
            Some(index) => {
                buttons[index]
                    .actions
                    .push((value.clone(), SwitchEvent::LongPress));
                moved.push((stem.clone(), index));
            }
            None => unmatched.push(value.clone()),
        }
    }
    for (value, stem, dimming) in dimmers {
        match dimming {
            Dimming::Undirected => unmatched.push(value),
            Dimming::Stop => {
                let mut released = false;
                for (_, index) in moved.iter().filter(|(moved_stem, _)| *moved_stem == stem) {
                    buttons[*index]
                        .actions
                        .push((value.clone(), SwitchEvent::LongRelease));
                    released = true;
                }
                if !released {
                    unmatched.push(value);
                }
            }
            Dimming::Up | Dimming::Down => {}
        }
    }
    unmatched
}

/// Groups the action values of a device into buttons, in the order in which the values name
/// them, and returns the values that are left out.
///
/// - A value that is a gesture belongs to the button it names; the gestures of one button
///   make one part.
/// - A dimmer value (`<stem>_move_up`, `<stem>_move_down`, `<stem>_stop`, `<stem>_move`) is no
///   button: it joins the button it belongs to ([`attach_dimmers`]), or is returned as the
///   third list, the dimmer values without a button.
/// - Every other value is a command (`on`, `arrow_left_click`) and is a button of its own with
///   a single press.
/// - A release is the end of a long press, unless the button also has a release of its own for
///   the long press (`long_release`, `hold_release`, `longpress_release`): then the plain
///   `release` is the end of a short press, a `press`.
/// - A release is the end of a long press. A button whose values have a release but no hold
///   or long press cannot report it, so the release is left out; so is a value that is empty,
///   listed before (values are matched case-insensitively) or not printable.
pub(super) fn buttons(values: &[String]) -> (Vec<Button>, Vec<String>, Vec<String>) {
    let mut buttons: Vec<(String, Button)> = Vec::new();
    let mut left_out = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    // The plain releases (button key, value) and the buttons with a release of their own for
    // the long press.
    let mut plain_releases: Vec<(String, String)> = Vec::new();
    let mut long_released: Vec<String> = Vec::new();
    let mut dimmers: Vec<(String, String, Dimming)> = Vec::new();
    for value in values {
        let text = value.trim();
        if text.is_empty() || seen.iter().any(|known| known.eq_ignore_ascii_case(text)) {
            continue;
        }
        seen.push(text);
        if value.chars().any(char::is_control) || text != value {
            left_out.push(value.clone());
            continue;
        }
        // Zigbee2MQTT's "no action": no button.
        if text.eq_ignore_ascii_case("none") {
            left_out.push(value.clone());
            continue;
        }
        if let Some((stem, dimming)) = dimmer(value) {
            dimmers.push((value.clone(), stem, dimming));
            continue;
        }
        // The key keeps a command apart from a button that happens to have its name.
        let (key, label, event, word) = match gesture(value) {
            Some(("", event, word)) => (String::from("button:"), UNNAMED_BUTTON, event, word),
            Some((name, event, word)) => (
                format!("button:{}", name.to_ascii_lowercase()),
                name,
                event,
                word,
            ),
            None => (
                format!("command:{}", value.to_ascii_lowercase()),
                value.as_str(),
                SwitchEvent::Press,
                "",
            ),
        };
        let action = (value.clone(), event);
        if word == PLAIN_RELEASE {
            plain_releases.push((key.clone(), value.clone()));
        } else if LONG_RELEASES.contains(&word) {
            long_released.push(key.clone());
        }
        match buttons.iter_mut().find(|(known, _)| *known == key) {
            Some((_, button)) => button.actions.push(action),
            None => buttons.push((
                key,
                Button {
                    label: shorten(label).0,
                    actions: vec![action],
                },
            )),
        }
    }
    // A plain release next to a release of its own for the long press is the end of a short
    // press: this is a device that reports a short press only as its release.
    for (key, value) in &plain_releases {
        if !long_released.contains(key) {
            continue;
        }
        if let Some((_, button)) = buttons.iter_mut().find(|(known, _)| known == key) {
            for (action, event) in &mut button.actions {
                if action == value {
                    *event = SwitchEvent::Press;
                }
            }
        }
    }
    let mut kept = Vec::new();
    for (_, mut button) in buttons {
        let held = button
            .actions
            .iter()
            .any(|(_, event)| *event == SwitchEvent::LongPress);
        if !held {
            button.actions.retain(|(value, event)| {
                let release = *event == SwitchEvent::LongRelease;
                if release {
                    left_out.push(value.clone());
                }
                !release
            });
        }
        if !button.actions.is_empty() && !button.label.is_empty() {
            kept.push(button);
        }
    }
    let unmatched = attach_dimmers(&mut kept, dimmers);
    (kept, left_out, unmatched)
}

/// The key of a published value in the state message, or why the expose cannot be read.
fn published_property(expose: &Expose) -> Result<&str, String> {
    let property = expose
        .property
        .as_deref()
        .filter(|property| !property.is_empty())
        .ok_or_else(|| String::from("it names no property of the state message"))?;
    if !expose.is_published() {
        return Err(String::from(
            "Zigbee2MQTT does not publish it in the device's state",
        ));
    }
    Ok(property)
}

/// The `map` of a binary expose: `value_on` to `on`, `value_off` to `off`. No map when the
/// values are the booleans `true` and `false`, which the adapter reads as they are.
fn binary_map(
    expose: &Expose,
    on: Json,
    off: Json,
) -> Result<Option<BTreeMap<String, Json>>, String> {
    let (Some(value_on), Some(value_off)) = (&expose.value_on, &expose.value_off) else {
        return Err(String::from(
            "the exposes do not give its on and off values",
        ));
    };
    if (value_on, value_off) == (&Json::Bool(true), &Json::Bool(false)) {
        return Ok(None);
    }
    let texts = (
        payload::scalar_text(value_on).filter(|text| !text.is_empty()),
        payload::scalar_text(value_off).filter(|text| !text.is_empty()),
    );
    match texts {
        // The adapter matches the keys without regard to case.
        (Some(on_text), Some(off_text)) if !on_text.eq_ignore_ascii_case(&off_text) => {
            Ok(Some(BTreeMap::from([(on_text, on), (off_text, off)])))
        }
        _ => Err(String::from(
            "its on and off values are not two different plain values",
        )),
    }
}

/// A JSON pointer to a value below the given keys (RFC 6901).
fn pointer(keys: &[&str]) -> String {
    keys.iter()
        .map(|key| format!("/{}", key.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// The label of a part: the endpoint of its expose, when it has one that fits a label.
fn label(expose: &Expose) -> Option<String> {
    expose
        .endpoint
        .as_deref()
        .filter(|endpoint| {
            !endpoint.is_empty()
                && endpoint.len() <= MAX_LABEL_BYTES
                && !endpoint.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

/// How the lists name an expose: its name (or property, or type), with its endpoint.
fn expose_name(expose: &Expose) -> String {
    let specific = matches!(
        expose.kind.as_deref(),
        Some("light" | "switch" | "cover" | "climate" | "lock" | "fan")
    );
    let name = if specific {
        expose.kind.as_deref()
    } else {
        expose
            .name
            .as_deref()
            .or(expose.property.as_deref())
            .or(expose.kind.as_deref())
    }
    .filter(|name| !name.is_empty())
    .unwrap_or("?");
    match expose.endpoint.as_deref().filter(|e| !e.is_empty()) {
        Some(endpoint) if specific => format!("{name} {endpoint}"),
        _ => name.to_owned(),
    }
}

/// The friendly name as a label: cut at a character boundary when longer than a label may be.
fn shorten(name: &str) -> (String, bool) {
    if name.len() <= MAX_LABEL_BYTES {
        return (name.to_owned(), false);
    }
    let mut end = MAX_LABEL_BYTES;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    (name[..end].trim_end().to_owned(), true)
}

/// Vendor, model and description in one line.
fn model_text(definition: &super::parse::Definition) -> String {
    let mut text = [&definition.vendor, &definition.model]
        .into_iter()
        .flatten()
        .map(|part| printable(part, 60))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(description) = definition
        .description
        .as_deref()
        .map(|description| printable(description, 100))
        .filter(|description| !description.is_empty())
    {
        if !text.is_empty() {
            text.push_str(", ");
        }
        text.push_str(&description);
    }
    text
}

/// Text from the device list for a comment or a report line: one line, control characters
/// replaced, at most `max` characters.
pub(super) fn printable(text: &str, max: usize) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        let mut cut: String = clean.chars().take(max).collect();
        cut.push('…');
        cut
    }
}

/// A name in quotes, printable.
pub(super) fn quoted(text: &str) -> String {
    format!("\"{}\"", printable(text, 80))
}

/// The first `max` items joined with commas, and how many more there are.
pub(super) fn list(items: &[String], max: usize) -> String {
    let mut text = items
        .iter()
        .take(max)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > max {
        text.push_str(&format!(" and {} more", items.len() - max));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::z2m::parse::parse_device_list;

    /// A device with one `enum` expose of the given name and category.
    fn device_with(name: &str, category: Option<&str>) -> Vec<Device> {
        let mut expose = serde_json::json!({
            "type": "enum",
            "name": name,
            "property": name,
            "access": 1,
            "values": ["single", "double"],
        });
        if let Some(category) = category {
            expose["category"] = category.into();
        }
        let list = serde_json::json!([{
            "ieee_address": "0x00000000000000a1",
            "friendly_name": "device-1",
            "type": "EndDevice",
            "supported": true,
            "interview_completed": true,
            "definition": { "model": "X", "vendor": "Y", "exposes": [expose] },
        }]);
        parse_device_list(list.to_string().as_bytes()).expect("a device list")
    }

    const OPTIONS: ImportOptions<'static> = ImportOptions {
        base_topic: "zigbee2mqtt",
        adapter: "home",
        availability: crate::z2m::AvailabilitySetting::Enabled,
        layout: matter_rs_bridge::Layout::Composed,
    };

    #[test]
    fn a_categorised_expose_other_than_the_action_stays_skipped() {
        let devices = device_with("operation_mode", Some("config"));
        assert!(
            !matches!(map_device(&devices[0], &OPTIONS), Mapped::Imported(_)),
            "a config expose must not be mapped"
        );
    }

    #[test]
    fn the_action_expose_maps_whatever_its_category() {
        for category in [None, Some("diagnostic"), Some("config")] {
            let devices = device_with("action", category);
            assert!(
                matches!(map_device(&devices[0], &OPTIONS), Mapped::Imported(_)),
                "{category:?}"
            );
        }
    }
}
