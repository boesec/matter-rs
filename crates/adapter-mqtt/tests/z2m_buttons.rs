//! The `Zigbee2MQTT` import of buttons and remotes: the `action` exposes of the fixture
//! `fixtures/z2m/buttons.json` become one `generic-switch` part per button, the rendered file
//! reads back as what was mapped, and an imported remote reports its presses on the adapter.
//!
//! The fixture is a device list written for these tests in the format `Zigbee2MQTT` documents,
//! with invented names, models and addresses: a single button, a four-button remote whose
//! values carry the button's number, a dimmer remote that sends commands, and a wall switch
//! that mixes a relay, a thermometer, named buttons and a command.

#![cfg(feature = "z2m-import")]

mod support;

use std::collections::{BTreeMap, BTreeSet};

use matter_rs_adapter_mqtt::events::SwitchEvent;
use matter_rs_adapter_mqtt::mapping::resolve;
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportedDevice, Mapped, map_device,
    parse_device_list, plan_import,
};
use matter_rs_adapter_mqtt::{EventsMapping, Mapping};
use matter_rs_bridge::PartFeature::{self, SwitchLongPress, SwitchMultiPress, SwitchRelease};
use matter_rs_engine::testing::EmittedEvent;
use matter_rs_engine::{ClusterId, EndpointId, EventId, Value};
use serde_json::{Value as Json, json};

use support::{BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, start_broker};

const FIXTURE: &str = include_str!("fixtures/z2m/buttons.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

fn fixture() -> Vec<Device> {
    parse_device_list(FIXTURE.as_bytes()).expect("the fixture is a device list")
}

fn imported_from(devices: &[Device], name: &str) -> ImportedDevice {
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"));
    match map_device(device, &OPTIONS) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

fn imported(name: &str) -> ImportedDevice {
    imported_from(&fixture(), name)
}

/// The fixture device `name` with other values in its `action` expose.
fn with_actions(name: &str, values: &Json) -> Vec<Device> {
    let mut list: Vec<Json> = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    let device = list
        .iter_mut()
        .find(|device| device["friendly_name"] == name)
        .expect("the device is in the fixture");
    let action = device["definition"]["exposes"]
        .as_array_mut()
        .expect("exposes")
        .iter_mut()
        .find(|expose| expose["name"] == "action")
        .expect("an action expose");
    action["values"] = values.clone();
    parse_device_list(Json::Array(list).to_string().as_bytes()).expect("a device list")
}

/// The events table of a button as pairs of action value and event name.
fn table(events: &EventsMapping) -> Vec<(&str, &str)> {
    events
        .map
        .iter()
        .map(|(action, event)| (action.as_str(), event.as_str()))
        .collect()
}

/// Per part: its kind, its label and, for a button, its events table.
type Parts<'a> = Vec<(&'static str, Option<&'a str>, Vec<(&'a str, &'a str)>)>;

fn parts(device: &ImportedDevice) -> Parts<'_> {
    let composed = device.parts.len() > 1;
    device
        .parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let events = if composed {
                device.mapping.parts[index].events.as_ref()
            } else {
                device.mapping.events.as_ref()
            };
            (
                part.kind.name(),
                part.label.as_deref(),
                events.map(table).unwrap_or_default(),
            )
        })
        .collect()
}

