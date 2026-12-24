//! Feeds arbitrary JSON as the schemas of the service to the forms of the web UI. The UI is
//! generated from whatever a service hands out, also a later or a broken one: reading a
//! schema, drawing the forms of a file with it and carrying out edits must never panic or
//! run without end (references that lead in circles, alternatives nested without end).
//!
//! The input is JSON text. It is used as the schema of the configuration file and as the
//! mapping schema of the adapter kind `mqtt`.
//!
//! Run with `cargo fuzz run form_schema` from `crates/ui-core` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_ui_core::document::Path;
use matter_rs_ui_core::form::{Context, Edit, Field, Section, apply, entries};
use matter_rs_ui_core::schema::Schemas;

const FILE: &str = r#"[adapters.home]
kind = "mqtt"
url = "mqtt://broker"
password = { env = "PASSWORD" }
reconnect = { initial = 1 }

[devices.lamp]
kind = "dimmable-light"
adapter = "home"
parts = [{ kind = "on-off-light" }]

[devices.lamp.mapping]
source = "hue/lamp"

[devices.lamp.mapping.items.on-off]
map = { ON = true }

[[devices.lamp.mapping.parts]]
prefix = "1"
"#;

fuzz_target!(|data: &[u8]| {
    let Ok(schema) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let Ok(schemas) = serde_json::from_value::<Schemas>(serde_json::json!({
        "config": schema,
        "mappings": { "mqtt": schema },
    })) else {
        return;
    };
    let context = Context::new(schemas, FILE);
    for section in [Section::Adapters, Section::Devices] {
        if let Ok(fields) = entries(&context, FILE, section) {
            let _ = fields.iter().map(Field::structure).count();
        }
    }
    let lamp = Path::keys(&["devices", "lamp"]);
    for edit in [
        Edit::Set {
            path: Path::keys(&["adapters", "home", "url"]),
            text: String::from("5"),
        },
        Edit::Set {
            path: lamp.key("mapping").key("source"),
            text: String::from("{ a = 1 }"),
        },
        Edit::Create {
            path: lamp.key("mapping").key("query"),
        },
        Edit::AddEntry {
            path: Section::Devices.path(),
            key: String::from("new"),
        },
        Edit::AddItem {
            path: lamp.key("parts"),
        },
        Edit::Choose {
            path: Path::keys(&["adapters", "home", "password"]),
            variant: 0,
        },
        Edit::Remove { path: lamp },
    ] {
        let _ = apply(&context, FILE, &edit);
    }
});
