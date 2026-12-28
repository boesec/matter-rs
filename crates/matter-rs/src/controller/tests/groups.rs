//! The groups of the controller through the one interface the control socket and the
//! management API call, on simulated devices: from the request to the member device and
//! back through the members' subscriptions.

use std::time::Duration;

use matter_rs_controller::groups::record::KEY as GROUPS_KEY;
use matter_rs_controller::groups::{MAX_GROUPS, MAX_MEMBERS};
use matter_rs_engine::testing::{FakeAttribute, FakeCluster, FakeCommand, FakeDevice, light};
use matter_rs_engine::{
    AttributeId, ClusterId, CommandId, GroupId, GroupKey, InvokeResult, PeerStatus, Secret,
    Storage as _, Value as Matter,
};
use serde_json::{Value, json};

use super::{Lines, World, code_of, node_count, node_of, on_off, runs_alone, subscribed, until};
use crate::control::protocol::{ErrorCode, GroupCommandArg, GroupRef, Request};
use crate::controller::ControllerService;

const GROUPS: ClusterId = ClusterId::new(0x0004);
const ACCESS_CONTROL: ClusterId = ClusterId::new(0x001F);
const CREDENTIALS: ClusterId = ClusterId::new(0x003E);
const KEY_MANAGEMENT: ClusterId = ClusterId::new(0x003F);
const KEY_SET_WRITE: CommandId = CommandId::new(0x00);
const KEY_SET_REMOVE: CommandId = CommandId::new(0x03);
const ADD_GROUP: CommandId = CommandId::new(0x00);
const REMOVE_GROUP: CommandId = CommandId::new(0x03);
const WAIT: Duration = Duration::from_secs(15);

fn answering(id: CommandId, answer: InvokeResult) -> FakeCommand {
    FakeCommand {
        id,
        timed: false,
        effects: Vec::new(),
        answer,
    }
}

fn group_response(command: CommandId, status: u8) -> FakeCommand {
    answering(
        command,
        InvokeResult::Response {
            command,
            fields: Matter::Struct(vec![(0, Matter::U8(status)), (1, Matter::U16(1))]),
        },
    )
}

/// A light that serves groups on its endpoint; `add_group` is the status its `AddGroup`
/// answers with.
fn group_light(world: &World, discriminator: u16, add_group: u8) -> FakeDevice {
    let mut config = matter_rs_engine::testing::FakeDeviceConfig::light(discriminator);
    config.endpoints[0].clusters.extend([
        FakeCluster {
            id: CREDENTIALS,
            attributes: vec![FakeAttribute::read_only(AttributeId::new(5), Matter::U8(1))],
            commands: Vec::new(),
            events: Vec::new(),
        },
        FakeCluster {
            id: ACCESS_CONTROL,
            attributes: vec![FakeAttribute::writable(
                AttributeId::new(0),
                // The controller's own administrator entry.
                Matter::List(vec![Matter::Struct(vec![
                    (1, Matter::U8(5)),
                    (2, Matter::U8(2)),
                    (3, Matter::List(vec![Matter::U64(1)])),
                    (4, Matter::Null),
                    (254, Matter::U8(1)),
                ])]),
            )],
            commands: Vec::new(),
            events: Vec::new(),
        },
        FakeCluster {
            id: KEY_MANAGEMENT,
            attributes: vec![FakeAttribute::writable(
                AttributeId::new(0),
                Matter::List(Vec::new()),
            )],
            commands: vec![
                answering(KEY_SET_WRITE, InvokeResult::Status(PeerStatus::SUCCESS)),
                answering(KEY_SET_REMOVE, InvokeResult::Status(PeerStatus::SUCCESS)),
            ],
            events: Vec::new(),
        },
    ]);
    config.endpoints[1].clusters.push(FakeCluster {
        id: GROUPS,
        attributes: vec![FakeAttribute::read_only(AttributeId::new(0), Matter::U8(0))],
        commands: vec![
            group_response(ADD_GROUP, add_group),
            group_response(REMOVE_GROUP, 0),
        ],
        events: Vec::new(),
    });
    world.fake.add_device(config)
}

