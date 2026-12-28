//! Commands for groups from this engine's controller, beyond what the controller suite of
//! the facade shows for every engine: a node without IPv6, a fabric without room for one
//! more key, and the log.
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

use crate::addresses::Interfaces;
use crate::contract_on_rsmatter::{capture, line_with_a_secret};
use crate::controller_on_rsmatter::{
    COMMISSION_TIMEOUT, Fixture, GroupRelay, LIGHT, Light, accepting, alone, renderings, started,
    stop,
};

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

/// A fabric has room for a few key sets. One more is refused by name, the group it was
/// meant for stays unknown, and the groups that have their keys are sent to as before, also
/// after a restart: the refused change left nothing behind in the fabric or in its record.
#[test]
fn a_key_the_fabric_has_no_room_for_is_refused_and_changes_nothing() {
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let group = |number: u16| GroupId::new(0x0D10 + number);

    let mut taken = 0_u16;
    let refused = loop {
        match set_key(&*controller, group(taken), key(0x0D60 + taken)) {
            Ok(()) => taken += 1,
            Err(error) => break error,
        }
        assert!(taken < 64, "the fabric takes key sets without end");
    };
    assert!(taken > 0, "the fabric takes no key set at all: {refused:?}");
    assert_eq!(
        refused,
        Error::CapacityExceeded {
            what: "group key sets"
        }
    );
    let check = |controller: &dyn ControllerRunning| {
        for number in 0..taken {
            send(controller, group(number)).expect("a group with a key is sent to");
        }
        assert_eq!(
            send(controller, group(taken)),
            Err(Error::UnknownGroup(group(taken)))
        );
    };
    check(&*controller);
    // A group more in a key set that is there needs no room for a key set.
    set_key(&*controller, group(taken), key(0x0D60)).expect("the key set is there");
    send(&*controller, group(taken)).expect("sent");
    stop(&*node);

    let (node, controller) = started(&fixture, storage);
    for number in 0..=taken {
        send(&*controller, group(number)).expect("the keys outlasted the restart");
    }
    stop(&*node);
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
