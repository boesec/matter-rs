//! The devices a controller commissioned as topics of the instance: what is published for
//! a node, how a `set` message is read, and the Home Assistant discovery message of every
//! kind, compared with the golden files in `tests/fixtures/discovery/`.
//!
//! `UPDATE_GOLDEN=1 cargo test -p matter-rs-adapter-mqtt --all-features --test nodes`
//! rewrites the golden files; the change is then reviewed like code.

#![cfg(feature = "role-controller")]

mod support;

use std::path::PathBuf;

use matter_rs_adapter_api::controlled::{
    ControlledSet, ControlledState, FirmwareUpdate, Measured, Reading, UpdateAvailability,
};
use matter_rs_adapter_mqtt::{attributes, discovery, nodes, payload};
use matter_rs_bridge::{Attribute, DeviceKind};
use matter_rs_engine::{EndpointId, NodeId, Value};
use serde_json::{Value as Json, json};

use support::controlled::{
    Readings, device, ended, firmware, found, measured, measuring_plug, running, values,
};

fn state(kinds: &[DeviceKind], reported: &[(u16, Attribute, Value)]) -> ControlledState {
    ControlledState {
        device: device(7, "Hall", "hall", kinds).into(),
        reachable: true,
        values: values(reported),
        readings: Readings::new(),
        update: None,
    }
}

/// A plug that measures, with an electrical sensor of its own on endpoint 2, and what it
/// reported.
fn plug(reported: &[(u16, Reading, Measured)]) -> ControlledState {
    ControlledState {
        device: measuring_plug(7, "Plug", "plug", true).into(),
        reachable: true,
        values: values(&[(1, Attribute::OnOff, Value::Bool(true))]),
        readings: measured(reported),
        update: None,
    }
}

fn published(state: &ControlledState) -> Vec<(String, Json)> {
    nodes::status_of(state)
}

fn item(topic: &str, value: Json) -> (String, Json) {
    (topic.to_owned(), value)
}

#[test]
fn a_node_publishes_reachable_and_what_its_device_reported() {
    let lamp = state(
        &[DeviceKind::DimmableLight, DeviceKind::TemperatureSensor],
        &[
            (1, Attribute::OnOff, Value::Bool(true)),
            (2, Attribute::Temperature, Value::Null),
        ],
    );
    assert_eq!(
        published(&lamp),
        [
            item("nodes/hall/reachable", json!(true)),
            item("nodes/hall/1/on_off", json!(true)),
            // The level was never reported: it has no topic. A null the device reported is
            // null.
            item("nodes/hall/2/temperature", Json::Null),
        ]
    );
}

#[test]
fn a_node_that_is_not_mirrored_publishes_nothing() {
    let mut hidden = state(
        &[DeviceKind::OnOffLight],
        &[(1, Attribute::OnOff, Value::Bool(true))],
    );
    let mut settings = (*hidden.device).clone();
    settings.mirrored = false;
    hidden.device = settings.into();
    assert_eq!(published(&hidden), []);
    let instance = discovery::Instance {
        name: "matter",
        json_payloads: true,
        version: "1.0.0",
    };
    assert_eq!(discovery::document(instance, &hidden.device, None), None);
}

#[test]
fn the_items_carry_the_units_of_the_device_mappings() {
    let all = state(
        &[
            DeviceKind::ExtendedColorLight,
            DeviceKind::ContactSensor,
            DeviceKind::OccupancySensor,
            DeviceKind::WindowCovering,
            DeviceKind::Thermostat,
            DeviceKind::HumiditySensor,
        ],
        &[
            (1, Attribute::CurrentLevel, Value::U8(254)),
            (1, Attribute::ColorTemperatureMireds, Value::U16(370)),
            (2, Attribute::StateValue, Value::Bool(false)),
            (3, Attribute::Occupancy, Value::U8(1)),
            (4, Attribute::LiftPosition, Value::U16(2500)),
            (4, Attribute::CoveringOperationalStatus, Value::U8(0b10)),
            (5, Attribute::LocalTemperature, Value::I16(2150)),
            (5, Attribute::SystemMode, Value::U8(4)),
            (5, Attribute::ThermostatRunningState, Value::U16(1)),
            (6, Attribute::Humidity, Value::U16(5540)),
        ],
    );
    assert_eq!(
        published(&all)[1..],
        [
            item("nodes/hall/1/level", json!(254)),
            item("nodes/hall/1/color_temperature", json!(370)),
            item("nodes/hall/2/state", json!(false)),
            item("nodes/hall/3/occupancy", json!(true)),
            item("nodes/hall/4/moving", json!("closing")),
            item("nodes/hall/4/position", json!(2500)),
            item("nodes/hall/5/local_temperature", json!(2150)),
            item("nodes/hall/5/system_mode", json!("heat")),
            item("nodes/hall/5/running_state", json!("heating")),
            item("nodes/hall/6/humidity", json!(5540)),
        ]
    );

    // A mode the item has no word for is null, never a word that is not true.
    let odd = state(
        &[DeviceKind::Thermostat],
        &[(1, Attribute::SystemMode, Value::U8(7))],
    );
    assert_eq!(
        published(&odd)[1..],
        [item("nodes/hall/1/system_mode", Json::Null)]
    );
}

