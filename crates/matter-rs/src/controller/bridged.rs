//! Bridging on: the parts of controlled devices as bridged devices of this node.
//!
//! A built-in adapter under the supervisor, and a consumer of the adapter contract like any
//! other: it reads the controlled devices from its context and adds one bridged device per
//! part the operator switched on. Its devices have the keys `node:<node>:<endpoint>`; the
//! configuration refuses a device id with that prefix, so no configured device collides.
//!
//! - A part is added once the device has reported every value its kind requires. Until
//!   then it is not there; nothing is made up for it.
//! - After a restart the parts are added from what the registry stored, unreachable, before
//!   any device has answered, and only then the adapter says that its devices are there
//!   (`all_added`): a commissioned node answers its controllers after that, so none of them
//!   is shown a node that has lost the parts it knew. A part whose required values were
//!   never stored (the service was killed before it wrote them) comes with the device's
//!   first report instead. A controller that does not start holds the node back for nothing.
//! - A part that is switched off, whose node is removed or whose endpoint is gone is
//!   *forgotten*: its endpoint number is free again. A device that is merely absent stays,
//!   marked unreachable.
//! - A node that gets another name gives it to the bridged devices of its parts, which stay
//!   on the node. A name an ecosystem wrote on one of them stays, as the bridge keeps it
//!   ([`DeviceHandle::set_name`]). A part that becomes another kind is a new device.
//! - Commands of the Matter controllers are passed to the device and answered only when the
//!   device has taken them (`confirm_commands`), so a refusal arrives at the ecosystem. A
//!   command does not wait for another node's: every command is carried in a task of its
//!   own, and the requests of one node go out in the order they came.
//! - A part that found no endpoint on this node is tried again when room appears, whether
//!   or not its device says anything: at once after a part of the controller was taken off,
//!   and every [`RETRY_INTERVAL`] for endpoints that configured devices freed, which the
//!   adapter is not told about. Waiting parts are tried in the order node, endpoint. A part
//!   refused for another reason waits for its device to report. Nothing waits, no timer.
//! - The values of a bridged part are the device's own reports; a command sets nothing here
//!   beyond what the bridge does when a command is confirmed.
//! - A part that measures (its endpoint lists the Electrical Sensor) is bridged on with that
//!   device type and its clusters on the same endpoint, as the device serves them: every
//!   value and every event is the device's, passed on unchanged, at the rate of the device's
//!   own reports. What the device does not serve completely is left out, never filled in; a
//!   part whose sensor is left out is bridged on as its kind alone, exactly as a part that
//!   does not measure. When what can be served changes (a firmware update of the device, a
//!   value it reports for the first time), the bridged device is replaced in place and keeps
//!   its endpoint.
//!
//! One part that cannot be added (the endpoints are used up, a value the bridge does not
//! take) is logged, for a lack of endpoints with the `node.max_endpoints` that would have
//! room, and left out; the others are not concerned. The log names nodes,
//! endpoints and reasons, never a value. What became of every part is written down in
//! [`Outcomes`], where the answers to the operator read it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::controlled::{
    ControlledChange, ControlledDevices, ControlledPart, ControlledState, Electrical, SetError,
};
use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterId, BoxFuture, DeviceRegistrar, Error, Health,
};
use matter_rs_bridge::{
    Attribute, CommandEvent, DeviceCommand, DeviceHandle, DeviceKey, DeviceKind, DeviceOptions,
    DeviceSpec, InitialValues, PartFeature, part_name,
};
use matter_rs_engine::{ClusterDescription, DeviceType, EndpointId, NodeId, Status, Value};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::outcome::{Outcome, Outcomes};

/// What the keys of bridged parts begin with. No configured device may.
pub(crate) const KEY_PREFIX: &str = "node:";

/// The longest name the bridge serves, in characters.
const MAX_NAME: usize = 32;

/// How often the parts that found no endpoint are tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// The id of the adapter instance under the supervisor.
pub(crate) fn adapter_id() -> AdapterId {
    AdapterId::new("controller", "nodes")
}

