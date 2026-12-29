//! The nodes of the registry as the adapters and the bridge see them.
//!
//! The actor owns the registry; the consumers (the MQTT adapter's mirror, the adapter that
//! bridges parts on) read the picture in a
//! [`ControlledHub`]. [`Outward`] keeps
//! that picture current from the registry's events, and [`Requests`] carries out what the
//! consumers ask the devices for.
//!
//! # Order and bounds
//!
//! Every node has a queue of [`QUEUE`] requests and one task that works it off, one request
//! at a time, in the order they were asked. A request beyond the queue is refused as busy
//! at once. A device that does not answer holds up its own queue only, for
//! [`REQUEST_TIMEOUT`] per request at most.
//!
//! # The log
//!
//! Nothing here logs a value: the consumers log what they refuse, by node, endpoint and
//! reason.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::controlled::{
    ControlRequest, ControlledDevice, ControlledHost, ControlledHub, ControlledPart, Measured,
    Reading, ReadingChange, SetError, ValueChange, electrical, readings, reverse,
};
use matter_rs_bridge::Attribute;
use matter_rs_controller::{NodeState, NodeView};
use matter_rs_engine::{
    AttributeId, AttributeWrite, BoxFuture, ClusterId, CommandPath, ConcreteAttributePath,
    ControllerRunning, EndpointId, Error as EngineError, EventOutcome, EventReport, InvokeResult,
    NodeId, PeerStatus, Value,
};
use serde_json::{Value as Json, json};
use tokio::sync::{mpsc, oneshot};

use super::ControllerService;
use super::outcome::{Outcome, Outcomes};
use super::updates::{NodeFacts, Updates};

/// How many requests may wait for one node.
pub(crate) const QUEUE: usize = 16;

/// How long one request to a device may take.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const ROOT: EndpointId = EndpointId::new(0);
/// The Basic Information cluster of the root endpoint.
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
/// `ProductName` of Basic Information.
const PRODUCT_NAME: AttributeId = AttributeId::new(0x0003);
/// `UniqueID` of Basic Information.
const UNIQUE_ID: AttributeId = AttributeId::new(0x0012);
/// Bridged Device Basic Information and its `NodeLabel`, the Descriptor cluster and its
/// `TagList`: what the label of a part is read from.
const LABEL_SOURCES: [(u32, u32); 2] = [(0x0039, 0x0005), (0x001D, 0x0004)];

fn lookup<'a>(
    view: &NodeView<'a>,
    endpoint: EndpointId,
    cluster: ClusterId,
    attribute: AttributeId,
) -> Option<&'a Value> {
    view.attribute(&ConcreteAttributePath::new(endpoint, cluster, attribute))
        .map(|attribute| attribute.value)
}

fn text(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Utf8(text)) if !text.trim().is_empty() => Some(text.trim()),
        _ => None,
    }
}

/// Whether the registry's state of a node says that its device answers. `None` while the
/// subscription is being set up: the node stays what it was, so that a resubscription does
/// not make it flap.
const fn reachable_in(state: NodeState) -> Option<bool> {
    match state {
        NodeState::Subscribed => Some(true),
        NodeState::Subscribing => None,
        _ => Some(false),
    }
}

/// A node as the consumers see it: what is fixed about it, the values of its parts and the
/// readings of its meters.
type Described = (
    ControlledDevice,
    BTreeMap<(EndpointId, Attribute), Value>,
    BTreeMap<(EndpointId, Reading), Measured>,
);

/// Keeps the hub's picture of the nodes current.
pub(super) struct Outward {
    hub: Arc<ControlledHub>,
    requests: Arc<Requests>,
    /// The unique id of this node itself: a commissioned device that reports it is this
    /// node, and none of its parts is bridged on.
    own_unique_id: String,
    outcomes: Arc<Outcomes>,
}

