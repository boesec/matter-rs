//! The list of groups: what is wanted of every member against what its device was given.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use matter_rs_engine::{
    ClusterId, CommandId, EndpointId, GroupId, MemoryStorage, NodeId, Secret, Storage, Value,
};

use super::record::{self, KEY};
use super::{
    Failure, GroupAction, GroupChange, Groups, MAX_GROUPS, MAX_MEMBERS, Member, MemberState,
    NodeOutcome, Pending, Refusal, RefusalKind,
};
use crate::Error;
use crate::registry::RecordError;

fn key(byte: u8) -> super::Key {
    Secret::new([byte; 16])
}

fn member(node: u64, endpoint: u16) -> Member {
    Member {
        node: NodeId::new(node),
        endpoint: EndpointId::new(endpoint),
    }
}

fn fresh() -> (Arc<MemoryStorage>, Groups) {
    let storage = Arc::new(MemoryStorage::new());
    let groups = Groups::load(Arc::clone(&storage) as Arc<dyn Storage>).expect("nothing stored");
    (storage, groups)
}

/// Carries out the task of `node` with every step succeeding.
fn done(groups: &mut Groups, node: u64) {
    let node = NodeId::new(node);
    let task = groups.task(node).expect("something is due");
    let outcome = NodeOutcome {
        leaves: task.leaves.iter().map(|_| Ok(())).collect(),
        joins: task
            .joins
            .iter()
            .map(|join| join.endpoints.iter().map(|_| Ok(())).collect())
            .collect(),
    };
    groups.record(node, &task, outcome).expect("stored");
}

fn states(groups: &Groups, id: GroupId) -> Vec<(Member, &'static str)> {
    groups
        .group(id)
        .expect("the group")
        .members()
        .map(|(member, state)| (member, state.name()))
        .collect()
}

#[test]
fn groups_get_the_lowest_free_id_and_a_topic_of_their_own() {
    let (_, mut groups) = fresh();
    let first = groups
        .create(String::from("Living room"), None, key(1))
        .unwrap();
    let second = groups
        .create(String::from("Living room"), None, key(2))
        .unwrap();
    let third = groups
        .create(String::from("!!"), Some(String::from("kitchen")), key(3))
        .unwrap();
    assert_eq!((first.raw(), second.raw(), third.raw()), (1, 2, 3));
    assert_eq!(groups.group(first).unwrap().topic(), "living_room");
    // The name is taken as a topic: the second one falls back to its id.
    assert_eq!(groups.group(second).unwrap().topic(), "group-2");
    assert_eq!(groups.group(third).unwrap().topic(), "kitchen");
    assert_eq!(
        groups.by_topic("kitchen").map(super::Group::id),
        Some(third)
    );
    // The key set of a group has the group's id, and every group its own key.
    assert_eq!(groups.key(second).unwrap().key_set, 2);
    assert_ne!(
        groups.key(first).unwrap().epoch_key,
        groups.key(second).unwrap().epoch_key
    );

    groups.delete(second).unwrap();
    let again = groups.create(String::from("Attic"), None, key(4)).unwrap();
    assert_eq!(again.raw(), 2, "a free id is used again");
    assert_eq!(
        groups.key(again).unwrap().epoch_key,
        key(4),
        "with a new key"
    );
}

#[test]
fn names_topics_and_numbers_have_limits() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("one"), None, key(1)).unwrap();
    assert_eq!(
        groups.create(String::new(), None, key(2)),
        Err(Error::InvalidGroupName)
    );
    assert_eq!(
        groups.create("x".repeat(65), None, key(2)),
        Err(Error::InvalidGroupName)
    );
    assert_eq!(
        groups.create(String::from("a\nb"), None, key(2)),
        Err(Error::InvalidGroupName)
    );
    assert!(matches!(
        groups.create(String::from("two"), Some(String::from("a/b")), key(2)),
        Err(Error::InvalidTopic(_))
    ));
    assert_eq!(
        groups.create(String::from("two"), Some(String::from("one")), key(2)),
        Err(Error::GroupTopicTaken { group: id })
    );
    let other = groups.create(String::from("two"), None, key(2)).unwrap();
    assert_eq!(
        groups.configure(
            other,
            GroupChange {
                topic: Some(String::from("one")),
                ..GroupChange::default()
            }
        ),
        Err(Error::GroupTopicTaken { group: id })
    );
    // Its own topic is no clash, and a change of the name leaves the topic.
    groups
        .configure(
            other,
            GroupChange {
                name: Some(String::from("renamed")),
                topic: Some(String::from("two")),
                set_allowed: Some(false),
            },
        )
        .unwrap();
    let group = groups.group(other).unwrap();
    assert_eq!(
        (group.name(), group.topic(), group.set_allowed()),
        ("renamed", "two", false)
    );
    assert_eq!(
        groups.configure(GroupId::new(9), GroupChange::default()),
        Err(Error::UnknownGroup(GroupId::new(9)))
    );

    for number in 2..MAX_GROUPS {
        groups.create(format!("g{number}"), None, key(9)).unwrap();
    }
    assert_eq!(
        groups.create(String::from("one too many"), None, key(9)),
        Err(Error::TooManyGroups { max: MAX_GROUPS })
    );
    for endpoint in 0..MAX_MEMBERS {
        groups
            .add_member(id, member(2, u16::try_from(endpoint).unwrap()))
            .unwrap();
    }
    assert_eq!(
        groups.add_member(id, member(3, 1)),
        Err(Error::TooManyMembers { max: MAX_MEMBERS })
    );
}