#[test]
fn a_single_button_is_one_switch_with_every_gesture() {
    let button = imported("Bedside button");
    assert_eq!(button.id, "z2m-0x0000000000000b01");
    assert_eq!(
        parts(&button),
        [(
            "generic-switch",
            None,
            vec![
                ("double", "multi-press-2"),
                ("hold", "long-press"),
                ("release", "long-release"),
                ("single", "press"),
            ]
        )]
    );
    let events = button.mapping.events.as_ref().expect("an events table");
    assert_eq!(events.status.as_deref(), Some("zigbee2mqtt/Bedside button"));
    assert_eq!(events.path.as_deref(), Some("/action"));
    assert_eq!(events.item, None);
    assert!(button.mapping.items.is_empty() && button.mapping.parts.is_empty());
    assert_eq!(button.not_mapped, ["battery", "linkquality"]);
    assert_eq!(
        button.parts[0].from,
        "action (single, double, hold, release)"
    );
    assert_eq!(
        button.summary(),
        "generic-switch (single, double, hold, release)"
    );

    // The adapter reads the state message of the device as the import mapped it.
    let resolved = resolve(&button.definition()).expect("the mapping resolves");
    let [switch] = resolved.switches.as_slice() else {
        panic!("one switch: {:?}", resolved.switches);
    };
    assert_eq!(switch.multi_press_max(), 2);
    // Every gesture is a feature: release, long press and multi-press.
    assert_eq!(
        resolved.spec.parts[0].features,
        [SwitchRelease, SwitchLongPress, SwitchMultiPress]
    );
    for (value, event) in [
        ("single", SwitchEvent::Press),
        ("double", SwitchEvent::MultiPress(2)),
        ("hold", SwitchEvent::LongPress),
        ("release", SwitchEvent::LongRelease),
    ] {
        let state = json!({ "action": value, "battery": 80, "linkquality": 90 });
        let action = switch
            .action(state.to_string().as_bytes())
            .expect("an action");
        assert_eq!(switch.event(&action), Some(event), "{value}");
    }
    let cleared = json!({ "action": "", "battery": 80 });
    assert_eq!(switch.action(cleared.to_string().as_bytes()), None);
}

#[test]
fn a_remote_with_numbered_buttons_is_one_part_per_button() {
    let remote = imported("Hallway remote");
    let expected: Parts<'_> = ["1", "2", "3", "4"]
        .into_iter()
        .map(|button| ("generic-switch", Some(button), Vec::new()))
        .collect();
    let found = parts(&remote);
    assert_eq!(found.len(), 4);
    for (index, ((kind, label, events), (_, expected_label, _))) in
        found.iter().zip(&expected).enumerate()
    {
        let button = index + 1;
        assert_eq!((*kind, *label), ("generic-switch", *expected_label));
        let expected: Vec<(String, &str)> = vec![
            (format!("{button}_double"), "multi-press-2"),
            (format!("{button}_hold"), "long-press"),
            (format!("{button}_release"), "long-release"),
            (format!("{button}_single"), "press"),
        ];
        let events: Vec<(String, &str)> = events
            .iter()
            .map(|(action, event)| ((*action).to_owned(), *event))
            .collect();
        assert_eq!(events, expected);
    }
    // Every button reads the one state message of the device.
    for part in &remote.mapping.parts {
        let events = part.events.as_ref().expect("an events table");
        assert_eq!(events.status.as_deref(), Some("zigbee2mqtt/Hallway remote"));
        assert_eq!(events.path.as_deref(), Some("/action"));
        assert!(part.items.is_empty());
    }
    assert!(remote.mapping.events.is_none());
    assert_eq!(
        remote.summary(),
        "generic-switch \"1\" (1_single, 1_double, 1_hold, 1_release) + \
         generic-switch \"2\" (2_single, 2_double, 2_hold, 2_release) + \
         generic-switch \"3\" (3_single, 3_double, 3_hold, 3_release) + \
         generic-switch \"4\" (4_single, 4_double, 4_hold, 4_release)"
    );

    let resolved = resolve(&remote.definition()).expect("the mapping resolves");
    assert_eq!(resolved.switches.len(), 4);
    let third = &resolved.switches[2];
    assert_eq!(third.part, 2);
    assert_eq!(third.event("3_double"), Some(SwitchEvent::MultiPress(2)));
    assert_eq!(third.event("2_double"), None);
}