impl Outward {
    /// Starts to serve `hub` from a running controller.
    pub(super) fn new(
        hub: Arc<ControlledHub>,
        controller: Arc<dyn ControllerRunning>,
        own_unique_id: String,
        outcomes: Arc<Outcomes>,
        groups: Arc<super::groups::Sender>,
        updates: Arc<Updates>,
        service: ControllerService,
    ) -> Self {
        let requests = Arc::new(Requests {
            groups,
            updates,
            service,
            controller,
            runtime: tokio::runtime::Handle::current(),
            queues: Mutex::new(HashMap::new()),
        });
        hub.set_host(Some(Arc::clone(&requests) as Arc<dyn ControlledHost>));
        Self {
            hub,
            requests,
            own_unique_id,
            outcomes,
        }
    }

    /// Whether the node is this node itself, commissioned to its own controller.
    fn is_own(&self, view: &NodeView<'_>) -> bool {
        !self.own_unique_id.is_empty()
            && text(lookup(view, ROOT, BASIC_INFORMATION, UNIQUE_ID))
                == Some(self.own_unique_id.as_str())
    }

    /// The node as the consumers see it, with the values of its parts and the readings of
    /// its meters.
    fn describe(&self, view: &NodeView<'_>) -> Described {
        let exposure = view.exposure();
        let (mut parts, not_exposed) =
            reverse::describe(view.structure(), |endpoint, cluster, attribute| {
                lookup(view, endpoint, cluster, attribute)
            });
        let own = self.is_own(view);
        let mut values = BTreeMap::new();
        for part in &mut parts {
            part.bridged = !own && exposure.bridged.contains(part.endpoint);
            for entry in &part.attributes {
                let value = part.value(entry.attribute, |cluster, attribute| {
                    lookup(view, part.endpoint, cluster, attribute)
                });
                if let Some(value) = value {
                    values.insert((part.endpoint, entry.attribute), value);
                }
            }
            // The clusters of its Electrical Sensor, exactly as the device reported them.
            for attribute in part
                .electrical
                .sensor()
                .into_iter()
                .flat_map(|s| s.attributes())
            {
                let (cluster, id) = attribute.path();
                if let Some(value) = lookup(view, part.endpoint, cluster, id)
                    && electrical::fits(cluster, id, value)
                {
                    values.insert((part.endpoint, attribute), value.clone());
                }
            }
        }
        // What the node measures of its electricity, on whichever endpoint it does.
        let meters = readings::meters(view.structure(), |endpoint, cluster, attribute| {
            lookup(view, endpoint, cluster, attribute)
        });
        let mut measured = BTreeMap::new();
        for meter in &meters {
            for reading in &meter.readings {
                let value = meter.value(*reading, |cluster, attribute| {
                    lookup(view, meter.endpoint, cluster, attribute)
                });
                if let Some(value) = value {
                    measured.insert((meter.endpoint, *reading), value);
                }
            }
        }
        let name = view
            .label()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .or_else(|| text(lookup(view, ROOT, BASIC_INFORMATION, PRODUCT_NAME)))
            .map_or_else(|| format!("Node {}", view.id().raw()), String::from);
        let device = ControlledDevice {
            node: view.id(),
            name,
            topic: exposure.topic.clone(),
            mirrored: exposure.mirrored,
            set_allowed: exposure.set_allowed,
            parts,
            not_exposed,
            meters,
        };
        (device, values, measured)
    }

    /// Puts the node into the picture, or what changed about it.
    pub(super) fn publish(&self, view: &NodeView<'_>) {
        let reachable = reachable_in(view.state()).unwrap_or_else(|| {
            self.hub
                .devices()
                .device(view.id())
                .is_some_and(|known| known.reachable)
        });
        let (device, values, measured) = self.describe(view);
        self.hub.put_measured(device, reachable, values, measured);
    }

    /// Shows what is known of the firmware of the nodes the registry was loaded with.
    pub(super) fn firmware(&self, updates: &Updates, facts: &[NodeFacts]) {
        updates.show(&self.hub, facts);
    }

