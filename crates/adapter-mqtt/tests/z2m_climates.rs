//! The `Zigbee2MQTT` import of thermostats: the `climate` exposes of the fixture
//! `fixtures/z2m/climates.json` become `thermostat` devices that heat, cool or both as their
//! setpoints say, with the system modes the exposes list as far as Matter has them; what a
//! thermostat cannot be made from is left out with the reason, the rendered file reads back
//! as what was mapped, and an imported thermostat works on the adapter.
//!
//! The fixture is written for these tests in the format `Zigbee2MQTT` documents, with
//! invented names, models and addresses: a radiator valve that names its setpoint
//! `current_heating_setpoint`, a thermostat that heats and cools, one with an auto mode and a
//! dead band, a heat pump with modes Matter does not know and an auto mode without a dead
//! band, a valve without a system mode, and four devices no thermostat can be made from (no
//! setpoint, no local temperature, a setpoint that cannot be set, heating and cooling without
//! a mode).

#![cfg(feature = "z2m-import")]

mod support;

use std::collections::BTreeSet;

use matter_rs_adapter_mqtt::mapping::resolve;
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportedDevice, Mapped, map_device,
    parse_device_list, plan_import,
};
use matter_rs_adapter_mqtt::{ItemMapping, Mapping};
use matter_rs_bridge::{DeviceKind, PartFeature};
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};
use serde_json::{Value as Json, json};

use support::{BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, fields, start_broker};