#[test]
fn the_dimmer_values_of_a_remote_are_the_long_press_of_its_up_and_down_buttons() {
    let dimmer = imported("Sofa dimmer");
    assert_eq!(
        parts(&dimmer),
        [
            (
                "generic-switch",
                Some("on"),
                vec![
                    ("brightness_move_up", "long-press"),
                    ("brightness_stop", "long-release"),
                    ("on", "press"),
                ],
            ),
            (
                "generic-switch",
                Some("off"),
                vec![
                    ("brightness_move_down", "long-press"),
                    ("brightness_stop", "long-release"),
                    ("off", "press"),
                ],
            ),
            (
                "generic-switch",
                Some("arrow_left"),
                vec![("arrow_left_click", "press")],
            ),
            (
                "generic-switch",
                Some("arrow_right"),
                vec![("arrow_right_click", "press")],
            ),
        ]
    );
    assert!(dimmer.notes.is_empty(), "{:?}", dimmer.notes);
    assert!(
        dimmer.summary().starts_with(
            "generic-switch \"on\" (on, brightness_move_up, brightness_stop) + \
             generic-switch \"off\" (off, brightness_move_down, brightness_stop) + "
        ),
        "{}",
        dimmer.summary()
    );
    let resolved = resolve(&dimmer.definition()).expect("the mapping resolves");
    assert_eq!(resolved.switches.len(), 4);
    // The one stop value is in both tables: the button that is held reports the release.
    for (switch, move_value) in resolved
        .switches
        .iter()
        .zip(["brightness_move_up", "brightness_move_down"])
    {
        assert_eq!(switch.event(move_value), Some(SwitchEvent::LongPress));
        assert_eq!(
            switch.event("brightness_stop"),
            Some(SwitchEvent::LongRelease)
        );
        assert!(
            resolved.spec.parts[usize::from(switch.part)]
                .features
                .contains(&SwitchLongPress)
        );
    }
    // A command is a press: no long press, no counted presses.
    let arrow = &resolved.switches[2];
    assert_eq!(arrow.event("arrow_left_click"), Some(SwitchEvent::Press));
    assert_eq!(
        resolved.spec.parts[usize::from(arrow.part)].features,
        [SwitchRelease]
    );
}

/// A button as label and events table, owned.
type Found = Vec<(String, Vec<(String, String)>)>;

/// The imported buttons of the fixture device with these action values, and its notes.
fn buttons_of(values: &Json) -> (Found, Vec<String>) {
    let devices = with_actions("Hallway remote", values);
    let device = imported_from(&devices, "Hallway remote");
    let found = parts(&device)
        .into_iter()
        .map(|(_, label, events)| {
            (
                label.unwrap_or("button").to_owned(),
                events
                    .into_iter()
                    .map(|(value, event)| (value.to_owned(), event.to_owned()))
                    .collect(),
            )
        })
        .collect();
    (found, device.notes)
}

fn events_of<'a>(
    found: &'a [(String, Vec<(String, String)>)],
    label: &str,
) -> Vec<(&'a str, &'a str)> {
    found
        .iter()
        .find(|(name, _)| name == label)
        .unwrap_or_else(|| panic!("no button {label:?} in {found:?}"))
        .1
        .iter()
        .map(|(value, event)| (value.as_str(), event.as_str()))
        .collect()
}

#[test]
fn a_movement_goes_to_the_button_that_shares_its_stem() {
    // Rule 1: the label starts with `<stem>_up` or `<stem>_down`, even next to an `on`/`off`.
    let (found, notes) = buttons_of(&json!([
        "on",
        "off",
        "brightness_up_click",
        "brightness_down_click",
        "brightness_move_up",
        "brightness_move_down",
        "brightness_stop"
    ]));
    assert_eq!(found.len(), 4, "{found:?}");
    assert_eq!(
        events_of(&found, "brightness_up"),
        [
            ("brightness_move_up", "long-press"),
            ("brightness_stop", "long-release"),
            ("brightness_up_click", "press"),
        ]
    );
    assert_eq!(events_of(&found, "on"), [("on", "press")]);
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_movement_goes_to_a_button_named_with_an_up_or_down_word() {
    // Rule 2 (the label is the word) and rule 3 (the word is among the label's words).
    for (up, down) in [("up", "down"), ("on", "off"), ("plus", "minus")] {
        let (found, notes) = buttons_of(&json!([
            up,
            down,
            "color_temperature_move_up",
            "color_temperature_move_down",
            "color_temperature_stop"
        ]));
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            events_of(&found, up),
            [
                ("color_temperature_move_up", "long-press"),
                ("color_temperature_stop", "long-release"),
                (up, "press"),
            ]
        );
        assert!(notes.is_empty(), "{notes:?}");
    }
    let (found, _) = buttons_of(&json!([
        "arrow_up_click",
        "arrow_down_click",
        "brightness_move_up",
        "brightness_move_down",
        "brightness_stop"
    ]));
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        events_of(&found, "arrow_down"),
        [
            ("arrow_down_click", "press"),
            ("brightness_move_down", "long-press"),
            ("brightness_stop", "long-release"),
        ]
    );
}