/// The key of the bridged device of a part.
fn key_of(node: NodeId, endpoint: EndpointId) -> Option<DeviceKey> {
    DeviceKey::new(format!("{KEY_PREFIX}{}:{}", node.raw(), endpoint.raw())).ok()
}

/// The part a key of this adapter names.
fn part_of(key: &DeviceKey) -> Option<(NodeId, EndpointId)> {
    let (node, endpoint) = key.as_str().strip_prefix(KEY_PREFIX)?.split_once(':')?;
    Some((
        NodeId::new(node.parse().ok()?),
        EndpointId::new(endpoint.parse().ok()?),
    ))
}

/// The status a Matter controller gets for a command the device did not take.
fn status_of(error: &SetError) -> Status {
    match error {
        SetError::Refused(code) => Status::from_code(*code)
            .filter(|status| *status != Status::Success)
            .unwrap_or(Status::Failure),
        SetError::Busy => Status::Busy,
        SetError::Invalid(_) => Status::ConstraintError,
        SetError::Unsupported(_) => Status::UnsupportedCommand,
        _ => Status::Failure,
    }
}

/// The Electrical Sensor a bridged device was added with: the device type and the clusters
/// that can be served with the values the device has reported.
#[derive(Debug, Clone, PartialEq)]
struct Sensor {
    device_type: DeviceType,
    clusters: Vec<ClusterDescription>,
}

/// What a bridged device was added as. It takes another name while it is there; with another
/// kind or other features it is a new device, and with another sensor it is replaced on its
/// endpoint.
#[derive(Debug, Clone)]
struct Shape {
    kind: DeviceKind,
    features: Vec<PartFeature>,
    name: String,
    sensor: Option<Sensor>,
    /// Why the part has no sensor although its endpoint is one; `None` with a sensor and
    /// for an endpoint that is none.
    left_out: Option<&'static str>,
}

impl Shape {
    /// Whether the bridged device serves the attribute: every typed one of its kind, and of
    /// the raw ones those of its sensor.
    fn serves(&self, attribute: Attribute) -> bool {
        let Attribute::Raw(cluster, id) = attribute else {
            return true;
        };
        self.sensor.as_ref().is_some_and(|sensor| {
            sensor
                .clusters
                .iter()
                .any(|served| served.id == cluster && served.has_attribute(id))
        })
    }
}

struct Added {
    shape: Shape,
    handle: DeviceHandle,
}

/// The built-in adapter; see the [module documentation](self).
pub(crate) struct BridgedNodes {
    /// Where it writes down what became of every part.
    pub(crate) outcomes: Arc<Outcomes>,
}

impl Adapter for BridgedNodes {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(run(ctx, self.outcomes))
    }
}

struct Bridging {
    registrar: DeviceRegistrar,
    added: BTreeMap<(NodeId, EndpointId), Added>,
    /// The parts that could not be added, with the reason that was logged for them: said
    /// once per reason, not with every report.
    refused: BTreeMap<(NodeId, EndpointId), String>,
    /// A bridged part was taken off since the waiting parts were last tried.
    freed: bool,
    outcomes: Arc<Outcomes>,
}

impl Drop for Bridging {
    /// Whatever ended the adapter: what it wrote down is not true for longer than it runs.
    fn drop(&mut self) {
        self.outcomes.clear();
    }
}

/// Says why a part that is bridged on has no Electrical Sensor although its endpoint is one.
fn without_sensor(node: NodeId, endpoint: EndpointId, reason: &str) {
    info!(
        node = node.raw(),
        endpoint = endpoint.raw(),
        reason,
        "the part is bridged on without its electrical sensor"
    );
}

fn shape_of(state: &ControlledState, part: &ControlledPart) -> Shape {
    let name = match part.label.as_deref() {
        Some(label) => part_name(&state.device.name, label),
        None => state.device.name.chars().take(MAX_NAME).collect(),
    };
    // What of the sensor can be served with the values that are there. Nothing waits for
    // the rest: it comes with the report that brings it.
    let (sensor, left_out) = match &part.electrical {
        Electrical::None => (None, None),
        Electrical::LeftOut(why) => (None, Some(*why)),
        Electrical::Sensor(sensor) => {
            match sensor.served(|attribute| state.values.get(&(part.endpoint, attribute))) {
                Ok(clusters) => (
                    Some(Sensor {
                        device_type: sensor.device_type,
                        clusters,
                    }),
                    None,
                ),
                Err(why) => (None, Some(why)),
            }
        }
    };
    Shape {
        kind: part.kind,
        features: part.features.clone(),
        name,
        sensor,
        left_out,
    }
}

