//! The devices the controller commissioned, kept on the broker: the part of the adapter's
//! runner that follows them.
//!
//! The mirror watches the controlled devices of the adapter contract and keeps one picture:
//! every retained topic the instance owns for them, with its payload. Whatever differs
//! from what was last sent is marked and sent as far as the client's request queue takes
//! it, so a burst of changes never loses the last value of a topic and never grows beyond
//! the number of topics. A new connection sends the whole picture again.
//!
//! What the broker still holds from an earlier run is cleaned up once per connection, as
//! soon as the host has loaded its devices: the mirror subscribes to its own retained
//! topics and deletes every retained message whose topic the picture lacks. It deletes
//! nothing outside `<name>/status/nodes/` and its own discovery topics, and nothing before
//! the picture is complete.
//!
//! [`nodes`](crate::nodes) and [`discovery`](crate::discovery) say what the topics are.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use matter_rs_adapter_api::controlled::{
    ControlledChange, ControlledChanges, ControlledDevices, ControlledState, SetError,
};
use matter_rs_adapter_api::{AdapterContext, BoxFuture};
use matter_rs_bridge::Attribute;
use matter_rs_engine::NodeId;
use rumqttc::{AsyncClient, QoS};
use serde_json::Value as Json;
use tokio::time::Instant;

use crate::config::Config;
use crate::{discovery, instance, nodes, payload, service_update};

/// How long the mirror listens for the retained messages of an earlier run after it
/// subscribed to them. A broker sends them right behind the subscription.
const SWEEP: Duration = Duration::from_secs(10);

/// The most actions of buttons that wait for the client's request queue; older ones are
/// dropped, an action that arrives late says nothing.
const MAX_ACTIONS: usize = 256;

/// A retained topic of the picture.
struct Retained {
    /// What the payload says, to see whether it changed.
    value: Json,
    /// The payload as it is published.
    text: String,
}

/// The clean-up of this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sweep {
    /// Not begun: there is no connection, or the host has not loaded its devices yet.
    Waiting,
    /// Subscribed to the instance's own retained topics until then.
    Running(Instant),
    /// Done for this connection.
    Done,
}

/// A retained topic a node has: the topic, its value, and whether it is a status.
type Wanted = (String, Json, bool);

pub(crate) struct Mirror {
    /// The adapter instance, for the log.
    label: String,
    /// The instance name on the broker.
    name: String,
    /// Whether nodes are shown at all (`mirror_nodes`).
    shown: bool,
    json_payloads: bool,
    ha_discovery: bool,
    ha_prefix: String,
    devices: ControlledDevices,
    changes: ControlledChanges,
    /// The host stopped: no change follows.
    ended: bool,
    ready: bool,
    connected: bool,
    nodes: BTreeMap<NodeId, ControlledState>,
    /// The mirrored nodes by their topic name.
    by_topic: HashMap<String, NodeId>,
    /// The retained topics of every node.
    owned: HashMap<NodeId, Vec<String>>,
    /// The picture: every retained topic with its payload.
    retained: HashMap<String, Retained>,
    /// The topics whose payload on the broker is not the picture's, in the order they
    /// changed, each once.
    dirty: VecDeque<String>,
    queued: HashSet<String>,
    /// The discovery topics among them. They wait until every status is sent: the message
    /// of a node says which version its update button installs, and nobody is to press it
    /// while the broker still shows the version before.
    dirty_discovery: VecDeque<String>,
    /// Actions of buttons that are not sent yet: topic and payload.
    actions: VecDeque<(String, String)>,
    sweep: Sweep,
    /// Whether the `set` topics of the nodes are still to be subscribed.
    subscribe_set: bool,
    /// The discovery topic of the instance's own device, when the instance has none: what an
    /// earlier run left there is deleted.
    abandoned: Option<String>,
}

