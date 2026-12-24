//! Feeds arbitrary bytes to the availability reader of the MQTT adapter: as the payload of an
//! availability topic through fixed payload maps (plain, with a JSON pointer, with numbers),
//! and as a payload map of its own (a pointer and keys from the input) applied to the rest of
//! the input. None of it may panic, and a payload can only ever say "available",
//! "unavailable" or nothing.
//!
//! Run with `cargo fuzz run mqtt_availability` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::mapping::{DeviceDefinition, PartDefinition, resolve};
use matter_rs_adapter_mqtt::{Availability, Mapping};
use matter_rs_bridge::{DeviceKey, DeviceKind};

fn availability(path: Option<&str>, map: &[(&str, bool)]) -> Availability {
    Availability {
        topic: String::from("source/state"),
        path: path.map(str::to_owned),
        map: map
            .iter()
            .map(|(text, available)| ((*text).to_owned(), *available))
            .collect(),
    }
}

/// The payload maps every input runs through.
fn fixed() -> Vec<Availability> {
    let words = [("online", true), ("offline", false)];
    vec![
        availability(None, &words),
        availability(Some("/state"), &words),
        availability(Some("/a/0/~1b"), &words),
        availability(Some("not a pointer"), &words),
        availability(None, &[("2", true), ("1", false), ("0", false), ("true", true)]),
        availability(Some(""), &[("", true)]),
        availability(None, &[]),
    ]
}

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as a payload.
    for availability in fixed() {
        let _ = availability.problems();
        let _ = availability.read(data);
    }

    // 2. The bytes as a pointer, keys and a payload: three lines.
    let mut lines = data.splitn(3, |byte| *byte == b'\n');
    let (Some(pointer), Some(keys), Some(payload)) = (lines.next(), lines.next(), lines.next())
    else {
        return;
    };
    let pointer = String::from_utf8_lossy(pointer).into_owned();
    let keys = String::from_utf8_lossy(keys);
    let map: Vec<(String, bool)> = keys
        .split(',')
        .enumerate()
        .map(|(index, key)| (key.to_owned(), index % 2 == 0))
        .collect();
    let own = Availability {
        topic: String::from("source/state"),
        path: (!pointer.is_empty()).then_some(pointer),
        map,
    };
    let _ = own.problems();
    let _ = own.read(payload);

    // 3. The bytes as a mapping table with availability keys, resolved and read.
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(mapping) = toml::from_str::<Mapping>(text) {
        let definition = DeviceDefinition {
            layout: matter_rs_bridge::Layout::Composed,
            key: DeviceKey::new("fuzz").expect("a valid key"),
            name: String::from("fuzz"),
            parts: vec![PartDefinition {
                kind: DeviceKind::OnOffLight,
                label: None,
                name: None,
            }],
            mapping: std::sync::Arc::new(mapping),
        };
        if let Ok(resolved) = resolve(&definition) {
            for availability in resolved
                .source_availability
                .iter()
                .chain(resolved.availability.iter())
            {
                assert!(availability.problems().is_empty());
                let _ = availability.read(data);
            }
        }
    }
});
