//! Feeds arbitrary text as a configuration file, and an arbitrary edit, to the forms of the
//! web UI over the schema of the configuration. The file a user edits by hand may hold
//! anything: drawing its forms and carrying out an edit must never panic, and an edit that is
//! carried out must leave a text that is still TOML.
//!
//! The input is three parts separated by NUL bytes: the file, the path of the edit (keys
//! separated by `.`, a number is an array position) and what is typed; the first byte picks
//! the kind of edit.
//!
//! Run with `cargo fuzz run form_edit` from `crates/ui-core` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use matter_rs_ui_core::document::{self, Path};
use matter_rs_ui_core::form::{Context, Edit, Field, Section, apply, entries};
use matter_rs_ui_core::schema::Schemas;

/// The schema of the configuration file as the repository publishes it, and a small mapping
/// schema with every construct the forms read.
fn schemas() -> &'static Schemas {
    static SCHEMAS: OnceLock<Schemas> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../../../doc/config.schema.json"))
                .expect("the published schema is JSON");
        let mapping = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["source"],
            "properties": {
                "source": { "type": "string", "minLength": 3 },
                "mode": { "enum": ["a", "b"] },
                "timeout": { "type": "integer", "minimum": 1, "default": 5 },
                "factor": { "type": "number" },
                "retain": { "type": "boolean" },
                "items": { "type": "object", "additionalProperties": { "$ref": "#/$defs/Item" } },
                "parts": { "type": "array", "items": { "$ref": "#/$defs/Item" } },
                "value": {}
            },
            "$defs": { "Item": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "status": { "type": "string" },
                    "map": { "type": "object", "additionalProperties": true },
                    "scale": { "type": "array", "items": { "type": "number" } },
                    "secret": { "anyOf": [
                        { "type": "string" },
                        { "type": "object", "required": ["env"], "additionalProperties": false,
                          "properties": { "env": { "type": "string" } } }
                    ] }
                }
            } }
        });
        serde_json::from_value(serde_json::json!({
            "config": config,
            "mappings": { "mqtt": mapping }
        }))
        .expect("the schemas")
    })
}

fn path_of(text: &str) -> Path {
    text.split('.')
        .filter(|step| !step.is_empty())
        .fold(Path::root(), |path, step| match step.parse::<usize>() {
            Ok(index) => path.index(index),
            Err(_) => path.key(step),
        })
}

fuzz_target!(|data: &[u8]| {
    let Ok(input) = core::str::from_utf8(data) else {
        return;
    };
    let mut parts = input.splitn(3, '\0');
    let (Some(file), Some(path), Some(typed)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    let kind = file.as_bytes().first().copied().unwrap_or(0);
    let context = Context::new(schemas().clone(), file);
    for section in [Section::Adapters, Section::Devices] {
        if let Ok(fields) = entries(&context, file, section) {
            let _ = fields.iter().map(Field::structure).count();
        }
    }

    let path = path_of(path);
    let edit = match kind % 6 {
        0 => Edit::Set {
            path,
            text: typed.to_owned(),
        },
        1 => Edit::Remove { path },
        2 => Edit::Create { path },
        3 => Edit::AddEntry {
            path,
            key: typed.to_owned(),
        },
        4 => Edit::AddItem { path },
        _ => Edit::Choose {
            path,
            variant: typed.len(),
        },
    };
    if let Ok(edited) = apply(&context, file, &edit) {
        assert!(
            document::parse(&edited).is_ok(),
            "an edit left a text that is not TOML: {edited:?}"
        );
        let _ = entries(&context, &edited, Section::Devices);
    }
});
