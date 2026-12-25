//! The `Zigbee2MQTT` import: the device list fixture through the mapping, the rendered devices
//! file, the re-import rules, the read from a broker, and the imported devices on the adapter.
//!
//! The fixture `fixtures/z2m/devices.json` is a device list written for these tests in the
//! format `Zigbee2MQTT` documents, with invented names, models and addresses. It has every
//! supported device kind, composed devices, and devices and exposes the import leaves out.

#![cfg(feature = "z2m-import")]

mod support;

use std::collections::BTreeSet;
use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_mqtt::mapping::resolve;
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, FetchError, ID_PREFIX, ImportOptions, ImportPlan, ImportedDevice,
    Mapped, MergeError, bridge_info_topic, device_id, devices_topic, fetch_device_list,
    fetch_import_data, map_device, parse_bridge_info, parse_device_list, plan_import,
};
use matter_rs_adapter_mqtt::{Mapping, ValueType, payload};
use matter_rs_bridge::DeviceKind;
use matter_rs_engine::{CommandId, EndpointId, Value};
use serde_json::{Value as Json, json};

use support::{
    BRIDGED_DEVICE, Harness, LEVEL_CONTROL, MEASURED, ON_OFF, REACHABLE, TEMPERATURE, TestClient,
    config, start_broker, start_broker_for_payloads,
};

const FIXTURE: &str = include_str!("fixtures/z2m/devices.json");
const INFO_ENABLED: &str = include_str!("fixtures/z2m/bridge-info-enabled.json");
const INFO_DISABLED: &str = include_str!("fixtures/z2m/bridge-info-disabled.json");
const INFO_UNKNOWN: &str = include_str!("fixtures/z2m/bridge-info-unknown.json");
const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

fn fixture() -> Vec<Device> {
    parse_device_list(FIXTURE.as_bytes()).expect("the fixture is a device list")
}

/// The fixture as JSON, to change it for a test.
fn fixture_json() -> Vec<Json> {
    serde_json::from_str(FIXTURE).expect("the fixture is JSON")
}

fn devices_of(json: &[Json]) -> Vec<Device> {
    parse_device_list(Json::from(json.to_vec()).to_string().as_bytes()).expect("a device list")
}

fn by_name<'a>(devices: &'a [Device], name: &str) -> &'a Device {
    devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"))
}

fn imported(name: &str) -> ImportedDevice {
    match map_device(by_name(&fixture(), name), &OPTIONS) {
        Mapped::Imported(device) => *device,
        other => panic!("{name:?} is not imported: {other:?}"),
    }
}

fn reason(name: &str) -> String {
    match map_device(by_name(&fixture(), name), &OPTIONS) {
        Mapped::NotImported(not_imported) => not_imported.reason,
        other => panic!("{name:?} is not refused: {other:?}"),
    }
}

fn plan(devices: &[Device], existing: Option<&str>) -> ImportPlan {
    plan_import(devices, existing, &BTreeSet::new(), &OPTIONS).expect("the import plans")
}

/// The value an attribute of a single device takes from a state message of the device.
fn inbound(device: &ImportedDevice, attribute: &str, state: &Json) -> Value {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved
        .item(0, attribute)
        .expect("the attribute is mapped");
    assert_eq!(
        item.status_topic.as_deref(),
        Some(format!("zigbee2mqtt/{}", device.friendly_name).as_str())
    );
    item.transform()
        .inbound(item.attribute.value_type, Some(state.clone()))
        .unwrap_or_else(|rejected| panic!("{attribute} from {state}: {rejected}"))
}

/// The message a `set` of an attribute publishes.
fn outbound(device: &ImportedDevice, attribute: &str, value: &Value) -> Json {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved
        .item(0, attribute)
        .expect("the attribute is mapped");
    assert_eq!(
        item.set_topic.as_deref(),
        Some(format!("zigbee2mqtt/{}/set", device.friendly_name).as_str())
    );
    item.transform()
        .outbound(item.attribute.value_type, value)
        .expect("the value has a wire form")
}

// --- Mapping per kind ---------------------------------------------------------------------

#[test]
fn ids_come_from_the_ieee_address() {
    assert_eq!(
        device_id("0x0000000000000A01").as_deref(),
        Some("z2m-0x0000000000000a01")
    );
    for bad in [
        "",
        "0x",
        "0000000000000a01",
        "0x0000000000000a0",
        "0x0000000000000a0g",
        "0x0000000000000a011",
    ] {
        assert_eq!(device_id(bad), None, "{bad}");
    }
    let lamp = imported("Desk lamp");
    assert_eq!(lamp.id, "z2m-0x0000000000000a02");
    assert_eq!(lamp.mapping.source, "zigbee2mqtt/0x0000000000000a02");
    assert!(lamp.id.starts_with(ID_PREFIX));
}

#[test]
fn on_off_light() {
    let light = imported("Hallway ceiling");
    assert_eq!(light.kinds(), ["on-off-light"]);
    assert_eq!(light.name, "Hallway ceiling");
    assert_eq!(light.mapping.items.len(), 1);
    assert_eq!(
        inbound(&light, "on-off", &json!({"state": "ON", "linkquality": 80})),
        Value::Bool(true)
    );
    assert_eq!(
        inbound(&light, "on-off", &json!({"state": "OFF"})),
        Value::Bool(false)
    );
    assert_eq!(
        outbound(&light, "on-off", &Value::Bool(true)),
        json!({"state": "ON"})
    );
    assert_eq!(
        outbound(&light, "on-off", &Value::Bool(false)),
        json!({"state": "OFF"})
    );
    assert_eq!(light.not_mapped, ["linkquality"]);
}

#[test]
fn dimmable_light() {
    let lamp = imported("Desk lamp");
    assert_eq!(lamp.kinds(), ["dimmable-light"]);
    let state = json!({"state": "ON", "brightness": 128});
    assert_eq!(inbound(&lamp, "level", &state), Value::U8(128));
    // Zigbee's 0 is below the smallest Matter level.
    assert_eq!(
        inbound(&lamp, "level", &json!({"brightness": 0})),
        Value::U8(1)
    );
    assert_eq!(
        outbound(&lamp, "level", &Value::U8(200)),
        json!({"brightness": 200})
    );
    // The Zigbee range needs no transform; another range is scaled.
    assert_eq!(lamp.mapping.items["level"].scale, None);
    let wide = imported("Küche/Unterschrank");
    assert_eq!(wide.mapping.items["level"].scale, Some([0.0, 255.0]));
    assert_eq!(
        inbound(&wide, "level", &json!({"brightness": 255})),
        Value::U8(254)
    );
    assert_eq!(
        outbound(&wide, "level", &Value::U8(254)),
        json!({"brightness": 255})
    );
    assert_eq!(lamp.not_mapped, ["power_on_behavior", "linkquality"]);
}

#[test]
fn color_temperature_light() {
    let spots = imported("Kitchen spots");
    assert_eq!(spots.kinds(), ["color-temperature-light"]);
    assert_eq!(
        inbound(&spots, "color-temperature", &json!({"color_temp": 370})),
        Value::U16(370)
    );
    assert_eq!(
        outbound(&spots, "color-temperature", &Value::U16(250)),
        json!({"color_temp": 250})
    );
    // The physical bounds the bridge requires come from the exposed range.
    assert_eq!(
        spots.mapping.items["color-temperature-min"].value,
        Some(json!(153))
    );
    assert_eq!(
        spots.mapping.items["color-temperature-max"].value,
        Some(json!(500))
    );
    assert_eq!(spots.not_mapped, ["color_temp_startup", "linkquality"]);
}

#[test]
fn extended_color_light() {
    let strip = imported("Sofa strip");
    assert_eq!(strip.kinds(), ["extended-color-light"]);
    let state = json!({
        "state": "ON", "brightness": 254, "color_temp": 300, "color_mode": "xy",
        "color": {"x": 0.5, "y": 0.25, "hue": 180, "saturation": 50}
    });
    assert_eq!(inbound(&strip, "color-x", &state), Value::U16(32768));
    assert_eq!(inbound(&strip, "color-y", &state), Value::U16(16384));
    assert_eq!(inbound(&strip, "hue", &state), Value::U8(127));
    assert_eq!(inbound(&strip, "saturation", &state), Value::U8(127));
    assert_eq!(
        outbound(&strip, "hue", &Value::U8(254)),
        json!({"color": {"hue": 360}})
    );
    assert_eq!(
        outbound(&strip, "saturation", &Value::U8(0)),
        json!({"color": {"saturation": 0}})
    );
    assert_eq!(
        outbound(&strip, "color-x", &Value::U16(32768)),
        json!({"color": {"x": 0.5}})
    );
    assert_eq!(
        strip.mapping.items["color-temperature-min"].value,
        Some(json!(150))
    );
    assert_eq!(strip.mapping.items.len(), 9);
    assert!(strip.notes.is_empty(), "{:?}", strip.notes);
}

