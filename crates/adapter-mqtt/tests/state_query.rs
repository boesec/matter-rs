//! State queries against an in-process rumqttd broker: a device whose mapping names a `query`
//! is asked for its state after every connect and when a change adds it, once its source is
//! available, one device after the other. The test client plays a `Zigbee2MQTT` instance,
//! which reads a device's state when the keys are published on `<base>/<name>/get`.
//!
//! Every test has a base topic of its own: the log capture is one for the process, and the
//! topic is how a test finds its lines.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_mqtt::{DeviceDefinition, QUERY_INTERVAL};
use matter_rs_bridge::DeviceKind;
use matter_rs_engine::Value;

use support::{
    BRIDGED_DEVICE, Harness, LogCapture, MEASURED, Message, ON_OFF, Proxy, REACHABLE, TestClient,
    config, device, start_broker,
};

/// The payload of every query of these tests.
const PAYLOAD: &str = r#"{"state":""}"#;

/// How long a test listens for a query that must not come. Many query intervals; a query that
/// does come later than this is not seen, which can only let a broken adapter pass.
const QUIET: Duration = Duration::from_millis(500);

/// A plug read from the state message on `<base>/<name>`, whose source says on
/// `<base>/bridge/state` whether it runs; `asks` gives it a query on `<base>/<name>/get`.
fn plug(base: &str, name: &str, asks: bool) -> DeviceDefinition {
    let query = if asks {
        format!("query = {{ topic = \"{base}/{name}/get\", payload = '{PAYLOAD}' }}\n")
    } else {
        String::new()
    };
    device(
        name,
        DeviceKind::OnOffPlugInUnit,
        &format!(
            "source = \"{base}/{name}\"\n{query}\
             [source_availability]\n\
             topic = \"{base}/bridge/state\"\n\
             map = {{ online = true, offline = false }}\n\
             [items.on-off]\n\
             status = \"{base}/{name}\"\n\
             path = \"/state\"\n\
             map = {{ ON = true, OFF = false }}\n"
        ),
    )
}

/// A client that plays the source: it hears every query below `base` and has said that the
/// source runs (or not).
async fn source(port: u16, base: &str, online: bool) -> TestClient {
    let mut zigbee = TestClient::connect(port, base).await;
    zigbee.subscribe(&format!("{base}/+/get")).await;
    let state = if online { "online" } else { "offline" };
    zigbee
        .publish(&format!("{base}/bridge/state"), state, true)
        .await;
    zigbee
}

/// The next query the source hears.
async fn next_query(zigbee: &mut TestClient) -> Message {
    let query = zigbee
        .expect_where("a query", |message| message.topic.ends_with("/get"))
        .await;
    assert_eq!(query.text(), PAYLOAD);
    assert!(!query.retain, "a query is a message of its moment");
    query
}

