//! When a device counts as reachable before its source has reported everything, against an
//! in-process rumqttd broker. The test client plays a `Zigbee2MQTT` instance with the base
//! topic `z2m`, which does not retain the state of its devices.
//!
//! A device is reachable once its source is available and none of its required values is
//! awaited. A value that may be null is never awaited; one that may not is awaited until the
//! source has reported it, in this run of the bridge or in an earlier one.

#![cfg(feature = "role-bridge")]

mod support;

use std::sync::Arc;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_mqtt::DeviceDefinition;
use matter_rs_bridge::DeviceKind;
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{EndpointId, MemoryStorage, Value};

use support::{
    BRIDGED_DEVICE, Harness, MEASURED, ON_OFF, REACHABLE, TEMPERATURE, TestClient, config, device,
    start_broker,
};

/// The endpoints of the first two devices.
const FIRST: u16 = 2;
const SECOND: u16 = 3;

const SOURCE: &str = "[source_availability]\n\
                      topic = \"z2m/bridge/state\"\n\
                      map = { online = true, offline = false }\n";

/// A plug read from the state message on `z2m/<name>`.
fn plug(name: &str) -> DeviceDefinition {
    device(
        name,
        DeviceKind::OnOffPlugInUnit,
        &format!(
            "source = \"z2m/{name}\"\n{SOURCE}\
             [items.on-off]\n\
             status = \"z2m/{name}\"\n\
             path = \"/state\"\n\
             map = {{ ON = true, OFF = false }}\n"
        ),
    )
}

/// A temperature sensor read from the state message on `z2m/<name>`, with its own
/// availability topic.
fn thermometer(name: &str) -> DeviceDefinition {
    device(
        name,
        DeviceKind::TemperatureSensor,
        &format!(
            "source = \"z2m/{name}\"\n{SOURCE}\
             [availability]\n\
             topic = \"z2m/{name}/availability\"\n\
             map = {{ online = true, offline = false }}\n\
             [items.temperature]\n\
             status = \"z2m/{name}\"\n\
             path = \"/temperature\"\n\
             factor = 100\n"
        ),
    )
}

async fn wait_reachable(harness: &Harness, endpoint: u16, reachable: bool) {
    harness
        .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(reachable))
        .await;
}

