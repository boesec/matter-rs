//! An imported device as the text of its `[devices.<id>]` table, with a comment that says what
//! was mapped and what was not.
//!
//! The text is written by hand rather than through a TOML serializer: the file is meant to be
//! read and edited, so every table has the same plain layout and the comments sit where they
//! belong.

use core::fmt::Write as _;
use std::collections::BTreeMap;

use matter_rs_bridge::Layout;
use serde_json::Value as Json;

use super::info::AvailabilitySetting;
use super::map::{ImportedDevice, list, printable};
use crate::attributes;
use crate::mapping::{AvailabilityMapping, EventsMapping, ItemMapping, QueryMapping};

/// The first lines of a devices file the import creates; the last ones depend on whether
/// `Zigbee2MQTT` publishes the availability of its devices.
#[must_use]
pub fn file_header(availability: AvailabilitySetting) -> String {
    let mut out = String::from(
        "\
# Devices imported from Zigbee2MQTT by `matter-rs mqtt import-z2m`.
#
# This file is yours to edit: a later import only appends the tables of devices that are not
# here yet and never changes or removes a line. Devices that have gone from Zigbee2MQTT, and
# tables that differ from what Zigbee2MQTT exposes now, are only reported by the import.
#
",
    );
    out.push_str(match availability {
        AvailabilitySetting::Enabled => {
            "\
# A device is reachable while Zigbee2MQTT says `online` on its `bridge/state` topic
# (`source_availability`) and on the device's `availability` topic (`availability`).
# Zigbee2MQTT publishes the latter because its availability feature was on at the import.
"
        }
        AvailabilitySetting::Disabled => {
            "\
# A device is reachable while Zigbee2MQTT says `online` on its `bridge/state` topic
# (`source_availability`). Zigbee2MQTT's availability feature was off at the import, so the
# tables have no `availability` line; with the feature switched on, add one as the import
# writes it for a Zigbee2MQTT that has it.
"
        }
        AvailabilitySetting::Unknown => {
            "\
# A device is reachable while Zigbee2MQTT says `online` on its `bridge/state` topic
# (`source_availability`) and on the device's `availability` topic (`availability`).
# Zigbee2MQTT publishes the latter only with its availability feature switched on, and the
# import could not read that setting. If it is off, every device stays unreachable: switch
# the feature on, or remove the `availability` line of the tables.
"
        }
    });
    out
}

/// The table of one device, with its comment; ends with a newline.
#[must_use]
pub fn render_device(device: &ImportedDevice, adapter: &str) -> String {
    let mut out = String::new();
    let id = &device.id;

    let mut title = format!(
        "{} ({})",
        printable(&device.friendly_name, 80),
        device.ieee_address
    );
    if !device.model.is_empty() {
        let _ = write!(title, ": {}", device.model);
    }
    comment(&mut out, &title);
    let sources: Vec<String> = device
        .parts
        .iter()
        .map(|part| {
            let label = part
                .label
                .as_deref()
                .map(|label| format!(" \"{}\"", printable(label, 32)))
                .unwrap_or_default();
            format!("{}{label} -> {}", part.from, part.kind.name())
        })
        .collect();
    comment(&mut out, &format!("Mapped: {}.", sources.join("; ")));
    if !device.not_mapped.is_empty() {
        let names: Vec<String> = device
            .not_mapped
            .iter()
            .map(|name| printable(name, 40))
            .collect();
        comment(&mut out, &format!("Not mapped: {}.", list(&names, 24)));
    }
    for note in &device.notes {
        comment(&mut out, note);
    }
    if let Some(relay) = &device.relay {
        comment(
            &mut out,
            "The `switch` is left out: it is the relay of the room thermostat, which drives it \
             itself. To bridge it anyway, add `{ kind = \"on-off-plug-in-unit\" }` to `parts` (a \
             table with `kind` gets `parts` instead, and its items go into a \
             `[[devices.<id>.mapping.parts]]` block) and give the new part a block of its own \
             with this line:",
        );
        // Not wrapped: the line is meant to be copied. Its strings are escaped.
        let _ = writeln!(out, "#   {}", relay_line(relay));
    }

    let _ = writeln!(out, "[devices.{id}]");
    if let [part] = device.parts.as_slice() {
        let _ = writeln!(out, "kind = {}", string(part.kind.name()));
    } else {
        out.push_str("parts = [\n");
        for part in &device.parts {
            let _ = write!(out, "    {{ kind = {}", string(part.kind.name()));
            if let Some(label) = &part.label {
                let _ = write!(out, ", label = {}", string(label));
            }
            out.push_str(" },\n");
        }
        out.push_str("]\n");
        if device.layout != Layout::Composed {
            let _ = writeln!(out, "layout = {}", string(device.layout.name()));
        }
    }
    let _ = writeln!(out, "adapter = {}", string(adapter));
    let _ = writeln!(out, "name = {}", string(&device.name));

    let _ = writeln!(out, "\n[devices.{id}.mapping]");
    let _ = writeln!(out, "source = {}", string(&device.mapping.source));
    for (name, availability) in [
        ("source_availability", &device.mapping.source_availability),
        ("availability", &device.mapping.availability),
    ] {
        if let Some(availability) = availability {
            let _ = writeln!(out, "{name} = {}", availability_table(availability));
        }
    }
    if let Some(query) = &device.mapping.query {
        let _ = writeln!(out, "query = {}", query_table(query));
    }
    items(
        &mut out,
        &format!("devices.{id}.mapping.items"),
        &device.mapping.items,
    );
    if let Some(table) = &device.mapping.events {
        events(&mut out, &format!("devices.{id}.mapping.events"), table);
    }
    for part in &device.mapping.parts {
        let _ = writeln!(out, "\n[[devices.{id}.mapping.parts]]");
        items(
            &mut out,
            &format!("devices.{id}.mapping.parts.items"),
            &part.items,
        );
        if let Some(table) = &part.events {
            events(
                &mut out,
                &format!("devices.{id}.mapping.parts.events"),
                table,
            );
        }
    }
    out
}