impl Bridging {
    async fn forget(&mut self, node: NodeId, endpoint: EndpointId) {
        self.refused.remove(&(node, endpoint));
        self.outcomes.forget(node, endpoint);
        let was_added = self.added.remove(&(node, endpoint)).is_some();
        self.freed |= was_added;
        let Some(key) = key_of(node, endpoint) else {
            return;
        };
        match self.registrar.forget(&key).await {
            Ok(()) => {
                if was_added {
                    info!(
                        node = node.raw(),
                        endpoint = endpoint.raw(),
                        "part no longer bridged on"
                    );
                }
            }
            Err(error) => debug!(
                node = node.raw(),
                endpoint = endpoint.raw(),
                %error,
                "a bridged part could not be forgotten"
            ),
        }
    }

    /// Gives the bridged device of a part another name while it stays on the node. When the
    /// bridge does not take it, the next state of the node tries it again.
    async fn rename(&mut self, node: NodeId, endpoint: EndpointId, name: String) {
        let Some(added) = self.added.get_mut(&(node, endpoint)) else {
            return;
        };
        match added.handle.set_name(name.as_str()).await {
            Ok(()) => added.shape.name = name,
            Err(error) => debug!(
                node = node.raw(),
                endpoint = endpoint.raw(),
                %error,
                "a bridged part did not get its new name"
            ),
        }
    }

    /// Adds the part as a bridged device, if the device has reported what its kind requires.
    async fn add(
        &mut self,
        state: &ControlledState,
        part: &ControlledPart,
        shape: Shape,
        devices: &ControlledDevices,
    ) {
        let node = state.device.node;
        let endpoint = part.endpoint;
        let known = |attribute: &Attribute| state.values.contains_key(&(endpoint, *attribute));
        let required = part.kind.required_attributes_with(&part.features);
        if !required.iter().all(known) {
            // Not yet: the device has not reported everything. Nothing is made up.
            return;
        }
        let Some(key) = key_of(node, endpoint) else {
            return;
        };
        let mut spec = DeviceSpec::single(key, shape.name.clone(), part.kind);
        spec.parts[0].features.clone_from(&part.features);
        if let Some(sensor) = &shape.sensor {
            spec.parts[0].device_types.push(sensor.device_type);
            spec.parts[0].extra_clusters.clone_from(&sensor.clusters);
        }
        let spec = Arc::new(spec);
        // The values of the sensor are all required: its clusters list what has a value.
        let values = |only_required: bool| {
            state
                .values
                .iter()
                .filter(|((of, attribute), _)| {
                    *of == endpoint
                        && shape.serves(*attribute)
                        && (!only_required
                            || required.contains(attribute)
                            || matches!(attribute, Attribute::Raw(..)))
                })
                .fold(InitialValues::new(), |initial, ((_, attribute), value)| {
                    initial.with(0, *attribute, value.clone())
                })
        };
        let options = DeviceOptions::new().with_confirm_commands(true);
        // Everything the device reported; where the bridge does not take one of the
        // optional values, what the kind requires.
        let mut result = self
            .registrar
            .add_with(Arc::clone(&spec), values(false), options)
            .await;
        if result.is_err() {
            result = self.registrar.add_with(spec, values(true), options).await;
        }
        match result {
            Ok(handle) => {
                self.refused.remove(&(node, endpoint));
                if let Err(error) = handle.set_reachable(state.reachable).await {
                    debug!(node = node.raw(), endpoint = endpoint.raw(), %error, "reachability not set");
                }
                info!(
                    node = node.raw(),
                    endpoint = endpoint.raw(),
                    kind = part.kind.name(),
                    electrical_sensor = shape.sensor.is_some(),
                    "part bridged on"
                );
                if let Some(reason) = shape.left_out {
                    without_sensor(node, endpoint, reason);
                }
                self.added.insert((node, endpoint), Added { shape, handle });
                self.outcomes.set(node, endpoint, Outcome::Bridged);
            }
            Err(error) => {
                let outcome = Outcome::of_refusal(&error);
                self.outcomes.set(node, endpoint, outcome);
                let reason = chain(&error);
                if self.refused.get(&(node, endpoint)) != Some(&reason) {
                    self.refused.insert((node, endpoint), reason.clone());
                    let needed = (outcome == Outcome::NoRoom)
                        .then(|| self.outcomes.limit_for(self.waiting(devices)))
                        .flatten();
                    match needed {
                        Some(needed) => warn!(
                            node = node.raw(),
                            endpoint = endpoint.raw(),
                            reason = %reason,
                            "a part cannot be bridged on; the others are not concerned. Set \
                             `node.max_endpoints` to at least {needed} and restart the service"
                        ),
                        None => warn!(
                            node = node.raw(),
                            endpoint = endpoint.raw(),
                            reason = %reason,
                            "a part cannot be bridged on; the others are not concerned"
                        ),
                    }
                }
            }
        }
    }

