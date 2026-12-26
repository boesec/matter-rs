//! The forms for adapters, devices and mappings.
//!
//! A form is generated from the schema the service hands out ([`Schemas`]) and from the file
//! as it is: for every key the schema allows, a [`Field`] says what it is, what the file has
//! there and how it is edited. Nothing about a single key is written into this module or into
//! the browser application, so a key a later service adds shows up without a change to the UI.
//!
//! An [`Edit`] is what a control of the form does. [`apply`] carries it out on the text of the
//! file, in place, so that everything the edit does not touch stays as the user wrote it.

use core::fmt;
use std::collections::BTreeMap;

use serde_json::Value as Json;
use toml_edit::{InlineTable, Value};

use crate::api::{Document, Failure, File};
use crate::document::{self, PatchError, Path, Step};
use crate::schema::{Additional, Node, Schemas, Shape};

/// A schema that allows anything, for places where the service's schemas say nothing.
static ANYTHING: Json = Json::Bool(true);

/// A section of the configuration that has a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// The adapter instances, `[adapters.<id>]`.
    Adapters,
    /// The bridged devices with their mappings, `[devices.<id>]`.
    Devices,
}

impl Section {
    /// The key of the section's table.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Adapters => "adapters",
            Self::Devices => "devices",
        }
    }

    /// What one entry of the section is called.
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Adapters => "adapter",
            Self::Devices => "device",
        }
    }

    /// The path of the section's table.
    #[must_use]
    pub fn path(self) -> Path {
        Path::keys(&[self.key()])
    }
}

/// What the forms are generated from: the schemas of the service, and the adapter instances
/// of the configuration file with their kinds, which decide the schema of a device's mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    schemas: Schemas,
    adapter_kinds: BTreeMap<String, String>,
}

impl Context {
    /// The context for the schemas of the service and the text of its configuration file. A
    /// text that is not TOML has no adapters.
    #[must_use]
    pub fn new(schemas: Schemas, configuration: &str) -> Self {
        Self {
            schemas,
            adapter_kinds: adapter_kinds(configuration),
        }
    }

    /// Takes the adapter instances from another text of the configuration file: the file as
    /// it is being edited. A text that is not TOML has no adapters.
    pub fn set_configuration(&mut self, configuration: &str) {
        self.adapter_kinds = adapter_kinds(configuration);
    }

    /// The ids of the adapter instances of the configuration file.
    #[must_use]
    pub fn adapters(&self) -> Vec<&str> {
        self.adapter_kinds.keys().map(String::as_str).collect()
    }

    /// The schema of a table that the configuration's schema leaves open because its keys
    /// depend on something else in the file: the `mapping` of a device, whose schema is that
    /// of its adapter's kind.
    fn schema_elsewhere(&self, path: &Path, snapshot: &Json) -> Option<Node<'_>> {
        let [Step::Key(section), Step::Key(_), Step::Key(key)] = path.steps() else {
            return None;
        };
        if section != Section::Devices.key() || key != "mapping" {
            return None;
        }
        let (device, _) = path.split_last()?;
        let adapter = document::at(snapshot, &device.key("adapter"))?.as_str()?;
        self.schemas.mapping(self.adapter_kinds.get(adapter)?)
    }

    /// The schema of the value at `path`. Choices on the way are decided by what the file has
    /// there; the node of the path itself may still be a choice.
    fn node_at(&self, snapshot: &Json, path: &Path) -> Option<Node<'_>> {
        let mut node = self.schemas.config();
        let mut walked = Path::root();
        for step in path.steps() {
            let settled = settle(node, document::at(snapshot, &walked))?;
            node = match (settled.shape(), step) {
                (
                    Shape::Object {
                        properties,
                        additional,
                    },
                    Step::Key(key),
                ) => match properties.iter().find(|property| property.name == key) {
                    Some(property) => property.node,
                    None => match additional {
                        Additional::Each(node) => node,
                        Additional::Any => Node::root(&ANYTHING),
                        Additional::None => return None,
                    },
                },
                (Shape::Array { items }, Step::Index(_)) => {
                    items.unwrap_or_else(|| Node::root(&ANYTHING))
                }
                (Shape::Any, _) => Node::root(&ANYTHING),
                _ => return None,
            };
            walked = match step {
                Step::Key(key) => walked.key(key),
                Step::Index(index) => walked.index(*index),
            };
            if let Some(elsewhere) = self.schema_elsewhere(&walked, snapshot) {
                node = elsewhere;
            }
        }
        Some(node)
    }
}

/// The adapter instances of a configuration text with their kinds.
fn adapter_kinds(configuration: &str) -> BTreeMap<String, String> {
    document::parse(configuration)
        .ok()
        .map(|document| document::snapshot(&document))
        .and_then(|snapshot| snapshot.get("adapters")?.as_object().cloned())
        .into_iter()
        .flatten()
        .filter_map(|(id, adapter)| Some((id, adapter.get("kind")?.as_str()?.to_owned())))
        .collect()
}

/// The file a section's forms edit, from what the service answered: the adapters are in the
/// configuration file; the devices are in the devices file when the configuration names one,
/// and in the configuration file otherwise.
///
/// `devices` is the answer to reading the devices file, `configuration` the configuration
/// file as it was read.
///
/// # Errors
///
/// The failure of reading the devices file, when it is another one than "there is none".
pub fn target(
    section: Section,
    configuration: Document,
    devices: Result<Document, Failure>,
) -> Result<(File, Document), Failure> {
    match (section, devices) {
        (Section::Adapters, _) => Ok((File::Config, configuration)),
        (Section::Devices, Ok(devices)) => Ok((File::Devices, devices)),
        (Section::Devices, Err(failure)) if failure.is_no_devices_file() => {
            Ok((File::Config, configuration))
        }
        (Section::Devices, Err(failure)) => Err(failure),
    }
}