#[test]
fn a_movement_in_one_direction_releases_with_its_stop_only_there() {
    let (found, _) = buttons_of(&json!([
        "on",
        "off",
        "brightness_move_up",
        "brightness_stop"
    ]));
    assert_eq!(found.len(), 2);
    assert_eq!(events_of(&found, "off"), [("off", "press")]);
    assert_eq!(
        events_of(&found, "on"),
        [
            ("brightness_move_up", "long-press"),
            ("brightness_stop", "long-release"),
            ("on", "press"),
        ]
    );
}

#[test]
fn the_stop_of_one_stem_releases_only_the_movements_of_that_stem() {
    let (found, notes) = buttons_of(&json!([
        "up",
        "down",
        "brightness_move_up",
        "color_temperature_move_down",
        "brightness_stop",
        "color_temperature_stop"
    ]));
    assert_eq!(
        events_of(&found, "up"),
        [
            ("brightness_move_up", "long-press"),
            ("brightness_stop", "long-release"),
            ("up", "press"),
        ]
    );
    assert_eq!(
        events_of(&found, "down"),
        [
            ("color_temperature_move_down", "long-press"),
            ("color_temperature_stop", "long-release"),
            ("down", "press"),
        ]
    );
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn dimmer_values_without_a_recognisable_button_are_left_out_and_named() {
    // No up or down button at all: nothing is guessed, and no part is made of a value.
    let (found, notes) = buttons_of(&json!([
        "arrow_left_click",
        "brightness_move_up",
        "brightness_move_down",
        "brightness_stop",
        "hue_move"
    ]));
    assert_eq!(found.len(), 1, "{found:?}");
    // A device with one part carries no label.
    assert_eq!(events_of(&found, "button"), [("arrow_left_click", "press")]);
    assert_eq!(notes.len(), 1, "{notes:?}");
    for value in [
        "`brightness_move_up`",
        "`brightness_move_down`",
        "`brightness_stop`",
        "`hue_move`",
    ] {
        assert!(notes[0].contains(value), "{value} in {notes:?}");
    }
    assert!(notes[0].starts_with("Dimmer values that belong to no button"));

    // Two buttons fit the same direction: no single one can be told.
    let (found, notes) = buttons_of(&json!([
        "up",
        "on",
        "down",
        "brightness_move_up",
        "brightness_move_down",
        "brightness_stop"
    ]));
    assert_eq!(events_of(&found, "up"), [("up", "press")]);
    assert_eq!(events_of(&found, "on"), [("on", "press")]);
    assert_eq!(
        events_of(&found, "down"),
        [
            ("brightness_move_down", "long-press"),
            ("brightness_stop", "long-release"),
            ("down", "press"),
        ]
    );
    assert!(notes[0].contains("`brightness_move_up`"), "{notes:?}");
    assert!(!notes[0].contains("brightness_stop"), "{notes:?}");

    // A button that holds on its own keeps that hold; the movement is not a second one.
    let (found, notes) = buttons_of(&json!(["up_hold", "up_single", "brightness_move_up"]));
    assert_eq!(events_of(&found, "button").len(), 2, "{found:?}");
    assert!(notes[0].contains("`brightness_move_up`"), "{notes:?}");

    // A bare `stop` and values that only look similar stay commands.
    let (found, notes) = buttons_of(&json!(["stop", "brightness_step_up", "move_up"]));
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn only_dimmer_values_make_no_device() {
    let devices = with_actions(
        "Hallway remote",
        &json!(["brightness_move_up", "brightness_stop"]),
    );
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some("Hallway remote"))
        .expect("the device");
    assert!(matches!(
        map_device(device, &OPTIONS),
        Mapped::NotImported(_)
    ));
}

#[test]
fn no_remote_of_the_fixtures_keeps_a_switch_part_per_dimmer_value() {
    for fixture in [
        include_str!("fixtures/z2m/buttons.json"),
        include_str!("fixtures/z2m/buttons-diagnostic.json"),
        include_str!("fixtures/z2m/devices.json"),
    ] {
        let devices = parse_device_list(fixture.as_bytes()).expect("a device list");
        for device in &devices {
            let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
                continue;
            };
            for part in &device.parts {
                if part.kind.name() != "generic-switch" {
                    continue;
                }
                let label = part.label.as_deref().unwrap_or("");
                assert!(
                    !label.contains("_move") && !label.ends_with("_stop"),
                    "{}: a part {label:?}",
                    device.friendly_name
                );
            }
        }
    }
}