    /// The registry is loaded: every node it has is in the picture.
    pub(super) fn ready(&self) {
        self.hub.set_ready();
    }

    pub(super) fn state(&self, node: NodeId, state: NodeState) {
        if let Some(reachable) = reachable_in(state) {
            self.hub.reachable(node, reachable);
        }
    }

    /// Takes in what the node reported for `paths`.
    pub(super) fn values(&self, view: &NodeView<'_>, paths: &[ConcreteAttributePath]) {
        let renamed = paths.iter().any(|path| {
            LABEL_SOURCES.contains(&(path.cluster.raw(), path.attribute.raw()))
                || (path.endpoint == ROOT && path.cluster == BASIC_INFORMATION)
        });
        // What the node is, not what it reported: a report copies none of its values.
        let Some(known) = self.hub.described(view.id()) else {
            return self.publish(view);
        };
        if renamed {
            return self.publish(view);
        }
        let mut changes = Vec::new();
        for path in paths {
            let Some(part) = known.part(path.endpoint) else {
                continue;
            };
            let sensor = part.electrical.sensor();
            if let Some(attribute) =
                sensor.and_then(|sensor| sensor.attribute_from(path.cluster, path.attribute))
            {
                changes.push(ValueChange {
                    endpoint: path.endpoint,
                    attribute,
                    // A value of the wrong shape is no value of the attribute.
                    value: lookup(view, path.endpoint, path.cluster, path.attribute)
                        .filter(|value| electrical::fits(path.cluster, path.attribute, value))
                        .cloned(),
                });
            }
            for attribute in part.attributes_from(path.cluster, path.attribute) {
                changes.push(ValueChange {
                    endpoint: path.endpoint,
                    attribute,
                    value: part.value(attribute, |cluster, id| {
                        lookup(view, path.endpoint, cluster, id)
                    }),
                });
            }
        }
        if !changes.is_empty() {
            self.hub.values(view.id(), changes);
        }
        let measured: Vec<ReadingChange> = paths
            .iter()
            .filter_map(|path| {
                let meter = known.meter(path.endpoint)?;
                let reading = meter.reading_from(path.cluster, path.attribute)?;
                Some(ReadingChange {
                    endpoint: path.endpoint,
                    reading,
                    value: meter.value(reading, |cluster, id| {
                        lookup(view, path.endpoint, cluster, id)
                    }),
                })
            })
            .collect();
        if !measured.is_empty() {
            self.hub.readings(view.id(), measured);
        }
    }

    /// Passes the events of the node's switches on, and those of the Electrical Sensor of
    /// a part.
    pub(super) fn events(&self, node: NodeId, events: &[EventReport]) {
        let Some(known) = self.hub.described(node) else {
            return;
        };
        for report in events {
            let EventOutcome::Event(record) = &report.outcome else {
                continue;
            };
            let (cluster, id) = (report.path.cluster, report.path.event);
            let event = known.part(report.path.endpoint).and_then(|part| {
                part.event(cluster, id, &record.payload).or_else(|| {
                    let sensor = part.electrical.sensor()?;
                    sensor.event(cluster, id, &record.payload)
                })
            });
            if let Some(event) = event {
                self.hub.event(node, report.path.endpoint, event);
            }
        }
    }

    pub(super) fn removed(&self, node: NodeId) {
        self.hub.remove(node);
        self.requests.forget(node);
    }

    /// The controller stops: no device answers any more, and nothing can be asked.
    pub(super) fn stop(&self) {
        self.hub.set_host(None);
        self.hub.all_unreachable();
        self.hub.close();
    }

