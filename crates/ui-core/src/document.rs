//! Changing a TOML file in place.
//!
//! The forms change the configuration file the user wrote, not a copy of its content: a value
//! is put, replaced or removed at its place in the document, and everything else (comments,
//! order, the way tables and values are written) stays as it is. This module is that
//! operation, on top of `toml_edit`, addressed by a [`Path`] of keys and array indices.
//!
//! What already exists keeps its form: a key of an inline table stays in the inline table, an
//! entry of an array of tables stays one. What is new is written the way the configuration
//! reference writes it: the entries of the top-level tables are tables with a header of
//! their own (`[devices.lamp]`), everything below is written inline.

use core::fmt;

use serde_json::{Map, Number, Value as Json};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, Value};

/// One step of a [`Path`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Step {
    /// A key of a table.
    Key(String),
    /// A position in an array, counted from 0.
    Index(usize),
}

/// The place of a value in a document: the keys and array positions that lead to it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Path(Vec<Step>);

impl Path {
    /// The path of the document itself.
    #[must_use]
    pub fn root() -> Self {
        Self::default()
    }

    /// A path of keys.
    #[must_use]
    pub fn keys(keys: &[&str]) -> Self {
        Self(
            keys.iter()
                .map(|key| Step::Key((*key).to_owned()))
                .collect(),
        )
    }

    /// This path, one key further.
    #[must_use]
    pub fn key(&self, key: &str) -> Self {
        let mut path = self.clone();
        path.0.push(Step::Key(key.to_owned()));
        path
    }

    /// This path, one array position further.
    #[must_use]
    pub fn index(&self, index: usize) -> Self {
        let mut path = self.clone();
        path.0.push(Step::Index(index));
        path
    }

    /// The steps.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.0
    }

    /// The path without its last step, and that step; `None` for the root.
    #[must_use]
    pub fn split_last(&self) -> Option<(Self, &Step)> {
        let (last, parent) = self.0.split_last()?;
        Some((Self(parent.to_vec()), last))
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, step) in self.0.iter().enumerate() {
            match step {
                Step::Key(key) if position == 0 => write!(f, "{key}")?,
                Step::Key(key) => write!(f, ".{key}")?,
                Step::Index(index) => write!(f, "[{index}]")?,
            }
        }
        Ok(())
    }
}

/// Why a document could not be changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchError {
    /// The text is not TOML.
    Syntax(String),
    /// Nothing is at the path, or at a step on the way to it.
    Missing(String),
    /// A step of the path does not fit what the document has there: a key into an array, an
    /// index into a table, or a step into a plain value.
    Mismatch(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "the file is not valid TOML: {message}"),
            Self::Missing(path) => write!(f, "the file has nothing at `{path}`"),
            Self::Mismatch(path) => write!(
                f,
                "`{path}` is not written in the file the way the form expects it"
            ),
        }
    }
}

impl core::error::Error for PatchError {}

/// Reads a TOML text as a document that can be changed in place.
///
/// # Errors
///
/// [`PatchError::Syntax`] when the text is not TOML.
pub fn parse(text: &str) -> Result<DocumentMut, PatchError> {
    text.parse::<DocumentMut>()
        .map_err(|error| PatchError::Syntax(error.message().to_owned()))
}

/// A table or an array of the document, whichever way it is written.
enum Container<'a> {
    /// A table; `inline` when it is written `{ ... }`, so that what goes into it is too.
    Table {
        table: &'a mut dyn TableLike,
        inline: bool,
    },
    /// An array of tables (`[[name]]`).
    Tables(&'a mut ArrayOfTables),
    /// An inline array.
    Values(&'a mut Array),
}

fn container_of_item(item: &mut Item) -> Option<Container<'_>> {
    match item {
        Item::Table(table) => Some(Container::Table {
            table,
            inline: false,
        }),
        Item::ArrayOfTables(tables) => Some(Container::Tables(tables)),
        Item::Value(value) => container_of_value(value),
        Item::None => None,
    }
}