#[test]
fn a_mixed_device_keeps_its_other_parts_and_groups_what_it_can() {
    let wall = imported("Kitchen wall switch");
    assert_eq!(
        parts(&wall),
        [
            ("on-off-plug-in-unit", None, vec![]),
            (
                "generic-switch",
                Some("left"),
                vec![("double_left", "multi-press-2"), ("single_left", "press")]
            ),
            (
                "generic-switch",
                Some("right"),
                vec![
                    ("hold_right", "long-press"),
                    ("release_right", "long-release"),
                    ("single_right", "press"),
                ]
            ),
            (
                "generic-switch",
                Some("button_3"),
                vec![("button_3_triple", "multi-press-3")]
            ),
            ("generic-switch", Some("toggle"), vec![("toggle", "press")]),
            ("temperature-sensor", None, vec![]),
        ]
    );
    // The other exposes are mapped as before.
    assert!(wall.mapping.parts[0].items.contains_key("on-off"));
    assert_eq!(
        wall.mapping.parts[5].items["temperature"].factor,
        Some(100.0)
    );
    // A release without a hold of its button is left out and named; a repeated and an empty
    // value are dropped.
    assert_eq!(
        wall.notes,
        [
            "Action values that are not mapped: `release_left`, `long_release` (a release \
             without a hold or long press of its button, or a value that cannot be a label)."
        ]
    );
    assert_eq!(wall.not_mapped, ["linkquality"]);
    let resolved = resolve(&wall.definition()).expect("the mapping resolves");
    let maxima: Vec<(u16, u8)> = resolved
        .switches
        .iter()
        .map(|switch| (switch.part, switch.multi_press_max()))
        .collect();
    assert_eq!(maxima, [(1, 2), (2, 2), (3, 3), (4, 2)]);
    // Each button has the features of its own gestures.
    let features: Vec<&[PartFeature]> = resolved
        .spec
        .parts
        .iter()
        .map(|part| part.features.as_slice())
        .collect();
    assert_eq!(
        features,
        [
            &[][..],
            &[SwitchRelease, SwitchMultiPress],
            &[SwitchRelease, SwitchLongPress],
            &[SwitchRelease, SwitchMultiPress],
            &[SwitchRelease],
            &[],
        ]
    );
}

