//! The groups of the controller in the running service (Cargo feature `groups`).
//!
//! `matter-rs-controller` keeps the list of the groups and knows what is due on each member
//! device; this module drives it:
//!
//! - [`Part`] belongs to the actor. It answers the requests about groups from memory, starts
//!   one task per device that has something due, and takes in how that went. The actor never
//!   waits for a device.
//! - [`Sender`] holds the keys the engine sends with and sends the commands. It is shared by
//!   the requests of the operator and by the adapters, and it puts every change of a key and
//!   every command into one order, so a command asked for after a key changed leaves with
//!   the new key.
//!
//! # When a device is asked
//!
//! After every change that concerns it, when its subscription stands again (the device is
//! back, or the service was restarted), and every [`RETRY`] while something is still due on
//! a device that is reachable. One task per device at a time; a change that arrives while
//! one runs is carried out by the next. A device that is not reachable is not asked: its
//! members stay pending and say so.
//!
//! # Answers
//!
//! A request that changes members answers when the devices it concerns were asked once, or
//! after the time the request allows, whichever is first, and says where every member
//! stands: `done`, `pending` with the reason, or `refused` with the kind and the reason.
//!
//! # Secrets
//!
//! The key of a group comes from the system's random source, goes to the list, the engine
//! and the member devices, and is in no answer, no log line and no failure of this module.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_controller::NodeState;
use matter_rs_controller::groups::device::{self, NodeOutcome, RefusalKind};
use matter_rs_controller::groups::{
    Group, GroupAction, GroupChange, Groups, Key, MAX_GROUPS, MAX_MEMBERS, Member, MemberState,
    NodeTask, Pending,
};
use matter_rs_engine::{
    ClusterId, ControllerRunning, EndpointId, Error as EngineError, GroupId, GroupKey, NodeId,
    Secret, Storage,
};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{debug, info, warn};

use super::actor::{self, Nodes};
use super::{ControllerService, Op, Shared};
use crate::control::protocol::{ErrorCode, Failure, GroupCommandArg, GroupRef, Request};

// The number the answers name is the number that is possible: the engine has room for a key of
// every group the controller keeps. Checked by every build with groups, because the size of
// the engine's table comes from a Cargo feature.
const _: () = assert!(
    MAX_GROUPS <= matter_rs_engine_rsmatter::CONTROLLER_GROUPS,
    "the engine has not the room for the keys of all groups the controller keeps"
);

/// How long everything that is due on one device may take in one go.
const JOB_TIMEOUT: Duration = Duration::from_secs(90);

/// How often a device that is reachable is asked again while something is still due on it.
pub(super) const RETRY: Duration = Duration::from_secs(120);

/// How long the engine gets to take a key or to send a command.
const ENGINE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many commands for groups may wait to be sent.
const WAITING: usize = 16;

/// The Groups cluster.
const GROUPS_CLUSTER: ClusterId = ClusterId::new(0x0004);

const NOT_REACHABLE: &str = "the device is not reachable; it is given the change when it is back";

/// A key from the system's random source, or `None` when that fails: there is no other.
fn new_key() -> Option<Key> {
    let mut key = [0_u8; 16];
    getrandom::fill(&mut key).ok()?;
    Some(Secret::new(key))
}

fn no_randomness() -> Failure {
    Failure::new(
        ErrorCode::Internal,
        "the random source of the system gave no key; nothing was changed",
    )
}

fn unknown_group(group: &GroupRef) -> Failure {
    let named = match group {
        GroupRef::Id(id) => format!("{id}"),
        GroupRef::Topic(topic) => format!("`{topic}`"),
    };
    Failure::new(
        ErrorCode::UnknownGroup,
        format!("the controller has no group {named}"),
    )
    .with("group", group.to_json())
}

/// The failure for an error of the list of groups.
fn failure(error: &matter_rs_controller::Error) -> Failure {
    use matter_rs_controller::Error;
    match error {
        Error::UnknownGroup(group) => unknown_group(&GroupRef::Id(group.raw())),
        Error::UnknownMember {
            group,
            node,
            endpoint,
        } => Failure::new(
            ErrorCode::UnknownMember,
            format!(
                "endpoint {} of node {} is no member of group {}",
                endpoint.raw(),
                node.raw(),
                group.raw()
            ),
        )
        .with("group", json!(group.raw()))
        .with("node", json!(node.raw()))
        .with("endpoint", json!(endpoint.raw())),
        Error::TooManyGroups { max } => Failure::new(
            ErrorCode::TooManyGroups,
            format!("the controller keeps {max} groups at most: delete one first"),
        )
        .with("max_groups", json!(max)),
        Error::TooManyMembers { max } => Failure::new(
            ErrorCode::GroupFull,
            format!("a group has {max} members at most"),
        )
        .with("max_members", json!(max)),
        Error::InvalidGroupName => Failure::new(
            ErrorCode::InvalidRequest,
            "the name of a group has 1 to 64 characters, none of them a control character",
        ),
        Error::GroupTopicTaken { group } => Failure::new(
            ErrorCode::TopicTaken,
            format!(
                "the topic name is taken by group {}: every group has its own",
                group.raw()
            ),
        )
        .with("group", json!(group.raw())),
        Error::NoRandomness => no_randomness(),
        other => actor::registry_failure(other),
    }
}

