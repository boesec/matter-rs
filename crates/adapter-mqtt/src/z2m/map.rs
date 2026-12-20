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
//! | `switch` with `state` | `on-off-plug-in-unit` | `on-off` as for a light |
//! | binary `contact` | `contact-sensor` | `state`, the boolean as it is (true is closed) |
//! | binary `occupancy` or `presence` | `occupancy-sensor` | `occupancy` |
//! | numeric `temperature` in °C | `temperature-sensor` | `temperature`: `factor` 100 |
//! | numeric `humidity` in % | `humidity-sensor` | `humidity`: `factor` 100 |
//! | numeric `pressure` in hPa or kPa | `pressure-sensor` | `pressure`: as it is for hPa, `factor` 10 for kPa |
//! | numeric `illuminance_raw` | `light-sensor` | `illuminance`, the raw Zigbee value, which is the Matter value |
//!
//! Reachability comes from the two topics `Zigbee2MQTT` has for it: `<base>/bridge/state` for
//! the instance (the mapping's `source_availability`) and `<base>/<friendly name>/availability`
//! for the device (its `availability`), both read as `online` and `offline`, plain or in the
//! JSON object `{"state": ...}`. `Zigbee2MQTT` publishes the second only with its availability
//! feature on; when the import knows that it is off, the mapping has the first only.
//!
//! A device with several of these becomes a composed device with one part each. Everything
//! else is left out and named: nothing is guessed, and a value the exposes do not give (a
//! range, a unit) is never filled in.

use std::collections::BTreeMap;

use matter_rs_bridge::{DeviceKey, DeviceKind};
use serde_json::Value as Json;

use super::info::AvailabilitySetting;
use super::parse::{Device, Expose};
use crate::config::check_topic_level;
use crate::mapping::{
    self, AvailabilityMapping, DeviceDefinition, ItemMapping, Mapping, PartDefinition, PartMapping,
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
    /// The mapping.
    pub mapping: Mapping,
    /// Vendor, model and description as `Zigbee2MQTT` gives them, for the comment.
    pub model: String,
    /// The exposes that are not mapped, by name.
    pub not_mapped: Vec<String>,
    /// What else the reader of the file should know, one sentence each.
    pub notes: Vec<String>,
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
            key: DeviceKey::new(self.id.as_str()).expect("an imported id is a valid device key"),
            name: self.name.clone(),
            parts: self
                .parts
                .iter()
                .map(|part| PartDefinition {
                    kind: part.kind,
                    label: part.label.clone(),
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

    let mut walk = Walk::new(options.base_topic, &friendly_name);
    for expose in &definition.exposes {
        walk.expose(expose);
    }
    if walk.parts.is_empty() {
        return refuse(walk.nothing_mapped());
    }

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
    for draft in walk.parts {
        parts.push(ImportedPart {
            kind: draft.kind,
            label: if composed { draft.label } else { None },
            from: draft.from,
        });
        if composed {
            part_mappings.push(PartMapping {
                prefix: None,
                items: draft.items,
                events: None,
            });
        } else {
            items = draft.items;
        }
    }
    let imported = ImportedDevice {
        mapping: Mapping {
            source: format!("{}/{ieee_address}", options.base_topic),
            online: None,
            source_availability: Some(availability(bridge_state_topic(options.base_topic))),
            availability: (options.availability != AvailabilitySetting::Disabled)
                .then(|| availability(availability_topic(options.base_topic, &friendly_name))),
            items,
            events: None,
            parts: part_mappings,
        },
        id,
        ieee_address,
        friendly_name,
        name,
        parts,
        model: model_text(definition),
        not_mapped: walk
            .not_mapped
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
        notes: walk.notes,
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
    from: String,
}

/// Collects the parts, the exposes left out and the notes of one device.
struct Walk {
    status_topic: String,
    set_topic: String,
    parts: Vec<PartDraft>,
    /// The exposes left out, each with the reason when there is one worth telling.
    not_mapped: Vec<(String, Option<String>)>,
    notes: Vec<String>,
}

impl Walk {
    fn new(base_topic: &str, friendly_name: &str) -> Self {
        Self {
            status_topic: format!("{base_topic}/{friendly_name}"),
            set_topic: format!("{base_topic}/{friendly_name}/set"),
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
        if expose.category.is_some() {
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
            ("enum", "action") => Err(String::from(
                "button actions are events, and the MQTT adapter does not support the \
                 `generic-switch` kind yet",
            )),
            ("cover" | "climate" | "lock" | "fan", _) => {
                Err(format!("there is no device kind for a {kind} yet"))
            }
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
            from: format!("light ({})", mapped.join(", ")),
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
            from: String::from("switch (state)"),
        });
        Ok(())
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
            from: String::from("contact"),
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
            from: expose.name.clone().unwrap_or_default(),
        });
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
            from: expose.name.clone().unwrap_or_default(),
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
