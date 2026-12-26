//! How a node is shown to the outside: the settings the operator makes per node.
//!
//! A commissioned node can be mirrored to the adapters (state and `set` topics on a broker)
//! and its parts can be bridged on to the fabrics the product's own node is paired with.
//! What of that happens is decided per node and kept with the node in the registry, in the
//! record `controller/nodes/<id>/exposure`:
//!
//! | Setting | Default | Meaning |
//! |---|---|---|
//! | [`topic`](Exposure::topic) | from the label, else `node-<id>` | The name of the node on the adapters: one topic level. |
//! | [`mirrored`](Exposure::mirrored) | on | Whether the adapters show the node at all. |
//! | [`set_allowed`](Exposure::set_allowed) | on | Whether the adapters may control the node. |
//! | [`bridged`](Exposure::bridged) | nothing | The endpoints that are bridged on: all, or a list. |
//!
//! The topic is fixed once the node has it: a new label does not change it, only the
//! operator does. A node that was commissioned before these settings existed has no record;
//! it gets the defaults when the registry is loaded, with the topic from the label it has
//! then, and the record is written at once.
//!
//! This module holds the settings and the rules of the topic name. It does no input or
//! output; the registry stores the record ([`record`](super::record)).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use matter_rs_engine::{EndpointId, NodeId};

/// The longest topic name of a node, in bytes.
pub const MAX_TOPIC_BYTES: usize = 64;

/// Which endpoints of a node are bridged on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bridged {
    /// Every part the node has, also one that appears later.
    All,
    /// These endpoints, in ascending order and each once; an empty list is nothing.
    Endpoints(Vec<EndpointId>),
}

impl Bridged {
    /// Nothing is bridged on.
    pub const NONE: Self = Self::Endpoints(Vec::new());

    /// The listed endpoints, in ascending order and each once.
    #[must_use]
    pub fn endpoints(endpoints: impl IntoIterator<Item = EndpointId>) -> Self {
        let mut endpoints: Vec<EndpointId> = endpoints.into_iter().collect();
        endpoints.sort_unstable();
        endpoints.dedup();
        Self::Endpoints(endpoints)
    }

    /// Whether the endpoint is bridged on.
    #[must_use]
    pub fn contains(&self, endpoint: EndpointId) -> bool {
        match self {
            Self::All => true,
            Self::Endpoints(endpoints) => endpoints.binary_search(&endpoint).is_ok(),
        }
    }

    /// Whether nothing is bridged on.
    #[must_use]
    pub fn is_none(&self) -> bool {
        matches!(self, Self::Endpoints(endpoints) if endpoints.is_empty())
    }
}

/// The settings of one node; see the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exposure {
    /// The name of the node on the adapters; it passes [`check_topic`].
    pub topic: String,
    /// Whether the adapters show the node.
    pub mirrored: bool,
    /// Whether the adapters may control the node. It does not concern the parts that are
    /// bridged on: those take the commands of the fabrics the product is paired with.
    pub set_allowed: bool,
    /// The endpoints that are bridged on.
    pub bridged: Bridged,
}

impl Exposure {
    /// The default settings with this topic: mirrored, controllable, nothing bridged on.
    #[must_use]
    pub fn with_topic(topic: String) -> Self {
        Self {
            topic,
            mirrored: true,
            set_allowed: true,
            bridged: Bridged::NONE,
        }
    }

    /// The settings with `change` applied; what the change leaves out stays.
    #[must_use]
    pub fn changed(&self, change: &ExposureChange) -> Self {
        Self {
            topic: change.topic.clone().unwrap_or_else(|| self.topic.clone()),
            mirrored: change.mirrored.unwrap_or(self.mirrored),
            set_allowed: change.set_allowed.unwrap_or(self.set_allowed),
            bridged: change
                .bridged
                .clone()
                .unwrap_or_else(|| self.bridged.clone()),
        }
    }
}

/// A change of the settings of a node, or the settings a new node starts with: what is
/// `None` stays as it is, or gets its default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExposureChange {
    /// The new topic name.
    pub topic: Option<String>,
    /// Whether the adapters show the node.
    pub mirrored: Option<bool>,
    /// Whether the adapters may control the node.
    pub set_allowed: Option<bool>,
    /// The endpoints that are bridged on.
    pub bridged: Option<Bridged>,
}