#[test]
fn a_colour_light_without_a_colour_temperature_is_dimmable() {
    // The extended colour light requires a colour temperature; none is invented.
    let globe = imported("Mood globe");
    assert_eq!(globe.kinds(), ["dimmable-light"]);
    assert_eq!(
        globe.mapping.items.keys().collect::<Vec<_>>(),
        ["level", "on-off"]
    );
    assert_eq!(globe.notes.len(), 1);
    assert!(
        globe.notes[0].contains("colour is not mapped"),
        "{:?}",
        globe.notes
    );
}

#[test]
fn plug() {
    let plug = imported("Coffee plug");
    assert_eq!(plug.kinds(), ["on-off-plug-in-unit"]);
    assert_eq!(
        inbound(&plug, "on-off", &json!({"state": "ON", "power": 812.4})),
        Value::Bool(true)
    );
    assert_eq!(
        outbound(&plug, "on-off", &Value::Bool(false)),
        json!({"state": "OFF"})
    );
    assert_eq!(
        plug.not_mapped,
        ["power", "energy", "power_on_behavior", "linkquality"]
    );
}

#[test]
fn contact_sensor() {
    let door = imported("Balcony door");
    assert_eq!(door.kinds(), ["contact-sensor"]);
    // Zigbee2MQTT and the Boolean State cluster agree: true is closed.
    assert_eq!(
        inbound(&door, "state", &json!({"contact": true, "battery": 97})),
        Value::Bool(true)
    );
    assert_eq!(
        inbound(&door, "state", &json!({"contact": false})),
        Value::Bool(false)
    );
    // A sensor takes no commands: no `set` topic is written.
    assert_eq!(door.mapping.items["state"].set, None);
    assert_eq!(door.not_mapped, ["battery_low", "battery", "linkquality"]);
}

#[test]
fn temperature_sensor() {
    let thermometer = imported("Bath thermometer");
    assert_eq!(thermometer.kinds(), ["temperature-sensor"]);
    assert_eq!(
        inbound(&thermometer, "temperature", &json!({"temperature": 21.37})),
        Value::I16(2137)
    );
    assert_eq!(
        inbound(&thermometer, "temperature", &json!({"temperature": -4.5})),
        Value::I16(-450)
    );
}

#[test]
fn composed_climate_sensor_has_humidity_and_pressure() {
    let climate = imported("Cellar climate");
    assert_eq!(
        climate.kinds(),
        ["temperature-sensor", "humidity-sensor", "pressure-sensor"]
    );
    assert!(climate.mapping.items.is_empty());
    assert_eq!(climate.mapping.parts.len(), 3);
    let resolved = resolve(&climate.definition()).expect("the mapping resolves");
    let state = json!({"temperature": 12.5, "humidity": 61.25, "pressure": 1013.2});
    let value = |part, name: &str| {
        let item = resolved.item(part, name).expect("mapped");
        assert_eq!(
            item.status_topic.as_deref(),
            Some("zigbee2mqtt/Cellar climate")
        );
        item.transform()
            .inbound(item.attribute.value_type, Some(state.clone()))
            .expect("read")
    };
    assert_eq!(value(0, "temperature"), Value::I16(1250));
    assert_eq!(value(1, "humidity"), Value::U16(6125));
    // Tenths of a kilopascal are hectopascals.
    assert_eq!(value(2, "pressure"), Value::I16(1013));
}

#[test]
fn occupancy_and_light_sensor() {
    let motion = imported("Stairs motion");
    assert_eq!(motion.kinds(), ["occupancy-sensor", "light-sensor"]);
    let resolved = resolve(&motion.definition()).expect("the mapping resolves");
    let state = json!({"occupancy": true, "illuminance": 120, "illuminance_raw": 20793});
    let occupancy = resolved.item(0, "occupancy").unwrap();
    assert_eq!(
        occupancy
            .transform()
            .inbound(occupancy.attribute.value_type, Some(state.clone())),
        Ok(Value::U8(1))
    );
    // The raw Zigbee value is the Matter value; the value in lux is not mapped.
    let illuminance = resolved.item(1, "illuminance").unwrap();
    assert_eq!(
        illuminance
            .transform()
            .inbound(illuminance.attribute.value_type, Some(state)),
        Ok(Value::U16(20793))
    );
    assert_eq!(motion.not_mapped, ["illuminance", "battery", "linkquality"]);

    let presence = imported("Office presence");
    assert_eq!(presence.kinds(), ["occupancy-sensor"]);
    assert_eq!(
        inbound(&presence, "occupancy", &json!({"presence": false})),
        Value::U8(0)
    );
    assert_eq!(presence.not_mapped, ["detection_range", "linkquality"]);
}

#[test]
fn a_device_with_two_switches_is_composed_with_labels() {
    let switch = imported("Double switch");
    assert_eq!(
        switch.kinds(),
        ["on-off-plug-in-unit", "on-off-plug-in-unit"]
    );
    assert_eq!(switch.parts[0].label.as_deref(), Some("left"));
    assert_eq!(switch.parts[1].label.as_deref(), Some("right"));
    let resolved = resolve(&switch.definition()).expect("the mapping resolves");
    let state = json!({"state_left": "OFF", "state_right": "ON"});
    for (part, expected, key) in [(0, false, "state_left"), (1, true, "state_right")] {
        let item = resolved.item(part, "on-off").unwrap();
        assert_eq!(
            item.transform()
                .inbound(ValueType::Bool, Some(state.clone())),
            Ok(Value::Bool(expected))
        );
        assert_eq!(
            item.transform()
                .outbound(ValueType::Bool, &Value::Bool(true)),
            Some(json!({ key: "ON" }))
        );
        assert_eq!(
            item.set_topic.as_deref(),
            Some("zigbee2mqtt/Double switch/set")
        );
    }
}

#[test]
fn the_split_layout_is_written_for_devices_with_several_parts_only() {
    let split = ImportOptions {
        layout: matter_rs_bridge::Layout::Split,
        ..OPTIONS
    };
    let devices = fixture();
    let written = plan_import(&devices, None, &BTreeSet::new(), &split).expect("the import plans");
    let file: toml::Table = written.append.parse().expect("the import writes TOML");
    let tables = file["devices"].as_table().expect("`devices` is a table");
    let mut composed = 0;
    for (id, table) in tables {
        if table.get("parts").is_some() {
            composed += 1;
            assert_eq!(
                table.get("layout").and_then(toml::Value::as_str),
                Some("split"),
                "{id}"
            );
        } else {
            assert!(table.get("layout").is_none(), "{id}");
        }
    }
    assert!(composed > 0, "the fixture has devices with several parts");
    // The table reads `layout` right after `parts`, in the plain layout of the file.
    assert!(
        written
            .append
            .contains("]\nlayout = \"split\"\nadapter = \"home\"\n"),
        "{}",
        written.append
    );
    // The adapter takes what was written, and the device it maps is split.
    let switch = match map_device(by_name(&devices, "Double switch"), &split) {
        Mapped::Imported(device) => *device,
        other => panic!("not imported: {other:?}"),
    };
    assert_eq!(switch.layout, matter_rs_bridge::Layout::Split);
    assert_eq!(switch.definition().layout, matter_rs_bridge::Layout::Split);
    resolve(&switch.definition()).expect("the mapping resolves");
    let lamp = match map_device(by_name(&devices, "Küche/Unterschrank"), &split) {
        Mapped::Imported(device) => *device,
        other => panic!("not imported: {other:?}"),
    };
    assert_eq!(lamp.layout, matter_rs_bridge::Layout::Composed);

    // The default writes no layout at all, and a later split import adds nothing to and finds
    // nothing changed in a file written without it: the layout is the owner's to edit.
    let default = plan(&devices, None);
    assert!(!default.append.contains("layout"), "{}", default.append);
    let again = plan_import(&devices, Some(&default.append), &BTreeSet::new(), &split)
        .expect("the import plans");
    assert!(again.append.is_empty());
    assert!(again.report.differing.is_empty(), "{}", again.report);
}