/// The alternative of a choice that the value fits; the node itself when it is no choice.
/// `None` for a choice without a value, or with a value no alternative fits.
fn settle<'a>(node: Node<'a>, value: Option<&Json>) -> Option<Node<'a>> {
    match node.shape() {
        Shape::Choice { variants } => {
            let value = value?;
            variants.into_iter().find(|variant| fits(*variant, value))
        }
        _ => Some(node),
    }
}

/// Whether a value has the form a schema node describes, as far as it takes to tell the
/// alternatives of a choice apart. This is not a validation: the service validates.
fn fits(node: Node<'_>, value: &Json) -> bool {
    match (node.shape(), value) {
        (Shape::Any, _)
        | (Shape::Boolean, Json::Bool(_))
        | (Shape::Array { .. }, Json::Array(_))
        | (Shape::Number, Json::Number(_)) => true,
        (Shape::String { options }, Json::String(text)) => {
            options.is_empty() || options.contains(&text.as_str())
        }
        (Shape::Integer, Json::Number(number)) => number.is_i64() || number.is_u64(),
        (
            Shape::Object {
                properties,
                additional,
            },
            Json::Object(members),
        ) => {
            let required = properties
                .iter()
                .filter(|property| property.required)
                .all(|property| members.contains_key(property.name));
            // A property with a fixed value says which alternative a table is.
            let tags = properties.iter().all(|property| {
                match (property.node.constant(), members.get(property.name)) {
                    (Some(constant), Some(member)) => constant == member,
                    _ => true,
                }
            });
            let known = additional != Additional::None
                || members
                    .keys()
                    .all(|key| properties.iter().any(|property| property.name == key));
            required && tags && known
        }
        (Shape::Choice { variants }, value) => {
            variants.into_iter().any(|variant| fits(variant, value))
        }
        _ => false,
    }
}

/// What an alternative of a choice is called in the form.
fn variant_label(node: Node<'_>, position: usize) -> String {
    match node.shape() {
        Shape::String { .. } => String::from("text"),
        Shape::Integer | Shape::Number => String::from("number"),
        Shape::Boolean => String::from("true or false"),
        Shape::Array { .. } => String::from("list"),
        Shape::Object { properties, .. } => {
            let tag = properties.iter().find_map(|property| {
                property
                    .node
                    .constant()
                    .and_then(Json::as_str)
                    .map(str::to_owned)
            });
            let required: Vec<&str> = properties
                .iter()
                .filter(|property| property.required)
                .map(|property| property.name)
                .collect();
            match (tag, required.as_slice()) {
                (Some(tag), _) => tag,
                (None, [only]) => (*only).to_owned(),
                _ => format!("table {}", position + 1),
            }
        }
        Shape::Choice { .. } | Shape::Any => format!("option {}", position + 1),
    }
}

/// How the value of an [`Control::Input`] is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// A text.
    Text,
    /// A whole number.
    Integer,
    /// A number.
    Number,
    /// A TOML value, written as in the file (`"text"`, `5`, `{ a = 1 }`).
    Toml,
}

/// How a field is shown and edited.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// One line of text; empty when the file has no value.
    Input {
        /// How the text is read.
        kind: InputKind,
        /// What the file has, as text.
        value: String,
    },
    /// One of a fixed set of values.
    Select {
        /// What the file has.
        value: Option<String>,
        /// The values to choose from.
        options: Vec<String>,
    },
    /// A table: its fields, the keys of the schema first, then the other keys of the file.
    Group {
        /// The fields.
        fields: Vec<Field>,
        /// Whether the table takes keys the user names.
        open: bool,
    },
    /// An array: its items.
    List {
        /// The items, each at its position.
        items: Vec<Field>,
    },
    /// One of several alternatives.
    Choice {
        /// What the alternatives are called.
        variants: Vec<String>,
        /// The alternative the file's value is; `None` when the file has no value.
        selected: Option<usize>,
        /// The field of that alternative.
        inner: Option<Box<Field>>,
    },
    /// A table, an array or a choice the file does not have: it can be added.
    Absent,
    /// The file has a value here that is not what the schema describes. The form shows it and
    /// can remove it; changing it is for the text editor.
    Mismatch {
        /// The value as TOML text.
        value: String,
    },
}

/// One key of a form.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// Where the value is in the file.
    pub path: Path,
    /// The key, or the position of an array item counted from 1.
    pub label: String,
    /// What the schema says about the key.
    pub description: String,
    /// The limits and the default of the schema, in words.
    pub hint: String,
    /// Whether the schema demands the key.
    pub required: bool,
    /// Whether the file has a value.
    pub present: bool,
    /// Whether the user named the field: an entry of a table with free keys, or an array item.
    /// Such a field goes away as a whole when it is removed.
    pub entry: bool,
    /// How it is shown and edited.
    pub control: Control,
}

impl Field {
    /// Whether the form offers to remove the field's value as a whole: entries always, and
    /// optional tables, arrays and choices the file has. A plain optional value is removed by
    /// emptying it.
    #[must_use]
    pub fn removable(&self) -> bool {
        let plain = matches!(self.control, Control::Input { .. } | Control::Select { .. });
        self.entry || (self.present && !self.required && !plain)
    }

