//! The bridge information `Zigbee2MQTT` publishes, retained, on `<base>/bridge/info`, read for
//! one fact: whether its device availability feature is switched on.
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
//! The settings are documented at
//! <https://www.zigbee2mqtt.io/guide/configuration/device-availability.html> and the topic at
//! <https://www.zigbee2mqtt.io/guide/usage/mqtt_topics_and_messages.html>.

use serde_json::Value as Json;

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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{AvailabilitySetting as Setting, bridge_info_topic, parse_bridge_info};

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
