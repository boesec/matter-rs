//! Groups of commissioned devices (Cargo feature `groups`).
//!
//! A group is a set of endpoints of the controller's nodes that one message switches. The
//! controller makes the group: it gives every member device the key of the group, the entry
//! that maps the group to the key, the membership of the endpoint and an access control
//! entry that lets the group operate that endpoint, and it sends the commands, which the
//! engine puts on the network as one multicast.
//!
//! # What is here
//!
//! - [`Groups`] is the list of the groups and what the controller wants of each member
//!   device, against what the device was given. It does no input or output besides its one
//!   record in the storage ([`record`]).
//! - [`device`] carries out what is due on one device ([`device::apply`]) and says for
//!   every member how that went.
//! - [`GroupAction`] is what a group can be told: on, off, toggle, a level.
//!
//! The product drives the two: after every change, and whenever a device is reachable
//! again, it asks [`Groups::task`] what is due on a node, runs [`device::apply`] and hands
//! the outcome to [`Groups::record`].
//!
//! # Wanted and given
//!
//! Every member has one of three states ([`MemberState`]):
//!
//! - **done**: the device has the group's current key and the endpoint is a member;
//! - **pending**: the device was not given all of it yet: it was not asked, it did not
//!   answer, or the attempt failed in a way that may pass. It is asked again;
//! - **refused**: the device said no (it has no Groups cluster on the endpoint, or no room
//!   for another group or key). It is not asked again until the member is added again or
//!   the key of the group changes. Nothing of the group is left on a device that refused.
//!
//! What the controller wants is stored before any device is asked, and what a device was
//! given is stored when it answered. So a change for a device that is off is carried out
//! when the device is back, also after a restart, and carrying it out twice changes
//! nothing: every step on a device overwrites or is skipped when it finds its result.
//!
//! # Leaving
//!
//! A member that is removed, and every member of a group that is deleted, is kept as a
//! clean-up of its node until the device has dropped the membership, the access control
//! entry, the key map entry and the key. A node that is removed from the controller takes
//! its clean-ups with it: the device loses the whole fabric, or cannot be told anything.
//!
//! # A new key after a member left
//!
//! When a member is removed (or its node is removed from the controller), the group gets a
//! new key at once ([`Groups::remove_member`] takes it). The controller sends with the new
//! key from that moment, and every remaining member is pending until its device has the
//! new key, which replaces the old one there. A member that is reachable has it within a
//! moment; a member that is off does not hear the group until it is back and was given the
//! key, and its state says so all the time. The old key is used by nobody any more, so a
//! device that left without being told cannot follow the group, and the group works for
//! every member that has the new key while others are still pending.
//!
//! # Ids
//!
//! A group has the lowest group id that is free, from 1, and its key set has the same id:
//! every group has a key of its own, and key set 0 is the fabric's. An id is used again
//! after its group was deleted, with a new key.
//!
//! # Secrets
//!
//! The key of a group is a [`Secret`]: it is in no `Debug` output, no error and no log
//! line of this module, and no function hands it out except [`Groups::key`], for the
//! engine, and [`Groups::task`], for the devices.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use matter_rs_engine::{
    ClusterId, CommandId, EndpointId, GROUP_KEY_LEN, GroupCommand, GroupId, GroupKey, NodeId,
    Secret, Storage, Value,
};

use crate::Error;
use crate::registry::exposure::{check_topic, topic_from_label};

pub mod device;
pub mod record;

pub use device::{Failure, NodeOutcome, RefusalKind};

/// The most groups the controller keeps, and the one place this number is: every answer that
/// names it takes it from here. Every group has a key of its own, which the engine has to have
/// room for; the product checks at compile time that its engine has room for this many.
pub const MAX_GROUPS: usize = 32;

/// The most members of one group.
pub const MAX_MEMBERS: usize = 256;

/// The longest name of a group, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// When a key becomes valid, as the devices are told: at once. Zero is no start time a
/// device takes.
pub const EPOCH_START: u64 = 1;

/// The epoch key of a group.
pub type Key = Secret<[u8; GROUP_KEY_LEN]>;

/// An endpoint of a node as the member of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Member {
    /// The node.
    pub node: NodeId,
    /// The endpoint on its device.
    pub endpoint: EndpointId,
}