/// A table that stays in the file with another layout than the run asks for is noted; one
/// that agrees, and a device with one part, are not. The file is never changed for it.
#[test]
fn a_reimport_notes_tables_whose_layout_differs() {
    let split = ImportOptions {
        layout: matter_rs_bridge::Layout::Split,
        ..OPTIONS
    };
    let devices = fixture();
    let plan_with = |existing: &str, options: &ImportOptions<'_>| {
        plan_import(&devices, Some(existing), &BTreeSet::new(), options).expect("the import plans")
    };
    let composed_file = plan(&devices, None).append;
    let split_file = plan_import(&devices, None, &BTreeSet::new(), &split)
        .expect("the import plans")
        .append;
    let multi_part = tables(&composed_file)
        .values()
        .filter(|table| table.get("parts").is_some())
        .count();
    assert!(multi_part > 0);

    for (file, options) in [(&composed_file, &OPTIONS), (&split_file, &split)] {
        let again = plan_with(file, options);
        assert!(again.report.other_layout.is_empty(), "{}", again.report);
        assert!(!again.report.to_string().contains("another layout"));
    }

    for (file, options, asked, found) in [
        (
            &composed_file,
            &split,
            "`--layout split`",
            "no `layout`, which is `composed`",
        ),
        (
            &split_file,
            &OPTIONS,
            "`--layout composed`",
            "layout = \"split\"",
        ),
    ] {
        let again = plan_with(file, options);
        assert!(again.append.is_empty());
        assert_eq!(again.report.other_layout.len(), multi_part);
        assert!(again.report.other_layout.iter().all(|e| e.detail == found));
        assert!(again.report.differing.is_empty(), "{}", again.report);
        let text = again.report.to_string();
        assert!(
            text.contains("Note: in the file with another layout than"),
            "{text}"
        );
        assert!(text.contains(asked) && text.contains(found), "{text}");
    }

    // The note alone is nothing that needs attention.
    let only: Vec<Json> = fixture_json()
        .into_iter()
        .filter(|device| device["friendly_name"] == "Double switch")
        .collect();
    let only = devices_of(&only);
    let file = plan(&only, None).append;
    let noted =
        plan_import(&only, Some(&file), &BTreeSet::new(), &split).expect("the import plans");
    assert_eq!(noted.report.other_layout.len(), 1, "{}", noted.report);
    assert!(!noted.report.needs_attention(), "{}", noted.report);

    // A device the import would no longer write keeps its table, and the note with it.
    let mut json = fixture_json();
    for device in &mut json {
        if device["friendly_name"] == "Double switch" {
            device["disabled"] = json!(true);
        }
    }
    let disabled = devices_of(&json);
    let again = plan_import(&disabled, Some(&composed_file), &BTreeSet::new(), &split)
        .expect("the import plans");
    assert!(
        again
            .report
            .other_layout
            .iter()
            .any(|entry| entry.name == "Double switch"),
        "{}",
        again.report
    );
}

#[test]
fn names_follow_the_friendly_name_within_the_label_limit() {
    let slash = imported("Küche/Unterschrank");
    assert_eq!(slash.name, "Küche/Unterschrank");
    assert_eq!(
        slash.mapping.items["on-off"].status.as_deref(),
        Some("zigbee2mqtt/Küche/Unterschrank")
    );
    let long = imported("Wohnzimmer Stehlampe neben dem großen Fenster");
    assert_eq!(long.name, "Wohnzimmer Stehlampe neben dem g");
    assert!(long.name.len() <= 32);
    assert_eq!(long.notes.len(), 1);
    assert_eq!(
        long.mapping.items["on-off"].status.as_deref(),
        Some("zigbee2mqtt/Wohnzimmer Stehlampe neben dem großen Fenster")
    );
}

#[test]
fn every_imported_mapping_resolves_and_covers_every_supported_kind() {
    let mut kinds = BTreeSet::new();
    let mut imported = 0;
    for device in &fixture() {
        if let Mapped::Imported(device) = map_device(device, &OPTIONS) {
            imported += 1;
            resolve(&device.definition()).expect("the mapping resolves");
            kinds.extend(device.parts.iter().map(|part| part.kind.name()));
        }
    }
    assert_eq!(imported, 17);
    let supported: BTreeSet<&str> = DeviceKind::ALL.into_iter().map(DeviceKind::name).collect();
    assert_eq!(kinds, supported);
}

// --- What is left out -----------------------------------------------------------------------

#[test]
fn the_coordinator_is_no_device() {
    assert_eq!(
        map_device(by_name(&fixture(), "Coordinator"), &OPTIONS),
        Mapped::Coordinator
    );
}

#[test]
fn unsupported_devices_are_refused_with_the_reason() {
    assert_eq!(
        reason("Front door lock"),
        "none of its exposes maps to a supported device kind (`lock`, `battery`, \
         `linkquality`); `lock`: there is no device kind for a lock yet"
    );
    assert!(
        reason("Front door lock").contains("`lock`: there is no device kind for a lock yet"),
        "{}",
        reason("Front door lock")
    );
    assert_eq!(
        reason("0x0000000000000a10"),
        "Zigbee2MQTT has no definition for it (an unsupported device, or its interview is not \
         complete)"
    );
    assert_eq!(reason("Old plug"), "it is disabled in Zigbee2MQTT");
    assert!(
        reason("Greenhouse thermometer")
            .contains("`temperature`: its unit `°F` is not one the import converts"),
        "{}",
        reason("Greenhouse thermometer")
    );
}

#[test]
fn nothing_is_guessed_when_the_exposes_leave_something_out() {
    let mut json = fixture_json();
    let lamp = json
        .iter_mut()
        .find(|device| device["friendly_name"] == "Kitchen spots")
        .unwrap();
    // No range for the colour temperature: the physical bounds are not invented, the light
    // stays dimmable.
    let features = lamp["definition"]["exposes"][0]["features"]
        .as_array_mut()
        .unwrap();
    features[2].as_object_mut().unwrap().remove("value_min");
    let Mapped::Imported(spots) =
        map_device(by_name(&devices_of(&json), "Kitchen spots"), &OPTIONS)
    else {
        panic!("the light is still imported");
    };
    assert_eq!(spots.kinds(), ["dimmable-light"]);
    assert!(
        spots.notes[0].contains("colour temperature is not mapped"),
        "{:?}",
        spots.notes
    );

    // No range for the brightness: an on/off light.
    let lamp = json
        .iter_mut()
        .find(|device| device["friendly_name"] == "Desk lamp")
        .unwrap();
    lamp["definition"]["exposes"][0]["features"][1]
        .as_object_mut()
        .unwrap()
        .remove("value_max");
    let Mapped::Imported(lamp) = map_device(by_name(&devices_of(&json), "Desk lamp"), &OPTIONS)
    else {
        panic!("the light is still imported");
    };
    assert_eq!(lamp.kinds(), ["on-off-light"]);

    // A state that is not published, or without its values, is no light at all.
    for change in [
        json!({"access": 2}),
        json!({"value_on": null}),
        json!({"value_off": "on", "value_on": "ON"}),
        json!({"property": ""}),
    ] {
        let mut json = fixture_json();
        let light = json
            .iter_mut()
            .find(|device| device["friendly_name"] == "Hallway ceiling")
            .unwrap();
        let state = light["definition"]["exposes"][0]["features"][0]
            .as_object_mut()
            .unwrap();
        for (key, value) in change.as_object().unwrap() {
            state.insert(key.clone(), value.clone());
        }
        assert!(
            matches!(
                map_device(by_name(&devices_of(&json), "Hallway ceiling"), &OPTIONS),
                Mapped::NotImported(_)
            ),
            "{change}"
        );
    }
}

#[test]
fn unusable_names_and_addresses_are_refused() {
    for (key, value, expected) in [
        ("ieee_address", json!("lamp"), "no IEEE address"),
        ("ieee_address", json!(null), "no IEEE address"),
        ("friendly_name", json!(null), "no friendly name"),
        ("friendly_name", json!("a/+/b"), "wildcards"),
        ("friendly_name", json!("a//b"), "empty topic level"),
        ("friendly_name", json!(""), "is empty"),
        ("friendly_name", json!("a\nb"), "control character"),
    ] {
        let mut json = fixture_json();
        json[1][key] = value.clone();
        let devices = devices_of(&json);
        let Mapped::NotImported(refused) = map_device(&devices[1], &OPTIONS) else {
            panic!("{key} = {value} is imported");
        };
        assert!(refused.reason.contains(expected), "{}", refused.reason);
    }
}

#[test]
fn the_base_topic_is_one_level() {
    for base_topic in ["", "home/zigbee", "zigbee/#", "+"] {
        let options = ImportOptions {
            base_topic,
            adapter: "home",
            availability: AvailabilitySetting::Enabled,
            layout: matter_rs_bridge::Layout::Composed,
        };
        assert!(options.check().is_err(), "{base_topic}");
        assert!(matches!(
            plan_import(&fixture(), None, &BTreeSet::new(), &options),
            Err(MergeError::Options(_))
        ));
    }
    assert_eq!(OPTIONS.check(), Ok(()));
}

// --- The devices file -----------------------------------------------------------------------

