//! Real `Zigbee2MQTT` marks the `action` expose of every button with `"category": "diagnostic"`.
//! The fixture `fixtures/z2m/buttons-diagnostic.json` keeps the expose structure of four such
//! models (a Philips dimmer switch, a Bosch four-button remote, a Bosch contact sensor and an
//! IKEA dimmer remote) under neutral names and addresses. The import still makes buttons of
//! them, and still leaves the other categorised exposes out.

#![cfg(feature = "z2m-import")]

use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportedDevice, Mapped, map_device,
    parse_device_list,
};

const FIXTURE: &str = include_str!("fixtures/z2m/buttons-diagnostic.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

fn imported(name: &str) -> ImportedDevice {
    let devices: Vec<Device> = parse_device_list(FIXTURE.as_bytes()).expect("a device list");
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"));
    match map_device(device, &OPTIONS) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

fn kinds(device: &ImportedDevice) -> Vec<&'static str> {
    device.parts.iter().map(|part| part.kind.name()).collect()
}

#[test]
fn the_fixture_really_marks_every_action_expose_as_a_diagnostic() {
    let list: Vec<serde_json::Value> = serde_json::from_str(FIXTURE).expect("JSON");
    let mut actions = 0;
    for device in &list {
        for expose in device["definition"]["exposes"].as_array().expect("exposes") {
            if expose["name"] == "action" {
                actions += 1;
                assert_eq!(expose["category"], "diagnostic");
            }
        }
    }
    assert_eq!(actions, 4);
}

#[test]
fn a_diagnostic_action_expose_still_makes_buttons() {
    for name in ["button-1", "button-3", "button-4"] {
        let device = imported(name);
        assert!(
            kinds(&device).iter().all(|kind| *kind == "generic-switch"),
            "{name}: {:?}",
            kinds(&device)
        );
        assert!(!device.parts.is_empty(), "{name} has no button");
        assert!(
            !device.not_mapped.iter().any(|expose| expose == "action"),
            "{name}: {:?}",
            device.not_mapped
        );
    }
    // The four-button Bosch remote: one button per corner.
    assert_eq!(imported("button-3").parts.len(), 4);
}

#[test]
fn a_contact_sensor_with_an_action_gets_its_buttons_beside_the_contact() {
    let sensor = imported("button-2");
    let kinds = kinds(&sensor);
    assert!(kinds.contains(&"contact-sensor"), "{kinds:?}");
    assert!(kinds.contains(&"generic-switch"), "{kinds:?}");
    // The other categorised exposes stay out.
    assert!(sensor.not_mapped.iter().any(|name| name == "battery_low"));
    assert!(!sensor.not_mapped.iter().any(|name| name == "action"));
}

#[test]
fn the_four_button_remote_has_a_short_and_a_long_press_per_button() {
    let remote = imported("button-3");
    assert_eq!(remote.parts.len(), 4);
    for (part, mapped) in remote.parts.iter().zip(&remote.mapping.parts) {
        let label = part.label.as_deref().expect("a label");
        let events = mapped.events.as_ref().expect("an events table");
        let mut table: Vec<(&str, &str)> = events
            .map
            .iter()
            .map(|(value, event)| (value.as_str(), event.as_str()))
            .collect();
        table.sort_unstable();
        let release = format!("{label}_release");
        let long = format!("{label}_longpress");
        let long_release = format!("{label}_longpress_release");
        let mut expected = vec![
            (release.as_str(), "press"),
            (long.as_str(), "long-press"),
            (long_release.as_str(), "long-release"),
        ];
        expected.sort_unstable();
        assert_eq!(table, expected, "{label}");
    }
    assert!(remote.notes.is_empty(), "{:?}", remote.notes);
}
