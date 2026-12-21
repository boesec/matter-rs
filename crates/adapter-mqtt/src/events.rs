//! Switch events: the presses of a button, read from a topic through an events table.
//!
//! A value on a topic is a state; a press is something that happened. A `generic-switch` part
//! therefore has no attribute items but an `events` table in its mapping: the topic (and the
//! JSON pointer) of the *action value* the source publishes when the button is used, and a
//! fixed table from action values to what happened: `press`, `multi-press-<n>`, `long-press`
//! or `long-release` ([`SwitchEvent`]).
//!
//! The table also says what the button can do, and with that the features of its Switch
//! cluster ([`Switch::features`]): every button is a momentary switch that reports its
//! releases (`MomentarySwitchRelease`); one with a `long-press` also reports long presses
//! (`MomentarySwitchLongPress`), one with a `multi-press-<n>` counts presses
//! (`MomentarySwitchMultiPress`). A controller then offers no automation for a gesture the
//! button cannot make.
//!
//! Each event becomes the sequence of Switch cluster events a momentary switch with these
//! features reports for it ([`sequence`]), with the pressed position 1:
//!
//! | Event | Switch cluster events |
//! |---|---|
//! | `press` | `InitialPress`, `ShortRelease`, and `MultiPressComplete` (1) when the table counts presses |
//! | `multi-press-<n>` | `InitialPress`, `ShortRelease`, then `InitialPress`, `MultiPressOngoing` (k), `ShortRelease` for k = 2 to n, `MultiPressComplete` (n) |
//! | `long-press` | `InitialPress`, `LongPress` |
//! | `long-release` | `LongRelease`, only while the button is held |
//!
//! The sequences are those the Matter Application Cluster Specification prescribes for the
//! Switch cluster (section "Switch", the sequence diagrams of the release, long-press and
//! multi-press features); the source reports the outcome only, so the events of a sequence
//! follow each other at once.
//!
//! A message is an event only when it is live: the broker's retained message is a press that
//! happened before the subscription and is never replayed. A message without an action value
//! (an empty payload, an empty string, a JSON document without the value at the pointer) is no
//! event, and a value the table does not list is ignored. Nothing here can fail on a payload.

use std::sync::Arc;

use matter_rs_bridge::{DeviceEvent, PartFeature, PartIndex};
use serde_json::Value as Json;

use crate::payload;

/// The pressed position of a button. A button is a momentary switch with two positions:
/// `0` is idle, `1` is pressed.
pub const PRESSED_POSITION: u8 = 1;

/// The longest action value kept for the log, in characters.
const MAX_LOGGED_ACTION: usize = 64;

/// What an action value says happened to a button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SwitchEvent {
    /// One short press (`press`).
    Press,
    /// Several short presses in a row, at least two (`multi-press-<n>`).
    MultiPress(u8),
    /// The button is held (`long-press`).
    LongPress,
    /// The button was released after it was held (`long-release`).
    LongRelease,
}

impl SwitchEvent {
    /// Reads an event name of an events table: `press`, `multi-press-<n>` with n from 2 to
    /// 255, `long-press` or `long-release`.
    ///
    /// # Errors
    ///
    /// What is wrong with the name, as a sentence fragment that follows the name.
    pub fn parse(name: &str) -> Result<Self, String> {
        const KNOWN: &str = "the events are `press`, `multi-press-<n>` (n from 2 to 255), \
                             `long-press` and `long-release`";
        match name {
            "press" => return Ok(Self::Press),
            "long-press" => return Ok(Self::LongPress),
            "long-release" => return Ok(Self::LongRelease),
            _ => {}
        }
        let Some(count) = name.strip_prefix("multi-press-") else {
            return Err(format!("is not an event; {KNOWN}"));
        };
        // Digits only: `u8::from_str` would also take a sign.
        if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("has no press count; {KNOWN}"));
        }
        match count.parse::<u8>() {
            Ok(0) => Err(String::from(
                "counts no press; a multi-press has 2 to 255 presses",
            )),
            Ok(1) => Err(String::from(
                "is a single press, which is `press`; a multi-press has 2 to 255 presses",
            )),
            Ok(count) => Ok(Self::MultiPress(count)),
            Err(_) => Err(String::from(
                "counts too many presses; a multi-press has 2 to 255 presses",
            )),
        }
    }

    /// The name of the event in an events table.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Press => String::from("press"),
            Self::MultiPress(count) => format!("multi-press-{count}"),
            Self::LongPress => String::from("long-press"),
            Self::LongRelease => String::from("long-release"),
        }
    }
}

