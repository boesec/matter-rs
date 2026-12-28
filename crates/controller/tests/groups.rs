//! What a group puts on a member device and takes off it again, against simulated devices
//! of the fake engine: the four things in their order, the entries of others that stay, a
//! device that says no, and one that does not answer.

use std::sync::Arc;

use matter_rs_controller::groups::device::{Failure, NodeOutcome, RefusalKind, apply};
use matter_rs_controller::groups::{Groups, Member};
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeCommand, FakeControllerEngine, FakeDevice, FakeDeviceConfig,
    FakeEndpoint, block_on,
};
use matter_rs_engine::{
    AttestationPolicy, AttestationTrust, AttributeId, ClusterId, CommandId, ConcreteAttributePath,
    ControllerEngine, ControllerIdentity, ControllerRunning, EndpointId, GroupId, InvokeResult,
    MemoryStorage, NodeId, PairingTarget, PeerStatus, Secret, Status, Storage, Value, VendorId,
};

const ROOT: EndpointId = EndpointId::new(0);
const GROUPS: ClusterId = ClusterId::new(0x0004);
const ACCESS_CONTROL: ClusterId = ClusterId::new(0x001F);
const CREDENTIALS: ClusterId = ClusterId::new(0x003E);
const KEY_MANAGEMENT: ClusterId = ClusterId::new(0x003F);
const ACL: ConcreteAttributePath =
    ConcreteAttributePath::new(ROOT, ACCESS_CONTROL, AttributeId::new(0));
const KEY_MAP: ConcreteAttributePath =
    ConcreteAttributePath::new(ROOT, KEY_MANAGEMENT, AttributeId::new(0));
const KEY_SET_WRITE: u32 = 0x00;
const KEY_SET_REMOVE: u32 = 0x03;
const ADD_GROUP: u32 = 0x00;
const REMOVE_GROUP: u32 = 0x03;
/// The fabric index the controller has on the devices of these tests.
const OURS: u8 = 1;
const NODE: NodeId = NodeId::new(2);
const KEY: [u8; 16] = [0xC4; 16];

fn entry(fields: Vec<(u64, Value)>) -> Value {
    Value::Struct(fields)
}

/// The administrator entry of the controller, as a device reports it.
fn admin(fabric: u8) -> Value {
    entry(vec![
        (1, Value::U8(5)),
        (2, Value::U8(2)),
        (3, Value::List(vec![Value::U64(0x0001_B669)])),
        (4, Value::Null),
        (254, Value::U8(fabric)),
    ])
}

/// An access control entry for a group that is not the controller's doing.
fn foreign_group_entry(fabric: u8) -> Value {
    entry(vec![
        (1, Value::U8(3)),
        (2, Value::U8(3)),
        (3, Value::List(vec![Value::U64(0x7777)])),
        (4, Value::Null),
        (254, Value::U8(fabric)),
    ])
}

fn answering(id: u32, answer: InvokeResult) -> FakeCommand {
    FakeCommand {
        id: CommandId::new(id),
        timed: false,
        effects: Vec::new(),
        answer,
    }
}

fn success(id: u32) -> FakeCommand {
    answering(id, InvokeResult::Status(PeerStatus::SUCCESS))
}

/// The answer of `AddGroup` and `RemoveGroup` with this status.
fn group_response(command: u32, status: u8) -> FakeCommand {
    answering(
        command,
        InvokeResult::Response {
            command: CommandId::new(command),
            fields: Value::Struct(vec![(0, Value::U8(status)), (1, Value::U16(1))]),
        },
    )
}

fn groups_cluster(add_status: u8) -> FakeCluster {
    FakeCluster {
        id: GROUPS,
        attributes: Vec::new(),
        commands: vec![
            group_response(ADD_GROUP, add_status),
            group_response(REMOVE_GROUP, 0),
        ],
        events: Vec::new(),
    }
}

/// What a device of these tests is made of.
struct Make {
    /// What `KeySetWrite` answers.
    key_set_write: PeerStatus,
    /// The status in the answer of `AddGroup` on endpoint 1.
    add_group: u8,
    /// The access control list the device starts with.
    acl: Vec<Value>,
}

impl Default for Make {
    fn default() -> Self {
        Self {
            key_set_write: PeerStatus::SUCCESS,
            add_group: 0,
            // Ours, another administrator's on its own fabric, and an entry for a group
            // somebody else wrote on ours.
            acl: vec![admin(OURS), admin(2), foreign_group_entry(OURS)],
        }
    }
}

