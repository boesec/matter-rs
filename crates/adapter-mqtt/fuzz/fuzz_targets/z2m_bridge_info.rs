//! Feeds arbitrary bytes to the reader of the retained `<base>/bridge/info` of Zigbee2MQTT, as
//! the payload itself and as changes to a well-formed one. It never fails and never panics;
//! the only things it may answer are the three settings, and a payload without a clear
//! setting is never read as on or off.
//!
//! Run with `cargo fuzz run z2m_bridge_info` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::z2m::{AvailabilitySetting, parse_bridge_info};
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

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as the payload.
    let _ = parse_bridge_info(data);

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