    /// How many parts wait for an endpoint: those that are switched on and not on the node,
    /// without those refused for another reason.
    fn waiting(&self, devices: &ControlledDevices) -> usize {
        devices
            .snapshot()
            .iter()
            .flat_map(|state| {
                let node = state.device.node;
                state
                    .device
                    .parts
                    .iter()
                    .filter(|part| part.bridged)
                    .map(move |part| (node, part.endpoint))
            })
            .filter(|key| !self.added.contains_key(key))
            .filter(|(node, endpoint)| self.outcomes.get(*node, *endpoint) != Outcome::Refused)
            .count()
    }

    /// The parts that are not bridged on for lack of an endpoint, in the order node,
    /// endpoint.
    fn without_room(&self) -> impl Iterator<Item = (NodeId, EndpointId)> + '_ {
        self.refused
            .keys()
            .copied()
            .filter(|(node, endpoint)| self.outcomes.get(*node, *endpoint) == Outcome::NoRoom)
    }

    /// Tries the parts without room again, as the picture has them now: a part that was
    /// switched off meanwhile or whose node is gone is not tried. One that still finds no
    /// room stays as it is, and the log, which has said it, says nothing.
    async fn retry(&mut self, devices: &ControlledDevices) {
        let waiting: Vec<(NodeId, EndpointId)> = self.without_room().collect();
        for (node, endpoint) in waiting {
            let Some(state) = devices.device(node) else {
                continue;
            };
            let Some(part) = state.device.part(endpoint).filter(|part| part.bridged) else {
                continue;
            };
            self.add(&state, part, shape_of(&state, part), devices)
                .await;
        }
    }

    /// Tries the parts without room if a part was taken off.
    async fn retry_freed(&mut self, devices: &ControlledDevices) {
        if std::mem::take(&mut self.freed) {
            self.retry(devices).await;
        }
    }

    /// Brings the bridged devices of one node in line with its state.
    async fn sync(&mut self, state: &ControlledState, devices: &ControlledDevices) {
        let node = state.device.node;
        // What is added and no longer a bridged part of the node.
        let gone: Vec<EndpointId> = self
            .added
            .keys()
            .chain(self.refused.keys())
            .filter(|(of, endpoint)| {
                *of == node
                    && !state
                        .device
                        .part(*endpoint)
                        .is_some_and(|part| part.bridged)
            })
            .map(|(_, endpoint)| *endpoint)
            .collect();
        for endpoint in gone {
            self.forget(node, endpoint).await;
        }
        // What waited gets the room before what is switched on only now.
        self.retry_freed(devices).await;
        for part in state.device.parts.iter().filter(|part| part.bridged) {
            let shape = shape_of(state, part);
            let current = self.added.get(&(node, part.endpoint));
            match current {
                Some(added)
                    if added.shape.kind == shape.kind
                        && added.shape.features == shape.features
                        && added.shape.sensor != shape.sensor =>
                {
                    // The same device with another sensor: replaced under its key, so that
                    // it keeps its endpoint. Should the bridge refuse it, it is not there.
                    self.added.remove(&(node, part.endpoint));
                    self.add(state, part, shape, devices).await;
                    if !self.added.contains_key(&(node, part.endpoint))
                        && let Some(key) = key_of(node, part.endpoint)
                    {
                        // Not replaced: what was served is no longer true.
                        let _ = self.registrar.remove(&key).await;
                    }
                }
                Some(added)
                    if added.shape.kind == shape.kind && added.shape.features == shape.features =>
                {
                    // Still without its sensor, for another reason: said once.
                    let (left_out, renamed) = (shape.left_out, added.shape.name != shape.name);
                    if left_out != added.shape.left_out {
                        if let Some(reason) = left_out {
                            without_sensor(node, part.endpoint, reason);
                        }
                        if let Some(added) = self.added.get_mut(&(node, part.endpoint)) {
                            added.shape.left_out = left_out;
                        }
                    }
                    if renamed {
                        self.rename(node, part.endpoint, shape.name).await;
                    }
                    self.values_of(state, part.endpoint).await;
                }
                Some(_) => {
                    // Another kind or other features: a new device.
                    self.forget(node, part.endpoint).await;
                    self.add(state, part, shape, devices).await;
                }
                None => self.add(state, part, shape, devices).await,
            }
        }
        self.reachable(node, state.reachable).await;
    }

    /// Sets every value of a part that differs from what the bridged device has.
    async fn values_of(&self, state: &ControlledState, endpoint: EndpointId) {
        let Some(added) = self.added.get(&(state.device.node, endpoint)) else {
            return;
        };
        for ((of, attribute), value) in &state.values {
            if *of == endpoint
                && added.shape.serves(*attribute)
                && added.handle.value(0, *attribute).as_ref() != Some(value)
            {
                self.set(state.device.node, endpoint, *attribute, value.clone())
                    .await;
            }
        }
    }

    async fn set(&self, node: NodeId, endpoint: EndpointId, attribute: Attribute, value: Value) {
        let Some(added) = self.added.get(&(node, endpoint)) else {
            return;
        };
        if let Err(error) = added.handle.set(0, attribute, value).await {
            // By its name only: the value stays out of the log.
            debug!(
                node = node.raw(),
                endpoint = endpoint.raw(),
                ?attribute,
                %error,
                "a reported value was not taken by the bridge"
            );
        }
    }

    async fn reachable(&self, node: NodeId, reachable: bool) {
        for ((of, endpoint), added) in &self.added {
            if *of == node
                && added.handle.is_reachable() != reachable
                && let Err(error) = added.handle.set_reachable(reachable).await
            {
                debug!(node = node.raw(), endpoint = endpoint.raw(), %error, "reachability not set");
            }
        }
    }

    /// Brings everything in line with a snapshot. With `complete`, what this adapter owns
    /// and the snapshot does not have as a bridged part is forgotten.
    async fn resync(
        &mut self,
        snapshot: &[ControlledState],
        complete: bool,
        devices: &ControlledDevices,
    ) {
        for state in snapshot {
            self.sync(state, devices).await;
        }
        if !complete {
            return;
        }
        let wanted = |node: NodeId, endpoint: EndpointId| {
            snapshot
                .iter()
                .find(|state| state.device.node == node)
                .and_then(|state| state.device.part(endpoint))
                .is_some_and(|part| part.bridged)
        };
        let stale: Vec<(NodeId, EndpointId)> = self
            .registrar
            .keys()
            .iter()
            .filter_map(part_of)
            .chain(self.added.keys().copied())
            .chain(self.refused.keys().copied())
            .filter(|(node, endpoint)| !wanted(*node, *endpoint))
            .collect();
        for (node, endpoint) in stale {
            self.forget(node, endpoint).await;
        }
    }

    /// Applies a change of the picture. `true` when it brought everything in line with a
    /// picture that was complete: every part the host knows is added then.
    async fn apply(&mut self, change: ControlledChange, devices: &ControlledDevices) -> bool {
        let mut complete = false;
        match change {
            ControlledChange::Device(state) => self.sync(&state, devices).await,
            ControlledChange::Removed(node) => {
                let parts: Vec<EndpointId> = self
                    .added
                    .keys()
                    .chain(self.refused.keys())
                    .filter(|(of, _)| *of == node)
                    .map(|(_, endpoint)| *endpoint)
                    .collect();
                for endpoint in parts {
                    self.forget(node, endpoint).await;
                }
            }
            ControlledChange::Values { node, values } => {
                let mut waiting = false;
                // A value of a sensor that the bridged device does not serve, or one it
                // serves that is gone: what can be served of the sensor may differ now.
                let mut reshaped = false;
                for change in values {
                    let Some(added) = self.added.get(&(node, change.endpoint)) else {
                        waiting = true;
                        continue;
                    };
                    let raw = matches!(change.attribute, Attribute::Raw(..));
                    match change.value {
                        Some(value) if added.shape.serves(change.attribute) => {
                            self.set(node, change.endpoint, change.attribute, value)
                                .await;
                        }
                        _ => reshaped |= raw,
                    }
                }
                // A part that waited for its values may have them now.
                if (waiting || reshaped)
                    && let Some(state) = devices.device(node)
                {
                    let pending = state.device.parts.iter().any(|part| {
                        part.bridged && !self.added.contains_key(&(node, part.endpoint))
                    });
                    if pending || reshaped {
                        self.sync(&state, devices).await;
                    }
                }
            }
            ControlledChange::Event {
                node,
                endpoint,
                event,
            } => {
                if let Some(added) = self.added.get(&(node, endpoint))
                    && let Err(error) = added.handle.emit(0, event).await
                {
                    debug!(node = node.raw(), endpoint = endpoint.raw(), %error, "an event was not passed on");
                }
            }
            ControlledChange::Reachable { node, reachable } => {
                self.reachable(node, reachable).await;
            }
            ControlledChange::Ready | ControlledChange::Lagged => {
                // Asked before the snapshot is taken: a picture that becomes ready in
                // between must not make a snapshot count as complete that is not, or the
                // parts it lacks would be forgotten.
                complete = devices.is_ready();
                let snapshot = devices.snapshot();
                self.resync(&snapshot, complete, devices).await;
            }
            _ => {}
        }
        self.retry_freed(devices).await;
        complete
    }

    async fn all_unreachable(&self) {
        for ((node, endpoint), added) in &self.added {
            if let Err(error) = added.handle.set_reachable(false).await {
                debug!(node = node.raw(), endpoint = endpoint.raw(), %error, "reachability not set");
            }
        }
    }
}

