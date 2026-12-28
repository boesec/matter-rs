//! The error type of the controller role.

use alloc::string::String;

use matter_rs_engine::{AttestationFindingKind, FabricIndex, NodeId};

use crate::subscription::SubscriptionHandle;

/// Error of the controller role.
///
/// Errors of the engine facade are wrapped in [`Error::Engine`] rather than re-exported.
/// Messages name keys, node ids and finding kinds, never secrets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An error of the engine facade.
    #[error("engine error")]
    Engine(#[from] matter_rs_engine::Error),
    /// The storage failed while the controller read or wrote its own state.
    #[error("storage error")]
    Storage(#[from] matter_rs_engine::StorageError),
    /// A record of the controller's own state cannot be read. It is left as it is: replacing
    /// it with a fresh one could hand out a node id a device already has.
    #[error("the stored record {key} cannot be read")]
    CorruptRecord {
        /// The storage key of the record.
        key: &'static str,
    },
    /// The id is no operational node id.
    #[error("{0} is no operational node id")]
    InvalidNodeId(NodeId),
    /// Every operational node id has been handed out.
    #[error("no node id is left")]
    NodeIdsExhausted,
    /// A configuration names an attestation finding this build does not know.
    #[error("unknown attestation finding {term:?}")]
    UnknownFinding {
        /// The term as the configuration wrote it.
        term: String,
    },
    /// A configuration accepts an attestation finding that no configuration may accept.
    #[error("the attestation finding {0} can never be accepted")]
    FindingNeverAccepted(AttestationFindingKind),
    /// The handle names no subscription of the manager: it was never handed out, was
    /// unsubscribed, or ended with the engine.
    #[error("unknown subscription handle {0}")]
    UnknownSubscriptionHandle(SubscriptionHandle),
    /// The registry has the node already.
    #[error("node {0} is in the registry already")]
    NodeAlreadyKnown(NodeId),
    /// The registry does not have the node, or is removing it.
    #[error("node {0} is not in the registry")]
    UnknownNode(NodeId),
    /// The text is no topic name of a node.
    #[error("invalid topic name: {0}")]
    InvalidTopic(crate::registry::exposure::TopicError),
    /// Another node has the topic name.
    #[error("node {node} has that topic name already")]
    TopicTaken {
        /// The node that has it.
        node: NodeId,
    },
    /// An administrator was to be removed from a device without the confirmation: the vendor
    /// id and the fabric id of the entry, repeated next to its index.
    #[error(
        "removing administrator {fabric} of node {node} needs its vendor id and fabric id as confirmation"
    )]
    ConfirmationMissing {
        /// The device.
        node: NodeId,
        /// The index of the entry that was to be removed.
        fabric: FabricIndex,
    },
    /// The entry of the device with that index is not the administrator that was confirmed:
    /// it has another vendor id or fabric id, or the device does not say them. The list has
    /// changed since the requester read it.
    #[error("administrator {fabric} of node {node} is not the confirmed one: read the list again")]
    AdminChanged {
        /// The device.
        node: NodeId,
        /// The index of the entry that was to be removed.
        fabric: FabricIndex,
    },
    /// The controller has no group with this id.
    #[cfg(feature = "groups")]
    #[error("the controller has no group {0}")]
    UnknownGroup(matter_rs_engine::GroupId),
    /// The endpoint is no member of the group.
    #[cfg(feature = "groups")]
    #[error("endpoint {endpoint} of node {node} is no member of group {group}")]
    UnknownMember {
        /// The group.
        group: matter_rs_engine::GroupId,
        /// The node.
        node: NodeId,
        /// The endpoint.
        endpoint: matter_rs_engine::EndpointId,
    },
    /// The controller keeps no more groups.
    #[cfg(feature = "groups")]
    #[error("the controller keeps at most {max} groups")]
    TooManyGroups {
        /// The limit.
        max: usize,
    },
    /// A group takes no more members.
    #[cfg(feature = "groups")]
    #[error("a group has at most {max} members")]
    TooManyMembers {
        /// The limit.
        max: usize,
    },
    /// The text is no name of a group: empty, too long, or with control characters.
    #[cfg(feature = "groups")]
    #[error("a group name has 1 to 64 characters and no control characters")]
    InvalidGroupName,
    /// Another group has the topic name.
    #[cfg(feature = "groups")]
    #[error("group {group} has that topic name already")]
    GroupTopicTaken {
        /// The group that has it.
        group: matter_rs_engine::GroupId,
    },
    /// The system gave no random bytes for a key.
    #[cfg(feature = "groups")]
    #[error("the system's random source gave no key")]
    NoRandomness,
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};

    use matter_rs_engine::{AttestationFindingKind, FabricIndex, NodeId, StorageError};

    use super::Error;

    #[test]
    fn error_is_core_error() {
        fn assert_error<E: core::error::Error + Send + Sync + 'static>() {}
        assert_error::<Error>();
    }

    #[test]
    fn messages_name_what_is_wrong() {
        assert_eq!(
            Error::CorruptRecord {
                key: "controller/node-ids/next"
            }
            .to_string(),
            "the stored record controller/node-ids/next cannot be read"
        );
        assert_eq!(
            Error::InvalidNodeId(NodeId::new(0)).to_string(),
            "0x0000000000000000 is no operational node id"
        );
        assert_eq!(Error::NodeIdsExhausted.to_string(), "no node id is left");
        assert_eq!(
            Error::NodeAlreadyKnown(NodeId::new(2)).to_string(),
            "node 0x0000000000000002 is in the registry already"
        );
        assert_eq!(
            Error::UnknownNode(NodeId::new(2)).to_string(),
            "node 0x0000000000000002 is not in the registry"
        );
        assert_eq!(
            Error::ConfirmationMissing {
                node: NodeId::new(2),
                fabric: FabricIndex::new(3)
            }
            .to_string(),
            "removing administrator 3 of node 0x0000000000000002 needs its vendor id and fabric id as confirmation"
        );
        assert_eq!(
            Error::AdminChanged {
                node: NodeId::new(2),
                fabric: FabricIndex::new(3)
            }
            .to_string(),
            "administrator 3 of node 0x0000000000000002 is not the confirmed one: read the list again"
        );
        assert_eq!(
            Error::UnknownFinding {
                term: String::from("unknown-paa")
            }
            .to_string(),
            "unknown attestation finding \"unknown-paa\""
        );
        assert_eq!(
            Error::FindingNeverAccepted(AttestationFindingKind::NonceMismatch).to_string(),
            "the attestation finding nonce-mismatch can never be accepted"
        );
    }

    #[test]
    fn facade_errors_are_wrapped_with_source() {
        let error = Error::from(StorageError::Backend {
            message: String::from("disk full"),
        });
        assert_eq!(error.to_string(), "storage error");
        assert!(core::error::Error::source(&error).is_some());
        let error = Error::from(matter_rs_engine::Error::NotRunning);
        assert_eq!(error.to_string(), "engine error");
        assert!(core::error::Error::source(&error).is_some());
    }
}