fn container_of_value(value: &mut Value) -> Option<Container<'_>> {
    match value {
        Value::InlineTable(table) => Some(Container::Table {
            table,
            inline: true,
        }),
        Value::Array(values) => Some(Container::Values(values)),
        _ => None,
    }
}

/// How deep below the document a table still gets a header of its own when it is new:
/// `[devices.lamp]` does, `mapping` in it is written inline.
const HEADER_DEPTH: usize = 2;

/// A new, empty container for the key of a table. `depth` is the depth of the new container
/// below the document.
fn new_container(parent_inline: bool, depth: usize, array: bool) -> Item {
    if array {
        Item::Value(Value::Array(Array::new()))
    } else if !parent_inline && depth <= HEADER_DEPTH {
        let mut table = Table::new();
        // A table that only holds other tables has no header of its own: `[devices.lamp]`,
        // not `[devices]` before it.
        table.set_implicit(depth < HEADER_DEPTH);
        Item::Table(table)
    } else {
        Item::Value(Value::InlineTable(InlineTable::new()))
    }
}

/// Adds a key to a table. In an inline table the value that was the last one loses the space
/// that stood between it and the closing brace, so that the comma follows it directly.
fn insert_new(table: &mut dyn TableLike, inline: bool, key: &str, item: Item) {
    if inline && let Some((_, Item::Value(last))) = table.iter_mut().last() {
        let only_space = last
            .decor()
            .suffix()
            .and_then(toml_edit::RawString::as_str)
            .is_some_and(|suffix| suffix.trim().is_empty());
        if only_space {
            last.decor_mut().set_suffix("");
        }
    }
    table.insert(key, item);
}

/// Goes one step into a container. With `create`, a table key that is missing gets a new
/// container: an array when the step after it is an index, a table otherwise.
fn step_into<'a>(
    container: Container<'a>,
    step: &Step,
    next: Option<&Step>,
    depth: usize,
    create: bool,
    path: &Path,
) -> Result<Container<'a>, PatchError> {
    let missing = || PatchError::Missing(path.to_string());
    let mismatch = || PatchError::Mismatch(path.to_string());
    match (container, step) {
        (Container::Table { table, inline }, Step::Key(key)) => {
            if !table.contains_key(key) {
                if !create {
                    return Err(missing());
                }
                let array = matches!(next, Some(Step::Index(_)));
                insert_new(table, inline, key, new_container(inline, depth + 1, array));
            }
            let item = table.get_mut(key).ok_or_else(missing)?;
            container_of_item(item).ok_or_else(mismatch)
        }
        (Container::Tables(tables), Step::Index(index)) => {
            let table = tables.get_mut(*index).ok_or_else(missing)?;
            Ok(Container::Table {
                table,
                inline: false,
            })
        }
        (Container::Values(values), Step::Index(index)) => {
            let value = values.get_mut(*index).ok_or_else(missing)?;
            container_of_value(value).ok_or_else(mismatch)
        }
        _ => Err(mismatch()),
    }
}

/// The container at `path`. `after` is the step that will be taken into it: it decides what a
/// container that is created for the last step of `path` is.
fn container_at<'a>(
    document: &'a mut DocumentMut,
    path: &Path,
    after: Option<&Step>,
    create: bool,
) -> Result<Container<'a>, PatchError> {
    let mut container = Container::Table {
        table: document.as_table_mut(),
        inline: false,
    };
    let steps = path.steps();
    for (depth, step) in steps.iter().enumerate() {
        let next = steps.get(depth + 1).or(after);
        container = step_into(container, step, next, depth, create, path)?;
    }
    Ok(container)
}

/// Puts `new` in the place of `old` and keeps what was written around the old value: the
/// space before it and a comment after it.
fn replace_value(old: &mut Value, mut new: Value) {
    *new.decor_mut() = old.decor().clone();
    *old = new;
}