impl Mirror {
    /// The mirror of an adapter whose host controls devices; `None` in a bridge.
    /// `service_updates` says whether the host tells of updates of the service itself.
    pub(crate) fn start(
        ctx: &AdapterContext,
        config: &Config,
        service_updates: bool,
    ) -> Option<Self> {
        let devices = ctx.controlled()?;
        let (snapshot, changes) = devices.watch();
        let mut mirror = Self {
            label: ctx.instance().to_string(),
            name: config.name.clone(),
            shown: config.mirror_nodes,
            json_payloads: config.json_payloads,
            ha_discovery: config.ha_discovery,
            ha_prefix: config.ha_prefix.clone(),
            ready: devices.is_ready(),
            devices,
            changes,
            ended: false,
            connected: false,
            nodes: BTreeMap::new(),
            by_topic: HashMap::new(),
            owned: HashMap::new(),
            retained: HashMap::new(),
            dirty: VecDeque::new(),
            queued: HashSet::new(),
            dirty_discovery: VecDeque::new(),
            actions: VecDeque::new(),
            sweep: Sweep::Waiting,
            subscribe_set: false,
            abandoned: (!service_updates)
                .then(|| service_update::config_topic(&config.ha_prefix, &config.name)),
        };
        mirror.replace(snapshot);
        Some(mirror)
    }

    /// Waits for the next change of the controlled devices and applies it to the picture.
    /// Never returns for an adapter without a mirror or once the host has stopped.
    pub(crate) async fn changed(mirror: &mut Option<Self>) {
        let Some(mirror) = mirror.as_mut().filter(|mirror| !mirror.ended) else {
            return core::future::pending().await;
        };
        match mirror.changes.next().await {
            Some(change) => mirror.apply(change),
            None => mirror.ended = true,
        }
    }

    fn apply(&mut self, change: ControlledChange) {
        match change {
            ControlledChange::Device(state) => {
                let node = state.device.node;
                self.nodes.insert(node, state);
                self.refresh(node);
            }
            ControlledChange::Removed(node) => {
                self.nodes.remove(&node);
                self.refresh(node);
            }
            ControlledChange::Values { node, values } => {
                let Some(state) = self.nodes.get_mut(&node) else {
                    return;
                };
                // The clusters a part passes on to the bridge (its electrical sensor) are
                // no item: what the broker shows of them are the readings. They are not
                // kept, and a report that brings nothing else touches no topic.
                let mut shown = false;
                for change in values {
                    if matches!(change.attribute, Attribute::Raw(..)) {
                        continue;
                    }
                    shown = true;
                    let key = (change.endpoint, change.attribute);
                    match change.value {
                        Some(value) => {
                            state.values.insert(key, value);
                        }
                        None => {
                            state.values.remove(&key);
                        }
                    }
                }
                if shown {
                    self.refresh(node);
                }
            }
            ControlledChange::Readings { node, readings } => {
                let Some(state) = self.nodes.get_mut(&node) else {
                    return;
                };
                for change in readings {
                    let key = (change.endpoint, change.reading);
                    match change.value {
                        Some(value) => {
                            state.readings.insert(key, value);
                        }
                        None => {
                            state.readings.remove(&key);
                        }
                    }
                }
                self.refresh(node);
            }
            ControlledChange::Reachable { node, reachable } => {
                let Some(state) = self.nodes.get_mut(&node) else {
                    return;
                };
                state.reachable = reachable;
                self.refresh(node);
            }
            ControlledChange::Update { node, update } => {
                let Some(state) = self.nodes.get_mut(&node) else {
                    return;
                };
                state.update = update;
                self.refresh(node);
            }
            ControlledChange::Event {
                node,
                endpoint,
                event,
            } => {
                let action = self
                    .nodes
                    .get(&node)
                    .filter(|state| self.shown && state.device.mirrored)
                    .and_then(|state| {
                        let part = state.device.part(endpoint)?;
                        let action = part.action(&event)?;
                        Some((
                            nodes::part_topic(&state.device.topic, endpoint, nodes::ACTION),
                            action.to_string(),
                        ))
                    });
                if let Some((topic, action)) = action {
                    self.action(&topic, &action);
                }
            }
            ControlledChange::Ready => self.ready = true,
            ControlledChange::Lagged => {
                self.ready = self.devices.is_ready();
                self.replace(self.devices.snapshot());
            }
            // A change this version does not know changes nothing it shows.
            _ => {}
        }
    }

    /// Takes a snapshot for the picture.
    fn replace(&mut self, snapshot: Vec<ControlledState>) {
        let mut nodes: Vec<NodeId> = self.nodes.keys().copied().collect();
        self.nodes = snapshot
            .into_iter()
            .map(|state| (state.device.node, state))
            .collect();
        nodes.extend(self.nodes.keys().copied());
        nodes.sort_unstable();
        nodes.dedup();
        // First every node gives up what it no longer has, then every node publishes what
        // it has: a topic name that went from one node to another in the meantime is the
        // new node's, whichever of the two comes first.
        let wanted: Vec<(NodeId, Vec<Wanted>)> = nodes
            .into_iter()
            .map(|node| {
                let wanted = self.wanted(node);
                self.give_up(node, &wanted);
                (node, wanted)
            })
            .collect();
        for (node, wanted) in wanted {
            self.publish(node, wanted);
        }
    }

