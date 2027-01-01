//! The devices a controller commissioned on the broker, against an in-process rumqttd
//! broker: what is published and when, `set` messages, the clean-up of what an earlier run
//! left, and the Home Assistant discovery messages.
//!
//! The host of the adapter is played by the test: it fills the hub of the adapter contract
//! as a controller does and remembers what it is asked for.

#![cfg(feature = "role-controller")]

mod support;

use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_api::controlled::{
    ControlRequest, ControlledDevice, ControlledHub, Measured, Reading, ReadingChange, SetError,
    UpdateAvailability, ValueChange,
};
use matter_rs_adapter_mqtt::discovery;
use matter_rs_bridge::{Attribute, DeviceEvent, DeviceKind};
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, NodeId, Value};
use serde_json::{Value as Json, json};

use support::controlled::{
    Host, device, firmware, found, measured, measuring_plug, running, values,
};
use support::{
    Harness, LogCapture, MEASURED, Message, Proxy, TEMPERATURE, TestClient, config, start_broker,
    two_devices,
};

const HALL: NodeId = NodeId::new(7);
const LAMP: EndpointId = EndpointId::new(1);
const BUTTON: EndpointId = EndpointId::new(2);

/// A dimmable light on endpoint 1 and a button on endpoint 2.
fn hall(topic: &str) -> ControlledDevice {
    device(
        7,
        "Hall",
        topic,
        &[DeviceKind::DimmableLight, DeviceKind::GenericSwitch],
    )
}

/// A hub whose host has loaded the hall, unreachable, with the lamp off.
fn hub_with_hall() -> (Arc<ControlledHub>, Arc<Host>) {
    let hub = ControlledHub::new();
    let host = Host::new();
    hub.set_host(Some(host.clone()));
    hub.put(
        hall("hall"),
        false,
        values(&[(1, Attribute::OnOff, Value::Bool(false))]),
    );
    hub.set_ready();
    (hub, host)
}

fn change(endpoint: EndpointId, attribute: Attribute, value: Option<Value>) -> ValueChange {
    ValueChange {
        endpoint,
        attribute,
        value,
    }
}

/// What a broker holds below `filter`, as a client sees it that subscribes now. The
/// broker sends what it holds right behind the subscription; a message the client sends
/// itself afterwards marks the end.
async fn retained(port: u16, id: &str, filter: &str) -> Vec<(String, String)> {
    let mut client = TestClient::connect(port, id).await;
    let end = format!("end-of-retained/{id}");
    client.subscribe(&end).await;
    client.subscribe(filter).await;
    client.publish(&end, "end", false).await;
    let mut held = Vec::new();
    loop {
        let message = client
            .expect_where("the end of the retained messages", |_| true)
            .await;
        if message.topic == end {
            break;
        }
        if message.retain {
            held.push((message.topic.clone(), message.text()));
        }
    }
    held.sort();
    held
}

