//! What a group needs on a member device, and the order it is given and taken in.
//!
//! A device follows a group when four things are there:
//!
//! 1. the **key set** of the group (Group Key Management, `KeySetWrite`);
//! 2. the entry of the **group key map** that maps the group to that key set;
//! 3. the **membership** of the endpoint (Groups, `AddGroup`);
//! 4. an **access control entry** that gives the group the privilege to operate.
//!
//! They are given in this order and taken in the reverse one, so a device never acts on a
//! group it has no key for and never keeps a right for a group it left: the access control
//! entry is the last thing a member gets and the first it loses.
//!
//! # Other people's entries
//!
//! The group key map and the access control list are lists of the whole fabric: a write
//! replaces every entry the fabric has. So each is read, changed and written:
//!
//! - what is read is the controller's fabric only (the engine reads fabric-filtered, and
//!   an entry that names another fabric index than the controller's is dropped all the
//!   same), so no entry of another administrator's fabric is ever written back as ours;
//! - of the fabric's own entries, only those of the group at hand are touched: a key map
//!   entry with its group id, and the one access control entry whose authentication mode
//!   is "group" and whose only subject is that group. Every other entry is written back as
//!   it was read, the administrator entry of the controller first of all;
//! - a list that has no administrator entry is never written: that read cannot be right,
//!   and writing it would lock the controller out;
//! - a list that is as it should be is not written at all.
//!
//! # As narrow as it can be
//!
//! The access control entry of a group names the group as its only subject, the privilege
//! "operate", and as its targets exactly the member endpoints of this device. It gives the
//! group nothing on any other endpoint and nothing to view or manage.
//!
//! # When a device says no
//!
//! A device without the Groups cluster on the endpoint, or without room for the key, the
//! map entry, the membership or the access control entry (`RESOURCE_EXHAUSTED`), is
//! refused for that member with the reason. What the attempt had put on the device for the
//! group is taken off again, unless another endpoint of the device stays a member. A device
//! that does not answer is not refused: the attempt says so and is repeated later, and
//! every step is safe to repeat.
//!
//! Nothing here logs or returns a key.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use matter_rs_engine::{
    AttributeId, AttributeWrite, ClusterId, CommandId, CommandPath, ConcreteAttributePath,
    ControllerRunning, EndpointId, Error as EngineError, GroupId, InvokeResult, NodeId, PeerStatus,
    Status, Value,
};

use super::{Join, Leave, NodeTask, Refusal};

const ROOT: EndpointId = EndpointId::new(0);
const GROUPS: ClusterId = ClusterId::new(0x0004);
const ADD_GROUP: CommandId = CommandId::new(0x00);
const REMOVE_GROUP: CommandId = CommandId::new(0x03);
const ACCESS_CONTROL: ClusterId = ClusterId::new(0x001F);
const ACL: ConcreteAttributePath =
    ConcreteAttributePath::new(ROOT, ACCESS_CONTROL, AttributeId::new(0x0000));
const OPERATIONAL_CREDENTIALS: ClusterId = ClusterId::new(0x003E);
const CURRENT_FABRIC_INDEX: ConcreteAttributePath =
    ConcreteAttributePath::new(ROOT, OPERATIONAL_CREDENTIALS, AttributeId::new(0x0005));
const GROUP_KEY_MANAGEMENT: ClusterId = ClusterId::new(0x003F);
const GROUP_KEY_MAP: ConcreteAttributePath =
    ConcreteAttributePath::new(ROOT, GROUP_KEY_MANAGEMENT, AttributeId::new(0x0000));
const KEY_SET_WRITE: CommandId = CommandId::new(0x00);
const KEY_SET_REMOVE: CommandId = CommandId::new(0x03);

/// The field of a fabric-scoped entry that holds its fabric index; a device fills it in
/// itself when the entry is written.
const FABRIC_INDEX: u64 = 254;
const PRIVILEGE_OPERATE: u8 = 3;
const PRIVILEGE_ADMINISTER: u8 = 5;
const AUTH_MODE_GROUP: u8 = 3;
/// The security policy of a key set: trust first, which every device supports.
const TRUST_FIRST: u8 = 0;

/// The kind of a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalKind {
    /// The endpoint has no Groups cluster, or the device has no such endpoint.
    NoGroups,
    /// The device has no room for another group, key or access control entry.
    NoRoom,
    /// The device refused for another reason.
    Refused,
}