    /// Brings the topics of a node in line with its state: what it no longer has is
    /// deleted, what changed is published.
    fn refresh(&mut self, node: NodeId) {
        let wanted = self.wanted(node);
        self.give_up(node, &wanted);
        self.publish(node, wanted);
    }

    /// The retained topics a node has by its state, with their values.
    fn wanted(&self, node: NodeId) -> Vec<Wanted> {
        let mut wanted: Vec<Wanted> = Vec::new();
        if let Some(state) = self.nodes.get(&node).filter(|_| self.shown) {
            for (topic, value) in nodes::status_of(state) {
                wanted.push((format!("{}/status/{topic}", self.name), value, true));
            }
            if self.ha_discovery {
                let instance = discovery::Instance {
                    name: &self.name,
                    json_payloads: self.json_payloads,
                    version: env!("CARGO_PKG_VERSION"),
                };
                if let Some(document) =
                    discovery::document(instance, &state.device, state.update.as_deref())
                {
                    let topic = discovery::config_topic(&self.ha_prefix, &self.name, node);
                    wanted.push((topic, document, false));
                }
            }
        }
        wanted
    }

    /// Takes from the picture what the node had and no longer has, and its topic name.
    /// What it keeps stays its own until [`publish`](Self::publish) says what it has now.
    fn give_up(&mut self, node: NodeId, wanted: &[Wanted]) {
        self.by_topic.retain(|_, owner| *owner != node);
        let Some(owned) = self.owned.remove(&node) else {
            return;
        };
        let mut kept = Vec::new();
        for topic in owned {
            if wanted.iter().any(|(wanted, _, _)| *wanted == topic) {
                kept.push(topic);
            } else {
                self.retained.remove(&topic);
                self.mark(topic);
            }
        }
        if !kept.is_empty() {
            self.owned.insert(node, kept);
        }
    }

    /// Puts what the node has into the picture, with its topic name.
    fn publish(&mut self, node: NodeId, wanted: Vec<Wanted>) {
        if let Some(state) = self
            .nodes
            .get(&node)
            .filter(|state| self.shown && state.device.mirrored)
        {
            self.by_topic.insert(state.device.topic.clone(), node);
        }
        self.owned.remove(&node);
        let mut topics = Vec::with_capacity(wanted.len());
        for (topic, value, status) in wanted {
            topics.push(topic.clone());
            if self
                .retained
                .get(&topic)
                .is_some_and(|known| known.value == value)
            {
                continue;
            }
            let text = if !status {
                value.to_string()
            } else if self.json_payloads {
                // The moment the value was taken, which is also when it last changed: an
                // unchanged value is not published again.
                let now = instance::now_millis();
                payload::encode_status(value.clone(), now, now)
            } else {
                payload::encode_plain(&value)
            };
            self.retained
                .insert(topic.clone(), Retained { value, text });
            self.mark(topic);
        }
        if !topics.is_empty() {
            self.owned.insert(node, topics);
        }
    }

    /// Notes that the broker does not have the picture's payload of `topic`.
    fn mark(&mut self, topic: String) {
        // Without a connection nothing waits: the next one sends the whole picture and
        // cleans up behind it.
        if self.connected && self.queued.insert(topic.clone()) {
            self.enqueue(topic);
        }
    }

    fn enqueue(&mut self, topic: String) {
        if discovery::own_device(&self.ha_prefix, &self.name, &topic).is_some() {
            self.dirty_discovery.push_back(topic);
        } else {
            self.dirty.push_back(topic);
        }
    }

    fn action(&mut self, topic: &str, action: &str) {
        if !self.connected {
            return;
        }
        let value = Json::from(action);
        let text = if self.json_payloads {
            let now = instance::now_millis();
            payload::encode_status(value, now, now)
        } else {
            payload::encode_plain(&value)
        };
        if self.actions.len() >= MAX_ACTIONS {
            self.actions.pop_front();
            log::debug!(
                "{}: dropped an action that could not be sent in time",
                self.label
            );
        }
        self.actions
            .push_back((format!("{}/status/{topic}", self.name), text));
    }

