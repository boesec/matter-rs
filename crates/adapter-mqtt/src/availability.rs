//! Availability topics: a topic whose payload says whether a source adapter or a device is
//! there, read through a payload map.
//!
//! mqtt-smarthome sources say so with their `connected` item, which is the default and needs
//! nothing from here. Other sources publish a word of their own on a topic of their own:
//! `Zigbee2MQTT`, for one, publishes `online` and `offline` on `<base>/bridge/state` for itself
//! and on `<base>/<friendly name>/availability` per device, as plain text or as the JSON object
//! `{"state": "online"}` depending on its version and settings. An [`Availability`] names such
//! a topic, the payloads that mean available and unavailable, and where the word is inside a
//! JSON payload.
//!
//! A payload the map does not list says nothing: [`Availability::read`] returns `None` and the
//! adapter keeps the state it has. No state is ever made up.

use serde_json::Value as Json;

use crate::payload;

/// An availability topic with its payload map, resolved from a mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    /// The topic the availability is published on.
    pub topic: String,
    /// A JSON pointer to the value inside a payload that is a JSON object or array. A payload
    /// that is a plain value is matched as it is, so that one mapping reads both forms.
    pub path: Option<String>,
    /// Payload text to available (`true`) or unavailable (`false`); matched case-insensitively.
    pub map: Vec<(String, bool)>,
}

impl Availability {
    /// Checks the parts against each other and returns every problem with the key it concerns
    /// (`topic`, `path` or `map`).
    #[must_use]
    pub fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if let Some(path) = &self.path
            && !path.starts_with('/')
        {
            problems.push((
                "path",
                String::from("must be a JSON pointer starting with `/`, for example `/state`"),
            ));
        }
        if self.map.is_empty() {
            problems.push((
                "map",
                String::from(
                    "must list the payloads, for example `{ online = true, offline = false }`",
                ),
            ));
            return problems;
        }
        if self.map.iter().any(|(text, _)| text.trim().is_empty()) {
            problems.push(("map", String::from("must not have an empty key")));
        }
        for (index, (text, _)) in self.map.iter().enumerate() {
            if self.map[..index]
                .iter()
                .any(|(earlier, _)| earlier.trim().eq_ignore_ascii_case(text.trim()))
            {
                problems.push((
                    "map",
                    String::from("lists a payload twice; payloads are matched case-insensitively"),
                ));
                break;
            }
        }
        if !self.map.iter().any(|(_, available)| *available) {
            problems.push((
                "map",
                String::from("maps no payload to `true`, so the device could never be reachable"),
            ));
        }
        problems
    }

    /// What a message on the topic says: `Some(true)` for available, `Some(false)` for
    /// unavailable, `None` when the payload is not in the map (an empty payload, another word,
    /// a JSON document without the value at `path`, anything that is no text, number or
    /// boolean). `None` means "no statement", never "unavailable".
    #[must_use]
    pub fn read(&self, bytes: &[u8]) -> Option<bool> {
        let payload = payload::parse(bytes)?;
        let value = match (&self.path, payload) {
            (Some(pointer), document @ (Json::Object(_) | Json::Array(_))) => {
                document.pointer(pointer)?.clone()
            }
            (Some(_), plain) => plain,
            (None, other) => payload::unwrap_val(other),
        };
        let text = payload::scalar_text(&value)?;
        let text = text.trim();
        self.map
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(text))
            .map(|(_, available)| *available)
    }
}

#[cfg(test)]
mod tests {
    use super::Availability;

    fn z2m(path: Option<&str>) -> Availability {
        Availability {
            topic: String::from("zigbee2mqtt/bridge/state"),
            path: path.map(str::to_owned),
            map: vec![
                (String::from("online"), true),
                (String::from("offline"), false),
            ],
        }
    }

    #[test]
    fn plain_payloads_are_matched_case_insensitively() {
        let availability = z2m(None);
        assert_eq!(availability.read(b"online"), Some(true));
        assert_eq!(availability.read(b" Offline\n"), Some(false));
        assert_eq!(availability.read(b"\"ONLINE\""), Some(true));
    }

    #[test]
    fn a_path_reads_json_documents_and_still_takes_plain_payloads() {
        let availability = z2m(Some("/state"));
        assert_eq!(availability.read(br#"{"state":"online"}"#), Some(true));
        assert_eq!(
            availability.read(br#"{"state": "offline", "more": 1}"#),
            Some(false)
        );
        assert_eq!(availability.read(b"online"), Some(true));
        assert_eq!(availability.read(b"offline"), Some(false));
    }

    #[test]
    fn the_object_form_is_unwrapped_without_a_path() {
        let availability = Availability {
            topic: String::from("a/b"),
            path: None,
            map: vec![(String::from("2"), true), (String::from("0"), false)],
        };
        assert_eq!(availability.read(b"2"), Some(true));
        assert_eq!(availability.read(br#"{"val": 0, "ts": 1}"#), Some(false));
        assert_eq!(availability.read(b"1"), None);
        let flags = Availability {
            map: vec![(String::from("true"), true), (String::from("false"), false)],
            ..availability
        };
        assert_eq!(flags.read(b"true"), Some(true));
        assert_eq!(flags.read(br#"{"val": false}"#), Some(false));
    }

    #[test]
    fn payloads_outside_the_map_say_nothing() {
        for availability in [z2m(None), z2m(Some("/state"))] {
            for payload in [
                &b""[..],
                b"   ",
                b"maybe",
                b"null",
                b"[\"online\"]",
                br#"{"status":"online"}"#,
                br#"{"state":null}"#,
                br#"{"state":{"online":true}}"#,
                br#"{"state":"starting"}"#,
                b"{\"state\":",
                b"\xff\xfe",
            ] {
                assert_eq!(
                    availability.read(payload),
                    None,
                    "{:?} with path {:?}",
                    String::from_utf8_lossy(payload),
                    availability.path
                );
            }
        }
        // Without a path a JSON object carries no value to match.
        assert_eq!(z2m(None).read(br#"{"state":"online"}"#), None);
    }

    #[test]
    fn problems_name_their_key() {
        assert!(z2m(None).problems().is_empty());
        assert!(z2m(Some("/state")).problems().is_empty());
        let keys = |availability: &Availability| -> Vec<&'static str> {
            availability
                .problems()
                .into_iter()
                .map(|(key, _)| key)
                .collect()
        };
        assert_eq!(keys(&z2m(Some("state"))), ["path"]);
        assert_eq!(keys(&z2m(Some(""))), ["path"]);
        let empty = Availability {
            map: Vec::new(),
            ..z2m(None)
        };
        assert_eq!(keys(&empty), ["map"]);
        let never = Availability {
            map: vec![(String::from("offline"), false)],
            ..z2m(None)
        };
        assert!(never.problems()[0].1.contains("`true`"));
        let twice = Availability {
            map: vec![
                (String::from("online"), true),
                (String::from("ONLINE"), false),
            ],
            ..z2m(None)
        };
        assert!(twice.problems()[0].1.contains("twice"));
        let blank = Availability {
            map: vec![(String::from(" "), true)],
            ..z2m(None)
        };
        assert!(blank.problems()[0].1.contains("empty"));
    }
}
