//! The registry of commissioned nodes: what the controller knows about each of its devices.
//!
//! For every node the registry keeps its structure (endpoints, device types, clusters,
//! attribute lists) and the last value of every attribute with the data version of its
//! cluster. It gets both from one subscription per node to everything the node has, which the
//! [`SubscriptionManager`](crate::SubscriptionManager) keeps alive, writes them to the
//! storage, and serves them again after a restart before any device has answered.
//!
//! # Using it
//!
//! [`Registry::load`] reads the stored nodes and takes over the engine's events; it contacts
//! no device. The registry then does its work inside [`Registry::next`], which the consumer
//! awaits in a loop: it subscribes to every node again, takes in the reports, writes what is
//! due and hands out [`RegistryEvent`]s. After a device was commissioned under an id from
//! [`Registry::allocate_node_id`], [`Registry::add`] makes it a node of the registry;
//! [`Registry::remove`] takes it out. [`Registry::node`] and [`Registry::nodes`] read what
//! is known at any time. [`Registry::flush`] writes what is unsaved when the product stops.
//!
//! # Current or last known
//!
//! Every value the registry serves says which it is ([`Freshness`]):
//!
//! - **Current**: the node's subscription is established, so the device reports every change
//!   and the value is the device's.
//! - **Last known**: everything else. After a restart, while the node is unreachable, and
//!   while a new subscription is still priming, the values are what the device said last.
//!
//! A node turns to last known as a whole when its subscription is lost and to current as a
//! whole when the device confirms the next one. A value that is not there is absent: the
//! registry never fills in a default, and a status a device reports in place of a value
//! drops what was known for the path.
//!
//! # Priming
//!
//! A new subscription first reports everything the node has. The registry takes these
//! reports in as they arrive and drops nothing while they do. Only when the device confirms
//! the subscription, which is after the last primed report, does the registry drop what the
//! priming did not mention: values and structure that went away while the controller was
//! not listening. A priming that is cut off keeps what it brought and removes nothing.
//!
//! # Structure
//!
//! The structure is read from the Descriptor clusters and the global attribute lists
//! ([`structure`](mod@structure)). When one of them changes, the registry computes the
//! structure again, drops the values of endpoints, clusters and attributes that are gone,
//! writes the structure and reports [`RegistryEvent::StructureChanged`] with the endpoints
//! that were added, removed or changed. A device that names a new endpoint without reporting
//! what is on it is asked for that endpoint with one read. During a priming the structure is
//! computed once, when the priming ends.
//!
//! # What is written, and when
//!
//! Everything lives under storage keys that start with `controller/`; the layout is in
//! [`record`].
//!
//! | What | When |
//! |---|---|
//! | The list of nodes and a node's label | At once, before [`Registry::add`] or [`Registry::set_label`] returns. |
//! | How a node is shown to the outside ([`exposure`]) | At once, before [`Registry::add_exposed`] or [`Registry::set_exposure`] returns; the defaults of a node that has no record when the registry is loaded. |
//! | The structure of a node (the attributes it is read from) | At once when it changes; after a priming, when the priming ends. |
//! | The last values of a node, the data versions and the event watermark | Collected: [`VALUE_SAVE_INTERVAL`] after the first change since the last write, and by [`Registry::flush`]. A report never writes by itself, and nothing is written while nothing changed. |
//!
//! A controller that is killed loses the value changes since the last write, at most
//! [`VALUE_SAVE_INTERVAL`] of them; the values count as last known after a restart anyway.
//! The structure record is never older than the values record: values of something the
//! stored structure no longer has are dropped when the registry is loaded.
//!
//! One node's records are its own. A record that is cut short, damaged or written by a newer
//! build is listed in [`Registry::load_problems`], never repaired in place and never a
//! panic: a values record that cannot be read means the node has no last values, a structure
//! record that cannot be read means the node is known by its id and is read again when it
//! answers. Only the list of nodes is shared; when it cannot be read, [`Registry::load`]
//! fails with [`Error::CorruptRecord`](crate::Error::CorruptRecord) and leaves it untouched.
//!
//! # The controller's name on a node
//!
//! With a fabric label set ([`Registry::set_fabric_label`]) the registry names the
//! controller's fabric on its nodes, so that their other administrators show it with a name.
//! Whenever the subscription of a node stands and the node reports another label for the
//! controller's fabric, the registry asks the engine to set it
//! ([`ControllerRunning::update_fabric_label`](matter_rs_engine::ControllerRunning::update_fabric_label)):
//! after a commissioning, for a node commissioned earlier and after the label changed. A node
//! that reports the label is sent nothing, nothing is stored for it, and one subscription
//! asks once at most. A node that refuses (another of its fabrics has the label, for example)
//! stays as it is, is logged once and is not asked again by this registry; a node that is not
//! reached gets the label with its next subscription.
//!
//! # Events of the devices
//!
//! Events are handed to the consumer ([`RegistryEvent::Events`]) and not kept. The highest
//! event number of a node is kept with its values, and the subscription after a restart asks
//! for later events only. After a crash the stored number may be up to
//! [`VALUE_SAVE_INTERVAL`] behind, so events of that window can arrive a second time.
//!
//! # Removing a node
//!
//! [`Registry::remove`] always ends with the node gone from the registry and from the
//! storage, its settings included. It first asks the device to drop the controller's fabric. When the device cannot
//! be reached or refuses, the node is forgotten all the same and
//! [`RegistryEvent::Removed`] says that the fabric may remain on the device
//! ([`FabricRemoval::MayRemain`], with the engine's error) until the device is reset. A node
//! id is never handed out again.
//!
//! A removal does not outlive the controller. When the engine stops while a device is still
//! being asked, the node is deleted at once and reported with
//! [`FabricRemoval::MayRemain`] (the reason is the engine's `NotRunning`, or what the device
//! answered if it had), before the engine's stop event. A product that stops without waiting
//! for that event calls [`Registry::finish_removals`] before it drops the registry;
//! [`Registry::flush`] alone writes values and leaves such a node stored. The same holds for
//! a process that is killed during a removal: the node is in the registry again after the
//! next start and can be removed again.
//!
//! # More nodes than subscriptions
//!
//! An engine holds a limited number of subscriptions
//! ([`ControllerCapabilities::max_subscriptions`](matter_rs_engine::ControllerCapabilities)).
//! The registry subscribes to as many nodes as the engine has room for, in ascending order
//! of their ids. The others are listed with [`NodeState::OverCapacity`] and their last known
//! values, and get a subscription when a node is removed.
//!
//! # Logging
//!
//! The registry logs node ids, paths and record names. It never logs an attribute value or
//! an event payload: they may be private or access-controlled.