    /// The structure of the field without the plain values in it: which keys, items and
    /// alternatives there are, and which tables, arrays and choices the file has. Two forms
    /// with the same structure look the same except for what is typed or chosen in their
    /// plain fields, so a form need not be drawn again while it stays the same; drawing it
    /// again would take the cursor out of the field the user is in.
    #[must_use]
    pub fn structure(&self) -> String {
        let mut text = String::new();
        self.write_structure(&mut text);
        text
    }

    fn write_structure(&self, text: &mut String) {
        let plain = matches!(self.control, Control::Input { .. } | Control::Select { .. });
        // Whether a plain field has a value shows in the field itself.
        let present = !plain && self.present;
        text.push_str(&format!("{}:{}", self.path, u8::from(present)));
        match &self.control {
            Control::Input { kind, .. } => text.push_str(&format!("i{kind:?}")),
            Control::Select { options, .. } => text.push_str(&format!("s{}", options.join("|"))),
            Control::Group { fields, open } => {
                text.push_str(&format!("g{}(", u8::from(*open)));
                for field in fields {
                    field.write_structure(text);
                    text.push(',');
                }
                text.push(')');
            }
            Control::List { items } => {
                text.push_str("l(");
                for item in items {
                    item.write_structure(text);
                    text.push(',');
                }
                text.push(')');
            }
            Control::Choice {
                variants,
                selected,
                inner,
            } => {
                text.push_str(&format!("c{}{selected:?}(", variants.join("|")));
                if let Some(inner) = inner {
                    inner.write_structure(text);
                }
                text.push(')');
            }
            Control::Absent => text.push('a'),
            Control::Mismatch { .. } => text.push('m'),
        }
    }
}

/// What a control of a form does to the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Sets a plain value from what was typed or chosen; an empty text removes the key.
    Set {
        /// Where.
        path: Path,
        /// What was typed.
        text: String,
    },
    /// Removes a key, an entry or an array item, with everything in it.
    Remove {
        /// Where.
        path: Path,
    },
    /// Adds a table, an array or a choice the file does not have, with the keys the schema
    /// demands.
    Create {
        /// Where.
        path: Path,
    },
    /// Adds an entry to a table with free keys: an adapter, a device, an item of a mapping.
    AddEntry {
        /// The table.
        path: Path,
        /// The key of the new entry.
        key: String,
    },
    /// Adds an item to the end of an array.
    AddItem {
        /// The array.
        path: Path,
    },
    /// Replaces a value by another alternative of its choice.
    Choose {
        /// Where.
        path: Path,
        /// The position of the alternative.
        variant: usize,
    },
}

/// Why a form could not be shown or an edit not be carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormError {
    /// The file could not be read or changed.
    Patch(PatchError),
    /// What was typed is not a value the key takes.
    Input {
        /// The key.
        path: Path,
        /// What is wrong.
        message: String,
    },
    /// The schemas of the service have nothing for the path.
    NoSchema(Path),
}

impl fmt::Display for FormError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Patch(error) => error.fmt(f),
            Self::Input { path, message } => write!(f, "`{path}`: {message}"),
            Self::NoSchema(path) => write!(
                f,
                "the service's schema has nothing for `{path}`; use the text editor"
            ),
        }
    }
}

impl core::error::Error for FormError {}

impl From<PatchError> for FormError {
    fn from(error: PatchError) -> Self {
        Self::Patch(error)
    }
}

/// A JSON value as TOML text, as it would stand in the file.
fn toml_text(value: &Json) -> String {
    document::toml_value(value).map_or_else(String::new, |value| value.to_string())
}

/// The limits and the default of a node, in words.
fn hint(node: Node<'_>) -> String {
    let mut parts = Vec::new();
    if let Some(limits) = node.limits() {
        parts.push(limits);
    }
    if let Some(default) = node.default() {
        let text = match default {
            Json::String(text) => text.clone(),
            other => toml_text(other),
        };
        if !text.is_empty() {
            parts.push(format!("default {text}"));
        }
    }
    parts.join("; ")
}

/// Builds the field for `node` at `path`.
fn build(
    context: &Context,
    snapshot: &Json,
    node: Node<'_>,
    path: Path,
    label: String,
    required: bool,
    entry: bool,
) -> Field {
    let value = document::at(snapshot, &path);
    let control = control(context, snapshot, node, &path, value);
    Field {
        label,
        description: node.description(),
        hint: hint(node),
        required,
        present: value.is_some(),
        entry,
        control,
        path,
    }
}