/// The `[devices.<id>]` tables of a devices file.
fn tables(text: &str) -> toml::Table {
    let file: toml::Table = text.parse().expect("the devices file is TOML");
    assert_eq!(file.keys().collect::<Vec<_>>(), ["devices"]);
    file["devices"].as_table().expect("a table").clone()
}

#[test]
fn a_first_import_writes_every_mappable_device_with_a_comment() {
    let plan = plan(&fixture(), None);
    let report = &plan.report;
    assert_eq!(report.listed, 21);
    assert_eq!(report.added.len(), 17);
    assert_eq!(report.not_imported.len(), 4);
    assert!(report.unchanged.is_empty() && report.differing.is_empty() && report.gone.is_empty());

    let text = &plan.append;
    assert!(
        text.starts_with("# Devices imported from Zigbee2MQTT"),
        "{text}"
    );
    let tables = tables(text);
    assert_eq!(tables.len(), 17);

    // What the file says is what the import mapped: every table reads back as the device.
    for device in &fixture() {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            continue;
        };
        let table = tables[&device.id].as_table().expect("a table");
        assert_eq!(table["adapter"].as_str(), Some("home"));
        assert_eq!(table["name"].as_str(), Some(device.name.as_str()));
        let kinds: Vec<&str> = match table.get("kind") {
            Some(kind) => vec![kind.as_str().unwrap()],
            None => table["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part["kind"].as_str().unwrap())
                .collect(),
        };
        assert_eq!(kinds, device.kinds());
        let mapping: Mapping = table["mapping"].clone().try_into().expect("a mapping");
        assert_eq!(mapping, device.mapping, "{}", device.id);
    }

    // A comment per device says what was mapped and what was not.
    for expected in [
        "# Desk lamp (0x0000000000000a02): Acme AL-200, Dimmable bulb\n\
         # Mapped: light (state, brightness) -> dimmable-light.\n\
         # Not mapped: power_on_behavior, linkquality.\n\
         [devices.z2m-0x0000000000000a02]\n\
         kind = \"dimmable-light\"\n\
         adapter = \"home\"\n\
         name = \"Desk lamp\"\n",
        "# Mapped: switch (state) \"left\" -> on-off-plug-in-unit; switch (state) \"right\" ->\n\
         # on-off-plug-in-unit.\n",
        "[devices.z2m-0x0000000000000a02.mapping.items.on-off]\n\
         status = \"zigbee2mqtt/Desk lamp\"\n\
         set = \"zigbee2mqtt/Desk lamp/set\"\n\
         path = \"/state\"\n\
         map = { \"OFF\" = false, \"ON\" = true }\n",
        "parts = [\n    { kind = \"on-off-plug-in-unit\", label = \"left\" },\n",
        // Both availability levels: the instance's topic and the device's own.
        "[devices.z2m-0x0000000000000a02.mapping]\n\
         source = \"zigbee2mqtt/0x0000000000000a02\"\n\
         source_availability = { topic = \"zigbee2mqtt/bridge/state\", path = \"/state\", \
         map = { offline = false, online = true } }\n\
         availability = { topic = \"zigbee2mqtt/Desk lamp/availability\", path = \"/state\", \
         map = { offline = false, online = true } }\n",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }

    // The devices that are left out are in the report, each with its reason, and not in the
    // file.
    let shown = report.to_string();
    for expected in [
        "Zigbee2MQTT lists 21 devices (the coordinator not counted).",
        "Added (17):",
        "  z2m-0x0000000000000a04 \"Sofa strip\": extended-color-light",
        "  z2m-0x0000000000000a08 \"Cellar climate\": temperature-sensor + humidity-sensor + \
         pressure-sensor",
        "  z2m-0x0000000000000a0c \"Bedroom blind\": window-covering",
        "Not imported (4):",
        "  z2m-0x0000000000000a0d \"Radiator\": thermostat",
        "  \"0x0000000000000a10\": Zigbee2MQTT has no definition for it",
        "  \"Old plug\" (0x0000000000000a11): it is disabled in Zigbee2MQTT",
    ] {
        assert!(shown.contains(expected), "missing {expected:?} in\n{shown}");
    }
    for id in ["0a0f", "0a10", "0a11", "0a15"] {
        assert!(!text.contains(id), "{id} is in the file");
    }

    // Every table names both topics, and the report says what they need from Zigbee2MQTT.
    assert_eq!(text.matches("\nsource_availability = ").count(), 17);
    assert_eq!(text.matches("\navailability = ").count(), 17);
    assert!(report.without_availability.is_empty());
    assert!(
        shown.contains(
            "An added device is reachable while Zigbee2MQTT says `online` on \
             `zigbee2mqtt/bridge/state` and on the device's \
             `zigbee2mqtt/<friendly name>/availability`."
        ),
        "{shown}"
    );
    assert!(shown.contains("availability feature"), "{shown}");
    // Nothing tells the owner to publish an mqtt-smarthome `connected` item any more.
    assert!(!shown.contains("connected"), "{shown}");
    assert!(!text.contains("connected"), "{text}");
}

