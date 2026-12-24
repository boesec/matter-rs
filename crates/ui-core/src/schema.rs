//! The JSON schema of the configuration, as the forms read it.
//!
//! The service hands out the schema of its configuration file and, per adapter kind, the
//! schema of a device's `mapping` table (`GET /config/schema`). The forms are generated from
//! these and from nothing else: this module reads the constructs the schemas are made of
//! (objects with properties, maps, arrays, scalars with their limits, enumerations, choices
//! between alternatives, references) and gives each a [`Shape`] a form can draw.
//!
//! A construct this module does not know is [`Shape::Any`]: the form then takes the value as
//! TOML text, so that nothing in a schema is ever out of reach.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// How deep references and nested choices are followed before a schema counts as unreadable.
const MAX_DEPTH: usize = 32;

/// `GET /config/schema`: the schemas the forms are generated from.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Schemas {
    /// The JSON schema of the configuration file.
    pub config: Value,
    /// The JSON schema of a device's `mapping` table, by adapter kind.
    #[serde(default)]
    pub mappings: BTreeMap<String, Value>,
}

impl Schemas {
    /// The schema of the configuration file as a node.
    #[must_use]
    pub fn config(&self) -> Node<'_> {
        Node::root(&self.config)
    }

    /// The schema of a device's `mapping` table on an adapter of `kind`, if the service has
    /// one for the kind.
    #[must_use]
    pub fn mapping(&self, kind: &str) -> Option<Node<'_>> {
        self.mappings.get(kind).map(Node::root)
    }
}

/// A place in a schema: the schema it belongs to (for its references) and the node itself.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Node<'a> {
    root: &'a Value,
    node: &'a Value,
}

/// A property of an object.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Property<'a> {
    /// The key.
    pub name: &'a str,
    /// Its schema.
    pub node: Node<'a>,
    /// Whether the object must have it.
    pub required: bool,
}

/// What an object allows besides its named properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Additional<'a> {
    /// Nothing.
    None,
    /// Any key, each with a value of this schema: the object is a map.
    Each(Node<'a>),
    /// Any key with any value.
    Any,
}

/// What a schema node describes, as far as a form cares.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape<'a> {
    /// A text; with `options`, one of them.
    String {
        /// The values the text may have; empty when it is free.
        options: Vec<&'a str>,
    },
    /// A whole number.
    Integer,
    /// A number.
    Number,
    /// True or false.
    Boolean,
    /// A table.
    Object {
        /// Its named properties, in the order of the schema.
        properties: Vec<Property<'a>>,
        /// What else it allows.
        additional: Additional<'a>,
    },
    /// An array.
    Array {
        /// The schema of its items; `None` when they may be anything.
        items: Option<Node<'a>>,
    },
    /// One of several alternatives.
    Choice {
        /// The alternatives, in the order of the schema.
        variants: Vec<Node<'a>>,
    },
    /// Anything: the schema does not say, or says it in a way this module does not read.
    Any,
}

impl<'a> Node<'a> {
    /// The root of a schema.
    #[must_use]
    pub fn root(schema: &'a Value) -> Self {
        Self {
            root: schema,
            node: schema,
        }
    }

    fn at(self, node: &'a Value) -> Self {
        Self {
            root: self.root,
            node,
        }
    }

    /// The node a reference leads to; the node itself when it is none. A reference that leads
    /// nowhere, or in a circle, ends at the node that holds it.
    fn target(self) -> Self {
        let mut node = self;
        for _ in 0..MAX_DEPTH {
            let Some(reference) = node.node.get("$ref").and_then(Value::as_str) else {
                return node;
            };
            let Some(found) = reference
                .strip_prefix('#')
                .and_then(|pointer| self.root.pointer(pointer))
            else {
                return node;
            };
            node = self.at(found);
        }
        node
    }