/// The queries the source hears within [`QUIET`].
async fn queries_within_quiet(zigbee: &mut TestClient) -> Vec<String> {
    zigbee
        .collect(QUIET)
        .await
        .into_iter()
        .filter(|message| message.topic.ends_with("/get"))
        .map(|message| message.topic)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_device_with_a_query_is_asked_once_after_the_connect_one_after_the_other() {
    let capture = LogCapture::install();
    let port = start_broker();
    let mut zigbee = source(port, "qa", true).await;
    let names = ["a", "b", "c", "d", "e"];
    let mut devices: Vec<DeviceDefinition> =
        names.iter().map(|name| plug("qa", name, true)).collect();
    // One device in their midst has no query.
    devices.insert(2, plug("qa", "silent", false));
    let harness = Harness::start(config(port, ""), devices).await;

    let mut asked = Vec::new();
    for _ in names {
        asked.push(next_query(&mut zigbee).await.topic);
    }
    // In the order of the devices, each once.
    let expected: Vec<String> = names.iter().map(|name| format!("qa/{name}/get")).collect();
    assert_eq!(asked, expected);
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);

    // Throttled: the adapter logs every publish the moment it hands it to the client, and no
    // two queries are closer together than the interval. Measured where they are sent, so a
    // slow machine can only make the gaps longer.
    let sent: Vec<_> = capture
        .timed_lines()
        .into_iter()
        .filter(|(_, line)| line.contains("mqtt > qa/") && line.contains("/get "))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(sent.len(), names.len());
    for pair in sent.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= QUERY_INTERVAL, "two queries {gap:?} apart");
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_is_asked_once_its_source_is_available() {
    let port = start_broker();
    let mut zigbee = source(port, "qb", false).await;
    let harness = Harness::start(
        config(port, ""),
        vec![plug("qb", "a", true), plug("qb", "b", true)],
    )
    .await;
    harness.wait_health(&Health::Healthy).await;
    // Nobody would hear the question.
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);

    zigbee.publish("qb/bridge/state", "online", true).await;
    assert_eq!(next_query(&mut zigbee).await.topic, "qb/a/get");
    assert_eq!(next_query(&mut zigbee).await.topic, "qb/b/get");
    // Once per connect: the source going away and coming back asks nobody again.
    zigbee.publish("qb/bridge/state", "offline", true).await;
    zigbee.publish("qb/bridge/state", "online", true).await;
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_to_a_query_makes_a_plug_reachable() {
    let port = start_broker();
    let mut zigbee = source(port, "qc", true).await;
    let harness = Harness::start(config(port, ""), vec![plug("qc", "plug", true)]).await;

    // The plug has never reported and the source retains nothing: without the query the
    // bridge would wait until the plug is switched.
    assert_eq!(next_query(&mut zigbee).await.topic, "qc/plug/get");
    assert_eq!(harness.reachable(2), Some(Value::Bool(false)));
    // The source reads the state from the device and publishes it, as for any change.
    zigbee.publish("qc/plug", r#"{"state":"ON"}"#, false).await;
    harness
        .wait_value(2, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    assert_eq!(
        harness
            .fake
            .read(matter_rs_engine::EndpointId::new(2), ON_OFF, MEASURED),
        Some(Value::Bool(true))
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_a_reload_adds_is_asked_and_the_others_are_not_asked_again() {
    let port = start_broker();
    let mut zigbee = source(port, "qd", true).await;
    let first = vec![plug("qd", "old", true)];
    let harness = Harness::start(config(port, ""), first.clone()).await;
    assert_eq!(next_query(&mut zigbee).await.topic, "qd/old/get");

    let mut second = first;
    second.push(plug("qd", "new", true));
    second.push(plug("qd", "mute", false));
    harness
        .change_devices(&second, &["new", "mute"], &[], &[])
        .await;
    assert_eq!(next_query(&mut zigbee).await.topic, "qd/new/get");
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);

    // A device that only gets another name is renamed where it is and not asked again.
    let mut third = second;
    third[0].name = String::from("renamed");
    harness.change_devices(&third, &[], &["old"], &[]).await;
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);

    // A device whose definition changed otherwise is a new device to the adapter and is asked
    // again.
    third[0].parts[0].label = Some(String::from("Left"));
    harness.change_devices(&third, &[], &["old"], &[]).await;
    assert_eq!(next_query(&mut zigbee).await.topic, "qd/old/get");
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_device_is_asked_again_after_a_reconnect() {
    let port = start_broker();
    let proxy = Proxy::start(port).await;
    let mut zigbee = source(port, "qe", true).await;
    let harness = Harness::start(
        config(proxy.port, ""),
        vec![plug("qe", "a", true), plug("qe", "b", true)],
    )
    .await;
    assert_eq!(next_query(&mut zigbee).await.topic, "qe/a/get");
    assert_eq!(next_query(&mut zigbee).await.topic, "qe/b/get");

    proxy.cut();
    harness.wait_degraded().await;
    proxy.restore();
    assert_eq!(next_query(&mut zigbee).await.topic, "qe/a/get");
    assert_eq!(next_query(&mut zigbee).await.topic, "qe/b/get");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instance_stops_asking_when_its_queries_cost_it_the_connection() {
    let capture = LogCapture::install();
    let port = start_broker();
    // The proxy plays a broker that closes the connection of a client whose publish its
    // access rules refuse: the connection ends right after the query, twice in a row.
    let proxy = Proxy::start(port).await;
    let mut zigbee = source(port, "qf", true).await;
    let harness = Harness::start(config(proxy.port, ""), vec![plug("qf", "plug", true)]).await;
    for _ in 0..2 {
        assert_eq!(next_query(&mut zigbee).await.topic, "qf/plug/get");
        proxy.cut();
        harness.wait_degraded().await;
        proxy.restore();
        harness.wait_health(&Health::Healthy).await;
    }
    // Connected again, and nothing is asked any more.
    assert_eq!(queries_within_quiet(&mut zigbee).await, [""; 0]);

    // The device is bridged as before: its next report makes it reachable.
    let deadline = std::time::Instant::now() + support::WAIT;
    while harness.reachable(2) != Some(Value::Bool(true)) {
        assert!(std::time::Instant::now() < deadline, "the plug is bridged");
        zigbee.publish("qf/plug", r#"{"state":"ON"}"#, false).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Further losses say nothing more about the queries: one line for the instance's run.
    proxy.cut();
    harness.wait_degraded().await;
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;
    let address = format!("127.0.0.1:{}", proxy.port);
    let warnings: Vec<String> = capture
        .lines()
        .into_iter()
        .filter(|line| line.contains(&address) && line.contains("right after a state query"))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].starts_with("WARN"), "{}", warnings[0]);
    harness.shutdown().await;
}