#[test]
fn every_imported_device_reads_both_availability_topics() {
    for device in &fixture() {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            continue;
        };
        let resolved = resolve(&device.definition()).expect("the mapping resolves");
        let source = resolved.source_availability.expect("the instance's topic");
        assert_eq!(source.topic, "zigbee2mqtt/bridge/state");
        let own = resolved.availability.expect("the device's topic");
        assert_eq!(
            own.topic,
            format!("zigbee2mqtt/{}/availability", device.friendly_name)
        );
        // Both forms Zigbee2MQTT publishes, depending on its version and settings.
        for availability in [&source, &own] {
            assert_eq!(availability.read(b"online"), Some(true));
            assert_eq!(availability.read(b"offline"), Some(false));
            assert_eq!(availability.read(br#"{"state":"online"}"#), Some(true));
            assert_eq!(availability.read(br#"{"state":"offline"}"#), Some(false));
            assert_eq!(availability.read(b""), None);
        }
    }
}

/// The devices file as an import wrote it before it knew the availability topics.
fn without_availability(text: &str) -> String {
    text.lines()
        .filter(|line| {
            !(line.starts_with("source_availability = ") || line.starts_with("availability = "))
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn a_reimport_reports_tables_without_availability_and_leaves_them_alone() {
    let first = plan(&fixture(), None);
    let old = without_availability(&first.append);
    assert_ne!(old, first.append);
    assert!(!old.contains("availability = "), "{old}");

    let second = plan(&fixture(), Some(&old));
    // Nothing is written: the file stays byte for byte what it was.
    assert_eq!(second.append, "");
    assert!(second.report.added.is_empty());
    assert_eq!(second.report.unchanged.len(), 17);
    assert!(second.report.differing.is_empty(), "{}", second.report);
    // Every table is named, with what it lacks.
    assert_eq!(second.report.without_availability.len(), 17);
    let entry = &second.report.without_availability[0];
    assert_eq!(entry.id, "z2m-0x0000000000000a01");
    assert_eq!(
        entry.detail,
        "no `source_availability` and no `availability`"
    );
    assert!(second.report.needs_attention());
    let shown = second.report.to_string();
    for expected in [
        "In the file without an availability topic, so not reachable as Zigbee2MQTT reports \
         it; the file is not changed (17):",
        "  z2m-0x0000000000000a02 \"Desk lamp\": no `source_availability` and no `availability`",
        "    source_availability = { topic = \"zigbee2mqtt/bridge/state\", path = \"/state\", \
         map = { offline = false, online = true } }",
        "    availability = { topic = \"zigbee2mqtt/<friendly name>/availability\", path = \
         \"/state\", map = { offline = false, online = true } }",
    ] {
        assert!(shown.contains(expected), "missing {expected:?} in\n{shown}");
    }
    // The note about added devices belongs to a run that added some.
    assert!(!shown.contains("An added device"), "{shown}");

    // A table that has one of the two is named with the other; one with both is not named.
    let lamp = "source_availability = { topic = \"zigbee2mqtt/bridge/state\", map = { online = \
                true } }\n";
    let partly = old.replacen(
        "source = \"zigbee2mqtt/0x0000000000000a02\"\n",
        &format!("source = \"zigbee2mqtt/0x0000000000000a02\"\n{lamp}"),
        1,
    );
    assert_ne!(partly, old);
    let third = plan(&fixture(), Some(&partly));
    assert_eq!(third.append, "");
    assert_eq!(third.report.without_availability.len(), 17);
    let entry = third
        .report
        .without_availability
        .iter()
        .find(|entry| entry.id == "z2m-0x0000000000000a02")
        .expect("the lamp");
    assert_eq!(entry.detail, "no `availability`");

    // A file the import wrote with the topics has nothing to report.
    let current = plan(&fixture(), Some(&first.append));
    assert!(current.report.without_availability.is_empty());
    assert!(
        !current
            .report
            .to_string()
            .contains("without an availability")
    );
}

// --- The state query ----------------------------------------------------------------------

/// The query of an imported device: its topic and the keys its payload asks for.
fn query_of(name: &str) -> Option<(String, Vec<String>)> {
    let query = imported(name).mapping.query?;
    let payload: Json = serde_json::from_str(&query.payload).expect("the payload is JSON");
    let keys = payload
        .as_object()
        .expect("the payload is an object")
        .iter()
        .map(|(key, value)| {
            assert_eq!(
                value,
                &json!(""),
                "{name}: {key} is asked with an empty value"
            );
            key.clone()
        })
        .collect();
    Some((query.topic, keys))
}

#[test]
fn a_device_whose_mapped_values_can_be_read_gets_a_query_for_them() {
    let keys = |keys: &[&str]| keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
    for (name, expected) in [
        ("Hallway ceiling", keys(&["state"])),
        ("Coffee plug", keys(&["state"])),
        ("Desk lamp", keys(&["brightness", "state"])),
        (
            "Kitchen spots",
            keys(&["brightness", "color_temp", "state"]),
        ),
        // The two coordinates live below `color`, which is the key to ask for.
        (
            "Sofa strip",
            keys(&["brightness", "color", "color_temp", "state"]),
        ),
        // Every part of a composed device, in one message.
        ("Double switch", keys(&["state_left", "state_right"])),
        // The state of a cover is only set; its position can be read.
        ("Bedroom blind", keys(&["position"])),
        (
            "Radiator",
            keys(&[
                "local_temperature",
                "occupied_heating_setpoint",
                "system_mode",
            ]),
        ),
    ] {
        let (topic, asked) = query_of(name).unwrap_or_else(|| panic!("{name} has no query"));
        assert_eq!(topic, format!("zigbee2mqtt/{name}/get"), "{name}");
        assert_eq!(asked, expected, "{name}");
    }
    // The plug's `power` can be read as well, but it is not mapped: it is not asked for.
    let plug = imported("Coffee plug").mapping.query.unwrap();
    assert_eq!(plug.payload, r#"{"state":""}"#);
    // A friendly name with a slash is the topic as it is.
    let (topic, _) = query_of("Küche/Unterschrank").unwrap();
    assert_eq!(topic, "zigbee2mqtt/Küche/Unterschrank/get");
}

#[test]
fn a_device_that_only_reports_gets_no_query() {
    // Battery sensors and remotes publish their values and cannot be asked for them.
    for name in [
        "Balcony door",
        "Bath thermometer",
        "Cellar climate",
        "Stairs motion",
        "Office presence",
        "Wall remote",
    ] {
        assert_eq!(query_of(name), None, "{name}");
    }
    // The access of the exposes decides, nothing else: a plug that cannot be read has none.
    let mut list = fixture_json();
    let plug = list
        .iter_mut()
        .find(|device| device["friendly_name"] == "Coffee plug")
        .unwrap();
    plug["definition"]["exposes"][0]["features"][0]["access"] = json!(3);
    let devices = devices_of(&list);
    let Mapped::Imported(plug) = map_device(by_name(&devices, "Coffee plug"), &OPTIONS) else {
        panic!("the plug is imported");
    };
    assert_eq!(plug.mapping.query, None);
}

#[test]
fn the_query_is_written_to_the_file_and_read_back() {
    let plan = plan(&fixture(), None);
    assert!(
        plan.append.contains(
            "query = { topic = \"zigbee2mqtt/Coffee plug/get\", payload = '{\"state\":\"\"}' }\n"
        ),
        "{}",
        plan.append
    );
    let tables = tables(&plan.append);
    for name in [
        "Coffee plug",
        "Sofa strip",
        "Double switch",
        "Bath thermometer",
    ] {
        let device = imported(name);
        let written: Mapping = tables[&device.id]["mapping"]
            .clone()
            .try_into()
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(written.query, device.mapping.query, "{name}");
        // The mapping with its query is one the adapter takes.
        let mut definition = device.definition();
        definition.mapping = std::sync::Arc::new(written);
        let resolved = resolve(&definition).expect("the written mapping resolves");
        assert_eq!(
            resolved.query.map(|query| query.topic),
            device.mapping.query.map(|query| query.topic),
            "{name}"
        );
    }
}

#[test]
fn a_query_payload_with_a_quote_is_still_valid_toml() {
    // A property name is text of the device list. One with an apostrophe cannot stand in a
    // TOML literal string.
    let mut list = fixture_json();
    let plug = list
        .iter_mut()
        .find(|device| device["friendly_name"] == "Coffee plug")
        .unwrap();
    plug["definition"]["exposes"][0]["features"][0]["property"] = json!("sta'te\"x");
    let devices = devices_of(&list);
    let Mapped::Imported(plug) = map_device(by_name(&devices, "Coffee plug"), &OPTIONS) else {
        panic!("the plug is imported");
    };
    let expected = plug.mapping.query.clone().expect("a query");
    assert_eq!(expected.payload, r#"{"sta'te\"x":""}"#);
    let plan = plan(&devices, None);
    let written: Mapping = tables(&plan.append)[&plug.id]["mapping"]
        .clone()
        .try_into()
        .expect("the mapping is read back");
    assert_eq!(written.query, Some(expected));
}

#[test]
fn a_reimport_names_the_tables_without_a_query_and_the_line_to_add() {
    let first = plan(&fixture(), None);
    // The file as an import wrote it before it knew the query.
    let old: String = first
        .append
        .lines()
        .filter(|line| !line.starts_with("query = "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(old, first.append);

    let second = plan(&fixture(), Some(&old));
    assert_eq!(second.append, "", "the file is not changed");
    assert_eq!(second.report.unchanged.len(), 17);
    assert!(second.report.differing.is_empty(), "{}", second.report);
    // The devices that would get a query now, each with its line.
    let ids: Vec<&str> = second
        .report
        .without_query
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    let expected: Vec<String> = fixture()
        .iter()
        .filter_map(|device| match map_device(device, &OPTIONS) {
            Mapped::Imported(device) if device.mapping.query.is_some() => Some(device.id),
            _ => None,
        })
        .collect();
    assert_eq!(ids, expected);
    assert!(ids.len() > 5 && ids.len() < 17, "{ids:?}");
    let shown = second.report.to_string();
    for expected in [
        "In the file without a state query",
        "  z2m-0x0000000000000a05 \"Coffee plug\": query = { topic = \"zigbee2mqtt/Coffee \
         plug/get\", payload = '{\"state\":\"\"}' }",
    ] {
        assert!(shown.contains(expected), "missing {expected:?} in\n{shown}");
    }
    // Such a table works as before: nothing the owner has to act on. (The devices that
    // cannot be imported need attention with and without it.)
    let mut only_queries = second.report.clone();
    only_queries.not_imported.clear();
    assert!(!only_queries.needs_attention());

    // The line as it is shown makes the table complete.
    let line =
        "query = { topic = \"zigbee2mqtt/Coffee plug/get\", payload = '{\"state\":\"\"}' }\n";
    let source = "source = \"zigbee2mqtt/0x0000000000000a05\"\n";
    let completed = old.replacen(source, &format!("{source}{line}"), 1);
    assert_ne!(completed, old);
    let third = plan(&fixture(), Some(&completed));
    assert!(
        !third
            .report
            .without_query
            .iter()
            .any(|entry| entry.id == "z2m-0x0000000000000a05")
    );
    // A file the import wrote with the queries has nothing to report.
    let current = plan(&fixture(), Some(&first.append));
    assert!(current.report.without_query.is_empty());
    assert!(!current.report.to_string().contains("without a state query"));
}

#[test]
fn a_second_import_of_the_same_list_adds_nothing() {
    let first = plan(&fixture(), None);
    let second = plan(&fixture(), Some(&first.append));
    assert_eq!(second.append, "");
    assert_eq!(second.report.unchanged.len(), 17);
    assert!(second.report.added.is_empty());
    assert!(second.report.differing.is_empty() && second.report.gone.is_empty());
    assert_eq!(second.report.not_imported.len(), 4);
}

/// A devices file after its owner worked on it: comments added and removed, a device renamed
/// for the controllers, a transform changed, a table rewritten in another TOML style, a table
/// of an own device added, odd spacing, Windows line ends, and no newline at the end.
fn hand_edited(first: &str) -> String {
    let edited = first
        .replace(
            "name = \"Desk lamp\"",
            "name   =   'Schreibtisch'   # the family calls it that",
        )
        .replace(
            "# Mapped: light (state) -> on-off-light.\n",
            "# I checked this one on 2026-12-15.\r\n\r\n",
        );
    let cut = edited
        .find("\n# Bath thermometer")
        .expect("the thermometer is in the file");
    let end = edited[cut..]
        .find("\n# Cellar climate")
        .expect("the next device")
        + cut;
    format!(
        "{}\n[devices.z2m-0x0000000000000a07]\n\tkind = \"temperature-sensor\"\n\tadapter = \
         \"home\"\n\tmapping = {{ source = \"zigbee2mqtt/0x0000000000000a07\", items = {{ \
         temperature = {{ status = \"zigbee2mqtt/Bath thermometer\", path = \"/temperature\", \
         factor = 100.0 }} }} }}\n{}\n\n\n[devices.aquarium]   # not from Zigbee2MQTT\nkind = \
         \"temperature-sensor\"\nadapter = \"home\"\nmapping = {{ source = \"tasmota/aquarium\" \
         }}\n# end of my file, no newline after this",
        &edited[..cut],
        &edited[end..]
    )
}

#[test]
fn a_reimport_keeps_a_hand_edited_file_byte_for_byte_and_only_appends() {
    // The first import knew only some of the devices.
    let all = fixture();
    let (early, late): (Vec<Device>, Vec<Device>) = all.iter().cloned().partition(|device| {
        !matches!(
            device.friendly_name.as_deref(),
            Some("Sofa strip" | "Double switch")
        )
    });
    assert_eq!(late.len(), 2);
    let first = plan(&early, None);
    assert_eq!(first.report.added.len(), 15);
    let edited = hand_edited(&first.append);
    assert_ne!(edited, first.append);

    let second = plan(&all, Some(&edited));
    let file = format!("{edited}{}", second.append);

    // Everything that was there is still there, byte for byte, in front of what was added.
    assert!(file.starts_with(&edited));
    assert_eq!(&file.as_bytes()[..edited.len()], edited.as_bytes());
    // What was added is exactly the two new tables, on lines of their own.
    assert!(
        second
            .append
            .starts_with("\n\n# Sofa strip (0x0000000000000a04)")
    );
    assert_eq!(second.append.matches("\nadapter = ").count(), 2);
    assert_eq!(
        second
            .report
            .added
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["z2m-0x0000000000000a04", "z2m-0x0000000000000a0b"]
    );
    // The hand-edited tables count as present whatever their style; the own device is ignored.
    // The one table its owner rewrote without the availability topics is named for that.
    assert_eq!(
        second
            .report
            .without_availability
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["z2m-0x0000000000000a07"]
    );
    assert_eq!(second.report.unchanged.len(), 15);
    assert!(second.report.differing.is_empty(), "{}", second.report);
    assert!(second.report.gone.is_empty(), "{}", second.report);

    // The result is one valid file with the old and the new tables.
    let tables = tables(&file);
    assert_eq!(tables.len(), 18);
    assert_eq!(
        tables["z2m-0x0000000000000a02"]["name"].as_str(),
        Some("Schreibtisch")
    );
    assert!(tables.contains_key("aquarium"));

    // And a third import changes nothing at all.
    let third = plan(&all, Some(&file));
    assert_eq!(third.append, "");
}

#[test]
fn a_rename_in_zigbee2mqtt_keeps_the_id_and_is_only_reported() {
    let first = plan(&fixture(), None);
    let mut json = fixture_json();
    let lamp = json
        .iter_mut()
        .find(|device| device["friendly_name"] == "Desk lamp")
        .unwrap();
    lamp["friendly_name"] = json!("Study lamp");
    let renamed = devices_of(&json);

    // The same device, the same id.
    let Mapped::Imported(lamp) = map_device(by_name(&renamed, "Study lamp"), &OPTIONS) else {
        panic!("the renamed lamp is imported");
    };
    assert_eq!(lamp.id, imported("Desk lamp").id);

    // No second table; the stale topics are reported, the file is left alone.
    let second = plan(&renamed, Some(&first.append));
    assert_eq!(second.append, "");
    assert!(second.report.added.is_empty());
    assert_eq!(second.report.unchanged.len(), 16);
    assert_eq!(second.report.differing.len(), 1);
    let entry = &second.report.differing[0];
    assert_eq!(entry.id, "z2m-0x0000000000000a02");
    assert_eq!(entry.name, "Study lamp");
    assert_eq!(
        entry.detail,
        "the table reads `zigbee2mqtt/Desk lamp`, the device now publishes on \
         `zigbee2mqtt/Study lamp` (renamed in Zigbee2MQTT?)"
    );
    assert!(second.report.needs_attention());
}

#[test]
fn changed_exposes_and_gone_devices_are_only_reported() {
    let first = plan(&fixture(), None);
    let mut json = fixture_json();
    // The plug is gone, the thermometer is a new model with humidity, the desk lamp got a
    // colour temperature, and the door sensor lost its definition.
    json.retain(|device| device["friendly_name"] != "Coffee plug");
    for device in &mut json {
        match device["friendly_name"].as_str() {
            Some("Bath thermometer") => {
                let exposes = device["definition"]["exposes"].as_array_mut().unwrap();
                exposes.push(json!({
                    "type": "numeric", "name": "humidity", "property": "humidity",
                    "access": 1, "unit": "%"
                }));
            }
            Some("Desk lamp") => {
                let features = device["definition"]["exposes"][0]["features"]
                    .as_array_mut()
                    .unwrap();
                features.push(json!({
                    "type": "numeric", "name": "color_temp", "property": "color_temp",
                    "access": 7, "unit": "mired", "value_min": 200, "value_max": 454
                }));
            }
            Some("Balcony door") => device["definition"] = Json::Null,
            _ => {}
        }
    }
    let second = plan(&devices_of(&json), Some(&first.append));
    assert_eq!(second.append, "");
    assert!(second.report.added.is_empty());
    assert_eq!(second.report.gone, ["z2m-0x0000000000000a05"]);
    let differing: Vec<(&str, &str)> = second
        .report
        .differing
        .iter()
        .map(|entry| (entry.id.as_str(), entry.detail.as_str()))
        .collect();
    assert_eq!(
        differing,
        [
            (
                "z2m-0x0000000000000a02",
                "the table has the kind `dimmable-light`, the exposes now map to \
                 `color-temperature-light`"
            ),
            (
                "z2m-0x0000000000000a06",
                "the import would no longer write it: Zigbee2MQTT has no definition for it (an \
                 unsupported device, or its interview is not complete)"
            ),
            (
                "z2m-0x0000000000000a07",
                "the table has the kind `temperature-sensor`, the exposes now map to \
                 `temperature-sensor`, `humidity-sensor`"
            ),
        ]
    );
    let shown = second.report.to_string();
    assert!(
        shown.contains(
            "gone from Zigbee2MQTT; the file is not changed (1):\n  z2m-0x0000000000000a05"
        ),
        "{shown}"
    );
}

#[test]
fn a_changed_set_of_mapped_attributes_is_reported() {
    let first = plan(&fixture(), None);
    // The owner removed the colour of the strip from its table by hand; the kind stayed.
    let start = first
        .append
        .find("[devices.z2m-0x0000000000000a04.mapping.items.hue]")
        .unwrap();
    let end = first.append.find("\n# Coffee plug").unwrap();
    let edited = format!("{}{}", &first.append[..start], &first.append[end..]);
    let second = plan(&fixture(), Some(&edited));
    assert_eq!(second.append, "");
    assert_eq!(second.report.differing.len(), 1);
    assert!(
        second.report.differing[0]
            .detail
            .starts_with("the table maps `color-temperature`, "),
        "{}",
        second.report.differing[0].detail
    );
}

#[test]
fn ids_defined_elsewhere_in_the_configuration_are_not_written_again() {
    let elsewhere = BTreeSet::from([String::from("z2m-0x0000000000000a02")]);
    let plan = plan_import(&fixture(), None, &elsewhere, &OPTIONS).unwrap();
    assert_eq!(plan.report.added.len(), 16);
    assert_eq!(plan.report.elsewhere.len(), 1);
    assert!(!plan.append.contains("0a02"));
}

#[test]
fn a_duplicate_address_is_written_once() {
    let mut json = fixture_json();
    let mut copy = json[2].clone();
    copy["friendly_name"] = json!("Desk lamp twin");
    json.push(copy);
    let plan = plan(&devices_of(&json), None);
    assert_eq!(plan.report.added.len(), 17);
    assert_eq!(
        plan.append
            .matches("[devices.z2m-0x0000000000000a02]")
            .count(),
        1
    );
    assert!(
        plan.report
            .not_imported
            .iter()
            .any(|entry| entry.detail.contains("a second time")),
        "{}",
        plan.report
    );
}

#[test]
fn an_existing_file_that_is_not_toml_is_not_appended_to() {
    let error = plan_import(
        &fixture(),
        Some("[devices.lamp\nkind = 1\n"),
        &BTreeSet::new(),
        &OPTIONS,
    )
    .unwrap_err();
    assert!(matches!(error, MergeError::InvalidFile(_)), "{error}");
    assert!(error.to_string().contains("nothing is appended"), "{error}");
}

#[test]
fn a_file_whose_devices_are_no_tables_is_not_appended_to() {
    for existing in [
        "devices = 7\n",
        "devices = { lamp = { kind = \"on-off-light\" } }\n",
        "[[devices]]\nkind = \"on-off-light\"\n",
    ] {
        let error =
            plan_import(&fixture(), Some(existing), &BTreeSet::new(), &OPTIONS).unwrap_err();
        assert!(
            matches!(error, MergeError::CannotAppend(_)),
            "{existing}: {error}"
        );
        assert!(error.to_string().contains("left as it is"), "{error}");
    }
    // Dotted keys make ordinary tables, which take more tables.
    let existing = "devices.lamp.kind = \"on-off-light\"\n";
    let plan = plan(&fixture(), Some(existing));
    assert_eq!(tables(&format!("{existing}{}", plan.append)).len(), 18);
}

#[test]
fn an_empty_existing_file_gets_the_tables_without_the_header() {
    for existing in ["", "# mine\n"] {
        let plan = plan(&fixture(), Some(existing));
        assert!(!plan.append.contains("Devices imported from"));
        assert_eq!(tables(&format!("{existing}{}", plan.append)).len(), 17);
    }
}

#[test]
fn text_from_the_device_list_cannot_break_the_file() {
    let mut json = fixture_json();
    json[1]["friendly_name"] = json!("Lamp \"A\" \\ [x] = 'q'");
    json[1]["definition"]["vendor"] = json!("Ac\nme\u{0}\u{1b}[31m");
    json[1]["definition"]["description"] = json!("line one\r\n[devices.injected]\nkind = \"x\"");
    json[1]["definition"]["exposes"][0]["features"][0]["property"] = json!("st/a~te \"x\"");
    let devices = devices_of(&json);
    let plan = plan(&devices, None);
    let tables = tables(&plan.append);
    assert_eq!(tables.len(), 17);
    assert!(!tables.contains_key("injected"));
    let lamp = &tables["z2m-0x0000000000000a01"];
    assert_eq!(lamp["name"].as_str(), Some("Lamp \"A\" \\ [x] = 'q'"));
    let Mapped::Imported(lamp) = map_device(&devices[1], &OPTIONS) else {
        panic!("the lamp is imported");
    };
    // The property is found by a JSON pointer with its `/` and `~` escaped.
    assert_eq!(
        inbound(&lamp, "on-off", &json!({"st/a~te \"x\"": "ON"})),
        Value::Bool(true)
    );
    assert_eq!(
        outbound(&lamp, "on-off", &Value::Bool(true)),
        json!({"st/a~te \"x\"": "ON"})
    );
}

#[test]
fn damaged_device_lists_never_panic() {
    // Every prefix of the fixture, and the fixture with every kind of value replaced.
    let bytes = FIXTURE.as_bytes();
    for cut in (0..bytes.len()).step_by(97) {
        let _ = parse_device_list(&bytes[..cut]);
    }
    for replacement in [
        json!(null),
        json!(7),
        json!("text"),
        json!([]),
        json!({}),
        json!([[]]),
        json!(-1.5e300),
        json!(true),
    ] {
        let mut json = Json::from(fixture_json());
        replace_leaves(&mut json, &replacement, &mut 0);
        let devices = parse_device_list(json.to_string().as_bytes()).unwrap_or_default();
        let _ = plan_import(&devices, None, &BTreeSet::new(), &OPTIONS);
    }
}

/// Replaces every third leaf of a JSON document.
fn replace_leaves(json: &mut Json, replacement: &Json, counter: &mut usize) {
    match json {
        Json::Array(items) => {
            for item in items {
                replace_leaves(item, replacement, counter);
            }
        }
        Json::Object(object) => {
            for value in object.values_mut() {
                replace_leaves(value, replacement, counter);
            }
        }
        leaf => {
            *counter += 1;
            if (*counter).is_multiple_of(3) {
                *leaf = replacement.clone();
            }
        }
    }
}

// --- The availability setting ---------------------------------------------------------------

fn options(availability: AvailabilitySetting) -> ImportOptions<'static> {
    ImportOptions {
        availability,
        ..OPTIONS
    }
}

fn plan_with(availability: AvailabilitySetting, existing: Option<&str>) -> ImportPlan {
    plan_import(
        &fixture(),
        existing,
        &BTreeSet::new(),
        &options(availability),
    )
    .expect("the import plans")
}

#[test]
fn the_fixtures_of_the_bridge_information_give_the_three_settings() {
    assert_eq!(
        parse_bridge_info(INFO_ENABLED.as_bytes()),
        AvailabilitySetting::Enabled
    );
    assert_eq!(
        parse_bridge_info(INFO_DISABLED.as_bytes()),
        AvailabilitySetting::Disabled
    );
    assert_eq!(
        parse_bridge_info(INFO_UNKNOWN.as_bytes()),
        AvailabilitySetting::Unknown
    );
    assert_eq!(bridge_info_topic("zigbee2mqtt"), "zigbee2mqtt/bridge/info");
}

#[test]
fn enabled_writes_both_levels_and_says_so() {
    let setting = parse_bridge_info(INFO_ENABLED.as_bytes());
    let plan = plan_with(setting, None);
    let text = &plan.append;
    assert_eq!(text.matches("\nsource_availability = ").count(), 17);
    assert_eq!(text.matches("\navailability = ").count(), 17);
    assert!(
        text.contains("because its availability feature was on"),
        "{text}"
    );
    let shown = plan.report.to_string();
    assert!(shown.contains("its availability feature is on"), "{shown}");
    assert!(!shown.contains("warning"), "{shown}");
}

#[test]
fn disabled_writes_only_the_instance_level_and_says_so() {
    let setting = parse_bridge_info(INFO_DISABLED.as_bytes());
    let plan = plan_with(setting, None);
    let text = &plan.append;
    assert_eq!(text.matches("\nsource_availability = ").count(), 17);
    assert_eq!(text.matches("\navailability = ").count(), 0);
    assert!(
        text.contains("availability feature was off at the import"),
        "{text}"
    );
    // The file is valid, its mappings resolve, and the resolved device has no own topic.
    for table in tables(text).values() {
        let mapping: Mapping = table["mapping"].clone().try_into().expect("a mapping");
        assert!(mapping.source_availability.is_some());
        assert!(mapping.availability.is_none());
    }
    for device in &fixture() {
        let Mapped::Imported(device) = map_device(device, &options(setting)) else {
            continue;
        };
        let resolved = resolve(&device.definition()).expect("the mapping resolves");
        assert!(resolved.source_availability.is_some() && resolved.availability.is_none());
    }
    let shown = plan.report.to_string();
    assert!(shown.contains("availability feature is off"), "{shown}");
    assert!(shown.contains("`zigbee2mqtt/bridge/state`."), "{shown}");
    assert!(!shown.contains("warning"), "{shown}");
}

#[test]
fn unknown_writes_both_levels_and_warns() {
    for info in [Some(INFO_UNKNOWN.as_bytes()), None] {
        let setting = info.map_or(AvailabilitySetting::Unknown, parse_bridge_info);
        let plan = plan_with(setting, None);
        let text = &plan.append;
        assert_eq!(text.matches("\navailability = ").count(), 17);
        assert!(text.contains("could not read that setting"), "{text}");
        let shown = plan.report.to_string();
        assert!(
            shown.contains("warning: the import could not read"),
            "{shown}"
        );
        assert!(shown.contains("zigbee2mqtt/bridge/info"), "{shown}");
        assert!(shown.contains("stay unreachable"), "{shown}");
    }
}

#[test]
fn a_reimport_keeps_existing_tables_byte_for_byte_whatever_the_setting() {
    let first = plan_with(AvailabilitySetting::Enabled, None).append;
    for setting in [AvailabilitySetting::Disabled, AvailabilitySetting::Unknown] {
        let again = plan_with(setting, Some(&first));
        assert!(again.append.is_empty(), "{setting:?}");
        assert!(again.report.added.is_empty() && again.report.differing.is_empty());
        assert!(again.report.without_availability.is_empty());
    }
    // With the feature off, a table without the device's own topic is complete, and one
    // with it is left alone.
    let off = plan_with(AvailabilitySetting::Disabled, None).append;
    let again = plan_with(AvailabilitySetting::Disabled, Some(&off));
    assert!(again.append.is_empty());
    assert!(
        again.report.without_availability.is_empty(),
        "{}",
        again.report
    );
    assert!(again.report.differing.is_empty());
    // With it on or unknown, the same table is reported as lacking the topic.
    let on = plan_with(AvailabilitySetting::Enabled, Some(&off));
    assert_eq!(on.report.without_availability.len(), 17);
    assert!(on.append.is_empty());
}

// --- The broker -----------------------------------------------------------------------------

/// A broker that takes the device list, with the fixture retained on `topic`.
async fn broker_with_list(topic: &str) -> (u16, TestClient) {
    let port = start_broker_for_payloads(1024 * 1024);
    let zigbee = TestClient::connect(port, "zigbee2mqtt").await;
    zigbee.publish(topic, FIXTURE, true).await;
    (port, zigbee)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_device_list_is_read_from_the_adapters_broker() {
    assert_eq!(devices_topic("zigbee"), "zigbee/bridge/devices");
    let (port, _zigbee) = broker_with_list("zigbee/bridge/devices").await;
    // The running bridge's will and connected state stay untouched: a watcher sees nothing
    // published by the import.
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/#").await;

    let payload = fetch_device_list(&config(port, ""), "home", "zigbee", Duration::from_secs(10))
        .await
        .expect("the list is read");
    assert_eq!(payload, FIXTURE.as_bytes());
    let devices = parse_device_list(&payload).expect("a device list");
    assert_eq!(devices.len(), 22);
    assert!(watcher.collect(Duration::from_millis(300)).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_information_is_read_with_the_device_list() {
    let (port, zigbee) = broker_with_list("zigbee/bridge/devices").await;
    zigbee
        .publish("zigbee/bridge/info", INFO_DISABLED, true)
        .await;
    let fetched = fetch_import_data(&config(port, ""), "home", "zigbee", Duration::from_secs(10))
        .await
        .expect("the data is read");
    assert_eq!(fetched.devices, FIXTURE.as_bytes());
    let info = fetched.bridge_info.expect("the information is there");
    assert_eq!(info, INFO_DISABLED.as_bytes());
    assert_eq!(parse_bridge_info(&info), AvailabilitySetting::Disabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_information_that_arrives_after_the_grace_time_is_still_read() {
    let (port, zigbee) = broker_with_list("zigbee/bridge/devices").await;
    // The information shows up well after 1.5 s (a large payload behind the list on a slow
    // link); the timeout is longer than that.
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        zigbee
            .publish("zigbee/bridge/info", INFO_DISABLED, true)
            .await;
        zigbee
    });
    let started = std::time::Instant::now();
    let fetched = fetch_import_data(&config(port, ""), "home", "zigbee", Duration::from_secs(10))
        .await
        .expect("the data is read");
    let info = fetched.bridge_info.expect("the late information is read");
    assert_eq!(parse_bridge_info(&info), AvailabilitySetting::Disabled);
    // The wait ends when the information is there, not when the timeout is over.
    assert!(started.elapsed() < Duration::from_secs(8));
    drop(late.await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_bridge_information_does_not_fail_the_import() {
    let (port, _zigbee) = broker_with_list("zigbee/bridge/devices").await;
    let fetched = fetch_import_data(&config(port, ""), "home", "zigbee", Duration::from_secs(2))
        .await
        .expect("the list is read without the information");
    assert_eq!(fetched.devices, FIXTURE.as_bytes());
    assert_eq!(fetched.bridge_info, None);
    let setting = fetched
        .bridge_info
        .as_deref()
        .map_or(AvailabilitySetting::Unknown, parse_bridge_info);
    assert_eq!(setting, AvailabilitySetting::Unknown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn information_without_the_device_list_still_times_out_on_the_list() {
    let port = start_broker_for_payloads(1024 * 1024);
    let zigbee = TestClient::connect(port, "zigbee2mqtt").await;
    zigbee
        .publish("zigbee/bridge/info", INFO_ENABLED, true)
        .await;
    let error = fetch_import_data(
        &config(port, ""),
        "home",
        "zigbee",
        Duration::from_millis(500),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broker_without_the_list_times_out_naming_the_topic() {
    let (port, _zigbee) = broker_with_list("zigbee/bridge/devices").await;
    let error = fetch_device_list(
        &config(port, ""),
        "home",
        "zigbee2mqtt",
        Duration::from_millis(400),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert!(
        error.to_string().contains("`zigbee2mqtt/bridge/devices`"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_broker_fails_at_once_without_the_credentials() {
    let closed = support::ClosedPort::new();
    let config = config(
        closed.port,
        "username = \"bridge\"\npassword = \"hunter2-secret\"\n",
    );
    let started = std::time::Instant::now();
    let error = fetch_device_list(&config, "home", "zigbee2mqtt", Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(matches!(error, FetchError::Connection { .. }), "{error}");
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("127.0.0.1"), "{shown}");
    assert!(!shown.contains("hunter2-secret"), "{shown}");
    assert!(!shown.contains("bridge"), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unusable_adapter_configuration_is_refused_before_connecting() {
    let mut config = config(1, "");
    config.url = String::from("http://broker.invalid");
    let error = fetch_device_list(&config, "home", "zigbee2mqtt", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(error, FetchError::Config(_)), "{error}");
}

/// The imported devices on the adapter itself: a state message of `Zigbee2MQTT` reaches the
/// attributes, and a command leaves as the JSON object `Zigbee2MQTT` takes on the `set` topic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_devices_work_on_the_adapter() {
    const LAMP: u16 = 2;
    const THERMOMETER: u16 = 3;
    const ON: CommandId = CommandId::new(0x01);

    let port = start_broker();
    let zigbee = TestClient::connect(port, "zigbee2mqtt").await;
    // Zigbee2MQTT says on `bridge/state` that it runs (here in its JSON form) and on a topic
    // per device whether the device is there (here in its plain form).
    zigbee
        .publish("zigbee2mqtt/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    zigbee
        .publish("zigbee2mqtt/Desk lamp/availability", "online", true)
        .await;
    let devices = vec![
        imported("Desk lamp").definition(),
        imported("Bath thermometer").definition(),
    ];
    let harness = Harness::start(config(port, ""), devices).await;
    harness.wait_health(&Health::Healthy).await;

    zigbee
        .publish(
            "zigbee2mqtt/Desk lamp",
            r#"{"state":"ON","brightness":77,"linkquality":120}"#,
            true,
        )
        .await;
    zigbee
        .publish(
            "zigbee2mqtt/Bath thermometer",
            r#"{"temperature":23.4,"battery":88,"linkquality":61}"#,
            true,
        )
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    harness
        .wait_value(LAMP, LEVEL_CONTROL, MEASURED, &Value::U8(77))
        .await;
    harness
        .wait_value(THERMOMETER, TEMPERATURE, MEASURED, &Value::I16(2340))
        .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    // The thermometer has its value, but Zigbee2MQTT has not said that it is there.
    assert_eq!(harness.reachable(THERMOMETER), Some(Value::Bool(false)));
    zigbee
        .publish(
            "zigbee2mqtt/Bath thermometer/availability",
            r#"{"state":"online"}"#,
            true,
        )
        .await;
    harness
        .wait_value(THERMOMETER, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    // Zigbee2MQTT stops: both devices are unreachable; it is back: both are reachable.
    zigbee
        .publish("zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#, true)
        .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(false))
        .await;
    harness
        .wait_value(THERMOMETER, BRIDGED_DEVICE, REACHABLE, &Value::Bool(false))
        .await;
    zigbee
        .publish("zigbee2mqtt/bridge/state", "online", true)
        .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    harness
        .wait_value(THERMOMETER, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;

    // A state message without the brightness leaves the level as it is.
    zigbee
        .publish("zigbee2mqtt/Desk lamp", r#"{"state":"OFF"}"#, true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    assert_eq!(
        harness
            .fake
            .read(EndpointId::new(LAMP), LEVEL_CONTROL, MEASURED),
        Some(Value::U8(77))
    );

    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("zigbee2mqtt/Desk lamp/set").await;
    harness
        .fake
        .invoke(EndpointId::new(LAMP), ON_OFF, ON, Value::Null)
        .await
        .expect("answered");
    let set = watcher.expect("zigbee2mqtt/Desk lamp/set").await;
    assert_eq!(set.json(), json!({"state": "ON"}));
    assert!(!set.retain);
    harness.shutdown().await;
}

#[test]
fn the_fixture_is_anonymous_by_construction() {
    // Invented addresses from one block, no network key, no coordinates, no real identifiers.
    for device in fixture_json() {
        let address = device["ieee_address"].as_str().unwrap();
        assert!(address.starts_with("0x0000000000000a"), "{address}");
    }
    for forbidden in ["network_key", "pan_id", "latitude", "@", "password"] {
        assert!(!FIXTURE.contains(forbidden), "{forbidden}");
    }
    let _ = payload::parse(FIXTURE.as_bytes());
}