/// Why a member is pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    /// The device was not asked yet.
    NotTried,
    /// The last attempt did not get through, or failed in a way that may pass: what the
    /// attempt said.
    Failed(String),
}

/// Why a device refused a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The kind of the refusal.
    pub kind: RefusalKind,
    /// What the device answered, in words.
    pub detail: String,
}

/// Where a member stands; see the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberState {
    /// The device has the current key and the endpoint is a member.
    Done,
    /// The device is still to be given something.
    Pending(Pending),
    /// The device said no.
    Refused(Refusal),
}

impl MemberState {
    /// A short, stable name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Pending(_) => "pending",
            Self::Refused(_) => "refused",
        }
    }
}

/// What is kept about one member.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct MemberRecord {
    /// The key revision the device was given with the membership; 0 for none.
    pub(crate) applied: u32,
    /// The key revision the device refused at, and why.
    pub(crate) refused: Option<(u32, Refusal)>,
    /// What the last attempt said, when it did not get through. Not stored.
    pub(crate) failure: Option<String>,
}

/// One group.
#[derive(Clone, PartialEq, Eq)]
pub struct Group {
    pub(crate) id: GroupId,
    pub(crate) name: String,
    pub(crate) topic: String,
    pub(crate) set_allowed: bool,
    pub(crate) key: Key,
    /// Counts the keys the group has had, from 1.
    pub(crate) revision: u32,
    pub(crate) members: BTreeMap<Member, MemberRecord>,
}

impl core::fmt::Debug for Group {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Group")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("topic", &self.topic)
            .field("set_allowed", &self.set_allowed)
            .field("revision", &self.revision)
            .field("members", &self.members.len())
            .finish_non_exhaustive()
    }
}

impl Group {
    /// The group id, which is also the id of its key set.
    #[must_use]
    pub const fn id(&self) -> GroupId {
        self.id
    }

    /// The name the operator gave it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name of the group on the adapters: one topic level, unique among the groups.
    #[must_use]
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Whether the adapters may switch the group.
    #[must_use]
    pub const fn set_allowed(&self) -> bool {
        self.set_allowed
    }

    /// The members with their states, in ascending order.
    pub fn members(&self) -> impl Iterator<Item = (Member, MemberState)> + '_ {
        self.members
            .iter()
            .map(|(member, record)| (*member, self.state_of(record)))
    }

    /// The state of one member.
    #[must_use]
    pub fn member(&self, member: Member) -> Option<MemberState> {
        self.members
            .get(&member)
            .map(|record| self.state_of(record))
    }

    fn state_of(&self, record: &MemberRecord) -> MemberState {
        if record.applied == self.revision {
            return MemberState::Done;
        }
        match &record.refused {
            Some((revision, refusal)) if *revision == self.revision => {
                MemberState::Refused(refusal.clone())
            }
            _ => MemberState::Pending(
                record
                    .failure
                    .clone()
                    .map_or(Pending::NotTried, Pending::Failed),
            ),
        }
    }

    fn key_for_engine(&self) -> GroupKey {
        GroupKey {
            key_set: self.id.raw(),
            epoch_key: self.key.clone(),
            epoch_start: EPOCH_START,
        }
    }
}

/// What a node is to drop: endpoints that left a group, or a group that is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cleanup {
    pub(crate) node: NodeId,
    pub(crate) group: GroupId,
    /// The endpoints that left, ascending and each once.
    pub(crate) endpoints: Vec<EndpointId>,
}

/// What is due on one node for one group it has members in.
#[derive(Clone)]
pub struct Join {
    /// The group.
    pub group: GroupId,
    /// Its key, with the key set id of the group.
    pub key: GroupKey,
    /// The key revision.
    pub revision: u32,
    /// The endpoints of the node that are to be members and are not refused, ascending.
    pub endpoints: Vec<EndpointId>,
}

impl core::fmt::Debug for Join {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Join")
            .field("group", &self.group)
            .field("revision", &self.revision)
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

/// What a node is to drop of one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leave {
    /// The group.
    pub group: GroupId,
    /// The endpoints that leave.
    pub endpoints: Vec<EndpointId>,
    /// The endpoints of the node that stay members of the group; when there is none, the
    /// node drops the key and its entries as well.
    pub remaining: Vec<EndpointId>,
}

