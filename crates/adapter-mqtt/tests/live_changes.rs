//! Device changes while the adapter runs, against an in-process rumqttd broker: the host
//! reloads its configuration and hands the adapter what was added, changed and removed. Only the
//! named devices are touched: the others keep their endpoints, get no report and no new
//! subscription, and lose no message.
//!
//! The adapter talks to the broker through a tap that records every topic it subscribes and
//! unsubscribes, so a test sees what a change asked the broker for, and what it did not.

#![cfg(feature = "role-bridge")]

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_adapter_api::{DeviceUpdate, Health};
use matter_rs_adapter_mqtt::DeviceDefinition;
use matter_rs_bridge::{DeviceKey, DeviceKind};
use matter_rs_engine::{AttributeId, ClusterId, EndpointId, Value};

use support::{
    BRIDGED_DEVICE, Harness, LEVEL_CONTROL, MEASURED, ON_OFF, Proxy, REACHABLE, Request,
    TEMPERATURE, Tap, TestClient, WAIT, config, device, start_broker, two_devices,
};

const LAMP: u16 = 2;
const THERMOMETER: u16 = 3;
const NODE_LABEL: AttributeId = AttributeId::new(0x0005);
/// The endpoint of the first device that is added to the two.
const NEXT: u16 = 4;

fn subscribe(topic: &str) -> Request {
    Request::Subscribe(topic.to_owned())
}

fn unsubscribe(topic: &str) -> Request {
    Request::Unsubscribe(topic.to_owned())
}

/// An on/off light `key` from the source `hue/<key>`.
fn light(key: &str) -> DeviceDefinition {
    device(
        key,
        DeviceKind::OnOffLight,
        &format!("source = \"hue/{key}\"\n"),
    )
}

/// The endpoint of the device `key`, when it is on the node.
fn endpoint_of(harness: &Harness, key: &str) -> Option<u16> {
    let key = DeviceKey::new(key).expect("a valid key");
    let device = harness.supervisor.bridge().device(&key)?;
    Some(device.endpoints().ok()?.first()?.endpoint.raw())
}

async fn wait_reachable(harness: &Harness, endpoint: u16, reachable: bool) {
    harness
        .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(reachable))
        .await;
}

/// Waits until the adapter has asked the broker for exactly `expected` since the first `seen`
/// requests, and checks that nothing else follows.
async fn expect_requests(tap: &Tap, seen: usize, mut expected: Vec<Request>) {
    expected.sort();
    let deadline = Instant::now() + WAIT;
    while tap.requests_after(seen).len() < expected.len() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Whatever the change asks for is queued in one step; a request too many shows up here.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(tap.requests_after(seen), expected);
}

/// The broker, a source client with `hue/connected` = 2 retained, and the adapter with the lamp
/// and the thermometer behind a tap. Both devices have values and are reachable, so every
/// subscription of the start is made.
async fn lamp_and_thermometer() -> (u16, TestClient, Tap, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    let tap = Tap::start(port).await;
    let harness = Harness::start(config(tap.port, ""), two_devices()).await;
    harness.wait_health(&Health::Healthy).await;
    source.publish("hue/status/lamp/on_off", "true", true).await;
    source.publish("hue/status/lamp/level", "50", true).await;
    source
        .publish("hue/status/thermometer/temperature", "21.5", true)
        .await;
    wait_reachable(&harness, LAMP, true).await;
    wait_reachable(&harness, THERMOMETER, true).await;
    expect_requests(
        &tap,
        0,
        vec![
            subscribe("hue/connected"),
            subscribe("hue/status/lamp/level"),
            subscribe("hue/status/lamp/on_off"),
            subscribe("hue/status/thermometer/temperature"),
        ],
    )
    .await;
    (port, source, tap, harness)
}

