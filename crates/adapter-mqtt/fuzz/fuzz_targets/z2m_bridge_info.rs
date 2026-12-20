//! Feeds arbitrary bytes to the readers of the retained `<base>/bridge/info` of Zigbee2MQTT, as
//! the payload itself and as changes to a well-formed one. They never fail and never panic;
//! the only things the availability may answer are the three settings, and a payload without a
//! clear setting is never read as on or off. The direction of a cover (`invert_cover`) is read
//! from the same payload under the same rule: what is not clearly said stays unknown.
//!
//! Run with `cargo fuzz run z2m_bridge_info` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, Device, parse_bridge_info, read_device_options,
};
use serde_json::{Value as Json, json};

/// Builds a `config` from the bytes: which keys exist and what they hold.
fn config(data: &[u8]) -> Json {
    let value = |byte: u8| match byte % 8 {
        0 => json!(true),
        1 => json!(false),
        2 => json!({ "enabled": true }),
        3 => json!({ "enabled": false }),
        4 => json!({}),
        5 => json!(-1),
        6 => json!(300),
        _ => Json::Null,
    };
    let mut config = serde_json::Map::new();
    if let Some(&byte) = data.first() {
        config.insert(String::from("availability"), value(byte));
    }
    if let Some(&byte) = data.get(1) {
        config.insert(
            String::from("advanced"),
            json!({ "availability_timeout": value(byte) }),
        );
    }
    Json::Object(config)
}

/// The addresses of the devices whose options are read; the last one never has an entry.
const ADDRESSES: [&str; 3] = [
    "0x0000000000000b01",
    "0x0000000000000B02",
    "0x0000000000000b03",
];

fn devices() -> Vec<Device> {
    let mut devices: Vec<Device> = ADDRESSES
        .iter()
        .map(|address| Device {
            ieee_address: Some(String::from(*address)),
            ..Device::default()
        })
        .collect();
    // A device without an address has no options to find.
    devices.push(Device::default());
    devices
}

/// What an `invert_cover` key holds, as a byte says; `None` leaves the key out.
fn option(byte: u8) -> Option<Json> {
    match byte % 6 {
        0 => Some(json!(true)),
        1 => Some(json!(false)),
        2 => Some(json!("true")),
        3 => Some(json!(1)),
        4 => Some(Json::Null),
        _ => None,
    }
}

/// A table with the option, or without it.
fn options(byte: u8) -> Json {
    let mut table = serde_json::Map::new();
    table.insert(String::from("friendly_name"), json!("Blind"));
    if let Some(value) = option(byte) {
        table.insert(String::from("invert_cover"), value);
    }
    Json::Object(table)
}

/// What the reader has to answer for a device entry and the defaults for all devices.
fn expected(entry: Option<Json>, default: Option<Json>) -> Option<bool> {
    match (entry, default) {
        (Some(Json::Bool(flag)), _) | (None, Some(Json::Bool(flag))) => Some(flag),
        (None, None) => Some(false),
        _ => None,
    }
}

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as the payload.
    let _ = parse_bridge_info(data);
    let mut read = devices();
    read_device_options(&mut read, data);
    assert!(
        read[2].invert_cover.is_none() && read[3].invert_cover.is_none(),
        "a device without an entry of its own got a direction"
    );

    // 1b. The bytes as the shape of the device options: a direction is only read from a
    //     boolean, and a device the configuration does not list stays unknown.
    let byte = |index: usize| data.get(index).copied().unwrap_or(5);
    let mut settings = serde_json::Map::new();
    if byte(0) % 4 != 0 {
        settings.insert(String::from("device_options"), options(byte(1)));
    }
    let default = settings
        .get("device_options")
        .and_then(|table| table.get("invert_cover"))
        .cloned();
    let mut entries = serde_json::Map::new();
    entries.insert(String::from(ADDRESSES[0]), options(byte(2)));
    // The second address is written in another case than the device list has it.
    entries.insert(ADDRESSES[1].to_ascii_lowercase(), options(byte(3)));
    settings.insert(String::from("devices"), Json::Object(entries));
    let info = json!({ "version": "x", "config": settings });
    let mut read = devices();
    read_device_options(&mut read, info.to_string().as_bytes());
    assert_eq!(read[0].invert_cover, expected(option(byte(2)), default.clone()));
    assert_eq!(read[1].invert_cover, expected(option(byte(3)), default));
    assert_eq!(read[2].invert_cover, None);
    assert_eq!(read[3].invert_cover, None);

    // 2. The bytes as the shape of a well-formed payload: the answer follows the rules.
    let info = json!({ "version": "x", "config": config(data) });
    let setting = parse_bridge_info(info.to_string().as_bytes());
    match info["config"].get("availability") {
        Some(Json::Bool(flag)) => assert_eq!(setting == AvailabilitySetting::Enabled, *flag),
        Some(Json::Object(object)) => match object.get("enabled").and_then(Json::as_bool) {
            Some(flag) => assert_eq!(setting == AvailabilitySetting::Enabled, flag),
            None => assert_eq!(setting, AvailabilitySetting::Unknown),
        },
        Some(_) => assert_eq!(setting, AvailabilitySetting::Unknown),
        None => {}
    }
});