#[test]
fn gestures_are_recognised_with_the_name_before_or_after() {
    for (values, expected) in [
        // A long release with and without a name is not the release of a button `long`.
        (
            json!(["long", "long_release"]),
            vec![(
                "button",
                vec![("long", "long-press"), ("long_release", "long-release")],
            )],
        ),
        // A device that reports its short press only as a release: the plain release is the
        // short press, the release of its own ends the long press.
        (
            json!([
                "button_a_release",
                "button_a_longpress",
                "button_a_longpress_release"
            ]),
            vec![(
                "button_a",
                vec![
                    ("button_a_longpress", "long-press"),
                    ("button_a_longpress_release", "long-release"),
                    ("button_a_release", "press"),
                ],
            )],
        ),
        (
            json!(["up_hold", "up_hold_release", "up_long_release"]),
            vec![(
                "up",
                vec![
                    ("up_hold", "long-press"),
                    ("up_hold_release", "long-release"),
                    ("up_long_release", "long-release"),
                ],
            )],
        ),
        (
            json!(["single_both", "quadruple_both", "TRIPLE"]),
            vec![
                (
                    "both",
                    vec![
                        ("quadruple_both", "multi-press-4"),
                        ("single_both", "press"),
                    ],
                ),
                ("button", vec![("TRIPLE", "multi-press-3")]),
            ],
        ),
        // A word that only contains a gesture is a command.
        (
            json!(["singles", "hold-on", "doubled_up"]),
            vec![
                ("singles", vec![("singles", "press")]),
                ("hold-on", vec![("hold-on", "press")]),
                ("doubled_up", vec![("doubled_up", "press")]),
            ],
        ),
        // A command and a button of the same name stay apart.
        (
            json!(["on", "on_hold", "on_release"]),
            vec![
                ("on", vec![("on", "press")]),
                (
                    "on",
                    vec![("on_hold", "long-press"), ("on_release", "long-release")],
                ),
            ],
        ),
    ] {
        let devices = with_actions("Hallway remote", &values);
        let device = imported_from(&devices, "Hallway remote");
        let found: Vec<(&str, Vec<(&str, &str)>)> = parts(&device)
            .into_iter()
            .map(|(_, label, events)| {
                // A single part carries no label; the fixture's cases with one part name it.
                (label.unwrap_or("button"), events)
            })
            .collect();
        let expected = if expected.len() == 1 {
            vec![("button", expected[0].1.clone())]
        } else {
            expected
        };
        assert_eq!(found, expected, "{values}");
        resolve(&device.definition()).expect("the mapping resolves");
    }
}

#[test]
fn nothing_is_made_of_values_that_cannot_be_buttons() {
    let reason = |values: Json| {
        let devices = with_actions("Bedside button", &values);
        let device = devices
            .iter()
            .find(|device| device.friendly_name.as_deref() == Some("Bedside button"))
            .expect("the device");
        match map_device(device, &OPTIONS) {
            Mapped::NotImported(refused) => refused.reason,
            other => panic!("{values} is imported: {other:?}"),
        }
    };
    assert!(
        reason(json!([])).contains(
            "`action`: the exposes list no action values, which the buttons are made from"
        ),
        "{}",
        reason(json!([]))
    );
    assert!(
        reason(json!("single")).contains("the exposes list no action values"),
        "a value list that is no list"
    );
    assert!(
        reason(json!(["release", "", "  ", "bad\nvalue"]))
            .contains("`action`: none of its action values can be the press of a button"),
        "{}",
        reason(json!(["release", "", "  "]))
    );
    // More buttons than a device has parts.
    let many: Vec<String> = (0..80).map(|index| format!("scene_{index}")).collect();
    assert!(
        reason(json!(many)).contains(
            "`action`: its action values make 80 buttons, and a device has at most 64 parts"
        ),
        "{}",
        reason(json!(many))
    );

    // Labels are cut to what a controller takes, and the value stays whole.
    let long = "scene_recall_from_the_group_of_the_living_room";
    let devices = with_actions("Bedside button", &json!([long, "single"]));
    let device = imported_from(&devices, "Bedside button");
    let found = parts(&device);
    assert_eq!(found[0].1, Some("scene_recall_from_the_group_of_t"));
    assert_eq!(found[0].2, [(long, "press")]);
    resolve(&device.definition()).expect("the mapping resolves");
}

fn tables(text: &str) -> toml::Table {
    let file: toml::Table = text.parse().expect("the devices file is TOML");
    file["devices"].as_table().expect("a table").clone()
}

