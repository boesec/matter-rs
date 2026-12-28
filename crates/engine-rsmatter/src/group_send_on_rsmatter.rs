//! Commands for groups from this engine's controller, beyond what the controller suite of
//! the facade shows for every engine: a node without IPv6, how many keys a fabric has room
//! for, the state of a build that had fewer, and the log.
//!
//! The suite itself sends to real lights of this engine (see `GroupRelay` in
//! `controller_on_rsmatter`), and `tests/group_command.rs` sends to a light that listens on
//! the Matter port with its own membership.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{DeviceUnderControl, join_group_over_the_wire};
use matter_rs_engine::{
    ClusterId, CommandId, ControllerRunning, Error, GROUP_KEY_LEN, GroupCommand, GroupId, GroupKey,
    MemoryStorage, NodeId, Secret, Storage, Value,
};

use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};

use crate::addresses::Interfaces;
use crate::contract_on_rsmatter::{capture, line_with_a_secret};
use crate::controller_on_rsmatter::{
    COMMISSION_TIMEOUT, Fixture, GroupRelay, LIGHT, Light, accepting, alone, renderings, started,
    stop,
};
use crate::matter::new_matter;
use crate::store::{FacadeKvStore, KeyIndex};

const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON: GroupCommand = GroupCommand::new(ON_OFF, CommandId::new(0x01));
const GROUP: GroupId = GroupId::new(0x0D01);

/// How long a request may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A key of the tests: a value used nowhere else, whose bytes differ so that every
/// rendering of them is long enough to be found, and found only where the key is.
fn key(key_set: u16) -> GroupKey {
    let mut bytes = [0_u8; GROUP_KEY_LEN];
    for (index, byte) in (0_u8..).zip(bytes.iter_mut()) {
        *byte = 0xA7_u8.wrapping_add(index.wrapping_mul(0x1D));
    }
    GroupKey {
        key_set,
        epoch_key: Secret::new(bytes),
        epoch_start: 1,
    }
}

fn set_key(controller: &dyn ControllerRunning, group: GroupId, key: GroupKey) -> Result<(), Error> {
    block_on_within(controller.set_group_key(group, key), TIMEOUT)
}

fn send(controller: &dyn ControllerRunning, group: GroupId) -> Result<(), Error> {
    block_on_within(controller.invoke_group(group, ON, Value::Null), TIMEOUT)
}

/// The address of a group is made of the fabric id and the group id, as the Matter
/// specification says: what the relay of the tests listens on is worked out here, apart
/// from the engine that sends.
#[test]
fn the_address_of_a_group_follows_from_fabric_and_group() {
    assert_eq!(
        GroupRelay::address(0xA1A2_A4A8_ABAD_AFA1, 0xB1B2),
        "ff35:40:fda1:a2a4:a8ab:adaf:a100:b1b2"
            .parse::<std::net::Ipv6Addr>()
            .expect("an address")
    );
}

/// A group is reached by IPv6 multicast. A node whose interface has no IPv6 sends nothing
/// and says why; the key is taken all the same, and a group without one is still unknown
/// first.
#[test]
fn a_node_without_ipv6_has_no_network_for_a_group() {
    let real = Interfaces::default().source;
    let interfaces = Interfaces {
        source: Arc::new(move || {
            let mut interfaces = real()?;
            for interface in &mut interfaces {
                interface.ipv6.clear();
                interface.unsettled.clear();
            }
            Ok(interfaces)
        }),
        ..Interfaces::default()
    };
    let fixture = Fixture::on_interfaces(interfaces);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));

    assert_eq!(send(&*controller, GROUP), Err(Error::UnknownGroup(GROUP)));
    set_key(&*controller, GROUP, key(0x0D5E)).expect("the key is taken");
    assert_eq!(send(&*controller, GROUP), Err(Error::NetworkUnavailable));
    stop(&*node);
}

