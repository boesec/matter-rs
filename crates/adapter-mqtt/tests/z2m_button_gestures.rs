//! One physical button is one part, whatever words the source uses for its gestures: `press`,
//! `click`, `press_released` and `hold_released` are gestures like `single` and `hold`, and
//! the action value `none` ("no action") is no button. The devices are the ones of
//! `fixtures/z2m/buttons-diagnostic.json`, with the action values that real remotes send.

#![cfg(feature = "z2m-import")]

use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportedDevice, Mapped, map_device,
    parse_device_list,
};
use serde_json::{Value as Json, json};

const FIXTURE: &str = include_str!("fixtures/z2m/buttons-diagnostic.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

/// The fixture device `name`, imported as it is or with other action values.
fn imported(name: &str, values: Option<Json>) -> ImportedDevice {
    let mut list: Vec<Json> = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    let device = list
        .iter_mut()
        .find(|device| device["friendly_name"] == name)
        .expect("the device is in the fixture");
    if let Some(values) = values {
        let action = device["definition"]["exposes"]
            .as_array_mut()
            .expect("exposes")
            .iter_mut()
            .find(|expose| expose["name"] == "action")
            .expect("an action expose");
        action["values"] = values;
    }
    let devices: Vec<Device> =
        parse_device_list(Json::Array(list).to_string().as_bytes()).expect("a device list");
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .expect("the device");
    match map_device(device, &OPTIONS) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

/// Per part: its label and its action values with their events, sorted.
fn buttons(device: &ImportedDevice) -> Vec<(String, Vec<(String, String)>)> {
    let composed = device.parts.len() > 1;
    let mut result: Vec<_> = device
        .parts
        .iter()
        .enumerate()
        .filter(|(_, part)| part.kind.name() == "generic-switch")
        .map(|(index, part)| {
            let events = if composed {
                device.mapping.parts[index].events.as_ref()
            } else {
                device.mapping.events.as_ref()
            }
            .expect("an events table");
            let mut table: Vec<(String, String)> = events
                .map
                .iter()
                .map(|(value, event)| (value.clone(), event.clone()))
                .collect();
            table.sort();
            // A device of one part carries no label.
            (part.label.clone().unwrap_or_default(), table)
        })
        .collect();
    result.sort();
    result
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = list
        .iter()
        .map(|(value, event)| (value.to_string(), event.to_string()))
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn a_hue_dimmer_is_one_part_per_button() {
    let device = imported(
        "button-4",
        Some(json!([
            "on_press",
            "on_hold",
            "on_hold_release",
            "up_press",
            "up_hold",
            "up_hold_release",
            "down_press",
            "down_hold",
            "down_hold_release",
            "off_press",
            "off_hold",
            "off_hold_release"
        ])),
    );
    let parts = buttons(&device);
    assert_eq!(parts.len(), 4, "{parts:?}");
    for (label, table) in &parts {
        let press = format!("{label}_press");
        let hold = format!("{label}_hold");
        let release = format!("{label}_hold_release");
        assert_eq!(
            *table,
            pairs(&[
                (&press, "press"),
                (&hold, "long-press"),
                (&release, "long-release")
            ]),
            "{label}"
        );
    }
}

#[test]
fn an_ikea_remote_is_one_part_per_button() {
    let device = imported(
        "button-4",
        Some(json!([
            "arrow_left_click",
            "arrow_left_hold",
            "arrow_left_release",
            "arrow_right_click",
            "arrow_right_hold",
            "arrow_right_release"
        ])),
    );
    assert_eq!(
        buttons(&device),
        vec![
            (
                String::from("arrow_left"),
                pairs(&[
                    ("arrow_left_click", "press"),
                    ("arrow_left_hold", "long-press"),
                    ("arrow_left_release", "long-release")
                ])
            ),
            (
                String::from("arrow_right"),
                pairs(&[
                    ("arrow_right_click", "press"),
                    ("arrow_right_hold", "long-press"),
                    ("arrow_right_release", "long-release")
                ])
            ),
        ]
    );
}

#[test]
fn a_wall_switch_with_two_rockers_is_one_part_per_rocker() {
    let device = imported(
        "button-4",
        Some(json!([
            "press_released_left",
            "hold_left",
            "hold_released_left",
            "press_released_right",
            "hold_right",
            "hold_released_right"
        ])),
    );
    assert_eq!(
        buttons(&device),
        vec![
            (
                String::from("left"),
                pairs(&[
                    ("press_released_left", "press"),
                    ("hold_left", "long-press"),
                    ("hold_released_left", "long-release")
                ])
            ),
            (
                String::from("right"),
                pairs(&[
                    ("press_released_right", "press"),
                    ("hold_right", "long-press"),
                    ("hold_released_right", "long-release")
                ])
            ),
        ]
    );
}

#[test]
fn a_remote_with_press_hold_and_release_is_one_button_beside_its_commands() {
    // The real fixture device: `on`, `off` (commands), `press`, `hold`, `release`.
    let device = imported("button-1", None);
    assert_eq!(
        buttons(&device),
        vec![
            (
                String::from("button"),
                pairs(&[
                    ("press", "press"),
                    ("hold", "long-press"),
                    ("release", "long-release")
                ])
            ),
            (String::from("off"), pairs(&[("off", "press")])),
            (String::from("on"), pairs(&[("on", "press")])),
        ]
    );
}

#[test]
fn the_press_and_hold_words_of_one_button_with_the_name_after_them() {
    let device = imported(
        "button-4",
        Some(json!(["press_left", "hold_left", "hold_released_left"])),
    );
    assert_eq!(
        buttons(&device),
        vec![(
            String::new(),
            pairs(&[
                ("press_left", "press"),
                ("hold_left", "long-press"),
                ("hold_released_left", "long-release")
            ])
        )]
    );
}

#[test]
fn a_contact_sensor_has_one_button_and_no_part_for_none() {
    // The real fixture device: `long_press`, `single_press`, `none`.
    let sensor = imported("button-2", None);
    assert_eq!(
        buttons(&sensor),
        vec![(
            String::from("press"),
            pairs(&[("long_press", "long-press"), ("single_press", "press")])
        )]
    );
    assert!(sensor.parts.iter().all(|part| {
        !part
            .label
            .as_deref()
            .is_some_and(|l| l.eq_ignore_ascii_case("none"))
    }));
    assert!(
        sensor.notes.iter().any(|note| note.contains("`none`")),
        "{:?}",
        sensor.notes
    );
}

#[test]
fn none_is_never_a_button_in_any_case() {
    let device = imported("button-4", Some(json!(["None", "NONE", "single"])));
    let parts = buttons(&device);
    assert_eq!(parts.len(), 1, "{parts:?}");
    assert!(device.notes.iter().any(|note| note.contains("`None`")));
}