    /// A new connection: the broker gets the whole picture.
    pub(crate) fn on_connected(&mut self) {
        self.connected = true;
        self.actions.clear();
        let mut topics: Vec<String> = self.retained.keys().cloned().collect();
        topics.sort_unstable();
        self.queued = topics.iter().cloned().collect();
        self.dirty.clear();
        self.dirty_discovery.clear();
        for topic in topics {
            self.enqueue(topic);
        }
        self.sweep = Sweep::Waiting;
        self.subscribe_set = self.shown;
    }

    /// The connection is gone, and with it what waited for it.
    pub(crate) fn on_lost(&mut self) {
        self.connected = false;
        self.dirty.clear();
        self.dirty_discovery.clear();
        self.queued.clear();
        self.actions.clear();
        self.sweep = Sweep::Waiting;
        self.subscribe_set = false;
    }

    fn sweep_filters(&self) -> [String; 2] {
        [
            format!("{}/status/{}/#", self.name, nodes::LEVEL),
            format!("{}/device/+/config", self.ha_prefix),
        ]
    }

    /// Sends what is due as far as the client's request queue takes it, and names the
    /// topics to subscribe and to unsubscribe. Called with every network event and after
    /// every change.
    pub(crate) fn pump(
        &mut self,
        client: &AsyncClient,
        subscribe: &mut Vec<String>,
        unsubscribe: &mut VecDeque<String>,
    ) {
        if !self.connected {
            return;
        }
        if self.subscribe_set {
            self.subscribe_set = false;
            subscribe.push(format!("{}/set/{}/#", self.name, nodes::LEVEL));
            #[cfg(feature = "groups")]
            subscribe.push(format!("{}/set/{}/#", self.name, crate::groups::LEVEL));
        }
        if self.sweep == Sweep::Waiting && self.ready {
            subscribe.extend(self.sweep_filters());
            self.sweep = Sweep::Running(Instant::now() + SWEEP);
        }
        if let Sweep::Running(until) = self.sweep
            && Instant::now() >= until
        {
            unsubscribe.extend(self.sweep_filters());
            self.sweep = Sweep::Done;
        }
        while let Some((topic, text)) = self.actions.front() {
            if client
                .try_publish(topic.as_str(), QoS::AtMostOnce, false, text.as_str())
                .is_err()
            {
                return;
            }
            log::debug!("{}: mqtt > {topic} {text}", self.label);
            self.actions.pop_front();
        }
        while let Some(topic) = self.dirty.front().or(self.dirty_discovery.front()) {
            // A topic the picture lacks is deleted: an empty retained message.
            let text = self
                .retained
                .get(topic)
                .map_or("", |retained| retained.text.as_str());
            if client
                .try_publish(topic.as_str(), QoS::AtMostOnce, true, text)
                .is_err()
            {
                return;
            }
            log::debug!("{}: mqtt > {topic} {text}", self.label);
            self.queued.remove(topic);
            // The statuses go first, as they were looked at.
            if self.dirty.pop_front().is_none() {
                self.dirty_discovery.pop_front();
            }
        }
    }