#[test]
fn a_member_is_pending_until_its_device_was_given_the_group() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    assert!(groups.task(NodeId::new(2)).is_none());
    assert_eq!(groups.add_member(id, member(2, 1)), Ok(true));
    assert_eq!(groups.add_member(id, member(2, 3)), Ok(true));
    assert_eq!(groups.add_member(id, member(5, 1)), Ok(true));
    assert_eq!(
        groups.group(id).unwrap().member(member(2, 1)),
        Some(MemberState::Pending(Pending::NotTried))
    );
    assert_eq!(
        groups
            .due_nodes()
            .into_iter()
            .map(NodeId::raw)
            .collect::<Vec<_>>(),
        [2, 5]
    );

    // One task per node, with every endpoint of the node.
    let task = groups.task(NodeId::new(2)).unwrap();
    assert!(task.leaves.is_empty());
    assert_eq!(task.joins.len(), 1);
    assert_eq!(task.joins[0].group, id);
    assert_eq!(task.joins[0].key.key_set, id.raw());
    assert_eq!(
        task.joins[0].endpoints,
        [EndpointId::new(1), EndpointId::new(3)]
    );

    // The device did not answer: pending with what the attempt said, and due again.
    let outcome = NodeOutcome::not_tried(&task, "the device did not answer");
    groups.record(NodeId::new(2), &task, outcome).unwrap();
    assert_eq!(
        groups.group(id).unwrap().member(member(2, 1)),
        Some(MemberState::Pending(Pending::Failed(String::from(
            "the device did not answer"
        ))))
    );
    assert!(groups.task(NodeId::new(2)).is_some());

    done(&mut groups, 2);
    assert_eq!(
        states(&groups, id),
        [
            (member(2, 1), "done"),
            (member(2, 3), "done"),
            (member(5, 1), "pending")
        ]
    );
    assert!(
        groups.task(NodeId::new(2)).is_none(),
        "nothing is due twice"
    );
    // Adding a member again changes nothing and asks nobody.
    assert_eq!(groups.add_member(id, member(2, 1)), Ok(false));
    assert!(groups.task(NodeId::new(2)).is_none());
}

#[test]
fn a_refused_member_is_not_asked_again_until_it_is_added_again() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    groups.add_member(id, member(2, 2)).unwrap();
    let task = groups.task(NodeId::new(2)).unwrap();
    let refusal = Refusal {
        kind: RefusalKind::NoGroups,
        detail: String::from("no Groups cluster"),
    };
    let outcome = NodeOutcome {
        leaves: Vec::new(),
        joins: vec![vec![Ok(()), Err(Failure::Refused(refusal.clone()))]],
    };
    groups.record(NodeId::new(2), &task, outcome).unwrap();
    assert_eq!(
        groups.group(id).unwrap().member(member(2, 2)),
        Some(MemberState::Refused(refusal))
    );
    assert_eq!(
        groups.group(id).unwrap().member(member(2, 1)),
        Some(MemberState::Done)
    );
    assert!(
        groups.task(NodeId::new(2)).is_none(),
        "a refusal is not repeated"
    );

    // Asked for again, it is tried again; the member that is done is not in the way.
    assert_eq!(groups.add_member(id, member(2, 2)), Ok(true));
    let task = groups.task(NodeId::new(2)).unwrap();
    assert_eq!(
        task.joins[0].endpoints,
        [EndpointId::new(1), EndpointId::new(2)]
    );
}