/// An error with what caused it, in one line.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Passes a command of a Matter controller to the device and answers it.
fn command(event: CommandEvent, devices: &ControlledDevices) {
    let CommandEvent {
        key,
        command,
        confirmation,
        ..
    } = event;
    // The bridge serves these itself; they are nothing the device is told.
    if !command.confirmable() {
        // The clusters a part passes on are read: they take no write and no command, and
        // the controller is told at once instead of after the response timeout.
        let refusal = match command {
            DeviceCommand::Write { response, .. } => Some((response, Status::UnsupportedWrite)),
            DeviceCommand::Raw { response, .. } => Some((response, Status::UnsupportedCommand)),
            _ => None,
        };
        if let Some((response, status)) = refusal {
            debug!(
                key = key.as_str(),
                "a write or a command the bridged part does not serve"
            );
            tokio::spawn(async move {
                if let Err(error) = response.fail(status).await {
                    debug!(%error, "a refusal was answered late");
                }
            });
        }
        return;
    }
    let Some((node, endpoint)) = part_of(&key) else {
        return;
    };
    // Asked here, in the order the commands came; awaited in a task of its own, so that a
    // device that takes its time holds up nothing else.
    let asked = devices.command(node, endpoint, &command);
    tokio::spawn(async move {
        let result = asked.await;
        let answered = match (&result, confirmation) {
            (Ok(()), Some(confirmation)) => confirmation.confirm().await.map(|_| ()),
            (Err(error), Some(confirmation)) => confirmation.fail(status_of(error)).await,
            (_, None) => Ok(()),
        };
        if let Err(error) = &result {
            warn!(
                node = node.raw(),
                endpoint = endpoint.raw(),
                reason = %error,
                "a command for a bridged part was not taken by the device"
            );
        }
        if let Err(error) = answered {
            // The controller got its answer already: the response timeout passed.
            debug!(node = node.raw(), endpoint = endpoint.raw(), %error, "a command was answered late");
        }
    });
}

