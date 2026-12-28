//! The groups of the controller on the broker: `set` messages that switch a group.
//!
//! A group has `set` topics and nothing else:
//!
//! ```text
//! <name>/set/groups/<group>/on_off     true | false
//! <name>/set/groups/<group>/level      1 … 254, switches a member that is off on
//! <name>/set/groups/<group>/toggle     true
//! ```
//!
//! `<group>` is the topic name of the group, which the operator chooses and which stays
//! when the group is renamed. The payload is the plain value or `{ "val": … }`, read as
//! the `set` message of a node reads the same item. A group has no status topic: it has no
//! state of its own, nobody answers a message for a group, and what its members did is at
//! the topics of each member.
//!
//! This module reads the topic and the payload ([`parse_set_topic`], [`set_of`]). It does
//! no input or output; the adapter's runner does.

use matter_rs_adapter_api::controlled::GroupSet;
use matter_rs_engine::Value;

use crate::{attributes, nodes};

/// The topic level below `set` that holds the groups.
pub const LEVEL: &str = "groups";

/// What a `set` topic of a group names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupTopic<'a> {
    /// The topic name of the group.
    pub group: &'a str,
    /// The item.
    pub item: &'a str,
}

/// Reads the part of a `set` topic behind `<name>/set/groups/`: `<group>/<item>`.
///
/// # Errors
///
/// What is wrong with the topic, for the log.
pub fn parse_set_topic(rest: &str) -> Result<GroupTopic<'_>, &'static str> {
    let mut levels = rest.split('/');
    let (Some(group), Some(item), None) = (levels.next(), levels.next(), levels.next()) else {
        return Err("the topic is not `<group>/<item>`");
    };
    if group.is_empty() || item.is_empty() {
        return Err("the topic is not `<group>/<item>`");
    }
    Ok(GroupTopic { group, item })
}

/// What a `set` message asks a group for.
///
/// # Errors
///
/// Why the message sets nothing, for the log: an item a group does not have, a payload
/// that is no value of the item. The reason never repeats the payload.
pub fn set_of(item: &str, bytes: &[u8]) -> Result<GroupSet, String> {
    // Read as the same item of a node is.
    let like = match item {
        "on_off" | "toggle" => attributes::by_name("on-off"),
        "level" => attributes::by_name("level"),
        _ => None,
    };
    let Some(like) = like else {
        return Err(String::from(
            "a group has no such item: it has `on_off`, `level` and `toggle`",
        ));
    };
    match (item, nodes::value_of(like, bytes)?) {
        ("on_off", Value::Bool(on)) => Ok(GroupSet::OnOff(on)),
        ("toggle", Value::Bool(true)) => Ok(GroupSet::Toggle),
        ("toggle", _) => Err(String::from("only `true` toggles")),
        ("level", Value::U8(level @ 1..=254)) => Ok(GroupSet::Level(level)),
        _ => Err(String::from("the payload is no value of the item")),
    }
}

/// Feeds arbitrary bytes to the readers of this module; for the fuzz target. `data` is a
/// topic and a payload separated by the first line feed.
#[doc(hidden)]
pub fn fuzz_set(data: &[u8]) {
    let (topic, bytes) = match data.iter().position(|byte| *byte == b'\n') {
        Some(at) => (&data[..at], &data[at + 1..]),
        None => (data, &[][..]),
    };
    let topic = String::from_utf8_lossy(topic);
    if let Ok(set) = parse_set_topic(&topic) {
        // What was read names the same topic again.
        assert_eq!(format!("{}/{}", set.group, set.item), topic);
        let _ = set_of(set.item, bytes);
    }
    for item in ["on_off", "level", "toggle"] {
        match set_of(item, bytes) {
            Ok(GroupSet::Level(level)) => assert!(item == "level" && (1..=254).contains(&level)),
            Ok(GroupSet::OnOff(_)) => assert_eq!(item, "on_off"),
            Ok(GroupSet::Toggle) => assert_eq!(item, "toggle"),
            Err(reason) => assert!(!reason.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupSet, GroupTopic, parse_set_topic, set_of};

    #[test]
    fn a_set_topic_names_a_group_and_an_item() {
        assert_eq!(
            parse_set_topic("living_room/on_off"),
            Ok(GroupTopic {
                group: "living_room",
                item: "on_off"
            })
        );
        for wrong in [
            "",
            "hall",
            "/on_off",
            "hall/",
            "hall/on_off/x",
            "hall//on_off",
        ] {
            assert!(parse_set_topic(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn payloads_are_read_as_those_of_a_node() {
        assert_eq!(set_of("on_off", b"true"), Ok(GroupSet::OnOff(true)));
        assert_eq!(set_of("on_off", b"false"), Ok(GroupSet::OnOff(false)));
        assert_eq!(
            set_of("on_off", br#"{"val": true}"#),
            Ok(GroupSet::OnOff(true))
        );
        assert_eq!(set_of("level", b"1"), Ok(GroupSet::Level(1)));
        assert_eq!(set_of("level", b"254"), Ok(GroupSet::Level(254)));
        assert_eq!(
            set_of("level", br#"{"val": 100, "ts": 1}"#),
            Ok(GroupSet::Level(100))
        );
        assert_eq!(set_of("toggle", b"true"), Ok(GroupSet::Toggle));
        // A fraction is rounded, as the level of a node is.
        assert_eq!(set_of("level", b"99.6"), Ok(GroupSet::Level(100)));
    }

    #[test]
    fn what_is_no_value_of_the_item_sets_nothing() {
        for (item, payload) in [
            ("on_off", &b""[..]),
            ("on_off", b"null"),
            ("on_off", b"maybe"),
            ("on_off", b"[true]"),
            ("level", b"0"),
            ("level", b"255"),
            ("level", b"-1"),
            ("level", b"null"),
            ("level", b"bright"),
            ("toggle", b"false"),
            ("toggle", b""),
            ("brightness", b"1"),
            ("on-off", b"true"),
        ] {
            assert!(set_of(item, payload).is_err(), "{item}");
        }
        // The reason never repeats the payload.
        for item in ["on_off", "level", "toggle", "other"] {
            let refused = set_of(item, b"canary-7f3a").expect_err("no value");
            assert!(!refused.contains("canary"), "{refused}");
        }
    }
}