/// Everything that is due on one node: first what it drops, then what it gets.
#[derive(Debug, Clone, Default)]
pub struct NodeTask {
    /// What the node drops.
    pub leaves: Vec<Leave>,
    /// What the node gets.
    pub joins: Vec<Join>,
}

/// What a group can be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupAction {
    /// Switch on.
    On,
    /// Switch off.
    Off,
    /// Switch to the other state, each member from its own.
    Toggle,
    /// Go to this level (1 to 254), switching on a member that is off.
    Level(u8),
}

impl GroupAction {
    /// A short, stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Toggle => "toggle",
            Self::Level(_) => "level",
        }
    }

    /// The command and its fields.
    #[must_use]
    pub fn command(self) -> (GroupCommand, Value) {
        const ON_OFF: ClusterId = ClusterId::new(0x0006);
        const LEVEL_CONTROL: ClusterId = ClusterId::new(0x0008);
        /// With on/off: a light ignores a plain level while it is off.
        const MOVE_TO_LEVEL_WITH_ON_OFF: CommandId = CommandId::new(0x04);
        let on_off = |command: u32| {
            (
                GroupCommand::new(ON_OFF, CommandId::new(command)),
                Value::Null,
            )
        };
        match self {
            Self::Off => on_off(0x00),
            Self::On => on_off(0x01),
            Self::Toggle => on_off(0x02),
            Self::Level(level) => (
                GroupCommand::new(LEVEL_CONTROL, MOVE_TO_LEVEL_WITH_ON_OFF),
                Value::Struct(alloc::vec![
                    (0, Value::U8(level)),
                    // The transition time is the device's own.
                    (1, Value::Null),
                    (2, Value::U8(0)),
                    (3, Value::U8(0)),
                ]),
            ),
        }
    }
}

/// What a change of a group's settings names; `None` stays as it is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupChange {
    /// The new name.
    pub name: Option<String>,
    /// The new topic name.
    pub topic: Option<String>,
    /// Whether the adapters may switch the group.
    pub set_allowed: Option<bool>,
}

/// The groups of the controller; see the module documentation.
pub struct Groups {
    storage: Arc<dyn Storage>,
    groups: BTreeMap<GroupId, Group>,
    cleanups: Vec<Cleanup>,
}

impl core::fmt::Debug for Groups {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Groups")
            .field("groups", &self.groups.len())
            .field("cleanups", &self.cleanups.len())
            .finish_non_exhaustive()
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    let characters = name.chars().count();
    if characters == 0 || characters > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(Error::InvalidGroupName);
    }
    Ok(())
}

impl Groups {
    /// Reads the groups from the storage; none when nothing is stored.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] when the storage fails, [`Error::CorruptRecord`] when the record
    /// cannot be read. It is left as it is: it holds the keys the devices have.
    pub fn load(storage: Arc<dyn Storage>) -> Result<Self, Error> {
        let (groups, cleanups) = match storage.load(record::KEY)? {
            None => (BTreeMap::new(), Vec::new()),
            Some(bytes) => {
                record::read(&bytes).map_err(|_| Error::CorruptRecord { key: record::KEY })?
            }
        };
        Ok(Self {
            storage,
            groups,
            cleanups,
        })
    }

    fn save(&self) -> Result<(), Error> {
        let bytes = record::write(&self.groups, &self.cleanups);
        self.storage.store(record::KEY, &bytes)?;
        Ok(())
    }