/// The events table of one `generic-switch` part, resolved from a mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    /// The part.
    pub part: PartIndex,
    /// The topic the action value is published on.
    pub topic: Arc<str>,
    /// A JSON pointer to the action value inside a payload that is a JSON document; without it
    /// the payload is the value, plain or in the mqtt-smarthome object form.
    pub path: Option<String>,
    /// Action value to event; values are matched case-insensitively.
    pub table: Vec<(String, SwitchEvent)>,
}

/// A problem of an events table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The key of the table it concerns: `path` or `map`.
    pub key: &'static str,
    /// For a problem of one entry of `map`: its action value.
    pub entry: Option<String>,
    /// Whether the problem is one of the table as a whole (it is empty, it has a release
    /// without a long press) rather than of the entry alone.
    pub whole_table: bool,
    /// What is wrong.
    pub message: String,
}

impl Switch {
    /// Checks the table and returns every problem.
    #[must_use]
    pub fn problems(&self) -> Vec<Problem> {
        let problem = |key, entry: Option<&String>, whole_table, message: &str| Problem {
            key,
            entry: entry.cloned(),
            whole_table,
            message: message.to_owned(),
        };
        let mut problems = Vec::new();
        if let Some(path) = &self.path
            && !path.starts_with('/')
        {
            problems.push(problem(
                "path",
                None,
                false,
                "must be a JSON pointer starting with `/`, for example `/action`",
            ));
        }
        if self.table.is_empty() {
            problems.push(problem(
                "map",
                None,
                true,
                "must list at least one action value with its event, for example \
                 `{ single = \"press\" }`",
            ));
            return problems;
        }
        for (index, (action, _)) in self.table.iter().enumerate() {
            if action.trim().is_empty() {
                problems.push(problem(
                    "map",
                    Some(action),
                    false,
                    "an empty action value is never an event and cannot be a key",
                ));
            } else if self.table[..index]
                .iter()
                .any(|(earlier, _)| earlier.trim().eq_ignore_ascii_case(action.trim()))
            {
                problems.push(problem(
                    "map",
                    Some(action),
                    false,
                    "the action value is listed twice; action values are matched \
                     case-insensitively",
                ));
            }
        }
        let first = |event: SwitchEvent| {
            self.table
                .iter()
                .find(|(_, known)| *known == event)
                .map(|(action, _)| action)
        };
        if let Some(release) = first(SwitchEvent::LongRelease)
            && first(SwitchEvent::LongPress).is_none()
        {
            problems.push(problem(
                "map",
                Some(release),
                true,
                "`long-release` ends a `long-press`, which no action value of the table is",
            ));
        }
        problems
    }

    /// The features of the part, from the events the table names: `SwitchRelease` always,
    /// `SwitchLongPress` with a `long-press`, `SwitchMultiPress` with a `multi-press-<n>`.
    ///
    /// The release follows from `press`, `multi-press-<n>` and `long-release`, and also from a
    /// `long-press` alone: the Switch cluster allows long presses and multi-presses only on a
    /// switch that reports its releases. An empty table, which is a problem of its own, has
    /// the release only.
    #[must_use]
    pub fn features(&self) -> Vec<PartFeature> {
        let mut features = vec![PartFeature::SwitchRelease];
        if self
            .table
            .iter()
            .any(|(_, event)| *event == SwitchEvent::LongPress)
        {
            features.push(PartFeature::SwitchLongPress);
        }
        if self.counts_presses() {
            features.push(PartFeature::SwitchMultiPress);
        }
        features
    }