/// The keys the device was given for the key set `group`, in the order it was given them.
fn keys_given(device: &FakeDevice, group: u16) -> Vec<(Vec<u8>, u64)> {
    device
        .invocations()
        .iter()
        .filter(|invocation| {
            invocation.path.cluster == KEY_MANAGEMENT && invocation.path.command == KEY_SET_WRITE
        })
        .filter_map(|invocation| {
            let Matter::Struct(fields) = &invocation.fields else {
                return None;
            };
            let Some((_, Matter::Struct(key_set))) = fields.first() else {
                return None;
            };
            let field = |tag: u64| key_set.iter().find(|(t, _)| *t == tag).map(|(_, v)| v);
            match (field(0), field(2), field(3)) {
                (Some(Matter::U16(id)), Some(Matter::Octets(key)), Some(Matter::U64(start)))
                    if *id == group =>
                {
                    Some((key.clone(), *start))
                }
                _ => None,
            }
        })
        .collect()
}

/// Does what a device does with the last key it was given for `group`: its endpoint hears
/// the group from then on. The fake engine keeps the memberships of its devices apart from
/// the commands they take.
fn obey(device: &FakeDevice, group: u16) -> Vec<u8> {
    let (key, start) = keys_given(device, group)
        .pop()
        .expect("the device has a key");
    device.join_group(
        light::ENDPOINT,
        GroupId::new(group),
        GroupKey {
            key_set: group,
            epoch_key: Secret::new(key.clone().try_into().expect("16 bytes")),
            epoch_start: start,
        },
    );
    key
}

fn invoked(device: &FakeDevice, cluster: ClusterId, command: CommandId) -> usize {
    device
        .invocations()
        .iter()
        .filter(|invocation| {
            invocation.path.cluster == cluster && invocation.path.command == command
        })
        .count()
}

async fn create(service: &ControllerService, name: &str) -> u16 {
    let group = service
        .call(Request::GroupCreate {
            name: String::from(name),
            topic: None,
            set: None,
        })
        .await
        .expect("the group is created");
    u16::try_from(group["group"].as_u64().expect("an id")).expect("a group id")
}

fn add(group: u16, node: u64) -> Request {
    Request::GroupAdd {
        group: GroupRef::Id(group),
        node,
        endpoint: None,
        wait: WAIT,
    }
}

fn send(group: u16, command: GroupCommandArg) -> Request {
    Request::GroupSend {
        group: GroupRef::Id(group),
        command,
    }
}

fn show(group: u16) -> Request {
    Request::Group(GroupRef::Id(group))
}

/// The member of `node` in a group as answers carry it.
fn member(group: &Value, node: u64) -> &Value {
    group["members"]
        .as_array()
        .and_then(|members| members.iter().find(|member| member["node"] == node))
        .unwrap_or(&Value::Null)
}

fn is(state: &'static str, node: u64) -> impl Fn(&Value) -> bool {
    move |group| member(group, node)["state"] == state
}

fn is_on(detail: &Value) -> bool {
    on_off(detail) == &json!(true)
}