#[test]
fn the_written_file_reads_back_and_the_report_lists_the_grouping() {
    let plan = plan_import(&fixture(), None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert_eq!(plan.report.added.len(), 4);
    assert!(plan.report.not_imported.is_empty());
    let text = &plan.append;
    let tables = tables(text);
    for device in &fixture() {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            panic!("every device of the fixture is imported");
        };
        let table = tables[&device.id].as_table().expect("a table");
        let mapping: Mapping = table["mapping"].clone().try_into().expect("a mapping");
        assert_eq!(mapping, device.mapping, "{}", device.id);
        let labels: Vec<Option<&str>> = match table.get("parts") {
            Some(parts) => parts
                .as_array()
                .expect("an array")
                .iter()
                .map(|part| part.get("label").and_then(toml::Value::as_str))
                .collect(),
            None => vec![None],
        };
        let expected: Vec<Option<&str>> = device
            .parts
            .iter()
            .map(|part| part.label.as_deref())
            .collect();
        assert_eq!(labels, expected, "{}", device.id);
    }

    for expected in [
        "# Bedside button (0x0000000000000b01): Clickit CK-1B, Wireless button\n\
         # Mapped: action (single, double, hold, release) -> generic-switch.\n\
         # Not mapped: battery, linkquality.\n\
         [devices.z2m-0x0000000000000b01]\n\
         kind = \"generic-switch\"\n",
        "[devices.z2m-0x0000000000000b01.mapping.events]\n\
         status = \"zigbee2mqtt/Bedside button\"\n\
         path = \"/action\"\n\
         map = { double = \"multi-press-2\", hold = \"long-press\", release = \"long-release\", \
         single = \"press\" }\n",
        "    { kind = \"generic-switch\", label = \"1\" },\n",
        "[[devices.z2m-0x0000000000000b02.mapping.parts]]\n\n\
         [devices.z2m-0x0000000000000b02.mapping.parts.events]\n\
         status = \"zigbee2mqtt/Hallway remote\"\n\
         path = \"/action\"\n\
         map = { 1_double = \"multi-press-2\", 1_hold = \"long-press\", 1_release = \
         \"long-release\", 1_single = \"press\" }\n",
        "# Mapped: action (on, brightness_move_up, brightness_stop) \"on\" -> generic-switch; action \
         (off,\n",
        "# Mapped: switch (state) -> on-off-plug-in-unit; action (single_left, double_left) \
         \"left\" ->\n",
        "# Action values that are not mapped: `release_left`, `long_release`",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }

    let shown = plan.report.to_string();
    for expected in [
        "  z2m-0x0000000000000b01 \"Bedside button\": generic-switch (single, double, hold, \
         release)",
        "  z2m-0x0000000000000b02 \"Hallway remote\": generic-switch \"1\" (1_single, \
         1_double, 1_hold, 1_release) + generic-switch \"2\" (",
        "  z2m-0x0000000000000b03 \"Sofa dimmer\": generic-switch \"on\" (on, brightness_move_up, \
         brightness_stop) + \
         generic-switch \"off\" (off, brightness_move_down, brightness_stop) + ",
        "  z2m-0x0000000000000b04 \"Kitchen wall switch\": on-off-plug-in-unit + \
         generic-switch \"left\" (single_left, double_left) + generic-switch \"right\" \
         (single_right, hold_right, release_right) + generic-switch \"button_3\" \
         (button_3_triple) + generic-switch \"toggle\" (toggle) + temperature-sensor",
    ] {
        assert!(shown.contains(expected), "missing {expected:?} in\n{shown}");
    }
}

