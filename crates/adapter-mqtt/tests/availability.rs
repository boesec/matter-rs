//! Availability topics against an in-process rumqttd broker: a source adapter that is no
//! mqtt-smarthome instance says on a topic of its own whether it runs, and whether each of its
//! devices is there. The test client plays a `Zigbee2MQTT` instance with the base topic `z2m`.
//!
//! Reachable means: the broker connection is up, the source is available and, when the mapping
//! names one, the device's own availability topic says so.

mod support;

use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_mqtt::DeviceDefinition;
use matter_rs_bridge::DeviceKind;
use matter_rs_engine::Value;
use serde_json::json;

use support::{
    BRIDGED_DEVICE, Harness, MEASURED, ON_OFF, Proxy, REACHABLE, TestClient, config, device,
    start_broker,
};

/// The endpoints of the first three devices.
const FIRST: u16 = 2;
const SECOND: u16 = 3;
const THIRD: u16 = 4;

const SOURCE: &str = "[source_availability]\n\
                      topic = \"z2m/bridge/state\"\n\
                      path = \"/state\"\n\
                      map = { online = true, offline = false }\n";

/// A plug read from `z2m/<name>` (a JSON object with `state`), whose source says on
/// `z2m/bridge/state` whether it runs; `own` adds the device's own availability topic.
fn plug(name: &str, own: bool) -> DeviceDefinition {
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
    device(name, DeviceKind::OnOffPlugInUnit, &mapping)
}

async fn wait_reachable(harness: &Harness, endpoint: u16, reachable: bool) {
    harness
        .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(reachable))
        .await;
}