fn control(
    context: &Context,
    snapshot: &Json,
    node: Node<'_>,
    path: &Path,
    value: Option<&Json>,
) -> Control {
    let mismatch = |value: &Json| Control::Mismatch {
        value: toml_text(value),
    };
    let input = |kind, value: String| Control::Input { kind, value };
    match (node.shape(), value) {
        (Shape::Choice { variants }, value) => {
            let selected =
                value.and_then(|value| variants.iter().position(|variant| fits(*variant, value)));
            match (value, selected) {
                (Some(value), None) => mismatch(value),
                _ => Control::Choice {
                    inner: selected.map(|position| {
                        Box::new(build(
                            context,
                            snapshot,
                            variants[position],
                            path.clone(),
                            String::new(),
                            true,
                            false,
                        ))
                    }),
                    variants: variants
                        .iter()
                        .enumerate()
                        .map(|(position, variant)| variant_label(*variant, position))
                        .collect(),
                    selected,
                },
            }
        }
        (Shape::String { options }, None) if !options.is_empty() => Control::Select {
            value: None,
            options: options.into_iter().map(str::to_owned).collect(),
        },
        (Shape::String { options }, Some(Json::String(text))) if !options.is_empty() => {
            let mut options: Vec<String> = options.into_iter().map(str::to_owned).collect();
            if !options.contains(text) {
                // Shown so that the form does not pretend the file says something else.
                options.push(text.clone());
            }
            Control::Select {
                value: Some(text.clone()),
                options,
            }
        }
        (Shape::Boolean, None | Some(Json::Bool(_))) => Control::Select {
            value: value.map(Json::to_string),
            options: vec![String::from("true"), String::from("false")],
        },
        (Shape::String { .. }, None) => input(InputKind::Text, String::new()),
        (Shape::String { .. }, Some(Json::String(text))) => input(InputKind::Text, text.clone()),
        (Shape::Integer, None) => input(InputKind::Integer, String::new()),
        (Shape::Integer, Some(Json::Number(number))) if number.is_i64() || number.is_u64() => {
            input(InputKind::Integer, number.to_string())
        }
        (Shape::Number, None) => input(InputKind::Number, String::new()),
        (Shape::Number, Some(Json::Number(number))) => input(InputKind::Number, number.to_string()),
        (Shape::Any, None) => input(InputKind::Toml, String::new()),
        (Shape::Any, Some(value)) => input(InputKind::Toml, toml_text(value)),
        (Shape::Object { .. } | Shape::Array { .. }, None) => Control::Absent,
        (
            Shape::Object {
                properties,
                additional,
            },
            Some(Json::Object(members)),
        ) => {
            let mut fields: Vec<Field> = properties
                .iter()
                .map(|property| {
                    let path = path.key(property.name);
                    let node = context
                        .schema_elsewhere(&path, snapshot)
                        .unwrap_or(property.node);
                    build(
                        context,
                        snapshot,
                        node,
                        path,
                        property.name.to_owned(),
                        property.required,
                        false,
                    )
                })
                .collect();
            for (key, member) in members {
                if properties.iter().any(|property| property.name == key) {
                    continue;
                }
                let path = path.key(key);
                fields.push(match additional {
                    Additional::Each(node) => {
                        build(context, snapshot, node, path, key.clone(), false, true)
                    }
                    Additional::Any => build(
                        context,
                        snapshot,
                        Node::root(&ANYTHING),
                        path,
                        key.clone(),
                        false,
                        true,
                    ),
                    // A key the schema does not know: shown, so that it can be removed.
                    Additional::None => Field {
                        path,
                        label: key.clone(),
                        description: String::from("The service does not know this key."),
                        hint: String::new(),
                        required: false,
                        present: true,
                        entry: true,
                        control: mismatch(member),
                    },
                });
            }
            Control::Group {
                fields,
                open: additional != Additional::None,
            }
        }
        (Shape::Array { items }, Some(Json::Array(values))) => Control::List {
            items: (0..values.len())
                .map(|position| {
                    build(
                        context,
                        snapshot,
                        items.unwrap_or_else(|| Node::root(&ANYTHING)),
                        path.index(position),
                        (position + 1).to_string(),
                        true,
                        true,
                    )
                })
                .collect(),
        },
        (_, Some(value)) => mismatch(value),
    }
}

/// The forms of a section: one field per entry of the section's table in `text`, in the
/// order of the file.
///
/// # Errors
///
/// [`FormError::Patch`] when the text is not TOML, [`FormError::NoSchema`] when the service's
/// schema has no such section.
pub fn entries(context: &Context, text: &str, section: Section) -> Result<Vec<Field>, FormError> {
    let document = document::parse(text)?;
    let snapshot = document::snapshot(&document);
    let path = section.path();
    let Some(Json::Object(members)) = document::at(&snapshot, &path) else {
        return Ok(Vec::new());
    };
    members
        .keys()
        .map(|id| {
            let path = path.key(id);
            let node = context
                .node_at(&snapshot, &path)
                .ok_or_else(|| FormError::NoSchema(path.clone()))?;
            Ok(build(
                context,
                &snapshot,
                node,
                path,
                id.clone(),
                false,
                true,
            ))
        })
        .collect()
}

/// A new value for `node` with what the schema demands: its default when it names one, else
/// the required keys of a table, an empty array, the first alternative of a choice, and for a
/// plain value the first allowed one, the lower limit, or nothing typed yet.
fn skeleton(node: Node<'_>) -> Value {
    if let Some(default) = node.default().and_then(document::toml_value) {
        return default;
    }
    match node.shape() {
        Shape::String { options } => Value::from(options.first().copied().unwrap_or("")),
        Shape::Integer => Value::from(node.minimum().and_then(Json::as_i64).unwrap_or(0)),
        Shape::Number => Value::from(node.minimum().and_then(Json::as_f64).unwrap_or(0.0)),
        Shape::Boolean => Value::from(false),
        Shape::Array { .. } => Value::Array(toml_edit::Array::new()),
        Shape::Object { properties, .. } => {
            let mut table = InlineTable::new();
            for property in properties.iter().filter(|property| property.required) {
                table.insert(property.name, skeleton(property.node));
            }
            Value::InlineTable(table)
        }
        Shape::Choice { variants } => variants
            .first()
            .map_or_else(|| Value::from(""), |variant| skeleton(*variant)),
        Shape::Any => Value::from(""),
    }
}