/// Puts `value` at `path`: replaces what is there, or adds it. The tables on the way are
/// created when they are missing; an array position must exist or be the one after the last.
///
/// # Errors
///
/// [`PatchError::Mismatch`] when the path does not fit the document, [`PatchError::Missing`]
/// for an array position past the end.
pub fn put(document: &mut DocumentMut, path: &Path, value: Value) -> Result<(), PatchError> {
    // A file without a single key may still have text: comments. They stay in front of what
    // is put into it.
    let leading = document
        .as_table()
        .is_empty()
        .then(|| document.trailing().as_str().map(str::to_owned))
        .flatten();
    put_value(document, path, value)?;
    if let Some(mut leading) = leading {
        if leading.trim().is_empty() {
            // Blank lines only: nothing to keep.
            document.set_trailing("");
            return Ok(());
        }
        if !leading.ends_with('\n') {
            leading.push('\n');
        }
        if !leading.ends_with("\n\n") {
            leading.push('\n');
        }
        if set_leading(document.as_table_mut(), &leading) {
            document.set_trailing("");
        }
    }
    Ok(())
}

/// Puts `text` in front of the first thing a table writes: its first key, or the header of
/// its first table. Returns whether there was one.
fn set_leading(table: &mut Table, text: &str) -> bool {
    let Some((mut key, item)) = table.iter_mut().next() else {
        return false;
    };
    match item {
        Item::Table(inner) if inner.is_implicit() => set_leading(inner, text),
        Item::Table(inner) => {
            inner.decor_mut().set_prefix(text);
            true
        }
        Item::ArrayOfTables(tables) => match tables.get_mut(0) {
            Some(first) => {
                first.decor_mut().set_prefix(text);
                true
            }
            None => false,
        },
        Item::Value(_) => {
            key.leaf_decor_mut().set_prefix(text);
            true
        }
        Item::None => false,
    }
}

fn put_value(document: &mut DocumentMut, path: &Path, value: Value) -> Result<(), PatchError> {
    let Some((parent, last)) = path.split_last() else {
        return Err(PatchError::Mismatch(String::from("the document")));
    };
    let depth = path.steps().len();
    let mismatch = || PatchError::Mismatch(path.to_string());
    let missing = || PatchError::Missing(path.to_string());
    let mut value = value;
    // The value is formatted by the place it is put into.
    value.decor_mut().clear();
    match (container_at(document, &parent, Some(last), true)?, last) {
        (Container::Table { table, inline }, Step::Key(key)) => {
            let with_header = !inline && depth <= HEADER_DEPTH && value.is_inline_table();
            let as_item = |value: Value| match value {
                Value::InlineTable(table) if with_header => Item::Table(table.into_table()),
                value => Item::Value(value),
            };
            match table.get_mut(key) {
                Some(Item::Value(old)) if !with_header => replace_value(old, value),
                Some(existing) => *existing = as_item(value),
                None => insert_new(table, inline, key, as_item(value)),
            }
            Ok(())
        }
        (Container::Tables(tables), Step::Index(index)) => {
            let Value::InlineTable(table) = value else {
                return Err(mismatch());
            };
            let table = table.into_table();
            let length = tables.len();
            match tables.get_mut(*index) {
                Some(existing) => *existing = table,
                None if *index == length => tables.push(table),
                None => return Err(missing()),
            }
            Ok(())
        }
        (Container::Values(values), Step::Index(index)) => {
            if *index < values.len() {
                values.replace(*index, value);
            } else if *index == values.len() {
                values.push(value);
            } else {
                return Err(missing());
            }
            Ok(())
        }
        _ => Err(mismatch()),
    }
}