/// The events table of a button below `header`: where its action value is, and which values
/// are which events.
fn events(out: &mut String, header: &str, events: &EventsMapping) {
    let _ = writeln!(out, "\n[{header}]");
    if let Some(item) = &events.item {
        let _ = writeln!(out, "item = {}", string(item));
    }
    if let Some(status) = &events.status {
        let _ = writeln!(out, "status = {}", string(status));
    }
    if let Some(path) = &events.path {
        let _ = writeln!(out, "path = {}", string(path));
    }
    let entries: Vec<String> = events
        .map
        .iter()
        .map(|(action, event)| format!("{} = {}", key(action), string(event)))
        .collect();
    let _ = writeln!(out, "map = {{ {} }}", entries.join(", "));
}

/// The item tables below `header`, in the order of the contract's attribute table.
fn items(out: &mut String, header: &str, items: &BTreeMap<String, ItemMapping>) {
    let known = attributes::ALL.iter().map(|attribute| attribute.name);
    let others = items
        .keys()
        .map(String::as_str)
        .filter(|name| attributes::by_name(name).is_none());
    for name in known.chain(others) {
        let Some(item) = items.get(name) else {
            continue;
        };
        let _ = writeln!(out, "\n[{header}.{}]", key(name));
        if let Some(status) = &item.status {
            let _ = writeln!(out, "status = {}", string(status));
        }
        if let Some(set) = &item.set {
            let _ = writeln!(out, "set = {}", string(set));
        }
        if let Some(path) = &item.path {
            let _ = writeln!(out, "path = {}", string(path));
        }
        if let Some(map) = &item.map {
            let entries: Vec<String> = map
                .iter()
                .map(|(text, value)| format!("{} = {}", string(text), scalar(value)))
                .collect();
            let _ = writeln!(out, "map = {{ {} }}", entries.join(", "));
        }
        if let Some(factor) = item.factor {
            let _ = writeln!(out, "factor = {}", number(factor));
        }
        if let Some([min, max]) = item.scale {
            let _ = writeln!(out, "scale = [{}, {}]", number(min), number(max));
        }
        if item.invert {
            out.push_str("invert = true\n");
        }
        if let Some(value) = &item.value {
            let _ = writeln!(out, "value = {}", scalar(value));
        }
    }
}