/// Reads what was typed as a value for `node`; `None` for an empty text, which means "no
/// value".
fn typed(node: Node<'_>, path: &Path, text: &str) -> Result<Option<Value>, FormError> {
    let refuse = |message: String| FormError::Input {
        path: path.clone(),
        message,
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let trimmed = text.trim();
    match node.shape() {
        Shape::String { options } if options.is_empty() => Ok(Some(Value::from(text))),
        Shape::String { options } => {
            if options.contains(&trimmed) {
                Ok(Some(Value::from(trimmed)))
            } else {
                Err(refuse(format!("must be one of: {}", options.join(", "))))
            }
        }
        Shape::Integer => trimmed
            .parse::<i64>()
            .map(|number| Some(Value::from(number)))
            .map_err(|_| refuse(format!("`{trimmed}` is not a whole number"))),
        Shape::Number => match trimmed.parse::<f64>() {
            Ok(number) if number.is_finite() => Ok(Some(Value::from(number))),
            _ => Err(refuse(format!("`{trimmed}` is not a number"))),
        },
        Shape::Boolean => match trimmed {
            "true" => Ok(Some(Value::from(true))),
            "false" => Ok(Some(Value::from(false))),
            _ => Err(refuse(String::from("must be true or false"))),
        },
        Shape::Any => document::parse_value(trimmed).map(Some).map_err(|_| {
            refuse(format!(
                "`{trimmed}` is not a TOML value; a text is written in quotes"
            ))
        }),
        Shape::Object { .. } | Shape::Array { .. } | Shape::Choice { .. } => Err(refuse(
            String::from("takes a table or a list, not one value"),
        )),
    }
}

/// Carries out an edit on the text of a file and returns the new text. Everything the edit
/// does not touch is returned as it was.
///
/// # Errors
///
/// [`FormError::Patch`] when the text is not TOML or the edit does not fit it,
/// [`FormError::Input`] when what was typed is not a value for the key,
/// [`FormError::NoSchema`] when the service's schema has nothing for the path.
pub fn apply(context: &Context, text: &str, edit: &Edit) -> Result<String, FormError> {
    let mut document = document::parse(text)?;
    let snapshot = document::snapshot(&document);
    let node_at = |path: &Path| {
        context
            .node_at(&snapshot, path)
            .ok_or_else(|| FormError::NoSchema(path.clone()))
    };
    match edit {
        Edit::Set { path, text } => {
            // Of a choice, the alternative the file has is the one that is typed into.
            let node = settle(node_at(path)?, document::at(&snapshot, path))
                .ok_or_else(|| FormError::NoSchema(path.clone()))?;
            match typed(node, path, text)? {
                Some(value) => document::put(&mut document, path, value)?,
                None => {
                    document::remove(&mut document, path)?;
                }
            }
        }
        Edit::Remove { path } => {
            document::remove(&mut document, path)?;
        }
        Edit::Create { path } => {
            let value = skeleton(node_at(path)?);
            document::put(&mut document, path, value)?;
        }
        Edit::AddEntry { path, key } => {
            let key = key.trim();
            let refuse = |message: &str| FormError::Input {
                path: path.clone(),
                message: message.to_owned(),
            };
            if key.is_empty() {
                return Err(refuse("the new entry needs a name"));
            }
            let entry = path.key(key);
            if document::at(&snapshot, &entry).is_some() {
                return Err(refuse(&format!("`{key}` is already there")));
            }
            let value = skeleton(node_at(&entry)?);
            document::put(&mut document, &entry, value)?;
        }
        Edit::AddItem { path } => {
            let length = document::at(&snapshot, path)
                .and_then(Json::as_array)
                .map_or(0, Vec::len);
            let item = path.index(length);
            // The array's own node decides the items, also while the array does not exist.
            let node = match node_at(path)?.shape() {
                Shape::Array { items } => items.unwrap_or_else(|| Node::root(&ANYTHING)),
                _ => return Err(FormError::NoSchema(item)),
            };
            document::put(&mut document, &item, skeleton(node))?;
        }
        Edit::Choose { path, variant } => {
            let Shape::Choice { variants } = node_at(path)?.shape() else {
                return Err(FormError::NoSchema(path.clone()));
            };
            let chosen = variants
                .get(*variant)
                .ok_or_else(|| FormError::NoSchema(path.clone()))?;
            document::put(&mut document, path, skeleton(*chosen))?;
        }
    }
    Ok(document.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Context, Control, Edit, Field, FormError, InputKind, Section, apply, entries};
    use crate::document::Path;
    use crate::schema::Schemas;

    fn schemas() -> Schemas {
        serde_json::from_value(json!({
            "config": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "adapters": { "type": "object", "additionalProperties": { "$ref": "#/$defs/Adapter" } },
                    "devices": { "type": "object", "additionalProperties": { "$ref": "#/$defs/Device" } }
                },
                "$defs": {
                    "Adapter": { "oneOf": [ {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "url"],
                        "properties": {
                            "kind": { "type": "string", "const": "mqtt" },
                            "url": { "type": "string", "minLength": 1, "description": "Broker URL." },
                            "password": { "$ref": "#/$defs/Secret", "description": "The password." },
                            "keep_alive": { "type": "integer", "minimum": 0, "maximum": 65535, "default": 30 },
                            "json": { "type": "boolean", "default": true },
                            "reconnect": { "$ref": "#/$defs/Reconnect" }
                        }
                    } ] },
                    "Secret": { "anyOf": [
                        { "type": "string" },
                        { "type": "object", "additionalProperties": false, "required": ["env"],
                          "properties": { "env": { "type": "string" } } },
                        { "type": "object", "additionalProperties": false, "required": ["file"],
                          "properties": { "file": { "type": "string" } } }
                    ] },
                    "Reconnect": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": { "factor": { "type": "number", "minimum": 1.5 } }
                    },
                    "Device": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["adapter", "mapping"],
                        "properties": {
                            "kind": { "type": "string" },
                            "adapter": { "type": "string" },
                            "parts": { "type": "array", "items": { "$ref": "#/$defs/Part" } },
                            "mapping": { "type": "object", "additionalProperties": true }
                        }
                    },
                    "Part": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind"],
                        "properties": { "kind": { "type": "string" }, "label": { "type": "string" } }
                    }
                }
            },
            "mappings": { "mqtt": {
                "type": "object",
                "additionalProperties": false,
                "required": ["source"],
                "properties": {
                    "source": { "type": "string", "description": "Where the device is." },
                    "qos": { "enum": ["at-most-once", "at-least-once"] },
                    "items": { "type": "object", "additionalProperties": { "$ref": "#/$defs/Item" } }
                },
                "$defs": { "Item": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "status": { "type": "string" },
                        "map": { "type": "object", "additionalProperties": true }
                    }
                } }
            } }
        }))
        .unwrap()
    }

    const FILE: &str = r#"# Managed by hand.