/// Why a command for a group was not sent.
#[derive(Debug)]
pub(crate) enum SendError {
    /// Too many commands for groups are waiting already.
    Busy,
    /// The engine did not take it in time.
    Timeout,
    /// What the engine said.
    Engine(EngineError),
}

impl SendError {
    fn failure(&self) -> Failure {
        match self {
            Self::Busy => Failure::new(
                ErrorCode::Busy,
                "too many commands for groups are waiting to be sent",
            ),
            Self::Timeout => Failure::new(
                ErrorCode::Timeout,
                "the controller did not send the command in time",
            ),
            Self::Engine(error) => actor::engine_failure(error),
        }
    }
}

struct Held {
    key: GroupKey,
    /// Whether the engine has this key.
    given: bool,
    /// Which change of a key this is, so that a key that was replaced while the engine took
    /// it is not marked as given.
    change: u64,
}

#[derive(Default)]
struct Keys {
    held: BTreeMap<GroupId, Held>,
    changes: u64,
    /// The groups by their topic names, with whether the adapters may switch them.
    topics: BTreeMap<String, (GroupId, bool)>,
}

/// The keys the engine sends with, and the one place commands for groups leave from.
pub(crate) struct Sender {
    controller: Arc<dyn ControllerRunning>,
    keys: Mutex<Keys>,
    /// Held while the engine is given a key or a command: what is asked first leaves first.
    order: tokio::sync::Mutex<()>,
    waiting: Semaphore,
}

impl Sender {
    pub(super) fn new(controller: Arc<dyn ControllerRunning>) -> Arc<Self> {
        Arc::new(Self {
            controller,
            keys: Mutex::new(Keys::default()),
            order: tokio::sync::Mutex::new(()),
            waiting: Semaphore::new(WAITING),
        })
    }

    fn keys(&self) -> std::sync::MutexGuard<'_, Keys> {
        self.keys.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes the key of a group; the engine is given it before the next command, or by
    /// [`give_all`](Self::give_all).
    fn put(&self, group: GroupId, key: GroupKey) {
        let mut keys = self.keys();
        keys.changes += 1;
        let change = keys.changes;
        keys.held.insert(
            group,
            Held {
                key,
                given: false,
                change,
            },
        );
    }

    /// Forgets a group that was deleted. The engine keeps its key until the id is used
    /// again, with another key; nothing is sent with it any more.
    fn forget(&self, group: GroupId) {
        self.keys().held.remove(&group);
    }

    /// The engine lost its keys with the controller's fabric: all are given again.
    fn all_lost(&self) {
        for held in self.keys().held.values_mut() {
            held.given = false;
        }
    }

    fn set_topics(&self, topics: BTreeMap<String, (GroupId, bool)>) {
        self.keys().topics = topics;
    }

    /// The group with this topic name and whether the adapters may switch it.
    pub(super) fn by_topic(&self, topic: &str) -> Option<(GroupId, bool)> {
        self.keys().topics.get(topic).copied()
    }

    /// Gives the engine the key of `group` unless it has it. The caller holds the order.
    async fn ensure(&self, group: GroupId) -> Result<(), SendError> {
        let (key, change) = {
            let keys = self.keys();
            match keys.held.get(&group) {
                None => return Err(SendError::Engine(EngineError::UnknownGroup(group))),
                Some(held) if held.given => return Ok(()),
                Some(held) => (held.key.clone(), held.change),
            }
        };
        match tokio::time::timeout(ENGINE_TIMEOUT, self.controller.set_group_key(group, key)).await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(SendError::Engine(error)),
            Err(_) => return Err(SendError::Timeout),
        }
        if let Some(held) = self.keys().held.get_mut(&group)
            && held.change == change
        {
            held.given = true;
        }
        Ok(())
    }

    /// Gives the engine the key of `group` now.
    async fn give(&self, group: GroupId) -> Result<(), SendError> {
        let _order = self.order.lock().await;
        self.ensure(group).await
    }

    /// Gives the engine every key it does not have, beside everything else. A key the
    /// engine does not take is given again before the next command for its group.
    fn give_all(self: &Arc<Self>) {
        let sender = Arc::clone(self);
        tokio::spawn(async move {
            let groups: Vec<GroupId> = sender.keys().held.keys().copied().collect();
            for group in groups {
                match sender.give(group).await {
                    // Deleted in the meantime.
                    Ok(()) | Err(SendError::Engine(EngineError::UnknownGroup(_))) => {}
                    Err(error) => warn!(
                        group = group.raw(),
                        reason = %error.failure().message,
                        "the controller could not take the key of a group; it is given again \
                         before the next command for the group"
                    ),
                }
            }
        });
    }

    /// Sends `action` to `group`: one message, which nobody answers.
    pub(crate) async fn send(&self, group: GroupId, action: GroupAction) -> Result<(), SendError> {
        let Ok(_waiting) = self.waiting.try_acquire() else {
            return Err(SendError::Busy);
        };
        let _order = self.order.lock().await;
        self.ensure(group).await?;
        let invoke = async |sender: &Self| {
            let (command, fields) = action.command();
            match tokio::time::timeout(
                ENGINE_TIMEOUT,
                sender.controller.invoke_group(group, command, fields),
            )
            .await
            {
                Ok(result) => result.map_err(SendError::Engine),
                Err(_) => Err(SendError::Timeout),
            }
        };
        match invoke(self).await {
            // The engine lost the key (its fabric was installed again): once more with it.
            Err(SendError::Engine(EngineError::UnknownGroup(_))) => {
                if let Some(held) = self.keys().held.get_mut(&group) {
                    held.given = false;
                }
                self.ensure(group).await?;
                invoke(self).await
            }
            result => result,
        }
    }
}