/// Publishes a state for the plug and waits until the bridge serves it. Messages of one
/// client arrive in order, so everything the client published before has been handled then.
async fn settle(source: &TestClient, harness: &Harness, name: &str, endpoint: u16, on: bool) {
    let state = if on { "ON" } else { "OFF" };
    source
        .publish(
            &format!("z2m/{name}"),
            &format!(r#"{{"state":"{state}"}}"#),
            true,
        )
        .await;
    harness
        .wait_value(endpoint, ON_OFF, MEASURED, &Value::Bool(on))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_source_availability_topic_replaces_connected() {
    let capture = support::LogCapture::install();
    let port = start_broker();
    let source = TestClient::connect(port, "z2m").await;
    // The mqtt-smarthome item is not what this device looks at any more.
    source.publish("z2m/connected", "2", true).await;
    let harness = Harness::start(config(port, ""), vec![plug("plug", false)]).await;
    harness.wait_health(&Health::Healthy).await;

    // Valued, but the availability topic has not spoken: unknown, so unreachable.
    settle(&source, &harness, "plug", FIRST, true).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));

    // The plain form.
    source.publish("z2m/bridge/state", "online", true).await;
    wait_reachable(&harness, FIRST, true).await;
    source.publish("z2m/bridge/state", "offline", true).await;
    wait_reachable(&harness, FIRST, false).await;
    // The JSON form, read through `path`.
    source
        .publish("z2m/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, true).await;

    // Payloads the map does not list leave the state as it is: here available.
    for unknown in [
        "restarting",
        r#"{"state":"starting"}"#,
        r#"{"other":1}"#,
        "",
    ] {
        source.publish("z2m/bridge/state", unknown, false).await;
    }
    settle(&source, &harness, "plug", FIRST, false).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(true)));

    source
        .publish("z2m/bridge/state", r#"{"state":"offline"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, false).await;
    // ... and here unavailable.
    for unknown in ["restarting", r#"{"state":"starting"}"#, "2"] {
        source.publish("z2m/bridge/state", unknown, false).await;
    }
    settle(&source, &harness, "plug", FIRST, true).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));

    // The bridge's own item follows.
    source.publish("z2m/bridge/state", "online", true).await;
    wait_reachable(&harness, FIRST, true).await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher
        .subscribe("matter/status/devices/plug/reachable")
        .await;
    let reachable = watcher.expect("matter/status/devices/plug/reachable").await;
    assert_eq!(reachable.val(), json!(true));

    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.starts_with("DEBUG")
            && line.contains("z2m/bridge/state")
            && line.contains("not in the availability map")),
        "an unknown payload is logged at debug: {lines:#?}"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_availability_counts_per_device() {
    let port = start_broker();
    let source = TestClient::connect(port, "z2m").await;
    let other = device(
        "other",
        DeviceKind::OnOffPlugInUnit,
        "source = \"hue/other\"\n",
    );
    let harness = Harness::start(
        config(port, ""),
        vec![plug("left", true), plug("right", true), other],
    )
    .await;
    harness.wait_health(&Health::Healthy).await;
    source.publish("hue/connected", "2", true).await;
    source
        .publish("hue/status/other/on_off", "true", true)
        .await;
    wait_reachable(&harness, THIRD, true).await;

    // The source runs and `left` is there; `right` has not been heard of.
    source.publish("z2m/bridge/state", "online", true).await;
    source
        .publish("z2m/left/availability", r#"{"state":"online"}"#, true)
        .await;
    settle(&source, &harness, "left", FIRST, true).await;
    settle(&source, &harness, "right", SECOND, true).await;
    wait_reachable(&harness, FIRST, true).await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(false)));

    // The plain form on the device's topic.
    source
        .publish("z2m/right/availability", "online", true)
        .await;
    wait_reachable(&harness, SECOND, true).await;

    // One device goes: only that one is unreachable.
    source
        .publish("z2m/left/availability", r#"{"state":"offline"}"#, true)
        .await;
    wait_reachable(&harness, FIRST, false).await;
    settle(&source, &harness, "right", SECOND, false).await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(true)));
    assert_eq!(harness.reachable(THIRD), Some(Value::Bool(true)));

    // An unknown payload on a device's topic keeps that device's state.
    source
        .publish("z2m/right/availability", "asleep", false)
        .await;
    settle(&source, &harness, "right", SECOND, true).await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(true)));

    // The source goes: every device of it is unreachable, whatever its own topic said. A
    // device of another source is not affected.
    source.publish("z2m/bridge/state", "offline", true).await;
    wait_reachable(&harness, SECOND, false).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));
    assert_eq!(harness.reachable(THIRD), Some(Value::Bool(true)));

    // The source is back: the devices are what their own topics said last.
    source.publish("z2m/bridge/state", "online", true).await;
    wait_reachable(&harness, SECOND, true).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));
    source
        .publish("z2m/left/availability", "online", true)
        .await;
    wait_reachable(&harness, FIRST, true).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_availability_topic_works_with_the_connected_default() {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    source.publish("hue/status/plug/on_off", "on", true).await;
    let plug = device(
        "plug",
        DeviceKind::OnOffPlugInUnit,
        "source = \"hue/plug\"\n\
         [availability]\n\
         topic = \"hue/plug/alive\"\n\
         map = { yes = true, no = false }\n",
    );
    let harness = Harness::start(config(port, ""), vec![plug]).await;
    harness.wait_health(&Health::Healthy).await;
    harness
        .wait_value(FIRST, ON_OFF, MEASURED, &Value::Bool(true))
        .await;
    // Connected and valued, but the device's topic has not spoken.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(harness.reachable(FIRST), Some(Value::Bool(false)));
    // Without a `path` the mqtt-smarthome object form is read.
    source
        .publish("hue/plug/alive", r#"{"val": "yes", "ts": 1}"#, true)
        .await;
    wait_reachable(&harness, FIRST, true).await;
    // The source's `connected` item still counts.
    source.publish("hue/connected", "1", true).await;
    wait_reachable(&harness, FIRST, false).await;
    source.publish("hue/connected", "2", true).await;
    wait_reachable(&harness, FIRST, true).await;
    source.publish("hue/plug/alive", "no", true).await;
    wait_reachable(&harness, FIRST, false).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn availability_is_unknown_while_the_broker_is_away() {
    let broker = start_broker();
    let proxy = Proxy::start(broker).await;
    let source = TestClient::connect(broker, "z2m").await;
    source.publish("z2m/bridge/state", "online", true).await;
    source
        .publish("z2m/plug/availability", "online", true)
        .await;
    source.publish("z2m/plug", r#"{"state":"ON"}"#, true).await;
    source.publish("hue/connected", "2", true).await;
    source
        .publish("hue/status/other/on_off", "true", true)
        .await;
    let other = device(
        "other",
        DeviceKind::OnOffPlugInUnit,
        "source = \"hue/other\"\n",
    );
    let harness = Harness::start(config(proxy.port, ""), vec![plug("plug", true), other]).await;
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, FIRST, true).await;
    wait_reachable(&harness, SECOND, true).await;

    // Without the broker nothing is known about the availability topics: unreachable. The
    // device on the `connected` default keeps its state, as before.
    proxy.cut();
    harness.wait_degraded().await;
    wait_reachable(&harness, FIRST, false).await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(true)));

    // The broker is back and delivers the retained topics again.
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;
    wait_reachable(&harness, FIRST, true).await;
    assert_eq!(harness.reachable(SECOND), Some(Value::Bool(true)));
    harness.shutdown().await;
}