use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use matter_rs_engine::{
    ConcreteAttributePath, ControllerEvent, EndpointId, EventReport, NodeId, StorageError, Value,
};

mod driver;
pub mod exposure;
mod fabric_label;
mod model;
pub mod record;
pub mod structure;

pub use driver::{NodeView, Registry, RegistryConfig};
pub use exposure::{Bridged, Exposure, ExposureChange, TopicError};
pub use record::{RecordError, RecordKind};
pub use structure::{ClusterStructure, EndpointStructure, NodeStructure};

/// How long the registry collects value changes of a node before it writes them: the time
/// from the first change since the last write to the write.
pub const VALUE_SAVE_INTERVAL: Duration = Duration::from_secs(300);

/// Whether a value is the device's right now or what the device said last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Freshness {
    /// The node's subscription is established: the device reports every change.
    Current,
    /// The value is what the device reported last; the device may have changed it since.
    LastKnown,
}

/// Where a node of the registry stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NodeState {
    /// The registry is subscribing to the node: after a start, after the node was added,
    /// and after its subscription was lost, until an attempt has ended.
    Subscribing,
    /// The node's subscription is established; its values are current.
    Subscribed,
    /// The node does not answer. The registry goes on trying.
    Unreachable,
    /// The engine has no subscription left for the node. Its values stay last known until
    /// another node is removed.
    OverCapacity,
    /// The node is being removed.
    Removing,
    /// The controller stopped; nothing is subscribed.
    Stopped,
}

