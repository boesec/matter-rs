//! Feeds arbitrary bytes to everything the MQTT adapter parses from outside: a broker payload
//! through every transform and attribute type (numbers, booleans and the words of a window
//! covering), a `mapping` table from the configuration, and a broker URL. None of it may panic,
//! a word that is read is one of the attribute's words, and what a mapping resolves to keeps
//! the rules of its kind.
//!
//! Run with `cargo fuzz run mqtt_payload` from `crates/adapter-mqtt` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::mapping::{DeviceDefinition, PartDefinition, resolve};
use matter_rs_adapter_mqtt::{BrokerUrl, Mapping, Transform, ValueType, attributes, payload};
use matter_rs_bridge::{DeviceKey, DeviceKind};
use matter_rs_engine::Value;

/// The transforms the payload runs through, besides the identity.
fn transforms() -> Vec<Transform> {
    vec![
        Transform::default(),
        Transform {
            scale: Some(matter_rs_adapter_mqtt::transform::Scale {
                min: 0.0,
                max: 100.0,
            }),
            invert: true,
            ..Transform::default()
        },
        Transform {
            factor: Some(100.0),
            ..Transform::default()
        },
        Transform {
            path: Some(String::from("/state/on")),
            ..Transform::default()
        },
        Transform {
            map: vec![
                (String::from("ON"), serde_json_true()),
                (String::from("1"), serde_json_one()),
            ],
            ..Transform::default()
        },
        // The source's own words for what a window covering does, in a JSON message.
        Transform {
            path: Some(String::from("/state")),
            map: vec![
                (String::from("OPEN"), serde_json::Value::from("open")),
                (String::from("CLOSE"), serde_json::Value::from("close")),
                (String::from("STOP"), serde_json::Value::from("stop")),
                (String::from("opening"), serde_json::Value::from("opening")),
            ],
            ..Transform::default()
        },
    ]
}

/// Reads a payload as one attribute and checks what comes out: a word is one of the
/// attribute's words, and the way back to the broker does not panic either.
fn read(transform: &Transform, ty: ValueType, payload: Option<serde_json::Value>) {
    let Ok(value) = transform.inbound(ty, payload) else {
        return;
    };
    if matches!(ty, ValueType::Choice(_)) {
        assert!(
            ty.word_of(&value).is_some(),
            "a payload was read as a word the attribute does not have: {value:?}"
        );
        if transform.map.is_empty() {
            assert!(transform.outbound(ty, &value).is_some());
        }
    }
    let _ = transform.outbound(ty, &value);
}

fn serde_json_true() -> serde_json::Value {
    serde_json::Value::Bool(true)
}

fn serde_json_one() -> serde_json::Value {
    serde_json::Value::from(1)
}

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as a status payload, through every transform and attribute type.
    let parsed = payload::parse(data);
    for transform in transforms() {
        for attribute in attributes::ALL {
            read(&transform, attribute.value_type, parsed.clone());
            // Any value the bridge could hand over is published or dropped, never a panic.
            if let Some(&byte) = data.first() {
                let _ = transform.outbound(attribute.value_type, &Value::U8(byte));
                let _ = attribute.value_type.word_of(&Value::U8(byte));
            }
        }
        read(&transform, ValueType::Bool, parsed.clone());
    }
    if let Some(value) = &parsed {
        let _ = payload::to_bool(value);
        let _ = payload::to_f64(value);
        let _ = payload::scalar_text(value);
        let _ = payload::encode_plain(value);
    }

    // 2. The bytes as text: a mapping table and a broker URL.
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let _ = BrokerUrl::parse(text);
    if let Ok(mapping) = toml::from_str::<Mapping>(text) {
        let mapping = std::sync::Arc::new(mapping);
        for kind in DeviceKind::ALL {
            let definition = DeviceDefinition {
                key: DeviceKey::new("fuzz").expect("a valid key"),
                name: String::from("fuzz"),
                parts: vec![PartDefinition { kind, label: None }],
                mapping: std::sync::Arc::clone(&mapping),
            };
            if let Ok(resolved) = resolve(&definition) {
                for item in &resolved.items {
                    read(item.transform(), item.attribute.value_type, parsed.clone());
                    assert!(
                        item.attribute.kinds.contains(&kind),
                        "`{}` was resolved for a kind that does not serve it",
                        item.attribute.name
                    );
                    // An item that only carries commands is never read from the broker.
                    if item.attribute.is_command() {
                        assert!(item.status_topic.is_none());
                    }
                }
                // A feature is only ever switched on for a kind that has it.
                for part in &resolved.spec.parts {
                    for feature in &part.features {
                        assert!(part.kind.has_feature(*feature));
                    }
                }
            }
        }
    }
});
