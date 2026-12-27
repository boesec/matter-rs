//! The configuration reference in Markdown, generated from the JSON schema: one table per
//! section with each key's type, default and description.

use core::fmt::Write as _;

use serde_json::Value;

use crate::reload::RESTART_ONLY_KEYS;
use crate::schema::config_schema;
use crate::validate::Validator;

/// The order in which the sections are documented; sections not listed follow in schema order.
const SECTION_ORDER: [&str; 7] = [
    "node", "network", "state", "log", "bridge", "adapters", "devices",
];

/// The configuration reference as Markdown, with a final newline.
#[must_use]
pub fn reference_markdown() -> String {
    let schema = config_schema();
    let validator = Validator::new(&schema);
    let root = validator.resolve(&schema);
    let empty = serde_json::Map::new();
    let properties = root
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = required_keys(root);

    let mut out = String::new();
    out.push_str(INTRO);
    write_reload(&mut out);

    // Keys of the file itself (plain values, not tables) come first, in one table.
    let is_plain = |name: &str| {
        let resolved = validator.resolve(&properties[name]);
        matches!(
            resolved.get("type").and_then(Value::as_str),
            Some("string" | "integer" | "boolean" | "number")
        ) || resolved
            .get("oneOf")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                // A choice of fixed strings, as an enumeration is described.
                !choices.is_empty() && choices.iter().all(|choice| choice.get("const").is_some())
            })
    };
    let plain: serde_json::Map<String, Value> = properties
        .iter()
        .filter(|(name, _)| is_plain(name))
        .map(|(name, property)| (name.clone(), property.clone()))
        .collect();
    if !plain.is_empty() {
        out.push_str(TOP_LEVEL);
        write_key_table(
            &validator,
            &Value::Object(
                [(String::from("properties"), Value::Object(plain))]
                    .into_iter()
                    .collect(),
            ),
            &mut out,
        );
    }

    let mut names: Vec<&str> = SECTION_ORDER
        .iter()
        .copied()
        .filter(|name| properties.contains_key(*name))
        .collect();
    names.extend(
        properties
            .keys()
            .map(String::as_str)
            .filter(|name| !SECTION_ORDER.contains(name) && !is_plain(name)),
    );

    for name in names {
        let property = &properties[name];
        let section = validator.resolve(property);
        let description = description(property).or_else(|| description(section));
        let is_map = section
            .get("additionalProperties")
            .is_some_and(Value::is_object)
            && section.get("properties").is_none();

        if is_map {
            let _ = writeln!(out, "\n## `[{name}.<id>]`\n");
        } else {
            let _ = writeln!(out, "\n## `[{name}]`\n");
        }
        if let Some(description) = description {
            let _ = writeln!(out, "{description}\n");
        }
        if required.contains(&name) {
            out.push_str("This section is required.\n\n");
        } else {
            out.push_str("This section is optional.\n\n");
        }

        if is_map {
            write_variants(&validator, name, &section["additionalProperties"], &mut out);
        } else {
            write_key_table(&validator, section, &mut out);
        }
        if name == "node" {
            write_subtables(&validator, section, name, &mut out);
        }
        if name == "controller" {
            // The section is a tree of tables: `attestation` and, below it, `dcl`.
            write_subtables(&validator, section, name, &mut out);
            if let Some(attestation) = section.get("properties").and_then(|p| p.get("attestation"))
            {
                write_subtables(
                    &validator,
                    validator.resolve(attestation),
                    "controller.attestation",
                    &mut out,
                );
            }
        }
        if name == "devices" {
            write_mapping_reference(&mut out);
            if properties.contains_key("devices_file") {
                out.push_str(DEVICES_FILE);
            }
        }
    }
    out
}

/// What a reload of the file applies; the keys that wait for a restart follow it.
const RELOAD: &str = "
**Reloading.** A running service reads the file again on `SIGHUP` (Unix) and on
`POST /api/v1/config/reload` of the management API; it never watches the file. The new file, with
its devices file, is checked as a whole first, and an invalid one changes nothing. A reload
applies the `[adapters.<id>]` and `[devices.<id>]` tables: an adapter that was added is started,
one that was removed is stopped, one whose table changed is restarted, and devices are added,
removed and replaced the same way. An adapter whose table and devices are the same is not
touched, and neither are its devices. When only devices of an adapter differ, an adapter kind
that takes such a change while it runs keeps its other devices untouched. The MQTT adapter does
that: it adds, removes and replaces the named devices and keeps its broker connection; a device of
which only the `name` changed it renames where it is, without taking it off the node. An
adapter kind that does not is restarted, which takes all devices of that instance off the node
for a moment.
The devices must fit into the endpoint limit the node started with, or the reload is refused as
a whole. Every other key keeps the value the service started with; a reload that finds one of
them changed says that a restart is required and names it:

";

/// Writes what a reload of the file applies and which keys wait for a restart.
fn write_reload(out: &mut String) {
    out.push_str(RELOAD);
    let mut line = String::new();
    for (index, key) in RESTART_ONLY_KEYS.iter().enumerate() {
        let end = if index + 1 == RESTART_ONLY_KEYS.len() {
            "."
        } else {
            ","
        };
        let word = format!("`{key}`{end}");
        if !line.is_empty() && line.len() + 1 + word.len() > 98 {
            let _ = writeln!(out, "{line}");
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    let _ = writeln!(out, "{line}");
}

/// Writes the `mapping` reference of every adapter kind of this build that feeds devices: the
/// keys of the mapping table and of the tables below it.
fn write_mapping_reference(out: &mut String) {
    let kinds = crate::adapters::kinds_with_devices();
    if kinds.is_empty() {
        out.push_str("\nNo adapter of this build feeds devices, so `mapping` has no keys here.\n");
        return;
    }
    for kind in kinds {
        let Some(schema) = crate::adapters::mapping_schema(kind) else {
            continue;
        };
        let validator = Validator::new(&schema);
        let root = validator.resolve(&schema);
        let _ = writeln!(out, "\n### `mapping` for adapter kind `\"{kind}\"`\n");
        if let Some(description) = description(root) {
            let _ = writeln!(out, "{description}\n");
        }
        write_key_table(&validator, root, out);
        write_subtables(&validator, root, "mapping", out);
    }
}

/// Writes a subsection for every key of `schema` whose value is a table with keys of its own:
/// a plain table (`<prefix>.<key>`), a map of tables (`<prefix>.<key>.<name>`) or an array of
/// tables (`<prefix>.<key>[]`).
fn write_subtables(validator: &Validator<'_>, schema: &Value, prefix: &str, out: &mut String) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (key, property) in properties {
        let resolved = validator.resolve(property);
        let (title, inner) = if resolved.get("properties").is_some() {
            (format!("{prefix}.{key}"), resolved)
        } else if let Some(inner) = resolved
            .get("additionalProperties")
            .filter(|inner| inner.is_object())
        {
            (format!("{prefix}.{key}.<name>"), inner)
        } else if resolved.get("type").and_then(Value::as_str) == Some("array")
            && let Some(inner) = resolved.get("items")
        {
            (format!("{prefix}.{key}[]"), inner)
        } else {
            continue;
        };
        let inner = validator.resolve(inner);
        if inner.get("properties").is_none() {
            continue;
        }
        let _ = writeln!(out, "\n#### `{title}`\n");
        if let Some(description) = description(inner) {
            let _ = writeln!(out, "{description}\n");
        }
        write_key_table(validator, inner, out);
    }
}

const INTRO: &str = "# Configuration reference

<!-- Generated from the config types. Do not edit by hand: regenerate with
     `MATTER_RS_BLESS=1 cargo test -p matter-rs-config --all-features --test generated_docs`. -->

matter-rs is configured by one TOML file. `matter-rs init` writes a commented starter file,
`matter-rs validate` checks a file and reports every error and warning with its line and column,
and `matter-rs schema` prints the JSON schema of the file (also in
[`config.schema.json`](config.schema.json)).

The file is found in this order: the `--config <path>` option, the environment variable
`MATTER_RS_CONFIG`, then the platform default, `/etc/matter-rs/config.toml` on Linux and
`%ProgramData%\\matter-rs\\config.toml` on Windows.

Keys that are not listed here are errors, so that a mistyped key cannot be silently ignored.
Relative paths are relative to the directory of the configuration file. A long device list can
be kept in a second file, [the devices file](#the-devices-file).

**Secrets** such as the setup passcode accept three forms: the value itself, `{ env = \"NAME\" }`
to read it from an environment variable, or `{ file = \"PATH\" }` to read it from a file
(surrounding whitespace is ignored). `matter-rs validate` checks that the variable or file exists
but never prints a secret. On Unix, a secret written into a configuration file that other users
can read is reported as a warning.
";

/// The heading and introduction of the keys that belong to no section.
const TOP_LEVEL: &str = "
## Top-level keys

Keys of the file itself. TOML reads a key as part of the table whose header precedes it, so
these stand before the first `[section]` header.

";

/// What a devices file is, after the reference of the device tables.
const DEVICES_FILE: &str = "
### The devices file

A long device list can live in a file of its own. The configuration file names it with the
top-level key `devices_file`:

```toml
devices_file = \"devices.toml\"

[node]
# ...
```

The devices file holds `[devices.<id>]` tables and nothing else, with the keys described above;
any other key in it is an error. A relative path is relative to the directory of the
configuration file. The file is part of the configuration: `matter-rs validate` checks it with
the configuration file and reports its errors and warnings with the devices file's name, line
and column; its devices name the `[adapters.<id>]` tables of the configuration file and count
towards the endpoint limit (`node.max_endpoints`). A device id that both files define is an
error that names both places. A devices file that is named but cannot be read is an error; an
empty one is valid.

### Size of the bridge and Amazon Alexa

The devices of both files and their parts take endpoints: one for a single device, one per part
and one for itself for a composed device, one per part for a split device. Amazon Alexa limits their number: measured against an Echo Dot in December 2026, a bridge whose devices take 99
endpoints is commissioned, one with 107 is refused. The Echo gives up right after it has read the
list of endpoints, and the Alexa app shows a setup error (`GS013`). A configuration whose devices
take more than 99 endpoints is therefore valid but gets a warning from `matter-rs validate` and
in the log at every start.

To pair a large installation with Alexa, keep to 99 endpoints or fewer. Leaving devices out is
one way; the other is `layout = \"split\"` on composed devices (see below), which saves the
endpoint of the parent. Alexa shows only the name of a device, never a name for its parts: it
lists them below the device with ordinal names such as *fourth plug* or *fifth thermostat*.
Parts of a split device get their own names there. Alexa keeps the entries of devices that have
gone from the bridge (they stay in its list), so after a change of layout remove the bridge
from Alexa and pair it again for a clean list.

`matter-rs mqtt import-z2m` writes such a file from the device list of Zigbee2MQTT and only ever
appends to it, so the file can be edited by hand afterwards (see [the MQTT contract](mqtt.md)).

### Split devices

A device with several `parts` is composed by default: controllers see one bridged device with
one part per kind. With `layout = \"split\"` they see one bridged device per part instead, and
no device for the whole:

```toml
[devices.strip]
adapter = \"home\"
name = \"Kitchen strip\"
layout = \"split\"
parts = [
    { kind = \"on-off-plug-in-unit\", label = \"Left\" },
    { kind = \"on-off-plug-in-unit\", label = \"Right\", name = \"Coffee machine\" },
    { kind = \"temperature-sensor\" },
]
```

- **Names.** A part is named after the device and its `label`, separated by a space
  (`Kitchen strip Left`); a part without a label gets its position, counted from 1
  (`Kitchen strip 3`). A part with its own `name` is called that (`Coffee machine`). Matter
  allows 32 characters: a longer name keeps the label whole and shortens the device's name at
  the last space that leaves room for it, or within its first word when that alone is too long.
  Labels and names are shown as written; nothing is translated. A controller may rename a
  part; the bridge keeps that name across restarts, but does not pass it on to the source.
- **Identity.** Every part has its own `UniqueID`, derived from the device's id and the part's
  position in `parts`, and keeps it across restarts. The endpoint numbers stay those of the
  parts: switching the layout of a device keeps the numbers of its parts, and the number of the
  composed device stays reserved for it.
- **Reachability.** The parts share the device's adapter, `mapping` and reachability: when the
  source or the device becomes unavailable, all of its parts become unreachable together.
- **A layout switch is a new set of devices for controllers.** Switching a device from
  `composed` to `split` or back removes the devices controllers knew and adds others with new
  unique ids; rooms, names and automations a controller kept for the old ones do not carry
  over, and some controllers (Alexa) keep the old entries until the bridge is paired again.
  Nothing is migrated.

`matter-rs mqtt import-z2m --layout split` writes `layout = \"split\"` into the tables of the
devices with several parts it adds.
";

/// Writes the table of keys of an object schema.
fn write_key_table(validator: &Validator<'_>, section: &Value, out: &mut String) {
    let Some(properties) = section.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required = required_keys(section);
    out.push_str("| Key | Type | Default | Description |\n|---|---|---|---|\n");
    for (key, property) in properties {
        let resolved = validator.resolve(property);
        let default = if required.contains(&key.as_str()) {
            String::from("required")
        } else {
            property
                .get("default")
                .or_else(|| resolved.get("default"))
                .filter(|value| !value.is_null() && !value.is_object())
                .map_or_else(
                    || String::from("–"),
                    |value| format!("`{}`", toml_literal(value)),
                )
        };
        let description = description(property)
            .or_else(|| description(resolved))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "| `{key}` | {} | {default} | {} |",
            escape(&type_text(validator, property)),
            escape(&description)
        );
    }
}

/// Writes one subsection per variant of a tagged union (the adapter kinds), or the key table of
/// a plain table (the devices).
fn write_variants(validator: &Validator<'_>, name: &str, schema: &Value, out: &mut String) {
    let schema = validator.resolve(schema);
    let Some(branches) = schema.get("oneOf").and_then(Value::as_array) else {
        write_key_table(validator, schema, out);
        return;
    };
    if branches.is_empty() {
        out.push_str("No kind is available yet.\n");
        return;
    }
    for branch in branches {
        let branch = validator.resolve(branch);
        let kind = branch["properties"]["kind"]["const"]
            .as_str()
            .unwrap_or("?");
        let _ = writeln!(out, "### `{name}` of kind `\"{kind}\"`\n");
        if let Some(description) = description(branch) {
            let _ = writeln!(out, "{description}\n");
        }
        write_key_table(validator, branch, out);
        write_subtables(validator, branch, name, out);
        out.push('\n');
    }
}

/// The type of a key, with its constraints, for the reference table.
fn type_text(validator: &Validator<'_>, schema: &Value) -> String {
    let schema = validator.resolve(schema);
    for keyword in ["oneOf", "anyOf"] {
        if let Some(Value::Array(branches)) = schema.get(keyword) {
            let all_constant = branches
                .iter()
                .all(|branch| validator.resolve(branch).get("const").is_some());
            if all_constant {
                return validator.describe(schema);
            }
            let parts: Vec<String> = branches
                .iter()
                .map(|branch| type_text(validator, branch))
                .collect();
            return parts.join(", or ");
        }
    }
    let mut text = match schema.get("type").and_then(Value::as_str) {
        Some("integer") => String::from("integer"),
        Some("string") => String::from("string"),
        Some("boolean") => String::from("boolean"),
        Some("number") => String::from("number"),
        Some("array") => String::from("array"),
        // Tables and anything else are described in words.
        _ => return validator.describe(schema),
    };
    match (
        schema.get("minimum").and_then(Value::as_i64),
        schema.get("maximum").and_then(Value::as_i64),
    ) {
        (Some(minimum), Some(maximum)) => {
            let _ = write!(text, ", {minimum} to {maximum}");
        }
        (Some(minimum), None) => {
            let _ = write!(text, ", at least {minimum}");
        }
        (None, Some(maximum)) => {
            let _ = write!(text, ", at most {maximum}");
        }
        (None, None) => {}
    }
    match (
        schema.get("minLength").and_then(Value::as_u64),
        schema.get("maxLength").and_then(Value::as_u64),
    ) {
        (Some(minimum), Some(maximum)) => {
            let _ = write!(text, ", {minimum} to {maximum} characters");
        }
        (Some(1), None) => text.push_str(", not empty"),
        (Some(minimum), None) => {
            let _ = write!(text, ", at least {minimum} characters");
        }
        (None, Some(maximum)) => {
            let _ = write!(text, ", at most {maximum} characters");
        }
        (None, None) => {}
    }
    text
}

fn required_keys(schema: &Value) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The description of a schema with its lines joined, as one paragraph.
fn description(schema: &Value) -> Option<String> {
    let text = schema.get("description")?.as_str()?;
    Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// A JSON default written as TOML.
fn toml_literal(value: &Value) -> String {
    match value {
        Value::String(text) => format!("{text:?}"),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(toml_literal).collect();
            format!("[{}]", items.join(", "))
        }
        other => other.to_string(),
    }
}

/// Escapes a table cell.
fn escape(text: &str) -> String {
    text.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::reference_markdown;

    #[test]
    fn reference_documents_every_section_and_key() {
        let text = reference_markdown();
        for needle in [
            "## `[node]`",
            "## `[network]`",
            "## `[state]`",
            "## `[log]`",
            "## `[bridge]`",
            "## `[adapters.<id>]`",
            "## `[devices.<id>]`",
            "## Top-level keys",
            "| `devices_file` | string | – |",
            "| `adapter` | string, not empty | required |",
            "| `passcode` |",
            "| `discriminator` | integer, 0 to 4095 | required |",
            "| `port` | integer, 0 to 65535 | `5540` |",
            "| `level` | one of",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in\n{text}");
        }
    }

    #[test]
    fn reference_lists_the_kinds_of_the_build() {
        // Unit tests build the test adapter kind, so it shows up with its keys.
        let text = reference_markdown();
        assert!(text.contains("### `adapters` of kind `\"test\"`"), "{text}");
        assert!(text.contains("| `topic` | string | required |"), "{text}");
    }
}