impl NodeState {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Subscribing => "subscribing",
            Self::Subscribed => "subscribed",
            Self::Unreachable => "unreachable",
            Self::OverCapacity => "over-capacity",
            Self::Removing => "removing",
            Self::Stopped => "stopped",
        }
    }
}

impl fmt::Display for NodeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One attribute of a node as the registry knows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AttributeView<'a> {
    /// The attribute.
    pub path: ConcreteAttributePath,
    /// The value.
    pub value: &'a Value,
    /// The data version of the attribute's cluster instance at its latest report; `None`
    /// when it was lost with the values record.
    pub data_version: Option<u32>,
    /// Whether the value is current or last known.
    pub freshness: Freshness,
}

/// Whether the controller's fabric was removed from a device that was removed from the
/// registry. The node is gone from the registry either way.
#[derive(Debug, Clone, PartialEq)]
pub enum FabricRemoval {
    /// The device dropped the controller's fabric.
    Removed,
    /// The device could not be told or refused: it may still hold the controller's fabric
    /// until it is reset.
    MayRemain {
        /// The engine's error.
        reason: matter_rs_engine::Error,
    },
}

/// What is wrong with a stored record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The record cannot be read.
    Record(RecordError),
    /// The storage failed to load it.
    Storage(StorageError),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Record(error) => write!(f, "{error}"),
            Self::Storage(error) => write!(f, "{error}"),
        }
    }
}

/// A record of a node that could not be read when the registry was loaded. The node is in
/// the registry without what the record held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordProblem {
    /// The node.
    pub node: NodeId,
    /// Which of its records.
    pub record: RecordKind,
    /// What is wrong with it.
    pub problem: Problem,
}

/// What a [`Registry`] hands to its consumer.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RegistryEvent {
    /// A node changed its state. With [`NodeState::Subscribed`] its values are current,
    /// with every other state last known.
    StateChanged {
        /// The node.
        node: NodeId,
        /// Its new state.
        state: NodeState,
    },
    /// The structure of a node changed and was written. The values of removed endpoints are
    /// gone.
    StructureChanged {
        /// The node.
        node: NodeId,
        /// Endpoints that are new.
        added: Vec<EndpointId>,
        /// Endpoints that are gone.
        removed: Vec<EndpointId>,
        /// Endpoints that are still there with other content.
        changed: Vec<EndpointId>,
    },
    /// Attributes of a node have another value than before, a first one, or none any more.
    /// The values are read from the registry.
    ValuesChanged {
        /// The node.
        node: NodeId,
        /// The attributes.
        paths: Vec<ConcreteAttributePath>,
    },
    /// Events a node reported, each once. They are not kept.
    Events {
        /// The node.
        node: NodeId,
        /// The events, in the order the device reported them.
        events: Vec<EventReport>,
    },
    /// A node was removed: it is gone from the registry and from the storage.
    Removed {
        /// The node.
        node: NodeId,
        /// Whether the device dropped the controller's fabric.
        fabric: FabricRemoval,
    },
    /// The registry could not write its state. What was to be written is kept in memory and
    /// written with a later attempt.
    StorageFailed {
        /// The node the write was for, when it was for one.
        node: Option<NodeId>,
        /// The storage's error.
        error: StorageError,
    },
    /// An event of the engine that is not about a subscription of the registry, unchanged:
    /// commissioning steps, attestation findings, announcements, the stop.
    Engine(ControllerEvent),
}