    /// Changes the groups and stores them; when they cannot be stored, nothing is changed.
    fn change<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let before = (self.groups.clone(), self.cleanups.clone());
        let result = change(self).and_then(|value| self.save().map(|()| value));
        if result.is_err() {
            (self.groups, self.cleanups) = before;
        }
        result
    }

    /// The groups, in ascending order of their ids.
    pub fn groups(&self) -> impl Iterator<Item = &Group> {
        self.groups.values()
    }

    /// One group.
    #[must_use]
    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.get(&id)
    }

    /// The group with this topic name.
    #[must_use]
    pub fn by_topic(&self, topic: &str) -> Option<&Group> {
        self.groups.values().find(|group| group.topic == topic)
    }

    /// The key of a group, for the engine that sends to it.
    #[must_use]
    pub fn key(&self, id: GroupId) -> Option<GroupKey> {
        self.groups.get(&id).map(Group::key_for_engine)
    }

    fn check_topic(&self, own: Option<GroupId>, topic: &str) -> Result<(), Error> {
        check_topic(topic).map_err(Error::InvalidTopic)?;
        match self.by_topic(topic) {
            Some(other) if Some(other.id) != own => Err(Error::GroupTopicTaken { group: other.id }),
            _ => Ok(()),
        }
    }

    /// Creates a group without members and stores it. Without a topic name the group gets
    /// one from its name, or `group-<id>`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidGroupName`], [`Error::InvalidTopic`], [`Error::GroupTopicTaken`],
    /// [`Error::TooManyGroups`], [`Error::Storage`].
    pub fn create(
        &mut self,
        name: String,
        topic: Option<String>,
        key: Key,
    ) -> Result<GroupId, Error> {
        check_name(&name)?;
        if self.groups.len() >= MAX_GROUPS {
            return Err(Error::TooManyGroups { max: MAX_GROUPS });
        }
        let id = (1..=u16::MAX)
            .map(GroupId::new)
            .find(|id| !self.groups.contains_key(id))
            .ok_or(Error::TooManyGroups { max: MAX_GROUPS })?;
        let topic = match topic {
            Some(topic) => {
                self.check_topic(None, &topic)?;
                topic
            }
            None => {
                let fallback = alloc::format!("group-{}", id.raw());
                topic_from_label(&name)
                    .filter(|topic| self.check_topic(None, topic).is_ok())
                    .unwrap_or(fallback)
            }
        };
        self.check_topic(None, &topic)?;
        self.change(|groups| {
            groups.groups.insert(
                id,
                Group {
                    id,
                    name,
                    topic,
                    set_allowed: true,
                    key,
                    revision: 1,
                    members: BTreeMap::new(),
                },
            );
            Ok(id)
        })
    }

    /// Changes the name, the topic name or the `set` switch of a group. No device is
    /// concerned: the name of a group lives in the controller.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownGroup`], [`Error::InvalidGroupName`], [`Error::InvalidTopic`],
    /// [`Error::GroupTopicTaken`], [`Error::Storage`].
    pub fn configure(&mut self, id: GroupId, change: GroupChange) -> Result<(), Error> {
        if !self.groups.contains_key(&id) {
            return Err(Error::UnknownGroup(id));
        }
        if let Some(name) = &change.name {
            check_name(name)?;
        }
        if let Some(topic) = &change.topic {
            self.check_topic(Some(id), topic)?;
        }
        self.change(|groups| {
            let group = groups.groups.get_mut(&id).ok_or(Error::UnknownGroup(id))?;
            if let Some(name) = change.name {
                group.name = name;
            }
            if let Some(topic) = change.topic {
                group.topic = topic;
            }
            if let Some(set_allowed) = change.set_allowed {
                group.set_allowed = set_allowed;
            }
            Ok(())
        })
    }

    /// Notes that `endpoints` of `node` left `group`.
    fn leave(
        &mut self,
        node: NodeId,
        group: GroupId,
        endpoints: impl IntoIterator<Item = EndpointId>,
    ) {
        let at = self
            .cleanups
            .iter()
            .position(|cleanup| cleanup.node == node && cleanup.group == group)
            .unwrap_or_else(|| {
                self.cleanups.push(Cleanup {
                    node,
                    group,
                    endpoints: Vec::new(),
                });
                self.cleanups.len() - 1
            });
        let cleanup = &mut self.cleanups[at];
        cleanup.endpoints.extend(endpoints);
        cleanup.endpoints.sort_unstable();
        cleanup.endpoints.dedup();
    }

    /// Deletes a group. Its members become clean-ups of their nodes. The answer is the
    /// nodes that had members.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownGroup`], [`Error::Storage`].
    pub fn delete(&mut self, id: GroupId) -> Result<BTreeSet<NodeId>, Error> {
        self.change(|groups| {
            let group = groups.groups.remove(&id).ok_or(Error::UnknownGroup(id))?;
            let mut nodes = BTreeSet::new();
            for (member, record) in &group.members {
                // A member that was never given anything, or that refused and was cleaned
                // up, has nothing to drop.
                if record.applied != 0 || record.refused.is_none() {
                    groups.leave(member.node, id, [member.endpoint]);
                    nodes.insert(member.node);
                }
            }
            Ok(nodes)
        })
    }

    /// Makes an endpoint a member of a group; the device is told by the next task of its
    /// node. A member that is there already stays as it is, except that one the device
    /// refused is asked again. `true` when the device is to be asked.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownGroup`], [`Error::TooManyMembers`], [`Error::Storage`].
    pub fn add_member(&mut self, id: GroupId, member: Member) -> Result<bool, Error> {
        let group = self.groups.get(&id).ok_or(Error::UnknownGroup(id))?;
        match group.member(member) {
            Some(MemberState::Done) => return Ok(false),
            Some(MemberState::Pending(_)) => return Ok(true),
            None if group.members.len() >= MAX_MEMBERS => {
                return Err(Error::TooManyMembers { max: MAX_MEMBERS });
            }
            // A new member, or one the device refused: it is asked.
            Some(MemberState::Refused(_)) | None => {}
        }
        self.change(|groups| {
            let group = groups.groups.get_mut(&id).ok_or(Error::UnknownGroup(id))?;
            let record = group.members.entry(member).or_default();
            record.refused = None;
            record.failure = None;
            // An endpoint that comes back before its node dropped it has nothing to drop.
            for cleanup in &mut groups.cleanups {
                if cleanup.node == member.node && cleanup.group == id {
                    cleanup
                        .endpoints
                        .retain(|endpoint| *endpoint != member.endpoint);
                }
            }
            groups
                .cleanups
                .retain(|cleanup| !cleanup.endpoints.is_empty());
            Ok(true)
        })
    }

    /// Removes a member and gives the group `new_key`: the members that stay are pending
    /// until their devices have it. The device of the member that left is told by the next
    /// task of its node.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownGroup`], [`Error::UnknownMember`], [`Error::Storage`].
    pub fn remove_member(
        &mut self,
        id: GroupId,
        member: Member,
        new_key: Key,
    ) -> Result<(), Error> {
        let group = self.groups.get(&id).ok_or(Error::UnknownGroup(id))?;
        if !group.members.contains_key(&member) {
            return Err(Error::UnknownMember {
                group: id,
                node: member.node,
                endpoint: member.endpoint,
            });
        }
        self.change(|groups| {
            let group = groups.groups.get_mut(&id).ok_or(Error::UnknownGroup(id))?;
            group.members.remove(&member);
            group.key = new_key;
            group.revision = group.revision.wrapping_add(1).max(1);
            for record in group.members.values_mut() {
                record.failure = None;
            }
            groups.leave(member.node, id, [member.endpoint]);
            Ok(())
        })
    }

    /// Forgets a node that was removed from the controller: its memberships and its
    /// clean-ups. Every group it was a member of gets a new key from `new_key`. The answer
    /// is those groups.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`].
    pub fn forget_node(
        &mut self,
        node: NodeId,
        mut new_key: impl FnMut() -> Option<Key>,
    ) -> Result<Vec<GroupId>, Error> {
        let concerned: Vec<GroupId> = self
            .groups
            .values()
            .filter(|group| group.members.keys().any(|member| member.node == node))
            .map(|group| group.id)
            .collect();
        if concerned.is_empty() && !self.cleanups.iter().any(|cleanup| cleanup.node == node) {
            return Ok(concerned);
        }
        // The keys first: a random source that fails changes nothing.
        let mut keys = Vec::with_capacity(concerned.len());
        for _ in &concerned {
            keys.push(new_key().ok_or(Error::NoRandomness)?);
        }
        self.change(|groups| {
            groups.cleanups.retain(|cleanup| cleanup.node != node);
            for (id, key) in concerned.iter().zip(keys) {
                if let Some(group) = groups.groups.get_mut(id) {
                    group.members.retain(|member, _| member.node != node);
                    group.key = key;
                    group.revision = group.revision.wrapping_add(1).max(1);
                    for record in group.members.values_mut() {
                        record.failure = None;
                    }
                }
            }
            Ok(concerned.clone())
        })
    }

    /// The devices that still have to drop `group`, with the endpoints that left it: of a
    /// group that was deleted, or of members that were removed.
    #[must_use]
    pub fn leaving(&self, group: GroupId) -> Vec<(NodeId, Vec<EndpointId>)> {
        self.cleanups
            .iter()
            .filter(|cleanup| cleanup.group == group)
            .map(|cleanup| (cleanup.node, cleanup.endpoints.clone()))
            .collect()
    }

    /// The nodes that have members or still have to drop a group.
    #[must_use]
    pub fn nodes(&self) -> BTreeSet<NodeId> {
        self.cleanups
            .iter()
            .map(|cleanup| cleanup.node)
            .chain(
                self.groups
                    .values()
                    .flat_map(|group| group.members.keys().map(|member| member.node)),
            )
            .collect()
    }

    /// The nodes something is due on.
    #[must_use]
    pub fn due_nodes(&self) -> BTreeSet<NodeId> {
        let mut nodes: BTreeSet<NodeId> =
            self.cleanups.iter().map(|cleanup| cleanup.node).collect();
        for group in self.groups.values() {
            for (member, record) in &group.members {
                if matches!(group.state_of(record), MemberState::Pending(_)) {
                    nodes.insert(member.node);
                }
            }
        }
        nodes
    }

    /// The endpoints of `node` that are members of `group` and not refused.
    fn wanted(&self, node: NodeId, group: GroupId) -> Vec<EndpointId> {
        self.groups.get(&group).map_or_else(Vec::new, |group| {
            group
                .members
                .iter()
                .filter(|(member, record)| {
                    member.node == node
                        && !matches!(group.state_of(record), MemberState::Refused(_))
                })
                .map(|(member, _)| member.endpoint)
                .collect()
        })
    }

    /// What is due on `node`, or `None` when nothing is.
    #[must_use]
    pub fn task(&self, node: NodeId) -> Option<NodeTask> {
        let mut task = NodeTask::default();
        for cleanup in self.cleanups.iter().filter(|cleanup| cleanup.node == node) {
            task.leaves.push(Leave {
                group: cleanup.group,
                endpoints: cleanup.endpoints.clone(),
                remaining: self.wanted(node, cleanup.group),
            });
        }
        for group in self.groups.values() {
            let pending = group.members.iter().any(|(member, record)| {
                member.node == node && matches!(group.state_of(record), MemberState::Pending(_))
            });
            if pending {
                task.joins.push(Join {
                    group: group.id,
                    key: group.key_for_engine(),
                    revision: group.revision,
                    endpoints: self.wanted(node, group.id),
                });
            }
        }
        (!task.leaves.is_empty() || !task.joins.is_empty()).then_some(task)
    }

    /// Takes in how a task of `node` went and stores it. What changed since the task was
    /// made (another key, a member that left) is not overwritten by its outcome.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`]; the outcome is kept in memory then and stored with the next
    /// change.
    pub fn record(
        &mut self,
        node: NodeId,
        task: &NodeTask,
        outcome: NodeOutcome,
    ) -> Result<(), Error> {
        for (leave, result) in task.leaves.iter().zip(outcome.leaves) {
            // Dropped, or the device will not: either way it is not asked again.
            if !matches!(result, Err(Failure::Retry(_))) {
                for cleanup in &mut self.cleanups {
                    if cleanup.node == node && cleanup.group == leave.group {
                        cleanup
                            .endpoints
                            .retain(|endpoint| !leave.endpoints.contains(endpoint));
                    }
                }
            }
        }
        self.cleanups
            .retain(|cleanup| !cleanup.endpoints.is_empty());
        for (join, results) in task.joins.iter().zip(outcome.joins) {
            let Some(group) = self.groups.get_mut(&join.group) else {
                continue;
            };
            // The group was deleted while the device was asked, and its id is another
            // group's now, whose revisions begin again: this outcome says nothing about it.
            if group.revision == join.revision && group.key != join.key.epoch_key {
                continue;
            }
            for (endpoint, result) in join.endpoints.iter().zip(results) {
                let member = Member {
                    node,
                    endpoint: *endpoint,
                };
                let Some(record) = group.members.get_mut(&member) else {
                    continue;
                };
                match result {
                    Ok(()) => {
                        record.applied = join.revision;
                        record.refused = None;
                        record.failure = None;
                    }
                    Err(Failure::Retry(reason)) => record.failure = Some(reason),
                    Err(Failure::Refused(refusal)) => {
                        // The device was cleaned of the group.
                        record.applied = 0;
                        record.refused = Some((join.revision, refusal));
                        record.failure = None;
                    }
                }
            }
        }
        self.save()
    }
}

#[cfg(test)]
mod tests;
