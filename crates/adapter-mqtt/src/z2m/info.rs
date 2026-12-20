//! The bridge information `Zigbee2MQTT` publishes, retained, on `<base>/bridge/info`, read for
//! two facts: whether its device availability feature is switched on
//! ([`parse_bridge_info`]), and which way the covers of its devices count their position
//! ([`read_device_options`]).
//!
//! Only when it is on does `Zigbee2MQTT` publish `<base>/<friendly name>/availability`. The
//! payload carries the whole configuration (without the network key) as `config`, and the
//! place of the setting differs between versions:
//!
//! - `config.availability` as an object with `enabled` (the current form),
//! - `config.availability` as a plain boolean (older versions),
//! - `config.advanced.availability_timeout` as a number of seconds, `0` meaning off (the
//!   oldest form, used only when `config.availability` is not there).
//!
//! The read is tolerant: every field is optional, unknown fields are ignored, a field of
//! another type counts as absent, and nothing here fails. What is not clearly on or off is
//! [`AvailabilitySetting::Unknown`]; the setting is never guessed.
//!
//! The options of a device are in `config.devices.<IEEE address>`, and the defaults for all
//! devices in `config.device_options`. `Zigbee2MQTT` writes only the options that were set, so
//! a device that has an entry without `invert_cover` has the default: not inverted, 100 is
//! open.
//!
//! The settings are documented at
//! <https://www.zigbee2mqtt.io/guide/configuration/device-availability.html> and
//! <https://www.zigbee2mqtt.io/guide/configuration/devices-groups.html>, the topic at
//! <https://www.zigbee2mqtt.io/guide/usage/mqtt_topics_and_messages.html>.

use serde_json::Value as Json;

use super::parse::Device;

/// Whether `Zigbee2MQTT` publishes a device availability topic per device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AvailabilitySetting {
    /// The feature is on.
    Enabled,
    /// The feature is off.
    Disabled,
    /// `Zigbee2MQTT` did not say, or the payload does not say it in a form this version
    /// knows.
    #[default]
    Unknown,
}

/// The topic of the bridge information below a base topic.
#[must_use]
pub fn bridge_info_topic(base_topic: &str) -> String {
    format!("{base_topic}/bridge/info")
}

/// Reads the availability setting from the payload of `<base>/bridge/info`. Never fails: a
/// payload that is no JSON, or has no recognisable setting, gives
/// [`AvailabilitySetting::Unknown`].
#[must_use]
pub fn parse_bridge_info(payload: &[u8]) -> AvailabilitySetting {
    let Ok(info) = serde_json::from_slice::<Json>(payload) else {
        return AvailabilitySetting::Unknown;
    };
    let Some(config) = info.get("config") else {
        return AvailabilitySetting::Unknown;
    };
    let setting = match config.get("availability") {
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Object(object)) => object.get("enabled").and_then(Json::as_bool),
        // Present, but in a form unknown here: do not fall back to the old key, which
        // `Zigbee2MQTT` would no longer read next to it.
        Some(_) => None,
        None => config
            .get("advanced")
            .and_then(|advanced| advanced.get("availability_timeout"))
            .and_then(Json::as_f64)
            .filter(|timeout| timeout.is_finite() && *timeout >= 0.0)
            .map(|timeout| timeout > 0.0),
    };
    match setting {
        Some(true) => AvailabilitySetting::Enabled,
        Some(false) => AvailabilitySetting::Disabled,
        None => AvailabilitySetting::Unknown,
    }
}