#[test]
fn a_number_reads_the_same_in_whatever_width_the_device_sent_it() {
    // A device may send a number in a wider encoding than it needs; the items read the number.
    let wide = state(
        &[
            DeviceKind::OccupancySensor,
            DeviceKind::WindowCovering,
            DeviceKind::Thermostat,
            DeviceKind::DimmableLight,
        ],
        &[
            (1, Attribute::Occupancy, Value::U64(1)),
            (2, Attribute::CoveringOperationalStatus, Value::U64(0b01)),
            (2, Attribute::LiftPosition, Value::U64(2500)),
            (3, Attribute::LocalTemperature, Value::I64(-150)),
            (3, Attribute::SystemMode, Value::U64(4)),
            (3, Attribute::ThermostatRunningState, Value::U64(0b10)),
            (4, Attribute::CurrentLevel, Value::U64(254)),
        ],
    );
    assert_eq!(
        published(&wide)[1..],
        [
            item("nodes/hall/1/occupancy", json!(true)),
            item("nodes/hall/2/moving", json!("opening")),
            item("nodes/hall/2/position", json!(2500)),
            item("nodes/hall/3/local_temperature", json!(-150)),
            item("nodes/hall/3/system_mode", json!("heat")),
            item("nodes/hall/3/running_state", json!("cooling")),
            item("nodes/hall/4/level", json!(254)),
        ]
    );

    // A number beyond what any item holds is not published, and a signed number is no bitmap.
    let odd = state(
        &[DeviceKind::DimmableLight, DeviceKind::OccupancySensor],
        &[
            (1, Attribute::CurrentLevel, Value::U64(u64::MAX)),
            (2, Attribute::Occupancy, Value::I64(1)),
        ],
    );
    assert_eq!(published(&odd)[1..], []);
}