#[test]
fn removing_a_member_changes_the_key_and_leaves_the_others_pending() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    for (node, endpoint) in [(2, 1), (3, 1), (4, 1)] {
        groups.add_member(id, member(node, endpoint)).unwrap();
        done(&mut groups, node);
    }
    assert!(groups.due_nodes().is_empty());

    groups.remove_member(id, member(3, 1), key(7)).unwrap();
    assert_eq!(groups.key(id).unwrap().epoch_key, key(7));
    assert_eq!(
        states(&groups, id),
        [(member(2, 1), "pending"), (member(4, 1), "pending")]
    );
    // The node that left drops everything: it has no endpoint in the group any more.
    let task = groups.task(NodeId::new(3)).unwrap();
    assert!(task.joins.is_empty());
    assert_eq!(task.leaves.len(), 1);
    assert_eq!(task.leaves[0].endpoints, [EndpointId::new(1)]);
    assert!(task.leaves[0].remaining.is_empty());
    // A member that stays is given the new key.
    let task = groups.task(NodeId::new(2)).unwrap();
    assert_eq!(task.joins[0].key.epoch_key, key(7));
    done(&mut groups, 2);
    done(&mut groups, 3);
    assert_eq!(
        states(&groups, id),
        [(member(2, 1), "done"), (member(4, 1), "pending")]
    );
    assert_eq!(
        groups
            .due_nodes()
            .into_iter()
            .map(NodeId::raw)
            .collect::<Vec<_>>(),
        [4],
        "the member that is off stays due"
    );

    assert_eq!(
        groups.remove_member(id, member(3, 1), key(8)),
        Err(Error::UnknownMember {
            group: id,
            node: NodeId::new(3),
            endpoint: EndpointId::new(1)
        })
    );
    assert_eq!(groups.key(id).unwrap().epoch_key, key(7), "nothing changed");
}

#[test]
fn an_outcome_of_an_older_key_does_not_count_for_the_new_one() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    groups.add_member(id, member(3, 1)).unwrap();
    let task = groups.task(NodeId::new(2)).unwrap();
    // While the device is being told, another member leaves and the key changes.
    groups.remove_member(id, member(3, 1), key(2)).unwrap();
    let outcome = NodeOutcome {
        leaves: Vec::new(),
        joins: vec![vec![Ok(())]],
    };
    groups.record(NodeId::new(2), &task, outcome).unwrap();
    assert!(matches!(
        groups.group(id).unwrap().member(member(2, 1)),
        Some(MemberState::Pending(_))
    ));
    assert_eq!(
        groups.task(NodeId::new(2)).unwrap().joins[0].key.epoch_key,
        key(2)
    );
}

/// A group that is deleted while its device is asked, and another one that gets its id at
/// once: the device has the key of the first, so the member of the second is not done.
#[test]
fn an_outcome_of_a_deleted_group_does_not_count_for_the_one_that_got_its_id() {
    let (_, mut groups) = fresh();
    let node = NodeId::new(7);
    let first = groups.create(String::from("one"), None, key(1)).unwrap();
    groups.add_member(first, member(7, 1)).unwrap();
    let task = groups.task(node).expect("the member is due");
    groups.delete(first).unwrap();
    let second = groups.create(String::from("two"), None, key(2)).unwrap();
    assert_eq!(second, first, "the id is used again");
    groups.add_member(second, member(7, 1)).unwrap();
    let outcome = NodeOutcome {
        leaves: vec![],
        joins: vec![vec![Ok(())]],
    };
    groups.record(node, &task, outcome).unwrap();
    assert_eq!(states(&groups, second), [(member(7, 1), "pending")]);
    done(&mut groups, 7);
    assert_eq!(states(&groups, second), [(member(7, 1), "done")]);
}

#[test]
fn an_endpoint_that_leaves_while_another_stays_keeps_the_key_on_the_device() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    groups.add_member(id, member(2, 2)).unwrap();
    done(&mut groups, 2);
    groups.remove_member(id, member(2, 2), key(2)).unwrap();
    let task = groups.task(NodeId::new(2)).unwrap();
    assert_eq!(task.leaves[0].endpoints, [EndpointId::new(2)]);
    assert_eq!(task.leaves[0].remaining, [EndpointId::new(1)]);
    assert_eq!(task.joins[0].endpoints, [EndpointId::new(1)]);

    // A leave that did not get through stays; one that the device refused is over.
    let mut outcome = NodeOutcome::not_tried(&task, "off");
    groups
        .record(NodeId::new(2), &task, outcome.clone())
        .unwrap();
    assert_eq!(groups.task(NodeId::new(2)).unwrap().leaves.len(), 1);
    outcome.leaves[0] = Err(Failure::Refused(Refusal {
        kind: RefusalKind::Refused,
        detail: String::from("no"),
    }));
    groups.record(NodeId::new(2), &task, outcome).unwrap();
    assert!(groups.task(NodeId::new(2)).unwrap().leaves.is_empty());

    // An endpoint that comes back before its node dropped it has nothing to drop.
    groups.remove_member(id, member(2, 1), key(3)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    let task = groups.task(NodeId::new(2)).unwrap();
    assert!(task.leaves.is_empty());
    assert_eq!(task.joins[0].endpoints, [EndpointId::new(1)]);
}

