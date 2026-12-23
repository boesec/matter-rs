//! The device list `Zigbee2MQTT` publishes on `<base>/bridge/devices`, read tolerantly.
//!
//! The payload is a JSON array with one object per device. Every field is optional here: a
//! field that is missing or has another type than expected is read as absent, an unknown field
//! is ignored, and an entry that is no object is kept as an entry without any field, so that
//! the import can report it. Only a payload that is no JSON array at all is an error.

use core::fmt;

use serde_json::Value as Json;

/// How deep the `features` of an expose are followed. `Zigbee2MQTT` nests two levels (a light
/// with a colour composite); anything deeper is ignored.
const MAX_FEATURE_DEPTH: usize = 4;

/// How many values of an `enum` expose are read. Remotes list a few dozen actions; a list
/// that is far longer is not one the import can turn into buttons.
const MAX_ENUM_VALUES: usize = 256;

/// Why a payload is no device list.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListError {
    /// The payload is not JSON.
    NotJson,
    /// The payload is JSON, but not an array.
    NotAnArray,
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotJson => "the payload is not JSON",
            Self::NotAnArray => "the payload is not a JSON array of devices",
        })
    }
}

impl core::error::Error for ListError {}

/// One entry of the device list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Device {
    /// The IEEE address as `Zigbee2MQTT` writes it (`0x` and sixteen hexadecimal digits).
    pub ieee_address: Option<String>,
    /// The name the device has in `Zigbee2MQTT`; its topic below the base topic.
    pub friendly_name: Option<String>,
    /// `Coordinator`, `Router`, `EndDevice`, ...
    pub device_type: Option<String>,
    /// Whether `Zigbee2MQTT` has a definition for the device.
    pub supported: Option<bool>,
    /// Whether the device is disabled in `Zigbee2MQTT`.
    pub disabled: Option<bool>,
    /// The device's `invert_cover` option in the configuration of `Zigbee2MQTT`: whether its
    /// positions count 0 as open instead of 100. The device list does not carry it;
    /// [`read_device_options`](super::read_device_options) fills it in from the bridge
    /// information. `None` while it is not known.
    pub invert_cover: Option<bool>,
    /// The definition: what the device is and what it exposes.
    pub definition: Option<Definition>,
}

/// The definition of a device.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Definition {
    /// The vendor name.
    pub vendor: Option<String>,
    /// The model name.
    pub model: Option<String>,
    /// A description of the model.
    pub description: Option<String>,
    /// What the device exposes.
    pub exposes: Vec<Expose>,
}

/// One expose of a device, or one feature of an expose.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Expose {
    /// `light`, `switch`, `binary`, `numeric`, `enum`, `composite`, `cover`, ...
    pub kind: Option<String>,
    /// The name of the expose (`state`, `brightness`, `temperature`).
    pub name: Option<String>,
    /// The key of the value in the device's state message.
    pub property: Option<String>,
    /// The endpoint of a device with several (`l1`, `left`).
    pub endpoint: Option<String>,
    /// The access bits: 1 published in the state, 2 can be set, 4 can be asked for.
    pub access: Option<u64>,
    /// The unit of a numeric value.
    pub unit: Option<String>,
    /// The smallest value of a numeric expose.
    pub value_min: Option<f64>,
    /// The largest value of a numeric expose.
    pub value_max: Option<f64>,
    /// The value of a binary expose that means "on".
    pub value_on: Option<Json>,
    /// The value of a binary expose that means "off".
    pub value_off: Option<Json>,
    /// The values of an `enum` expose, as far as they are text: the actions of a button, for
    /// one. At most 256 are kept.
    pub values: Vec<String>,
    /// `config` or `diagnostic` for exposes that are settings or diagnostics.
    pub category: Option<String>,
    /// The features of a `light`, `switch`, `composite`, ...
    pub features: Vec<Expose>,
}

impl Expose {
    /// Whether the value is published in the device's state message.
    #[must_use]
    pub fn is_published(&self) -> bool {
        self.access.is_some_and(|access| access & 1 != 0)
    }

    /// Whether the value can be set.
    #[must_use]
    pub fn is_settable(&self) -> bool {
        self.access.is_some_and(|access| access & 2 != 0)
    }