    /// Whether the table names a `multi-press-<n>`, and the part therefore counts presses
    /// (the Switch feature `MomentarySwitchMultiPress`).
    #[must_use]
    pub fn counts_presses(&self) -> bool {
        self.table
            .iter()
            .any(|(_, event)| matches!(event, SwitchEvent::MultiPress(_)))
    }

    /// The Switch cluster's `MultiPressMax` for this table: the largest press count it names,
    /// and at least 2, the smallest value the cluster allows.
    #[must_use]
    pub fn multi_press_max(&self) -> u8 {
        self.table
            .iter()
            .filter_map(|(_, event)| match event {
                SwitchEvent::MultiPress(count) => Some(*count),
                _ => None,
            })
            .max()
            .unwrap_or(2)
            .max(2)
    }

    /// The action value of a message: its text, without surrounding whitespace. `None` when
    /// the message carries none: an empty payload, an empty string, null, an array or an
    /// object where the value should be, a JSON document without the value at `path`, or,
    /// with a `path`, a payload that is no JSON document.
    #[must_use]
    pub fn action(&self, bytes: &[u8]) -> Option<String> {
        let payload = payload::parse(bytes)?;
        let value = match (&self.path, payload) {
            (Some(pointer), document @ (Json::Object(_) | Json::Array(_))) => {
                document.pointer(pointer)?.clone()
            }
            (Some(_), _) => return None,
            (None, other) => payload::unwrap_val(other),
        };
        let text = payload::scalar_text(&value)?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// The event of an action value; `None` for a value the table does not list.
    #[must_use]
    pub fn event(&self, action: &str) -> Option<SwitchEvent> {
        let action = action.trim();
        self.table
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(action))
            .map(|(_, event)| *event)
    }
}

/// The Switch cluster events of one [`SwitchEvent`], in order, for a button of the given
/// table's [features](Switch::features).
///
/// `counts_presses` is [`Switch::counts_presses`]: without it the part has no multi-press, and
/// a `press` ends with its `ShortRelease` instead of a `MultiPressComplete`. The other features
/// follow from the event itself: a table that names a `long-press` has long presses, and every
/// table has the release.
///
/// `held` says whether the button is held (a `long-press` without its `long-release` yet) and
/// is kept up to date. It keeps the sequence of a button valid whatever the source sends:
///
/// - a `long-release` that ends no long press reports nothing: sources also send their
///   "release" after a short press, and a `LongRelease` without a `LongPress` is not a
///   sequence of the cluster;
/// - a press, multi-press or long press while the button is held first reports the
///   `LongRelease` the source left out: a button that is pressed again was released.
#[must_use]
pub fn sequence(event: SwitchEvent, counts_presses: bool, held: &mut bool) -> Vec<DeviceEvent> {
    const POSITION: u8 = PRESSED_POSITION;
    let initial = DeviceEvent::InitialPress { position: POSITION };
    let short_release = DeviceEvent::ShortRelease {
        previous_position: POSITION,
    };
    let long_release = DeviceEvent::LongRelease {
        previous_position: POSITION,
    };

    let mut events = Vec::new();
    if event == SwitchEvent::LongRelease {
        if *held {
            *held = false;
            events.push(long_release);
        }
        return events;
    }
    if *held {
        *held = false;
        events.push(long_release);
    }
    match event {
        SwitchEvent::Press => {
            events.extend([initial, short_release]);
            if counts_presses {
                events.push(DeviceEvent::MultiPressComplete {
                    previous_position: POSITION,
                    count: 1,
                });
            }
        }
        SwitchEvent::MultiPress(count) => {
            events.reserve(3 * usize::from(count));
            events.extend([initial.clone(), short_release.clone()]);
            for pressed in 2..=count {
                events.extend([
                    initial.clone(),
                    DeviceEvent::MultiPressOngoing {
                        position: POSITION,
                        count: pressed,
                    },
                    short_release.clone(),
                ]);
            }
            events.push(DeviceEvent::MultiPressComplete {
                previous_position: POSITION,
                count,
            });
        }
        SwitchEvent::LongPress => {
            *held = true;
            events.extend([initial, DeviceEvent::LongPress { position: POSITION }]);
        }
        SwitchEvent::LongRelease => {}
    }
    events
}