    /// How the node is shown to the outside, as answers carry it: the settings, the parts
    /// with what became of each, and the endpoints that are none.
    pub(super) fn exposure(&self, view: &NodeView<'_>) -> Json {
        let exposure = view.exposure();
        let (device, ..) = self.describe(view);
        let bridged = match &exposure.bridged {
            matter_rs_controller::Bridged::All => json!("all"),
            matter_rs_controller::Bridged::Endpoints(endpoints) if endpoints.is_empty() => {
                json!("none")
            }
            matter_rs_controller::Bridged::Endpoints(endpoints) => {
                json!(endpoints.iter().map(|id| id.raw()).collect::<Vec<_>>())
            }
        };
        let mut value = json!({
            "node": view.id().raw(),
            "name": device.name,
            "topic": exposure.topic,
            "mirrored": exposure.mirrored,
            "set": exposure.set_allowed,
            "bridged": bridged,
            "parts": device.parts.iter().map(|part| self.part(view.id(), part)).collect::<Vec<_>>(),
            "not_exposed": device.not_exposed.iter().map(|entry| json!({
                "endpoint": entry.endpoint.raw(),
                "device_types": entry.device_types.iter().map(|listed| listed.id.raw()).collect::<Vec<_>>(),
                "reason": entry.reason.text(),
            })).collect::<Vec<_>>(),
        });
        // Said only when a part of this node found no room: what the limit of the whole node
        // has to be at least.
        let no_room = device.parts.iter().any(|part| {
            part.bridged && self.outcomes.get(view.id(), part.endpoint) == Outcome::NoRoom
        });
        if let Some(needed) = self.outcomes.limit_needed().filter(|_| no_room) {
            value["max_endpoints_needed"] = json!(needed);
        }
        if self.is_own(view) {
            // Said only when it is so: this node itself is never bridged on again.
            value["own_node"] = json!(true);
        }
        value
    }

    /// A part as answers carry it: `bridged` is the setting, `outcome` what became of it. A
    /// part that is not to be bridged on has no outcome.
    fn part(&self, node: NodeId, part: &ControlledPart) -> Json {
        let outcome = part
            .bridged
            .then(|| self.outcomes.get(node, part.endpoint).name());
        json!({
            "endpoint": part.endpoint.raw(),
            "kind": part.kind.name(),
            "features": part.features.iter().map(|feature| kebab_case(&format!("{feature:?}"))).collect::<Vec<_>>(),
            "label": part.label,
            "bridged": part.bridged,
            "outcome": outcome,
        })
    }
}

/// A name in `CamelCase` as answers spell the names of kinds: in lower case with hyphens.
fn kebab_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('-');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// One thing a consumer asked a device for, with the place for its answer.
struct Job {
    requests: Vec<ControlRequest>,
    reply: oneshot::Sender<Result<(), SetError>>,
}

/// Carries out what the consumers ask the devices for; see the [module documentation](self).
pub(super) struct Requests {
    /// Where commands for groups leave from.
    #[cfg_attr(not(feature = "groups"), allow(dead_code, reason = "used with groups"))]
    groups: Arc<super::groups::Sender>,
    /// Installs firmware updates, and what it asks the nodes through.
    updates: Arc<Updates>,
    service: ControllerService,
    controller: Arc<dyn ControllerRunning>,
    runtime: tokio::runtime::Handle,
    queues: Mutex<HashMap<NodeId, mpsc::Sender<Job>>>,
}

impl Requests {
    /// Drops the queue of a node that is gone; what waits in it is answered as not running.
    fn forget(&self, node: NodeId) {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&node);
    }
}

fn refused(status: PeerStatus) -> Result<(), SetError> {
    if status.is_success() {
        Ok(())
    } else {
        Err(SetError::Refused(status.code))
    }
}

fn engine_error(error: &EngineError) -> SetError {
    match error {
        // Without the controller's fabric no device is reachable.
        EngineError::NodeUnreachable(_) | EngineError::FabricMissing => SetError::Unreachable,
        EngineError::InteractionRefused { status, .. } => SetError::Refused(status.code),
        EngineError::NotRunning => SetError::NotRunning,
        EngineError::CapacityExceeded { .. } => SetError::Busy,
        // The engine's messages name nodes and steps, never a value.
        other => SetError::Failed(other.to_string()),
    }
}