impl RefusalKind {
    /// A short, stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoGroups => "no-groups",
            Self::NoRoom => "no-room",
            Self::Refused => "refused",
        }
    }

    /// The kind with this number in a stored record.
    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::NoGroups),
            1 => Some(Self::NoRoom),
            2 => Some(Self::Refused),
            _ => None,
        }
    }

    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::NoGroups => 0,
            Self::NoRoom => 1,
            Self::Refused => 2,
        }
    }
}

/// Why something was not carried out on a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The device was not reached, or the attempt failed in a way that may pass: it is
    /// repeated. The text says what happened.
    Retry(String),
    /// The device said no.
    Refused(Refusal),
}

impl Failure {
    fn refused(kind: RefusalKind, detail: impl Into<String>) -> Self {
        Self::Refused(Refusal {
            kind,
            detail: detail.into(),
        })
    }
}

/// How a [`NodeTask`] went: one result per leave, and per join one result per endpoint, in
/// the order of the task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NodeOutcome {
    /// What became of each leave.
    pub leaves: Vec<Result<(), Failure>>,
    /// What became of each endpoint of each join.
    pub joins: Vec<Vec<Result<(), Failure>>>,
}

impl NodeOutcome {
    /// The outcome of a task that could not be begun: everything is to be repeated.
    #[must_use]
    pub fn not_tried(task: &NodeTask, reason: &str) -> Self {
        let retry = || Err(Failure::Retry(String::from(reason)));
        Self {
            leaves: task.leaves.iter().map(|_| retry()).collect(),
            joins: task
                .joins
                .iter()
                .map(|join| join.endpoints.iter().map(|_| retry()).collect())
                .collect(),
        }
    }
}

/// The failure an error of the engine stands for.
fn engine_failure(error: &EngineError) -> Failure {
    match error {
        EngineError::InteractionRefused { status, .. } => status_failure(*status, "the request"),
        EngineError::NodeUnreachable(_) => {
            Failure::Retry(String::from("the device did not answer"))
        }
        other => Failure::Retry(other.to_string()),
    }
}

/// The failure a status of a device stands for; `what` names what was asked.
fn status_failure(status: PeerStatus, what: &str) -> Failure {
    let name = status.status().map_or_else(
        || format!("status 0x{:02X}", status.code),
        |status| status.to_string(),
    );
    match status.status() {
        Some(Status::ResourceExhausted) => Failure::refused(
            RefusalKind::NoRoom,
            format!("the device has no room for {what} ({name})"),
        ),
        Some(
            Status::UnsupportedCluster | Status::UnsupportedEndpoint | Status::UnsupportedCommand,
        ) => Failure::refused(
            RefusalKind::NoGroups,
            format!("the device does not support {what} ({name})"),
        ),
        // A device that is busy or that timed out says nothing about the group.
        Some(Status::Busy | Status::Timeout) => {
            Failure::Retry(format!("the device answered {what} with {name}"))
        }
        _ => Failure::refused(
            RefusalKind::Refused,
            format!("the device answered {what} with {name}"),
        ),
    }
}

fn field(entry: &Value, tag: u64) -> Option<&Value> {
    match entry {
        Value::Struct(fields) => fields
            .iter()
            .find(|(candidate, _)| *candidate == tag)
            .map(|(_, value)| value),
        _ => None,
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::U8(number) => Some(u64::from(*number)),
        Value::U16(number) => Some(u64::from(*number)),
        Value::U32(number) => Some(u64::from(*number)),
        Value::U64(number) => Some(*number),
        _ => None,
    }
}

/// One device, as the steps below see it.
struct Device<'a> {
    controller: &'a dyn ControllerRunning,
    node: NodeId,
}