/// An action value for a log line: one line, at most 64 characters.
#[must_use]
pub fn loggable(action: &str) -> String {
    let mut text: String = action
        .chars()
        .take(MAX_LOGGED_ACTION)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if action.chars().count() > MAX_LOGGED_ACTION {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use matter_rs_bridge::{DeviceEvent, DeviceKind, PartFeature};
    use proptest::prelude::*;

    use super::{Switch, SwitchEvent, loggable, sequence};

    fn switch(path: Option<&str>, table: &[(&str, SwitchEvent)]) -> Switch {
        Switch {
            part: 0,
            topic: Arc::from("zigbee2mqtt/Button"),
            path: path.map(str::to_owned),
            table: table
                .iter()
                .map(|(action, event)| ((*action).to_owned(), *event))
                .collect(),
        }
    }

    fn button() -> Switch {
        switch(
            Some("/action"),
            &[
                ("single", SwitchEvent::Press),
                ("double", SwitchEvent::MultiPress(2)),
                ("triple", SwitchEvent::MultiPress(3)),
                ("hold", SwitchEvent::LongPress),
                ("release", SwitchEvent::LongRelease),
            ],
        )
    }

    const INITIAL: DeviceEvent = DeviceEvent::InitialPress { position: 1 };
    const SHORT_RELEASE: DeviceEvent = DeviceEvent::ShortRelease {
        previous_position: 1,
    };
    const LONG_PRESS: DeviceEvent = DeviceEvent::LongPress { position: 1 };
    const LONG_RELEASE: DeviceEvent = DeviceEvent::LongRelease {
        previous_position: 1,
    };

    fn ongoing(count: u8) -> DeviceEvent {
        DeviceEvent::MultiPressOngoing { position: 1, count }
    }

    fn complete(count: u8) -> DeviceEvent {
        DeviceEvent::MultiPressComplete {
            previous_position: 1,
            count,
        }
    }

    #[test]
    fn event_names_parse_and_print() {
        for (name, event) in [
            ("press", SwitchEvent::Press),
            ("multi-press-2", SwitchEvent::MultiPress(2)),
            ("multi-press-255", SwitchEvent::MultiPress(255)),
            ("long-press", SwitchEvent::LongPress),
            ("long-release", SwitchEvent::LongRelease),
        ] {
            assert_eq!(SwitchEvent::parse(name), Ok(event), "{name}");
            assert_eq!(event.name(), name);
        }
    }

    #[test]
    fn bad_event_names_say_what_is_wrong() {
        for (name, expected) in [
            ("click", "is not an event"),
            ("Press", "is not an event"),
            ("", "is not an event"),
            ("multi-press", "is not an event"),
            ("multi-press-", "has no press count"),
            ("multi-press-two", "has no press count"),
            ("multi-press-+2", "has no press count"),
            ("multi-press-0", "counts no press"),
            ("multi-press-1", "is a single press, which is `press`"),
            ("multi-press-256", "counts too many presses"),
            (
                "multi-press-99999999999999999999",
                "counts too many presses",
            ),
        ] {
            let error = SwitchEvent::parse(name).unwrap_err();
            assert!(error.contains(expected), "{name}: {error}");
        }
    }

    #[test]
    fn the_action_is_read_from_the_pointer() {
        let button = button();
        assert_eq!(
            button
                .action(br#"{"action":"single","battery":97}"#)
                .as_deref(),
            Some("single")
        );
        assert_eq!(
            button.action(br#"{"action":" Double "}"#).as_deref(),
            Some("Double")
        );
        // No action value: none of these is an event.
        for payload in [
            &b""[..],
            b"   ",
            br#"{"action":""}"#,
            br#"{"action":"  "}"#,
            br#"{"action":null}"#,
            br#"{"action":["single"]}"#,
            br#"{"action":{"val":"single"}}"#,
            br#"{"battery":97}"#,
            b"{}",
            b"[]",
            // With a pointer the value is inside a document, never the payload itself.
            b"single",
            b"\"single\"",
            b"1",
        ] {
            assert_eq!(
                button.action(payload),
                None,
                "{}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn without_a_pointer_the_payload_is_the_action() {
        let plain = switch(None, &[("single", SwitchEvent::Press)]);
        assert_eq!(plain.action(b"single").as_deref(), Some("single"));
        assert_eq!(plain.action(b"\"single\"").as_deref(), Some("single"));
        assert_eq!(
            plain.action(br#"{"val":"single","ts":1}"#).as_deref(),
            Some("single")
        );
        // Numbers and booleans are matched by their text.
        assert_eq!(plain.action(b"1").as_deref(), Some("1"));
        assert_eq!(plain.action(b"true").as_deref(), Some("true"));
        assert_eq!(plain.action(b""), None);
        assert_eq!(plain.action(b"\"\""), None);
        assert_eq!(plain.action(br#"{"val":""}"#), None);
        assert_eq!(plain.action(br#"{"action":"single"}"#), None);
    }

    #[test]
    fn values_are_looked_up_case_insensitively() {
        let button = button();
        assert_eq!(button.event("single"), Some(SwitchEvent::Press));
        assert_eq!(button.event("DOUBLE"), Some(SwitchEvent::MultiPress(2)));
        assert_eq!(button.event(" hold "), Some(SwitchEvent::LongPress));
        assert_eq!(button.event("quadruple"), None);
        assert_eq!(button.event(""), None);
    }

    #[test]
    fn multi_press_max_follows_the_table() {
        assert_eq!(button().multi_press_max(), 3);
        assert_eq!(
            switch(None, &[("single", SwitchEvent::Press)]).multi_press_max(),
            2
        );
        assert_eq!(
            switch(None, &[("many", SwitchEvent::MultiPress(255))]).multi_press_max(),
            255
        );
    }

    #[test]
    fn table_problems_name_their_entry() {
        assert!(button().problems().is_empty());
        let problems = switch(Some("action"), &[]).problems();
        assert_eq!(problems.len(), 2);
        assert_eq!((problems[0].key, &problems[0].entry), ("path", &None));
        assert_eq!((problems[1].key, &problems[1].entry), ("map", &None));
        assert!(problems[1].whole_table);

        let problems = switch(
            None,
            &[
                ("single", SwitchEvent::Press),
                (" ", SwitchEvent::Press),
                ("Single", SwitchEvent::MultiPress(2)),
                ("release", SwitchEvent::LongRelease),
            ],
        )
        .problems();
        let entries: Vec<Option<&str>> = problems
            .iter()
            .map(|problem| problem.entry.as_deref())
            .collect();
        assert_eq!(entries, [Some(" "), Some("Single"), Some("release")]);
        assert!(problems[0].message.contains("empty action value"));
        assert!(problems[1].message.contains("listed twice"));
        assert!(problems[2].message.contains("ends a `long-press`"));
        assert!(problems[2].whole_table && !problems[1].whole_table);
    }

    #[test]
    fn a_press_is_initial_press_short_release_and_one_counted_press() {
        let mut held = false;
        assert_eq!(
            sequence(SwitchEvent::Press, true, &mut held),
            [INITIAL, SHORT_RELEASE, complete(1)]
        );
        assert!(!held);
    }

    #[test]
    fn a_multi_press_counts_every_press_and_completes_with_the_total() {
        let mut held = false;
        assert_eq!(
            sequence(SwitchEvent::MultiPress(2), true, &mut held),
            [
                INITIAL,
                SHORT_RELEASE,
                INITIAL,
                ongoing(2),
                SHORT_RELEASE,
                complete(2)
            ]
        );
        assert_eq!(
            sequence(SwitchEvent::MultiPress(3), true, &mut held),
            [
                INITIAL,
                SHORT_RELEASE,
                INITIAL,
                ongoing(2),
                SHORT_RELEASE,
                INITIAL,
                ongoing(3),
                SHORT_RELEASE,
                complete(3)
            ]
        );
        let most = sequence(SwitchEvent::MultiPress(255), true, &mut held);
        assert_eq!(most.len(), 2 + 3 * 254 + 1);
        assert_eq!(most.last(), Some(&complete(255)));
        assert!(!held);
    }

    #[test]
    fn a_long_press_is_held_until_its_release() {
        let mut held = false;
        assert_eq!(
            sequence(SwitchEvent::LongPress, true, &mut held),
            [INITIAL, LONG_PRESS]
        );
        assert!(held);
        assert_eq!(
            sequence(SwitchEvent::LongRelease, true, &mut held),
            [LONG_RELEASE]
        );
        assert!(!held);
    }

    #[test]
    fn a_release_without_a_long_press_reports_nothing() {
        let mut held = false;
        assert_eq!(sequence(SwitchEvent::LongRelease, true, &mut held), []);
        assert_eq!(
            sequence(SwitchEvent::Press, true, &mut held),
            [INITIAL, SHORT_RELEASE, complete(1)]
        );
        // The source's "release" after a short press ends nothing.
        assert_eq!(sequence(SwitchEvent::LongRelease, true, &mut held), []);
        assert!(!held);
    }

    #[test]
    fn a_press_while_held_releases_first() {
        let mut held = true;
        assert_eq!(
            sequence(SwitchEvent::Press, true, &mut held),
            [LONG_RELEASE, INITIAL, SHORT_RELEASE, complete(1)]
        );
        assert!(!held);
        held = true;
        assert_eq!(
            sequence(SwitchEvent::LongPress, true, &mut held),
            [LONG_RELEASE, INITIAL, LONG_PRESS]
        );
        assert!(held);
    }

    #[test]
    fn the_features_follow_the_table() {
        use PartFeature::{SwitchLongPress, SwitchMultiPress, SwitchRelease};
        let features = |table: &[(&str, SwitchEvent)]| switch(None, table).features();
        for (table, expected) in [
            (&[("single", SwitchEvent::Press)][..], &[SwitchRelease][..]),
            (
                &[
                    ("single", SwitchEvent::Press),
                    ("double", SwitchEvent::MultiPress(2)),
                ],
                &[SwitchRelease, SwitchMultiPress],
            ),
            (
                &[("triple", SwitchEvent::MultiPress(3))],
                &[SwitchRelease, SwitchMultiPress],
            ),
            (
                &[
                    ("single", SwitchEvent::Press),
                    ("hold", SwitchEvent::LongPress),
                ],
                &[SwitchRelease, SwitchLongPress],
            ),
            (
                &[
                    ("hold", SwitchEvent::LongPress),
                    ("release", SwitchEvent::LongRelease),
                ],
                &[SwitchRelease, SwitchLongPress],
            ),
            // A long press alone still reports its release: the cluster has no long press
            // without it.
            (
                &[("hold", SwitchEvent::LongPress)],
                &[SwitchRelease, SwitchLongPress],
            ),
            (
                &[
                    ("single", SwitchEvent::Press),
                    ("double", SwitchEvent::MultiPress(2)),
                    ("hold", SwitchEvent::LongPress),
                    ("release", SwitchEvent::LongRelease),
                ],
                &[SwitchRelease, SwitchLongPress, SwitchMultiPress],
            ),
        ] {
            let derived = features(table);
            assert_eq!(derived, expected, "{table:?}");
            // Every combination is one the bridge serves.
            assert_eq!(
                DeviceKind::GenericSwitch.check_features(&derived),
                Ok(()),
                "{table:?}"
            );
            assert_eq!(
                switch(None, table).counts_presses(),
                derived.contains(&SwitchMultiPress)
            );
        }
    }

    #[test]
    fn without_multi_press_a_press_is_initial_press_and_short_release() {
        let mut held = false;
        assert_eq!(
            sequence(SwitchEvent::Press, false, &mut held),
            [INITIAL, SHORT_RELEASE]
        );
        assert_eq!(
            sequence(SwitchEvent::LongPress, false, &mut held),
            [INITIAL, LONG_PRESS]
        );
        assert_eq!(
            sequence(SwitchEvent::Press, false, &mut held),
            [LONG_RELEASE, INITIAL, SHORT_RELEASE]
        );
        assert!(!held);
    }

    #[test]
    fn logged_actions_are_one_short_line() {
        assert_eq!(loggable("single"), "single");
        assert_eq!(loggable("a\nb\u{1b}c"), "a b c");
        let long = "x".repeat(200);
        assert_eq!(loggable(&long).chars().count(), 65);
    }

    /// Whether a list of events is a sequence the Switch cluster allows for a momentary switch
    /// with release and the given long-press and multi-press features, starting and ending as
    /// `held` says. Without multi-press a release ends the press; an event of a feature the
    /// switch does not have is never valid.
    fn valid(events: &[DeviceEvent], long: bool, multi: bool, held: bool) -> Option<bool> {
        #[derive(PartialEq)]
        enum State {
            Idle,
            Pressed,
            Held,
        }
        let mut state = if held { State::Held } else { State::Idle };
        let mut counted = 0_u8;
        for event in events {
            state = match (state, event) {
                (State::Idle, DeviceEvent::InitialPress { position: 1 }) => State::Pressed,
                (State::Pressed, DeviceEvent::LongPress { position: 1 })
                    if long && counted == 0 =>
                {
                    State::Held
                }
                (
                    State::Held,
                    DeviceEvent::LongRelease {
                        previous_position: 1,
                    },
                ) if long => State::Idle,
                (State::Pressed, DeviceEvent::MultiPressOngoing { position: 1, count })
                    if multi && *count == counted + 1 && counted >= 1 =>
                {
                    State::Pressed
                }
                (
                    State::Pressed,
                    DeviceEvent::ShortRelease {
                        previous_position: 1,
                    },
                ) => {
                    if multi {
                        counted += 1;
                    }
                    State::Idle
                }
                (
                    State::Idle,
                    DeviceEvent::MultiPressComplete {
                        previous_position: 1,
                        count,
                    },
                ) if multi && *count == counted && counted >= 1 => {
                    counted = 0;
                    State::Idle
                }
                _ => return None,
            };
        }
        if counted != 0 || state == State::Pressed {
            return None;
        }
        Some(state == State::Held)
    }

    fn any_event() -> impl Strategy<Value = SwitchEvent> {
        prop_oneof![
            Just(SwitchEvent::Press),
            (2_u8..=255).prop_map(SwitchEvent::MultiPress),
            Just(SwitchEvent::LongPress),
            Just(SwitchEvent::LongRelease),
        ]
    }

    proptest! {
        /// Whatever the source sends in whatever order, what is reported is a valid sequence.
        #[test]
        fn any_order_of_events_is_a_valid_sequence(
            events in proptest::collection::vec(any_event(), 1..40)
        ) {
            // The table is what the source sends: its features follow from it.
            let entries: Vec<(&str, SwitchEvent)> =
                events.iter().map(|event| ("action", *event)).collect();
            let table = switch(None, &entries);
            let long = table.features().contains(&PartFeature::SwitchLongPress);
            let multi = table.counts_presses();
            let mut held = false;
            for event in events {
                let before = held;
                let reported = sequence(event, multi, &mut held);
                prop_assert_eq!(valid(&reported, long, multi, before), Some(held), "{:?}", event);
            }
        }

        /// Event names never panic, and what parses prints as it was written.
        #[test]
        fn event_names_round_trip(name in "\\PC{0,24}") {
            if let Ok(event) = SwitchEvent::parse(&name) {
                // Leading zeros are the one difference a name may have.
                prop_assert_eq!(SwitchEvent::parse(&event.name()), Ok(event));
            }
        }

        /// No payload makes the reader fail, and an action is never empty.
        #[test]
        fn any_payload_is_read(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
            for switch in [button(), switch(None, &[("single", SwitchEvent::Press)])] {
                if let Some(action) = switch.action(&bytes) {
                    prop_assert!(!action.trim().is_empty());
                    let _ = switch.event(&action);
                    let _ = loggable(&action);
                }
            }
        }
    }
}
