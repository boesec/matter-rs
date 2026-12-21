//! The `Zigbee2MQTT` import of covers: the `cover` exposes of the fixture
//! `fixtures/z2m/covers.json` become `window-covering` devices that can do what the cover
//! exposes, the direction of their positions follows the `invert_cover` option of the fixture
//! `fixtures/z2m/bridge-info-covers.json`, the rendered file reads back as what was mapped,
//! and an imported cover works on the adapter.
//!
//! The fixtures are written for these tests in the formats `Zigbee2MQTT` documents, with
//! invented names, models and addresses: a shutter with a position, a garage door with a
//! state only, a venetian blind with a tilt, a shutter whose `invert_cover` is set, an awning
//! whose exposes leave things out, a module with two covers, and two covers that cannot be
//! told to move.

#![cfg(feature = "z2m-import")]

mod support;

use std::collections::BTreeSet;

use matter_rs_adapter_mqtt::mapping::resolve;
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportedDevice, Mapped, map_device,
    parse_bridge_info, parse_device_list, plan_import, read_device_options,
};
use matter_rs_adapter_mqtt::{ItemMapping, Mapping};
use matter_rs_bridge::{DeviceKind, PartFeature};
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};
use serde_json::{Value as Json, json};

use support::{BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, fields, start_broker};

const FIXTURE: &str = include_str!("fixtures/z2m/covers.json");
const INFO: &str = include_str!("fixtures/z2m/bridge-info-covers.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
};

/// The device list alone: what the import knows without the bridge information.
fn fixture() -> Vec<Device> {
    parse_device_list(FIXTURE.as_bytes()).expect("the fixture is a device list")
}

/// The device list with the options of the bridge information.
fn fixture_with_options() -> Vec<Device> {
    let mut devices = fixture();
    read_device_options(&mut devices, INFO.as_bytes());
    devices
}

fn mapped(devices: &[Device], name: &str) -> Mapped {
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"));
    map_device(device, &OPTIONS)
}