    /// When [`pump`](Self::pump) is to be called at the latest: the end of the clean-up.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self.sweep {
            Sweep::Running(until) => Some(until),
            Sweep::Waiting | Sweep::Done => None,
        }
    }

    /// A message of the broker. `true` when the topic is one of the mirror's.
    pub(crate) fn on_message(&mut self, topic: &str, bytes: &[u8], retained: bool) -> bool {
        let Some(rest) = topic.strip_prefix(self.name.as_str()) else {
            // Not below the instance name: a discovery message, or nothing of the mirror's.
            if discovery::own_device(&self.ha_prefix, &self.name, topic).is_none()
                && self.abandoned.as_deref() != Some(topic)
            {
                return false;
            }
            self.swept(topic, bytes, retained);
            return true;
        };
        if let Some(rest) = rest
            .strip_prefix("/set/")
            .and_then(|rest| rest.strip_prefix(nodes::LEVEL))
            .and_then(|rest| rest.strip_prefix('/'))
        {
            self.on_set(topic, rest, bytes, retained);
            return true;
        }
        #[cfg(feature = "groups")]
        if let Some(rest) = rest
            .strip_prefix("/set/")
            .and_then(|rest| rest.strip_prefix(crate::groups::LEVEL))
            .and_then(|rest| rest.strip_prefix('/'))
        {
            self.on_group_set(topic, rest, bytes, retained);
            return true;
        }
        if rest
            .strip_prefix("/status/")
            .and_then(|rest| rest.strip_prefix(nodes::LEVEL))
            .is_some_and(|rest| rest.starts_with('/'))
        {
            self.swept(topic, bytes, retained);
            return true;
        }
        false
    }

    /// One of the instance's own retained topics, as the broker holds it.
    fn swept(&mut self, topic: &str, bytes: &[u8], retained: bool) {
        // What is not retained is the instance's own message coming back.
        if !retained
            || bytes.is_empty()
            || !matches!(self.sweep, Sweep::Running(_))
            || self.retained.contains_key(topic)
        {
            return;
        }
        log::info!(
            "{}: deleting {topic}, which is left from an earlier run and no longer shown",
            self.label
        );
        self.mark(topic.to_owned());
    }

    /// A `set` message for a group of the controller. Which groups there are, and whether
    /// one takes `set` messages, is the host's to say.
    #[cfg(feature = "groups")]
    fn on_group_set(&self, topic: &str, rest: &str, bytes: &[u8], retained: bool) {
        if retained {
            // The last `set` somebody retained is no request of this moment.
            log::warn!(
                "{}: ignored the retained set on {topic}; a `set` message must not be \
                 retained, clear it with an empty retained message",
                self.label
            );
            return;
        }
        let refuse = |reason: &dyn core::fmt::Display| {
            log::warn!(
                "{}: the set on {topic} was not carried out: {reason}",
                self.label
            );
        };
        let set = match crate::groups::parse_set_topic(rest) {
            Ok(set) => set,
            Err(reason) => return refuse(&reason),
        };
        let request = match crate::groups::set_of(set.item, bytes) {
            Ok(request) => request,
            Err(reason) => return refuse(&reason),
        };
        // Queued by the host in the order of the calls; the answer is awaited beside the
        // adapter. It says that the message for the group was sent: what the members did
        // arrives as the values they report.
        let answer = self.devices.group_set(set.group, request);
        self.report(topic, answer);
    }

    /// Awaits the answer to a `set` beside the adapter, which serves everything else
    /// meanwhile, and logs why it was not carried out when it was not.
    fn report(&self, topic: &str, answer: BoxFuture<'static, Result<(), SetError>>) {
        let label = self.label.clone();
        let topic = topic.to_owned();
        tokio::spawn(async move {
            if let Err(error) = answer.await {
                log::warn!("{label}: the set on {topic} was not carried out: {error}");
            }
        });
    }

    fn on_set(&mut self, topic: &str, rest: &str, bytes: &[u8], retained: bool) {
        if retained {
            // The last `set` somebody retained is no request of this moment.
            log::warn!(
                "{}: ignored the retained set on {topic}; a `set` message must not be \
                 retained, clear it with an empty retained message",
                self.label
            );
            return;
        }
        let refuse = |reason: &dyn core::fmt::Display| {
            log::warn!(
                "{}: the set on {topic} was not carried out: {reason}",
                self.label
            );
        };
        if let Some(node) = nodes::update_topic(rest) {
            let version = match nodes::version_of(bytes) {
                Ok(version) => version,
                Err(reason) => return refuse(&reason),
            };
            let Some(node) = self.by_topic.get(node) else {
                return refuse(&"no node has this topic name");
            };
            // The host installs this version if it is the one found for the node now. The
            // answer is there when the update has ended.
            let answer = self.devices.install_update(*node, version);
            self.report(topic, answer);
            return;
        }
        let set = match nodes::parse_set_topic(rest) {
            Ok(set) => set,
            Err(reason) => return refuse(&reason),
        };
        let Some(state) = self
            .by_topic
            .get(set.node)
            .and_then(|node| self.nodes.get(node))
        else {
            return refuse(&"no node has this topic name");
        };
        let Some(part) = state.device.part(set.endpoint) else {
            return refuse(&"the node has no part on this endpoint");
        };
        let request = match nodes::set_of(part, set.item, bytes) {
            Ok(request) => request,
            Err(reason) => return refuse(&reason),
        };
        // Queued here, so the sets of a node go out in the order they arrived; the answer
        // is awaited beside the adapter, which serves the other nodes meanwhile.
        let answer = self.devices.set(state.device.node, set.endpoint, &request);
        self.report(topic, answer);
    }
}