[adapters.home]
kind = "mqtt"
url = "mqtt://broker" # the broker
password = "<redacted>"

# The lamp on the desk.
[devices.lamp]
kind = "dimmable-light"
adapter = "home"
mapping = { source = "hue/lamp" }
"#;

    fn context() -> Context {
        Context::new(schemas(), FILE)
    }

    fn keys(path: &[&str]) -> Path {
        Path::keys(path)
    }

    fn set(path: &[&str], text: &str) -> Edit {
        Edit::Set {
            path: keys(path),
            text: text.to_owned(),
        }
    }

    fn fields(field: &Field) -> &[Field] {
        match &field.control {
            Control::Group { fields, .. } => fields,
            other => panic!("{}: a group, not {other:?}", field.path),
        }
    }

    fn field<'a>(parent: &'a Field, label: &str) -> &'a Field {
        fields(parent)
            .iter()
            .find(|field| field.label == label)
            .unwrap_or_else(|| panic!("{}: no field `{label}`", parent.path))
    }

    fn labels(parent: &Field) -> Vec<&str> {
        fields(parent)
            .iter()
            .map(|field| field.label.as_str())
            .collect()
    }

    #[test]
    fn a_form_has_the_keys_of_the_schema_with_what_the_file_has() {
        let adapters = entries(&context(), FILE, Section::Adapters).unwrap();
        assert_eq!(adapters.len(), 1);
        let home = &adapters[0];
        assert_eq!(
            (home.label.as_str(), home.entry, home.removable()),
            ("home", true, true)
        );
        assert_eq!(
            labels(home),
            ["kind", "url", "password", "keep_alive", "json", "reconnect"]
        );

        let url = field(home, "url");
        assert_eq!(url.description, "Broker URL.");
        assert_eq!(url.hint, "at least 1 character");
        assert!(url.required && url.present && !url.removable());
        assert_eq!(
            url.control,
            Control::Input {
                kind: InputKind::Text,
                value: String::from("mqtt://broker")
            }
        );
        assert_eq!(
            field(home, "kind").control,
            Control::Select {
                value: Some(String::from("mqtt")),
                options: vec![String::from("mqtt")]
            }
        );
        let keep_alive = field(home, "keep_alive");
        assert_eq!(keep_alive.hint, "0 to 65535; default 30");
        assert!(!keep_alive.present);
        assert_eq!(
            keep_alive.control,
            Control::Input {
                kind: InputKind::Integer,
                value: String::new()
            }
        );
        assert_eq!(
            field(home, "json").control,
            Control::Select {
                value: None,
                options: vec![String::from("true"), String::from("false")]
            }
        );
        assert_eq!(field(home, "reconnect").control, Control::Absent);

        // The alternatives of a secret, and the one the file has.
        let Control::Choice {
            variants,
            selected,
            inner,
        } = &field(home, "password").control
        else {
            panic!("a choice");
        };
        assert_eq!(variants, &["text", "env", "file"]);
        assert_eq!(*selected, Some(0));
        assert!(matches!(
            inner.as_deref().map(|inner| &inner.control),
            Some(Control::Input { kind: InputKind::Text, value }) if value == "<redacted>"
        ));
    }

    #[test]
    fn a_mapping_has_the_keys_of_its_adapters_kind() {
        let devices = entries(&context(), FILE, Section::Devices).unwrap();
        let lamp = &devices[0];
        assert_eq!(labels(lamp), ["kind", "adapter", "parts", "mapping"]);
        let mapping = field(lamp, "mapping");
        assert_eq!(labels(mapping), ["source", "qos", "items"]);
        assert_eq!(field(mapping, "source").description, "Where the device is.");
        assert_eq!(
            field(mapping, "qos").control,
            Control::Select {
                value: None,
                options: vec![String::from("at-most-once"), String::from("at-least-once")]
            }
        );

        // On an adapter the file does not have, the mapping is an open table: every key of
        // the file is shown and taken as TOML.
        let other = FILE.replace("adapter = \"home\"", "adapter = \"elsewhere\"");
        let devices = entries(&context(), &other, Section::Devices).unwrap();
        let mapping = field(&devices[0], "mapping");
        assert_eq!(labels(mapping), ["source"]);
        assert_eq!(
            field(mapping, "source").control,
            Control::Input {
                kind: InputKind::Toml,
                value: String::from("\"hue/lamp\"")
            }
        );
    }

    #[test]
    fn a_key_the_schema_gets_shows_up_in_the_form() {
        let mut answer = serde_json::to_value(json!({
            "config": schemas().config,
            "mappings": schemas().mappings,
        }))
        .unwrap();
        answer["config"]["$defs"]["Adapter"]["oneOf"][0]["properties"]["retain"] =
            json!({ "type": "boolean", "description": "New in a later service." });
        answer["mappings"]["mqtt"]["properties"]["timeout"] =
            json!({ "type": "integer", "minimum": 1 });
        let schemas: Schemas = serde_json::from_value(answer).unwrap();
        let context = Context::new(schemas, FILE);

        let adapters = entries(&context, FILE, Section::Adapters).unwrap();
        let retain = field(&adapters[0], "retain");
        assert_eq!(retain.description, "New in a later service.");
        let text = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "retain"], "true"),
        )
        .unwrap();
        assert_eq!(
            text,
            FILE.replace(
                "password = \"<redacted>\"\n",
                "password = \"<redacted>\"\nretain = true\n"
            )
        );

        let devices = entries(&context, FILE, Section::Devices).unwrap();
        assert_eq!(
            field(field(&devices[0], "mapping"), "timeout").hint,
            "at least 1"
        );
        let path = ["devices", "lamp", "mapping", "timeout"];
        let text = apply(&context, FILE, &set(&path, "5")).unwrap();
        assert!(
            text.contains("mapping = { source = \"hue/lamp\", timeout = 5 }"),
            "{text}"
        );
        assert!(matches!(
            apply(&context, FILE, &set(&path, "soon")),
            Err(FormError::Input { .. })
        ));
    }

    #[test]
    fn plain_values_are_set_changed_and_removed_in_place() {
        let context = context();
        let text = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "url"], "mqtt://other"),
        )
        .unwrap();
        assert_eq!(
            text,
            FILE.replace("mqtt://broker\" # the", "mqtt://other\" # the")
        );

        let text = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "keep_alive"], " 60 "),
        )
        .unwrap();
        assert!(
            text.contains("password = \"<redacted>\"\nkeep_alive = 60\n"),
            "{text}"
        );
        let again = apply(
            &context,
            &text,
            &set(&["adapters", "home", "keep_alive"], ""),
        )
        .unwrap();
        assert_eq!(again, FILE);

        // The alternative of a choice the file has is the one that is typed into.
        let text = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "password"], "secret"),
        )
        .unwrap();
        assert_eq!(text, FILE.replace("<redacted>", "secret"));

        for (path, typed) in [
            (&["adapters", "home", "keep_alive"][..], "often"),
            (&["adapters", "home", "keep_alive"], "1.5"),
            (&["adapters", "home", "json"], "maybe"),
            (&["adapters", "home", "kind"], "zigbee"),
            (&["adapters", "home", "reconnect", "factor"], "fast"),
            (&["adapters", "home", "reconnect"], "x"),
        ] {
            let error = apply(&context, FILE, &set(path, typed)).unwrap_err();
            assert!(
                matches!(error, FormError::Input { .. }),
                "{path:?}: {error}"
            );
        }
        // A key the schema does not have is not written.
        assert_eq!(
            apply(&context, FILE, &set(&["adapters", "home", "nothing"], "1")),
            Err(FormError::NoSchema(keys(&["adapters", "home", "nothing"])))
        );
    }

    #[test]
    fn entries_tables_items_and_alternatives_are_added_with_what_the_schema_demands() {
        let context = context();
        let add = |path: &[&str], key: &str| Edit::AddEntry {
            path: keys(path),
            key: key.to_owned(),
        };

        let text = apply(&context, FILE, &add(&["adapters"], "cellar")).unwrap();
        // A new entry follows the entries its section has.
        assert_eq!(
            text,
            FILE.replace(
                "\n# The lamp",
                "\n[adapters.cellar]\nkind = \"mqtt\"\nurl = \"\"\n\n# The lamp"
            )
        );

        let text = apply(&context, FILE, &add(&["devices"], " plug ")).unwrap();
        assert_eq!(
            text,
            format!("{FILE}\n[devices.plug]\nadapter = \"\"\nmapping = {{}}\n")
        );
        // Once the device names its adapter, its mapping takes the keys of that kind.
        let text = apply(
            &context,
            &text,
            &set(&["devices", "plug", "adapter"], "home"),
        )
        .unwrap();
        let text = apply(
            &context,
            &text,
            &set(&["devices", "plug", "mapping", "source"], "z2m/plug"),
        )
        .unwrap();
        let text = apply(
            &context,
            &text,
            &add(&["devices", "plug", "mapping", "items"], "on-off"),
        )
        .unwrap();
        let text = apply(
            &context,
            &text,
            &Edit::Create {
                path: keys(&["devices", "plug", "parts"]),
            },
        )
        .unwrap();
        let text = apply(
            &context,
            &text,
            &Edit::AddItem {
                path: keys(&["devices", "plug", "parts"]),
            },
        )
        .unwrap();
        assert_eq!(
            text,
            format!(
                "{FILE}\n[devices.plug]\nadapter = \"home\"\n\
                 mapping = {{ source = \"z2m/plug\", items = {{ on-off = {{}} }} }}\n\
                 parts = [{{ kind = \"\" }}]\n"
            )
        );

        for (edit, why) in [
            (add(&["adapters"], "home"), "already there"),
            (add(&["adapters"], "  "), "needs a name"),
        ] {
            let error = apply(&context, FILE, &edit).unwrap_err();
            assert!(error.to_string().contains(why), "{error}");
        }

        // Another alternative of a choice replaces the value.
        let choose = |variant| Edit::Choose {
            path: keys(&["adapters", "home", "password"]),
            variant,
        };
        let text = apply(&context, FILE, &choose(1)).unwrap();
        assert_eq!(
            text,
            FILE.replace("password = \"<redacted>\"", "password = { env = \"\" }")
        );
        let text = apply(
            &context,
            &text,
            &set(&["adapters", "home", "password", "env"], "BROKER_PASSWORD"),
        )
        .unwrap();
        assert!(
            text.contains("password = { env = \"BROKER_PASSWORD\" }"),
            "{text}"
        );
        assert!(apply(&context, FILE, &choose(9)).is_err());

        // A number starts at its lower limit.
        let text = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "reconnect", "factor"], "2"),
        )
        .unwrap();
        assert!(text.contains("reconnect = { factor = 2.0 }"), "{text}");
    }

    #[test]
    fn removing_an_entry_keeps_the_rest_of_the_file() {
        let context = context();
        let remove = |path: &[&str]| Edit::Remove { path: keys(path) };
        let text = apply(&context, FILE, &remove(&["devices", "lamp"])).unwrap();
        assert_eq!(text, FILE[..FILE.find("\n# The lamp").unwrap()]);
        let text = apply(&context, FILE, &remove(&["adapters", "home", "password"])).unwrap();
        assert_eq!(text, FILE.replace("password = \"<redacted>\"\n", ""));
        // Removing what is not there changes nothing.
        assert_eq!(
            apply(&context, FILE, &remove(&["devices", "nothing"])).unwrap(),
            FILE
        );
    }

    #[test]
    fn what_the_schema_does_not_describe_is_shown_and_never_a_panic() {
        let context = context();
        let odd = "[adapters.home]\nkind = \"mqtt\"\nurl = 5\nextra = [1]\npassword = [1]\n\
                   [adapters.other]\nkind = \"zigbee\"\n[devices]\nlamp = 3\n";
        let adapters = entries(&context, odd, Section::Adapters).unwrap();
        let home = &adapters[0];
        assert_eq!(
            field(home, "url").control,
            Control::Mismatch {
                value: String::from("5")
            }
        );
        let extra = field(home, "extra");
        assert!(extra.entry && extra.removable());
        assert_eq!(
            extra.control,
            Control::Mismatch {
                value: String::from("[1]")
            }
        );
        assert!(matches!(
            field(home, "password").control,
            Control::Mismatch { .. }
        ));
        let devices = entries(&context, odd, Section::Devices).unwrap();
        assert!(matches!(devices[0].control, Control::Mismatch { .. }));

        assert!(matches!(
            entries(&context, "not toml", Section::Devices),
            Err(FormError::Patch(_))
        ));
        assert_eq!(entries(&context, "", Section::Devices).unwrap(), Vec::new());
        // Schemas that say nothing: everything is taken as TOML text.
        let empty = Context::new(Schemas::default(), FILE);
        let open = entries(&empty, FILE, Section::Adapters).unwrap();
        assert!(matches!(
            open[0].control,
            Control::Input {
                kind: InputKind::Toml,
                ..
            }
        ));
        let nonsense = Context::new(
            serde_json::from_value(json!({ "config": [1, 2], "mappings": { "mqtt": 5 } })).unwrap(),
            "not toml",
        );
        assert!(entries(&nonsense, FILE, Section::Devices).is_ok());
        assert_eq!(nonsense.adapters(), Vec::<&str>::new());
        assert_eq!(context.adapters(), ["home"]);
    }

    #[test]
    fn devices_are_edited_in_the_devices_file_when_there_is_one() {
        use super::target;
        use crate::api::{Document, Failure, File};

        let document = |toml: &str| Document {
            toml: toml.to_owned(),
            ..Document::default()
        };
        let failure = |status: u16, code: &str| Failure {
            status,
            code: code.to_owned(),
            message: String::new(),
            ..Failure::unreachable("")
        };
        let none = || Err(failure(404, "no_devices_file"));

        let (file, shown) = target(Section::Adapters, document("main"), Ok(document("d"))).unwrap();
        assert_eq!((file, shown.toml.as_str()), (File::Config, "main"));
        let (file, shown) = target(Section::Devices, document("main"), Ok(document("d"))).unwrap();
        assert_eq!((file, shown.toml.as_str()), (File::Devices, "d"));
        let (file, shown) = target(Section::Devices, document("main"), none()).unwrap();
        assert_eq!((file, shown.toml.as_str()), (File::Config, "main"));
        let refused = target(
            Section::Devices,
            document("main"),
            Err(failure(500, "internal")),
        );
        assert_eq!(refused.unwrap_err().status, 500);

        // The mappings follow the adapters of the configuration as it is being edited.
        let mut context = context();
        context.set_configuration("[adapters.cellar]\nkind = \"mqtt\"\n");
        assert_eq!(context.adapters(), ["cellar"]);
        context.set_configuration("not toml");
        assert!(context.adapters().is_empty());
    }

    #[test]
    fn the_structure_changes_with_keys_and_not_with_what_is_typed() {
        let context = context();
        let structure = |text: &str| -> Vec<String> {
            entries(&context, text, Section::Adapters)
                .unwrap()
                .iter()
                .map(Field::structure)
                .collect()
        };
        let before = structure(FILE);
        let typed = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "url"], "mqtt://x"),
        )
        .unwrap();
        assert_eq!(structure(&typed), before);
        let more = apply(
            &context,
            FILE,
            &set(&["adapters", "home", "keep_alive"], "5"),
        )
        .unwrap();
        assert_eq!(structure(&more), before);
        let table = apply(
            &context,
            FILE,
            &Edit::Create {
                path: keys(&["adapters", "home", "reconnect"]),
            },
        )
        .unwrap();
        assert_ne!(structure(&table), before);
        let other = apply(
            &context,
            FILE,
            &Edit::Choose {
                path: keys(&["adapters", "home", "password"]),
                variant: 2,
            },
        )
        .unwrap();
        assert_ne!(structure(&other), before);
    }
}