#[test]
fn a_set_topic_names_node_endpoint_and_item() {
    let set = nodes::parse_set_topic("hall/12/on_off").expect("a set topic");
    assert_eq!(
        (set.node, set.endpoint, set.item),
        ("hall", EndpointId::new(12), "on_off")
    );
    for bad in [
        "",
        "hall",
        "hall/1",
        "hall/on_off",
        "hall/1/on_off/more",
        "/1/on_off",
        "hall/1/",
        "hall/01/on_off",
        "hall/+1/on_off",
        "hall/65536/on_off",
        "hall/-1/on_off",
    ] {
        assert!(nodes::parse_set_topic(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_set_is_read_plain_or_as_an_object_and_checked_against_the_item() {
    let lamp = device(7, "Hall", "hall", &[DeviceKind::DimmableLight]);
    let part = &lamp.parts[0];
    let value = |attribute, value| ControlledSet::Value { attribute, value };
    assert_eq!(
        nodes::set_of(part, "on_off", b"true"),
        Ok(value(Attribute::OnOff, Value::Bool(true)))
    );
    assert_eq!(
        nodes::set_of(part, "on_off", br#"{"val": false}"#),
        Ok(value(Attribute::OnOff, Value::Bool(false)))
    );
    assert_eq!(
        nodes::set_of(part, "level", b"128"),
        Ok(value(Attribute::CurrentLevel, Value::U8(128)))
    );
    // Refused with a reason that does not repeat the payload.
    for (item, payload) in [
        ("level", &b"300"[..]),
        ("level", b"-1"),
        ("level", b"null"),
        ("level", b""),
        ("level", b"bright-secret"),
        ("on_off", b"perhaps-secret"),
        ("color_temperature", b"370"),
        ("reachable", b"true"),
        ("no_such_item", b"1"),
    ] {
        let reason = nodes::set_of(part, item, payload).expect_err(item);
        assert!(!reason.contains("secret"), "{reason}");
    }

    let cover = device(8, "Blind", "blind", &[DeviceKind::WindowCovering]);
    let part = &cover.parts[0];
    assert_eq!(
        nodes::set_of(part, "command", b"open"),
        Ok(ControlledSet::Open)
    );
    assert_eq!(
        nodes::set_of(part, "command", b"close"),
        Ok(ControlledSet::Close)
    );
    assert_eq!(
        nodes::set_of(part, "command", b"stop"),
        Ok(ControlledSet::Stop)
    );
    assert!(nodes::set_of(part, "command", b"sideways").is_err());
    assert_eq!(
        nodes::set_of(part, "position", b"10000"),
        Ok(value(Attribute::LiftPosition, Value::U16(10000)))
    );

    // What a device only reports is read like any value; the part then says that it
    // cannot be set.
    let sensor = device(9, "Sensor", "sensor", &[DeviceKind::TemperatureSensor]);
    let part = &sensor.parts[0];
    let set = nodes::set_of(part, "temperature", b"2100").expect("a value of the item");
    assert!(part.command_for(&set, |_| None).is_err());
}

/// The largest number a reader that keeps numbers as doubles still holds exactly.
const EXACT_IN_A_DOUBLE: i64 = 9_007_199_254_740_992;

#[test]
fn a_reading_is_published_where_it_is_measured_and_only_when_it_was_reported() {
    let state = plug(&[
        (1, Reading::Power, Some(1_234_500)),
        // A null the device reported is null.
        (1, Reading::Voltage, None),
        (1, Reading::EnergyImported, Some(0)),
        // The sensor on its own endpoint is no part, and has its topic all the same.
        (2, Reading::EnergyExported, Some(42)),
    ]);
    assert_eq!(
        published(&state),
        [
            item("nodes/plug/reachable", json!(true)),
            item("nodes/plug/1/on_off", json!(true)),
            item("nodes/plug/1/power", json!(1_234_500)),
            item("nodes/plug/1/voltage", Json::Null),
            // The current was never reported: it has no topic, and nothing stands in.
            item("nodes/plug/1/energy_imported", json!(0)),
            item("nodes/plug/2/energy_exported", json!(42)),
        ]
    );

    // A device that reported nothing has no reading topics at all.
    assert_eq!(
        published(&plug(&[])),
        [
            item("nodes/plug/reachable", json!(true)),
            item("nodes/plug/1/on_off", json!(true)),
        ]
    );

    // A reading the state holds for an endpoint that measures nothing of the kind is not
    // published: the device does not serve it.
    assert_eq!(
        published(&plug(&[
            (2, Reading::Power, Some(1)),
            (3, Reading::Power, Some(1))
        ]))
        .len(),
        2
    );

    // A plug that does not measure looks as before.
    let plain = state_of_plain_plug();
    assert_eq!(
        published(&plain),
        [
            item("nodes/hall/reachable", json!(true)),
            item("nodes/hall/1/on_off", json!(false)),
        ]
    );
}

fn state_of_plain_plug() -> ControlledState {
    state(
        &[DeviceKind::OnOffPlugInUnit],
        &[(1, Attribute::OnOff, Value::Bool(false))],
    )
}

#[test]
fn a_reading_of_64_bits_reaches_the_payload_with_every_digit() {
    for (value, digits) in [
        (i64::MAX, "9223372036854775807"),
        (i64::MIN, "-9223372036854775808"),
        // One more than a double holds exactly, and the largest value the clusters allow.
        (EXACT_IN_A_DOUBLE + 1, "9007199254740993"),
        (-EXACT_IN_A_DOUBLE - 1, "-9007199254740993"),
        (1 << 62, "4611686018427387904"),
        (0, "0"),
        (-1, "-1"),
    ] {
        for reading in Reading::ALL {
            let endpoint = if reading == Reading::EnergyExported {
                2
            } else {
                1
            };
            let state = plug(&[(endpoint, reading, Some(value))]);
            let published = published(&state);
            let (topic, json) = published.last().expect("the reading");
            assert_eq!(
                *topic,
                format!("nodes/plug/{endpoint}/{}", nodes::reading_item(reading))
            );
            // An integer, not a float: no fraction, no exponent, nothing rounded.
            assert_eq!(json.as_i64(), Some(value), "{reading:?}");
            assert_eq!(payload::encode_plain(json), digits, "{reading:?}");
            let object = payload::encode_status(json.clone(), 1, 1);
            assert_eq!(object, format!(r#"{{"val":{digits},"ts":1,"lc":1}}"#));
            // What a reader that keeps integers gets back is the number itself.
            let read: Json = serde_json::from_str(&object).expect("JSON");
            assert_eq!(read["val"].as_i64(), Some(value));
        }
    }
}

#[test]
fn a_reading_has_an_item_of_its_own_and_cannot_be_set() {
    let names: Vec<&str> = Reading::ALL.into_iter().map(nodes::reading_item).collect();
    assert_eq!(
        names,
        [
            "power",
            "voltage",
            "current",
            "energy_imported",
            "energy_exported"
        ]
    );
    // No item of any kind has one of these names: a reading never hides a value of a part.
    for kind in DeviceKind::ALL {
        for attribute in attributes::of_kind(kind) {
            assert!(
                !names.contains(&attribute.item),
                "{kind:?}: {}",
                attribute.item
            );
        }
    }
    let plug = measuring_plug(7, "Plug", "plug", true);
    for name in names {
        let refused = nodes::set_of(&plug.parts[0], name, b"5").expect_err("read-only");
        assert_eq!(refused, "the part has no such item");
    }
    // The plug itself is set as ever.
    assert!(nodes::set_of(&plug.parts[0], "on_off", b"true").is_ok());
}

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/discovery")
        .join(format!("{name}.json"))
}

fn check_golden(name: &str, document: &Json) {
    let path = golden(name);
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(document).expect("a JSON document")
    );
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &text).expect("write the golden file");
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    // Compared as documents: the order of the keys in the file says nothing.
    let expected: Json = serde_json::from_str(&expected)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(
        *document,
        expected,
        "{name}: differs from {}",
        path.display()
    );
}

const INSTANCE: discovery::Instance<'static> = discovery::Instance {
    name: "matter",
    json_payloads: true,
    version: "1.0.0",
};

#[test]
fn every_kind_is_announced_as_its_golden_file_says() {
    for kind in DeviceKind::ALL {
        let node = device(7, "Hall", "hall", &[kind]);
        let document = discovery::document(INSTANCE, &node, None)
            .unwrap_or_else(|| panic!("{kind:?} is not announced"));
        check_golden(kind.name(), &document);

        // Every topic of the message is one of the node's own.
        let components = document["components"].as_object().expect("components");
        assert!(!components.is_empty(), "{kind:?}");
        for (key, component) in components {
            // An entity has an id that is unique and stable; a trigger is no entity.
            if component["platform"] == "device_automation" {
                assert_eq!(component.get("unique_id"), None, "{kind:?}: {key}");
            } else {
                assert_eq!(
                    component["unique_id"],
                    format!("matter-rs_matter_node_7_{key}"),
                    "{kind:?}: {key}"
                );
            }
            for (name, value) in component.as_object().expect("a component") {
                if name == "topic" || name.ends_with("_topic") {
                    let topic = value.as_str().expect("a topic");
                    assert!(
                        topic.starts_with("matter/status/nodes/hall/1/")
                            || topic.starts_with("matter/set/nodes/hall/1/"),
                        "{kind:?}: {name} = {topic}"
                    );
                }
            }
        }
    }
}

#[test]
fn the_readings_are_announced_as_sensors_beside_the_plug_they_belong_to() {
    let measuring = measuring_plug(7, "Hall", "hall", true);
    let document = discovery::document(INSTANCE, &measuring, None).expect("announced");
    check_golden("measuring-plug", &document);

    let components = document["components"].as_object().expect("components");
    let keys: Vec<&str> = components.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "e1_switch",
            "e1_power",
            "e1_voltage",
            "e1_current",
            "e1_energy_imported",
            "e2_energy_exported"
        ]
    );
    // The entity of the plug is the one a plug without readings has, id and all.
    let plain = discovery::document(
        INSTANCE,
        &device(7, "Hall", "hall", &[DeviceKind::OnOffPlugInUnit]),
        None,
    )
    .expect("announced");
    assert_eq!(components["e1_switch"], plain["components"]["e1_switch"]);
    assert_eq!(
        plain["components"].as_object().expect("components").len(),
        1
    );
    assert_eq!(document["device"], plain["device"]);

    for (key, class, state_class, unit, factor) in [
        ("e1_power", "power", "measurement", "W", "v / 1000"),
        ("e1_voltage", "voltage", "measurement", "V", "v / 1000"),
        ("e1_current", "current", "measurement", "A", "v / 1000"),
        (
            "e1_energy_imported",
            "energy",
            "total_increasing",
            "kWh",
            "v / 1000000",
        ),
        (
            "e2_energy_exported",
            "energy",
            "total_increasing",
            "kWh",
            "v / 1000000",
        ),
    ] {
        let sensor = &components[key];
        assert_eq!(sensor["platform"], "sensor", "{key}");
        assert_eq!(sensor["device_class"], class, "{key}");
        assert_eq!(sensor["state_class"], state_class, "{key}");
        assert_eq!(sensor["unit_of_measurement"], unit, "{key}");
        assert_eq!(
            sensor["unique_id"],
            format!("matter-rs_matter_node_7_{key}")
        );
        let (endpoint, item) = key[1..].split_once('_').expect("endpoint and item");
        assert_eq!(
            sensor["state_topic"],
            format!("matter/status/nodes/hall/{endpoint}/{item}")
        );
        // The topic keeps the unit of the cluster; the template converts, and a null
        // gives no value.
        assert_eq!(
            sensor["value_template"],
            format!(
                "{{% set v = (value_json.val if value_json is defined else none) %}}{{{{ ({factor}) if v is number else None }}}}"
            )
        );
        // A reading is nothing to set.
        assert_eq!(sensor.get("command_topic"), None, "{key}");
    }

    // With plain payloads the value is the payload itself.
    let plain_payloads = discovery::Instance {
        json_payloads: false,
        ..INSTANCE
    };
    let document = discovery::document(plain_payloads, &measuring, None).expect("announced");
    assert_eq!(
        document["components"]["e1_power"]["value_template"],
        "{% set v = (value_json if value_json is defined else none) %}{{ (v / 1000) if v is number else None }}"
    );

    // A device that only measures is announced with its sensors alone.
    let mut sensor_only = measuring_plug(7, "Hall", "hall", true);
    sensor_only.parts.clear();
    let document = discovery::document(INSTANCE, &sensor_only, None).expect("announced");
    assert!(document["components"].get("e1_switch").is_none());
    assert_eq!(
        document["components"]
            .as_object()
            .expect("components")
            .len(),
        5
    );
}

#[test]
fn plain_payloads_and_several_parts_are_announced_too() {
    let plain = discovery::Instance {
        json_payloads: false,
        ..INSTANCE
    };
    let node = device(
        7,
        "Hall",
        "hall",
        &[
            DeviceKind::ColorTemperatureLight,
            DeviceKind::Thermostat,
            DeviceKind::GenericSwitch,
        ],
    );
    let document = discovery::document(plain, &node, None).expect("announced");
    check_golden("plain-three-parts", &document);
}

#[test]
fn the_discovery_topic_follows_the_node_not_its_name() {
    let node = NodeId::new(7);
    assert_eq!(
        discovery::device_id("matter", node),
        "matter-rs_matter_node_7"
    );
    assert_eq!(
        discovery::config_topic("homeassistant", "matter", node),
        "homeassistant/device/matter-rs_matter_node_7/config"
    );
    // A name with characters an id cannot have.
    assert_eq!(
        discovery::device_id("my bridge.1", node),
        "matter-rs_my_bridge_1_node_7"
    );

    let own = |topic| discovery::own_device("homeassistant", "matter", topic);
    assert_eq!(
        own("homeassistant/device/matter-rs_matter_node_7/config"),
        Some("matter-rs_matter_node_7")
    );
    for foreign in [
        "homeassistant/device/matter-rs_matter_node_/config",
        "homeassistant/device/matter-rs_matter_node_7x/config",
        "homeassistant/device/matter-rs_other_node_7/config",
        "homeassistant/device/matter-rs_matter_node_7/state",
        "homeassistant/light/matter-rs_matter_node_7/config",
        "other/device/matter-rs_matter_node_7/config",
        "homeassistantx/device/matter-rs_matter_node_7/config",
        // Without the adapter's name in front it is somebody else's.
        "homeassistant/device/matter_node_7/config",
    ] {
        assert_eq!(own(foreign), None, "{foreign}");
    }
}

#[test]
fn an_instance_and_one_whose_name_continues_it_keep_to_their_own_messages() {
    let node = NodeId::new(7);
    // The ids of `a_node` begin with everything the ids of `a` begin with.
    for (instance, other) in [("a", "a_node"), ("a_node", "a")] {
        let own = discovery::config_topic("homeassistant", instance, node);
        assert_eq!(
            discovery::own_device("homeassistant", instance, &own),
            Some(discovery::device_id(instance, node).as_str())
        );
        let foreign = discovery::config_topic("homeassistant", other, node);
        assert_eq!(
            discovery::own_device("homeassistant", instance, &foreign),
            None,
            "{instance} takes {foreign} for its own"
        );
    }
}

/// The hall with this firmware.
fn with_firmware(update: FirmwareUpdate) -> ControlledState {
    let mut state = state(&[DeviceKind::OnOffLight], &[]);
    state.update = Some(update.into());
    state
}

/// What the `update` item of a node with this firmware shows.
fn shown(update: FirmwareUpdate) -> Json {
    let published = published(&with_firmware(update));
    let (topic, json) = published.last().expect("the firmware");
    assert_eq!(topic, "nodes/hall/update");
    json.clone()
}

#[test]
fn the_firmware_of_a_node_is_one_item_that_tells_the_states_apart() {
    // A device that takes no updates has no such item.
    let none = state(&[DeviceKind::OnOffLight], &[]);
    assert_eq!(
        published(&none),
        [item("nodes/hall/reachable", json!(true))]
    );

    // Nothing is known: null, never an empty text or a zero.
    assert_eq!(
        shown(FirmwareUpdate::default()),
        json!({
            "installed": null, "availability": "unknown", "found": null, "newer": null,
            "error": null, "failure": null, "in_progress": null, "last": null,
        })
    );
    // "No information" is said as such.
    let mut update = firmware(1);
    update.availability = UpdateAvailability::NoInformation;
    assert_eq!(shown(update.clone())["availability"], "no-information");
    update.availability = UpdateAvailability::UpToDate;
    assert_eq!(shown(update.clone())["availability"], "up-to-date");
    update.availability = UpdateAvailability::NewerWithoutFile {
        version: 3,
        reason: "the ledger names no file for it".into(),
    };
    let newer = shown(update.clone());
    assert_eq!(newer["availability"], "newer-without-file");
    assert_eq!(
        newer["newer"],
        json!({ "version": 3, "reason": "the ledger names no file for it" })
    );
    assert_eq!(newer["found"], Json::Null);

    update.availability = UpdateAvailability::Available(found(2));
    update.error = Some("ledger mainnet: does not answer".into());
    update.running = Some(running(2, "transferring", Some(41)));
    update.last = Some(ended(2, "refused-by-device"));
    assert_eq!(
        shown(update),
        json!({
            "installed": { "version": 1, "version_string": "1.0" },
            "availability": "available",
            "found": {
                "version": 2, "version_string": "2.0", "source": "ledger", "size": 4096,
                "release_notes": "https://example.org/notes",
            },
            "newer": null,
            "error": "ledger mainnet: does not answer",
            "failure": null,
            "in_progress": {
                "version": 2, "source": "ledger", "step": "transferring", "percent": 41,
                "started": 1_800_000_000_000_u64,
            },
            "last": {
                "version": 2, "source": "folder", "from_version": 1,
                "started": 1_800_000_000_000_u64, "ended": 1_800_000_060_000_u64,
                "end": "refused-by-device", "message": "it ended as refused-by-device",
            },
        })
    );
}

#[test]
fn an_installation_names_exactly_one_version() {
    assert_eq!(nodes::update_topic("hall/update"), Some("hall"));
    for other in [
        "hall/1/update",
        "/update",
        "update",
        "hall/updates",
        "hall/update/",
        "",
    ] {
        assert_eq!(nodes::update_topic(other), None, "{other}");
    }

    for (payload, version) in [
        ("2", 2),
        ("\"2\"", 2),
        (r#"{"val": 2}"#, 2),
        (r#"{"val": "2", "ts": 5}"#, 2),
        ("4294967295", u32::MAX),
        ("0", 0),
    ] {
        assert_eq!(
            nodes::version_of(payload.as_bytes()),
            Ok(version),
            "{payload}"
        );
    }
    for payload in [
        "",
        "2.0",
        "2.5",
        "-2",
        "+2",
        "2e0",
        "0x2",
        "4294967296",
        "18446744073709551616",
        "null",
        "true",
        "latest",
        "newest",
        "INSTALL",
        "2 ; 3",
        "[2]",
        "\"\"",
        r#"{"version": 2}"#,
        r#"{"val": null}"#,
        r#"{"val": {"val": 2}}"#,
        "https://example.org/3.ota",
        "../3.ota",
    ] {
        let reason = nodes::version_of(payload.as_bytes()).expect_err(payload);
        assert!(!reason.contains("example"), "{reason}");
    }
    assert!(nodes::version_of(b"\xff\xfe2").is_err());
}

#[test]
fn the_firmware_is_announced_with_the_version_its_button_installs() {
    let mut node = device(7, "Hall", "hall", &[DeviceKind::OnOffLight]);
    let mut update = firmware(1);
    update.availability = UpdateAvailability::Available(found(2));
    let entity = |node: &_, update: &_| {
        let document = discovery::document(INSTANCE, node, Some(update)).expect("announced");
        document["components"]["update"].clone()
    };
    let document = discovery::document(INSTANCE, &node, Some(&update)).expect("announced");
    check_golden("firmware", &document);
    let two = entity(&node, &update);
    assert_eq!(two["platform"], "update");
    assert_eq!(two["unique_id"], "matter-rs_matter_node_7_update");
    assert_eq!(two["command_topic"], "matter/set/nodes/hall/update");
    assert_eq!(two["payload_install"], "2");
    assert_eq!(two["release_url"], "https://example.org/notes");
    // Beside the settings of the device, not among its controls.
    assert_eq!(two["entity_category"], "config");

    // The next version is another button: a press of the old one names the old version.
    update.availability = UpdateAvailability::Available(found(3));
    assert_eq!(entity(&node, &update)["payload_install"], "3");

    // Nothing to install, nothing to press; the entity stays the same one.
    for nothing in [
        UpdateAvailability::Unknown,
        UpdateAvailability::NoInformation,
        UpdateAvailability::UpToDate,
        UpdateAvailability::NewerWithoutFile {
            version: 9,
            reason: "no file".into(),
        },
    ] {
        update.availability = nothing;
        let entity = entity(&node, &update);
        assert_eq!(entity.get("command_topic"), None);
        assert_eq!(entity.get("payload_install"), None);
        assert_eq!(entity.get("release_url"), None);
        assert_eq!(entity["unique_id"], two["unique_id"]);
        assert_eq!(entity["entity_category"], two["entity_category"]);
    }

    // A read-only node shows its update and has no button either.
    node.set_allowed = false;
    update.availability = UpdateAvailability::Available(found(3));
    let shown = entity(&node, &update);
    assert_eq!(shown.get("command_topic"), None);
    assert_eq!(shown["release_url"], "https://example.org/notes");

    // How far an update is does not rewrite the message.
    let before = discovery::document(INSTANCE, &node, Some(&update));
    update.running = Some(running(3, "transferring", Some(50)));
    assert_eq!(discovery::document(INSTANCE, &node, Some(&update)), before);

    // A device without a part is announced for its firmware alone.
    let bare = device(7, "Hall", "hall", &[]);
    assert_eq!(discovery::document(INSTANCE, &bare, None), None);
    let document = discovery::document(INSTANCE, &bare, Some(&update)).expect("announced");
    assert_eq!(
        document["components"]
            .as_object()
            .expect("components")
            .len(),
        1
    );
}