/// A request about groups to the actor, with the place for its answer.
pub(super) enum GroupOp {
    /// How many groups there are and how many members wait, for the state.
    Status(oneshot::Sender<Value>),
    List(oneshot::Sender<Result<Value, Failure>>),
    Show(GroupRef, oneshot::Sender<Result<Value, Failure>>),
    Create {
        name: String,
        topic: Option<String>,
        set: Option<bool>,
        reply: oneshot::Sender<Result<u16, Failure>>,
    },
    Change {
        group: GroupRef,
        change: GroupChange,
        reply: oneshot::Sender<Result<Value, Failure>>,
    },
    /// The answer is the id of the group and what tells that its devices were asked.
    Delete {
        group: GroupRef,
        reply: oneshot::Sender<Result<(u16, Asked), Failure>>,
    },
    /// What is left of a deleted group on its devices.
    Deleted(u16, oneshot::Sender<Result<Value, Failure>>),
    Add {
        group: GroupRef,
        node: u64,
        endpoint: Option<u16>,
        reply: oneshot::Sender<Result<(u16, Asked), Failure>>,
    },
    Remove {
        group: GroupRef,
        node: u64,
        endpoint: Option<u16>,
        reply: oneshot::Sender<Result<(u16, Asked), Failure>>,
    },
    /// The id of the group and the members that are not ready to hear it.
    Resolve(GroupRef, oneshot::Sender<Result<(u16, Value), Failure>>),
}

/// Resolves when the devices a change concerns were asked once.
pub(super) type Asked = oneshot::Receiver<()>;

struct Waiter {
    /// The number of the last task that was started before the change.
    since: u64,
    nodes: BTreeSet<NodeId>,
    done: oneshot::Sender<()>,
}

/// How a task on a device ended.
pub(super) struct JobDone {
    node: NodeId,
    started: u64,
    task: NodeTask,
    outcome: NodeOutcome,
}

/// What the actor waits for on behalf of the groups.
pub(super) enum Event {
    Done(JobDone),
    Retry,
}

/// Where the events of the groups arrive.
pub(super) struct Events {
    done: mpsc::Receiver<JobDone>,
    retry: tokio::time::Interval,
}

impl Events {
    pub(super) async fn next(&mut self) -> Event {
        tokio::select! {
            Some(done) = self.done.recv() => Event::Done(done),
            _ = self.retry.tick() => Event::Retry,
        }
    }
}

fn member_json(member: Member, state: &MemberState) -> Value {
    let (kind, reason) = match state {
        MemberState::Done => (None, None),
        MemberState::Pending(Pending::NotTried) => {
            (None, Some(String::from("the device was not asked yet")))
        }
        MemberState::Pending(Pending::Failed(reason)) => (None, Some(reason.clone())),
        MemberState::Refused(refusal) => {
            let advice = match refusal.kind {
                RefusalKind::NoGroups => "the endpoint serves no groups",
                RefusalKind::NoRoom => "the device has no room for another group or key",
                RefusalKind::Refused => "the device refused",
            };
            (
                Some(refusal.kind.name()),
                Some(format!("{advice}: {}", refusal.detail)),
            )
        }
    };
    let mut value = json!({
        "node": member.node.raw(),
        "endpoint": member.endpoint.raw(),
        "state": state.name(),
        "reason": reason,
    });
    if let Some(kind) = kind {
        value["kind"] = json!(kind);
    }
    value
}