/// The controller has 32 groups with a key each: written out here and not taken from the
/// constant under test. One more is refused by name, the group it was meant for stays
/// unknown, and the groups that have their keys are sent to as before, also after a restart:
/// the refused change left nothing behind in the fabric or in its record.
#[test]
fn a_controller_has_32_group_keys_and_refuses_one_more() {
    const GROUPS: u16 = 32;
    assert_eq!(crate::CONTROLLER_GROUPS, usize::from(GROUPS));
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let group = |number: u16| GroupId::new(0x0D10 + number);

    for number in 0..GROUPS {
        set_key(&*controller, group(number), key(0x0D60 + number))
            .unwrap_or_else(|error| panic!("the key of group {number}: {error}"));
    }
    assert_eq!(
        set_key(&*controller, group(GROUPS), key(0x0D60 + GROUPS)),
        Err(Error::CapacityExceeded {
            what: "group key sets"
        })
    );
    let check = |controller: &dyn ControllerRunning| {
        for number in 0..GROUPS {
            send(controller, group(number)).expect("a group with a key is sent to");
        }
        assert_eq!(
            send(controller, group(GROUPS)),
            Err(Error::UnknownGroup(group(GROUPS)))
        );
        // A key that is there takes no more room, and may be another one.
        set_key(controller, group(GROUPS - 1), key(0x0D60 + GROUPS - 1)).expect("replaced");
    };
    check(&*controller);
    // As many groups as keys: one more finds no room either, with a key set that is there.
    assert_eq!(
        set_key(&*controller, group(GROUPS), key(0x0D60)),
        Err(Error::CapacityExceeded { what: "groups" })
    );
    check(&*controller);
    stop(&*node);

    let (node, controller) = started(&fixture, storage);
    check(&*controller);
    stop(&*node);
}

/// The state of a controller whose fabric had room for five key sets, and had five, is a
/// state of this one: the five groups are there with their keys, and 27 more find room next
/// to them.
#[test]
fn the_groups_of_a_controller_with_five_keys_are_kept() {
    const STORED: &str = include_str!("../tests/vectors/state-five-groups.txt");
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    for line in STORED.lines().filter(|line| !line.starts_with('#')) {
        let (key, hex) = line.split_once(' ').expect("a key and its value");
        let value: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hexadecimal"))
            .collect();
        storage.store(key, &value).expect("stored");
    }
    let group = |number: u16| GroupId::new(0x0D10 + number);

    // What rs-matter reads of the record: every key set, with its one epoch key, and the
    // group each is for.
    let assert_five = |more: usize| {
        let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).expect("the index"));
        let kv = matter.kv(FacadeKvStore::new(Arc::clone(&storage), index));
        matter.startup(&kv).expect("the state is read");
        matter.with_state(|state| {
            let mut fabrics = state.fabrics.iter();
            let groups = fabrics.next().expect("the controller's fabric").groups();
            assert!(fabrics.next().is_none());
            assert_eq!(groups.key_set_iter().count(), 5 + more);
            assert_eq!(groups.key_map_iter().count(), 5 + more);
            for (number, key_set) in (0_u8..5).zip(groups.key_set_iter()) {
                let id = 0x0D60 + u16::from(number);
                assert_eq!(key_set.group_key_set_id, id);
                assert_eq!(key_set.epoch_keys.len(), 1);
                assert_eq!(key_set.epoch_keys[0].epoch_start_time, 1);
                assert_eq!(
                    key_set.epoch_keys[0].epoch_key.access(),
                    &[0x40 + number; GROUP_KEY_LEN]
                );
                assert_eq!(groups.key_map_get(0x0D10 + u16::from(number)), Some(id));
            }
        });
    };
    assert_five(0);

    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    for number in 0..5 {
        send(&*controller, group(number)).expect("the groups of before are sent to");
    }
    for number in 5..32 {
        set_key(&*controller, group(number), key(0x0D60 + number)).expect("room for 32");
    }
    stop(&*node);
    assert_five(27);
}

/// No log line carries the key of a group, at any level: not when the controller is given
/// it, not when it is written to a device, and not when a command is sent with it. The
/// `Debug` output of the key and the errors do not carry it either.
#[test]
fn group_keys_are_not_logged() {
    alone(
        "group_send_on_rsmatter::group_keys_are_not_logged",
        group_keys_case,
    );
}

fn group_keys_case() {
    const NODE: NodeId = NodeId::new(0x2D);
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let light = Light::in_groups();
    block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");

    let key = key(0x0D5E);
    join_group_over_the_wire(COMMISSION_TIMEOUT, &*controller, NODE, LIGHT, GROUP, &key);
    set_key(&*controller, GROUP, key.clone()).expect("the key is taken");
    send(&*controller, GROUP).expect("sent");
    let refused = set_key(&*controller, GroupId::new(0), key.clone()).expect_err("no group");
    stop(&*node);
    // The fabric is read from the storage again, with the key in it.
    let (node, controller) = started(&fixture, storage);
    send(&*controller, GROUP).expect("sent");
    stop(&*node);
    drop(light);

    let secrets = renderings(key.epoch_key.expose());
    let lines = capture.lines();
    assert!(lines.len() > 100, "the log was captured");
    assert_eq!(line_with_a_secret(&lines, &secrets), None);
    let shown = [
        format!("{key:?}"),
        format!("{refused:?}"),
        refused.to_string(),
    ]
    .map(Arc::<str>::from);
    assert_eq!(line_with_a_secret(&shown, &secrets), None);
}
