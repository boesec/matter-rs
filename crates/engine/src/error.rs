//! The error type of the engine facade.

use alloc::string::String;

#[cfg(feature = "controller")]
use alloc::vec::Vec;

#[cfg(feature = "controller")]
use crate::controller::{
    AttestationFindingKind, BluetoothFault, CommissioningStep, FindingKinds, NetworkKind,
    PeerStatus,
};
use crate::engine::Correlation;
use crate::id::{AttributeId, ClusterId, EndpointId, EventId, FabricIndex};
#[cfg(feature = "controller")]
use crate::id::{GroupId, NodeId, SubscriptionId};
use crate::storage::StorageError;

/// Error of the engine facade.
///
/// Every library crate of the workspace has exactly one public error type like this one: a
/// `#[non_exhaustive]` enum that implements [`core::error::Error`] and [`core::fmt::Display`]
/// without the standard library. Crates above this one wrap it in a variant of their own error
/// instead of re-exporting it.
///
/// The variants of the controller contract (from `InvalidRequest` to
/// `UpdateNotCancellable`) exist with the feature `controller` only, `ProviderUnreachable`
/// and `InvalidUpdateState` with the feature `self-update` only.
///
/// The variants grow with the facade. New variants are not a breaking change for callers because
/// the enum is non-exhaustive. Messages never contain attribute values or secrets, only ids.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The engine behind the facade does not support the named operation.
    ///
    /// Engines differ in what they implement; the facade reports the gap instead of pretending.
    #[error("the engine does not support {operation}")]
    Unsupported {
        /// Short, stable name of the operation, for diagnostics.
        operation: &'static str,
    },
    /// The node is not running: it was stopped, or the operation needs a started node.
    #[error("the node is not running")]
    NotRunning,
    /// The engine already runs a node; stop it before starting another.
    #[error("the engine is already running a node")]
    AlreadyRunning,
    /// The identity or network configuration cannot be used to start a node.
    #[error("invalid node identity: {reason}")]
    InvalidIdentity {
        /// What is wrong, without the offending value when the value is a secret.
        reason: String,
    },
    /// The node has the verifier of its setup passcode and not the passcode, so it cannot
    /// tell its pairing codes.
    #[error(
        "the node has only the verifier of its setup passcode, not the passcode itself, so it \
         does not know its pairing code"
    )]
    PairingCodeUnknown,
    /// No endpoint with this id exists.
    #[error("unknown endpoint {0}")]
    UnknownEndpoint(EndpointId),
    /// An endpoint with this id exists already.
    #[error("endpoint {0} exists already")]
    DuplicateEndpoint(EndpointId),
    /// The endpoint description is inconsistent and was refused as a whole.
    #[error("invalid description of endpoint {endpoint}: {reason}")]
    InvalidDescription {
        /// The endpoint the description is for.
        endpoint: EndpointId,
        /// What is wrong, naming the cluster and attribute where one is involved.
        reason: String,
    },
    /// The endpoint exists but does not list this cluster or this attribute.
    #[error("endpoint {endpoint} has no attribute {attribute} in cluster {cluster}")]
    UnknownAttribute {
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster that was named.
        cluster: ClusterId,
        /// The attribute that was named.
        attribute: AttributeId,
    },
    /// The endpoint exists but does not list this cluster or this event.
    #[error("endpoint {endpoint} has no event {event} in cluster {cluster}")]
    UnknownEvent {
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster that was named.
        cluster: ClusterId,
        /// The event that was named.
        event: EventId,
    },
    /// No fabric with this index exists.
    #[error("unknown fabric {0}")]
    UnknownFabric(FabricIndex),
    /// The engine has no room for another of the named resource.
    #[error("capacity exceeded: no room for another of {what}")]
    CapacityExceeded {
        /// The resource, for example `"endpoints"`.
        what: &'static str,
    },
    /// Nothing waits for a response with this correlation.
    #[error("no pending request with correlation {0}")]
    UnknownCorrelation(Correlation),
    /// A request names nothing the engine could act on, or contradicts itself.
    #[cfg(feature = "controller")]
    #[error("invalid request: {reason}")]
    InvalidRequest {
        /// What is wrong, without any secret.
        reason: String,
    },
    /// The pairing code is no Matter pairing code. The message never shows the code.
    #[cfg(feature = "controller")]
    #[error("the pairing code is not a valid Matter pairing code")]
    InvalidPairingCode,
    /// A commissioning for this node id is in progress already.
    #[cfg(feature = "controller")]
    #[error("node {0} is being commissioned already")]
    CommissioningInProgress(NodeId),
    /// No commissioning is in progress for this node id.
    #[cfg(feature = "controller")]
    #[error("no commissioning of node {0} is in progress")]
    NoCommissioning(NodeId),
    /// The commissioning was cancelled; the device is commissionable as before.
    #[cfg(feature = "controller")]
    #[error("the commissioning of node {0} was cancelled")]
    CommissioningCancelled(NodeId),
    /// The commissioning failed at a step; the device is commissionable as before.
    #[cfg(feature = "controller")]
    #[error("the commissioning of node {node} failed while {step}: {reason}")]
    CommissioningFailed {
        /// The node id the device was to get.
        node: NodeId,
        /// The step that failed.
        step: CommissioningStep,
        /// What went wrong, without the pairing code or the passcode.
        reason: String,
    },
    /// The attestation of the device has findings the policy does not accept.
    #[cfg(feature = "controller")]
    #[error("the attestation of node {node} was rejected: {}", FindingKinds(.findings))]
    AttestationRejected {
        /// The node id the device was to get.
        node: NodeId,
        /// The kinds of findings that were not accepted, each once.
        findings: Vec<AttestationFindingKind>,
    },
    /// The node did not answer: it is off the network, or it does not know the controller.
    #[cfg(feature = "controller")]
    #[error("node {0} cannot be reached")]
    NodeUnreachable(NodeId),
    /// The controller's fabric is not in the fabric table of its node at the moment: another
    /// administrator of the node removed it, and the engine has not installed it again yet.
    #[cfg(feature = "controller")]
    #[error("the controller's fabric is missing on its node")]
    FabricMissing,
    /// The node refused the interaction as a whole.
    #[cfg(feature = "controller")]
    #[error("node {node} refused the interaction: {status}")]
    InteractionRefused {
        /// The node.
        node: NodeId,
        /// The status it answered with.
        status: PeerStatus,
    },
    /// The node has a commissioning window open already and keeps it.
    #[cfg(feature = "controller")]
    #[error("node {0} has a commissioning window open already")]
    WindowAlreadyOpen(NodeId),
    /// The node has no commissioning window open.
    #[cfg(feature = "controller")]
    #[error("node {0} has no commissioning window open")]
    NoWindowOpen(NodeId),
    /// The fabric is the controller's own on the node; it is not removed as another
    /// administrator's is.
    #[cfg(feature = "controller")]
    #[error("the fabric is the controller's own on node {0}")]
    OwnFabric(NodeId),
    /// Another fabric of the node has the label the controller's fabric was to get.
    #[cfg(feature = "controller")]
    #[error("node {0} has another fabric with that label")]
    FabricLabelConflict(NodeId),
    /// The node answered the change of the fabric label with another error status of the
    /// Operational Credentials cluster.
    #[cfg(feature = "controller")]
    #[error("node {node} did not take the fabric label: status {status}")]
    FabricLabelRefused {
        /// The node.
        node: NodeId,
        /// The `NodeOperationalCertStatusEnum` value it answered with.
        status: u8,
    },
    /// The controller cannot use Bluetooth: it has none, or its radio is gone.
    #[cfg(feature = "controller")]
    #[error("Bluetooth is not available: {0}")]
    BluetoothUnavailable(BluetoothFault),
    /// Bluetooth was looked at, and no device with the discriminator of the pairing code was
    /// seen there or on the network.
    #[cfg(feature = "controller")]
    #[error("no commissionable device for node {0} was found")]
    DeviceNotFound(NodeId),
    /// The device joins a network of this kind and was offered none. Nothing of the fabric
    /// was installed on it; it is commissionable as before.
    #[cfg(feature = "controller")]
    #[error("the device for node {node} needs the credentials of a {kind} network")]
    NetworkCredentialsMissing {
        /// The node id the device was to get.
        node: NodeId,
        /// The kind of network the device joins.
        kind: NetworkKind,
    },
    /// The device did not take the network it was given, or did not join it. It is
    /// commissionable as before.
    #[cfg(feature = "controller")]
    #[error("the device for node {node} did not join the {kind} network: {reason}")]
    NetworkRefused {
        /// The node id the device was to get.
        node: NodeId,
        /// The kind of network.
        kind: NetworkKind,
        /// What the device answered, without the name of the network or its credentials.
        reason: String,
    },
    /// No live subscription has this id.
    #[cfg(feature = "controller")]
    #[error("unknown subscription {0}")]
    UnknownSubscription(SubscriptionId),
    /// The controller has no key for this group, so it cannot send to it:
    /// [`ControllerRunning::set_group_key`](crate::ControllerRunning::set_group_key) was
    /// never called for the group, or the key went with the controller's fabric.
    #[cfg(feature = "controller")]
    #[error("the controller has no key for group {0}")]
    UnknownGroup(GroupId),
    /// The node has no network a message for a group can leave on: a group is reached by
    /// IPv6 multicast, and the node's interface has no IPv6 or lets nothing out.
    #[cfg(feature = "controller")]
    #[error("the node has no network that reaches a group")]
    NetworkUnavailable,
    /// An update is in progress already, of this node: the engine gives one at a time.
    #[cfg(feature = "controller")]
    #[error("an update of node {0} is in progress")]
    UpdateInProgress(NodeId),
    /// No update of this node is in progress.
    #[cfg(feature = "controller")]
    #[error("no update of node {0} is in progress")]
    NoUpdate(NodeId),
    /// The node was told to apply its update already; that cannot be taken back.
    #[cfg(feature = "controller")]
    #[error("node {0} is applying its update already")]
    UpdateNotCancellable(NodeId),
    /// A node that provides updates did not answer: it is not on the network, or it did
    /// not take the message.
    #[cfg(feature = "self-update")]
    #[error("the update provider {0} cannot be reached")]
    ProviderUnreachable(crate::self_update::UpdateProvider),

    /// A state of an update that a node cannot report of itself.
    #[cfg(feature = "self-update")]
    #[error("a node cannot report the update state {0}")]
    InvalidUpdateState(crate::update::RequestorState),

    /// The storage failed.
    #[error("storage error")]
    Storage(#[from] StorageError),
    /// An implementation-specific failure, as text. Never a foreign type, so that the facade
    /// stays free of any engine's types.
    #[error("engine failure: {0}")]
    Engine(String),
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};

    use super::Error;
    #[cfg(feature = "controller")]
    use crate::controller::{AttestationFindingKind, CommissioningStep, PeerStatus};
    use crate::engine::Correlation;
    use crate::id::{AttributeId, ClusterId, EndpointId, FabricIndex};
    #[cfg(feature = "controller")]
    use crate::id::{GroupId, NodeId, SubscriptionId};
    #[cfg(feature = "controller")]
    use crate::status::Status;
    use crate::storage::StorageError;

    #[test]
    fn error_is_core_error() {
        fn assert_error<E: core::error::Error + Send + Sync + 'static>() {}
        assert_error::<Error>();
    }

    #[test]
    fn unsupported_names_the_operation() {
        let error = Error::Unsupported {
            operation: "group messaging",
        };
        assert_eq!(
            error.to_string(),
            "the engine does not support group messaging"
        );
    }

    #[test]
    fn messages_name_ids() {
        assert_eq!(
            Error::UnknownEndpoint(EndpointId::new(5)).to_string(),
            "unknown endpoint 5"
        );
        assert_eq!(
            Error::DuplicateEndpoint(EndpointId::new(5)).to_string(),
            "endpoint 5 exists already"
        );
        assert_eq!(
            Error::UnknownAttribute {
                endpoint: EndpointId::new(5),
                cluster: ClusterId::new(6),
                attribute: AttributeId::new(0),
            }
            .to_string(),
            "endpoint 5 has no attribute 0x0000 in cluster 0x0006"
        );
        assert_eq!(
            Error::UnknownFabric(FabricIndex::new(2)).to_string(),
            "unknown fabric 2"
        );
        assert_eq!(
            Error::CapacityExceeded { what: "endpoints" }.to_string(),
            "capacity exceeded: no room for another of endpoints"
        );
        assert_eq!(
            Error::UnknownCorrelation(Correlation::new(3)).to_string(),
            "no pending request with correlation #3"
        );
        assert_eq!(
            Error::Engine(String::from("socket closed")).to_string(),
            "engine failure: socket closed"
        );
    }

    #[cfg(feature = "controller")]
    #[test]
    fn bluetooth_messages_name_the_fault_the_node_and_the_kind_of_network() {
        use crate::controller::{BluetoothFault, NetworkKind};

        let node = NodeId::new(0x11);
        assert_eq!(
            Error::BluetoothUnavailable(BluetoothFault::NoAdapter).to_string(),
            "Bluetooth is not available: no Bluetooth adapter was found"
        );
        assert_eq!(
            Error::DeviceNotFound(node).to_string(),
            "no commissionable device for node 0x0000000000000011 was found"
        );
        assert_eq!(
            Error::NetworkCredentialsMissing {
                node,
                kind: NetworkKind::Thread,
            }
            .to_string(),
            "the device for node 0x0000000000000011 needs the credentials of a thread network"
        );
        assert_eq!(
            Error::NetworkRefused {
                node,
                kind: NetworkKind::Wifi,
                reason: String::from("the device answered auth-failure"),
            }
            .to_string(),
            "the device for node 0x0000000000000011 did not join the wifi network: the device \
             answered auth-failure"
        );
    }

    #[cfg(feature = "controller")]
    #[test]
    fn controller_messages_name_nodes_steps_and_findings() {
        let node = NodeId::new(0x11);
        assert_eq!(
            Error::CommissioningFailed {
                node,
                step: CommissioningStep::EstablishingPase,
                reason: String::from("the device did not answer"),
            }
            .to_string(),
            "the commissioning of node 0x0000000000000011 failed while establishing-pase: the \
             device did not answer"
        );
        assert_eq!(
            Error::AttestationRejected {
                node,
                findings: alloc::vec![
                    AttestationFindingKind::UnknownRoot,
                    AttestationFindingKind::TestDeclarationSigner,
                ],
            }
            .to_string(),
            "the attestation of node 0x0000000000000011 was rejected: unknown-root, \
             test-declaration-signer"
        );
        assert_eq!(
            Error::NodeUnreachable(node).to_string(),
            "node 0x0000000000000011 cannot be reached"
        );
        assert_eq!(
            Error::InteractionRefused {
                node,
                status: Status::Busy.into(),
            }
            .to_string(),
            "node 0x0000000000000011 refused the interaction: Busy (0x9C)"
        );
        assert_eq!(
            Error::FabricMissing.to_string(),
            "the controller's fabric is missing on its node"
        );
        assert_eq!(
            Error::UnknownSubscription(SubscriptionId::new(4)).to_string(),
            "unknown subscription 4"
        );
        assert_eq!(
            Error::UnknownGroup(GroupId::new(0x0102)).to_string(),
            "the controller has no key for group 0x0102"
        );
        assert_eq!(
            Error::NetworkUnavailable.to_string(),
            "the node has no network that reaches a group"
        );
        assert_eq!(
            Error::InvalidPairingCode.to_string(),
            "the pairing code is not a valid Matter pairing code"
        );
        assert_eq!(
            Error::WindowAlreadyOpen(node).to_string(),
            "node 0x0000000000000011 has a commissioning window open already"
        );
        assert_eq!(
            Error::NoWindowOpen(node).to_string(),
            "node 0x0000000000000011 has no commissioning window open"
        );
        assert_eq!(
            Error::FabricLabelConflict(node).to_string(),
            "node 0x0000000000000011 has another fabric with that label"
        );
        assert_eq!(
            Error::FabricLabelRefused { node, status: 9 }.to_string(),
            "node 0x0000000000000011 did not take the fabric label: status 9"
        );
        assert_eq!(
            Error::OwnFabric(node).to_string(),
            "the fabric is the controller's own on node 0x0000000000000011"
        );
        assert_eq!(
            Error::InteractionRefused {
                node,
                status: PeerStatus::new(0x82),
            }
            .to_string(),
            "node 0x0000000000000011 refused the interaction: 0x82"
        );
    }

    #[test]
    fn storage_error_is_wrapped_with_source() {
        let error = Error::from(StorageError::Backend {
            message: String::from("disk full"),
        });
        assert_eq!(error.to_string(), "storage error");
        let source = core::error::Error::source(&error).expect("has a source");
        assert_eq!(source.to_string(), "storage back-end failed: disk full");
    }
}