    /// A keyword of the node, or of the node it refers to. What stands next to a reference
    /// wins: that is where a property says what it means in its place.
    fn keyword(self, name: &str) -> Option<&'a Value> {
        self.node.get(name).or_else(|| self.target().node.get(name))
    }

    /// The description, without the line breaks of its source.
    #[must_use]
    pub fn description(self) -> String {
        self.keyword("description")
            .and_then(Value::as_str)
            .map(|text| {
                text.split("\n\n")
                    .map(|paragraph| paragraph.split_whitespace().collect::<Vec<_>>().join(" "))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    }

    /// The default the service uses when the key is absent.
    #[must_use]
    pub fn default(self) -> Option<&'a Value> {
        self.keyword("default")
    }

    /// The value the node is fixed to (`const`).
    #[must_use]
    pub fn constant(self) -> Option<&'a Value> {
        self.target().node.get("const")
    }

    /// The smallest number the schema allows.
    #[must_use]
    pub fn minimum(self) -> Option<&'a Value> {
        self.target()
            .node
            .get("minimum")
            .filter(|value| value.is_number())
    }

    /// The limits the schema sets, in words: `1 to 32 characters`, `0 to 4095`.
    #[must_use]
    pub fn limits(self) -> Option<String> {
        let node = self.target().node;
        let number = |name: &str| node.get(name).filter(|value| value.is_number());
        // The limits in words, and the number the unit follows.
        fn range<'v>(
            low: Option<&'v Value>,
            high: Option<&'v Value>,
        ) -> Option<(String, &'v Value)> {
            match (low, high) {
                (Some(low), Some(high)) => Some((format!("{low} to {high}"), high)),
                (Some(low), None) => Some((format!("at least {low}"), low)),
                (None, Some(high)) => Some((format!("at most {high}"), high)),
                (None, None) => None,
            }
        }
        range(number("minLength"), number("maxLength"))
            .map(|(text, last)| {
                let unit = if last.as_u64() == Some(1) {
                    "character"
                } else {
                    "characters"
                };
                format!("{text} {unit}")
            })
            .or_else(|| range(number("minimum"), number("maximum")).map(|(text, _)| text))
    }

    /// What the node describes.
    #[must_use]
    pub fn shape(self) -> Shape<'a> {
        self.shape_within(0)
    }

    fn shape_within(self, depth: usize) -> Shape<'a> {
        if depth > MAX_DEPTH {
            return Shape::Any;
        }
        let node = self.target();
        let Some(object) = node.node.as_object() else {
            return Shape::Any;
        };
        if let Some(constant) = object.get("const") {
            return match constant {
                Value::String(text) => Shape::String {
                    options: vec![text.as_str()],
                },
                _ => Shape::Any,
            };
        }
        if let Some(Value::Array(values)) = object.get("enum") {
            let options: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
            return if options.len() == values.len() && !options.is_empty() {
                Shape::String { options }
            } else {
                Shape::Any
            };
        }
        for keyword in ["oneOf", "anyOf"] {
            let Some(Value::Array(branches)) = object.get(keyword) else {
                continue;
            };
            let variants: Vec<Node<'a>> = branches.iter().map(|branch| node.at(branch)).collect();
            // Alternatives that are all fixed texts are an enumeration.
            let constants: Vec<&str> = variants
                .iter()
                .filter_map(|variant| variant.constant().and_then(Value::as_str))
                .collect();
            if !constants.is_empty() && constants.len() == variants.len() {
                return Shape::String { options: constants };
            }
            return match variants.len() {
                0 => Shape::Any,
                1 => variants[0].shape_within(depth + 1),
                _ => Shape::Choice { variants },
            };
        }
        match object.get("type").and_then(Value::as_str) {
            Some("string") => Shape::String {
                options: Vec::new(),
            },
            Some("integer") => Shape::Integer,
            Some("number") => Shape::Number,
            Some("boolean") => Shape::Boolean,
            Some("array") => Shape::Array {
                items: object
                    .get("items")
                    .filter(|items| items.is_object())
                    .map(|items| node.at(items)),
            },
            Some("object") => {
                let required: Vec<&str> = object
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let properties = object
                    .get("properties")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(name, property)| Property {
                        name: name.as_str(),
                        node: node.at(property),
                        required: required.contains(&name.as_str()),
                    })
                    .collect();
                let additional = match object.get("additionalProperties") {
                    Some(Value::Bool(false)) => Additional::None,
                    Some(schema @ Value::Object(members)) if !members.is_empty() => {
                        Additional::Each(node.at(schema))
                    }
                    // Absent, `true` or the empty schema: JSON schema allows anything then.
                    _ => Additional::Any,
                };
                Shape::Object {
                    properties,
                    additional,
                }
            }
            _ => Shape::Any,
        }
    }

    /// The property `name` of an object node; for a map, the schema of its values.
    #[must_use]
    pub fn property(self, name: &str) -> Option<Self> {
        match self.shape() {
            Shape::Object {
                properties,
                additional,
            } => properties
                .iter()
                .find(|property| property.name == name)
                .map(|property| property.node)
                .or(match additional {
                    Additional::Each(node) => Some(node),
                    Additional::None | Additional::Any => None,
                }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{Additional, Node, Schemas, Shape};

    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["node"],
            "properties": {
                "node": { "$ref": "#/$defs/Node", "description": "The node\nof the\nservice.\n\nSecond paragraph." },
                "log": { "$ref": "#/$defs/Level", "default": "info" },
                "adapters": {
                    "type": "object",
                    "additionalProperties": { "$ref": "#/$defs/Adapter" }
                },
                "free": { "type": "object", "additionalProperties": true },
                "open": { "type": "object" },
                "list": { "type": "array", "items": { "type": "number", "minimum": 0.5 } },
                "anything": {},
                "loop": { "$ref": "#/$defs/Loop" },
                "missing": { "$ref": "#/$defs/Nowhere" }
            },
            "$defs": {
                "Node": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "The definition's own description.",
                    "required": ["discriminator"],
                    "properties": {
                        "discriminator": { "type": "integer", "minimum": 0, "maximum": 4095 },
                        "label": { "type": "string", "minLength": 1, "maxLength": 32 },
                        "on": { "type": "boolean", "default": true },
                        "secret": { "$ref": "#/$defs/Secret" }
                    }
                },
                "Level": {
                    "oneOf": [
                        { "type": "string", "const": "warn", "description": "Warnings." },
                        { "type": "string", "const": "info" }
                    ]
                },
                "Secret": {
                    "anyOf": [
                        { "type": "string" },
                        { "type": "object", "required": ["env"], "additionalProperties": false,
                          "properties": { "env": { "type": "string" } } }
                    ]
                },
                "Adapter": {
                    "oneOf": [
                        { "type": "object", "required": ["kind", "url"],
                          "properties": { "kind": { "type": "string", "const": "mqtt" },
                                          "url": { "type": "string" } } }
                    ]
                },
                "Loop": { "$ref": "#/$defs/Loop" }
            }
        })
    }

    #[test]
    fn objects_list_their_properties_in_order() {
        let schema = schema();
        let Shape::Object {
            properties,
            additional,
        } = Node::root(&schema).shape()
        else {
            panic!("an object");
        };
        assert_eq!(additional, Additional::None);
        let names: Vec<&str> = properties.iter().map(|property| property.name).collect();
        assert_eq!(names[..3], ["node", "log", "adapters"]);
        assert!(properties[0].required && !properties[1].required);
    }

    #[test]
    fn references_are_followed_and_the_referring_place_speaks_first() {
        let schema = schema();
        let root = Node::root(&schema);
        let node = root.property("node").expect("the property");
        assert_eq!(
            node.description(),
            "The node of the service.\n\nSecond paragraph."
        );
        assert!(matches!(node.shape(), Shape::Object { .. }));
        let discriminator = node.property("discriminator").expect("the property");
        assert_eq!(discriminator.shape(), Shape::Integer);
        assert_eq!(discriminator.limits().as_deref(), Some("0 to 4095"));
        assert_eq!(discriminator.description(), "");
        let label = node.property("label").expect("the property");
        assert_eq!(label.limits().as_deref(), Some("1 to 32 characters"));
        let one = json!({ "type": "string", "minLength": 1 });
        assert_eq!(
            Node::root(&one).limits().as_deref(),
            Some("at least 1 character")
        );
        assert_eq!(node.property("on").unwrap().default(), Some(&json!(true)));
        assert_eq!(node.property("nothing"), None);
        // A default next to the reference.
        assert_eq!(
            root.property("log").unwrap().default(),
            Some(&json!("info"))
        );
    }

    #[test]
    fn fixed_alternatives_are_an_enumeration_and_others_a_choice() {
        let schema = schema();
        let root = Node::root(&schema);
        assert_eq!(
            root.property("log").unwrap().shape(),
            Shape::String {
                options: vec!["warn", "info"]
            }
        );
        let secret = root.property("node").unwrap().property("secret").unwrap();
        let Shape::Choice { variants } = secret.shape() else {
            panic!("a choice");
        };
        assert_eq!(variants.len(), 2);
        assert_eq!(
            variants[0].shape(),
            Shape::String {
                options: Vec::new()
            }
        );
        assert!(matches!(variants[1].shape(), Shape::Object { .. }));
    }

    #[test]
    fn maps_arrays_and_a_single_alternative() {
        let schema = schema();
        let root = Node::root(&schema);
        let adapters = root.property("adapters").unwrap();
        let Shape::Object {
            properties,
            additional: Additional::Each(adapter),
        } = adapters.shape()
        else {
            panic!("a map");
        };
        assert!(properties.is_empty());
        // One alternative is no choice: the adapter is that object.
        let Shape::Object { properties, .. } = adapter.shape() else {
            panic!("an object");
        };
        assert_eq!(properties[0].name, "kind");
        assert_eq!(
            properties[0].node.shape(),
            Shape::String {
                options: vec!["mqtt"]
            }
        );
        // The values of a map are reached by any key.
        assert_eq!(adapters.property("home"), Some(adapter));

        for free in ["free", "open"] {
            let Shape::Object { additional, .. } = root.property(free).unwrap().shape() else {
                panic!("an object");
            };
            assert_eq!(additional, Additional::Any, "{free}");
        }
        let Shape::Array { items: Some(items) } = root.property("list").unwrap().shape() else {
            panic!("an array");
        };
        assert_eq!(items.shape(), Shape::Number);
        assert_eq!(items.limits().as_deref(), Some("at least 0.5"));
    }

    #[test]
    fn what_is_not_understood_is_anything_and_never_a_panic() {
        let schema = schema();
        let root = Node::root(&schema);
        for name in ["anything", "loop", "missing"] {
            assert_eq!(root.property(name).unwrap().shape(), Shape::Any, "{name}");
        }
        for odd in [json!(true), json!(null), json!([1]), json!({ "type": 5 })] {
            assert_eq!(Node::root(&odd).shape(), Shape::Any, "{odd}");
            assert_eq!(Node::root(&odd).description(), "");
        }
    }

    #[test]
    fn the_schemas_of_the_service_are_read_from_its_answer() {
        let schemas: Schemas = serde_json::from_value(json!({
            "config": schema(),
            "mappings": { "mqtt": { "type": "object", "properties": { "source": { "type": "string" } } } },
            "later": 1
        }))
        .unwrap();
        assert!(matches!(schemas.config().shape(), Shape::Object { .. }));
        assert!(
            schemas
                .mapping("mqtt")
                .unwrap()
                .property("source")
                .is_some()
        );
        assert_eq!(schemas.mapping("zigbee"), None);
    }
}