/// The `on-off` item of a relay that is left out, as the line of a part's block that adds it.
pub(super) fn relay_line(item: &ItemMapping) -> String {
    let mut fields = Vec::new();
    for (name, value) in [
        ("status", &item.status),
        ("set", &item.set),
        ("path", &item.path),
    ] {
        if let Some(value) = value {
            fields.push(format!("{name} = {}", string(value)));
        }
    }
    if let Some(map) = &item.map {
        let entries: Vec<String> = map
            .iter()
            .map(|(text, value)| format!("{} = {}", string(text), scalar(value)))
            .collect();
        fields.push(format!("map = {{ {} }}", entries.join(", ")));
    }
    format!("items.on-off = {{ {} }}", fields.join(", "))
}

/// An availability topic as an inline table, on one line.
pub(super) fn availability_table(availability: &AvailabilityMapping) -> String {
    let mut out = format!("{{ topic = {}", string(&availability.topic));
    if let Some(path) = &availability.path {
        let _ = write!(out, ", path = {}", string(path));
    }
    let entries: Vec<String> = availability
        .map
        .iter()
        .map(|(text, available)| format!("{} = {available}", key(text)))
        .collect();
    let _ = write!(out, ", map = {{ {} }} }}", entries.join(", "));
    out
}

/// A state query as an inline table, on one line. The payload is JSON, so it is written as a
/// literal string where TOML allows that: its quotes then stand as they are.
pub(super) fn query_table(query: &QueryMapping) -> String {
    let literal = !query.payload.contains('\'') && !query.payload.chars().any(char::is_control);
    let payload = if literal {
        format!("'{}'", query.payload)
    } else {
        string(&query.payload)
    };
    format!(
        "{{ topic = {}, payload = {payload} }}",
        string(&query.topic)
    )
}

/// A comment line; long text is wrapped at word boundaries.
fn comment(out: &mut String, text: &str) {
    const WIDTH: usize = 96;
    let mut line = String::new();
    for word in text.split_whitespace() {
        // Whatever the device list contains, a comment holds no control character.
        let word: String = word.chars().filter(|c| !c.is_control()).collect();
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > WIDTH {
            let _ = writeln!(out, "# {line}");
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() {
        let _ = writeln!(out, "# {line}");
    }
}

/// A key of a table header: bare when TOML allows it, quoted otherwise.
fn key(name: &str) -> String {
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        name.to_owned()
    } else {
        string(name)
    }
}

/// A TOML basic string.
fn string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A TOML number: an integer when the value is whole.
fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        format!("{value:.0}")
    } else if value.is_finite() {
        // Rust's shortest form has a digit on both sides of the point or an exponent, which
        // is how TOML writes a float.
        format!("{value:?}")
    } else {
        // Never produced: the import checks every number it takes from the device list.
        String::from("0")
    }
}

/// A JSON scalar as a TOML value. The import only produces booleans, numbers and the words
/// of a choice here.
fn scalar(value: &Json) -> String {
    match value {
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number_value) => number_value
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| number_value.as_f64().map(number))
            .unwrap_or_else(|| String::from("0")),
        Json::String(text) => string(text),
        other => string(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{comment, number, string};

    #[test]
    fn strings_are_escaped_for_toml() {
        let text = "a \"b\" \\ c\n\u{1}\u{7f} ä";
        let rendered = format!("x = {}", string(text));
        let table: toml::Table = rendered.parse().expect("valid TOML");
        assert_eq!(table["x"].as_str(), Some(text));
    }

    #[test]
    fn numbers_are_valid_toml() {
        for value in [0.0, 1.0, 254.0, -3.0, 0.5, 65536.0, 1e21, 1.5e-9, -2.25] {
            let rendered = format!("x = {}", number(value));
            let table: toml::Table = rendered
                .parse()
                .unwrap_or_else(|error| panic!("{rendered}: {error}"));
            let read = table["x"]
                .as_float()
                .or_else(|| table["x"].as_integer().map(|n| n as f64))
                .unwrap();
            assert!((read - value).abs() <= value.abs() * 1e-12, "{rendered}");
        }
    }

    #[test]
    fn comments_wrap_and_drop_control_characters() {
        let mut out = String::new();
        let text = format!("{} end\u{0}\u{1b}", "word ".repeat(40));
        comment(&mut out, &text);
        assert!(out.lines().count() > 1);
        for line in out.lines() {
            assert!(line.starts_with("# "));
            assert!(line.chars().count() <= 98, "{line}");
            assert!(!line.chars().any(char::is_control));
        }
        let _: toml::Table = out.parse().expect("comments are valid TOML");
    }
}