/// Publishes a state message that is not retained until the device is reachable. The adapter
/// subscribes a moment after it has connected, and a message from before that is lost, as it
/// is for the real bridge.
async fn report_until_reachable(
    zigbee: &TestClient,
    harness: &Harness,
    endpoint: u16,
    topic: &str,
    state: &str,
) {
    let deadline = std::time::Instant::now() + support::WAIT;
    while harness.reachable(endpoint) != Some(Value::Bool(true)) {
        assert!(
            std::time::Instant::now() < deadline,
            "endpoint {endpoint} is not reachable after a state on {topic}"
        );
        zigbee.publish(topic, state, false).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn on_off(harness: &Harness, endpoint: u16) -> Option<Value> {
    harness
        .fake
        .read(EndpointId::new(endpoint), ON_OFF, MEASURED)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sensor_that_is_online_is_reachable_at_once_with_a_null_value() {
    let port = start_broker();
    let zigbee = TestClient::connect(port, "z2m").await;
    zigbee.publish("z2m/bridge/state", "online", true).await;
    zigbee
        .publish("z2m/thermometer/availability", "online", true)
        .await;
    let harness = Harness::start(config(port, ""), vec![thermometer("thermometer")]).await;
    harness.wait_health(&Health::Healthy).await;

    // No state message was ever published: the sensor is there, its value is not known.
    wait_reachable(&harness, FIRST, true).await;
    assert_eq!(
        harness
            .fake
            .read(EndpointId::new(FIRST), TEMPERATURE, MEASURED),
        Some(Value::Null)
    );

    zigbee
        .publish("z2m/thermometer", r#"{"temperature":21.5}"#, false)
        .await;
    harness
        .wait_value(FIRST, TEMPERATURE, MEASURED, &Value::I16(2150))
        .await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(true)));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plug_that_was_never_seen_stays_unreachable_until_its_first_state() {
    let port = start_broker();
    let zigbee = TestClient::connect(port, "z2m").await;
    zigbee.publish("z2m/bridge/state", "online", true).await;
    zigbee
        .publish("z2m/thermometer/availability", "online", true)
        .await;
    let harness = Harness::start(
        config(port, ""),
        vec![plug("plug"), thermometer("thermometer")],
    )
    .await;
    harness.wait_health(&Health::Healthy).await;

    // The sensor is reachable: the source was heard, and with it the plug was judged, which
    // comes first among the devices of the source.
    wait_reachable(&harness, SECOND, true).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));
    // A message that does not carry the plug's state changes nothing.
    zigbee
        .publish("z2m/plug", r#"{"linkquality":90}"#, false)
        .await;
    zigbee
        .publish("z2m/thermometer", r#"{"temperature":20}"#, false)
        .await;
    harness
        .wait_value(SECOND, TEMPERATURE, MEASURED, &Value::I16(2000))
        .await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));

    zigbee.publish("z2m/plug", r#"{"state":"ON"}"#, false).await;
    wait_reachable(&harness, FIRST, true).await;
    assert_eq!(on_off(&harness, FIRST), Some(Value::Bool(true)));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plug_is_reachable_after_a_restart_with_the_state_it_reported_before() {
    let port = start_broker();
    let zigbee = TestClient::connect(port, "z2m").await;
    zigbee.publish("z2m/bridge/state", "online", true).await;
    let storage = Arc::new(MemoryStorage::new());

    let first = Harness::start_stored(
        FakeEngine::new(),
        Arc::clone(&storage),
        config(port, ""),
        vec![plug("plug")],
    )
    .await;
    first.wait_health(&Health::Healthy).await;
    // Not retained: a bridge that starts later does not get it from the broker.
    report_until_reachable(&zigbee, &first, FIRST, "z2m/plug", r#"{"state":"ON"}"#).await;
    first.shutdown().await;

    let second = Harness::start_stored(
        FakeEngine::new(),
        Arc::clone(&storage),
        config(port, ""),
        vec![plug("plug")],
    )
    .await;
    second.wait_health(&Health::Healthy).await;
    // Reachable as soon as the source is heard, with what the plug said last.
    wait_reachable(&second, FIRST, true).await;
    assert_eq!(on_off(&second, FIRST), Some(Value::Bool(true)));

    // A report replaces the remembered state.
    zigbee
        .publish("z2m/plug", r#"{"state":"OFF"}"#, false)
        .await;
    second
        .wait_value(FIRST, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    assert_eq!(second.reachable(FIRST), Some(Value::Bool(true)));
    second.shutdown().await;

    // And the next start has the newer state.
    let third = Harness::start_stored(
        FakeEngine::new(),
        storage,
        config(port, ""),
        vec![plug("plug")],
    )
    .await;
    wait_reachable(&third, FIRST, true).await;
    assert_eq!(on_off(&third, FIRST), Some(Value::Bool(false)));
    third.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plug_whose_kind_changed_does_not_inherit_the_old_state() {
    let port = start_broker();
    let zigbee = TestClient::connect(port, "z2m").await;
    zigbee.publish("z2m/bridge/state", "online", true).await;
    zigbee
        .publish("z2m/thermometer/availability", "online", true)
        .await;
    let storage = Arc::new(MemoryStorage::new());

    let first = Harness::start_stored(
        FakeEngine::new(),
        Arc::clone(&storage),
        config(port, ""),
        vec![plug("device")],
    )
    .await;
    report_until_reachable(&zigbee, &first, FIRST, "z2m/device", r#"{"state":"ON"}"#).await;
    first.shutdown().await;

    // The same id is a light now.
    let mut light = plug("device");
    light.parts[0].kind = DeviceKind::OnOffLight;
    let second = Harness::start_stored(
        FakeEngine::new(),
        storage,
        config(port, ""),
        vec![light, thermometer("thermometer")],
    )
    .await;
    wait_reachable(&second, SECOND, true).await;
    assert_eq!(second.reachable(FIRST), Some(Value::Bool(false)));
    second.shutdown().await;
}