/// Removes what is at `path`. Returns whether something was there. A table that becomes
/// empty stays: an empty table can mean something.
///
/// # Errors
///
/// [`PatchError::Mismatch`] when the path does not fit the document.
pub fn remove(document: &mut DocumentMut, path: &Path) -> Result<bool, PatchError> {
    let Some((parent, last)) = path.split_last() else {
        return Err(PatchError::Mismatch(String::from("the document")));
    };
    let container = match container_at(document, &parent, Some(last), false) {
        Ok(container) => container,
        Err(PatchError::Missing(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    match (container, last) {
        (Container::Table { table, .. }, Step::Key(key)) => Ok(table.remove(key).is_some()),
        (Container::Tables(tables), Step::Index(index)) => {
            let there = *index < tables.len();
            if there {
                tables.remove(*index);
            }
            Ok(there)
        }
        (Container::Values(values), Step::Index(index)) => {
            let there = *index < values.len();
            if there {
                values.remove(*index);
            }
            Ok(there)
        }
        _ => Err(PatchError::Mismatch(path.to_string())),
    }
}

/// The content of a document as a JSON value: tables are objects, date-times are strings.
/// This is what the forms read; they never change it.
#[must_use]
pub fn snapshot(document: &DocumentMut) -> Json {
    table_json(document.as_table())
}

fn table_json(table: &dyn TableLike) -> Json {
    Json::Object(
        table
            .iter()
            .filter(|(_, item)| !item.is_none())
            .map(|(key, item)| (key.to_owned(), item_json(item)))
            .collect::<Map<String, Json>>(),
    )
}

fn item_json(item: &Item) -> Json {
    match item {
        Item::None => Json::Null,
        Item::Value(value) => value_json(value),
        Item::Table(table) => table_json(table),
        Item::ArrayOfTables(tables) => {
            Json::Array(tables.iter().map(|table| table_json(table)).collect())
        }
    }
}

fn value_json(value: &Value) -> Json {
    match value {
        Value::String(text) => Json::String(text.value().clone()),
        Value::Integer(number) => Json::Number(Number::from(*number.value())),
        Value::Float(number) => Number::from_f64(*number.value())
            .map_or_else(|| Json::String(number.value().to_string()), Json::Number),
        Value::Boolean(flag) => Json::Bool(*flag.value()),
        Value::Datetime(time) => Json::String(time.value().to_string()),
        Value::Array(values) => Json::Array(values.iter().map(value_json).collect()),
        Value::InlineTable(table) => table_json(table),
    }
}

/// The value at `path` of a snapshot.
#[must_use]
pub fn at<'a>(snapshot: &'a Json, path: &Path) -> Option<&'a Json> {
    path.steps()
        .iter()
        .try_fold(snapshot, |value, step| match step {
            Step::Key(key) => value.as_object()?.get(key),
            Step::Index(index) => value.as_array()?.get(*index),
        })
}

/// A JSON value as a TOML value, written inline; `None` for a null, which TOML does not have.
#[must_use]
pub fn toml_value(json: &Json) -> Option<Value> {
    Some(match json {
        Json::Null => return None,
        Json::Bool(flag) => Value::from(*flag),
        Json::Number(number) => match number.as_i64() {
            Some(integer) => Value::from(integer),
            None => Value::from(number.as_f64()?),
        },
        Json::String(text) => Value::from(text.as_str()),
        Json::Array(values) => {
            let mut array = Array::new();
            for value in values {
                array.push(toml_value(value)?);
            }
            Value::Array(array)
        }
        Json::Object(members) => {
            let mut table = InlineTable::new();
            for (key, value) in members {
                table.insert(key, toml_value(value)?);
            }
            Value::InlineTable(table)
        }
    })
}

/// A TOML value from the text of one (`"text"`, `5`, `{ a = 1 }`, `[1, 2]`).
///
/// # Errors
///
/// [`PatchError::Syntax`] when the text is not one TOML value.
pub fn parse_value(text: &str) -> Result<Value, PatchError> {
    text.trim()
        .parse::<Value>()
        .map_err(|error| PatchError::Syntax(error.message().to_owned()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use toml_edit::Value;

    use super::{PatchError, Path, at, parse, parse_value, put, remove, snapshot, toml_value};

    const FILE: &str = r#"# The file's own comment.
[node]
discriminator = 3840 # as printed on the label
passcode = { env = "PASSCODE" }

# The broker at home.
[adapters.home]
kind = "mqtt"
url = "mqtt://broker:1883"

[devices.lamp]
kind = "dimmable-light"   # dimmable
adapter = "home"
mapping = { source = "hue/lamp" }

[devices.plug]
adapter = "home"

[devices.plug.mapping]
source = "zigbee2mqtt/plug"

[devices.plug.mapping.items.on-off]
status = "zigbee2mqtt/plug"

[[devices.plug.mapping.parts]]
events = { path = "/action" }

[[devices.plug.mapping.parts]]
events = { path = "/other" }
"#;

    fn value(text: &str) -> Value {
        parse_value(text).unwrap()
    }

    fn changed(change: impl FnOnce(&mut toml_edit::DocumentMut)) -> String {
        let mut document = parse(FILE).unwrap();
        change(&mut document);
        document.to_string()
    }

    #[test]
    fn a_value_is_replaced_in_place_and_keeps_its_comment() {
        let text = changed(|document| {
            put(
                document,
                &Path::keys(&["node", "discriminator"]),
                value("12"),
            )
            .unwrap();
            put(
                document,
                &Path::keys(&["devices", "lamp", "kind"]),
                value("\"on-off-light\""),
            )
            .unwrap();
        });
        assert_eq!(
            text,
            FILE.replace("3840 # as printed", "12 # as printed")
                .replace(
                    "\"dimmable-light\"   # dimmable",
                    "\"on-off-light\"   # dimmable"
                )
        );
    }

    #[test]
    fn a_new_key_goes_where_its_table_is_written() {
        let text = changed(|document| {
            // Into a table with a header.
            put(
                document,
                &Path::keys(&["adapters", "home", "username"]),
                value("\"bridge\""),
            )
            .unwrap();
            // Into an inline table.
            put(
                document,
                &Path::keys(&["devices", "lamp", "mapping", "prefix"]),
                value("\"a\""),
            )
            .unwrap();
            // Into an entry of an array of tables.
            put(
                document,
                &Path::keys(&["devices", "plug", "mapping", "parts"])
                    .index(1)
                    .key("label"),
                value("\"two\""),
            )
            .unwrap();
        });
        assert_eq!(
            text,
            FILE.replace(
                "url = \"mqtt://broker:1883\"\n",
                "url = \"mqtt://broker:1883\"\nusername = \"bridge\"\n"
            )
            .replace(
                "{ source = \"hue/lamp\" }",
                "{ source = \"hue/lamp\", prefix = \"a\" }"
            )
            .replace(
                "events = { path = \"/other\" }\n",
                "events = { path = \"/other\" }\nlabel = \"two\"\n"
            )
        );
    }

    #[test]
    fn a_new_entry_of_a_section_is_a_table_with_a_header_and_deeper_ones_are_inline() {
        let text = changed(|document| {
            put(
                document,
                &Path::keys(&["devices", "desk"]),
                value("{ adapter = \"home\", mapping = { source = \"hue/desk\" } }"),
            )
            .unwrap();
            put(
                document,
                &Path::keys(&["devices", "desk", "parts"]).index(0),
                value("{ kind = \"on-off-light\" }"),
            )
            .unwrap();
            // A section the file does not have yet.
            put(
                document,
                &Path::keys(&["bridge", "name"]),
                value("\"Home\""),
            )
            .unwrap();
        });
        let added = "\n[devices.desk]\nadapter = \"home\"\nmapping = { source = \"hue/desk\" }\n\
                     parts = [{ kind = \"on-off-light\" }]\n\n[bridge]\nname = \"Home\"\n";
        assert_eq!(text, format!("{FILE}{added}"));
    }

    #[test]
    fn the_comments_of_a_file_without_keys_stay_in_front() {
        for (file, path, new, expected) in [
            (
                "# Kept by hand.\n",
                Path::keys(&["devices", "lamp"]),
                "{ adapter = \"home\" }",
                "# Kept by hand.\n\n[devices.lamp]\nadapter = \"home\"\n",
            ),
            (
                "# Kept by hand.\n\n# Second thought.",
                Path::keys(&["devices_file"]),
                "\"devices.toml\"",
                "# Kept by hand.\n\n# Second thought.\n\ndevices_file = \"devices.toml\"\n",
            ),
            (
                "\n",
                Path::keys(&["bridge", "name"]),
                "\"Home\"",
                "[bridge]\nname = \"Home\"\n",
            ),
            (
                "",
                Path::keys(&["bridge", "name"]),
                "\"Home\"",
                "[bridge]\nname = \"Home\"\n",
            ),
        ] {
            let mut document = parse(file).unwrap();
            put(&mut document, &path, value(new)).unwrap();
            assert_eq!(document.to_string(), expected, "{file:?}");
            // What comes next goes behind it, as in any file.
            put(&mut document, &Path::keys(&["later", "key"]), value("1")).unwrap();
            assert!(document.to_string().starts_with(expected), "{file:?}");
        }
    }

    #[test]
    fn removing_takes_the_value_and_what_is_below_it_and_nothing_else() {
        let text = changed(|document| {
            assert!(remove(document, &Path::keys(&["devices", "plug"])).unwrap());
            assert!(remove(document, &Path::keys(&["node", "passcode"])).unwrap());
            assert!(!remove(document, &Path::keys(&["devices", "nothing", "kind"])).unwrap());
            assert!(!remove(document, &Path::keys(&["node", "nothing"])).unwrap());
        });
        let end = FILE.find("\n[devices.plug]").unwrap();
        assert_eq!(
            text,
            FILE[..end].replace("passcode = { env = \"PASSCODE\" }\n", "")
        );

        let text = changed(|document| {
            let parts = Path::keys(&["devices", "plug", "mapping", "parts"]);
            assert!(remove(document, &parts.index(0)).unwrap());
            assert!(!remove(document, &parts.index(5)).unwrap());
        });
        assert_eq!(
            text,
            FILE.replace(
                "[[devices.plug.mapping.parts]]\nevents = { path = \"/action\" }\n\n",
                ""
            )
        );
    }

    #[test]
    fn a_path_that_does_not_fit_the_file_is_refused_without_a_change() {
        let mut document = parse(FILE).unwrap();
        for path in [
            Path::root(),
            Path::keys(&["node", "discriminator", "deeper"]),
            Path::keys(&["node"]).index(0),
            Path::keys(&["devices", "plug", "mapping", "parts", "key"]),
        ] {
            let error = put(&mut document, &path, value("1")).unwrap_err();
            assert!(matches!(error, PatchError::Mismatch(_)), "{path}: {error}");
            assert!(remove(&mut document, &path).is_err(), "{path}");
        }
        let past = Path::keys(&["devices", "plug", "mapping", "parts"]).index(7);
        assert_eq!(
            put(&mut document, &past, value("{ a = 1 }")),
            Err(PatchError::Missing(past.to_string()))
        );
        assert_eq!(document.to_string(), FILE);
        assert!(matches!(parse("a = "), Err(PatchError::Syntax(_))));
        assert_eq!(past.to_string(), "devices.plug.mapping.parts[7]");
    }

    #[test]
    fn the_snapshot_is_the_content_in_the_order_of_the_file() {
        let document = parse(FILE).unwrap();
        let snapshot = snapshot(&document);
        assert_eq!(
            at(&snapshot, &Path::keys(&["devices", "plug"])),
            Some(&json!({
                "adapter": "home",
                "mapping": {
                    "source": "zigbee2mqtt/plug",
                    "items": { "on-off": { "status": "zigbee2mqtt/plug" } },
                    "parts": [
                        { "events": { "path": "/action" } },
                        { "events": { "path": "/other" } }
                    ]
                }
            }))
        );
        let sections: Vec<&String> = snapshot.as_object().unwrap().keys().collect();
        assert_eq!(sections, ["node", "adapters", "devices"]);
        assert_eq!(at(&snapshot, &Path::keys(&["node", "nothing"])), None);
        assert_eq!(at(&snapshot, &Path::keys(&["node"]).index(0)), None);
    }

    #[test]
    fn json_values_become_toml_values() {
        let value = toml_value(&json!({ "a": [1, 2.5, "x"], "b": { "c": true } })).unwrap();
        assert_eq!(
            value.to_string(),
            r#"{ a = [1, 2.5, "x"], b = { c = true } }"#
        );
        assert!(toml_value(&json!(null)).is_none());
        assert!(toml_value(&json!([null])).is_none());
        assert!(parse_value("not toml").is_err());
    }
}
