//! Feeds arbitrary bytes to everything the MQTT adapter reads for buttons: as the payload of an
//! action topic through fixed events tables, as an event name, as an events table of its own
//! (a pointer and a `map` from the input) applied to the rest of the input, as a `mapping`
//! table of a switch, and as the action values of a Zigbee2MQTT device. None of it may panic;
//! an action is never empty, whatever is reported is a valid sequence of the Switch cluster,
//! and what the import makes of action values is a mapping the adapter takes.
//!
//! Run with `cargo fuzz run mqtt_events` from `crates/adapter-mqtt` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::events::{Switch, SwitchEvent, loggable, sequence};
use matter_rs_adapter_mqtt::mapping::{DeviceDefinition, PartDefinition, resolve};
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, ImportOptions, Mapped, map_device, parse_device_list,
};
use matter_rs_adapter_mqtt::Mapping;
use matter_rs_bridge::{DeviceEvent, DeviceKey, DeviceKind, PartFeature};

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Unknown,
    layout: matter_rs_bridge::Layout::Composed,
};

fn switch(path: Option<&str>, table: &[(&str, SwitchEvent)]) -> Switch {
    Switch {
        part: 0,
        topic: Arc::from("source/button"),
        path: path.map(str::to_owned),
        table: table
            .iter()
            .map(|(action, event)| ((*action).to_owned(), *event))
            .collect(),
    }
}

/// The events tables every input runs through.
fn fixed() -> Vec<Switch> {
    let gestures = [
        ("single", SwitchEvent::Press),
        ("double", SwitchEvent::MultiPress(2)),
        ("many", SwitchEvent::MultiPress(255)),
        ("hold", SwitchEvent::LongPress),
        ("release", SwitchEvent::LongRelease),
    ];
    vec![
        switch(None, &gestures),
        switch(Some("/action"), &gestures),
        switch(Some("/a/0/~1b"), &gestures),
        switch(Some("not a pointer"), &gestures),
        switch(None, &[("1", SwitchEvent::Press), ("true", SwitchEvent::LongPress)]),
        switch(Some(""), &[("", SwitchEvent::Press)]),
        switch(None, &[]),
    ]
}

/// Checks that `events` continue a valid sequence of a momentary switch with release and the
/// table's features: a press is released before the next one, a long press only follows a
/// first press, a long release only a long press, and a multi-press counts up to the total it
/// completes with. Without multi-press a release ends the press, and no event of a feature
/// the switch does not have is reported.
fn check_sequence(
    events: &[DeviceEvent],
    features: &[PartFeature],
    held_before: bool,
    held_after: bool,
) {
    let long = features.contains(&PartFeature::SwitchLongPress);
    let multi = features.contains(&PartFeature::SwitchMultiPress);
    assert!(features.contains(&PartFeature::SwitchRelease));
    let mut pressed = false;
    let mut held = held_before;
    let mut counted = 0_u32;
    for event in events {
        match event {
            DeviceEvent::InitialPress { position: 1 } => {
                assert!(!pressed && !held, "a press while pressed");
                pressed = true;
            }
            DeviceEvent::LongPress { position: 1 } => {
                assert!(long, "a long press without the feature");
                assert!(pressed && counted == 0, "a long press without its press");
                pressed = false;
                held = true;
            }
            DeviceEvent::LongRelease { previous_position: 1 } => {
                assert!(long, "a long release without the feature");
                assert!(held, "a long release without a long press");
                held = false;
            }
            DeviceEvent::ShortRelease { previous_position: 1 } => {
                assert!(pressed, "a release without a press");
                pressed = false;
                if multi {
                    counted += 1;
                }
            }
            DeviceEvent::MultiPressOngoing { position: 1, count } => {
                assert!(multi, "a multi-press without the feature");
                assert!(pressed && u32::from(*count) == counted + 1 && counted >= 1);
            }
            DeviceEvent::MultiPressComplete { previous_position: 1, count } => {
                assert!(multi, "a multi-press without the feature");
                assert!(!pressed && u32::from(*count) == counted && counted >= 1);
                counted = 0;
            }
            other => panic!("not an event of a button: {other:?}"),
        }
    }
    assert!(!pressed && counted == 0, "an unfinished sequence");
    assert_eq!(held, held_after);
}