impl ExposureChange {
    /// Whether the change changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Why a text is no topic name of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TopicError {
    /// The name is empty.
    #[error("a topic name is not empty")]
    Empty,
    /// The name is longer than [`MAX_TOPIC_BYTES`].
    #[error("a topic name has at most 64 bytes")]
    TooLong,
    /// The name has a `/`: it is one topic level.
    #[error("a topic name is one topic level: it has no `/`")]
    Separator,
    /// The name has a wildcard, `+` or `#`.
    #[error("a topic name has no wildcard (`+`, `#`)")]
    Wildcard,
    /// The name has a control character.
    #[error("a topic name has no control characters")]
    Control,
}

/// Checks a topic name: one topic level of 1 to [`MAX_TOPIC_BYTES`] bytes without `/`, `+`,
/// `#` and control characters.
///
/// # Errors
///
/// What is wrong with the name.
pub fn check_topic(topic: &str) -> Result<(), TopicError> {
    if topic.is_empty() {
        return Err(TopicError::Empty);
    }
    if topic.len() > MAX_TOPIC_BYTES {
        return Err(TopicError::TooLong);
    }
    for character in topic.chars() {
        match character {
            '/' => return Err(TopicError::Separator),
            '+' | '#' => return Err(TopicError::Wildcard),
            other if other.is_control() => return Err(TopicError::Control),
            _ => {}
        }
    }
    Ok(())
}