impl Make {
    /// Endpoints 1 and 2 serve groups, endpoint 3 does not.
    fn config(self, discriminator: u16) -> FakeDeviceConfig {
        let mut config = FakeDeviceConfig::new(discriminator);
        config.endpoints = vec![
            FakeEndpoint {
                id: ROOT,
                clusters: vec![
                    FakeCluster {
                        id: CREDENTIALS,
                        attributes: vec![FakeAttribute::read_only(
                            AttributeId::new(5),
                            Value::U8(OURS),
                        )],
                        commands: Vec::new(),
                        events: Vec::new(),
                    },
                    FakeCluster {
                        id: ACCESS_CONTROL,
                        attributes: vec![FakeAttribute::writable(
                            AttributeId::new(0),
                            Value::List(self.acl),
                        )],
                        commands: Vec::new(),
                        events: Vec::new(),
                    },
                    FakeCluster {
                        id: KEY_MANAGEMENT,
                        attributes: vec![FakeAttribute::writable(
                            AttributeId::new(0),
                            Value::List(vec![entry(vec![
                                (1, Value::U16(0x7777)),
                                (2, Value::U16(9)),
                                (254, Value::U8(OURS)),
                            ])]),
                        )],
                        commands: vec![
                            answering(KEY_SET_WRITE, InvokeResult::Status(self.key_set_write)),
                            success(KEY_SET_REMOVE),
                        ],
                        events: Vec::new(),
                    },
                ],
            },
            FakeEndpoint {
                id: EndpointId::new(1),
                clusters: vec![groups_cluster(self.add_group)],
            },
            FakeEndpoint {
                id: EndpointId::new(2),
                clusters: vec![groups_cluster(0)],
            },
            FakeEndpoint {
                id: EndpointId::new(3),
                clusters: Vec::new(),
            },
        ];
        config
    }
}

struct Bench {
    controller: Box<dyn ControllerRunning>,
    device: FakeDevice,
    groups: Groups,
    group: GroupId,
}

impl Bench {
    fn new(make: Make) -> Self {
        let fake = FakeControllerEngine::new();
        fake.start_node(Arc::new(MemoryStorage::new()))
            .expect("the node starts");
        let controller = block_on(fake.start_controller(
            ControllerIdentity {
                fabric_id: 1,
                node_id: NodeId::new(0x0001_B669),
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("test"),
            },
            AttestationTrust::default(),
        ))
        .expect("the controller starts");
        let device = fake.add_device(make.config(0x0B1));
        block_on(controller.commission(
            PairingTarget::Code(device.manual_code()),
            NODE,
            AttestationPolicy::strict(),
        ))
        .expect("the device is commissioned");
        let mut groups =
            Groups::load(Arc::new(MemoryStorage::new()) as Arc<dyn Storage>).expect("empty");
        let group = groups
            .create(String::from("hall"), None, Secret::new(KEY))
            .expect("a group");
        Self {
            controller,
            device,
            groups,
            group,
        }
    }

    fn add(&mut self, endpoint: u16) {
        self.groups
            .add_member(
                self.group,
                Member {
                    node: NODE,
                    endpoint: EndpointId::new(endpoint),
                },
            )
            .expect("the member is added");
    }

    fn remove(&mut self, endpoint: u16) {
        self.groups
            .remove_member(
                self.group,
                Member {
                    node: NODE,
                    endpoint: EndpointId::new(endpoint),
                },
                Secret::new([0xD5; 16]),
            )
            .expect("the member is removed");
    }

    /// Carries out what is due on the device and takes the outcome in.
    fn run(&mut self) -> NodeOutcome {
        let task = self.groups.task(NODE).expect("something is due");
        let outcome = block_on(apply(&*self.controller, NODE, &task));
        self.groups
            .record(NODE, &task, outcome.clone())
            .expect("stored");
        outcome
    }

    fn states(&self) -> Vec<(u16, &'static str)> {
        self.groups
            .group(self.group)
            .expect("the group")
            .members()
            .map(|(member, state)| (member.endpoint.raw(), state.name()))
            .collect()
    }

    fn list(&self, path: ConcreteAttributePath) -> Vec<Value> {
        match self.device.read(path) {
            Some(Value::List(entries)) => entries,
            other => panic!("{path:?} is {other:?}"),
        }
    }

    /// The commands the device got since the last call: endpoint, cluster, command.
    fn commands(&self) -> Vec<(u16, u32, u32)> {
        self.device
            .invocations()
            .iter()
            .map(|invocation| {
                (
                    invocation.path.endpoint.raw(),
                    invocation.path.cluster.raw(),
                    invocation.path.command.raw(),
                )
            })
            .collect()
    }
}