/// Asks the device for `requests` in order; the first one that fails ends it.
async fn carry_out(
    controller: &dyn ControllerRunning,
    node: NodeId,
    requests: Vec<ControlRequest>,
) -> Result<(), SetError> {
    for request in requests {
        match request {
            ControlRequest::Invoke {
                endpoint,
                cluster,
                command,
                fields,
            } => {
                let path = CommandPath::new(endpoint, cluster, command);
                match controller.invoke(node, path, fields, None).await {
                    Ok(InvokeResult::Status(status)) => refused(status)?,
                    Ok(_) => {}
                    Err(error) => return Err(engine_error(&error)),
                }
            }
            ControlRequest::Write {
                endpoint,
                cluster,
                attribute,
                value,
            } => {
                let path = ConcreteAttributePath::new(endpoint, cluster, attribute);
                let write = AttributeWrite::new(path, value);
                match controller.write(node, vec![write], None).await {
                    Ok(results) => {
                        for result in results {
                            refused(result.status)?;
                        }
                    }
                    Err(error) => return Err(engine_error(&error)),
                }
            }
        }
    }
    Ok(())
}

/// Works the queue of one node off until the queue is dropped.
async fn work(controller: Arc<dyn ControllerRunning>, node: NodeId, mut jobs: mpsc::Receiver<Job>) {
    while let Some(job) = jobs.recv().await {
        // Whoever asked has given up: the device is not told any more.
        if job.reply.is_closed() {
            continue;
        }
        let result =
            tokio::time::timeout(REQUEST_TIMEOUT, carry_out(&*controller, node, job.requests))
                .await
                .unwrap_or(Err(SetError::Unreachable));
        let _ = job.reply.send(result);
    }
}

impl ControlledHost for Requests {
    #[cfg(feature = "groups")]
    fn group_set(
        &self,
        group: &str,
        set: matter_rs_adapter_api::controlled::GroupSet,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        use matter_rs_adapter_api::controlled::GroupSet;
        use matter_rs_controller::groups::GroupAction;

        use super::groups::SendError;
        let id = match self.groups.by_topic(group) {
            None => return Box::pin(async { Err(SetError::UnknownGroup) }),
            // The operator has switched control from the adapters off for this group.
            Some((_, false)) => return Box::pin(async { Err(SetError::ReadOnly) }),
            Some((id, true)) => id,
        };
        let action = match set {
            GroupSet::OnOff(true) => GroupAction::On,
            GroupSet::OnOff(false) => GroupAction::Off,
            GroupSet::Toggle => GroupAction::Toggle,
            GroupSet::Level(level) => GroupAction::Level(level),
        };
        let sender = Arc::clone(&self.groups);
        Box::pin(async move {
            sender.send(id, action).await.map_err(|error| match error {
                SendError::Busy => SetError::Busy,
                SendError::Timeout => {
                    SetError::Failed(String::from("the controller did not send in time"))
                }
                SendError::Engine(error) => engine_error(&error),
            })
        })
    }

    fn install_update(
        &self,
        node: NodeId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        Box::pin(Arc::clone(&self.updates).install_and_wait(self.service.clone(), node, version))
    }

    fn request(
        &self,
        node: NodeId,
        requests: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        let (reply, answer) = oneshot::channel();
        let queued = {
            let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            let queue = queues.entry(node).or_insert_with(|| {
                let (queue, jobs) = mpsc::channel(QUEUE);
                self.runtime
                    .spawn(work(Arc::clone(&self.controller), node, jobs));
                queue
            });
            queue.try_send(Job { requests, reply })
        };
        match queued {
            Ok(()) => Box::pin(async move { answer.await.unwrap_or(Err(SetError::NotRunning)) }),
            Err(mpsc::error::TrySendError::Full(_)) => Box::pin(async { Err(SetError::Busy) }),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.forget(node);
                Box::pin(async { Err(SetError::NotRunning) })
            }
        }
    }
}