/// Ends at `deadline`; never, and with no timer, when there is none.
async fn due(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn run(ctx: AdapterContext, outcomes: Arc<Outcomes>) -> Result<(), Error> {
    let mut shutdown = ctx.shutdown();
    let Some(devices) = ctx.controlled() else {
        // No controller: nothing to bridge on.
        ctx.devices().all_added();
        ctx.set_health(Health::Healthy);
        shutdown.await;
        return Ok(());
    };
    let mut commands = ctx.commands();
    // Asked before the snapshot is taken: a picture that was complete then is complete in
    // the snapshot.
    let mut through = devices.is_ready();
    let (snapshot, mut changes) = devices.watch();
    let mut bridging = Bridging {
        registrar: ctx.devices(),
        added: BTreeMap::new(),
        refused: BTreeMap::new(),
        freed: false,
        outcomes,
    };
    bridging.resync(&snapshot, through, &devices).await;
    bridging.retry_freed(&devices).await;
    drop(snapshot);
    if through {
        bridging.registrar.all_added();
    }
    ctx.set_health(Health::Healthy);
    // When the parts without room are tried next; set only while there are any.
    let mut retry_at: Option<Instant> = None;
    loop {
        retry_at = bridging
            .without_room()
            .next()
            .map(|_| retry_at.unwrap_or_else(|| Instant::now() + RETRY_INTERVAL));
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            // Before the changes, which must not hold it up; it is ready once a minute only.
            () = due(retry_at) => {
                retry_at = None;
                bridging.retry(&devices).await;
            }
            change = changes.next() => match change {
                Some(change) => {
                    // The registry is loaded: every part that was bridged on before the
                    // restart is added from what is stored, before any device was asked.
                    // An adapter that did not keep up is told that it lagged instead of
                    // that the picture is ready, and finds it complete all the same.
                    let loaded = bridging.apply(change, &devices).await;
                    if loaded && !through {
                        through = true;
                        bridging.registrar.all_added();
                    }
                }
                None => {
                    // The controller stopped, or never started: its devices are absent,
                    // not gone, and the node does not wait for them.
                    bridging.registrar.all_added();
                    bridging.all_unreachable().await;
                    shutdown.await;
                    break;
                }
            },
            event = commands.next() => match event {
                Some(event) => command(event, &devices),
                None => break,
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_name_their_part() {
        let key = key_of(NodeId::new(0x1_0000_0002), EndpointId::new(7)).unwrap();
        assert_eq!(key.as_str(), "node:4294967298:7");
        assert_eq!(
            part_of(&key),
            Some((NodeId::new(0x1_0000_0002), EndpointId::new(7)))
        );
        for other in ["lamp", "node:", "node:1", "node:x:1", "node:1:70000"] {
            assert_eq!(part_of(&DeviceKey::new(other).unwrap()), None, "{other}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_deadline_no_timer_runs() {
        // A paused clock jumps to the next timer there is: with none behind `due`, to the
        // one of the timeout.
        let start = Instant::now();
        let day = Duration::from_secs(86_400);
        assert!(tokio::time::timeout(day, due(None)).await.is_err());
        assert_eq!(start.elapsed(), day);
        due(Some(Instant::now() + RETRY_INTERVAL)).await;
        assert_eq!(start.elapsed(), day + RETRY_INTERVAL);
    }

    #[test]
    fn a_refusal_of_the_device_is_the_status_the_controller_gets() {
        assert_eq!(
            status_of(&SetError::Refused(Status::ConstraintError.code())),
            Status::ConstraintError
        );
        assert_eq!(status_of(&SetError::Refused(0)), Status::Failure);
        assert_eq!(status_of(&SetError::Refused(0x6f)), Status::Failure);
        assert_eq!(status_of(&SetError::Busy), Status::Busy);
        assert_eq!(status_of(&SetError::Unreachable), Status::Failure);
    }
}