/// The access control entry the controller writes for the group, for these endpoints.
fn group_entry(group: GroupId, endpoints: &[u16]) -> Value {
    entry(vec![
        (1, Value::U8(3)),
        (2, Value::U8(3)),
        (3, Value::List(vec![Value::U64(u64::from(group.raw()))])),
        (
            4,
            Value::List(
                endpoints
                    .iter()
                    .map(|endpoint| {
                        entry(vec![
                            (0, Value::Null),
                            (1, Value::U16(*endpoint)),
                            (2, Value::Null),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn without_fabric(value: &Value) -> Value {
    match value {
        Value::Struct(fields) => Value::Struct(
            fields
                .iter()
                .filter(|(tag, _)| *tag != 254)
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

#[test]
fn a_member_gets_key_map_membership_and_a_narrow_access_entry() {
    let mut bench = Bench::new(Make::default());
    bench.add(1);
    bench.add(2);
    let outcome = bench.run();
    assert_eq!(outcome.joins, [vec![Ok(()), Ok(())]]);
    assert_eq!(bench.states(), [(1, "done"), (2, "done")]);

    // The key first, the memberships after it.
    assert_eq!(
        bench.commands(),
        [
            (0, KEY_MANAGEMENT.raw(), KEY_SET_WRITE),
            (1, GROUPS.raw(), ADD_GROUP),
            (2, GROUPS.raw(), ADD_GROUP)
        ]
    );
    let key_set = bench.device.invocations()[0].fields.clone();
    assert_eq!(
        key_set,
        Value::Struct(vec![(
            0,
            Value::Struct(vec![
                (0, Value::U16(bench.group.raw())),
                (1, Value::U8(0)),
                (2, Value::Octets(KEY.to_vec())),
                (3, Value::U64(1)),
                (4, Value::Null),
                (5, Value::Null),
                (6, Value::Null),
                (7, Value::Null),
            ])
        )])
    );
    // The map keeps the entry that was there and maps the group to its own key set.
    assert_eq!(
        bench.list(KEY_MAP),
        [
            entry(vec![(1, Value::U16(0x7777)), (2, Value::U16(9))]),
            entry(vec![
                (1, Value::U16(bench.group.raw())),
                (2, Value::U16(bench.group.raw()))
            ]),
        ]
    );
    // The list keeps the administrator and the group entry of somebody else, gets one
    // entry for the group with exactly the member endpoints, and nothing of another fabric
    // is written as ours.
    assert_eq!(
        bench.list(ACL),
        [
            without_fabric(&admin(OURS)),
            without_fabric(&foreign_group_entry(OURS)),
            group_entry(bench.group, &[1, 2]),
        ]
    );
}

#[test]
fn repeating_changes_nothing() {
    let mut bench = Bench::new(Make::default());
    bench.add(1);
    bench.run();
    let (acl, map) = (bench.list(ACL), bench.list(KEY_MAP));
    // Asked for again by the same task, as after an answer that was lost.
    let task = {
        let mut again = Groups::load(Arc::new(MemoryStorage::new()) as Arc<dyn Storage>).unwrap();
        let id = again
            .create(String::from("hall"), None, Secret::new(KEY))
            .unwrap();
        again
            .add_member(
                id,
                Member {
                    node: NODE,
                    endpoint: EndpointId::new(1),
                },
            )
            .unwrap();
        again.task(NODE).unwrap()
    };
    let outcome = block_on(apply(&*bench.controller, NODE, &task));
    assert_eq!(outcome.joins, [vec![Ok(())]]);
    assert_eq!(bench.list(ACL), acl);
    assert_eq!(bench.list(KEY_MAP), map);
}

#[test]
fn an_endpoint_without_groups_is_refused_and_the_other_is_a_member() {
    let mut bench = Bench::new(Make::default());
    bench.add(2);
    bench.add(3);
    let outcome = bench.run();
    assert_eq!(outcome.joins[0][0], Ok(()));
    let Err(Failure::Refused(refusal)) = &outcome.joins[0][1] else {
        panic!("endpoint 3 was not refused: {outcome:?}");
    };
    assert_eq!(refusal.kind, RefusalKind::NoGroups);
    assert_eq!(bench.states(), [(2, "done"), (3, "refused")]);
    assert!(bench.list(ACL).contains(&group_entry(bench.group, &[2])));
    assert!(
        bench.groups.task(NODE).is_none(),
        "a refusal is not repeated"
    );
}

#[test]
fn a_device_without_groups_at_all_keeps_nothing() {
    let mut bench = Bench::new(Make::default());
    bench.add(3);
    let outcome = bench.run();
    assert!(matches!(
        &outcome.joins[0][0],
        Err(Failure::Refused(refusal)) if refusal.kind == RefusalKind::NoGroups
    ));
    assert_eq!(bench.states(), [(3, "refused")]);
    // The key and the map entry the attempt had put there are taken off again.
    assert_eq!(
        bench.commands().last(),
        Some(&(0, KEY_MANAGEMENT.raw(), KEY_SET_REMOVE))
    );
    assert_eq!(
        bench.list(KEY_MAP),
        [entry(vec![(1, Value::U16(0x7777)), (2, Value::U16(9))])]
    );
    assert!(!bench.list(ACL).contains(&group_entry(bench.group, &[3])));
}

#[test]
fn a_device_without_room_is_refused_with_the_reason_and_keeps_nothing() {
    for make in [
        Make {
            key_set_write: PeerStatus::new(Status::ResourceExhausted.code()),
            ..Make::default()
        },
        Make {
            add_group: Status::ResourceExhausted.code(),
            ..Make::default()
        },
    ] {
        let mut bench = Bench::new(make);
        let before = (bench.list(ACL), bench.list(KEY_MAP));
        bench.add(1);
        let outcome = bench.run();
        let Err(Failure::Refused(refusal)) = &outcome.joins[0][0] else {
            panic!("the member was not refused: {outcome:?}");
        };
        assert_eq!(refusal.kind, RefusalKind::NoRoom);
        assert!(refusal.detail.contains("no room"), "{}", refusal.detail);
        assert_eq!(bench.states(), [(1, "refused")]);
        // Nothing of the group is on the device, and what was there is as it was, apart
        // from the fabric index a device fills in itself.
        let stripped = |entries: &[Value]| entries.iter().map(without_fabric).collect::<Vec<_>>();
        let ours: Vec<Value> = before
            .0
            .iter()
            .filter(|entry| *entry != &admin(2))
            .cloned()
            .collect();
        let acl = bench.list(ACL);
        assert!(acl == before.0 || acl == stripped(&ours), "{acl:?}");
        let map = bench.list(KEY_MAP);
        assert!(map == before.1 || map == stripped(&before.1), "{map:?}");
        assert!(bench.groups.task(NODE).is_none());
    }
}

#[test]
fn a_device_that_does_not_answer_is_pending_and_gets_it_later() {
    let mut bench = Bench::new(Make::default());
    bench.add(1);
    bench.device.go_offline();
    let outcome = bench.run();
    assert!(matches!(&outcome.joins[0][0], Err(Failure::Retry(_))));
    assert_eq!(bench.states(), [(1, "pending")]);
    assert!(bench.commands().is_empty());

    bench.device.go_online();
    let outcome = bench.run();
    assert_eq!(outcome.joins, [vec![Ok(())]]);
    assert_eq!(bench.states(), [(1, "done")]);
}

#[test]
fn a_member_that_leaves_loses_the_right_first_and_the_key_last() {
    let mut bench = Bench::new(Make::default());
    bench.add(1);
    bench.add(2);
    bench.run();
    let given = bench.commands().len();

    // One endpoint leaves: the entry is narrowed to the other, which gets the new key.
    bench.remove(2);
    let outcome = bench.run();
    assert_eq!(outcome.leaves, [Ok(())]);
    assert_eq!(outcome.joins, [vec![Ok(())]]);
    assert!(bench.list(ACL).contains(&group_entry(bench.group, &[1])));
    assert_eq!(
        bench.commands()[given..],
        [
            (2, GROUPS.raw(), REMOVE_GROUP),
            (0, KEY_MANAGEMENT.raw(), KEY_SET_WRITE),
            (1, GROUPS.raw(), ADD_GROUP)
        ]
    );
    let given = bench.commands().len();

    // The last one leaves: everything of the group goes, and nothing else.
    bench.remove(1);
    let outcome = bench.run();
    assert_eq!(outcome.leaves, [Ok(())]);
    assert_eq!(
        bench.commands()[given..],
        [
            (1, GROUPS.raw(), REMOVE_GROUP),
            (0, KEY_MANAGEMENT.raw(), KEY_SET_REMOVE)
        ]
    );
    assert_eq!(
        bench.list(ACL),
        [
            without_fabric(&admin(OURS)),
            without_fabric(&foreign_group_entry(OURS))
        ]
    );
    assert_eq!(
        bench.list(KEY_MAP),
        [entry(vec![(1, Value::U16(0x7777)), (2, Value::U16(9))])]
    );
    assert!(bench.groups.task(NODE).is_none());
}

#[test]
fn a_list_without_an_administrator_entry_is_never_written() {
    let mut bench = Bench::new(Make {
        // What a read that went wrong would look like.
        acl: vec![foreign_group_entry(OURS)],
        ..Make::default()
    });
    bench.add(1);
    let outcome = bench.run();
    assert!(matches!(&outcome.joins[0][0], Err(Failure::Retry(_))));
    assert_eq!(bench.list(ACL), [foreign_group_entry(OURS)]);
    assert_eq!(bench.states(), [(1, "pending")]);
}