const FIXTURE: &str = include_str!("fixtures/z2m/climates.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

fn fixture() -> Vec<Device> {
    parse_device_list(FIXTURE.as_bytes()).expect("the fixture is a device list")
}

fn mapped(name: &str) -> Mapped {
    let devices = fixture();
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"));
    map_device(device, &OPTIONS)
}

fn imported(name: &str) -> ImportedDevice {
    match mapped(name) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

fn reason(name: &str) -> String {
    match mapped(name) {
        Mapped::NotImported(not_imported) => not_imported.reason,
        other => panic!("{name} is not refused: {other:?}"),
    }
}

/// The features of the thermostat as the adapter resolves the imported mapping.
fn features(device: &ImportedDevice) -> BTreeSet<PartFeature> {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    assert_eq!(resolved.spec.parts.len(), 1);
    assert_eq!(resolved.spec.parts[0].kind, DeviceKind::Thermostat);
    resolved.spec.parts[0].features.iter().copied().collect()
}

fn items(device: &ImportedDevice) -> Vec<&str> {
    device.mapping.items.keys().map(String::as_str).collect()
}

/// An item that reads a property of the state message with a factor.
fn reading(friendly_name: &str, property: &str, factor: f64) -> ItemMapping {
    ItemMapping {
        status: Some(format!("zigbee2mqtt/{friendly_name}")),
        path: Some(format!("/{property}")),
        factor: Some(factor),
        ..ItemMapping::default()
    }
}

/// A setpoint: read from the state message, set through the `set` topic.
fn setpoint(friendly_name: &str, property: &str) -> ItemMapping {
    ItemMapping {
        set: Some(format!("zigbee2mqtt/{friendly_name}/set")),
        ..reading(friendly_name, property, 100.0)
    }
}

fn fixed(value: &Json) -> ItemMapping {
    ItemMapping {
        value: Some(value.clone()),
        ..ItemMapping::default()
    }
}

fn words(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, Json> {
    pairs
        .iter()
        .map(|(theirs, ours)| ((*theirs).to_owned(), json!(ours)))
        .collect()
}

/// The `map` of an item of the imported device.
fn map_of(device: &ImportedDevice, item: &str) -> std::collections::BTreeMap<String, Json> {
    device.mapping.items[item]
        .map
        .clone()
        .unwrap_or_else(|| panic!("`{item}` has no map"))
}

fn noted(device: &ImportedDevice, text: &str) -> bool {
    device.notes.iter().any(|note| note.contains(text))
}

/// What an item of the imported device reads from a state message.
fn inbound(device: &ImportedDevice, item: &str, state: &Json) -> Value {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved.item(0, item).expect("the item is mapped");
    item.transform()
        .inbound(item.attribute.value_type, Some(state.clone()))
        .expect("the state is read")
}

/// What a `set` of the imported device carries for a value of an item.
fn outbound(device: &ImportedDevice, item: &str, value: &Value) -> Option<Json> {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved.item(0, item).expect("the item is mapped");
    item.transform().outbound(item.attribute.value_type, value)
}

// --- What a climate becomes -----------------------------------------------------------------

#[test]
fn a_radiator_valve_is_a_thermostat_that_heats() {
    let valve = imported("Bathroom valve");
    assert_eq!(valve.kinds(), ["thermostat"]);
    assert_eq!(
        valve.parts[0].from,
        "climate (local_temperature, current_heating_setpoint, system_mode, running_state)"
    );
    assert_eq!(valve.not_mapped, ["battery", "linkquality"]);
    assert_eq!(
        items(&valve),
        [
            "heating-setpoint",
            "heating-setpoint-max",
            "heating-setpoint-min",
            "local-temperature",
            "running-state",
            "system-mode",
        ]
    );
    // The setpoint is the one the valve names `current_heating_setpoint`, in hundredths of a
    // degree; its limits are the range of the expose.
    assert_eq!(
        valve.mapping.items["heating-setpoint"],
        setpoint("Bathroom valve", "current_heating_setpoint")
    );
    assert_eq!(
        valve.mapping.items["heating-setpoint-min"],
        fixed(&json!(500))
    );
    assert_eq!(
        valve.mapping.items["heating-setpoint-max"],
        fixed(&json!(3500))
    );
    assert_eq!(
        valve.mapping.items["local-temperature"],
        reading("Bathroom valve", "local_temperature", 100.0)
    );
    assert_eq!(
        map_of(&valve, "system-mode"),
        words(&[("heat", "heat"), ("off", "off")])
    );
    assert_eq!(
        map_of(&valve, "running-state"),
        words(&[("idle", "idle"), ("heat", "heating")])
    );
    assert!(valve.notes.is_empty(), "{:?}", valve.notes);
    // Heating only, with the two modes the valve has.
    assert_eq!(
        features(&valve),
        BTreeSet::from([
            PartFeature::Heating,
            PartFeature::RunningState,
            PartFeature::SystemModeOff,
            PartFeature::SystemModeHeat,
        ])
    );

    assert_eq!(
        inbound(
            &valve,
            "local-temperature",
            &json!({ "local_temperature": 21.5 })
        ),
        Value::I16(2150)
    );
    assert_eq!(
        outbound(&valve, "heating-setpoint", &Value::I16(1950)),
        Some(json!({ "current_heating_setpoint": 19.5 }))
    );
    assert_eq!(
        outbound(&valve, "system-mode", &Value::U8(4)),
        Some(json!({ "system_mode": "heat" }))
    );
    assert_eq!(
        inbound(&valve, "system-mode", &json!({ "system_mode": "off" })),
        Value::U8(0)
    );
}

#[test]
fn a_climate_with_both_setpoints_heats_and_cools() {
    let climate = imported("Living room climate");
    assert_eq!(climate.kinds(), ["thermostat"]);
    assert_eq!(
        items(&climate),
        [
            "cooling-setpoint",
            "cooling-setpoint-max",
            "cooling-setpoint-min",
            "heating-setpoint",
            "heating-setpoint-max",
            "heating-setpoint-min",
            "local-temperature",
            "running-state",
            "system-mode",
        ]
    );
    assert_eq!(
        climate.mapping.items["cooling-setpoint"],
        setpoint("Living room climate", "occupied_cooling_setpoint")
    );
    for (item, limit) in [
        ("heating-setpoint-min", 700),
        ("heating-setpoint-max", 3000),
        ("cooling-setpoint-min", 1600),
        ("cooling-setpoint-max", 3200),
    ] {
        assert_eq!(climate.mapping.items[item], fixed(&json!(limit)), "{item}");
    }
    assert_eq!(
        map_of(&climate, "system-mode"),
        words(&[("off", "off"), ("heat", "heat"), ("cool", "cool")])
    );
    assert_eq!(
        map_of(&climate, "running-state"),
        words(&[("idle", "idle"), ("heat", "heating"), ("cool", "cooling")])
    );
    assert!(climate.notes.is_empty(), "{:?}", climate.notes);
    // No auto mode: the source has none, so there is no dead band either.
    assert_eq!(
        features(&climate),
        BTreeSet::from([
            PartFeature::Heating,
            PartFeature::Cooling,
            PartFeature::RunningState,
            PartFeature::SystemModeOff,
            PartFeature::SystemModeHeat,
            PartFeature::SystemModeCool,
        ])
    );
}

#[test]
fn the_auto_mode_comes_with_the_dead_band_of_the_device() {
    let climate = imported("Office climate");
    assert_eq!(
        climate.parts[0].from,
        "climate (local_temperature, occupied_heating_setpoint, occupied_cooling_setpoint, \
         system_mode, min_setpoint_deadband, running_state)"
    );
    assert_eq!(climate.not_mapped, ["linkquality"]);
    assert_eq!(
        map_of(&climate, "system-mode"),
        words(&[
            ("off", "off"),
            ("auto", "auto"),
            ("heat", "heat"),
            ("cool", "cool")
        ])
    );
    // The dead band is read from the device, in degrees, and never invented.
    assert_eq!(
        climate.mapping.items["dead-band"],
        reading("Office climate", "min_setpoint_deadband", 10.0)
    );
    assert_eq!(
        inbound(
            &climate,
            "dead-band",
            &json!({ "min_setpoint_deadband": 1.5 })
        ),
        Value::I8(15)
    );
    assert!(features(&climate).contains(&PartFeature::AutoMode));
    assert!(noted(&climate, "`min_setpoint_deadband`"));
    // A running state Matter has no bit for here is named, the others are mapped.
    assert_eq!(
        map_of(&climate, "running-state"),
        words(&[("idle", "idle"), ("heat", "heating"), ("cool", "cooling")])
    );
    assert!(noted(
        &climate,
        "Running states that are not mapped: `fan_only`"
    ));
}

#[test]
fn system_modes_that_matter_does_not_have_are_left_out_with_a_note() {
    let pump = imported("Attic climate");
    assert_eq!(
        map_of(&pump, "system-mode"),
        words(&[("off", "off"), ("heat", "heat"), ("cool", "cool")])
    );
    assert!(
        noted(&pump, "System modes that are not mapped: `dry`, `fan_only`"),
        "{:?}",
        pump.notes
    );
    // An auto mode without a dead band that can be read is not offered: the distance between
    // the setpoints would have to be invented.
    assert!(
        noted(
            &pump,
            "Its system mode `auto` is not mapped: the auto mode of Matter needs the least \
             distance between the two setpoints"
        ),
        "{:?}",
        pump.notes
    );
    assert!(!pump.mapping.items.contains_key("dead-band"));
    let features = features(&pump);
    assert!(!features.contains(&PartFeature::AutoMode));
    assert!(features.contains(&PartFeature::Heating) && features.contains(&PartFeature::Cooling));

    // On a device with one setpoint `auto` is no mode of Matter at all.
    let radiator = {
        let devices = parse_device_list(include_bytes!("fixtures/z2m/devices.json"))
            .expect("the fixture is a device list");
        let device = devices
            .iter()
            .find(|device| device.friendly_name.as_deref() == Some("Radiator"))
            .expect("the radiator");
        match map_device(device, &OPTIONS) {
            Mapped::Imported(device) => *device,
            other => panic!("the radiator is not imported: {other:?}"),
        }
    };
    assert_eq!(radiator.kinds(), ["thermostat"]);
    assert_eq!(
        map_of(&radiator, "system-mode"),
        words(&[("off", "off"), ("heat", "heat")])
    );
    assert!(noted(&radiator, "the device has one setpoint"));
}

#[test]
fn a_valve_without_a_system_mode_always_heats() {
    let valve = imported("Cabin valve");
    assert_eq!(valve.mapping.items["system-mode"], fixed(&json!("heat")));
    assert!(noted(&valve, "always shown in the mode `heat`"));
    // No mode can be written: the thermostat has none of the mode features.
    assert_eq!(features(&valve), BTreeSet::from([PartFeature::Heating]));
}

#[test]
fn a_climate_without_a_setpoint_or_a_temperature_is_left_out_with_the_reason() {
    for (name, expected) in [
        (
            "Hallway display",
            "`climate`: it exposes no setpoint (`occupied_heating_setpoint`, \
             `current_heating_setpoint` or `occupied_cooling_setpoint`), which a thermostat is \
             set through",
        ),
        (
            "Garage heater",
            "`climate`: it exposes no `local_temperature`, which a thermostat reports",
        ),
        (
            "Shed valve",
            "`climate`: none of its setpoints can be mapped (`occupied_heating_setpoint`: \
             cannot be set)",
        ),
        (
            "Pool climate",
            "`climate`: it heats and cools and has no `system_mode` that can be mapped",
        ),
    ] {
        let reason = reason(name);
        assert!(reason.contains(expected), "{name}: {reason}");
    }
}

// --- The file ---------------------------------------------------------------------------------

fn tables(text: &str) -> toml::Table {
    let file: toml::Table = text.parse().expect("the rendered file is TOML");
    file["devices"].as_table().expect("a table").clone()
}

#[test]
fn the_written_file_reads_back_as_what_was_mapped() {
    let devices = fixture();
    let plan = plan_import(&devices, None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert_eq!(plan.report.listed, 9);
    assert_eq!(plan.report.added.len(), 5);
    assert_eq!(plan.report.not_imported.len(), 4);
    let text = &plan.append;
    let tables = tables(text);
    assert_eq!(tables.len(), 5);
    for device in &devices {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            continue;
        };
        let table = tables[&device.id].as_table().expect("a table");
        assert_eq!(table["kind"].as_str(), Some("thermostat"));
        let mapping: Mapping = table["mapping"].clone().try_into().expect("a mapping");
        assert_eq!(mapping, device.mapping, "{}", device.id);
        // The file is a configuration the adapter takes.
        resolve(&device.definition()).expect("the mapping resolves");
    }

    for expected in [
        "# Bathroom valve (0x0000000000000c01): Thermix TX-V5, Radiator valve\n\
         # Mapped: climate (local_temperature, current_heating_setpoint, system_mode, \
         running_state) ->\n\
         # thermostat.\n\
         # Not mapped: battery, linkquality.\n\
         [devices.z2m-0x0000000000000c01]\n\
         kind = \"thermostat\"\n\
         adapter = \"home\"\n\
         name = \"Bathroom valve\"\n",
        "[devices.z2m-0x0000000000000c01.mapping.items.heating-setpoint]\n\
         status = \"zigbee2mqtt/Bathroom valve\"\n\
         set = \"zigbee2mqtt/Bathroom valve/set\"\n\
         path = \"/current_heating_setpoint\"\n\
         factor = 100\n",
        "[devices.z2m-0x0000000000000c01.mapping.items.heating-setpoint-min]\n\
         value = 500\n",
        "[devices.z2m-0x0000000000000c03.mapping.items.dead-band]\n\
         status = \"zigbee2mqtt/Office climate\"\n\
         path = \"/min_setpoint_deadband\"\n\
         factor = 10\n",
        "[devices.z2m-0x0000000000000c05.mapping.items.system-mode]\n\
         value = \"heat\"\n",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    let report = plan.report.to_string();
    for expected in [
        "  z2m-0x0000000000000c02 \"Living room climate\": thermostat",
        "  \"Hallway display\" (0x0000000000000c06): none of its exposes maps",
        "  \"Pool climate\" (0x0000000000000c09): none of its exposes maps",
    ] {
        assert!(
            report.contains(expected),
            "missing {expected:?} in\n{report}"
        );
    }

    // A second import of the same list adds nothing and changes nothing.
    let again = plan_import(&devices, Some(text), &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert_eq!(again.append, "");
    assert_eq!(again.report.unchanged.len(), 5);
    assert!(again.report.differing.is_empty());
}

#[test]
fn the_fixture_is_anonymous_by_construction() {
    let list: Vec<Json> = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    for device in &list {
        let address = device["ieee_address"].as_str().expect("an address");
        assert!(address.starts_with("0x0000000000000c"), "{address}");
    }
    for forbidden in ["network_key", "pan_id", "latitude", "@", "password"] {
        assert!(!FIXTURE.contains(forbidden), "{forbidden}");
    }
}

// --- On the adapter ---------------------------------------------------------------------------

const THERMOSTAT: ClusterId = ClusterId::new(0x0201);
const LOCAL_TEMPERATURE: AttributeId = AttributeId::new(0x0000);
const COOLING_SETPOINT: AttributeId = AttributeId::new(0x0011);
const HEATING_SETPOINT: AttributeId = AttributeId::new(0x0012);
const DEAD_BAND: AttributeId = AttributeId::new(0x0019);
const CONTROL_SEQUENCE: AttributeId = AttributeId::new(0x001B);
const SYSTEM_MODE: AttributeId = AttributeId::new(0x001C);
const RUNNING_STATE: AttributeId = AttributeId::new(0x0029);
const SETPOINT_RAISE_LOWER: CommandId = CommandId::new(0x00);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_thermostat_works_on_the_adapter() {
    let climate = imported("Office climate");
    let port = start_broker();
    let source = TestClient::connect(port, "zigbee2mqtt").await;
    source
        .publish("zigbee2mqtt/bridge/state", "{\"state\":\"online\"}", true)
        .await;
    source
        .publish("zigbee2mqtt/Office climate/availability", "online", true)
        .await;
    // One state message of the device carries everything, the dead band too.
    source
        .publish(
            "zigbee2mqtt/Office climate",
            r#"{"local_temperature":21.4,"occupied_heating_setpoint":20,
                "occupied_cooling_setpoint":25,"system_mode":"auto","running_state":"idle",
                "min_setpoint_deadband":2,"linkquality":80}"#,
            true,
        )
        .await;
    let harness = Harness::start(config(port, ""), vec![climate.definition()]).await;
    let endpoint = EndpointId::new(2);
    let wait = |attribute: AttributeId, expected: Value| {
        let harness = &harness;
        async move {
            harness
                .wait_value(2, THERMOSTAT, attribute, &expected)
                .await;
        }
    };
    harness
        .wait_value(2, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    let description = harness
        .fake
        .endpoints()
        .into_iter()
        .find(|description| description.id == endpoint)
        .expect("the thermostat has an endpoint");
    assert_eq!(description.device_types[0].id.raw(), 0x0301);
    // Heating, cooling and the auto mode.
    assert_eq!(
        description.cluster(THERMOSTAT).map(|c| c.feature_map),
        Some(0x23)
    );
    assert_eq!(
        harness.fake.read(endpoint, THERMOSTAT, CONTROL_SEQUENCE),
        Some(Value::U8(4))
    );
    wait(LOCAL_TEMPERATURE, Value::I16(2140)).await;
    wait(HEATING_SETPOINT, Value::I16(2000)).await;
    wait(COOLING_SETPOINT, Value::I16(2500)).await;
    wait(DEAD_BAND, Value::I8(20)).await;
    wait(SYSTEM_MODE, Value::U8(1)).await;
    wait(RUNNING_STATE, Value::U16(0)).await;

    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("zigbee2mqtt/Office climate/set").await;
    let write = |attribute: AttributeId, value: Value| {
        let fake = harness.fake.clone();
        async move {
            fake.write(endpoint, THERMOSTAT, attribute, value)
                .await
                .expect("the write is answered")
                .status
        }
    };
    // A setpoint within its limits goes to Zigbee2MQTT in degrees.
    assert_eq!(
        write(HEATING_SETPOINT, Value::I16(2150)).await,
        Status::Success
    );
    assert_eq!(
        watcher
            .expect("zigbee2mqtt/Office climate/set")
            .await
            .json(),
        json!({ "occupied_heating_setpoint": 21.5 })
    );
    // Beyond the range of the expose it is refused, and nothing is sent.
    assert_eq!(
        write(HEATING_SETPOINT, Value::I16(3050)).await,
        Status::ConstraintError
    );
    // A mode of the device is written by its word.
    assert_eq!(write(SYSTEM_MODE, Value::U8(3)).await, Status::Success);
    assert_eq!(
        watcher
            .expect("zigbee2mqtt/Office climate/set")
            .await
            .json(),
        json!({ "system_mode": "cool" })
    );
    // SetpointRaiseLower: the cooling setpoint down by one degree.
    let invoked = harness
        .fake
        .invoke(
            endpoint,
            THERMOSTAT,
            SETPOINT_RAISE_LOWER,
            fields(&[(0, Value::U8(1)), (1, Value::I8(-10))]),
        )
        .await
        .expect("the command is answered");
    assert_eq!(invoked.status, Status::Success);
    assert_eq!(
        watcher
            .expect("zigbee2mqtt/Office climate/set")
            .await
            .json(),
        json!({ "occupied_cooling_setpoint": 24 })
    );

    // The device reports what it does.
    source
        .publish(
            "zigbee2mqtt/Office climate",
            r#"{"local_temperature":26.1,"system_mode":"cool","running_state":"cool"}"#,
            false,
        )
        .await;
    wait(LOCAL_TEMPERATURE, Value::I16(2610)).await;
    wait(SYSTEM_MODE, Value::U8(3)).await;
    wait(RUNNING_STATE, Value::U16(2)).await;
    harness.shutdown().await;
}
