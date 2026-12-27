//! The `Zigbee2MQTT` import of the heating relay of a room thermostat: a device that becomes a
//! thermostat and exposes one plain `switch` gets no plug-in unit for it, and the comment and
//! the report name it and say how to add it by hand. Every other `switch` is mapped as before.
//!
//! The fixture `fixtures/z2m/relays.json` is written for these tests in the format
//! `Zigbee2MQTT` documents, with invented names, models and addresses. The room thermostat
//! lists its `switch` before its `climate`: the order of the exposes is not fixed.

#![cfg(feature = "z2m-import")]

use std::collections::BTreeSet;

use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, ImportOptions, ImportPlan, ImportedDevice, Mapped, map_device,
    parse_device_list, plan_import,
};

const FIXTURE: &str = include_str!("fixtures/z2m/relays.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Enabled,
    layout: matter_rs_bridge::Layout::Composed,
};

const ID: &str = "z2m-0x0000000000000d01";
const LINE: &str = "items.on-off = { status = \"zigbee2mqtt/Room thermostat\", \
                    set = \"zigbee2mqtt/Room thermostat/set\", path = \"/state\", \
                    map = { \"OFF\" = false, \"ON\" = true } }";

fn fixture() -> Vec<Device> {
    parse_device_list(FIXTURE.as_bytes()).expect("the fixture is a device list")
}

fn imported(name: &str) -> ImportedDevice {
    let devices = fixture();
    let device = devices
        .iter()
        .find(|device| device.friendly_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no device {name:?} in the fixture"));
    match map_device(device, &OPTIONS) {
        Mapped::Imported(device) => *device,
        other => panic!("{name} is not imported: {other:?}"),
    }
}

fn plan(existing: Option<&str>) -> ImportPlan {
    plan_import(&fixture(), existing, &BTreeSet::new(), &OPTIONS).expect("the import is planned")
}

/// The text the import writes for the room thermostat, comment and tables.
fn room_table(file: &str) -> &str {
    let start = file.find("# Room thermostat").expect("the comment");
    let end = file[start..].find("# Towel rail").expect("the next table");
    &file[start..start + end]
}

#[test]
fn the_relay_of_a_thermostat_is_not_a_plug() {
    let device = imported("Room thermostat");
    assert_eq!(device.kinds(), ["thermostat", "humidity-sensor"]);
    assert_eq!(device.not_mapped, ["switch"]);
    assert!(device.relay.is_some());
    // The state of the relay is not asked for either.
    let query = device.mapping.query.expect("a thermostat can be asked");
    assert!(!query.payload.contains("\"state\""), "{}", query.payload);
    assert!(
        query.payload.contains("local_temperature"),
        "{}",
        query.payload
    );
}

#[test]
fn the_comment_and_the_report_name_the_relay_and_how_to_add_it() {
    let plan = plan(None);
    let table = room_table(&plan.append);
    assert!(table.contains("# Not mapped: switch."), "{table}");
    assert!(table.contains("relay of the room thermostat"), "{table}");
    assert!(table.contains(&format!("#   {LINE}\n")), "{table}");

    let entries: Vec<&str> = plan
        .report
        .relays_left_out
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(entries, [ID]);
    let report = plan.report.to_string();
    assert!(report.contains("relay (`switch`) is left out"), "{report}");
    assert!(
        report.contains(&format!("{ID} \"Room thermostat\": {LINE}")),
        "{report}"
    );
}

#[test]
fn other_switches_are_mapped_as_before() {
    let rail = imported("Towel rail");
    assert_eq!(rail.kinds(), ["on-off-plug-in-unit"]);
    assert_eq!(rail.relay, None);

    let zones = imported("Zone controller");
    assert_eq!(
        zones.kinds(),
        ["thermostat", "on-off-plug-in-unit", "on-off-plug-in-unit"]
    );
    assert_eq!(zones.parts[1].label.as_deref(), Some("l1"));
    assert_eq!(zones.relay, None);

    let cellar = imported("Cellar thermostat");
    assert_eq!(cellar.kinds(), ["thermostat", "on-off-plug-in-unit"]);
    assert_eq!(cellar.relay, None);

    // Without a thermostat the `switch` is the only way to the device.
    let blind = imported("Blind thermostat");
    assert_eq!(blind.kinds(), ["on-off-plug-in-unit"]);
    assert_eq!(blind.relay, None);
}

#[test]
fn a_table_without_the_relay_matches_the_next_import() {
    let first = plan(None);
    let next = plan(Some(&first.append));
    assert_eq!(next.append, "");
    assert!(
        next.report.differing.is_empty(),
        "{:?}",
        next.report.differing
    );
    assert_eq!(next.report.unchanged.len(), 5);
    assert!(next.report.relays_left_out.is_empty());
}

#[test]
fn a_table_that_still_has_the_plug_is_left_and_the_difference_explained() {
    let first = plan(None);
    let old = first.append.replacen(
        "{ kind = \"thermostat\" },\n    { kind = \"humidity-sensor\" },",
        "{ kind = \"thermostat\" },\n    { kind = \"humidity-sensor\" },\n    \
         { kind = \"on-off-plug-in-unit\" },",
        1,
    );
    assert_ne!(old, first.append);
    let next = plan(Some(&old));
    assert_eq!(next.append, "");
    assert_eq!(next.report.differing.len(), 1);
    assert_eq!(next.report.differing[0].id, ID);
    assert!(
        next.report.differing[0]
            .detail
            .contains("on-off-plug-in-unit")
    );
    assert_eq!(next.report.relays_left_out.len(), 1);
    assert_eq!(next.report.relays_left_out[0].detail, LINE);
}