/// Reads `payload` through `switch` and reports what it says, from both button states.
fn read(switch: &Switch, payload: &[u8]) {
    let _ = switch.problems();
    let _ = switch.multi_press_max();
    let features = switch.features();
    assert_eq!(DeviceKind::GenericSwitch.check_features(&features), Ok(()));
    let Some(action) = switch.action(payload) else {
        return;
    };
    assert!(!action.trim().is_empty());
    let _ = loggable(&action);
    let Some(event) = switch.event(&action) else {
        return;
    };
    for before in [false, true] {
        let mut held = before;
        let events = sequence(event, switch.counts_presses(), &mut held);
        check_sequence(&events, &features, before, held);
    }
}

fn definition(mapping: Mapping, kinds: &[DeviceKind]) -> DeviceDefinition {
    DeviceDefinition {
        layout: matter_rs_bridge::Layout::Composed,
        key: DeviceKey::new("fuzz").expect("a valid key"),
        name: String::from("fuzz"),
        parts: kinds
            .iter()
            .map(|kind| PartDefinition {
                kind: *kind,
                label: None,
                name: None,
            })
            .collect(),
        mapping: Arc::new(mapping),
    }
}

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as the payload of an action topic.
    for switch in fixed() {
        read(&switch, data);
    }

    // 2. The bytes as a pointer, a table and a payload: three lines. The table is
    //    `value=event,value=event`; entries without a readable event are left out.
    let mut lines = data.splitn(3, |byte| *byte == b'\n');
    if let (Some(pointer), Some(table), Some(payload)) = (lines.next(), lines.next(), lines.next()) {
        let pointer = String::from_utf8_lossy(pointer).into_owned();
        let table = String::from_utf8_lossy(table);
        let own = Switch {
            part: 0,
            topic: Arc::from("source/button"),
            path: (!pointer.is_empty()).then_some(pointer),
            table: table
                .split(',')
                .filter_map(|entry| {
                    let (action, name) = entry.split_once('=')?;
                    Some((action.to_owned(), SwitchEvent::parse(name).ok()?))
                })
                .collect(),
        };
        read(&own, payload);
    }

    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // 3. The bytes as an event name: what parses prints as a name that parses to the same.
    if let Ok(event) = SwitchEvent::parse(text) {
        assert_eq!(SwitchEvent::parse(&event.name()), Ok(event));
    }

    // 4. The bytes as a mapping table, for a button and for a remote with a sensor: whatever
    //    resolves has tables without problems, and reads the input as a payload.
    if let Ok(mapping) = toml::from_str::<Mapping>(text) {
        for kinds in [
            &[DeviceKind::GenericSwitch][..],
            &[DeviceKind::GenericSwitch, DeviceKind::TemperatureSensor, DeviceKind::GenericSwitch],
        ] {
            if let Ok(resolved) = resolve(&definition(mapping.clone(), kinds)) {
                for switch in &resolved.switches {
                    assert!(switch.problems().is_empty());
                    let part = &resolved.spec.parts[usize::from(switch.part)];
                    assert_eq!(part.features, switch.features());
                    assert!(switch.multi_press_max() >= 2);
                    read(switch, data);
                }
            }
        }
    }

    // 5. The lines of the input as the action values of a Zigbee2MQTT device: the import
    //    groups them into buttons, and what it writes is a mapping the adapter takes.
    let values: Vec<&str> = text.split('\n').collect();
    let list = serde_json::json!([{
        "ieee_address": "0x0000000000000f01",
        "friendly_name": "Fuzzed remote",
        "definition": { "exposes": [
            { "type": "enum", "name": "action", "property": "action", "access": 1,
              "values": values }
        ] }
    }]);
    let devices = parse_device_list(list.to_string().as_bytes()).expect("a device list");
    match map_device(&devices[0], &OPTIONS) {
        Mapped::Imported(device) => {
            let resolved = resolve(&device.definition()).expect("an imported mapping resolves");
            assert_eq!(resolved.switches.len(), device.parts.len());
            for (switch, part) in resolved.switches.iter().zip(&device.parts) {
                assert!(!part.actions.is_empty());
                for action in &part.actions {
                    assert!(switch.event(action).is_some(), "{action:?} is in its own table");
                }
            }
        }
        Mapped::NotImported(refused) => {
            assert!(!refused.reason.contains("internal error"), "{}", refused.reason);
        }
        Mapped::Coordinator => unreachable!("the device is no coordinator"),
    }
});