/// Fills in what the bridge information says about the devices of a device list: the
/// `invert_cover` option of each ([`Device::invert_cover`]).
///
/// A device is found by its IEEE address, whatever the case of its digits. Its own option
/// wins over the default for all devices; a device with an entry and neither has
/// `Zigbee2MQTT`'s default, not inverted. Never fails: a payload that is no JSON, a device
/// without an entry and an option that is no boolean leave the device as it is, so that what
/// is not known stays unknown.
pub fn read_device_options(devices: &mut [Device], bridge_info: &[u8]) {
    let Ok(info) = serde_json::from_slice::<Json>(bridge_info) else {
        return;
    };
    let Some(config) = info.get("config") else {
        return;
    };
    let Some(Json::Object(entries)) = config.get("devices") else {
        return;
    };
    // What a key says: a boolean, nothing (the key is absent), or something unreadable.
    let option = |table: Option<&Json>| -> Result<Option<bool>, ()> {
        match table.and_then(|table| table.get("invert_cover")) {
            None => Ok(None),
            Some(Json::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(()),
        }
    };
    let default = option(config.get("device_options"));
    for device in devices {
        let Some(address) = device.ieee_address.as_deref() else {
            continue;
        };
        let Some(entry) = entries
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(address))
            .map(|(_, entry)| entry)
            .filter(|entry| entry.is_object())
        else {
            continue;
        };
        device.invert_cover = match (option(Some(entry)), default) {
            (Ok(Some(flag)), _) | (Ok(None), Ok(Some(flag))) => Some(flag),
            (Ok(None), Ok(None)) => Some(false),
            (Err(()), _) | (Ok(None), Err(())) => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        AvailabilitySetting as Setting, bridge_info_topic, parse_bridge_info, read_device_options,
    };
    use crate::z2m::parse::Device;

    fn device(address: &str) -> Device {
        Device {
            ieee_address: Some(address.to_owned()),
            ..Device::default()
        }
    }

    fn inverted(info: &serde_json::Value, address: &str) -> Option<bool> {
        let mut devices = [device(address)];
        read_device_options(&mut devices, info.to_string().as_bytes());
        devices[0].invert_cover
    }

    #[test]
    fn invert_cover_is_read_per_device() {
        let info = json!({ "config": { "devices": {
            "0x0000000000000a01": { "friendly_name": "Blind", "invert_cover": true },
            "0x0000000000000A02": { "friendly_name": "Shade", "invert_cover": false },
            "0x0000000000000a03": { "friendly_name": "Curtain" },
            "0x0000000000000a04": { "friendly_name": "Odd", "invert_cover": "yes" },
            "0x0000000000000a05": "not a table"
        } } });
        assert_eq!(inverted(&info, "0x0000000000000a01"), Some(true));
        // The address is found whatever the case of its digits.
        assert_eq!(inverted(&info, "0x0000000000000A01"), Some(true));
        assert_eq!(inverted(&info, "0x0000000000000a02"), Some(false));
        // An entry without the option: the default of Zigbee2MQTT.
        assert_eq!(inverted(&info, "0x0000000000000a03"), Some(false));
        // What cannot be read is not known.
        assert_eq!(inverted(&info, "0x0000000000000a04"), None);
        assert_eq!(inverted(&info, "0x0000000000000a05"), None);
        assert_eq!(inverted(&info, "0x0000000000000a06"), None);
    }

    #[test]
    fn the_default_for_all_devices_applies_where_a_device_has_none() {
        let info = |default: serde_json::Value| {
            json!({ "config": {
                "device_options": { "invert_cover": default, "retain": false },
                "devices": {
                    "0x0000000000000a01": { "friendly_name": "Blind" },
                    "0x0000000000000a02": { "friendly_name": "Shade", "invert_cover": false }
                }
            } })
        };
        assert_eq!(
            inverted(&info(json!(true)), "0x0000000000000a01"),
            Some(true)
        );
        assert_eq!(
            inverted(&info(json!(true)), "0x0000000000000a02"),
            Some(false)
        );
        assert_eq!(
            inverted(&info(json!(false)), "0x0000000000000a01"),
            Some(false)
        );
        // A default that cannot be read leaves the device that would take it unknown.
        assert_eq!(inverted(&info(json!(1)), "0x0000000000000a01"), None);
        assert_eq!(inverted(&info(json!(1)), "0x0000000000000a02"), Some(false));
    }

    #[test]
    fn information_that_says_nothing_leaves_the_devices_as_they_are() {
        for payload in [
            &b""[..],
            b"online",
            b"[]",
            b"{}",
            br#"{"config":null}"#,
            br#"{"config":{}}"#,
            br#"{"config":{"devices":[]}}"#,
            br#"{"config":{"devices":null}}"#,
            br#"{"config":{"devices":{"0x0000000000000a01":null}}}"#,
        ] {
            let mut devices = [device("0x0000000000000a01"), Device::default()];
            devices[0].invert_cover = Some(true);
            read_device_options(&mut devices, payload);
            assert_eq!(
                devices[0].invert_cover,
                Some(true),
                "{}",
                String::from_utf8_lossy(payload)
            );
            assert_eq!(devices[1].invert_cover, None);
        }
    }

    fn read(info: &serde_json::Value) -> Setting {
        parse_bridge_info(info.to_string().as_bytes())
    }

    #[test]
    fn the_object_form_says_enabled() {
        assert_eq!(
            read(&json!({ "config": { "availability": { "enabled": true } } })),
            Setting::Enabled
        );
        assert_eq!(
            read(&json!({ "config": { "availability": { "enabled": false, "active": {} } } })),
            Setting::Disabled
        );
    }

    #[test]
    fn the_boolean_form_is_read() {
        assert_eq!(
            read(&json!({ "config": { "availability": true } })),
            Setting::Enabled
        );
        assert_eq!(
            read(&json!({ "config": { "availability": false } })),
            Setting::Disabled
        );
    }

    #[test]
    fn the_oldest_form_is_read_only_without_the_newer_key() {
        let old =
            |timeout| json!({ "config": { "advanced": { "availability_timeout": timeout } } });
        assert_eq!(read(&old(json!(0))), Setting::Disabled);
        assert_eq!(read(&old(json!(300))), Setting::Enabled);
        assert_eq!(read(&old(json!(-1))), Setting::Unknown);
        assert_eq!(read(&old(json!("soon"))), Setting::Unknown);
        assert_eq!(
            read(&json!({ "config": {
                "availability": { "enabled": false },
                "advanced": { "availability_timeout": 300 }
            } })),
            Setting::Disabled
        );
    }

    #[test]
    fn what_is_not_clear_is_unknown() {
        for payload in [
            &b""[..],
            b"online",
            b"[]",
            b"null",
            b"{}",
            br#"{"config":null}"#,
            br#"{"config":[]}"#,
            br#"{"config":{}}"#,
            br#"{"config":{"availability":{}}}"#,
            br#"{"config":{"availability":{"enabled":"yes"}}}"#,
            br#"{"config":{"availability":"on","advanced":{"availability_timeout":60}}}"#,
            br#"{"config":{"availability":null}}"#,
            br#"{"config":{"advanced":"x"}}"#,
        ] {
            assert_eq!(
                parse_bridge_info(payload),
                Setting::Unknown,
                "{}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert_eq!(
            read(&json!({
                "version": "9.9.9",
                "commit": "abc",
                "coordinator": { "type": "x", "meta": { "a": [1, 2] } },
                "network": { "pan_id": 1 },
                "something_new": [null],
                "config": { "other": 1, "availability": { "enabled": true, "new": {} } }
            })),
            Setting::Enabled
        );
    }

    #[test]
    fn the_topic_is_below_the_base_topic() {
        assert_eq!(bridge_info_topic("zigbee"), "zigbee/bridge/info");
    }
}