#[test]
fn a_later_import_leaves_buttons_alone_and_reports_other_action_values() {
    let first = plan_import(&fixture(), None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    let second =
        plan_import(&fixture(), Some(&first.append), &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert!(second.append.is_empty(), "{}", second.append);
    assert_eq!(second.report.unchanged.len(), 4);
    assert!(
        second.report.differing.is_empty(),
        "{:?}",
        second.report.differing
    );

    // The device now lists another gesture: the table is reported, not changed.
    let more = with_actions(
        "Bedside button",
        &json!(["single", "double", "triple", "hold", "release"]),
    );
    let third =
        plan_import(&more, Some(&first.append), &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert!(third.append.is_empty(), "{}", third.append);
    let differing: BTreeMap<&str, &str> = third
        .report
        .differing
        .iter()
        .map(|entry| (entry.name.as_str(), entry.detail.as_str()))
        .collect();
    assert_eq!(
        differing,
        BTreeMap::from([(
            "Bedside button",
            "the buttons of the table read the action values `double`, `hold`, `release`, \
             `single`, the exposes now group `double`, `hold`, `release`, `single`, `triple`"
        )])
    );
}

const SWITCH: ClusterId = ClusterId::new(0x003B);

/// The Switch cluster events of an endpoint as event id, position and count.
fn switch_events(harness: &Harness, endpoint: u16) -> Vec<(u32, Value)> {
    harness
        .fake
        .event_log()
        .into_iter()
        .filter(|event| event.endpoint == EndpointId::new(endpoint) && event.cluster == SWITCH)
        .map(|EmittedEvent { event, payload, .. }| {
            let id = (1..=6)
                .find(|id| EventId::new(*id) == event)
                .expect("a switch event");
            (id, payload)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_remote_reports_the_presses_of_its_buttons() {
    const PARENT: u16 = 2;
    // The parts follow the parent: buttons 1 to 4.
    const BUTTON_2: u16 = 4;
    const BUTTON_4: u16 = 6;
    let remote = imported("Hallway remote");
    let port = start_broker();
    let z2m = TestClient::connect(port, "z2m").await;
    z2m.publish("zigbee2mqtt/bridge/state", "{\"state\":\"online\"}", true)
        .await;
    z2m.publish(
        "zigbee2mqtt/Hallway remote/availability",
        "{\"state\":\"online\"}",
        true,
    )
    .await;
    let harness = Harness::start(config(port, ""), vec![remote.definition()]).await;
    // A remote has nothing but events: it is reachable as soon as Zigbee2MQTT says so, and
    // from then on the adapter follows the device's topic.
    harness
        .wait_value(PARENT, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;

    let position = |position: u8| Value::Struct(vec![(0, Value::U8(position))]);
    let counted = |count: u8| Value::Struct(vec![(0, Value::U8(1)), (1, Value::U8(count))]);
    for value in ["2_double", "4_hold", "", "4_release"] {
        let state = json!({ "action": value, "battery": 74, "linkquality": 101 });
        z2m.publish("zigbee2mqtt/Hallway remote", &state.to_string(), false)
            .await;
    }
    harness
        .wait_for(|| switch_events(&harness, BUTTON_4).len() >= 3)
        .await;
    assert_eq!(
        switch_events(&harness, BUTTON_2),
        [
            (1, position(1)),
            (3, position(1)),
            (1, position(1)),
            (5, counted(2)),
            (3, position(1)),
            (6, counted(2)),
        ]
    );
    assert_eq!(
        switch_events(&harness, BUTTON_4),
        [(1, position(1)), (2, position(1)), (4, position(1))]
    );
    for untouched in [PARENT, 3, 5] {
        assert!(switch_events(&harness, untouched).is_empty());
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dimmer_remote_holds_one_button_and_the_shared_stop_releases_it() {
    const PARENT: u16 = 2;
    // The parts follow the parent: on, off, two arrows.
    const ON: u16 = 3;
    const OFF: u16 = 4;
    let remote = imported("Sofa dimmer");
    let port = start_broker();
    let z2m = TestClient::connect(port, "z2m").await;
    z2m.publish("zigbee2mqtt/bridge/state", "{\"state\":\"online\"}", true)
        .await;
    z2m.publish(
        "zigbee2mqtt/Sofa dimmer/availability",
        "{\"state\":\"online\"}",
        true,
    )
    .await;
    let harness = Harness::start(config(port, ""), vec![remote.definition()]).await;
    harness
        .wait_value(PARENT, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;

    let position = |position: u8| Value::Struct(vec![(0, Value::U8(position))]);
    for value in ["brightness_move_down", "brightness_stop"] {
        let state = json!({ "action": value, "battery": 74 });
        z2m.publish("zigbee2mqtt/Sofa dimmer", &state.to_string(), false)
            .await;
    }
    harness
        .wait_for(|| switch_events(&harness, OFF).len() >= 3)
        .await;
    // InitialPress, LongPress, LongRelease on the down button; the up button saw the stop
    // too and, not being held, reports nothing.
    assert_eq!(
        switch_events(&harness, OFF),
        [(1, position(1)), (2, position(1)), (4, position(1))]
    );
    assert!(switch_events(&harness, ON).is_empty());
    harness.shutdown().await;
}