impl Device<'_> {
    async fn invoke(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        command: CommandId,
        fields: Value,
        what: &str,
    ) -> Result<InvokeResult, Failure> {
        let path = CommandPath::new(endpoint, cluster, command);
        let result = self
            .controller
            .invoke(self.node, path, fields, None)
            .await
            .map_err(|error| engine_failure(&error))?;
        match result {
            InvokeResult::Status(status) if !status.is_success() => {
                Err(status_failure(status, what))
            }
            other => Ok(other),
        }
    }

    /// Reads a list of the controller's fabric: its entries without their fabric index.
    async fn fabric_list(
        &self,
        path: ConcreteAttributePath,
        what: &str,
    ) -> Result<Vec<Value>, Failure> {
        let reports = self
            .controller
            .read(self.node, vec![path.into(), CURRENT_FABRIC_INDEX.into()])
            .await
            .map_err(|error| engine_failure(&error))?;
        let value = |wanted: ConcreteAttributePath| {
            reports
                .iter()
                .find(|report| report.path == wanted)
                .and_then(|report| report.value())
        };
        let own = value(CURRENT_FABRIC_INDEX).and_then(as_u64);
        let Some(Value::List(entries)) = value(path) else {
            return Err(Failure::Retry(format!("the device did not report {what}")));
        };
        Ok(entries
            .iter()
            // An entry that says it is another fabric's is not ours to write.
            .filter(|entry| match (field(entry, FABRIC_INDEX).and_then(as_u64), own) {
                (Some(index), Some(own)) => index == own,
                _ => true,
            })
            .map(|entry| match entry {
                Value::Struct(fields) => Value::Struct(
                    fields
                        .iter()
                        .filter(|(tag, _)| *tag != FABRIC_INDEX)
                        .cloned()
                        .collect(),
                ),
                other => other.clone(),
            })
            .collect())
    }

    async fn write_list(
        &self,
        path: ConcreteAttributePath,
        entries: Vec<Value>,
        what: &str,
    ) -> Result<(), Failure> {
        let results = self
            .controller
            .write(
                self.node,
                vec![AttributeWrite::new(path, Value::List(entries))],
                None,
            )
            .await
            .map_err(|error| engine_failure(&error))?;
        match results.iter().find(|result| !result.status.is_success()) {
            Some(result) => Err(status_failure(result.status, what)),
            None => Ok(()),
        }
    }

    /// Step 1: the key set of the group.
    async fn write_key(&self, join: &Join) -> Result<(), Failure> {
        let key_set = Value::Struct(vec![(
            0,
            Value::Struct(vec![
                (0, Value::U16(join.key.key_set)),
                (1, Value::U8(TRUST_FIRST)),
                (2, Value::Octets(join.key.epoch_key.expose().to_vec())),
                (3, Value::U64(join.key.epoch_start)),
                (4, Value::Null),
                (5, Value::Null),
                (6, Value::Null),
                (7, Value::Null),
            ]),
        )]);
        self.invoke(
            ROOT,
            GROUP_KEY_MANAGEMENT,
            KEY_SET_WRITE,
            key_set,
            "the key of the group",
        )
        .await
        .map(|_| ())
    }

    async fn remove_key(&self, key_set: u16) -> Result<(), Failure> {
        let fields = Value::Struct(vec![(0, Value::U16(key_set))]);
        match self
            .invoke(
                ROOT,
                GROUP_KEY_MANAGEMENT,
                KEY_SET_REMOVE,
                fields,
                "the key of the group",
            )
            .await
        {
            // A key set that is not there is removed.
            Ok(_) | Err(Failure::Refused(_)) => Ok(()),
            Err(retry) => Err(retry),
        }
    }

    /// Step 2: the entry that maps the group to its key set, or none with `None`.
    async fn map_group(&self, group: GroupId, key_set: Option<u16>) -> Result<(), Failure> {
        let what = "the group key map";
        let read = self.fabric_list(GROUP_KEY_MAP, what).await?;
        let of_group =
            |entry: &Value| field(entry, 1).and_then(as_u64) == Some(u64::from(group.raw()));
        let mut entries: Vec<Value> = read
            .iter()
            .filter(|entry| !of_group(entry))
            .cloned()
            .collect();
        if let Some(key_set) = key_set {
            entries.push(Value::Struct(vec![
                (1, Value::U16(group.raw())),
                (2, Value::U16(key_set)),
            ]));
        }
        let unchanged = entries.len() == read.len()
            && read
                .iter()
                .filter(|entry| of_group(entry))
                .all(|entry| field(entry, 2).and_then(as_u64) == key_set.map(u64::from));
        if unchanged {
            return Ok(());
        }
        self.write_list(GROUP_KEY_MAP, entries, what).await
    }

    /// Step 3 for one endpoint.
    async fn add_group(&self, endpoint: EndpointId, group: GroupId) -> Result<(), Failure> {
        let what = "the membership of the group";
        // The name of a group lives in the controller.
        let fields = Value::Struct(vec![
            (0, Value::U16(group.raw())),
            (1, Value::Utf8(String::new())),
        ]);
        let answer = self
            .invoke(endpoint, GROUPS, ADD_GROUP, fields, what)
            .await?;
        response_status(&answer).map_or(Ok(()), |status| Err(status_failure(status, what)))
    }

    async fn remove_group(&self, endpoint: EndpointId, group: GroupId) -> Result<(), Failure> {
        let fields = Value::Struct(vec![(0, Value::U16(group.raw()))]);
        match self
            .invoke(
                endpoint,
                GROUPS,
                REMOVE_GROUP,
                fields,
                "the membership of the group",
            )
            .await
        {
            // Whatever the device answers: an endpoint that is no member, or that is gone,
            // has left.
            Ok(_) | Err(Failure::Refused(_)) => Ok(()),
            Err(retry) => Err(retry),
        }
    }

    /// Step 4: the access control entry of the group, for these endpoints; none when the
    /// list is empty.
    async fn allow(&self, group: GroupId, endpoints: &[EndpointId]) -> Result<(), Failure> {
        let what = "the access control entry of the group";
        let read = self.fabric_list(ACL, "the access control list").await?;
        let administers = |entry: &Value| {
            field(entry, 1).and_then(as_u64) == Some(u64::from(PRIVILEGE_ADMINISTER))
        };
        if !read.iter().any(administers) {
            // Never written back: the controller's own entry would be lost.
            return Err(Failure::Retry(String::from(
                "the access control list the device reported has no administrator entry",
            )));
        }
        let of_group = |entry: &Value| {
            field(entry, 2).and_then(as_u64) == Some(u64::from(AUTH_MODE_GROUP))
                && matches!(
                    field(entry, 3),
                    Some(Value::List(subjects))
                        if subjects.len() == 1
                            && as_u64(&subjects[0]) == Some(u64::from(group.raw()))
                )
        };
        let wanted = (!endpoints.is_empty()).then(|| {
            Value::Struct(vec![
                (1, Value::U8(PRIVILEGE_OPERATE)),
                (2, Value::U8(AUTH_MODE_GROUP)),
                (3, Value::List(vec![Value::U64(u64::from(group.raw()))])),
                (
                    4,
                    Value::List(
                        endpoints
                            .iter()
                            .map(|endpoint| {
                                Value::Struct(vec![
                                    (0, Value::Null),
                                    (1, Value::U16(endpoint.raw())),
                                    (2, Value::Null),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ])
        });
        let there: Vec<&Value> = read.iter().filter(|entry| of_group(entry)).collect();
        let unchanged = match (&wanted, there.as_slice()) {
            (None, []) => true,
            (Some(wanted), [one]) => {
                targets(one) == targets(wanted)
                    && field(one, 1).and_then(as_u64) == Some(u64::from(PRIVILEGE_OPERATE))
            }
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let mut entries: Vec<Value> = read
            .iter()
            .filter(|entry| !of_group(entry))
            .cloned()
            .collect();
        entries.extend(wanted);
        self.write_list(ACL, entries, what).await
    }

    /// Takes everything of a group off the device, in the order that never leaves a right
    /// without its group. The first step that does not get through ends it.
    async fn drop_group(&self, group: GroupId, endpoints: &[EndpointId]) -> Result<(), Failure> {
        self.allow(group, &[]).await?;
        for endpoint in endpoints {
            self.remove_group(*endpoint, group).await?;
        }
        self.map_group(group, None).await?;
        // The key set of a group has the group's id.
        self.remove_key(group.raw()).await
    }

    async fn leave(&self, leave: &Leave) -> Result<(), Failure> {
        if leave.remaining.is_empty() {
            return self.drop_group(leave.group, &leave.endpoints).await;
        }
        // Other endpoints stay: the right is narrowed to them first.
        self.allow(leave.group, &leave.remaining).await?;
        for endpoint in &leave.endpoints {
            self.remove_group(*endpoint, leave.group).await?;
        }
        Ok(())
    }

    async fn join(&self, join: &Join) -> Vec<Result<(), Failure>> {
        let all = |result: Result<(), Failure>| -> Vec<Result<(), Failure>> {
            join.endpoints.iter().map(|_| result.clone()).collect()
        };
        if join.endpoints.is_empty() {
            return Vec::new();
        }
        // Until the last step a failure concerns every endpoint.
        let prepared = async {
            self.write_key(join).await?;
            self.map_group(join.group, Some(join.key.key_set)).await
        }
        .await;
        if let Err(failure) = prepared {
            return all(self.give_up(join, &join.endpoints, failure).await);
        }
        let mut results = Vec::with_capacity(join.endpoints.len());
        for endpoint in &join.endpoints {
            let added = self.add_group(*endpoint, join.group).await;
            let lost = matches!(added, Err(Failure::Retry(_)));
            results.push(added);
            if lost {
                // The device is gone: the rest is for the next attempt.
                let reason = Err(Failure::Retry(String::from("the device did not answer")));
                results.resize(join.endpoints.len(), reason);
                return results;
            }
        }
        let members: Vec<EndpointId> = join
            .endpoints
            .iter()
            .zip(&results)
            .filter(|(_, result)| result.is_ok())
            .map(|(endpoint, _)| *endpoint)
            .collect();
        if members.is_empty() {
            // No endpoint took the group: the device keeps nothing of it.
            if let Err(Failure::Retry(reason)) = self.drop_group(join.group, &[]).await {
                log::debug!(
                    "node {}: group {} could not be taken off again: {reason}",
                    self.node,
                    join.group
                );
            }
            return results;
        }
        if let Err(failure) = self.allow(join.group, &members).await {
            let failure = self.give_up(join, &members, failure).await;
            for result in &mut results {
                if result.is_ok() {
                    *result = failure.clone();
                }
            }
        }
        results
    }

    /// After a step of a join failed: when the device said no, what the join had put on
    /// it is taken off again. The answer is what the members are told.
    async fn give_up(
        &self,
        join: &Join,
        added: &[EndpointId],
        failure: Failure,
    ) -> Result<(), Failure> {
        if matches!(failure, Failure::Refused(_))
            && let Err(Failure::Retry(reason)) = self.drop_group(join.group, added).await
        {
            // The refusal stands; what is left on the device is the membership of a group
            // nobody has a right for.
            log::debug!(
                "node {}: group {} could not be taken off again: {reason}",
                self.node,
                join.group
            );
        }
        Err(failure)
    }
}

/// The status in the response of `AddGroup` and `RemoveGroup` when it is not success.
fn response_status(answer: &InvokeResult) -> Option<PeerStatus> {
    let InvokeResult::Response { fields, .. } = answer else {
        return None;
    };
    let code = field(fields, 0).and_then(as_u64)?;
    (code != 0).then(|| PeerStatus::new(u8::try_from(code).unwrap_or(u8::MAX)))
}

/// The targets of an access control entry, as endpoint numbers; `None` for an entry whose
/// targets are not endpoints alone.
fn targets(entry: &Value) -> Option<Vec<u64>> {
    let Some(Value::List(targets)) = field(entry, 4) else {
        return None;
    };
    let mut endpoints = Vec::with_capacity(targets.len());
    for target in targets {
        let plain = matches!(field(target, 0), None | Some(Value::Null))
            && matches!(field(target, 2), None | Some(Value::Null));
        endpoints.push(field(target, 1).and_then(as_u64).filter(|_| plain)?);
    }
    endpoints.sort_unstable();
    Some(endpoints)
}

/// Carries out what is due on one node: first what it drops, then what it gets. It ends
/// when the device stops answering; what was not reached is reported as to be repeated.
///
/// The caller bounds the time: dropping the future between two steps leaves the device in
/// a state the next attempt completes.
pub async fn apply(
    controller: &dyn ControllerRunning,
    node: NodeId,
    task: &NodeTask,
) -> NodeOutcome {
    let device = Device { controller, node };
    let mut outcome = NodeOutcome::default();
    let mut lost: Option<String> = None;
    for leave in &task.leaves {
        let result = match &lost {
            Some(reason) => Err(Failure::Retry(reason.clone())),
            None => device.leave(leave).await,
        };
        if let Err(Failure::Retry(reason)) = &result {
            lost.get_or_insert_with(|| reason.clone());
        }
        outcome.leaves.push(result);
    }
    for join in &task.joins {
        let results = match &lost {
            Some(reason) => join
                .endpoints
                .iter()
                .map(|_| Err(Failure::Retry(reason.clone())))
                .collect(),
            None => device.join(join).await,
        };
        if let Some(Err(Failure::Retry(reason))) = results
            .iter()
            .find(|result| matches!(result, Err(Failure::Retry(_))))
        {
            lost.get_or_insert_with(|| reason.clone());
        }
        outcome.joins.push(results);
    }
    outcome
}
