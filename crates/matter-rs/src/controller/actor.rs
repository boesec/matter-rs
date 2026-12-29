//! The task that owns the node registry and runs the one commissioning.
//!
//! Everything that reads or changes the registry goes through this task, one request after
//! the other, so the registry needs no lock and an answer is always one consistent view. The
//! task never waits for a device: a commissioning runs in a task of its own and reports its
//! end back, a removal runs inside the registry, and the requests are answered from memory.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime};

use matter_rs_controller::{
    Bridged, ExposureChange, FabricRemoval, Registry, RegistryConfig, RegistryEvent,
};
use matter_rs_engine::{
    AttestationPolicy, CommissionedNode, CommissioningOptions, ControllerEvent, ControllerRunning,
    EndpointId, Error as EngineError, NodeId, PairingTarget, Secret, Storage,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use super::groups;
use super::outward::Outward;
use super::{
    COMMISSION_TIMEOUT, CancelReason, Commissioning, Diagnosis, Found, OWN_NODE, Op, Progress,
    RECENT_REMOVALS, Shared, TokioTimer, unix_seconds, unknown_commissioning, view,
};
use crate::control::protocol::{BridgedArg, ErrorCode, ExposureArgs, Failure};

/// How long a commissioning that was cancelled gets to end before it is given up.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the cancellation is repeated while the commissioning has not ended: the engine
/// answers that there is none as long as the request has not reached it.
const CANCEL_RETRY: Duration = Duration::from_millis(250);

/// How long the stopping controller waits for a commissioning it cancelled.
const STOP_COMMISSIONING: Duration = Duration::from_secs(3);

/// How long the engine's controller gets to stop.
const STOP_ENGINE: Duration = Duration::from_secs(2);

/// How long a best-effort removal of the fabric from a device that could not be recorded
/// may take.
const UNDO_TIMEOUT: Duration = Duration::from_secs(30);

/// What the actor is started with.
pub(super) struct Parts {
    pub(super) controller: Arc<dyn ControllerRunning>,
    pub(super) storage: Arc<dyn Storage>,
    /// The firmware updates, which are told what the engine reports about one.
    pub(super) updates: Arc<super::updates::Updates>,
    pub(super) shared: Arc<Shared>,
    pub(super) ops: mpsc::Receiver<Op>,
    pub(super) commissioning: watch::Sender<Option<Arc<Commissioning>>>,
    pub(super) stop: oneshot::Receiver<()>,
    pub(super) outward: super::Outward,
    /// The interface to this controller, for what an adapter asks for.
    pub(super) service: super::ControllerService,
    /// Where commands for groups leave from.
    pub(super) groups: Arc<groups::Sender>,
}

/// An error with what caused it, in one line.
pub(super) fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// The failure for an error of the engine. The engine's messages name nodes, steps and
/// findings, never a pairing code or a value.
pub(super) fn engine_failure(error: &EngineError) -> Failure {
    match error {
        EngineError::InvalidPairingCode => Failure::new(
            ErrorCode::InvalidPairingCode,
            "the pairing code is no Matter pairing code: give the 11 or 21 digits of the manual \
             code or the text of the QR code",
        ),
        EngineError::CommissioningInProgress(_) => {
            Failure::new(ErrorCode::CommissioningInProgress, error.to_string())
        }
        EngineError::CommissioningCancelled(_) => {
            Failure::new(ErrorCode::Cancelled, "the commissioning was cancelled")
        }
        EngineError::CommissioningFailed { step, reason, .. } => Failure::new(
            ErrorCode::CommissioningFailed,
            format!("the commissioning failed while {step}: {reason}"),
        )
        .with("step", json!(step.name())),
        EngineError::AttestationRejected { findings, .. } => Failure::new(
            ErrorCode::AttestationRejected,
            format!(
                "the attestation of the device was rejected: {}",
                findings
                    .iter()
                    .map(|kind| kind.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
        .with(
            "findings",
            json!(findings.iter().map(|kind| kind.name()).collect::<Vec<_>>()),
        ),
        EngineError::NotRunning => Failure::new(
            ErrorCode::ControllerUnavailable,
            "the controller is not running",
        ),
        EngineError::FabricMissing => Failure::new(
            ErrorCode::ControllerUnavailable,
            "the controller's fabric was removed from this node by another administrator and is \
             not installed again yet; the state of the controller says why",
        ),
        EngineError::CapacityExceeded { .. } => Failure::new(ErrorCode::Busy, error.to_string()),
        EngineError::Storage(_) => Failure::new(ErrorCode::Storage, chain(error)),
        EngineError::NodeUnreachable(node) => Failure::new(
            ErrorCode::NodeUnreachable,
            format!(
                "node {} cannot be reached: the device is off the network or no longer knows \
                 the controller",
                node.raw()
            ),
        )
        .with("node", json!(node.raw())),
        EngineError::InteractionRefused { node, status } => Failure::new(
            ErrorCode::DeviceRefused,
            format!("the device of node {} refused: {status}", node.raw()),
        )
        .with("node", json!(node.raw())),
        EngineError::WindowAlreadyOpen(node) => Failure::new(
            ErrorCode::WindowAlreadyOpen,
            format!(
                "the device of node {} has a commissioning window open already, or is being \
                 commissioned: close the window first or wait until it has ended",
                node.raw()
            ),
        )
        .with("node", json!(node.raw())),
        EngineError::NoWindowOpen(node) => Failure::new(
            ErrorCode::NoWindowOpen,
            format!(
                "the device of node {} has no commissioning window open",
                node.raw()
            ),
        )
        .with("node", json!(node.raw())),
        EngineError::UnknownFabric(index) => Failure::new(
            ErrorCode::UnknownAdmin,
            format!(
                "the device has no administrator with fabric index {}",
                index.raw()
            ),
        )
        .with("fabric_index", json!(index.raw())),
        EngineError::BluetoothUnavailable(fault) => super::bluetooth_fault(*fault),
        EngineError::DeviceNotFound(node) => Failure::new(
            ErrorCode::DeviceNotFound,
            "no device with the discriminator of the pairing code was seen: over Bluetooth a \
             device must be in pairing mode and within some metres of the adapter",
        )
        .with("node", json!(node.raw())),
        EngineError::NetworkCredentialsMissing { node, kind } => Failure::new(
            ErrorCode::NetworkCredentialsMissing,
            format!(
                "the device joins a {kind} network and none was given: name the network for \
                 this commissioning or configure a default; nothing was installed on the device"
            ),
        )
        .with("node", json!(node.raw()))
        .with("kind", json!(kind.name())),
        // What the device said comes from the engine without the network or its password.
        EngineError::NetworkRefused { node, kind, reason } => Failure::new(
            ErrorCode::NetworkRefused,
            format!(
                "the device did not join the {kind} network: {reason}; check the name and the \
                 password of the network. The device is commissionable as before"
            ),
        )
        .with("node", json!(node.raw()))
        .with("kind", json!(kind.name())),
        EngineError::NetworkUnavailable => Failure::new(
            ErrorCode::NetworkUnavailable,
            "the node has no network that reaches a group: a group is reached by IPv6 multicast, \
             and the interface of the node has no IPv6 or lets nothing out",
        ),
        EngineError::OwnFabric(node) => Failure::new(
            ErrorCode::OwnFabric,
            format!(
                "the entry is the controller's own fabric on node {0}: removing node {0} takes \
                 the controller off the device",
                node.raw()
            ),
        )
        .with("node", json!(node.raw())),
        other => Failure::new(ErrorCode::Internal, chain(other)),
    }
}

/// The failure for an error of the controller role.
pub(super) fn registry_failure(error: &matter_rs_controller::Error) -> Failure {
    use matter_rs_controller::Error;
    match error {
        Error::UnknownNode(node) => unknown_node(node.raw()),
        Error::Engine(error) => engine_failure(error),
        Error::Storage(_) | Error::CorruptRecord { .. } => {
            Failure::new(ErrorCode::Storage, chain(error))
        }
        Error::NodeIdsExhausted => Failure::new(ErrorCode::TooManyNodes, error.to_string()),
        Error::InvalidTopic(reason) => Failure::new(
            ErrorCode::InvalidRequest,
            format!("the topic name is not usable: {reason}"),
        ),
        Error::TopicTaken { node } => Failure::new(
            ErrorCode::TopicTaken,
            format!(
                "the topic name is taken by node {}: every node has its own",
                node.raw()
            ),
        )
        .with("node", json!(node.raw())),
        Error::ConfirmationMissing { node, fabric } => Failure::new(
            ErrorCode::ConfirmationMissing,
            format!(
                "removing administrator {} of node {} needs a confirmation: repeat the \
                 vendor id and the fabric id of the entry as the list shows them",
                fabric.raw(),
                node.raw()
            ),
        )
        .with("node", json!(node.raw()))
        .with("fabric_index", json!(fabric.raw())),
        Error::AdminChanged { node, fabric } => Failure::new(
            ErrorCode::AdminChanged,
            format!(
                "the administrator with fabric index {} of node {} is not the confirmed one: \
                 the device's list has changed, or it does not name the entry's vendor id and \
                 fabric id. Nothing was removed; read the list again",
                fabric.raw(),
                node.raw()
            ),
        )
        .with("node", json!(node.raw()))
        .with("fabric_index", json!(fabric.raw())),
        other => Failure::new(ErrorCode::Internal, chain(other)),
    }
}

/// A request's words about the exposure of a node in the registry's terms.
fn exposure_change(args: &ExposureArgs) -> ExposureChange {
    ExposureChange {
        topic: args.topic.clone(),
        mirrored: args.mirrored,
        set_allowed: args.set,
        bridged: args.bridged.as_ref().map(|bridged| match bridged {
            BridgedArg::All => Bridged::All,
            BridgedArg::Endpoints(endpoints) => {
                Bridged::endpoints(endpoints.iter().copied().map(EndpointId::new))
            }
        }),
    }
}

pub(super) fn unknown_node(node: u64) -> Failure {
    Failure::new(
        ErrorCode::UnknownNode,
        format!("the controller has no node {node}"),
    )
    .with("node", json!(node))
}

/// What the state says from the removal of the controller's fabric until it is back.
const FABRIC_REMOVED: &str = "the controller's fabric was removed from this node by another \
                              administrator; it is being installed again";

/// Why the controller's fabric could not be installed again, for the log and the state.
fn fabric_problem(error: &EngineError) -> String {
    match error {
        EngineError::CapacityExceeded { .. } => String::from(
            "the controller's fabric was removed from this node and cannot be installed again: \
             the fabric table of the node is full; remove one of the paired ecosystems to make \
             room",
        ),
        other => format!(
            "the controller's fabric was removed from this node and could not be installed \
             again: {}",
            chain(other)
        ),
    }
}

/// The kind of an engine event, which is all the log says about one: a report carries
/// attribute values.
const fn event_kind(event: &ControllerEvent) -> &'static str {
    match event {
        ControllerEvent::CommissioningStep { .. } => "commissioning-step",
        ControllerEvent::AttestationFindings { .. } => "attestation-findings",
        ControllerEvent::Report { .. } => "report",
        ControllerEvent::SubscriptionEstablished { .. } => "subscription-established",
        ControllerEvent::SubscriptionLost { .. } => "subscription-lost",
        ControllerEvent::NodeAnnounced { .. } => "node-announced",
        ControllerEvent::FabricLost => "fabric-lost",
        ControllerEvent::FabricRestoreFailed { .. } => "fabric-restore-failed",
        ControllerEvent::FabricRestored => "fabric-restored",
        ControllerEvent::Stopped(_) => "stopped",
        ControllerEvent::UpdateStep { .. } => "update-step",
        ControllerEvent::UpdateProgress { .. } => "update-progress",
        ControllerEvent::UpdateDelayed { .. } => "update-delayed",
        _ => "other",
    }
}

/// How a commissioning ended, as its task reports it.
struct Done {
    id: u64,
    result: Result<CommissionedNode, EngineError>,
    /// Why it was cancelled, when it was.
    cancelled: Option<CancelReason>,
    /// What looks into its failure, where the request brought something that can and
    /// has not looked yet.
    diagnosis: Option<Diagnosis>,
    /// What was found out about its failure beyond what the engine says.
    found: Option<Found>,
}

/// The commissioning that runs.
struct Current {
    id: u64,
    node: NodeId,
    /// Cancels it; taken with the first cancellation.
    cancel: Option<oneshot::Sender<CancelReason>>,
    /// How the node is shown to the outside, where that is not the default.
    exposure: ExposureChange,
}

/// Runs one commissioning to its end. Dropping the engine's future would not stop a
/// commissioning that has begun, so a cancellation and the time limit are told to the
/// engine, and the future is awaited until the engine has ended it.
async fn commission(
    controller: Arc<dyn ControllerRunning>,
    node: NodeId,
    code: Secret<String>,
    policy: AttestationPolicy,
    options: CommissioningOptions,
    cancel: oneshot::Receiver<CancelReason>,
) -> (Result<CommissionedNode, EngineError>, Option<CancelReason>) {
    let mut call = controller.commission_with(PairingTarget::Code(code), node, policy, options);
    let reason = tokio::select! {
        result = &mut call => return (result, None),
        () = tokio::time::sleep(COMMISSION_TIMEOUT) => CancelReason::Timeout,
        // The sender is dropped when the actor ends: the service stops.
        reason = cancel => reason.unwrap_or(CancelReason::Stopping),
    };
    let deadline = tokio::time::Instant::now() + CANCEL_TIMEOUT;
    loop {
        let told = tokio::select! {
            result = &mut call => return (result, Some(reason)),
            told = controller.cancel_commissioning(node) => told,
            () = tokio::time::sleep_until(deadline) => break,
        };
        if let Err(error) = &told
            && !matches!(error, EngineError::NoCommissioning(_))
        {
            debug!(node = node.raw(), %error, "the commissioning could not be cancelled");
        }
        tokio::select! {
            result = &mut call => return (result, Some(reason)),
            () = tokio::time::sleep(CANCEL_RETRY) => {}
            () = tokio::time::sleep_until(deadline) => break,
        }
    }
    warn!(
        node = node.raw(),
        "the cancelled commissioning did not end in time and was given up"
    );
    (Err(EngineError::CommissioningCancelled(node)), Some(reason))
}

/// The state of the actor besides the registry.
struct Actor {
    controller: Arc<dyn ControllerRunning>,
    shared: Arc<Shared>,
    commissioning: watch::Sender<Option<Arc<Commissioning>>>,
    current: Option<Current>,
    next_id: u64,
    done: mpsc::Sender<Done>,
    /// Who waits for the end of which removal.
    removals: BTreeMap<NodeId, Vec<oneshot::Sender<Value>>>,
    /// The nodes as the adapters see them.
    outward: Outward,
    /// The groups of the controller; nothing in a build without them.
    groups: groups::Part,
    /// The firmware updates of the nodes.
    updates: Arc<super::updates::Updates>,
}

pub(super) type Nodes<'a> = Registry<'a, fn() -> u32>;

/// The resubscription schedule needs spread, not secrecy; without entropy it has none.
fn random() -> u32 {
    getrandom::u32().unwrap_or(0)
}

impl Actor {
    /// Changes the published commissioning.
    fn update(&self, change: impl FnOnce(&mut Commissioning)) {
        let Some(mut commissioning) = self.commissioning.borrow().as_deref().cloned() else {
            return;
        };
        change(&mut commissioning);
        self.commissioning
            .send_replace(Some(Arc::new(commissioning)));
    }

    fn published(&self) -> Option<Arc<Commissioning>> {
        self.commissioning.borrow().clone()
    }

    fn storage_failed(&self, message: String) {
        self.shared.health().storage_error = Some((SystemTime::now(), message));
    }

    /// Shows a node of the registry to the adapters as it is now.
    fn publish(&self, node: NodeId, registry: &Nodes<'_>) {
        if let Some(view) = registry.node(node) {
            self.outward.publish(&view);
            self.updates.changed();
        }
    }

    /// Handles an event of the registry. The log names nodes, states and counts.
    fn event(&mut self, event: RegistryEvent, registry: &Nodes<'_>) {
        match event {
            RegistryEvent::StateChanged { node, state } => {
                debug!(
                    node = node.raw(),
                    state = state.name(),
                    "node state changed"
                );
                self.outward.state(node, state);
                self.groups.node_state(node, state, registry);
            }
            RegistryEvent::StructureChanged {
                node,
                added,
                removed,
                changed,
            } => {
                debug!(
                    node = node.raw(),
                    added = added.len(),
                    removed = removed.len(),
                    changed = changed.len(),
                    "node structure changed"
                );
                self.publish(node, registry);
            }
            RegistryEvent::ValuesChanged { node, paths } => {
                debug!(
                    node = node.raw(),
                    attributes = paths.len(),
                    "node values changed"
                );
                if let Some(view) = registry.node(node) {
                    self.outward.values(&view, &paths);
                    if paths.iter().any(super::updates::names_firmware) {
                        self.updates.changed();
                    }
                }
            }
            RegistryEvent::Events { node, events } => {
                debug!(
                    node = node.raw(),
                    events = events.len(),
                    "node reported events"
                );
                self.outward.events(node, &events);
            }
            RegistryEvent::Removed { node, fabric } => {
                self.updates.node_removed(node.raw());
                self.outward.removed(node);
                self.groups.node_removed(node, registry);
                self.removed(node, &fabric);
            }
            RegistryEvent::StorageFailed { node, error } => {
                let message = chain(&error);
                warn!(
                    node = node.map(NodeId::raw),
                    error = %message,
                    "the controller could not write its state; it is kept in memory and written \
                     with a later attempt"
                );
                self.storage_failed(message);
            }
            RegistryEvent::Engine(ControllerEvent::CommissioningStep { node, step }) => {
                debug!(node = node.raw(), step = step.name(), "commissioning step");
                if self
                    .current
                    .as_ref()
                    .is_some_and(|current| current.node == node)
                {
                    self.update(|commissioning| commissioning.steps.push(step));
                }
            }
            RegistryEvent::Engine(ControllerEvent::AttestationFindings { node, findings }) => {
                let policy = &self.shared.settings.policy;
                let findings: Vec<_> = findings
                    .into_iter()
                    .map(|finding| {
                        let accepted = policy.accepts(finding.kind);
                        (finding, accepted)
                    })
                    .collect();
                for (finding, accepted) in &findings {
                    info!(
                        node = node.raw(),
                        finding = finding.kind.name(),
                        accepted,
                        "attestation finding"
                    );
                }
                if self
                    .current
                    .as_ref()
                    .is_some_and(|current| current.node == node)
                {
                    self.update(|commissioning| commissioning.findings = findings);
                }
            }
            RegistryEvent::Engine(ControllerEvent::FabricLost) => {
                warn!(
                    "another administrator removed the controller's fabric from this node: no \
                     device is reachable until it is installed again, which the controller does \
                     by itself; to give the controller up, set `mode = \"bridge\"`"
                );
                self.shared.health().fabric_problem = Some(String::from(FABRIC_REMOVED));
            }
            RegistryEvent::Engine(ControllerEvent::FabricRestoreFailed { error }) => {
                let reason = fabric_problem(&error);
                warn!(
                    "{reason}; the controller tries again with a growing delay, and its devices \
                     stay unreachable until then"
                );
                self.shared.health().fabric_problem = Some(reason);
            }
            RegistryEvent::Engine(ControllerEvent::FabricRestored) => {
                info!(
                    "the controller's fabric is installed again on this node; its devices are \
                     subscribed again"
                );
                self.shared.health().fabric_problem = None;
                // The keys of the groups went with the fabric.
                self.groups.fabric_restored();
            }
            // By its kind only: a report carries attribute values.
            RegistryEvent::Engine(event) => {
                debug!(kind = event_kind(&event), "controller engine event");
                self.updates.engine_event(&event);
            }
            _ => debug!("controller registry event"),
        }
    }

    fn removed(&mut self, node: NodeId, fabric: &FabricRemoval) {
        let mut result = json!({
            "node": node.raw(),
            "removed": true,
            "state": "removed",
            "time": unix_seconds(SystemTime::now()),
        });
        match fabric {
            FabricRemoval::Removed => {
                info!(
                    node = node.raw(),
                    "node removed; the device dropped our fabric"
                );
                result["fabric"] = json!("removed");
            }
            FabricRemoval::MayRemain { reason } => {
                let reason = chain(reason);
                warn!(
                    node = node.raw(),
                    %reason,
                    "node removed, but the device could not be told: it may hold our fabric \
                     until it is reset"
                );
                result["fabric"] = json!("may-remain");
                result["reason"] = json!(reason);
            }
        }
        {
            let mut health = self.shared.health();
            if health.removals.len() == RECENT_REMOVALS {
                health.removals.pop_front();
            }
            health.removals.push_back(result.clone());
        }
        for waiter in self.removals.remove(&node).unwrap_or_default() {
            let _ = waiter.send(result.clone());
        }
    }

    /// Ends every removal in flight without waiting for its device and answers who waits
    /// for one.
    fn end_removals(&mut self, registry: &mut Nodes<'_>) {
        registry.finish_removals();
        let mut context = Context::from_waker(Waker::noop());
        while !self.removals.is_empty()
            && let Poll::Ready(Ok(event)) = registry.poll_next(&mut context)
        {
            self.event(event, registry);
        }
    }

    /// Serves one request.
    fn op(&mut self, op: Op, registry: &mut Nodes<'_>) {
        match op {
            Op::Counts(reply) => {
                let _ = reply.send(view::state_counts(registry.nodes()));
            }
            Op::Nodes(reply) => {
                let nodes: Vec<Value> = registry
                    .nodes()
                    .map(|node| view::node_summary(&node))
                    .collect();
                let _ = reply.send(json!({
                    "nodes": nodes,
                    "max_nodes": self.shared.settings.max_nodes,
                }));
            }
            Op::Node(node, reply) => {
                let id = NodeId::new(node);
                let handle = registry.subscription(id).map(|handle| handle.raw());
                let _ = reply.send(
                    registry
                        .node(id)
                        .map(|view| {
                            let mut detail = view::node_detail(&view, handle);
                            detail["exposure"] = self.outward.exposure(&view);
                            detail
                        })
                        .ok_or_else(|| unknown_node(node)),
                );
            }
            Op::Known(node, reply) => {
                let _ = reply.send(registry.node(NodeId::new(node)).is_some());
            }
            Op::Firmware(reply) => {
                let _ = reply.send(
                    registry
                        .nodes()
                        .map(|node| super::updates::facts(&node))
                        .collect(),
                );
            }
            Op::Commission {
                code,
                label,
                exposure,
                options,
                diagnosis,
                reply,
            } => {
                let _ =
                    reply.send(self.begin(code, label, &exposure, options, diagnosis, registry));
            }
            Op::Exposure(node, reply) => {
                let _ = reply.send(
                    registry
                        .node(NodeId::new(node))
                        .map(|view| self.outward.exposure(&view))
                        .ok_or_else(|| unknown_node(node)),
                );
            }
            Op::Expose {
                node,
                change,
                expected,
                reply,
            } => {
                let _ = reply.send(self.expose(node, &change, expected.as_ref(), registry));
            }
            Op::Cancel { id, reason, reply } => {
                let _ = reply.send(self.cancel(id, reason));
            }
            Op::Label { node, label, reply } => {
                let id = NodeId::new(node);
                let result = registry
                    .set_label(id, label)
                    .map_err(|error| {
                        if matches!(error, matter_rs_controller::Error::Storage(_)) {
                            self.storage_failed(chain(&error));
                        }
                        registry_failure(&error)
                    })
                    .and_then(|()| {
                        // The name of the node on the adapters follows its label; its
                        // topic does not.
                        self.publish(id, registry);
                        registry
                            .node(id)
                            .map(|view| view::node_summary(&view))
                            .ok_or_else(|| unknown_node(node))
                    });
                let _ = reply.send(result);
            }
            Op::Remove { node, reply } => {
                let id = NodeId::new(node);
                let (waiter, ended) = oneshot::channel();
                let result = if let Some(waiters) = self.removals.get_mut(&id) {
                    // It is being removed already: this caller waits for the same end.
                    waiters.push(waiter);
                    Ok(ended)
                } else {
                    match registry.remove(id) {
                        Ok(()) => {
                            info!(node, "removing node");
                            self.removals.insert(id, vec![waiter]);
                            Ok(ended)
                        }
                        Err(error) => Err(registry_failure(&error)),
                    }
                };
                let _ = reply.send(result);
            }
            #[cfg(feature = "groups")]
            Op::Group(op) => self.groups.op(op, registry),
        }
    }

    /// Changes how a node is shown to the outside; the answer is the state afterwards. With
    /// `expected` nothing is changed unless the settings are what it names: the comparison and
    /// the change are one step of this task, so no other change comes between them.
    fn expose(
        &mut self,
        node: u64,
        change: &ExposureArgs,
        expected: Option<&ExposureArgs>,
        registry: &mut Nodes<'_>,
    ) -> Result<Value, Failure> {
        let id = NodeId::new(node);
        let change = exposure_change(change);
        {
            let view = registry.node(id).ok_or_else(|| unknown_node(node))?;
            let current = view.exposure();
            if expected
                .is_some_and(|expected| current.changed(&exposure_change(expected)) != *current)
            {
                return Err(Failure::new(
                    ErrorCode::ExposureChanged,
                    format!(
                        "the settings of node {node} are not the ones the change was made for: \
                         they were changed in the meantime. Nothing was changed; read them again"
                    ),
                )
                .with("node", json!(node)));
            }
            // An endpoint that is no part cannot be bridged on. A node whose structure is
            // not known yet is taken at its word: the endpoints count once they are parts.
            if let Some(Bridged::Endpoints(endpoints)) = &change.bridged
                && !view.structure().is_empty()
            {
                let described = self.outward.exposure(&view);
                let parts: Vec<u64> = described["parts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part["endpoint"].as_u64())
                    .collect();
                if let Some(missing) = endpoints
                    .iter()
                    .find(|endpoint| !parts.contains(&u64::from(endpoint.raw())))
                {
                    return Err(Failure::new(
                        ErrorCode::InvalidRequest,
                        format!(
                            "node {node} has no part on endpoint {}: `matter-rs nodes expose \
                             {node}` lists its parts",
                            missing.raw()
                        ),
                    )
                    .with("node", json!(node))
                    .with("endpoint", json!(missing.raw())));
                }
            }
        }
        registry.set_exposure(id, &change).map_err(|error| {
            if matches!(error, matter_rs_controller::Error::Storage(_)) {
                self.storage_failed(chain(&error));
            }
            registry_failure(&error)
        })?;
        info!(node, "exposure of a node changed");
        let view = registry.node(id).ok_or_else(|| unknown_node(node))?;
        self.outward.publish(&view);
        Ok(self.outward.exposure(&view))
    }

    /// Starts a commissioning. Nothing is sent to a device before every check has passed.
    fn begin(
        &mut self,
        code: Secret<String>,
        label: Option<String>,
        exposure: &ExposureArgs,
        options: CommissioningOptions,
        diagnosis: Option<Diagnosis>,
        registry: &mut Nodes<'_>,
    ) -> Result<Arc<Commissioning>, Failure> {
        if let Some(current) = &self.current {
            return Err(Failure::new(
                ErrorCode::CommissioningInProgress,
                format!(
                    "commissioning {} is in progress: the controller commissions one device at a \
                     time",
                    current.id
                ),
            )
            .with("commissioning", json!(current.id)));
        }
        let max_nodes = self.shared.settings.max_nodes;
        let nodes = registry.nodes().count();
        if nodes >= max_nodes {
            return Err(Failure::new(
                ErrorCode::TooManyNodes,
                format!(
                    "the controller has {nodes} nodes and `controller.max_nodes` is {max_nodes}: \
                     remove a node or raise the limit; the device was not contacted"
                ),
            )
            .with("nodes", json!(nodes))
            .with("max_nodes", json!(max_nodes)));
        }
        // A topic name that is none or taken is refused before the device is contacted.
        let exposure = exposure_change(exposure);
        registry
            .check_exposure(None, &exposure)
            .map_err(|error| registry_failure(&error))?;
        let node = registry.allocate_node_id().map_err(|error| {
            let failure = registry_failure(&error);
            if failure.code == ErrorCode::Storage {
                self.storage_failed(chain(&error));
            }
            failure
        })?;
        let id = self.next_id;
        self.next_id += 1;
        let (cancel, cancelled) = oneshot::channel();
        self.current = Some(Current {
            id,
            node,
            cancel: Some(cancel),
            exposure,
        });
        let commissioning = Arc::new(Commissioning {
            id,
            node,
            label,
            steps: Vec::new(),
            findings: Vec::new(),
            progress: Progress::Running,
            started: SystemTime::now(),
            ended: None,
        });
        self.commissioning
            .send_replace(Some(Arc::clone(&commissioning)));
        info!(
            commissioning = id,
            node = node.raw(),
            over = options.search.name(),
            "commissioning started"
        );
        let controller = Arc::clone(&self.controller);
        let policy = self.shared.settings.policy.clone();
        let done = self.done.clone();
        tokio::spawn(async move {
            let (result, cancelled) =
                commission(controller, node, code, policy, options, cancelled).await;
            let _ = done
                .send(Done {
                    id,
                    result,
                    cancelled,
                    diagnosis,
                    found: None,
                })
                .await;
        });
        Ok(commissioning)
    }

    fn cancel(&mut self, id: u64, reason: CancelReason) -> Result<Arc<Commissioning>, Failure> {
        let published = self
            .published()
            .filter(|commissioning| commissioning.id == id)
            .ok_or_else(|| unknown_commissioning(id))?;
        if let Some(current) = &mut self.current
            && current.id == id
            && let Some(cancel) = current.cancel.take()
        {
            info!(
                commissioning = id,
                reason = reason.name(),
                "cancelling the commissioning"
            );
            let _ = cancel.send(reason);
        }
        Ok(published)
    }

    /// Records the end of a commissioning; on success the device becomes a node.
    fn finish(&mut self, mut done: Done, registry: &mut Nodes<'_>) {
        // A failure of its own, not a cancellation, is looked into first where the request
        // brought something that can. The steps are all here by now: the engine's events
        // are served before the end of its commissioning. The commissioning stays the one
        // that runs until the look is over, and ends with what it found.
        if let (Err(error), None, Some(diagnosis)) =
            (&done.result, done.cancelled, done.diagnosis.take())
            && let Some(published) = self.published()
            && published.id == done.id
            && self
                .current
                .as_ref()
                .is_some_and(|current| current.id == done.id)
        {
            let looking = diagnosis(error, &published.steps);
            let again = self.done.clone();
            tokio::spawn(async move {
                done.found = looking.await;
                let _ = again.send(done).await;
            });
            return;
        }
        let Some(current) = self.current.take_if(|current| current.id == done.id) else {
            return;
        };
        let node = current.node;
        let label = self
            .published()
            .and_then(|commissioning| commissioning.label.clone());
        let progress = match done.result {
            Ok(commissioned) => match registry.add_exposed(node, label, &current.exposure) {
                Ok(()) => {
                    self.publish(node, registry);
                    Progress::Succeeded {
                        vendor_id: commissioned.vendor_id,
                        product_id: commissioned.product_id,
                    }
                }
                Err(error) => {
                    // The device holds our fabric and the registry cannot hold the device:
                    // take the fabric back, as well as that goes.
                    let message = chain(&error);
                    self.storage_failed(message.clone());
                    let controller = Arc::clone(&self.controller);
                    tokio::spawn(async move {
                        let undone =
                            tokio::time::timeout(UNDO_TIMEOUT, controller.decommission(node)).await;
                        if !matches!(undone, Ok(Ok(()))) {
                            warn!(
                                node = node.raw(),
                                "the device that could not be recorded may hold our fabric until \
                                 it is reset"
                            );
                        }
                    });
                    Progress::Ended(Failure::new(
                        ErrorCode::Storage,
                        format!(
                            "the device was commissioned but could not be recorded ({message}); \
                             the controller asked it to drop the fabric again"
                        ),
                    ))
                }
            },
            Err(error) => Progress::Ended(match (&error, done.cancelled) {
                (EngineError::CommissioningCancelled(_), Some(CancelReason::Timeout)) => {
                    Failure::new(
                        ErrorCode::Timeout,
                        format!(
                            "the commissioning took longer than {} seconds and was cancelled",
                            COMMISSION_TIMEOUT.as_secs()
                        ),
                    )
                }
                (EngineError::CommissioningCancelled(_), Some(reason)) => Failure::new(
                    ErrorCode::Cancelled,
                    format!("the commissioning was cancelled ({})", reason.name()),
                )
                .with("reason", json!(reason.name())),
                _ => {
                    let mut failure = engine_failure(&error);
                    if let Some(found) = done.found {
                        failure.message = format!("{}. {}", failure.message, found.message);
                        for (key, value) in found.details {
                            failure = failure.with(key, value);
                        }
                        failure = failure.with("hint", json!(found.hint));
                    }
                    failure
                }
            }),
        };
        match &progress {
            Progress::Ended(failure) => info!(
                commissioning = done.id,
                node = node.raw(),
                error = failure.code.name(),
                "commissioning ended without a node: {}",
                failure.message
            ),
            _ => info!(
                commissioning = done.id,
                node = node.raw(),
                "commissioning succeeded"
            ),
        }
        self.update(|commissioning| {
            commissioning.progress = progress;
            commissioning.ended = Some(SystemTime::now());
        });
    }
}

/// Runs the controller of the service until it is stopped or the engine ends it.
#[allow(
    clippy::too_many_lines,
    reason = "one loop and the shutdown sequence, which read best in one piece"
)]
pub(super) async fn run(parts: Parts) {
    let Parts {
        controller,
        storage,
        updates,
        shared,
        mut ops,
        commissioning,
        mut stop,
        outward,
        service,
        groups: group_sender,
    } = parts;
    let outward = Outward::new(
        outward.hub,
        Arc::clone(&controller),
        outward.own_unique_id,
        outward.outcomes,
        Arc::clone(&group_sender),
        Arc::clone(&updates),
        service,
    );
    let timer = TokioTimer {
        start: tokio::time::Instant::now(),
    };
    let config = RegistryConfig {
        max_interval: shared.settings.report_interval,
        ..RegistryConfig::default()
    };
    let mut registry: Nodes<'_> = match Registry::load(
        &*controller,
        &timer,
        random as fn() -> u32,
        Arc::clone(&storage),
        OWN_NODE,
        config,
    ) {
        Ok(registry) => registry,
        Err(error) => {
            let reason = format!("the node registry cannot be loaded: {}", chain(&error));
            warn!(
                "{reason}; the controller is off, the bridge runs. The registry is left as it \
                 is: restore the state directory from a backup"
            );
            shared.fail(reason);
            outward.stop();
            let _ = tokio::time::timeout(STOP_ENGINE, controller.stop()).await;
            return;
        }
    };
    registry.set_fabric_label(shared.settings.fabric_label.clone());
    {
        let problems: Vec<Value> = registry
            .load_problems()
            .iter()
            .map(|problem| {
                warn!(
                    node = problem.node.raw(),
                    record = ?problem.record,
                    problem = %problem.problem,
                    "a stored record of a node cannot be read; the node is served without it"
                );
                json!({
                    "node": problem.node.raw(),
                    "record": format!("{:?}", problem.record).to_lowercase(),
                    "problem": problem.problem.to_string(),
                })
            })
            .collect();
        shared.health().unreadable_records = problems;
    }
    info!(
        nodes = registry.nodes().count(),
        max_nodes = shared.settings.max_nodes,
        "controller started"
    );
    // The picture the adapters read: every node with its last known values, none of them
    // reachable before its subscription stands.
    for node in registry.nodes() {
        outward.publish(&node);
    }
    // With their firmware, before anybody takes the picture for complete: an item that comes
    // later would be deleted and published again.
    let facts: Vec<_> = registry
        .nodes()
        .map(|node| super::updates::facts(&node))
        .collect();
    outward.firmware(&updates, &facts);
    outward.ready();

    let (mut groups, mut group_events) = groups::Part::load(
        storage,
        Arc::clone(&controller),
        group_sender,
        Arc::clone(&shared),
    );
    groups.start(&registry);

    let (done, mut finished) = mpsc::channel(4);
    let mut actor = Actor {
        controller: Arc::clone(&controller),
        shared: Arc::clone(&shared),
        commissioning,
        current: None,
        next_id: 1,
        done,
        removals: BTreeMap::new(),
        outward,
        groups,
        updates,
    };

    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            event = registry.next() => match event {
                Ok(event) => actor.event(event, &registry),
                Err(error) => {
                    // The engine ended the controller; the registry wrote its state.
                    let reason = format!("the controller ended: {}", chain(&error));
                    warn!("{reason}; the bridge runs");
                    shared.fail(reason);
                    actor.outward.stop();
                    return;
                }
            },
            Some(done) = finished.recv() => actor.finish(done, &mut registry),
            event = group_events.next() => actor.groups.event(event, &registry),
            op = ops.recv() => match op {
                Some(op) => actor.op(op, &mut registry),
                // Every handle is gone: nothing can ask any more.
                None => break,
            },
        }
    }

    // Stopping. A commissioning in progress is cancelled and awaited for a short time.
    if let Some(current) = &mut actor.current {
        if let Some(cancel) = current.cancel.take() {
            let _ = cancel.send(CancelReason::Stopping);
        }
        let deadline = tokio::time::Instant::now() + STOP_COMMISSIONING;
        while actor.current.is_some() {
            tokio::select! {
                Some(done) = finished.recv() => actor.finish(done, &mut registry),
                event = registry.next() => match event {
                    Ok(event) => actor.event(event, &registry),
                    Err(_) => break,
                },
                () = tokio::time::sleep_until(deadline) => {
                    warn!("the commissioning in progress did not end in time");
                    actor.update(|commissioning| {
                        commissioning.progress = Progress::Ended(
                            Failure::new(
                                ErrorCode::Cancelled,
                                "the commissioning was cancelled (stopping)",
                            )
                            .with("reason", json!(CancelReason::Stopping.name())),
                        );
                        commissioning.ended = Some(SystemTime::now());
                    });
                    break;
                }
            }
        }
    }
    // A removal does not outlive the registry: its node is deleted now, so it is not back
    // after the next start.
    actor.end_removals(&mut registry);
    actor.outward.stop();
    if let Err(error) = registry.flush() {
        let message = chain(&error);
        warn!(error = %message, "the controller could not write its state at the stop");
        actor.storage_failed(message);
    }
    drop(registry);
    match tokio::time::timeout(STOP_ENGINE, controller.stop()).await {
        Ok(Ok(())) | Ok(Err(EngineError::NotRunning)) => {}
        Ok(Err(error)) => warn!(%error, "the controller did not stop cleanly"),
        Err(_) => warn!("the controller did not stop in time"),
    }
}