fn leaving_json(groups: &Groups, group: GroupId) -> Vec<Value> {
    groups
        .leaving(group)
        .into_iter()
        .map(|(node, endpoints)| {
            json!({
                "node": node.raw(),
                "endpoints": endpoints.iter().map(|endpoint| endpoint.raw()).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn group_json(groups: &Groups, group: &Group) -> Value {
    let members: Vec<Value> = group
        .members()
        .map(|(member, state)| member_json(member, &state))
        .collect();
    let count = |name: &str| {
        group
            .members()
            .filter(|(_, state)| state.name() == name)
            .count()
    };
    json!({
        "group": group.id().raw(),
        "name": group.name(),
        "topic": group.topic(),
        "set": group.set_allowed(),
        "members": members,
        "done": count("done"),
        "pending": count("pending"),
        "refused": count("refused"),
        // The devices that still have to drop the group for members that left it.
        "leaving": leaving_json(groups, group.id()),
    })
}

/// The groups in the actor.
pub(super) struct Part {
    /// The list, or why it cannot be used.
    groups: Result<Groups, String>,
    sender: Arc<Sender>,
    controller: Arc<dyn ControllerRunning>,
    shared: Arc<Shared>,
    /// The devices a task runs on, with the number of the task.
    running: BTreeMap<NodeId, u64>,
    /// The devices something changed for while their task ran.
    again: BTreeSet<NodeId>,
    started: u64,
    waiters: Vec<Waiter>,
    results: mpsc::Sender<JobDone>,
}

impl Part {
    /// Loads the groups beside the registry. A list that cannot be read is left as it is:
    /// the groups are refused with the reason, and the controller runs.
    pub(super) fn load(
        storage: Arc<dyn Storage>,
        controller: Arc<dyn ControllerRunning>,
        sender: Arc<Sender>,
        shared: Arc<Shared>,
    ) -> (Self, Events) {
        let groups = Groups::load(storage).map_err(|error| {
            let reason = format!(
                "the groups of the controller cannot be read: {}",
                actor::chain(&error)
            );
            warn!(
                "{reason}; no group can be used or changed, the controller runs. The record is \
                 left as it is: restore the state directory from a backup"
            );
            reason
        });
        let (results, done) = mpsc::channel(32);
        let mut retry = tokio::time::interval_at(tokio::time::Instant::now() + RETRY, RETRY);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let part = Self {
            groups,
            sender,
            controller,
            shared,
            running: BTreeMap::new(),
            again: BTreeSet::new(),
            started: 0,
            waiters: Vec::new(),
            results,
        };
        (part, Events { done, retry })
    }

    /// After the registry is loaded: nodes that are gone leave their groups, the engine is
    /// given the keys. The devices are asked as their subscriptions stand.
    pub(super) fn start(&mut self, registry: &Nodes<'_>) {
        let Ok(groups) = &self.groups else {
            return;
        };
        let gone: Vec<NodeId> = groups
            .nodes()
            .into_iter()
            .filter(|node| registry.node(*node).is_none())
            .collect();
        for node in gone {
            self.node_removed(node, registry);
        }
        let Ok(groups) = &self.groups else {
            return;
        };
        for group in groups.groups() {
            if let Some(key) = groups.key(group.id()) {
                self.sender.put(group.id(), key);
            }
        }
        info!(
            groups = groups.groups().count(),
            due = groups.due_nodes().len(),
            "groups of the controller loaded"
        );
        self.topics();
        self.sender.give_all();
    }

    fn list(&self) -> Result<&Groups, Failure> {
        self.groups
            .as_ref()
            .map_err(|reason| Failure::new(ErrorCode::GroupsNotEnabled, reason.clone()))
    }

    fn list_mut(&mut self) -> Result<&mut Groups, Failure> {
        self.groups
            .as_mut()
            .map_err(|reason| Failure::new(ErrorCode::GroupsNotEnabled, reason.clone()))
    }

    /// The failure for an error of the list; a storage that failed is noted in the state.
    fn failed(&self, error: &matter_rs_controller::Error) -> Failure {
        if matches!(error, matter_rs_controller::Error::Storage(_)) {
            self.shared.health().storage_error =
                Some((std::time::SystemTime::now(), actor::chain(error)));
        }
        failure(error)
    }

    fn resolve(&self, group: &GroupRef) -> Result<GroupId, Failure> {
        let groups = self.list()?;
        match group {
            GroupRef::Id(id) => groups.group(GroupId::new(*id)),
            GroupRef::Topic(topic) => groups.by_topic(topic),
        }
        .map(Group::id)
        .ok_or_else(|| unknown_group(group))
    }

    /// Tells the adapters' side which groups there are.
    fn topics(&self) {
        let topics = self.groups.as_ref().map_or_else(
            |_| BTreeMap::new(),
            |groups| {
                groups
                    .groups()
                    .map(|group| (group.topic().to_owned(), (group.id(), group.set_allowed())))
                    .collect()
            },
        );
        self.sender.set_topics(topics);
    }

    /// Hands the current key of a group to the engine's side.
    fn rekeyed(&self, group: GroupId) {
        if let Ok(groups) = &self.groups
            && let Some(key) = groups.key(group)
        {
            self.sender.put(group, key);
        }
    }

    /// A waiter for `nodes`: it is told when each of them was asked once from now on.
    fn wait_for(&mut self, nodes: BTreeSet<NodeId>) -> Asked {
        let (done, asked) = oneshot::channel();
        if nodes.is_empty() {
            // Nobody to ask: the request has nothing to wait for.
            let _ = done.send(());
            return asked;
        }
        self.waiters.retain(|waiter| !waiter.done.is_closed());
        self.waiters.push(Waiter {
            since: self.started,
            nodes,
            done,
        });
        asked
    }

    /// Notes that `node` was asked by the task with the number `task`, or needs no asking
    /// (`None`), and tells who waited for that only.
    fn asked(&mut self, node: NodeId, task: Option<u64>) {
        for waiter in &mut self.waiters {
            if task.is_none_or(|task| task > waiter.since) {
                waiter.nodes.remove(&node);
            }
        }
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|waiter| waiter.nodes.is_empty());
        self.waiters = waiting;
        for waiter in done {
            let _ = waiter.done.send(());
        }
    }

    /// Asks the device of `node` for what is due on it, unless it is being asked.
    fn kick(&mut self, node: NodeId, registry: &Nodes<'_>) {
        if self.running.contains_key(&node) {
            self.again.insert(node);
            return;
        }
        let Ok(groups) = &mut self.groups else {
            return;
        };
        let Some(task) = groups.task(node) else {
            self.asked(node, None);
            return;
        };
        let reachable = registry
            .node(node)
            .is_some_and(|view| view.state() == NodeState::Subscribed);
        if !reachable {
            // Said in the state of its members; the device is asked when it is back.
            let outcome = NodeOutcome::not_tried(&task, NOT_REACHABLE);
            if let Err(error) = groups.record(node, &task, outcome) {
                let _ = self.failed(&error);
            }
            self.asked(node, None);
            return;
        }
        self.started += 1;
        let started = self.started;
        self.running.insert(node, started);
        let controller = Arc::clone(&self.controller);
        let results = self.results.clone();
        debug!(
            node = node.raw(),
            leaves = task.leaves.len(),
            joins = task.joins.len(),
            "giving a device its groups"
        );
        tokio::spawn(async move {
            let outcome =
                match tokio::time::timeout(JOB_TIMEOUT, device::apply(&*controller, node, &task))
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => NodeOutcome::not_tried(&task, "the device did not answer in time"),
                };
            let _ = results
                .send(JobDone {
                    node,
                    started,
                    task,
                    outcome,
                })
                .await;
        });
    }

    /// Takes in an event of the groups.
    pub(super) fn event(&mut self, event: Event, registry: &Nodes<'_>) {
        match event {
            Event::Done(done) => self.done(done, registry),
            Event::Retry => {
                let due = self
                    .groups
                    .as_ref()
                    .map(Groups::due_nodes)
                    .unwrap_or_default();
                for node in due {
                    let reachable = registry
                        .node(node)
                        .is_some_and(|view| view.state() == NodeState::Subscribed);
                    if reachable {
                        self.kick(node, registry);
                    }
                }
            }
        }
    }

    fn done(&mut self, done: JobDone, registry: &Nodes<'_>) {
        let JobDone {
            node,
            started,
            task,
            outcome,
        } = done;
        self.running.remove(&node);
        for (join, results) in task.joins.iter().zip(&outcome.joins) {
            for (endpoint, result) in join.endpoints.iter().zip(results) {
                match result {
                    Ok(()) => info!(
                        node = node.raw(),
                        endpoint = endpoint.raw(),
                        group = join.group.raw(),
                        "an endpoint has its group"
                    ),
                    Err(device::Failure::Refused(refusal)) => warn!(
                        node = node.raw(),
                        endpoint = endpoint.raw(),
                        group = join.group.raw(),
                        kind = refusal.kind.name(),
                        "a device refused a group: {}",
                        refusal.detail
                    ),
                    Err(device::Failure::Retry(reason)) => debug!(
                        node = node.raw(),
                        endpoint = endpoint.raw(),
                        group = join.group.raw(),
                        "a device was not given a group yet: {reason}"
                    ),
                }
            }
        }
        if let Ok(groups) = &mut self.groups
            && registry.node(node).is_some()
            && let Err(error) = groups.record(node, &task, outcome)
        {
            let failure = self.failed(&error);
            warn!(
                node = node.raw(),
                "what a device was given of its groups could not be written: {}", failure.message
            );
        }
        self.asked(node, Some(started));
        if self.again.remove(&node) {
            self.kick(node, registry);
        }
    }

    /// The registry says how a node stands: a device that is back is asked.
    pub(super) fn node_state(&mut self, node: NodeId, state: NodeState, registry: &Nodes<'_>) {
        if state == NodeState::Subscribed {
            self.kick(node, registry);
        }
    }

    /// A node left the controller: it leaves its groups, and each of them gets a new key.
    pub(super) fn node_removed(&mut self, node: NodeId, registry: &Nodes<'_>) {
        self.again.remove(&node);
        let Ok(groups) = &mut self.groups else {
            return;
        };
        match groups.forget_node(node, new_key) {
            Ok(concerned) => {
                let mut others = BTreeSet::new();
                for group in &concerned {
                    info!(
                        node = node.raw(),
                        group = group.raw(),
                        "a node that was removed left its group; the group has a new key"
                    );
                    if let Some(group) = self.groups.as_ref().ok().and_then(|g| g.group(*group)) {
                        others.extend(group.members().map(|(member, _)| member.node));
                    }
                    self.rekeyed(*group);
                }
                if !concerned.is_empty() {
                    self.sender.give_all();
                }
                for other in others {
                    self.kick(other, registry);
                }
            }
            Err(error) => {
                let failure = self.failed(&error);
                warn!(
                    node = node.raw(),
                    "a node that was removed could not be taken out of its groups: {}; it is \
                     taken out at the next start",
                    failure.message
                );
            }
        }
        self.asked(node, None);
    }

    /// The controller's fabric is back on the node: the engine has no key any more.
    pub(super) fn fabric_restored(&self) {
        self.sender.all_lost();
        self.sender.give_all();
    }

    /// The endpoints of a node that a request to add means.
    fn endpoints_to_add(
        node: u64,
        endpoint: Option<u16>,
        registry: &Nodes<'_>,
    ) -> Result<Vec<EndpointId>, Failure> {
        let view = registry
            .node(NodeId::new(node))
            .ok_or_else(|| actor::unknown_node(node))?;
        if view.state() == NodeState::Removing {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                format!("node {node} is being removed"),
            )
            .with("node", json!(node)));
        }
        let structure = view.structure();
        let serving: Vec<EndpointId> = structure
            .endpoints
            .iter()
            .filter(|(_, endpoint)| endpoint.clusters.contains_key(&GROUPS_CLUSTER))
            .map(|(id, _)| *id)
            .collect();
        let no_groups = |what: String| {
            Failure::new(
                ErrorCode::NoGroupsCluster,
                format!(
                    "{what} serves no groups: it has no Groups cluster. Nothing was changed; \
                     such a device is switched on its own"
                ),
            )
            .with("node", json!(node))
        };
        match endpoint.map(EndpointId::new) {
            // A node whose structure is not known yet is taken at its word: the device
            // answers for the endpoint, and the member says what it answered.
            Some(endpoint) if structure.is_empty() || serving.contains(&endpoint) => {
                Ok(vec![endpoint])
            }
            Some(endpoint) => Err(
                no_groups(format!("endpoint {} of node {node}", endpoint.raw()))
                    .with("endpoint", json!(endpoint.raw())),
            ),
            None if structure.is_empty() => Err(Failure::new(
                ErrorCode::InvalidRequest,
                format!(
                    "the endpoints of node {node} are not known yet: name the endpoint, or \
                     repeat the request when the node was reached"
                ),
            )
            .with("node", json!(node))),
            None if serving.is_empty() => Err(no_groups(format!("node {node}"))),
            None => Ok(serving),
        }
    }

    fn add(
        &mut self,
        group: &GroupRef,
        node: u64,
        endpoint: Option<u16>,
        registry: &Nodes<'_>,
    ) -> Result<(u16, Asked), Failure> {
        let id = self.resolve(group)?;
        let endpoints = Self::endpoints_to_add(node, endpoint, registry)?;
        let node = NodeId::new(node);
        let members = |endpoint: &EndpointId| Member {
            node,
            endpoint: *endpoint,
        };
        // All of them or none: a group that has no room for all is not given some.
        let groups = self.list()?;
        let new = groups.group(id).map_or(0, |group| {
            let have = group.members().count();
            let new = endpoints
                .iter()
                .filter(|endpoint| group.member(members(endpoint)).is_none())
                .count();
            (have + new).saturating_sub(MAX_MEMBERS)
        });
        if new > 0 {
            return Err(failure(&matter_rs_controller::Error::TooManyMembers {
                max: MAX_MEMBERS,
            }));
        }
        for endpoint in &endpoints {
            let added = self.list_mut()?.add_member(id, members(endpoint));
            if let Err(error) = added {
                return Err(self.failed(&error));
            }
            info!(
                node = node.raw(),
                endpoint = endpoint.raw(),
                group = id.raw(),
                "an endpoint is to be a member of a group"
            );
        }
        let asked = self.wait_for(BTreeSet::from([node]));
        self.kick(node, registry);
        Ok((id.raw(), asked))
    }

    fn remove(
        &mut self,
        group: &GroupRef,
        node: u64,
        endpoint: Option<u16>,
        registry: &Nodes<'_>,
    ) -> Result<(u16, Asked), Failure> {
        let id = self.resolve(group)?;
        let node_id = NodeId::new(node);
        let groups = self.list()?;
        let of_node: Vec<Member> = groups
            .group(id)
            .into_iter()
            .flat_map(Group::members)
            .map(|(member, _)| member)
            .filter(|member| {
                member.node == node_id
                    && endpoint.is_none_or(|endpoint| member.endpoint.raw() == endpoint)
            })
            .collect();
        if of_node.is_empty() {
            let mut failure = Failure::new(
                ErrorCode::UnknownMember,
                match endpoint {
                    Some(endpoint) => format!(
                        "endpoint {endpoint} of node {node} is no member of group {}",
                        id.raw()
                    ),
                    None => format!("node {node} has no member in group {}", id.raw()),
                },
            )
            .with("group", json!(id.raw()))
            .with("node", json!(node));
            if let Some(endpoint) = endpoint {
                failure = failure.with("endpoint", json!(endpoint));
            }
            return Err(failure);
        }
        for member in of_node {
            let key = new_key().ok_or_else(no_randomness)?;
            let removed = self.list_mut()?.remove_member(id, member, key);
            if let Err(error) = removed {
                return Err(self.failed(&error));
            }
            info!(
                node,
                endpoint = member.endpoint.raw(),
                group = id.raw(),
                "an endpoint left a group; the group has a new key"
            );
        }
        // The controller sends with the new key from now on; the members that stay are
        // given it, each as soon as its device answers.
        self.rekeyed(id);
        self.sender.give_all();
        let mut concerned: BTreeSet<NodeId> = self
            .list()?
            .group(id)
            .into_iter()
            .flat_map(Group::members)
            .map(|(member, _)| member.node)
            .collect();
        concerned.insert(node_id);
        let asked = self.wait_for(concerned.clone());
        for node in concerned {
            self.kick(node, registry);
        }
        Ok((id.raw(), asked))
    }

    fn delete(&mut self, group: &GroupRef, registry: &Nodes<'_>) -> Result<(u16, Asked), Failure> {
        let id = self.resolve(group)?;
        let deleted = self.list_mut()?.delete(id);
        let nodes = deleted.map_err(|error| self.failed(&error))?;
        info!(
            group = id.raw(),
            devices = nodes.len(),
            "group deleted; its devices drop it"
        );
        self.sender.forget(id);
        self.topics();
        let asked = self.wait_for(nodes.clone());
        for node in nodes {
            self.kick(node, registry);
        }
        Ok((id.raw(), asked))
    }

    fn create(
        &mut self,
        name: String,
        topic: Option<String>,
        set: Option<bool>,
    ) -> Result<u16, Failure> {
        let key = new_key().ok_or_else(no_randomness)?;
        let created = self.list_mut()?.create(name, topic, key);
        let id = created.map_err(|error| self.failed(&error))?;
        if set == Some(false) {
            let change = GroupChange {
                set_allowed: Some(false),
                ..GroupChange::default()
            };
            let changed = self.list_mut()?.configure(id, change);
            if let Err(error) = changed {
                return Err(self.failed(&error));
            }
        }
        info!(group = id.raw(), "group created");
        self.rekeyed(id);
        self.topics();
        Ok(id.raw())
    }

    fn show(&self, group: &GroupRef) -> Result<Value, Failure> {
        let id = self.resolve(group)?;
        let groups = self.list()?;
        groups
            .group(id)
            .map(|group| group_json(groups, group))
            .ok_or_else(|| unknown_group(group))
    }

    /// Serves one request about groups.
    pub(super) fn op(&mut self, op: GroupOp, registry: &Nodes<'_>) {
        match op {
            GroupOp::Status(reply) => {
                let status = match &self.groups {
                    Ok(groups) => {
                        let pending = groups
                            .groups()
                            .flat_map(Group::members)
                            .filter(|(_, state)| matches!(state, MemberState::Pending(_)))
                            .count();
                        json!({
                            "groups": groups.groups().count(),
                            "max_groups": MAX_GROUPS,
                            "pending_members": pending,
                            "devices_due": groups.due_nodes().len(),
                            "error": null,
                        })
                    }
                    Err(reason) => json!({
                        "groups": null,
                        "max_groups": MAX_GROUPS,
                        "pending_members": null,
                        "devices_due": null,
                        "error": reason,
                    }),
                };
                let _ = reply.send(status);
            }
            GroupOp::List(reply) => {
                let _ = reply.send(self.list().map(|groups| {
                    json!({
                        "groups": groups
                            .groups()
                            .map(|group| group_json(groups, group))
                            .collect::<Vec<_>>(),
                        "max_groups": MAX_GROUPS,
                        "max_members": MAX_MEMBERS,
                    })
                }));
            }
            GroupOp::Show(group, reply) => {
                let _ = reply.send(self.show(&group));
            }
            GroupOp::Create {
                name,
                topic,
                set,
                reply,
            } => {
                let _ = reply.send(self.create(name, topic, set));
            }
            GroupOp::Change {
                group,
                change,
                reply,
            } => {
                let result = self.resolve(&group).and_then(|id| {
                    let changed = self.list_mut()?.configure(id, change);
                    changed.map_err(|error| self.failed(&error))?;
                    info!(group = id.raw(), "settings of a group changed");
                    self.topics();
                    self.show(&GroupRef::Id(id.raw()))
                });
                let _ = reply.send(result);
            }
            GroupOp::Delete { group, reply } => {
                let _ = reply.send(self.delete(&group, registry));
            }
            GroupOp::Deleted(group, reply) => {
                let _ = reply.send(self.list().map(|groups| {
                    json!({
                        "group": group,
                        "deleted": true,
                        "leaving": leaving_json(groups, GroupId::new(group)),
                    })
                }));
            }
            GroupOp::Add {
                group,
                node,
                endpoint,
                reply,
            } => {
                let _ = reply.send(self.add(&group, node, endpoint, registry));
            }
            GroupOp::Remove {
                group,
                node,
                endpoint,
                reply,
            } => {
                let _ = reply.send(self.remove(&group, node, endpoint, registry));
            }
            GroupOp::Resolve(group, reply) => {
                let result = self.resolve(&group).and_then(|id| {
                    let groups = self.list()?;
                    let not_ready: Vec<Value> = groups
                        .group(id)
                        .into_iter()
                        .flat_map(Group::members)
                        .filter(|(_, state)| *state != MemberState::Done)
                        .map(|(member, state)| member_json(member, &state))
                        .collect();
                    Ok((id.raw(), json!(not_ready)))
                });
                let _ = reply.send(result);
            }
        }
    }
}

const fn action(command: GroupCommandArg) -> GroupAction {
    match command {
        GroupCommandArg::On => GroupAction::On,
        GroupCommandArg::Off => GroupAction::Off,
        GroupCommandArg::Toggle => GroupAction::Toggle,
        GroupCommandArg::Level(level) => GroupAction::Level(level),
    }
}

impl ControllerService {
    async fn group_op<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, Failure>>) -> GroupOp,
    ) -> Result<T, Failure> {
        self.ask(|reply| Op::Group(make(reply))).await?
    }

    /// The groups in the state of the controller.
    pub(super) async fn groups_status(&self) -> Value {
        let mut status = self
            .ask(|reply| Op::Group(GroupOp::Status(reply)))
            .await
            .unwrap_or_else(|_| json!({}));
        status["enabled"] = json!(true);
        status
    }

    /// Serves a request about groups.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::GroupsNotEnabled`] when the groups cannot be read, and what the request
    /// itself fails with.
    pub(super) async fn group_request(&self, request: Request) -> Result<Value, Failure> {
        match request {
            Request::Groups => self.group_op(GroupOp::List).await,
            Request::Group(group) => self.group_op(|reply| GroupOp::Show(group, reply)).await,
            Request::GroupCreate { name, topic, set } => {
                let id = self
                    .group_op(|reply| GroupOp::Create {
                        name,
                        topic,
                        set,
                        reply,
                    })
                    .await?;
                let group = GroupRef::Id(id);
                // The engine keeps a key per group and has room for so many: a group it
                // has no room for is not kept.
                if let Some(sender) = &self.groups
                    && let Err(SendError::Engine(EngineError::CapacityExceeded { .. })) =
                        sender.give(GroupId::new(id)).await
                {
                    let undone = group.clone();
                    let _ = self
                        .group_op(|reply| GroupOp::Delete {
                            group: undone,
                            reply,
                        })
                        .await;
                    return Err(Failure::new(
                        ErrorCode::TooManyGroups,
                        "the controller has no room for the key of another group: delete a \
                         group first. Nothing was created",
                    ));
                }
                self.group_op(|reply| GroupOp::Show(group, reply)).await
            }
            Request::GroupChange {
                group,
                name,
                topic,
                set,
            } => {
                let change = GroupChange {
                    name,
                    topic,
                    set_allowed: set,
                };
                self.group_op(|reply| GroupOp::Change {
                    group,
                    change,
                    reply,
                })
                .await
            }
            Request::GroupDelete {
                group,
                confirm,
                wait,
            } => {
                if !confirm {
                    return Err(Failure::new(
                        ErrorCode::ConfirmationMissing,
                        "deleting a group takes it off every member device and cannot be \
                         undone: confirm it (`confirm: true`, `--yes`)",
                    )
                    .with("group", group.to_json()));
                }
                let (id, asked) = self
                    .group_op(|reply| GroupOp::Delete { group, reply })
                    .await?;
                let _ = tokio::time::timeout(wait, asked).await;
                self.group_op(|reply| GroupOp::Deleted(id, reply)).await
            }
            Request::GroupAdd {
                group,
                node,
                endpoint,
                wait,
            } => {
                let (id, asked) = self
                    .group_op(|reply| GroupOp::Add {
                        group,
                        node,
                        endpoint,
                        reply,
                    })
                    .await?;
                let _ = tokio::time::timeout(wait, asked).await;
                self.group_op(|reply| GroupOp::Show(GroupRef::Id(id), reply))
                    .await
            }
            Request::GroupRemove {
                group,
                node,
                endpoint,
                wait,
            } => {
                let (id, asked) = self
                    .group_op(|reply| GroupOp::Remove {
                        group,
                        node,
                        endpoint,
                        reply,
                    })
                    .await?;
                let _ = tokio::time::timeout(wait, asked).await;
                self.group_op(|reply| GroupOp::Show(GroupRef::Id(id), reply))
                    .await
            }
            Request::GroupSend { group, command } => {
                let (id, not_ready) = self
                    .group_op(|reply| GroupOp::Resolve(group, reply))
                    .await?;
                let Some(sender) = &self.groups else {
                    return Err(super::stopping());
                };
                sender
                    .send(GroupId::new(id), action(command))
                    .await
                    .map_err(|error| error.failure())?;
                info!(
                    group = id,
                    command = command.name(),
                    "command sent to a group"
                );
                // Nobody answers a message for a group: what the members did is what they
                // report, at each of them.
                Ok(json!({
                    "group": id,
                    "command": command.name(),
                    "result": "sent",
                    "not_ready": not_ready,
                }))
            }
            _ => Err(Failure::new(
                ErrorCode::InvalidRequest,
                "the request is none about groups",
            )),
        }
    }
}