/// The adapter resolves a device's specification once and the bridge keeps that very one: a
/// device is described once, not once per holder. That also holds for a device a change
/// renames while the adapter runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adapter_shares_each_specification_with_the_bridge() {
    let (_port, _source, _tap, harness) = lamp_and_thermometer().await;
    // `None` for the moment in which a change has removed the device to add it again.
    let try_spec = |key: &str| {
        let key = DeviceKey::new(key).expect("a valid key");
        harness.supervisor.bridge().device(&key)?.spec().ok()
    };
    let spec_of = |key: &str| try_spec(key).expect("the device is added");
    // This reference, the bridge's and the adapter's.
    let lamp = spec_of("lamp");
    assert_eq!(Arc::strong_count(&lamp), 3);

    let mut devices = two_devices();
    devices[0].name = String::from("Desk lamp");
    let update = harness.change_devices(&devices, &[], &["lamp"], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    // The adapter lets go of the old specification once the node serves the new name.
    harness.wait_for(|| Arc::strong_count(&lamp) == 1).await;
    let renamed = spec_of("lamp");
    assert_eq!(renamed.name, "Desk lamp");
    assert_eq!(Arc::strong_count(&renamed), 3);
    // The old specification is held by nobody else any more.
    assert_eq!(Arc::strong_count(&lamp), 1);
    assert_eq!(Arc::strong_count(&spec_of("thermometer")), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_is_added_while_the_adapter_runs() {
    let (port, source, tap, harness) = lamp_and_thermometer().await;
    // The new device's source has its value retained, as at a start.
    source.publish("hue/status/plug/on_off", "true", true).await;
    let (lamp_before, thermometer_before) = (harness.trace(LAMP), harness.trace(THERMOMETER));
    let seen = tap.requests().len();

    let mut devices = two_devices();
    devices.push(light("plug"));
    let update = harness.change_devices(&devices, &["plug"], &[], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);

    // The device gets its retained value through its own new subscription. Its source's
    // `connected` item is known from the other devices: reachable without a new message.
    harness
        .wait_value(NEXT, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    wait_reachable(&harness, NEXT, true).await;
    // Only the new topic: `hue/connected` and the siblings' topics are not subscribed again.
    expect_requests(&tap, seen, vec![subscribe("hue/status/plug/on_off")]).await;
    // The siblings: the same endpoints, no report.
    assert_eq!(harness.trace(LAMP), lamp_before);
    assert_eq!(harness.trace(THERMOMETER), thermometer_before);
    assert_eq!(harness.health(), Health::Healthy);

    // The instance publishes the new device's reachable item.
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/devices/#").await;
    let reachable = watcher.expect("matter/status/devices/plug/reachable").await;
    assert_eq!(reachable.val(), serde_json::json!(true));

    // Everybody follows its source afterwards, the new device in both directions.
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    source
        .publish("hue/status/plug/on_off", "false", true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    harness
        .wait_value(NEXT, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    let mut sets = TestClient::connect(port, "sets").await;
    sets.subscribe("hue/set/#").await;
    let response = harness
        .fake
        .invoke(
            EndpointId::new(NEXT),
            ON_OFF,
            matter_rs_engine::CommandId::new(0x01),
            Value::Null,
        )
        .await
        .expect("the command is answered");
    assert_eq!(response.status, matter_rs_engine::Status::Success);
    assert_eq!(sets.expect("hue/set/plug/on_off").await.text(), "true");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_is_removed_while_the_adapter_runs() {
    let (port, source, tap, harness) = lamp_and_thermometer().await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/devices/#").await;
    let _ = watcher.collect(Duration::from_millis(300)).await;
    let lamp_before = harness.trace(LAMP);
    let seen = tap.requests().len();

    let devices: Vec<DeviceDefinition> = two_devices()
        .into_iter()
        .filter(|device| device.key.as_str() == "lamp")
        .collect();
    let update = harness
        .change_devices(&devices, &[], &[], &["thermometer"])
        .await;
    assert_eq!(update, DeviceUpdate::Live);
    assert!(!harness.has_endpoint(THERMOMETER));

    // Its own topic goes; `hue/connected` stays, the lamp still reads it.
    expect_requests(
        &tap,
        seen,
        vec![unsubscribe("hue/status/thermometer/temperature")],
    )
    .await;
    assert_eq!(harness.trace(LAMP), lamp_before);
    assert_eq!(harness.health(), Health::Healthy);
    // The retained reachable item of the removed device is deleted at the broker.
    let deleted = watcher
        .expect("matter/status/devices/thermometer/reachable")
        .await;
    assert!(deleted.payload.is_empty(), "{}", deleted.text());
    let mut late = TestClient::connect(port, "late").await;
    late.subscribe("matter/status/devices/#").await;
    let retained = late.collect(Duration::from_millis(300)).await;
    let topics: Vec<&str> = retained.iter().map(|m| m.topic.as_str()).collect();
    assert_eq!(topics, ["matter/status/devices/lamp/reachable"]);

    // The lamp follows its source, and the source's `connected` item.
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    source.publish("hue/connected", "1", true).await;
    wait_reachable(&harness, LAMP, false).await;
    source.publish("hue/connected", "2", true).await;
    wait_reachable(&harness, LAMP, true).await;

    // The last device of the source: now `hue/connected` goes as well. An instance without
    // devices keeps running.
    let seen = tap.requests().len();
    let update = harness.change_devices(&[], &[], &[], &["lamp"]).await;
    assert_eq!(update, DeviceUpdate::Live);
    expect_requests(
        &tap,
        seen,
        vec![
            unsubscribe("hue/connected"),
            unsubscribe("hue/status/lamp/level"),
            unsubscribe("hue/status/lamp/on_off"),
        ],
    )
    .await;
    assert!(!harness.has_endpoint(LAMP));
    assert_eq!(harness.health(), Health::Healthy);

    // And back: everything the device needs is subscribed, and the retained messages make it
    // reachable as at a start, without a new message from the source.
    let seen = tap.requests().len();
    let update = harness.change_devices(&devices, &["lamp"], &[], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    expect_requests(
        &tap,
        seen,
        vec![
            subscribe("hue/connected"),
            subscribe("hue/status/lamp/level"),
            subscribe("hue/status/lamp/on_off"),
        ],
    )
    .await;
    let lamp = harness
        .fake
        .endpoints()
        .iter()
        .map(|endpoint| endpoint.id.raw())
        .max()
        .expect("the lamp is back");
    harness
        .wait_value(lamp, LEVEL_CONTROL, MEASURED, &Value::U8(128))
        .await;
    wait_reachable(&harness, lamp, true).await;
    harness.shutdown().await;
}

/// The attribute changes the engine has seen since the first `seen`.
fn changes_after(harness: &Harness, seen: usize) -> Vec<(u16, ClusterId, AttributeId, Value)> {
    harness
        .fake
        .attribute_log()
        .into_iter()
        .skip(seen)
        .map(|change| {
            (
                change.endpoint.raw(),
                change.cluster,
                change.attribute,
                change.value,
            )
        })
        .collect()
}

fn label(harness: &Harness, endpoint: u16) -> Option<Value> {
    harness
        .fake
        .read(EndpointId::new(endpoint), BRIDGED_DEVICE, NODE_LABEL)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renamed_device_stays_on_the_node_while_the_adapter_runs() {
    let (_port, source, tap, harness) = lamp_and_thermometer().await;
    let endpoints = format!("{:?}", harness.fake.endpoints());
    let changes = harness.fake.attribute_log().len();
    let events = harness.fake.event_log().len();
    let seen = tap.requests().len();

    let mut devices = two_devices();
    devices[0].name = String::from("Desk lamp");
    let update = harness.change_devices(&devices, &[], &["lamp"], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, NODE_LABEL, &Value::from("Desk lamp"))
        .await;

    // No subscription is given up or made again.
    expect_requests(&tap, seen, vec![]).await;
    // The name is all the node reports: no endpoint goes or comes, no value and no
    // reachability changes, not even for a moment.
    assert_eq!(format!("{:?}", harness.fake.endpoints()), endpoints);
    assert_eq!(
        changes_after(&harness, changes),
        [(LAMP, BRIDGED_DEVICE, NODE_LABEL, Value::from("Desk lamp"))]
    );
    assert_eq!(harness.fake.event_log().len(), events);
    assert_eq!(harness.reachable(LAMP), Some(Value::Bool(true)));
    assert_eq!(
        harness
            .fake
            .read(EndpointId::new(LAMP), LEVEL_CONTROL, MEASURED),
        Some(Value::U8(128))
    );
    assert_eq!(harness.health(), Health::Healthy);

    // The device follows its topics as before.
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_a_controller_wrote_stays_over_a_new_configured_name() {
    let (_port, source, _tap, harness) = lamp_and_thermometer().await;
    let answer = harness
        .fake
        .write(
            EndpointId::new(LAMP),
            BRIDGED_DEVICE,
            NODE_LABEL,
            Value::from("Reading light"),
        )
        .await
        .expect("the node runs");
    assert_eq!(answer.status, matter_rs_engine::Status::Success);
    // A write is answered before the bridge is done with it. It handles one request after the
    // other, so the answer to a second one says that the first is through.
    let next = harness
        .fake
        .write(
            EndpointId::new(THERMOMETER),
            BRIDGED_DEVICE,
            NODE_LABEL,
            Value::from("Window"),
        )
        .await
        .expect("the node runs");
    assert_eq!(next.status, matter_rs_engine::Status::Success);
    let changes = harness.fake.attribute_log().len();

    let mut devices = two_devices();
    devices[0].name = String::from("Desk lamp");
    harness.change_devices(&devices, &[], &["lamp"], &[]).await;
    // A later change shows that the adapter is past the rename.
    devices.push(light("plug"));
    harness.change_devices(&devices, &["plug"], &[], &[]).await;
    harness.wait_for(|| harness.has_endpoint(NEXT)).await;

    assert_eq!(label(&harness, LAMP), Some(Value::from("Reading light")));
    assert!(
        changes_after(&harness, changes)
            .iter()
            .all(|change| change.0 != LAMP),
        "the lamp was touched"
    );
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_that_cannot_be_renamed_in_place_is_replaced() {
    let (_port, _source, tap, harness) = lamp_and_thermometer().await;
    // Taken off the node behind the adapter's back: its handle cannot rename it.
    let key = DeviceKey::new("lamp").expect("a valid key");
    harness
        .supervisor
        .bridge()
        .remove_device(&key)
        .await
        .expect("the lamp is removed");
    let seen = tap.requests().len();

    let mut devices = two_devices();
    devices[0].name = String::from("Desk lamp");
    harness.change_devices(&devices, &[], &["lamp"], &[]).await;

    expect_requests(
        &tap,
        seen,
        vec![
            subscribe("hue/status/lamp/level"),
            subscribe("hue/status/lamp/on_off"),
            unsubscribe("hue/status/lamp/level"),
            unsubscribe("hue/status/lamp/on_off"),
        ],
    )
    .await;
    assert_eq!(label(&harness, LAMP), Some(Value::from("Desk lamp")));
    wait_reachable(&harness, LAMP, true).await;
    assert_eq!(harness.health(), Health::Healthy);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_device_is_replaced_while_the_adapter_runs() {
    let (_port, source, tap, harness) = lamp_and_thermometer().await;
    source
        .publish("hue/status/desk/on_off", "false", true)
        .await;
    source.publish("hue/status/desk/level", "100", true).await;
    let thermometer_before = harness.trace(THERMOMETER);
    let seen = tap.requests().len();

    // The lamp now reads another source, and has another name.
    let mut devices = two_devices();
    devices[0] = device(
        "lamp",
        DeviceKind::DimmableLight,
        "source = \"hue/desk\"\n[items.level]\nscale = [0, 100]\n",
    );
    devices[0].name = String::from("Desk lamp");
    let update = harness.change_devices(&devices, &[], &["lamp"], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);

    // The device keeps its endpoint and serves what its new name and topics say.
    harness
        .wait_value(LAMP, LEVEL_CONTROL, MEASURED, &Value::U8(254))
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    wait_reachable(&harness, LAMP, true).await;
    assert_eq!(label(&harness, LAMP), Some(Value::from("Desk lamp")));
    expect_requests(
        &tap,
        seen,
        vec![
            subscribe("hue/status/desk/level"),
            subscribe("hue/status/desk/on_off"),
            unsubscribe("hue/status/lamp/level"),
            unsubscribe("hue/status/lamp/on_off"),
        ],
    )
    .await;
    assert_eq!(harness.trace(THERMOMETER), thermometer_before);

    // The old topics no longer reach it.
    source.publish("hue/status/lamp/on_off", "true", true).await;
    source.publish("hue/status/lamp/level", "10", true).await;
    source.publish("hue/status/desk/level", "50", true).await;
    harness
        .wait_value(LAMP, LEVEL_CONTROL, MEASURED, &Value::U8(128))
        .await;
    assert_eq!(
        harness.fake.read(EndpointId::new(LAMP), ON_OFF, MEASURED),
        Some(Value::Bool(false))
    );

    // A change that keeps the topics (here: the label) replaces the device all the same. It
    // starts without values and unreachable, and asks the broker for the retained messages
    // of its topics again, with subscriptions that are new.
    let seen = tap.requests().len();
    devices[0].name = String::from("Desk lamp");
    let update = harness.change_devices(&devices, &[], &["lamp"], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    expect_requests(
        &tap,
        seen,
        vec![
            subscribe("hue/status/desk/level"),
            subscribe("hue/status/desk/on_off"),
            unsubscribe("hue/status/desk/level"),
            unsubscribe("hue/status/desk/on_off"),
        ],
    )
    .await;
    // On the wire the unsubscriptions come first: the subscriptions are new ones.
    let order = tap.requests()[seen..].to_vec();
    assert!(
        matches!(
            order[..2],
            [Request::Unsubscribe(_), Request::Unsubscribe(_)]
        ),
        "{order:?}"
    );
    harness
        .wait_value(LAMP, LEVEL_CONTROL, MEASURED, &Value::U8(128))
        .await;
    wait_reachable(&harness, LAMP, true).await;
    assert_eq!(harness.trace(THERMOMETER), thermometer_before);
    assert_eq!(harness.health(), Health::Healthy);
    harness.shutdown().await;
}

const SOURCE: &str = "[source_availability]\n\
                      topic = \"z2m/bridge/state\"\n\
                      path = \"/state\"\n\
                      map = { online = true, offline = false }\n";

/// A plug `key` that reads the JSON topic `z2m/<name>`, whose source says on
/// `z2m/bridge/state` whether it runs; `own` adds the device's own availability topic.
fn plug(key: &str, name: &str, own: bool) -> DeviceDefinition {
    let mut mapping = format!("source = \"z2m/{name}\"\n{SOURCE}");
    if own {
        mapping.push_str(&format!(
            "[availability]\n\
             topic = \"z2m/{name}/availability\"\n\
             path = \"/state\"\n\
             map = {{ online = true, offline = false }}\n"
        ));
    }
    mapping.push_str(&format!(
        "[items.on-off]\n\
         status = \"z2m/{name}\"\n\
         path = \"/state\"\n\
         map = {{ ON = true, OFF = false }}\n"
    ));
    device(key, DeviceKind::OnOffPlugInUnit, &mapping)
}

const FIRST: u16 = 2;
const SECOND: u16 = 3;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_topics_stay_subscribed_while_a_device_uses_them() {
    let port = start_broker();
    let source = TestClient::connect(port, "z2m").await;
    source
        .publish("z2m/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    source
        .publish("z2m/socket", r#"{"state":"ON"}"#, true)
        .await;
    let tap = Tap::start(port).await;
    let socket = plug("socket", "socket", false);
    let harness = Harness::start(config(tap.port, ""), vec![socket.clone()]).await;
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, FIRST, true).await;
    expect_requests(
        &tap,
        0,
        vec![subscribe("z2m/bridge/state"), subscribe("z2m/socket")],
    )
    .await;
    let socket_before = harness.trace(FIRST);
    let seen = tap.requests().len();

    // A second device that reads the same status topic and the same source availability.
    let both = vec![socket.clone(), plug("twin", "socket", false)];
    let update = harness.change_devices(&both, &["twin"], &[], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    // The new device needs the retained message of the status topic: that topic is asked for
    // again, without an unsubscription that could cost the other device a message. The
    // availability topic is not asked for: its state is known.
    expect_requests(&tap, seen, vec![subscribe("z2m/socket")]).await;
    harness.wait_for(|| harness.has_endpoint(SECOND)).await;
    // Nothing for the device that was there: no report.
    assert_eq!(harness.trace(FIRST), socket_before);
    // This broker does not answer a repeated subscription with the retained message (the
    // standard says it must, MQTT 3.1.1 section 3.8.4). The new device then has no value yet
    // and says so: unreachable, nothing invented.
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(false)));

    // A live message reaches both; with it the new device has everything it needs.
    source
        .publish("z2m/socket", r#"{"state":"OFF"}"#, true)
        .await;
    harness
        .wait_value(FIRST, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    wait_reachable(&harness, SECOND, true).await;
    assert_eq!(
        harness.fake.read(EndpointId::new(SECOND), ON_OFF, MEASURED),
        Some(Value::Bool(false))
    );

    // One of the two goes: both topics are still used, nothing is unsubscribed.
    let seen = tap.requests().len();
    let socket_before = harness.trace(FIRST);
    let update = harness
        .change_devices(std::slice::from_ref(&socket), &[], &[], &["twin"])
        .await;
    assert_eq!(update, DeviceUpdate::Live);
    expect_requests(&tap, seen, Vec::new()).await;
    assert!(!harness.has_endpoint(SECOND));
    assert_eq!(harness.trace(FIRST), socket_before);
    source
        .publish("z2m/socket", r#"{"state":"ON"}"#, true)
        .await;
    harness
        .wait_value(FIRST, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    source
        .publish("z2m/bridge/state", r#"{"state":"offline"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, false).await;

    // The last user goes: both topics go.
    let update = harness.change_devices(&[], &[], &[], &["socket"]).await;
    assert_eq!(update, DeviceUpdate::Live);
    expect_requests(
        &tap,
        seen,
        vec![unsubscribe("z2m/bridge/state"), unsubscribe("z2m/socket")],
    )
    .await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reachability_of_an_added_device_follows_the_rules_of_a_start() {
    let port = start_broker();
    let proxy = Proxy::start(port).await;
    let source = TestClient::connect(port, "z2m").await;
    source
        .publish("z2m/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    source
        .publish("z2m/socket", r#"{"state":"ON"}"#, true)
        .await;
    let socket = plug("socket", "socket", false);
    let harness = Harness::start(config(proxy.port, ""), vec![socket.clone()]).await;
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, FIRST, true).await;

    // A device with its own availability topic, added while the adapter runs. Its status is
    // there, its availability has not spoken: unreachable.
    source.publish("z2m/fan", r#"{"state":"ON"}"#, true).await;
    let both = vec![socket.clone(), plug("fan", "fan", true)];
    let update = harness.change_devices(&both, &["fan"], &[], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    harness
        .wait_value(SECOND, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(false)));
    source
        .publish("z2m/fan/availability", r#"{"state":"online"}"#, true)
        .await;
    wait_reachable(&harness, SECOND, true).await;
    source
        .publish("z2m/fan/availability", r#"{"state":"offline"}"#, true)
        .await;
    wait_reachable(&harness, SECOND, false).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(true)));
    source
        .publish("z2m/fan/availability", r#"{"state":"online"}"#, true)
        .await;
    wait_reachable(&harness, SECOND, true).await;

    // The source goes: both devices are unreachable.
    source
        .publish("z2m/bridge/state", r#"{"state":"offline"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, false).await;
    wait_reachable(&harness, SECOND, false).await;
    source
        .publish("z2m/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, true).await;
    wait_reachable(&harness, SECOND, true).await;

    // The broker goes: everything is unreachable, the added device included.
    proxy.cut();
    harness.wait_degraded().await;
    wait_reachable(&harness, FIRST, false).await;
    wait_reachable(&harness, SECOND, false).await;

    // A change while the broker is away is applied all the same, and served once the
    // connection is back: the reconnect subscribes the topics of every device there is then.
    source
        .publish("z2m/heater", r#"{"state":"OFF"}"#, true)
        .await;
    let devices = vec![
        socket,
        plug("fan", "fan", true),
        plug("heater", "heater", false),
    ];
    let update = harness
        .change_devices(&devices, &["heater"], &[], &[])
        .await;
    assert_eq!(update, DeviceUpdate::Live);
    harness.wait_for(|| harness.has_endpoint(NEXT)).await;
    assert_eq!(harness.reachable(NEXT), Some(Value::Bool(false)));
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, FIRST, true).await;
    wait_reachable(&harness, SECOND, true).await;
    wait_reachable(&harness, NEXT, true).await;
    assert_eq!(
        harness.fake.read(EndpointId::new(NEXT), ON_OFF, MEASURED),
        Some(Value::Bool(false))
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_device_of_a_change_is_reported_and_the_others_keep_running() {
    let capture = support::LogCapture::install();
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    source.publish("hue/status/lamp/on_off", "true", true).await;
    source.publish("hue/status/lamp/level", "50", true).await;
    source
        .publish("hue/status/crowd/on_off", "true", true)
        .await;
    let tap = Tap::start(port).await;
    // Room for the root, the aggregator, the two devices and two more endpoints.
    let fake =
        matter_rs_engine::testing::FakeEngine::with_capabilities(matter_rs_engine::Capabilities {
            max_endpoints: Some(6),
            ..matter_rs_engine::Capabilities::unbounded()
        });
    let harness = Harness::start_on(fake, config(tap.port, ""), two_devices()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, LAMP, true).await;
    let (lamp_before, thermometer_before) = (harness.trace(LAMP), harness.trace(THERMOMETER));
    let seen = tap.requests().len();

    // Two new devices: one the engine has no room for, and one it takes.
    let mut crowd = light("crowd");
    for _ in 0..8 {
        crowd.parts.push(crowd.parts[0].clone());
    }
    let mut devices = two_devices();
    devices.push(crowd);
    devices.push(light("plug"));
    source.publish("hue/status/plug/on_off", "true", true).await;
    let update = harness
        .change_devices(&devices, &["crowd", "plug"], &[], &[])
        .await;
    assert_eq!(update, DeviceUpdate::Live);

    // The refused device is named by the health and in the log; nothing is invented for it.
    harness
        .wait_health(&Health::Degraded(String::from("devices not added: crowd")))
        .await;
    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.starts_with("WARN")
            && line.contains("device crowd not added")
            && line.contains("the other devices are bridged")),
        "{lines:#?}"
    );
    // The device after it in the same change is served.
    harness
        .wait_for(|| endpoint_of(&harness, "plug").is_some())
        .await;
    let plug = endpoint_of(&harness, "plug").expect("the plug is added");
    harness
        .wait_value(plug, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    wait_reachable(&harness, plug, true).await;
    // Nothing of the refused device is subscribed.
    expect_requests(&tap, seen, vec![subscribe("hue/status/plug/on_off")]).await;
    // The devices that were there saw nothing and keep following their sources.
    assert_eq!(harness.trace(LAMP), lamp_before);
    assert_eq!(harness.trace(THERMOMETER), thermometer_before);
    source
        .publish("hue/status/thermometer/temperature", "19", true)
        .await;
    harness
        .wait_value(THERMOMETER, TEMPERATURE, MEASURED, &Value::I16(1900))
        .await;

    // A device that was served and is refused in its new form is taken off the node: nobody
    // would update it any more.
    let mut big_plug = light("plug");
    for _ in 0..8 {
        big_plug.parts.push(big_plug.parts[0].clone());
    }
    devices[3] = big_plug;
    let seen = tap.requests().len();
    let update = harness.change_devices(&devices, &[], &["plug"], &[]).await;
    assert_eq!(update, DeviceUpdate::Live);
    harness
        .wait_health(&Health::Degraded(String::from(
            "devices not added: crowd, plug",
        )))
        .await;
    assert!(!harness.has_endpoint(plug));
    assert_eq!(endpoint_of(&harness, "plug"), None);
    expect_requests(&tap, seen, vec![unsubscribe("hue/status/plug/on_off")]).await;
    assert_eq!(harness.trace(LAMP), lamp_before);

    // The refused devices leave the configuration: the instance is healthy again.
    devices.truncate(2);
    let update = harness
        .change_devices(&devices, &[], &[], &["crowd", "plug"])
        .await;
    assert_eq!(update, DeviceUpdate::Live);
    harness.wait_health(&Health::Healthy).await;
    assert_eq!(harness.trace(LAMP), lamp_before);
    harness.shutdown().await;
}

/// One change: the new device list, and the keys that are added, changed and removed.
type Step = (
    Vec<DeviceDefinition>,
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);

/// A temperature sensor `probe` from `hue/probe`.
fn probe() -> DeviceDefinition {
    device(
        "probe",
        DeviceKind::TemperatureSensor,
        "source = \"hue/probe\"\n[items.temperature]\nfactor = 100\n",
    )
}

/// Changes arrive while messages flow. The thermometer is never named by a change: every one of
/// its messages must arrive, once and in order. The devices around it come, go and change, so
/// that the adapter's bookkeeping moves all the time; a message that reached the wrong device
/// would show as a value that device's topic never carried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_under_traffic_lose_and_misroute_nothing() {
    const MESSAGES: i16 = 600;

    let (port, source, _tap, harness) = lamp_and_thermometer().await;
    // The probe reads -5 degrees, the lamp 50 %; the thermometer counts upwards.
    source
        .publish("hue/status/probe/temperature", "-5", true)
        .await;
    let traffic = tokio::spawn(async move {
        let sensor = TestClient::connect(port, "sensor").await;
        for count in 1..=MESSAGES {
            sensor
                .publish(
                    "hue/status/thermometer/temperature",
                    &format!("{}", f64::from(count) / 10.0),
                    false,
                )
                .await;
            sensor.publish("hue/status/lamp/level", "50", false).await;
            sensor
                .publish("hue/status/probe/temperature", "-5", false)
                .await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let [lamp, thermometer] = <[DeviceDefinition; 2]>::try_from(two_devices()).unwrap();
    let mut renamed = probe();
    renamed.name = String::from("Probe");
    let with = |devices: &[&DeviceDefinition]| -> Vec<DeviceDefinition> {
        devices.iter().map(|device| (*device).clone()).collect()
    };
    let mut rounds = 0;
    while !traffic.is_finished() {
        // Every step frees and takes places in the adapter's tables in another order.
        let steps: [Step; 6] = [
            (with(&[&lamp, &thermometer, &probe()]), &["probe"], &[], &[]),
            (with(&[&thermometer, &probe()]), &[], &[], &["lamp"]),
            (with(&[&thermometer, &renamed]), &[], &["probe"], &[]),
            (with(&[&thermometer, &renamed, &lamp]), &["lamp"], &[], &[]),
            (with(&[&thermometer, &lamp]), &[], &[], &["probe"]),
            (with(&[&thermometer, &lamp]), &[], &["lamp"], &[]),
        ];
        for (devices, added, changed, removed) in steps {
            let update = harness
                .change_devices(&devices, added, changed, removed)
                .await;
            assert_eq!(update, DeviceUpdate::Live);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        rounds += 1;
    }
    traffic.await.expect("the traffic task");
    assert!(rounds >= 3, "only {rounds} rounds of changes under traffic");
    harness
        .wait_value(
            THERMOMETER,
            TEMPERATURE,
            MEASURED,
            &Value::I16(MESSAGES * 10),
        )
        .await;

    let log = harness.fake.attribute_log();
    let thermometer_endpoint = EndpointId::new(THERMOMETER);
    // The thermometer: 21.5 from the start, then every count, once and in order.
    let counted: Vec<Value> = log
        .iter()
        .filter(|change| {
            change.endpoint == thermometer_endpoint
                && change.cluster == TEMPERATURE
                && change.attribute == MEASURED
        })
        .map(|change| change.value.clone())
        .collect();
    let mut expected = vec![Value::I16(2150)];
    expected.extend((1..=MESSAGES).map(|count| Value::I16(count * 10)));
    assert_eq!(counted, expected);
    // Everybody else: only what its own topic carried (or no value yet).
    for change in &log {
        if change.endpoint == thermometer_endpoint || change.attribute != MEASURED {
            continue;
        }
        if change.cluster == TEMPERATURE {
            assert!(
                matches!(change.value, Value::Null | Value::I16(-500)),
                "a temperature that is not the probe's: {change:?}"
            );
        }
        if change.cluster == LEVEL_CONTROL {
            assert!(
                matches!(change.value, Value::Null | Value::U8(128)),
                "a level that is not the lamp's: {change:?}"
            );
        }
    }
    assert_eq!(harness.health(), Health::Healthy);
    harness.shutdown().await;
}