fn imported_from(devices: &[Device], name: &str) -> ImportedDevice {
    match mapped(devices, name) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

fn imported(name: &str) -> ImportedDevice {
    imported_from(&fixture(), name)
}

fn reason(name: &str) -> String {
    match mapped(&fixture(), name) {
        Mapped::NotImported(not_imported) => not_imported.reason,
        other => panic!("{name} is not refused: {other:?}"),
    }
}

/// The features of the parts as the adapter resolves the imported mapping.
fn features(device: &ImportedDevice) -> Vec<Vec<PartFeature>> {
    resolve(&device.definition())
        .expect("the mapping resolves")
        .spec
        .parts
        .iter()
        .map(|part| part.features.clone())
        .collect()
}

/// The `command` item `Zigbee2MQTT`'s `state` becomes.
fn command(friendly_name: &str, property: &str, stop: bool) -> ItemMapping {
    let mut words = vec![("OPEN", "open"), ("CLOSE", "close")];
    if stop {
        words.push(("STOP", "stop"));
    }
    ItemMapping {
        set: Some(format!("zigbee2mqtt/{friendly_name}/set")),
        path: Some(format!("/{property}")),
        map: Some(
            words
                .into_iter()
                .map(|(theirs, ours)| (theirs.to_owned(), json!(ours)))
                .collect(),
        ),
        ..ItemMapping::default()
    }
}

/// A `position` or `tilt` item over 0 to 100.
fn percent(friendly_name: &str, property: &str, invert: bool) -> ItemMapping {
    ItemMapping {
        status: Some(format!("zigbee2mqtt/{friendly_name}")),
        set: Some(format!("zigbee2mqtt/{friendly_name}/set")),
        path: Some(format!("/{property}")),
        scale: Some([0.0, 100.0]),
        invert,
        ..ItemMapping::default()
    }
}

/// What a `set` of the imported device carries for a value of an item.
fn outbound(device: &ImportedDevice, item: &str, value: &Value) -> Option<Json> {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved.item(0, item).expect("the item is mapped");
    item.transform().outbound(item.attribute.value_type, value)
}

/// What an item of the imported device reads from a state message.
fn inbound(device: &ImportedDevice, item: &str, state: &Json) -> Value {
    let resolved = resolve(&device.definition()).expect("the mapping resolves");
    let item = resolved.item(0, item).expect("the item is mapped");
    item.transform()
        .inbound(item.attribute.value_type, Some(state.clone()))
        .expect("the state is read")
}

// --- What a cover becomes -------------------------------------------------------------------

#[test]
fn a_cover_with_a_position_is_a_position_aware_covering() {
    let shutter = imported("Living room shutter");
    assert_eq!(shutter.id, "z2m-0x0000000000000b01");
    assert_eq!(shutter.kinds(), ["window-covering"]);
    assert_eq!(shutter.parts[0].from, "cover (state, position)");
    assert_eq!(shutter.summary(), "window-covering");
    assert_eq!(shutter.not_mapped, ["linkquality"]);
    assert_eq!(shutter.mapping.source, "zigbee2mqtt/0x0000000000000b01");
    assert_eq!(
        shutter.mapping.items,
        [
            (
                String::from("command"),
                command("Living room shutter", "state", true)
            ),
            (
                String::from("position"),
                percent("Living room shutter", "position", true)
            ),
        ]
        .into()
    );
    assert_eq!(features(&shutter), [vec![PartFeature::LiftPosition]]);

    // Zigbee2MQTT counts 100 as open; Matter counts 0 as open, in hundredths of a percent.
    for (theirs, ours) in [(100, 0), (0, 10000), (50, 5000), (99, 100), (1, 9900)] {
        let state = json!({ "state": "OPEN", "position": theirs, "linkquality": 80 });
        assert_eq!(inbound(&shutter, "position", &state), Value::U16(ours));
        assert_eq!(
            outbound(&shutter, "position", &Value::U16(ours)),
            Some(json!({ "position": theirs }))
        );
    }
    // Open, close and stop go out as the words of the cover's state.
    for (value, word) in [(0, "OPEN"), (1, "CLOSE"), (2, "STOP")] {
        assert_eq!(
            outbound(&shutter, "command", &Value::U8(value)),
            Some(json!({ "state": word }))
        );
    }
}

#[test]
fn a_cover_without_a_position_only_opens_closes_and_stops() {
    let door = imported("Garage door");
    assert_eq!(door.kinds(), ["window-covering"]);
    assert_eq!(door.parts[0].from, "cover (state)");
    assert_eq!(
        door.mapping.items,
        [(
            String::from("command"),
            command("Garage door", "state", true)
        )]
        .into()
    );
    assert_eq!(features(&door), [vec![]]);
    // Nothing has a direction, so nothing is said about one.
    assert!(door.notes.is_empty(), "{:?}", door.notes);
}

#[test]
fn a_cover_with_a_tilt_has_lift_and_tilt() {
    let blind = imported("Kitchen blind");
    assert_eq!(blind.parts[0].from, "cover (state, position, tilt)");
    assert_eq!(
        blind.mapping.items,
        [
            (
                String::from("command"),
                command("Kitchen blind", "state", true)
            ),
            (
                String::from("position"),
                percent("Kitchen blind", "position", true)
            ),
            (String::from("tilt"), percent("Kitchen blind", "tilt", true)),
        ]
        .into()
    );
    assert_eq!(
        features(&blind),
        [vec![PartFeature::LiftPosition, PartFeature::TiltPosition]]
    );
    let state = json!({ "position": 100, "tilt": 25 });
    assert_eq!(inbound(&blind, "tilt", &state), Value::U16(7500));
    assert_eq!(
        outbound(&blind, "tilt", &Value::U16(0)),
        Some(json!({ "tilt": 100 }))
    );
}

// --- The direction: `invert_cover` -----------------------------------------------------------

#[test]
fn invert_cover_reverses_the_direction_of_the_mapping() {
    let devices = fixture_with_options();
    assert_eq!(
        devices
            .iter()
            .map(|device| device.invert_cover)
            .collect::<Vec<_>>(),
        [
            // The coordinator, then the covers in the order of the fixture.
            None,
            Some(false),
            Some(false),
            Some(false),
            Some(true),
            None,
            Some(true),
            None,
            None,
        ]
    );

    // Set: 0 is open in Zigbee2MQTT as in Matter, and the mapping keeps the direction.
    let attic = imported_from(&devices, "Attic blind");
    assert_eq!(
        attic.mapping.items["position"],
        percent("Attic blind", "position", false)
    );
    for (theirs, ours) in [(0, 0), (100, 10000), (25, 2500)] {
        assert_eq!(
            inbound(&attic, "position", &json!({ "position": theirs })),
            Value::U16(ours)
        );
        assert_eq!(
            outbound(&attic, "position", &Value::U16(ours)),
            Some(json!({ "position": theirs }))
        );
    }
    // The words of the state are not reversed: open is open.
    assert_eq!(
        outbound(&attic, "command", &Value::U8(0)),
        Some(json!({ "state": "OPEN" }))
    );
    assert_eq!(attic.notes.len(), 1);
    assert!(
        attic.notes[0].starts_with("The cover's `invert_cover` option is set in Zigbee2MQTT"),
        "{}",
        attic.notes[0]
    );

    // Known not to be set: reversed, and the comment says what was read.
    let shutter = imported_from(&devices, "Living room shutter");
    assert_eq!(
        shutter.mapping.items["position"],
        percent("Living room shutter", "position", true)
    );
    assert!(
        shutter.notes[0].starts_with("The cover's `invert_cover` option is not set"),
        "{}",
        shutter.notes[0]
    );
    let kitchen = imported_from(&devices, "Kitchen blind");
    assert!(kitchen.mapping.items["position"].invert && kitchen.mapping.items["tilt"].invert);

    // The option is for the device: both covers of a module follow it.
    let twin = imported_from(&devices, "Twin shutter");
    for part in &twin.mapping.parts {
        assert!(!part.items["position"].invert);
    }
    assert_eq!(twin.notes.len(), 1, "{:?}", twin.notes);
}

#[test]
fn without_the_option_the_default_is_assumed_and_named() {
    // The device list alone does not carry the option.
    assert!(fixture().iter().all(|device| device.invert_cover.is_none()));
    for name in ["Living room shutter", "Attic blind", "Kitchen blind"] {
        let cover = imported(name);
        assert!(cover.mapping.items["position"].invert, "{name}");
        assert_eq!(
            cover.notes,
            [
                "The import could not read the cover's `invert_cover` option and assumes the \
              default of Zigbee2MQTT: 100 is open, and `invert = true` turns that into \
              Matter's 0. If the option is set for the device, remove `invert = true` from \
              `position` and `tilt`."
            ],
            "{name}"
        );
    }
    // Information that says nothing about the devices leaves the option unknown.
    let mut devices = fixture();
    read_device_options(&mut devices, b"{\"config\":{\"availability\":true}}");
    assert!(devices.iter().all(|device| device.invert_cover.is_none()));
    // The same payload still says whether the availability feature is on.
    assert_eq!(
        parse_bridge_info(INFO.as_bytes()),
        AvailabilitySetting::Enabled
    );
}

// --- What the exposes leave out ---------------------------------------------------------------

#[test]
fn nothing_is_guessed_when_a_cover_leaves_something_out() {
    // No STOP value, a position without a range, a tilt that cannot be set.
    let awning = imported("Patio awning");
    assert_eq!(awning.parts[0].from, "cover (state)");
    assert_eq!(
        awning.mapping.items,
        [(
            String::from("command"),
            command("Patio awning", "state", false)
        )]
        .into()
    );
    assert_eq!(features(&awning), [vec![]]);
    assert_eq!(
        awning.notes,
        [
            "Its `state` lists no `STOP` value: a stop from a controller is not sent on.",
            "Its position is not mapped: the exposes give no value range for it.",
            "Its tilt is not mapped: it cannot be set.",
        ]
    );
    // A stop has no word at this source, and is not sent in ours.
    assert_eq!(outbound(&awning, "command", &Value::U8(2)), None);
    assert_eq!(
        outbound(&awning, "command", &Value::U8(1)),
        Some(json!({ "state": "CLOSE" }))
    );
    // Whether the cover moves is exposed next to it, and is not mapped by the import.
    assert_eq!(awning.not_mapped, ["moving", "linkquality"]);

    assert_eq!(
        reason("Odd curtain"),
        "none of its exposes maps to a supported device kind (`cover`, `linkquality`); `cover`: \
         it has no `state` feature, which open, close and stop are sent through"
    );
    assert_eq!(
        reason("Read-only screen"),
        "none of its exposes maps to a supported device kind (`cover`, `linkquality`); `cover`: \
         its `state` cannot be set, which open, close and stop are sent through"
    );
}

#[test]
fn a_state_without_open_and_close_is_no_command() {
    let mut list: Vec<Json> = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    for (values, property, refused) in [
        (json!(["OPEN", "STOP"]), json!("state"), true),
        (json!([]), json!("state"), true),
        (json!("OPEN"), json!("state"), true),
        (json!(["open", "Close", "PAUSE"]), json!("state"), false),
        (json!(["OPEN", "CLOSE", "STOP"]), json!(""), true),
        (json!(["OPEN", "CLOSE", "STOP"]), json!(7), true),
    ] {
        let state = &mut list[2]["definition"]["exposes"][0]["features"][0];
        state["values"] = values.clone();
        state["property"] = property;
        let devices =
            parse_device_list(Json::Array(list.clone()).to_string().as_bytes()).expect("a list");
        match map_device(&devices[2], &OPTIONS) {
            Mapped::NotImported(_) => assert!(refused, "{values}"),
            Mapped::Imported(door) => {
                assert!(!refused, "{values}");
                // The words are published in the spelling of the exposes.
                assert_eq!(
                    outbound(&door, "command", &Value::U8(1)),
                    Some(json!({ "state": "Close" }))
                );
                assert_eq!(outbound(&door, "command", &Value::U8(2)), None);
            }
            Mapped::Coordinator => panic!("a cover"),
        }
    }
}

#[test]
fn a_device_with_two_covers_is_composed_with_labels() {
    let twin = imported("Twin shutter");
    assert_eq!(twin.kinds(), ["window-covering", "window-covering"]);
    let labels: Vec<Option<&str>> = twin
        .parts
        .iter()
        .map(|part| part.label.as_deref())
        .collect();
    assert_eq!(labels, [Some("left"), Some("right")]);
    assert!(twin.mapping.items.is_empty());
    for (part, side) in twin.mapping.parts.iter().zip(["left", "right"]) {
        assert_eq!(
            part.items,
            [
                (
                    String::from("command"),
                    command("Twin shutter", &format!("state_{side}"), true)
                ),
                (
                    String::from("position"),
                    percent("Twin shutter", &format!("position_{side}"), true)
                ),
            ]
            .into()
        );
    }
    assert_eq!(
        features(&twin),
        [
            vec![PartFeature::LiftPosition],
            vec![PartFeature::LiftPosition]
        ]
    );
}

// --- The file ---------------------------------------------------------------------------------

fn tables(text: &str) -> toml::Table {
    let file: toml::Table = text.parse().expect("the rendered file is TOML");
    file["devices"].as_table().expect("a table").clone()
}

#[test]
fn the_written_file_reads_back_as_what_was_mapped() {
    let devices = fixture_with_options();
    let plan = plan_import(&devices, None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert_eq!(plan.report.listed, 8);
    assert_eq!(plan.report.added.len(), 6);
    assert_eq!(plan.report.not_imported.len(), 2);
    let text = &plan.append;
    let tables = tables(text);
    assert_eq!(tables.len(), 6);
    for device in &devices {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            continue;
        };
        let table = tables[&device.id].as_table().expect("a table");
        let mapping: Mapping = table["mapping"].clone().try_into().expect("a mapping");
        assert_eq!(mapping, device.mapping, "{}", device.id);
        // The file is a configuration the adapter takes.
        resolve(&device.definition()).expect("the mapping resolves");
    }

    for expected in [
        "# Living room shutter (0x0000000000000b01): Shadeco SC-R1, Roller shutter motor\n\
         # Mapped: cover (state, position) -> window-covering.\n\
         # Not mapped: linkquality.\n\
         # The cover's `invert_cover` option is not set in Zigbee2MQTT: 100 is open, and \
         `invert = true`\n\
         # turns that into Matter's 0. If the option is set later, remove `invert = true` from \
         `position`\n\
         # and `tilt`.\n\
         [devices.z2m-0x0000000000000b01]\n\
         kind = \"window-covering\"\n\
         adapter = \"home\"\n\
         name = \"Living room shutter\"\n",
        "[devices.z2m-0x0000000000000b01.mapping.items.command]\n\
         set = \"zigbee2mqtt/Living room shutter/set\"\n\
         path = \"/state\"\n\
         map = { \"CLOSE\" = \"close\", \"OPEN\" = \"open\", \"STOP\" = \"stop\" }\n",
        "[devices.z2m-0x0000000000000b01.mapping.items.position]\n\
         status = \"zigbee2mqtt/Living room shutter\"\n\
         set = \"zigbee2mqtt/Living room shutter/set\"\n\
         path = \"/position\"\n\
         scale = [0, 100]\n\
         invert = true\n",
        // `invert_cover` is set: the same table without the reversal.
        "[devices.z2m-0x0000000000000b04.mapping.items.position]\n\
         status = \"zigbee2mqtt/Attic blind\"\n\
         set = \"zigbee2mqtt/Attic blind/set\"\n\
         path = \"/position\"\n\
         scale = [0, 100]\n\
         \n",
        "# Mapped: cover (state) -> window-covering.\n",
        "# Mapped: cover (state, position, tilt) -> window-covering.\n",
        "    { kind = \"window-covering\", label = \"left\" },\n",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    let report = plan.report.to_string();
    for expected in [
        "  z2m-0x0000000000000b03 \"Kitchen blind\": window-covering",
        "  z2m-0x0000000000000b06 \"Twin shutter\": window-covering + window-covering",
        "  \"Odd curtain\" (0x0000000000000b07): none of its exposes maps",
    ] {
        assert!(
            report.contains(expected),
            "missing {expected:?} in\n{report}"
        );
    }

    // A second import of the same list adds nothing and changes nothing.
    let again = plan_import(&devices, Some(text), &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert_eq!(again.append, "");
    assert_eq!(again.report.unchanged.len(), 6);
    assert!(again.report.differing.is_empty());
}

#[test]
fn the_import_writes_no_travel_timeout() {
    // The default applies; the timeout is the user's to set in the file.
    let devices = fixture_with_options();
    let plan = plan_import(&devices, None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    assert!(!plan.append.contains("travel_timeout"));
    for device in &devices {
        let Mapped::Imported(device) = map_device(device, &OPTIONS) else {
            continue;
        };
        assert_eq!(device.mapping.travel_timeout, None, "{}", device.id);
        assert!(
            device
                .mapping
                .parts
                .iter()
                .all(|part| part.travel_timeout.is_none()),
            "{}",
            device.id
        );
    }
}

#[test]
fn an_option_that_changed_since_the_import_is_only_reported() {
    // Written while the option was not known, read again once it is: the file stays.
    let first = plan_import(&fixture(), None, &BTreeSet::new(), &OPTIONS).expect("a plan");
    let again = plan_import(
        &fixture_with_options(),
        Some(&first.append),
        &BTreeSet::new(),
        &OPTIONS,
    )
    .expect("a plan");
    assert_eq!(again.append, "");
    assert!(again.report.added.is_empty());
}

#[test]
fn the_fixtures_are_anonymous_by_construction() {
    let list: Vec<Json> = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    for device in &list {
        let address = device["ieee_address"].as_str().expect("an address");
        assert!(address.starts_with("0x0000000000000b"), "{address}");
    }
    for text in [FIXTURE, INFO] {
        for forbidden in ["network_key", "pan_id", "latitude", "@", "password"] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
    }
}

// --- On the adapter ---------------------------------------------------------------------------

const WINDOW_COVERING: ClusterId = ClusterId::new(0x0102);
const TARGET_LIFT: AttributeId = AttributeId::new(0x000B);
const CURRENT_LIFT: AttributeId = AttributeId::new(0x000E);
const CURRENT_TILT: AttributeId = AttributeId::new(0x000F);
const UP_OR_OPEN: CommandId = CommandId::new(0x00);
const STOP_MOTION: CommandId = CommandId::new(0x02);
const GO_TO_LIFT_PERCENTAGE: CommandId = CommandId::new(0x05);
const GO_TO_TILT_PERCENTAGE: CommandId = CommandId::new(0x08);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_cover_works_on_the_adapter() {
    let blind = imported("Kitchen blind");
    assert_eq!(blind.parts[0].kind, DeviceKind::WindowCovering);
    let port = start_broker();
    let source = TestClient::connect(port, "zigbee2mqtt").await;
    source
        .publish("zigbee2mqtt/bridge/state", "{\"state\":\"online\"}", true)
        .await;
    source
        .publish("zigbee2mqtt/Kitchen blind/availability", "online", true)
        .await;
    let harness = Harness::start(config(port, ""), vec![blind.definition()]).await;
    let endpoint = EndpointId::new(2);
    harness
        .wait_value(2, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    let description = harness
        .fake
        .endpoints()
        .into_iter()
        .find(|description| description.id == endpoint)
        .expect("the blind has an endpoint");
    assert_eq!(description.device_types[0].id.raw(), 0x0202);
    assert_eq!(
        description.cluster(WINDOW_COVERING).map(|c| c.feature_map),
        Some(0x17)
    );

    // One state message of the device carries everything.
    source
        .publish(
            "zigbee2mqtt/Kitchen blind",
            r#"{"state":"OPEN","position":80,"tilt":100,"linkquality":91}"#,
            false,
        )
        .await;
    harness
        .wait_value(2, WINDOW_COVERING, CURRENT_LIFT, &Value::U16(2000))
        .await;
    harness
        .wait_value(2, WINDOW_COVERING, CURRENT_TILT, &Value::U16(0))
        .await;

    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("zigbee2mqtt/Kitchen blind/set").await;
    let invoke = |command: CommandId, payload: Value| {
        let fake = harness.fake.clone();
        async move {
            fake.invoke(endpoint, WINDOW_COVERING, command, payload)
                .await
                .expect("the command is answered")
                .status
        }
    };
    assert_eq!(
        invoke(GO_TO_LIFT_PERCENTAGE, fields(&[(0, Value::U16(6500))])).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("zigbee2mqtt/Kitchen blind/set").await.json(),
        json!({ "position": 35 })
    );
    assert_eq!(
        harness.fake.read(endpoint, WINDOW_COVERING, TARGET_LIFT),
        Some(Value::U16(6500))
    );
    assert_eq!(
        invoke(GO_TO_TILT_PERCENTAGE, fields(&[(0, Value::U16(10000))])).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("zigbee2mqtt/Kitchen blind/set").await.json(),
        json!({ "tilt": 0 })
    );
    for (command, word) in [(UP_OR_OPEN, "OPEN"), (STOP_MOTION, "STOP")] {
        assert_eq!(invoke(command, Value::Null).await, Status::Success);
        assert_eq!(
            watcher.expect("zigbee2mqtt/Kitchen blind/set").await.json(),
            json!({ "state": word })
        );
    }

    // The cover reports where it came to rest.
    source
        .publish(
            "zigbee2mqtt/Kitchen blind",
            r#"{"state":"OPEN","position":35,"tilt":0}"#,
            false,
        )
        .await;
    harness
        .wait_value(2, WINDOW_COVERING, CURRENT_LIFT, &Value::U16(6500))
        .await;
    harness
        .wait_value(2, WINDOW_COVERING, CURRENT_TILT, &Value::U16(10000))
        .await;
    harness
        .wait_value(2, WINDOW_COVERING, TARGET_LIFT, &Value::U16(6500))
        .await;
    harness.shutdown().await;
}