/// `text` cut to at most `bytes` bytes at a character boundary.
fn cut(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The topic name a label stands for: its letters and digits in lower case, everything
/// between them one `_` (`Hall lamp (left)` is `hall_lamp_left`). `None` when the label has
/// no letter and no digit.
#[must_use]
pub fn topic_from_label(label: &str) -> Option<String> {
    let mut topic = String::new();
    let mut gap = false;
    for character in label.chars() {
        if character.is_alphanumeric() {
            if gap && !topic.is_empty() {
                topic.push('_');
            }
            gap = false;
            topic.extend(character.to_lowercase());
        } else {
            gap = true;
        }
    }
    let topic = cut(&topic, MAX_TOPIC_BYTES).trim_end_matches('_');
    (!topic.is_empty()).then(|| String::from(topic))
}

/// The topic name of a node without a label: `node-<id>`, the id in decimal digits.
#[must_use]
pub fn topic_of_node(node: NodeId) -> String {
    format!("node-{}", node.raw())
}

/// `topic` with `-<suffix>` appended, the topic cut so that the whole fits.
fn suffixed(topic: &str, suffix: &dyn fmt::Display) -> String {
    let suffix = format!("-{suffix}");
    let room = MAX_TOPIC_BYTES.saturating_sub(suffix.len());
    format!("{}{suffix}", cut(topic, room))
}

/// The topic name a node gets when it was given none: from its label, else
/// [`topic_of_node`]; when `taken` says that another node has that name, with the node's id
/// appended (`lamp-7`).
#[must_use]
pub fn derive_topic(node: NodeId, label: Option<&str>, taken: impl Fn(&str) -> bool) -> String {
    let base = label
        .and_then(topic_from_label)
        .unwrap_or_else(|| topic_of_node(node));
    if !taken(&base) {
        return base;
    }
    let with_id = suffixed(&base, &node.raw());
    if !taken(&with_id) {
        return with_id;
    }
    // Somebody named other nodes after this one's id. A count makes it unique; among at
    // most as many names as there are nodes, one of them is free.
    let mut count = 2_u64;
    loop {
        let candidate = suffixed(&with_id, &count);
        if !taken(&candidate) {
            return candidate;
        }
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;

    use matter_rs_engine::{EndpointId, NodeId};

    use super::{
        Bridged, Exposure, ExposureChange, MAX_TOPIC_BYTES, TopicError, check_topic, derive_topic,
        topic_from_label, topic_of_node,
    };

    #[test]
    fn a_topic_is_one_level_without_wildcards_and_control_characters() {
        assert_eq!(check_topic("hall_lamp"), Ok(()));
        assert_eq!(check_topic("Büro Lampe 2"), Ok(()));
        assert_eq!(check_topic(""), Err(TopicError::Empty));
        assert_eq!(check_topic("a/b"), Err(TopicError::Separator));
        assert_eq!(check_topic("a+"), Err(TopicError::Wildcard));
        assert_eq!(check_topic("#"), Err(TopicError::Wildcard));
        assert_eq!(check_topic("a\nb"), Err(TopicError::Control));
        assert_eq!(check_topic("a\u{0}"), Err(TopicError::Control));
        assert_eq!(check_topic(&"x".repeat(MAX_TOPIC_BYTES)), Ok(()));
        assert_eq!(
            check_topic(&"x".repeat(MAX_TOPIC_BYTES + 1)),
            Err(TopicError::TooLong)
        );
    }

    #[test]
    fn a_label_becomes_snake_case() {
        assert_eq!(
            topic_from_label("Hall lamp (left)").as_deref(),
            Some("hall_lamp_left")
        );
        assert_eq!(
            topic_from_label("  Büro-Lampe  ").as_deref(),
            Some("büro_lampe")
        );
        assert_eq!(topic_from_label("a/b+c#d").as_deref(), Some("a_b_c_d"));
        assert_eq!(topic_from_label("+++"), None);
        assert_eq!(topic_from_label(""), None);
        // Cut at a character boundary, and whatever it yields is a topic.
        let long = "ä".repeat(100);
        let topic = topic_from_label(&long).unwrap();
        assert_eq!(topic.len(), MAX_TOPIC_BYTES);
        assert_eq!(check_topic(&topic), Ok(()));
        let cut_at_gap = alloc::format!("{} b", "a".repeat(MAX_TOPIC_BYTES - 1));
        assert_eq!(
            topic_from_label(&cut_at_gap).unwrap(),
            "a".repeat(MAX_TOPIC_BYTES - 1)
        );
    }

    #[test]
    fn a_derived_topic_that_is_taken_gets_the_node_id() {
        let node = NodeId::new(7);
        assert_eq!(derive_topic(node, Some("Lamp"), |_| false), "lamp");
        assert_eq!(derive_topic(node, None, |_| false), "node-7");
        assert_eq!(derive_topic(node, Some("?"), |_| false), "node-7");
        assert_eq!(derive_topic(node, Some("Lamp"), |t| t == "lamp"), "lamp-7");
        assert_eq!(
            derive_topic(node, Some("Lamp"), |t| t == "lamp" || t == "lamp-7"),
            "lamp-7-2"
        );
        // The id is kept whole when the name is long.
        let long = "a".repeat(80);
        let topic = derive_topic(node, Some(&long), |t| {
            t.len() == MAX_TOPIC_BYTES && !t.ends_with("-7")
        });
        assert_eq!(topic.len(), MAX_TOPIC_BYTES);
        assert!(topic.ends_with("-7"));
        assert_eq!(topic_of_node(NodeId::new(u64::MAX)).len(), 25);
    }

    #[test]
    fn bridged_endpoints_are_a_sorted_set() {
        let bridged = Bridged::endpoints([3, 1, 3].map(EndpointId::new));
        assert_eq!(
            bridged,
            Bridged::Endpoints(vec![EndpointId::new(1), EndpointId::new(3)])
        );
        assert!(bridged.contains(EndpointId::new(3)));
        assert!(!bridged.contains(EndpointId::new(2)));
        assert!(Bridged::All.contains(EndpointId::new(2)));
        assert!(Bridged::NONE.is_none());
        assert!(!Bridged::All.is_none());
    }

    #[test]
    fn a_change_keeps_what_it_does_not_name() {
        let exposure = Exposure::with_topic(String::from("lamp"));
        assert!(exposure.mirrored && exposure.set_allowed && exposure.bridged.is_none());
        assert!(ExposureChange::default().is_empty());
        assert_eq!(exposure.changed(&ExposureChange::default()), exposure);
        let changed = exposure.changed(&ExposureChange {
            topic: Some(String::from("desk")),
            set_allowed: Some(false),
            bridged: Some(Bridged::All),
            mirrored: None,
        });
        assert_eq!(changed.topic, "desk");
        assert!(changed.mirrored && !changed.set_allowed);
        assert_eq!(changed.bridged, Bridged::All);
    }
}