    /// Whether the value can be asked for: `Zigbee2MQTT` reads it from the device when its
    /// key is published on the device's `get` topic.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        self.access.is_some_and(|access| access & 4 != 0)
    }

    /// The feature with this name.
    #[must_use]
    pub fn feature(&self, name: &str) -> Option<&Self> {
        self.features
            .iter()
            .find(|feature| feature.name.as_deref() == Some(name))
    }
}

/// Parses the payload of `<base>/bridge/devices`.
///
/// # Errors
///
/// [`ListError`] when the payload is not a JSON array. Everything inside the array is read
/// tolerantly and never fails.
pub fn parse_device_list(payload: &[u8]) -> Result<Vec<Device>, ListError> {
    let json: Json = serde_json::from_slice(payload).map_err(|_| ListError::NotJson)?;
    let Json::Array(entries) = json else {
        return Err(ListError::NotAnArray);
    };
    Ok(entries.iter().map(device).collect())
}

fn device(json: &Json) -> Device {
    Device {
        ieee_address: text(json, "ieee_address"),
        friendly_name: text(json, "friendly_name"),
        device_type: text(json, "type"),
        supported: flag(json, "supported"),
        disabled: flag(json, "disabled"),
        invert_cover: None,
        definition: json
            .get("definition")
            .filter(|value| value.is_object())
            .map(definition),
    }
}

fn definition(json: &Json) -> Definition {
    Definition {
        vendor: text(json, "vendor"),
        model: text(json, "model"),
        description: text(json, "description"),
        exposes: exposes(json.get("exposes"), 0),
    }
}

fn exposes(json: Option<&Json>, depth: usize) -> Vec<Expose> {
    match json {
        Some(Json::Array(items)) if depth < MAX_FEATURE_DEPTH => items
            .iter()
            .filter(|item| item.is_object())
            .map(|item| expose(item, depth))
            .collect(),
        _ => Vec::new(),
    }
}

fn expose(json: &Json, depth: usize) -> Expose {
    Expose {
        kind: text(json, "type"),
        name: text(json, "name"),
        property: text(json, "property"),
        endpoint: text(json, "endpoint"),
        access: json.get("access").and_then(Json::as_u64),
        unit: text(json, "unit"),
        value_min: number(json, "value_min"),
        value_max: number(json, "value_max"),
        value_on: json
            .get("value_on")
            .filter(|value| !value.is_null())
            .cloned(),
        value_off: json
            .get("value_off")
            .filter(|value| !value.is_null())
            .cloned(),
        values: match json.get("values") {
            Some(Json::Array(values)) => values
                .iter()
                .filter_map(Json::as_str)
                .take(MAX_ENUM_VALUES)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        },
        category: text(json, "category"),
        features: exposes(json.get("features"), depth + 1),
    }
}

fn text(json: &Json, key: &str) -> Option<String> {
    json.get(key).and_then(Json::as_str).map(str::to_owned)
}

fn flag(json: &Json, key: &str) -> Option<bool> {
    json.get(key).and_then(Json::as_bool)
}