/// Waits until what the broker holds below `filter` satisfies `accept`, and returns it.
async fn wait_held(
    port: u16,
    filter: &str,
    accept: impl Fn(&[(String, String)]) -> bool,
) -> Vec<(String, String)> {
    let deadline = std::time::Instant::now() + support::WAIT;
    let mut attempt = 0;
    loop {
        let held = retained(port, &format!("held-{attempt}"), filter).await;
        if accept(&held) {
            return held;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the broker holds below {filter}: {held:#?}"
        );
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the broker holds exactly these topics below `filter`.
async fn wait_retained(port: u16, filter: &str, topics: &[&str]) {
    let mut wanted: Vec<&str> = topics.to_vec();
    wanted.sort_unstable();
    wait_held(port, filter, |held| {
        held.iter()
            .map(|(topic, _)| topic.as_str())
            .eq(wanted.iter().copied())
    })
    .await;
}

fn is_deletion(message: &Message) -> bool {
    message.payload.is_empty()
}

/// The lines the capture holds above debug.
fn loud_lines(capture: &LogCapture) -> Vec<String> {
    capture
        .lines()
        .into_iter()
        .filter(|line| !line.starts_with("DEBUG") && !line.starts_with("TRACE"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_is_published_and_follows_its_device() {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/#").await;
    let started = matter_rs_adapter_mqtt::instance::now_millis();
    let (hub, _host) = hub_with_hall();
    let harness = Harness::start_controlling(config(port, ""), two_devices(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;

    // What was known at the start is published as it is: not reachable, with the time of
    // the start.
    let on_off = watcher.expect("matter/status/nodes/hall/1/on_off").await;
    assert_eq!(on_off.val(), json!(false));
    let stamp = on_off.json();
    assert!(stamp["ts"].as_u64().is_some_and(|ts| ts >= started));
    assert_eq!(stamp["ts"], stamp["lc"]);
    let reachable = watcher.expect("matter/status/nodes/hall/reachable").await;
    assert_eq!(reachable.val(), json!(false));

    // The device answers and reports.
    hub.reachable(HALL, true);
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/reachable")
            .await
            .val(),
        json!(true)
    );
    hub.values(
        HALL,
        vec![
            change(LAMP, Attribute::OnOff, Some(Value::Bool(true))),
            change(LAMP, Attribute::CurrentLevel, Some(Value::Null)),
        ],
    );
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/1/on_off")
            .await
            .val(),
        json!(true)
    );
    // A null the device reported is null.
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/1/level")
            .await
            .val(),
        Json::Null
    );
    hub.values(
        HALL,
        vec![change(LAMP, Attribute::CurrentLevel, Some(Value::U8(128)))],
    );
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/1/level")
            .await
            .val(),
        json!(128)
    );

    // A press of the button is an action, which nobody retains.
    hub.event(
        HALL,
        BUTTON,
        DeviceEvent::MultiPressComplete {
            previous_position: 1,
            count: 2,
        },
    );
    let action = watcher.expect("matter/status/nodes/hall/2/action").await;
    assert_eq!(action.val(), json!("multi-press-2"));
    assert!(!action.retain);

    // The broker holds the node's items, and the instance's `info` names no node.
    let held = retained(port, "late", "matter/#").await;
    let topics: Vec<&str> = held
        .iter()
        .map(|(topic, _)| topic.as_str())
        .filter(|topic| topic.contains("/nodes/"))
        .collect();
    assert_eq!(
        topics,
        [
            "matter/status/nodes/hall/1/level",
            "matter/status/nodes/hall/1/on_off",
            "matter/status/nodes/hall/reachable",
        ]
    );
    let info = held
        .iter()
        .find(|(topic, _)| topic == "matter/info")
        .expect("the instance publishes its info");
    assert!(!info.1.contains("hall"), "{}", info.1);

    // The configured devices of the same instance work as ever.
    source
        .publish("hue/status/thermometer/temperature", "20", true)
        .await;
    harness
        .wait_value(3, TEMPERATURE, MEASURED, &Value::I16(2000))
        .await;

    // The device stops answering.
    hub.reachable(HALL, false);
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/reachable")
            .await
            .val(),
        json!(false)
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_payloads_carry_the_value_alone() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/nodes/#").await;
    let (hub, _host) = hub_with_hall();
    let harness = Harness::start_controlling(
        config(port, "json_payloads = false\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;
    harness.wait_health(&Health::Healthy).await;
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/1/on_off")
            .await
            .text(),
        "false"
    );
    hub.event(HALL, BUTTON, DeviceEvent::LongPress { position: 1 });
    assert_eq!(
        watcher
            .expect("matter/status/nodes/hall/2/action")
            .await
            .text(),
        "long-press"
    );
    harness.shutdown().await;
}

fn invoke(command: u32) -> ControlRequest {
    ControlRequest::Invoke {
        endpoint: LAMP,
        cluster: ClusterId::new(0x0006),
        command: CommandId::new(command),
        fields: Value::Null,
    }
}

/// Waits until the host was asked `count` times.
async fn wait_asked(harness: &Harness, host: &Arc<Host>, count: usize) {
    let host = Arc::clone(host);
    harness.wait_for(move || host.asked().len() >= count).await;
}

/// Waits for a line above debug that contains every one of `parts`.
async fn wait_warning(harness: &Harness, capture: &'static LogCapture, parts: &[&str]) -> String {
    let parts: Vec<String> = parts.iter().map(ToString::to_string).collect();
    let found = {
        let parts = parts.clone();
        move || {
            loud_lines(capture).into_iter().find(|line| {
                line.starts_with("WARN") && parts.iter().all(|part| line.contains(part))
            })
        }
    };
    harness
        .wait_for({
            let found = found.clone();
            move || found().is_some()
        })
        .await;
    found().unwrap_or_else(|| {
        panic!(
            "no warning with {parts:?}; the log has {:#?}",
            loud_lines(capture)
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_reaches_the_device_and_is_never_echoed() {
    let capture = LogCapture::install();
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("sets/status/nodes/#").await;
    let sender = TestClient::connect(port, "sender").await;
    let (hub, host) = hub_with_hall();
    // A retained `set` of long ago waits on the broker.
    sender
        .publish(
            "sets/set/nodes/hall/1/on_off",
            r#"{"val": true, "note": "kept-since-long-ago"}"#,
            true,
        )
        .await;
    let harness =
        Harness::start_controlling(config(port, "name = \"sets\"\n"), Vec::new(), hub.clone())
            .await;
    harness.wait_health(&Health::Healthy).await;
    watcher.expect("sets/status/nodes/hall/1/on_off").await;
    watcher.expect("sets/status/nodes/hall/reachable").await;

    // Plain and as an object; the sets of a node reach the host in their order.
    sender
        .publish("sets/set/nodes/hall/1/on_off", "true", false)
        .await;
    sender
        .publish("sets/set/nodes/hall/1/on_off", r#"{"val": false}"#, false)
        .await;
    sender
        .publish("sets/set/nodes/hall/1/level", "173", false)
        .await;
    wait_asked(&harness, &host, 3).await;
    let asked = host.asked();
    // The retained set was not carried out: the first request is the live one. It is
    // worth a warning, which names the topic and never the payload.
    let line = wait_warning(
        &harness,
        capture,
        &["sets/set/nodes/hall/1/on_off", "ignored the retained set"],
    )
    .await;
    assert!(line.starts_with("WARN"), "{line}");
    assert!(!line.contains("kept-since-long-ago"), "{line}");
    assert_eq!(asked[0], (HALL, vec![invoke(0x01)]));
    assert_eq!(asked[1], (HALL, vec![invoke(0x00)]));
    assert_eq!(asked[2].0, HALL);
    assert!(matches!(
        &asked[2].1[..],
        [ControlRequest::Invoke { cluster, .. }] if *cluster == ClusterId::new(0x0008)
    ));
    // Nothing is published for a set: the value comes back when the device reports it.
    let echoed = watcher.collect(Duration::from_millis(300)).await;
    assert_eq!(echoed, []);

    // The device refuses: a warning with the topic and the reason, and still no echo.
    host.answer(Some(SetError::Refused(0x81)));
    sender
        .publish("sets/set/nodes/hall/1/level", "174", false)
        .await;
    let line = wait_warning(
        &harness,
        capture,
        &["sets/set/nodes/hall/1/level", "refused with status 0x81"],
    )
    .await;
    assert!(!line.contains("174"), "{line}");
    host.answer(Some(SetError::Unreachable));
    sender
        .publish("sets/set/nodes/hall/1/on_off", "true", false)
        .await;
    wait_warning(
        &harness,
        capture,
        &["sets/set/nodes/hall/1/on_off", "cannot be reached"],
    )
    .await;
    host.answer(None);
    let asked = host.asked().len();

    // What is no value of the item, no item of the part, no part, no node.
    for (topic, payload, reason) in [
        ("sets/set/nodes/hall/1/level", "9173", "not within 1 to 254"),
        (
            "sets/set/nodes/hall/1/on_off",
            "perhaps-9173",
            "not a boolean",
        ),
        ("sets/set/nodes/hall/1/colour", "9173", "no such item"),
        (
            "sets/set/nodes/hall/9/on_off",
            "true",
            "no part on this endpoint",
        ),
        (
            "sets/set/nodes/cellar/1/on_off",
            "true",
            "no node has this topic name",
        ),
        (
            "sets/set/nodes/hall/on_off",
            "true",
            "<node>/<endpoint>/<item>",
        ),
    ] {
        sender.publish(topic, payload, false).await;
        wait_warning(&harness, capture, &[topic, reason]).await;
    }

    // A node the operator made read-only.
    let mut read_only = hall("hall");
    read_only.set_allowed = false;
    hub.put(
        read_only,
        false,
        values(&[(1, Attribute::OnOff, Value::Bool(false))]),
    );
    sender
        .publish("sets/set/nodes/hall/1/on_off", "true", false)
        .await;
    wait_warning(
        &harness,
        capture,
        &["sets/set/nodes/hall/1/on_off", "read-only"],
    )
    .await;
    assert_eq!(
        host.asked().len(),
        asked,
        "nothing of this reached the host"
    );
    assert_eq!(watcher.collect(Duration::from_millis(200)).await, []);

    // No value of a set is in the log above debug.
    for line in loud_lines(capture) {
        if line.contains("sets/") {
            assert!(!line.contains("173"), "{line}");
        }
    }
    harness.shutdown().await;
}

/// A `level` set while the lamp is off asks the device to switch on with that level; what
/// the lamp then reports is published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_level_set_while_the_lamp_is_off_switches_it_on() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("on/status/nodes/#").await;
    let sender = TestClient::connect(port, "sender").await;
    let (hub, host) = hub_with_hall();
    let harness =
        Harness::start_controlling(config(port, "name = \"on\"\n"), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    assert_eq!(
        watcher.expect("on/status/nodes/hall/1/on_off").await.val(),
        json!(false)
    );

    sender
        .publish("on/set/nodes/hall/1/level", "77", false)
        .await;
    wait_asked(&harness, &host, 1).await;
    // MoveToLevelWithOnOff (0x04) with the level, and no command besides it.
    let asked = host.asked();
    assert_eq!(asked.len(), 1);
    let [
        ControlRequest::Invoke {
            cluster,
            command,
            fields: Value::Struct(fields),
            ..
        },
    ] = &asked[0].1[..]
    else {
        panic!("one command: {asked:#?}");
    };
    assert_eq!(
        (*cluster, *command),
        (ClusterId::new(0x0008), CommandId::new(0x04))
    );
    assert_eq!(fields[0], (0, Value::U8(77)));

    // The lamp takes it and reports both.
    hub.values(
        HALL,
        vec![
            change(LAMP, Attribute::OnOff, Some(Value::Bool(true))),
            change(LAMP, Attribute::CurrentLevel, Some(Value::U8(77))),
        ],
    );
    assert_eq!(
        watcher.expect("on/status/nodes/hall/1/on_off").await.val(),
        json!(true)
    );
    assert_eq!(
        watcher.expect("on/status/nodes/hall/1/level").await.val(),
        json!(77)
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_hiding_and_removing_a_node_delete_its_items() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/nodes/#").await;
    let (hub, host) = hub_with_hall();
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(
        port,
        "matter/status/nodes/#",
        &[
            "matter/status/nodes/hall/reachable",
            "matter/status/nodes/hall/1/on_off",
        ],
    )
    .await;
    let lamp_off = || values(&[(1, Attribute::OnOff, Value::Bool(false))]);

    // Renamed: the items move.
    hub.put(hall("flur"), false, lamp_off());
    let gone = watcher
        .expect_where("the deletion of an old item", is_deletion)
        .await;
    assert!(gone.topic.starts_with("matter/status/nodes/hall/"));
    wait_retained(
        port,
        "matter/status/nodes/#",
        &[
            "matter/status/nodes/flur/reachable",
            "matter/status/nodes/flur/1/on_off",
        ],
    )
    .await;

    // Not mirrored any more: the items go, and a set finds no node.
    let mut hidden = hall("flur");
    hidden.mirrored = false;
    hub.put(hidden, false, lamp_off());
    wait_retained(port, "matter/status/nodes/#", &[]).await;
    let sender = TestClient::connect(port, "sender").await;
    sender
        .publish("matter/set/nodes/flur/1/on_off", "true", false)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(host.asked(), []);

    // Mirrored again, then removed from the controller.
    hub.put(hall("flur"), true, lamp_off());
    wait_retained(
        port,
        "matter/status/nodes/#",
        &[
            "matter/status/nodes/flur/reachable",
            "matter/status/nodes/flur/1/on_off",
        ],
    )
    .await;
    hub.remove(HALL);
    wait_retained(port, "matter/status/nodes/#", &[]).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_earlier_run_left_is_deleted_once_the_nodes_are_loaded() {
    let port = start_broker();
    let earlier = TestClient::connect(port, "earlier").await;
    let leftovers = [
        "matter/status/nodes/gone/reachable",
        "matter/status/nodes/gone/1/on_off",
        "matter/status/nodes/hall/3/temperature",
        "homeassistant/device/matter-rs_matter_node_99/config",
        // The instance's own device, of a run that told of updates of the service.
        "homeassistant/device/matter-rs_matter_service/config",
    ];
    let foreign = [
        "matter/status/devices/lamp/reachable",
        "matter/status/nodesx/a/reachable",
        "other/status/nodes/gone/reachable",
        "homeassistant/device/matter-rs_zigbee_node_99/config",
        "homeassistant/device/matter-rs_matter_node_node_99/config",
        "homeassistant/device/matter_node_99/config",
        "homeassistant/light/matter-rs_matter_node_99/config",
    ];
    for topic in leftovers.iter().chain(&foreign) {
        earlier.publish(topic, "{\"val\": true}", true).await;
    }
    // Something on the broker's side of the node's own topics that is not retained says
    // nothing.
    let hub = ControlledHub::new();
    let host = Host::new();
    hub.set_host(Some(host.clone()));
    hub.put(
        hall("hall"),
        false,
        values(&[(1, Attribute::OnOff, Value::Bool(false))]),
    );
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;

    // Until the host has loaded its nodes nothing is deleted: a node that is not there
    // yet may only be late.
    let own = [
        "matter/status/nodes/hall/reachable",
        "matter/status/nodes/hall/1/on_off",
    ];
    let mut before: Vec<&str> = leftovers[..3].iter().chain(&own).copied().collect();
    before.sort_unstable();
    wait_retained(port, "matter/status/nodes/#", &before).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    wait_retained(port, "matter/status/nodes/#", &before).await;

    hub.set_ready();
    wait_retained(port, "matter/status/nodes/#", &own).await;
    wait_retained(
        port,
        "homeassistant/#",
        &[
            "homeassistant/device/matter-rs_zigbee_node_99/config",
            "homeassistant/device/matter-rs_matter_node_node_99/config",
            "homeassistant/device/matter_node_99/config",
            "homeassistant/light/matter-rs_matter_node_99/config",
        ],
    )
    .await;
    // Nothing outside the node's own topics was touched.
    for topic in foreign {
        let held = retained(port, "check", topic).await;
        assert_eq!(held.len(), 1, "{topic}");
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_removed_while_the_broker_was_away_is_deleted_at_the_next_connect() {
    let broker = start_broker();
    let proxy = Proxy::start(broker).await;
    let (hub, _host) = hub_with_hall();
    hub.put(
        device(8, "Cellar", "cellar", &[DeviceKind::OnOffLight]),
        true,
        values(&[(1, Attribute::OnOff, Value::Bool(true))]),
    );
    let harness = Harness::start_controlling(config(proxy.port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    let cellar = [
        "matter/status/nodes/cellar/reachable",
        "matter/status/nodes/cellar/1/on_off",
    ];
    let mut both = vec![
        "matter/status/nodes/hall/reachable",
        "matter/status/nodes/hall/1/on_off",
    ];
    both.extend(cellar);
    wait_retained(broker, "matter/status/nodes/#", &both).await;

    proxy.cut();
    harness.wait_degraded().await;
    // While the broker is away the hall is renamed and the cellar removed.
    hub.put(
        hall("flur"),
        true,
        values(&[(1, Attribute::OnOff, Value::Bool(true))]),
    );
    hub.remove(NodeId::new(8));
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;
    wait_retained(
        broker,
        "matter/status/nodes/#",
        &[
            "matter/status/nodes/flur/reachable",
            "matter/status/nodes/flur/1/on_off",
        ],
    )
    .await;
    let held = retained(broker, "values", "matter/status/nodes/flur/#").await;
    for (topic, text) in held {
        let json: Json = serde_json::from_str(&text).expect("a status object");
        assert_eq!(json["val"], json!(true), "{topic}");
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_is_off_by_default_and_deleted_when_it_is_switched_off() {
    let port = start_broker();
    let instance = discovery::Instance {
        name: "matter",
        json_payloads: true,
        version: env!("CARGO_PKG_VERSION"),
    };
    let topic = "homeassistant/device/matter-rs_matter_node_7/config";

    // Off: nothing is announced.
    let (hub, _host) = hub_with_hall();
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(
        port,
        "matter/status/nodes/#",
        &[
            "matter/status/nodes/hall/reachable",
            "matter/status/nodes/hall/1/on_off",
        ],
    )
    .await;
    assert_eq!(retained(port, "off", "homeassistant/#").await, []);
    harness.shutdown().await;

    // On: one message per node, which follows the node.
    let (hub, _host) = hub_with_hall();
    let harness = Harness::start_controlling(
        config(port, "ha_discovery = true\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(port, "homeassistant/#", &[topic]).await;
    let announced = |held: Vec<(String, String)>| -> Json {
        serde_json::from_str(&held[0].1).expect("a discovery message")
    };
    assert_eq!(
        announced(retained(port, "on", "homeassistant/#").await),
        discovery::document(instance, &hall("hall"), None).expect("announced")
    );
    // Renamed: the same message id, new topics in it.
    hub.put(
        hall("flur"),
        false,
        values(&[(1, Attribute::OnOff, Value::Bool(false))]),
    );
    let renamed = discovery::document(instance, &hall("flur"), None).expect("announced");
    wait_held(port, "homeassistant/#", |held| {
        held.len() == 1 && serde_json::from_str::<Json>(&held[0].1).ok().as_ref() == Some(&renamed)
    })
    .await;
    // A second node, removed again: its message comes and goes.
    hub.put(
        device(8, "Cellar", "cellar", &[DeviceKind::TemperatureSensor]),
        true,
        values(&[]),
    );
    wait_retained(
        port,
        "homeassistant/#",
        &[topic, "homeassistant/device/matter-rs_matter_node_8/config"],
    )
    .await;
    hub.remove(NodeId::new(8));
    wait_retained(port, "homeassistant/#", &[topic]).await;
    harness.shutdown().await;

    // Switched off again: the message of the earlier run is deleted.
    let (hub, _host) = hub_with_hall();
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(port, "homeassistant/#", &[]).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_mirror_nodes_off_no_node_is_shown_and_none_takes_a_set() {
    let port = start_broker();
    let earlier = TestClient::connect(port, "earlier").await;
    earlier
        .publish("matter/status/nodes/hall/reachable", "true", true)
        .await;
    let (hub, host) = hub_with_hall();
    let harness = Harness::start_controlling(
        config(port, "mirror_nodes = false\nha_discovery = true\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(port, "matter/status/nodes/#", &[]).await;
    hub.reachable(HALL, true);
    earlier
        .publish("matter/set/nodes/hall/1/on_off", "true", false)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(host.asked(), []);
    assert_eq!(retained(port, "nodes", "matter/status/nodes/#").await, []);
    assert_eq!(retained(port, "ha", "homeassistant/#").await, []);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bridge_shows_no_nodes_and_leaves_their_topics_alone() {
    let port = start_broker();
    let earlier = TestClient::connect(port, "earlier").await;
    earlier
        .publish("matter/status/nodes/hall/reachable", "true", true)
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/#").await;
    let harness = Harness::start(config(port, ""), Vec::new()).await;
    harness.wait_health(&Health::Healthy).await;
    watcher.expect("matter/info").await;
    let seen = watcher.collect(Duration::from_millis(400)).await;
    let nodes: Vec<&Message> = seen
        .iter()
        .filter(|message| message.topic.contains("/nodes/") && !message.retain)
        .collect();
    assert!(nodes.is_empty(), "{nodes:#?}");
    assert_eq!(
        retained(port, "nodes", "matter/status/nodes/#").await.len(),
        1
    );
    harness.shutdown().await;
}

/// Follows the live messages until `count` topics have a value and every value satisfies
/// `accept`. The test broker hands a new subscriber only a part of a large retained set,
/// so the test follows the instance instead of asking the broker afterwards.
async fn follow(
    watcher: &mut TestClient,
    seen: &mut std::collections::BTreeMap<String, Json>,
    count: usize,
    accept: impl Fn(&Json) -> bool,
) {
    while !(seen.len() == count && seen.values().all(&accept)) {
        let message = watcher.expect_where("a status of a node", |_| true).await;
        seen.insert(message.topic.clone(), message.val());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_nodes_are_published_whole_through_a_small_request_queue() {
    let port = start_broker();
    let mut all = TestClient::connect(port, "all").await;
    all.subscribe("matter/status/nodes/#").await;
    let mut levels = TestClient::connect(port, "levels").await;
    levels.subscribe("matter/status/nodes/+/1/level").await;
    let hub = ControlledHub::new();
    hub.set_host(Some(Host::new()));
    // More retained items than the client's request queue holds at once.
    for node in 1..=128u64 {
        hub.put(
            device(
                node,
                &format!("Node {node}"),
                &format!("node-{node}"),
                &[DeviceKind::DimmableLight, DeviceKind::TemperatureSensor],
            ),
            true,
            values(&[
                (1, Attribute::OnOff, Value::Bool(true)),
                (1, Attribute::CurrentLevel, Value::U8(100)),
                (2, Attribute::Temperature, Value::I16(2100)),
            ]),
        );
    }
    hub.set_ready();
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    let mut seen = std::collections::BTreeMap::new();
    follow(&mut all, &mut seen, 128 * 4, |_| true).await;

    // A burst of changes: the last value of every topic arrives.
    for level in [10u8, 20, 30] {
        for node in 1..=128u64 {
            hub.values(
                NodeId::new(node),
                vec![change(
                    LAMP,
                    Attribute::CurrentLevel,
                    Some(Value::U8(level)),
                )],
            );
        }
    }
    let mut seen = std::collections::BTreeMap::new();
    follow(&mut levels, &mut seen, 128, |level| *level == json!(30)).await;
    harness.shutdown().await;
}

/// A light on endpoint 1.
fn light(node: u64, topic: &str) -> ControlledDevice {
    device(node, "Light", topic, &[DeviceKind::OnOffLight])
}

/// More changes than a watcher's queue holds, made in one go: the mirror, which runs on the
/// same thread, sees none of what was made before them and is told that it lagged.
fn overflow(hub: &ControlledHub, node: u64) {
    for round in 0..=matter_rs_adapter_api::controlled::WATCH_CAPACITY + 1 {
        hub.reachable(NodeId::new(node), round % 2 == 0);
    }
}

/// The topics of the lights that are expected on the broker, by their names.
fn items_of(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .flat_map(|name| {
            [
                format!("matter/status/nodes/{name}/reachable"),
                format!("matter/status/nodes/{name}/1/on_off"),
            ]
        })
        .collect()
}

async fn wait_items(port: u16, names: &[&str]) -> Vec<(String, String)> {
    let wanted = items_of(names);
    let wanted: Vec<&str> = wanted.iter().map(String::as_str).collect();
    wait_retained(port, "matter/status/nodes/#", &wanted).await;
    // Still so a moment later: nothing that was queued behind takes an item away again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    wait_retained(port, "matter/status/nodes/#", &wanted).await;
    retained(port, "items", "matter/status/nodes/#").await
}

fn val_of(held: &[(String, String)], topic: &str) -> Json {
    let text = &held
        .iter()
        .find(|(held, _)| held == topic)
        .unwrap_or_else(|| panic!("{topic} is not held"))
        .1;
    serde_json::from_str::<Json>(text).expect("a status object")["val"].clone()
}

/// A topic name that went from one node to another while the mirror did not keep up belongs
/// to the node that has it now, whichever of the two has the lower id, and also when the
/// node that had it is gone.
#[tokio::test]
async fn a_topic_name_that_moved_while_the_mirror_lagged_belongs_to_its_new_node() {
    let port = start_broker();
    let hub = ControlledHub::new();
    let host = Host::new();
    hub.set_host(Some(host.clone()));
    let on = |on: bool| values(&[(1, Attribute::OnOff, Value::Bool(on))]);
    hub.put(light(3, "desk"), true, on(true));
    hub.put(light(9, "lamp"), true, on(false));
    hub.put(light(20, "other"), true, on(false));
    hub.set_ready();
    let harness = Harness::start_controlling(config(port, ""), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_items(port, &["desk", "lamp", "other"]).await;
    let lamp = "matter/status/nodes/lamp/1/on_off";

    // To a node with a lower id.
    hub.put(light(9, "old"), true, on(false));
    hub.put(light(3, "lamp"), true, on(true));
    overflow(&hub, 20);
    let held = wait_items(port, &["lamp", "old", "other"]).await;
    assert_eq!(val_of(&held, lamp), json!(true), "the value of node 3");

    // To a node with a higher id.
    hub.put(light(3, "desk"), true, on(true));
    hub.put(light(9, "lamp"), true, on(false));
    overflow(&hub, 20);
    let held = wait_items(port, &["desk", "lamp", "other"]).await;
    assert_eq!(val_of(&held, lamp), json!(false), "the value of node 9");

    // The node is removed and a new one has its name: one with a lower id, then one with
    // a higher id.
    hub.remove(NodeId::new(9));
    hub.put(light(5, "lamp"), true, on(true));
    overflow(&hub, 20);
    let held = wait_items(port, &["desk", "lamp", "other"]).await;
    assert_eq!(val_of(&held, lamp), json!(true), "the value of node 5");
    hub.remove(NodeId::new(5));
    hub.put(light(12, "lamp"), true, on(false));
    overflow(&hub, 20);
    let held = wait_items(port, &["desk", "lamp", "other"]).await;
    assert_eq!(val_of(&held, lamp), json!(false), "the value of node 12");

    // A set on the name is for the node that has it now.
    let sender = TestClient::connect(port, "sender").await;
    sender
        .publish("matter/set/nodes/lamp/1/on_off", "true", false)
        .await;
    wait_asked(&harness, &host, 1).await;
    assert_eq!(host.asked()[0].0, NodeId::new(12));
    harness.shutdown().await;
}

/// The clean-up of the discovery messages does not depend on `ha_discovery`: an instance
/// deletes what carries its own ids, whoever published it. The configuration therefore
/// refuses two instances with one id when only one of them announces.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_does_not_announce_deletes_the_messages_of_its_ids() {
    let port = start_broker();
    let other = TestClient::connect(port, "other").await;
    // What an instance `a.b` publishes, and what one of an unrelated name publishes.
    let shared = discovery::config_topic("homeassistant", "a.b", HALL);
    let unrelated = discovery::config_topic("homeassistant", "c", HALL);
    other.publish(&shared, "{}", true).await;
    other.publish(&unrelated, "{}", true).await;
    let (hub, _host) = hub_with_hall();
    let harness =
        Harness::start_controlling(config(port, "name = \"a_b\"\n"), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    wait_retained(port, "homeassistant/#", &[&unrelated]).await;
}

const PLUG: NodeId = NodeId::new(8);

fn reading(endpoint: u16, reading: Reading, value: Option<Measured>) -> ReadingChange {
    ReadingChange {
        endpoint: EndpointId::new(endpoint),
        reading,
        value,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_readings_of_a_plug_are_published_when_they_change_and_only_then() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/nodes/#").await;
    let hub = ControlledHub::new();
    // What the controller knew when it stopped: the plug drew nothing and could not
    // measure its voltage; the current and the energies were never reported.
    hub.put_measured(
        measuring_plug(8, "Plug", "plug", true),
        false,
        values(&[(1, Attribute::OnOff, Value::Bool(true))]),
        measured(&[(1, Reading::Power, Some(0)), (1, Reading::Voltage, None)]),
    );
    hub.set_ready();
    let harness = Harness::start_controlling(
        config(port, "ha_discovery = true\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;
    harness.wait_health(&Health::Healthy).await;

    // A connection sends the picture in the order of its topics.
    let power = watcher.expect("matter/status/nodes/plug/1/power").await;
    assert_eq!(power.val(), json!(0));
    let first = power.json();
    assert_eq!(first["ts"], first["lc"]);
    assert_eq!(
        watcher
            .expect("matter/status/nodes/plug/1/voltage")
            .await
            .val(),
        Json::Null
    );
    watcher.expect("matter/status/nodes/plug/reachable").await;

    // The device answers and repeats what was known: nothing is published for that. The
    // next message about the plug's measurements is the one that differs, and it carries
    // a number beyond what a double holds with every digit.
    hub.reachable(PLUG, true);
    hub.readings(
        PLUG,
        vec![
            reading(1, Reading::Power, Some(Some(0))),
            reading(1, Reading::Voltage, Some(None)),
        ],
    );
    hub.readings(PLUG, vec![reading(1, Reading::Power, Some(Some(0)))]);
    // What the plug's clusters hold for the bridge (the accuracy of its measurements, the
    // power as the cluster carries it) is no item of the broker: nothing is published.
    let power_measurement = ClusterId::new(0x0090);
    hub.values(
        PLUG,
        vec![
            change(
                EndpointId::new(1),
                Attribute::Raw(power_measurement, AttributeId::new(0x0002)),
                Some(Value::List(vec![Value::Struct(vec![(0, Value::U8(5))])])),
            ),
            change(
                EndpointId::new(1),
                Attribute::Raw(power_measurement, AttributeId::new(0x0008)),
                Some(Value::I64(1_234)),
            ),
        ],
    );
    hub.readings(
        PLUG,
        vec![reading(
            1,
            Reading::Power,
            Some(Some(9_007_199_254_740_993)),
        )],
    );
    let measurement = |message: &Message| {
        message.topic.starts_with("matter/status/nodes/plug/1/")
            || message.topic.starts_with("matter/status/nodes/plug/2/")
    };
    let next = watcher.expect_where("a measurement", measurement).await;
    assert_eq!(next.topic, "matter/status/nodes/plug/1/power");
    assert!(
        next.text().starts_with(r#"{"val":9007199254740993,"ts":"#),
        "{}",
        next.text()
    );
    let changed = next.json();
    assert_eq!(changed["ts"], changed["lc"]);
    assert!(changed["lc"].as_u64() >= first["lc"].as_u64());

    // Readings that were never reported get their topics when they are, on the endpoint
    // that measures: the plug's own, and the sensor's that is no part.
    hub.readings(
        PLUG,
        vec![
            reading(1, Reading::Current, Some(Some(-250))),
            reading(1, Reading::EnergyImported, Some(Some(1_500_000))),
            reading(2, Reading::EnergyExported, Some(Some(7))),
        ],
    );
    for (topic, value) in [
        ("matter/status/nodes/plug/1/current", json!(-250)),
        (
            "matter/status/nodes/plug/1/energy_imported",
            json!(1_500_000),
        ),
        ("matter/status/nodes/plug/2/energy_exported", json!(7)),
    ] {
        let next = watcher.expect_where("a measurement", measurement).await;
        assert_eq!(next.topic, topic);
        assert_eq!(next.val(), value);
        assert!(!is_deletion(&next));
    }

    // A number becomes null when the device says so, and a reading that is not known any
    // more loses its topic.
    hub.readings(
        PLUG,
        vec![
            reading(1, Reading::Power, Some(None)),
            reading(1, Reading::Voltage, None),
        ],
    );
    // The order of the two inside one change is not part of what is pinned.
    let mut both = [
        watcher.expect_where("a measurement", measurement).await,
        watcher.expect_where("a measurement", measurement).await,
    ];
    both.sort_by(|a, b| a.topic.cmp(&b.topic));
    assert_eq!(both[0].topic, "matter/status/nodes/plug/1/power");
    assert_eq!(both[0].val(), Json::Null);
    assert_eq!(both[1].topic, "matter/status/nodes/plug/1/voltage");
    assert!(is_deletion(&both[1]));

    // Switching the plug publishes the switch and none of the measurements again.
    hub.values(
        PLUG,
        vec![change(
            EndpointId::new(1),
            Attribute::OnOff,
            Some(Value::Bool(false)),
        )],
    );
    let next = watcher.expect_where("a measurement", measurement).await;
    assert_eq!(next.topic, "matter/status/nodes/plug/1/on_off");

    let held = wait_held(port, "matter/status/nodes/#", |held| held.len() == 6).await;
    let topics: Vec<&str> = held.iter().map(|(topic, _)| topic.as_str()).collect();
    assert_eq!(
        topics,
        [
            "matter/status/nodes/plug/1/current",
            "matter/status/nodes/plug/1/energy_imported",
            "matter/status/nodes/plug/1/on_off",
            "matter/status/nodes/plug/1/power",
            "matter/status/nodes/plug/2/energy_exported",
            "matter/status/nodes/plug/reachable",
        ]
    );

    // Home Assistant is told about the sensors beside the switch, under the ids the
    // switch always had.
    let topic = discovery::config_topic("homeassistant", "matter", PLUG);
    let announced = retained(port, "discovery", &topic).await;
    let document: Json = serde_json::from_str(&announced[0].1).expect("a discovery message");
    assert_eq!(
        document["components"]["e1_switch"]["unique_id"],
        "matter-rs_matter_node_8_e1_switch"
    );
    assert_eq!(
        document["components"]["e1_power"]["state_topic"],
        "matter/status/nodes/plug/1/power"
    );
    assert_eq!(
        document["components"]["e2_energy_exported"]["state_class"],
        "total_increasing"
    );

    // A device that leaves takes its measurements with it.
    hub.remove(PLUG);
    wait_retained(port, "matter/status/nodes/#", &[]).await;
    harness.shutdown().await;
}

/// A firmware update is shown beside the values of the node and started by a `set` that
/// names the version found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_firmware_of_a_node_is_shown_and_an_update_started_by_its_version() {
    let capture = LogCapture::install();
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("fw/status/nodes/hall/update").await;
    let sender = TestClient::connect(port, "sender").await;
    let set = "fw/set/nodes/hall/update";
    // A press of long ago waits on the broker, retained.
    sender.publish(set, "2", true).await;

    let (hub, host) = hub_with_hall();
    let mut update = firmware(1);
    update.availability = UpdateAvailability::Available(found(2));
    hub.update(HALL, Some(update.clone()));
    let harness =
        Harness::start_controlling(config(port, "name = \"fw\"\n"), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;
    let first = watcher.expect("fw/status/nodes/hall/update").await.val();
    assert_eq!(first["installed"]["version"], 1);
    assert_eq!(first["found"]["version"], 2);
    wait_warning(&harness, capture, &[set, "ignored the retained set"]).await;
    assert_eq!(host.installs(), []);

    // The version goes to the host as it was asked for: which one was found is known there.
    sender.publish(set, "2", false).await;
    sender.publish(set, r#"{"val": 3}"#, false).await;
    harness
        .wait_for({
            let host = Arc::clone(&host);
            move || host.installs().len() >= 2
        })
        .await;
    assert_eq!(host.installs(), [(HALL, 2), (HALL, 3)]);
    assert_eq!(host.asked(), [], "an update is no value of a part");

    // Progress is published as it comes, and the end.
    update.running = Some(running(2, "transferring", Some(7)));
    hub.update(HALL, Some(update.clone()));
    let progress = watcher.expect("fw/status/nodes/hall/update").await.val();
    assert_eq!(progress["in_progress"]["percent"], 7);
    update.running = None;
    update.installed = firmware(2).installed;
    update.availability = UpdateAvailability::UpToDate;
    hub.update(HALL, Some(update.clone()));
    let end = watcher.expect("fw/status/nodes/hall/update").await.val();
    assert_eq!(end["in_progress"], Json::Null);
    assert_eq!(end["installed"]["version"], 2);

    // Refused or failed: a warning with the topic and the reason, as for every other set.
    host.answer(Some(SetError::Failed(
        "version 4 is not the update found".into(),
    )));
    sender.publish(set, "4", false).await;
    wait_warning(
        &harness,
        capture,
        &[
            set,
            "was not carried out",
            "version 4 is not the update found",
        ],
    )
    .await;
    host.answer(None);
    let installs = host.installs().len();

    for (topic, payload, reason) in [
        (set, "newest-9173", "not the number of a version"),
        (
            set,
            "https://example.org/9173.ota",
            "not the number of a version",
        ),
        (
            "fw/set/nodes/cellar/update",
            "2",
            "no node has this topic name",
        ),
        // There is nothing else to ask for: no look for updates, no cancelling.
        (
            "fw/set/nodes/hall/update/check",
            "true",
            "the endpoint is no endpoint number",
        ),
        (
            "fw/set/nodes/hall/update/cancel",
            "true",
            "the endpoint is no endpoint number",
        ),
    ] {
        sender.publish(topic, payload, false).await;
        wait_warning(&harness, capture, &[topic, reason]).await;
    }
    for line in loud_lines(capture) {
        if line.contains("fw/") {
            assert!(!line.contains("9173"), "{line}");
        }
    }

    // It follows the node's switch.
    let mut read_only = hall("hall");
    read_only.set_allowed = false;
    hub.put(read_only, false, values(&[]));
    sender.publish(set, "2", false).await;
    wait_warning(&harness, capture, &[set, "read-only"]).await;
    assert_eq!(
        host.installs().len(),
        installs,
        "none of this reached the host"
    );

    // A device that takes no updates any more has no such item.
    hub.update(HALL, None);
    let gone = watcher.expect_where("the deletion", is_deletion).await;
    assert_eq!(gone.topic, "fw/status/nodes/hall/update");
    harness.shutdown().await;
}

/// The button of the entity names a version, so it is rewritten when another one is found,
/// and never before the broker shows that version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newly_found_version_is_shown_before_the_button_that_installs_it() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("matter/status/nodes/hall/update").await;
    watcher.subscribe("homeassistant/#").await;
    let (hub, _host) = hub_with_hall();
    let mut update = firmware(1);
    update.availability = UpdateAvailability::Available(found(2));
    hub.update(HALL, Some(update.clone()));
    let harness = Harness::start_controlling(
        config(port, "ha_discovery = true\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;
    harness.wait_health(&Health::Healthy).await;

    for version in [2, 3] {
        if version == 3 {
            update.availability = UpdateAvailability::Available(found(3));
            hub.update(HALL, Some(update.clone()));
        }
        let status = watcher.expect_where("the status", |_| true).await;
        assert_eq!(status.topic, "matter/status/nodes/hall/update");
        assert_eq!(status.val()["found"]["version"], version);
        let button = watcher
            .expect_where("the discovery message", |_| true)
            .await;
        assert!(
            button.topic.starts_with("homeassistant/"),
            "{}",
            button.topic
        );
        assert_eq!(
            button.json()["components"]["update"]["payload_install"],
            version.to_string()
        );
    }
    // Progress leaves the discovery message alone.
    update.running = Some(running(3, "transferring", Some(7)));
    hub.update(HALL, Some(update));
    let status = watcher.expect_where("the progress", |_| true).await;
    assert_eq!(status.topic, "matter/status/nodes/hall/update");
    let more = watcher.collect(Duration::from_millis(200)).await;
    assert_eq!(more, []);
    harness.shutdown().await;
}