#[test]
fn a_deleted_group_is_dropped_by_its_devices_later() {
    let (_, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    groups.add_member(id, member(3, 4)).unwrap();
    done(&mut groups, 2);
    let nodes = groups.delete(id).unwrap();
    assert_eq!(
        nodes.into_iter().map(NodeId::raw).collect::<Vec<_>>(),
        [2, 3]
    );
    assert!(groups.group(id).is_none());
    assert!(groups.key(id).is_none());
    assert_eq!(groups.delete(id), Err(Error::UnknownGroup(id)));
    let task = groups.task(NodeId::new(3)).unwrap();
    assert_eq!(task.leaves[0].group, id);
    assert!(task.leaves[0].remaining.is_empty());
    done(&mut groups, 2);
    done(&mut groups, 3);
    assert!(groups.due_nodes().is_empty());
}

#[test]
fn a_node_that_is_forgotten_leaves_its_groups_which_get_new_keys() {
    let (_, mut groups) = fresh();
    let hall = groups.create(String::from("hall"), None, key(1)).unwrap();
    let attic = groups.create(String::from("attic"), None, key(2)).unwrap();
    groups.add_member(hall, member(2, 1)).unwrap();
    groups.add_member(hall, member(3, 1)).unwrap();
    groups.add_member(attic, member(3, 1)).unwrap();
    done(&mut groups, 2);
    done(&mut groups, 3);
    let gone = groups.create(String::from("gone"), None, key(3)).unwrap();
    groups.add_member(gone, member(2, 2)).unwrap();
    groups.delete(gone).unwrap();

    // Without a key nothing changes.
    assert_eq!(
        groups.forget_node(NodeId::new(2), || None),
        Err(Error::NoRandomness)
    );
    assert_eq!(states(&groups, hall).len(), 2);

    let concerned = groups.forget_node(NodeId::new(2), || Some(key(9))).unwrap();
    assert_eq!(concerned, [hall]);
    assert_eq!(states(&groups, hall), [(member(3, 1), "pending")]);
    assert_eq!(groups.key(hall).unwrap().epoch_key, key(9));
    assert_eq!(
        groups.key(attic).unwrap().epoch_key,
        key(2),
        "other groups keep their keys"
    );
    assert!(
        groups.task(NodeId::new(2)).is_none(),
        "its clean-ups went with it"
    );
    assert_eq!(
        groups.forget_node(NodeId::new(77), || Some(key(5))),
        Ok(Vec::new())
    );
}

#[test]
fn everything_is_there_again_after_a_restart() {
    let (storage, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    groups.add_member(id, member(3, 1)).unwrap();
    groups.add_member(id, member(4, 1)).unwrap();
    done(&mut groups, 2);
    let task = groups.task(NodeId::new(4)).unwrap();
    let refusal = Refusal {
        kind: RefusalKind::NoRoom,
        detail: String::from("no room"),
    };
    groups
        .record(
            NodeId::new(4),
            &task,
            NodeOutcome {
                leaves: Vec::new(),
                joins: vec![vec![Err(Failure::Refused(refusal.clone()))]],
            },
        )
        .unwrap();
    let other = groups.create(String::from("old"), None, key(2)).unwrap();
    groups.add_member(other, member(5, 2)).unwrap();
    groups.delete(other).unwrap();
    drop(groups);

    let groups = Groups::load(storage as Arc<dyn Storage>).expect("the record is read");
    assert_eq!(
        states(&groups, id),
        [
            (member(2, 1), "done"),
            (member(3, 1), "pending"),
            (member(4, 1), "refused")
        ]
    );
    assert_eq!(
        groups.group(id).unwrap().member(member(4, 1)),
        Some(MemberState::Refused(refusal))
    );
    assert_eq!(groups.key(id).unwrap().epoch_key, key(1));
    // What was pending is still due, the clean-up included.
    assert_eq!(
        groups
            .due_nodes()
            .into_iter()
            .map(NodeId::raw)
            .collect::<Vec<_>>(),
        [3, 5]
    );
}

/// A storage that refuses to write.
struct ReadOnly(MemoryStorage);

impl Storage for ReadOnly {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, matter_rs_engine::StorageError> {
        self.0.load(key)
    }

    fn store(&self, _key: &str, _value: &[u8]) -> Result<(), matter_rs_engine::StorageError> {
        Err(matter_rs_engine::StorageError::Backend {
            message: String::from("disk full"),
        })
    }

    fn remove(&self, key: &str) -> Result<(), matter_rs_engine::StorageError> {
        self.0.remove(key)
    }
}

#[test]
fn a_change_that_cannot_be_stored_is_not_made() {
    let (storage, mut groups) = fresh();
    let id = groups.create(String::from("hall"), None, key(1)).unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    let stored = storage.load(KEY).unwrap().unwrap();
    let read_only = ReadOnly(MemoryStorage::new());
    read_only.0.store(KEY, &stored).unwrap();
    let mut groups = Groups::load(Arc::new(read_only)).unwrap();

    assert!(matches!(
        groups.create(String::from("more"), None, key(2)),
        Err(Error::Storage(_))
    ));
    assert!(matches!(
        groups.add_member(id, member(3, 1)),
        Err(Error::Storage(_))
    ));
    assert!(matches!(
        groups.remove_member(id, member(2, 1), key(3)),
        Err(Error::Storage(_))
    ));
    assert!(matches!(groups.delete(id), Err(Error::Storage(_))));
    assert_eq!(groups.groups().count(), 1);
    assert_eq!(states(&groups, id), [(member(2, 1), "pending")]);
    assert_eq!(groups.key(id).unwrap().epoch_key, key(1));
}

#[test]
fn a_record_that_cannot_be_read_is_an_error_and_left_alone() {
    let (storage, mut groups) = fresh();
    let id = groups
        .create(String::from("hall"), None, key(0xA7))
        .unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    let good = storage.load(KEY).unwrap().unwrap();
    assert!(record::read(&good).is_ok());

    // Cut short at every length, and with a byte behind its end.
    for length in 0..good.len() {
        assert_eq!(
            record::read(&good[..length]).err(),
            Some(RecordError::Damaged),
            "cut to {length} bytes"
        );
    }
    let mut longer = good.clone();
    longer.push(0);
    assert_eq!(record::read(&longer).err(), Some(RecordError::Damaged));
    let mut newer = good.clone();
    newer[0] = 2;
    assert_eq!(record::read(&newer).err(), Some(RecordError::Newer(2)));

    storage.store(KEY, &newer).unwrap();
    let loaded = Groups::load(Arc::clone(&storage) as Arc<dyn Storage>);
    assert!(matches!(loaded, Err(Error::CorruptRecord { key: KEY })));
    assert_eq!(
        storage.load(KEY).unwrap().unwrap(),
        newer,
        "the record is left as it is"
    );
}

#[test]
fn the_key_is_in_no_debug_output_and_no_error() {
    let (_, mut groups) = fresh();
    let secret = [0xA7_u8; 16];
    let id = groups
        .create(String::from("hall"), None, Secret::new(secret))
        .unwrap();
    groups.add_member(id, member(2, 1)).unwrap();
    let task = groups.task(NodeId::new(2)).unwrap();
    let refused = groups.remove_member(id, member(9, 9), key(1));
    let shown = format!(
        "{groups:?} {:?} {task:?} {:?} {refused:?}",
        groups.group(id).unwrap(),
        groups.key(id).unwrap(),
    );
    for needle in ["a7a7", "A7A7", "167, 167", "[167"] {
        assert!(!shown.contains(needle), "{needle} in {shown}");
    }
}

#[test]
fn actions_are_the_commands_of_the_clusters() {
    let on_off = ClusterId::new(0x0006);
    for (action, command) in [
        (GroupAction::Off, 0x00),
        (GroupAction::On, 0x01),
        (GroupAction::Toggle, 0x02),
    ] {
        let (sent, fields) = action.command();
        assert_eq!(
            (sent.cluster, sent.command),
            (on_off, CommandId::new(command))
        );
        assert_eq!(fields, Value::Null);
    }
    // With on/off, so that a lamp that is off follows.
    let (sent, fields) = GroupAction::Level(128).command();
    assert_eq!(
        (sent.cluster, sent.command),
        (ClusterId::new(0x0008), CommandId::new(0x04))
    );
    assert_eq!(
        fields,
        Value::Struct(vec![
            (0, Value::U8(128)),
            (1, Value::Null),
            (2, Value::U8(0)),
            (3, Value::U8(0))
        ])
    );
    assert_eq!(GroupAction::Level(1).name(), "level");
}