#[tokio::test(start_paused = true)]
async fn a_group_of_two_devices_switches_with_one_command_and_they_report_it() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (first, second) = (group_light(&world, 1, 0), group_light(&world, 2, 0));
    let (a, b) = (
        node_of(&service, &first).await,
        node_of(&service, &second).await,
    );

    let group = create(&service, "Living room").await;
    let listed = service.call(Request::Groups).await.expect("the list");
    assert_eq!(listed["groups"][0]["topic"], "living_room", "{listed}");
    assert_eq!(listed["groups"][0]["set"], true);

    for node in [a, b] {
        let answer = service.call(add(group, node)).await.expect("added");
        assert_eq!(member(&answer, node)["state"], "done", "{answer}");
        assert_eq!(member(&answer, node)["endpoint"], 1);
    }
    // Each device was given the key, the membership and the right of the group, and
    // repeating the request asks no device again.
    for device in [&first, &second] {
        assert_eq!(keys_given(device, group).len(), 1);
        assert_eq!(invoked(device, GROUPS, ADD_GROUP), 1);
    }
    let again = service.call(add(group, a)).await.expect("harmless");
    assert_eq!(again["done"], 2, "{again}");
    assert_eq!(invoked(&first, GROUPS, ADD_GROUP), 1);

    let (key, _) = (obey(&first, group), obey(&second, group));
    let sent = service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("sent");
    assert_eq!(sent["result"], "sent", "{sent}");
    assert_eq!(sent["not_ready"], json!([]));
    // What the command did is what the members report.
    for node in [a, b] {
        until(&service, || Request::Node(node), is_on).await;
    }
    service
        .call(send(group, GroupCommandArg::Toggle))
        .await
        .expect("sent");
    for node in [a, b] {
        until(&service, || Request::Node(node), |detail| !is_on(detail)).await;
    }

    // No answer shows the key, in any spelling.
    let state = service.call(Request::State).await.expect("the state");
    assert_eq!(state["groups"]["groups"], 1, "{state}");
    let shown = format!(
        "{listed}{again}{sent}{state}{}",
        service.call(show(group)).await.expect("the group")
    );
    let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    let list = format!("{key:?}").replace(' ', "");
    assert!(!shown.to_lowercase().contains(&hex), "{shown}");
    assert!(!shown.replace(' ', "").contains(&list), "{shown}");
    assert!(!shown.contains("key"), "{shown}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_device_that_is_off_is_given_the_group_when_it_is_back_also_after_a_restart() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (first, second) = (group_light(&world, 1, 0), group_light(&world, 2, 0));
    let (a, b) = (
        node_of(&service, &first).await,
        node_of(&service, &second).await,
    );
    let group = create(&service, "hall").await;
    service.call(add(group, a)).await.expect("added");

    second.go_offline();
    let answer = service.call(add(group, b)).await.expect("noted");
    assert_eq!(member(&answer, a)["state"], "done", "{answer}");
    assert_eq!(member(&answer, b)["state"], "pending", "{answer}");
    assert!(member(&answer, b)["reason"].is_string(), "{answer}");
    assert_eq!(answer["pending"], 1);
    // A command leaves all the same, and its answer names who is not ready to hear it.
    obey(&first, group);
    let sent = service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("sent");
    assert_eq!(sent["result"], "sent");
    assert_eq!(sent["not_ready"][0]["node"], b, "{sent}");
    until(&service, || Request::Node(a), is_on).await;

    host.stop().await;
    let host = world.start().await;
    let service = host.service();
    let after = service.call(show(group)).await.expect("the group is kept");
    assert_eq!(member(&after, a)["state"], "done", "{after}");
    assert_eq!(member(&after, b)["state"], "pending", "{after}");
    assert_eq!(invoked(&second, GROUPS, ADD_GROUP), 0);

    second.go_online();
    until(&service, || show(group), is("done", b)).await;
    assert_eq!(invoked(&second, GROUPS, ADD_GROUP), 1);
    assert_eq!(keys_given(&second, group), keys_given(&first, group));
    // The one that was off hears the group now.
    obey(&second, group);
    service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("sent");
    until(&service, || Request::Node(b), is_on).await;
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_device_without_groups_or_without_room_is_refused_and_the_others_stay() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let good = group_light(&world, 1, 0);
    let plain = world.light(2);
    // RESOURCE_EXHAUSTED from `AddGroup`.
    let full = group_light(&world, 3, 0x89);
    let (a, b, c) = (
        node_of(&service, &good).await,
        node_of(&service, &plain).await,
        node_of(&service, &full).await,
    );
    let group = create(&service, "hall").await;
    service.call(add(group, a)).await.expect("added");

    // No Groups cluster: refused with the reason before anything is changed.
    let refused = service
        .call(add(group, b))
        .await
        .expect_err("a device without groups");
    assert_eq!(refused.code, ErrorCode::NoGroupsCluster);
    assert!(
        refused.message.contains("Groups cluster"),
        "{}",
        refused.message
    );
    let named = service
        .call(Request::GroupAdd {
            group: GroupRef::Id(group),
            node: b,
            endpoint: Some(1),
            wait: WAIT,
        })
        .await;
    assert_eq!(code_of(named), ErrorCode::NoGroupsCluster);
    assert!(plain.invocations().is_empty());

    // No room: the member says so, and nothing of the group is left on the device.
    let answer = service.call(add(group, c)).await.expect("noted");
    let no_room = member(&answer, c);
    assert_eq!(no_room["state"], "refused", "{answer}");
    assert_eq!(no_room["kind"], "no-room", "{answer}");
    assert!(no_room["reason"].is_string());
    assert_eq!(invoked(&full, KEY_MANAGEMENT, KEY_SET_REMOVE), 1);
    // Nothing changed for the member that was there.
    assert_eq!(member(&answer, a)["state"], "done", "{answer}");
    assert_eq!(keys_given(&good, group).len(), 1);
    assert_eq!(answer["members"].as_array().map(Vec::len), Some(2));
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn after_a_member_left_the_others_get_a_new_key_and_one_that_is_off_says_so() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let devices = [
        group_light(&world, 1, 0),
        group_light(&world, 2, 0),
        group_light(&world, 3, 0),
    ];
    let mut nodes = Vec::new();
    for device in &devices {
        nodes.push(node_of(&service, device).await);
    }
    let group = create(&service, "hall").await;
    for node in &nodes {
        service.call(add(group, *node)).await.expect("added");
    }
    let old = obey(&devices[1], group);
    obey(&devices[2], group);

    devices[2].go_offline();
    let answer = service
        .call(Request::GroupRemove {
            group: GroupRef::Id(group),
            node: nodes[0],
            endpoint: None,
            wait: WAIT,
        })
        .await
        .expect("removed");
    assert_eq!(member(&answer, nodes[0]), &Value::Null, "{answer}");
    assert_eq!(member(&answer, nodes[1])["state"], "done", "{answer}");
    assert_eq!(member(&answer, nodes[2])["state"], "pending", "{answer}");
    // The device that left dropped the group and its key.
    assert_eq!(invoked(&devices[0], GROUPS, REMOVE_GROUP), 1);
    assert_eq!(invoked(&devices[0], KEY_MANAGEMENT, KEY_SET_REMOVE), 1);
    assert_eq!(answer["leaving"], json!([]));
    // The one that stayed and answers has another key.
    let given = keys_given(&devices[1], group);
    assert_eq!(given.len(), 2);
    assert_ne!(given[1].0, old);

    // The group is usable for whoever has the new key, and the answer names the other.
    let new = obey(&devices[1], group);
    assert_ne!(new, old);
    let sent = service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("sent");
    assert_eq!(sent["not_ready"][0]["node"], nodes[2], "{sent}");
    until(&service, || Request::Node(nodes[1]), is_on).await;

    devices[2].go_online();
    until(&service, || show(group), is("done", nodes[2])).await;
    assert_eq!(
        keys_given(&devices[2], group).pop().map(|key| key.0),
        Some(new)
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_node_that_is_removed_leaves_its_groups() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (first, second) = (group_light(&world, 1, 0), group_light(&world, 2, 0));
    let (a, b) = (
        node_of(&service, &first).await,
        node_of(&service, &second).await,
    );
    let group = create(&service, "hall").await;
    for node in [a, b] {
        service.call(add(group, node)).await.expect("added");
    }
    service
        .call(Request::Remove {
            node: a,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("removed");
    assert_eq!(node_count(&service).await, 1);
    // The group lost the member, and the one that stays is given a new key.
    let after = until(
        &service,
        || show(group),
        |group| group["members"].as_array().map(Vec::len) == Some(1) && group["done"] == 1,
    )
    .await;
    assert_eq!(member(&after, b)["state"], "done", "{after}");
    assert_eq!(keys_given(&second, group).len(), 2);
    // A node that is gone is no member any more.
    assert_eq!(
        code_of(service.call(add(group, a)).await),
        ErrorCode::UnknownNode
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_keys_are_given_again_after_the_fabric_was_installed_again() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = group_light(&world, 1, 0);
    let node = node_of(&service, &device).await;
    let group = create(&service, "hall").await;
    service.call(add(group, node)).await.expect("added");
    obey(&device, group);

    // Another administrator removes the controller's fabric; the keys go with it.
    world.fake.remove_controller_fabric();
    until(&service, || Request::Node(node), subscribed).await;
    service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("the controller has the key again");
    until(&service, || Request::Node(node), is_on).await;

    // A node without a network that reaches a group says so by name.
    world.fake.set_group_network(false);
    let failed = service.call(send(group, GroupCommandArg::Off)).await;
    assert_eq!(code_of(failed), ErrorCode::NetworkUnavailable);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn groups_are_named_changed_limited_and_deleted_after_a_confirmation() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = group_light(&world, 1, 0);
    let node = node_of(&service, &device).await;
    let group = create(&service, "Hall").await;
    assert_eq!(group, 1);
    let second = service
        .call(Request::GroupCreate {
            name: String::from("Hall"),
            topic: None,
            set: Some(false),
        })
        .await
        .expect("a second group of the same name");
    // The topic name is taken: the group gets one of its own.
    assert_eq!(second["topic"], "group-2", "{second}");
    assert_eq!(second["set"], false);

    let taken = service
        .call(Request::GroupChange {
            group: GroupRef::Id(2),
            name: None,
            topic: Some(String::from("hall")),
            set: None,
        })
        .await;
    assert_eq!(code_of(taken), ErrorCode::TopicTaken);
    let changed = service
        .call(Request::GroupChange {
            group: GroupRef::Topic(String::from("group-2")),
            name: Some(String::from("Stairs")),
            topic: Some(String::from("stairs")),
            set: Some(true),
        })
        .await
        .expect("changed");
    assert_eq!(
        (&changed["name"], &changed["topic"], &changed["set"]),
        (&json!("Stairs"), &json!("stairs"), &json!(true))
    );

    // Unknown groups and members, by name.
    assert_eq!(
        code_of(service.call(show(9)).await),
        ErrorCode::UnknownGroup
    );
    assert_eq!(
        code_of(service.call(send(9, GroupCommandArg::On)).await),
        ErrorCode::UnknownGroup
    );
    assert_eq!(
        code_of(service.call(add(group, 99)).await),
        ErrorCode::UnknownNode
    );
    let no_member = service
        .call(Request::GroupRemove {
            group: GroupRef::Id(group),
            node,
            endpoint: None,
            wait: WAIT,
        })
        .await;
    assert_eq!(code_of(no_member), ErrorCode::UnknownMember);

    // The controller keeps so many groups and no more.
    let mut made = 2;
    let full = loop {
        let result = service
            .call(Request::GroupCreate {
                name: format!("g{made}"),
                topic: None,
                set: None,
            })
            .await;
        match result {
            Ok(_) => made += 1,
            Err(failure) => break failure,
        }
        assert!(made <= 64, "no limit");
    };
    assert_eq!(full.code, ErrorCode::TooManyGroups);
    assert_eq!(made, 32);
    assert_eq!(full.details["max_groups"], 32);

    // Deleting needs the confirmation, and takes the group off its devices.
    service.call(add(group, node)).await.expect("added");
    let unconfirmed = service
        .call(Request::GroupDelete {
            group: GroupRef::Id(group),
            confirm: false,
            wait: WAIT,
        })
        .await;
    assert_eq!(code_of(unconfirmed), ErrorCode::ConfirmationMissing);
    assert_eq!(invoked(&device, GROUPS, REMOVE_GROUP), 0);
    let deleted = service
        .call(Request::GroupDelete {
            group: GroupRef::Topic(String::from("hall")),
            confirm: true,
            wait: WAIT,
        })
        .await
        .expect("deleted");
    assert_eq!(
        deleted,
        json!({ "group": 1, "deleted": true, "leaving": [] })
    );
    assert_eq!(invoked(&device, GROUPS, REMOVE_GROUP), 1);
    assert_eq!(invoked(&device, KEY_MANAGEMENT, KEY_SET_REMOVE), 1);
    assert_eq!(
        code_of(service.call(show(group)).await),
        ErrorCode::UnknownGroup
    );
    // The id is used again, with another key.
    assert_eq!(create(&service, "again").await, 1);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn deleting_a_group_without_members_waits_for_nobody() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let group = create(&service, "empty").await;

    let before = tokio::time::Instant::now();
    let deleted = service
        .call(Request::GroupDelete {
            group: GroupRef::Id(group),
            confirm: true,
            wait: WAIT,
        })
        .await
        .expect("deleted");
    assert_eq!(deleted["deleted"], json!(true));
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "the answer waited {:?} for devices that do not exist",
        before.elapsed()
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_group_that_is_deleted_while_a_device_is_off_is_dropped_when_it_is_back() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = group_light(&world, 1, 0);
    let node = node_of(&service, &device).await;
    let group = create(&service, "hall").await;
    service.call(add(group, node)).await.expect("added");

    device.go_offline();
    let deleted = service
        .call(Request::GroupDelete {
            group: GroupRef::Id(group),
            confirm: true,
            wait: WAIT,
        })
        .await
        .expect("deleted");
    assert_eq!(
        deleted["leaving"],
        json!([{ "node": node, "endpoints": [1] }]),
        "{deleted}"
    );
    host.stop().await;
    let host = world.start().await;
    let service = host.service();
    device.go_online();
    until(
        &service,
        || Request::State,
        |state| state["groups"]["devices_due"] == 0,
    )
    .await;
    assert_eq!(invoked(&device, GROUPS, REMOVE_GROUP), 1);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn groups_that_cannot_be_read_or_written_are_refused_and_the_controller_runs() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = group_light(&world, 1, 0);
    let node = node_of(&service, &device).await;

    // A storage that refuses: nothing is created, and the state says why.
    world
        .storage
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = service
        .call(Request::GroupCreate {
            name: String::from("hall"),
            topic: None,
            set: None,
        })
        .await;
    assert_eq!(code_of(refused), ErrorCode::Storage);
    world
        .storage
        .refuse
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let listed = service.call(Request::Groups).await.expect("the list");
    assert_eq!(listed["groups"], json!([]));
    let state = service.call(Request::State).await.expect("the state");
    assert!(state["storage"]["last_error"].is_object(), "{state}");
    host.stop().await;

    // A record that is no record: the groups are refused, the nodes are served.
    world
        .storage
        .store(GROUPS_KEY, b"no record")
        .expect("stored");
    let host = world.start().await;
    let service = host.service();
    let refused = service.call(Request::Groups).await.expect_err("no groups");
    assert_eq!(refused.code, ErrorCode::GroupsNotEnabled);
    assert!(
        refused.message.contains("cannot be read"),
        "{}",
        refused.message
    );
    let state = service.call(Request::State).await.expect("the state");
    assert_eq!(state["state"], "running");
    assert!(state["groups"]["error"].is_string(), "{state}");
    until(&service, || Request::Node(node), subscribed).await;
    // The record is left as it is.
    assert_eq!(
        world.storage.load(GROUPS_KEY).expect("readable"),
        Some(b"no record".to_vec())
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_log_names_groups_and_nodes_and_never_a_key() {
    if !runs_alone("groups::the_log_names_groups_and_nodes_and_never_a_key") {
        return;
    }
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    let _guard = tracing::subscriber::set_default(subscriber);
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (first, second) = (group_light(&world, 1, 0), group_light(&world, 2, 0x89));
    let (a, b) = (
        node_of(&service, &first).await,
        node_of(&service, &second).await,
    );
    let group = create(&service, "hall").await;
    service.call(add(group, a)).await.expect("added");
    service.call(add(group, b)).await.expect("noted");
    obey(&first, group);
    service
        .call(send(group, GroupCommandArg::Level(100)))
        .await
        .expect("sent");
    service
        .call(Request::GroupRemove {
            group: GroupRef::Id(group),
            node: a,
            endpoint: Some(1),
            wait: WAIT,
        })
        .await
        .expect("removed");
    world.fake.remove_controller_fabric();
    until(&service, || Request::Node(a), subscribed).await;
    service
        .call(Request::GroupDelete {
            group: GroupRef::Id(group),
            confirm: true,
            wait: WAIT,
        })
        .await
        .expect("deleted");
    host.stop().await;

    let text = String::from_utf8(
        lines
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
    .expect("the log is text");
    assert!(text.contains("group created"), "{text}");
    assert!(text.contains("an endpoint has its group"), "{text}");
    assert!(text.contains("a device refused a group"), "{text}");
    assert!(text.contains("command sent to a group"), "{text}");
    let mut keys = keys_given(&first, group);
    keys.extend(keys_given(&second, group));
    assert!(keys.len() >= 2);
    let squeezed = text.replace(' ', "").to_lowercase();
    for (key, _) in keys {
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        let list = format!("{key:?}").replace(' ', "");
        assert!(!squeezed.contains(&hex), "the log shows a key:\n{text}");
        assert!(!squeezed.contains(&list), "the log shows a key:\n{text}");
    }
}

/// The adapters switch a group by its topic name, as the MQTT adapter does for a `set`
/// message, unless the operator made the group read-only.
#[tokio::test(start_paused = true)]
async fn the_adapters_switch_a_group_by_its_topic_name_unless_it_takes_no_set() {
    use matter_rs_adapter_api::controlled::{ControlledHub, GroupSet, SetError};
    use matter_rs_engine::{
        AttestationTrust, ControllerEngine as _, ControllerIdentity, ControllerRunning, Storage,
        VendorId,
    };

    use crate::controller::{Host, OWN_NODE, Outward};

    let world = World::new();
    let storage: std::sync::Arc<dyn Storage> = world.storage.clone();
    world
        .fake
        .start_node(std::sync::Arc::clone(&storage))
        .expect("the node starts");
    let controller = world
        .fake
        .start_controller(
            ControllerIdentity {
                fabric_id: 0xFAB,
                node_id: OWN_NODE,
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("test"),
            },
            AttestationTrust::default(),
        )
        .await
        .expect("the controller starts");
    let controller: std::sync::Arc<dyn ControllerRunning> = std::sync::Arc::from(controller);
    let hub = ControlledHub::new();
    let host = Host::start_with(
        controller,
        None,
        storage,
        super::settings(8, matter_rs_engine::AttestationPolicy::strict()),
        None,
        Outward {
            hub: std::sync::Arc::clone(&hub),
            own_unique_id: String::new(),
            outcomes: std::sync::Arc::default(),
        },
    );
    let service = host.service();
    let device = group_light(&world, 1, 0);
    let node = node_of(&service, &device).await;
    let group = create(&service, "Hall").await;
    service.call(add(group, node)).await.expect("added");
    obey(&device, group);
    let adapters = hub.devices();

    adapters
        .group_set("hall", GroupSet::OnOff(true))
        .await
        .expect("sent");
    until(&service, || Request::Node(node), is_on).await;
    adapters
        .group_set("hall", GroupSet::Toggle)
        .await
        .expect("sent");
    until(&service, || Request::Node(node), |detail| !is_on(detail)).await;

    assert_eq!(
        adapters.group_set("attic", GroupSet::OnOff(true)).await,
        Err(SetError::UnknownGroup)
    );
    // The id is no name on this side: a group is addressed by its topic name only.
    assert_eq!(
        adapters.group_set("1", GroupSet::OnOff(true)).await,
        Err(SetError::UnknownGroup)
    );
    service
        .call(Request::GroupChange {
            group: GroupRef::Id(group),
            name: None,
            topic: Some(String::from("flur")),
            set: Some(false),
        })
        .await
        .expect("changed");
    assert_eq!(
        adapters.group_set("flur", GroupSet::OnOff(true)).await,
        Err(SetError::ReadOnly)
    );
    assert_eq!(
        adapters.group_set("hall", GroupSet::OnOff(true)).await,
        Err(SetError::UnknownGroup)
    );
    // The operator still switches it.
    service
        .call(send(group, GroupCommandArg::On))
        .await
        .expect("sent");
    until(&service, || Request::Node(node), is_on).await;
    host.stop().await;
    // Without a controller nothing is switched.
    assert_eq!(
        adapters.group_set("flur", GroupSet::OnOff(true)).await,
        Err(SetError::NotRunning)
    );
}

/// What the documents say about the number of groups and members is what the controller
/// keeps: a number that is changed in the code alone fails here.
#[test]
fn the_documents_name_the_limits_of_the_code() {
    let document = |name: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../doc")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    };
    for (name, said) in [
        (
            "controller.md",
            format!("The controller keeps {MAX_GROUPS} groups with {MAX_MEMBERS} members each."),
        ),
        (
            "mgmt-api.md",
            format!("`max_groups` ({MAX_GROUPS}, how many the controller keeps at most)"),
        ),
        (
            "mgmt-api.md",
            format!("`max_members` ({MAX_MEMBERS}, how many members a group has at most)"),
        ),
    ] {
        assert!(
            document(name).contains(&said),
            "{name} does not say: {said}"
        );
    }
    // The schema of the list: the property, its type, its description, its example.
    let schema = document("mgmt-api.openapi.yaml");
    let schema: Vec<&str> = schema.lines().map(str::trim).collect();
    for (property, limit) in [("max_groups:", MAX_GROUPS), ("max_members:", MAX_MEMBERS)] {
        let at = schema
            .iter()
            .position(|line| *line == property)
            .unwrap_or_else(|| panic!("no {property} in the schema"));
        assert!(
            schema[at..at + 4].contains(&format!("example: {limit}").as_str()),
            "{property} {:?}",
            &schema[at..at + 4]
        );
    }
}
