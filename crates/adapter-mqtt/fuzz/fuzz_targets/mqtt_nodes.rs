//! Feeds arbitrary device structures and `set` messages to what shows the devices of a
//! controller on the broker. The input is a stored structure of a node (whatever a device
//! could report about itself), then a `set` topic and its payload.
//!
//! From the structure the parts of the node are described, its electrical readings read
//! from whatever it reported for them, its status items computed and
//! its Home Assistant discovery message built, in both payload forms; the `set` message is
//! read against every part. The same bytes are the texts of the node's firmware and of the
//! update found for it, which come from a ledger or a file. None of it may panic, every topic stays below the node's own
//! level, and a discovery message is a document that can be written.
//!
//! Run with `cargo fuzz run mqtt_nodes` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_api::controlled::{
    ControlledDevice, ControlledState, EndedUpdate, FirmwareUpdate, FirmwareVersion, FoundUpdate,
    RunningUpdate, UpdateAvailability, UpdateSource, readings, reverse,
};
use matter_rs_adapter_mqtt::{discovery, nodes};
use matter_rs_engine::NodeId;

/// A firmware whose texts are whatever a device, a ledger or a file could say.
fn firmware(data: &[u8]) -> FirmwareUpdate {
    let text = String::from_utf8_lossy(data).into_owned();
    let number = data.iter().fold(0u32, |sum, byte| {
        sum.wrapping_mul(257).wrapping_add(u32::from(*byte))
    });
    let version = FirmwareVersion {
        number,
        text: Some(text.clone()),
    };
    FirmwareUpdate {
        installed: Some(version.clone()),
        availability: match number % 3 {
            0 => UpdateAvailability::Available(FoundUpdate {
                version,
                source: UpdateSource::Ledger,
                size: u64::from(number),
                release_notes: Some(text.clone()),
            }),
            1 => UpdateAvailability::NewerWithoutFile {
                version: number,
                reason: text.clone(),
            },
            _ => UpdateAvailability::NoInformation,
        },
        error: Some(text.clone()),
        running: Some(RunningUpdate {
            version: number,
            source: UpdateSource::Folder,
            step: "transferring",
            percent: Some(7),
            started: 1,
        }),
        last: Some(EndedUpdate {
            version: number,
            source: UpdateSource::Folder,
            from_version: None,
            started: 1,
            ended: 2,
            end: text.clone(),
            message: text,
        }),
    }
}

fuzz_target!(|data: &[u8]| {
    // The first two bytes say how long the structure is; the rest is the `set` message.
    let Some((length, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let length = usize::from(u16::from_le_bytes(*length)).min(rest.len());
    let (structure, message) = rest.split_at(length);
    let Some((structure, reported)) = matter_rs_controller::registry::record::fuzz_node(structure)
    else {
        return;
    };

    let (parts, not_exposed) = reverse::describe(&structure, |endpoint, cluster, attribute| {
        reported.get(&(endpoint, cluster, attribute))
    });
    let mut values = BTreeMap::new();
    for part in &parts {
        for attribute in &part.attributes {
            let value = part.value(attribute.attribute, |cluster, id| {
                reported.get(&(part.endpoint, cluster, id))
            });
            if let Some(value) = value {
                values.insert((part.endpoint, attribute.attribute), value);
            }
        }
        nodes::fuzz_set(part, message);
    }
    // Whatever the device reported, of any shape, is read as a reading or as nothing.
    for value in reported.values() {
        readings::fuzz_read(value);
    }
    let meters = readings::meters(&structure, |endpoint, cluster, attribute| {
        reported.get(&(endpoint, cluster, attribute))
    });
    let mut measured = BTreeMap::new();
    for meter in &meters {
        for reading in &meter.readings {
            let value = meter.value(*reading, |cluster, id| {
                reported.get(&(meter.endpoint, cluster, id))
            });
            if let Some(value) = value {
                measured.insert((meter.endpoint, *reading), value);
            }
        }
    }
    let state = ControlledState {
        device: ControlledDevice {
            node: NodeId::new(7),
            name: "Node".into(),
            topic: "node".into(),
            mirrored: true,
            set_allowed: true,
            parts,
            not_exposed,
            meters,
        }
        .into(),
        reachable: true,
        values,
        readings: measured,
        update: Some(firmware(message).into()),
    };

    let status = nodes::status_of(&state);
    // A reading is published as the integer it is, or as null.
    for ((endpoint, reading), value) in &state.readings {
        let topic = format!(
            "nodes/node/{}/{}",
            endpoint.raw(),
            nodes::reading_item(*reading)
        );
        let (_, json) = status
            .iter()
            .find(|(published, _)| *published == topic)
            .expect("a reading that is known is published");
        assert_eq!(json.as_i64(), *value);
        assert_eq!(json.is_null(), value.is_none());
    }
    assert_eq!(status[0].0, "nodes/node/reachable");
    for (topic, _) in &status {
        assert!(topic.starts_with("nodes/node/"), "{topic}");
    }
    // A part has at most one value per item.
    let mut topics: Vec<&str> = status.iter().map(|(topic, _)| topic.as_str()).collect();
    topics.sort_unstable();
    topics.dedup();
    assert_eq!(topics.len(), status.len());

    for json_payloads in [true, false] {
        let instance = discovery::Instance {
            name: "matter",
            json_payloads,
            version: "0.0.0",
        };
        let Some(document) = discovery::document(instance, &state.device, state.update.as_deref()) else {
            continue;
        };
        assert!(!document.to_string().is_empty());
        let components = document["components"]
            .as_object()
            .expect("a discovery message has components");
        assert!(!components.is_empty());
        // The button of the firmware names the version that was found, in digits.
        let found = state.update.as_ref().and_then(|update| update.availability.found());
        assert_eq!(
            components["update"]["payload_install"].as_str(),
            found.map(|found| found.version.number.to_string()).as_deref()
        );
        for component in components.values() {
            for (key, value) in component.as_object().expect("a component is an object") {
                if key == "topic" || key.ends_with("_topic") {
                    let topic = value.as_str().expect("a topic is a string");
                    assert!(
                        topic.starts_with("matter/status/nodes/node/")
                            || topic.starts_with("matter/set/nodes/node/"),
                        "{key} = {topic}"
                    );
                }
            }
        }
    }
});