fn number(json: &Json, key: &str) -> Option<f64> {
    json.get(key)
        .and_then(Json::as_f64)
        .filter(|number| number.is_finite())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Device, ListError, MAX_ENUM_VALUES, parse_device_list};

    #[test]
    fn a_payload_that_is_no_array_is_an_error() {
        assert_eq!(parse_device_list(b""), Err(ListError::NotJson));
        assert_eq!(parse_device_list(b"online"), Err(ListError::NotJson));
        assert_eq!(parse_device_list(b"{}"), Err(ListError::NotAnArray));
        assert_eq!(parse_device_list(b"[]"), Ok(Vec::new()));
    }

    #[test]
    fn fields_are_read_and_unknown_ones_ignored() {
        let payload = json!([{
            "ieee_address": "0x0000000000000a01",
            "friendly_name": "Lamp",
            "type": "Router",
            "supported": true,
            "disabled": false,
            "network_address": 1234,
            "something_new": { "nested": [1, 2, 3] },
            "definition": {
                "vendor": "Acme",
                "model": "L-1",
                "description": "A lamp",
                "options": [],
                "exposes": [{
                    "type": "light",
                    "features": [
                        { "type": "binary", "name": "state", "property": "state", "access": 7,
                          "value_on": "ON", "value_off": "OFF", "value_toggle": "TOGGLE" },
                        { "type": "numeric", "name": "brightness", "property": "brightness",
                          "access": 7, "value_min": 0, "value_max": 254 }
                    ]
                }, {
                    "type": "numeric", "name": "linkquality", "property": "linkquality",
                    "access": 1, "unit": "lqi", "category": "diagnostic"
                }, {
                    "type": "enum", "name": "action", "property": "action", "access": 1,
                    "values": ["single", 2, null, "double", ["hold"]]
                }]
            }
        }]);
        let devices = parse_device_list(payload.to_string().as_bytes()).unwrap();
        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(device.ieee_address.as_deref(), Some("0x0000000000000a01"));
        assert_eq!(device.friendly_name.as_deref(), Some("Lamp"));
        assert_eq!(device.device_type.as_deref(), Some("Router"));
        assert_eq!(device.supported, Some(true));
        assert_eq!(device.disabled, Some(false));
        let definition = device.definition.as_ref().unwrap();
        assert_eq!(definition.vendor.as_deref(), Some("Acme"));
        assert_eq!(definition.exposes.len(), 3);
        // Only the values that are text are read.
        assert_eq!(definition.exposes[2].values, ["single", "double"]);
        assert!(definition.exposes[1].values.is_empty());
        let light = &definition.exposes[0];
        assert_eq!(light.kind.as_deref(), Some("light"));
        let state = light.feature("state").unwrap();
        assert!(state.is_published() && state.is_settable());
        assert_eq!(state.value_on, Some(json!("ON")));
        let brightness = light.feature("brightness").unwrap();
        assert_eq!(
            (brightness.value_min, brightness.value_max),
            (Some(0.0), Some(254.0))
        );
        assert_eq!(
            definition.exposes[1].category.as_deref(),
            Some("diagnostic")
        );
        assert!(!definition.exposes[1].is_settable());
    }

    #[test]
    fn wrong_types_are_read_as_absent() {
        let payload = json!([
            7,
            null,
            "text",
            {
                "ieee_address": 5,
                "friendly_name": ["a"],
                "type": {},
                "supported": "yes",
                "definition": "none"
            },
            {
                "definition": {
                    "vendor": 1,
                    "exposes": [
                        3,
                        { "type": 1, "name": null, "access": -1, "value_min": "low",
                          "value_on": null, "features": "none", "values": "single" },
                        { "access": 1.5, "features": [null, { "name": "x" }] }
                    ]
                }
            }
        ]);
        let devices = parse_device_list(payload.to_string().as_bytes()).unwrap();
        assert_eq!(devices.len(), 5);
        for device in &devices[..4] {
            assert_eq!(device, &Device::default());
        }
        let exposes = &devices[4].definition.as_ref().unwrap().exposes;
        assert_eq!(exposes.len(), 2);
        assert_eq!(exposes[0].kind, None);
        assert_eq!(exposes[0].access, None);
        assert!(!exposes[0].is_published());
        assert_eq!(exposes[0].value_min, None);
        assert_eq!(exposes[0].value_on, None);
        assert!(exposes[0].features.is_empty());
        assert!(exposes[0].values.is_empty());
        assert_eq!(exposes[1].features.len(), 1);
    }

    #[test]
    fn deeply_nested_features_are_cut_off() {
        let mut expose = json!({ "name": "leaf" });
        for _ in 0..40 {
            expose = json!({ "type": "composite", "features": [expose] });
        }
        let payload = json!([{ "definition": { "exposes": [expose] } }]);
        let devices = parse_device_list(payload.to_string().as_bytes()).unwrap();
        let mut depth = 0;
        let mut current = &devices[0].definition.as_ref().unwrap().exposes;
        while let Some(first) = current.first() {
            depth += 1;
            current = &first.features;
        }
        assert_eq!(depth, 4);
    }

    #[test]
    fn long_value_lists_are_cut_off() {
        let values: Vec<String> = (0..1000).map(|index| format!("action_{index}")).collect();
        let payload = json!([{ "definition": { "exposes": [
            { "type": "enum", "name": "action", "values": values }
        ] } }]);
        let devices = parse_device_list(payload.to_string().as_bytes()).unwrap();
        let exposes = &devices[0].definition.as_ref().unwrap().exposes;
        assert_eq!(exposes[0].values.len(), MAX_ENUM_VALUES);
    }
}
