//! The statistics of the service on `<name>/maintenance/stats`, against an in-process broker:
//! the object and its interval, a lost connection, and the interval 0.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_mqtt::instance::now_millis;
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{Capabilities, FabricIndex, FabricInfo, VendorId};
use serde_json::{Value as Json, json};

use support::{Harness, Message, Proxy, TestClient, config, start_broker, two_devices};

const TOPIC: &str = "matter/maintenance/stats";

fn millis(object: &Json) -> u64 {
    object["ts"].as_u64().expect("`ts` is a whole number")
}

/// The fields a bridge may have in its statistics.
const FIELDS: [&str; 9] = [
    "adapters",
    "adapters_healthy",
    "cpu",
    "endpoints",
    "endpoints_max",
    "fabrics",
    "rss",
    "ts",
    "uptime",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_statistics_come_at_the_interval_retained_and_carry_counts_only() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe(TOPIC).await;
    let fake = FakeEngine::with_capabilities(Capabilities {
        max_endpoints: Some(20),
        ..Capabilities::unbounded()
    });
    let harness =
        Harness::start_on(fake, config(port, "stats_interval = 1\n"), two_devices()).await;

    // The first message comes with the connect. The two devices have an endpoint each, and
    // the one adapter is healthy when it is connected.
    let first = watcher.expect(TOPIC).await.json();
    assert_eq!(first["endpoints"], 2, "{first}");
    assert_eq!(first["endpoints_max"], 20);
    assert_eq!(first["fabrics"], 0);
    assert_eq!(first["adapters"], 1);
    assert_eq!(first["adapters_healthy"], 1);
    assert!(first["uptime"].is_u64());

    // The object follows the node, and nothing of a fabric but its number is in it.
    harness
        .fake
        .add_fabric(FabricInfo {
            index: FabricIndex::new(1),
            fabric_id: 7_777_777,
            node_id: 4_242_424,
            vendor_id: VendorId::new(0xFFF1),
            label: "Home".into(),
        })
        .unwrap();
    let mut objects = vec![first];
    while objects.last().unwrap()["fabrics"] != 1 || objects.len() < 4 {
        objects.push(watcher.expect(TOPIC).await.json());
        assert!(objects.len() < 20, "{objects:?}");
    }
    for object in &objects {
        for (field, value) in object.as_object().expect("an object") {
            assert!(FIELDS.contains(&field.as_str()), "{field} in {object}");
            assert!(value.is_number(), "{field} in {object}");
        }
    }
    // An interval lies between two messages. A timer is never early; the margin is for the
    // wall clock of `ts`, which may be adjusted meanwhile.
    for pair in objects.windows(2) {
        assert!(millis(&pair[1]) - millis(&pair[0]) >= 900, "{pair:?}");
        assert!(pair[1]["uptime"].as_u64() >= pair[0]["uptime"].as_u64());
    }
    // Memory and processor use come from Linux; elsewhere they are absent and not zero.
    let last = objects.last().unwrap();
    if cfg!(target_os = "linux") {
        assert!(last["rss"].as_u64().is_some_and(|rss| rss > 0), "{last}");
        assert!(last["cpu"].as_f64().is_some_and(|cpu| cpu >= 0.0), "{last}");
    } else {
        assert!(last.get("rss").is_none() && last.get("cpu").is_none());
    }
    // A runtime without a managed heap and an event loop has no numbers for them.
    assert!(last.get("heapUsed").is_none() && last.get("eventLoopLag").is_none());

    // Whoever comes later finds the last object on the broker.
    let mut late = TestClient::connect(port, "late").await;
    late.subscribe(TOPIC).await;
    let stored = late.expect(TOPIC).await;
    assert!(stored.retain);
    assert!(stored.json()["ts"].is_u64());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_costs_messages_and_none_is_made_up_for() {
    let broker = start_broker();
    let proxy = Proxy::start(broker).await;
    let mut watcher = TestClient::connect(broker, "watcher").await;
    watcher.subscribe(TOPIC).await;
    let harness = Harness::start(config(proxy.port, "stats_interval = 1\n"), Vec::new()).await;
    watcher.expect(TOPIC).await;

    proxy.cut();
    harness.wait_degraded().await;
    let lost = now_millis();
    // The time in which several messages would have been due.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let restored = now_millis();
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;

    // One message with the connect, and from there on one per interval. What was sent before
    // the connection was cut does not count.
    let mut objects = Vec::new();
    while objects.len() < 3 {
        let object = watcher.expect(TOPIC).await.json();
        if millis(&object) > lost {
            objects.push(object);
        }
    }
    assert!(
        millis(&objects[0]) >= restored,
        "{lost} {restored} {objects:?}"
    );
    for pair in objects.windows(2) {
        assert!(millis(&pair[1]) - millis(&pair[0]) >= 900, "{pair:?}");
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_interval_0_nothing_is_published_and_the_earlier_message_goes() {
    let broker = start_broker();
    let proxy = Proxy::start(broker).await;
    let mut watcher = TestClient::connect(broker, "watcher").await;
    watcher.publish(TOPIC, r#"{"ts":1}"#, true).await;
    watcher.subscribe("matter/#").await;
    assert_eq!(watcher.expect(TOPIC).await.json(), json!({ "ts": 1 }));

    let harness = Harness::start(config(proxy.port, "stats_interval = 0\n"), Vec::new()).await;
    assert_eq!(
        watcher.expect("matter/info").await.json()["maintenance"],
        false
    );
    let deleted: Message = watcher.expect(TOPIC).await;
    assert_eq!(deleted.text(), "");

    // Once is enough: a reconnect says nothing on the topic. The adapter publishes in the
    // order of its connect, so what a change of the node brings afterwards comes behind it.
    proxy.cut();
    assert_eq!(watcher.expect("matter/connected").await.text(), "0");
    harness.wait_degraded().await;
    proxy.restore();
    harness.wait_health(&Health::Healthy).await;
    harness
        .fake
        .add_fabric(FabricInfo {
            index: FabricIndex::new(1),
            fabric_id: 7,
            node_id: 42,
            vendor_id: VendorId::new(0xFFF1),
            label: "Home".into(),
        })
        .unwrap();
    loop {
        let message = watcher.expect_where("matter/#", |_| true).await;
        assert_ne!(message.topic, TOPIC, "{message:?}");
        if message.topic == "matter/status/commissioning/commissioned"
            && message.val() == json!(true)
        {
            break;
        }
    }
    // The broker holds nothing on the topic any more: the first message a later subscriber
    // sees is the one it sends itself.
    let mut late = TestClient::connect(broker, "late").await;
    late.subscribe(TOPIC).await;
    late.publish(TOPIC, "mine", false).await;
    assert_eq!(late.expect(TOPIC).await.text(), "mine");
    harness.shutdown().await;
}

#[cfg(feature = "role-controller")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_counts_its_nodes_once_it_has_loaded_them() {
    use matter_rs_adapter_api::controlled::ControlledHub;
    use matter_rs_bridge::DeviceKind;
    use matter_rs_engine::NodeId;
    use support::controlled::device;

    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe(TOPIC).await;
    let hub = ControlledHub::new();
    let node = |id, name: &str| device(id, name, name, &[DeviceKind::OnOffLight]);
    hub.put(node(41, "hall"), true, std::collections::BTreeMap::new());
    let harness = Harness::start_controlling(
        config(port, "stats_interval = 1\n"),
        Vec::new(),
        hub.clone(),
    )
    .await;

    // One of an unknown number of nodes is there: no count yet.
    let object = watcher.expect(TOPIC).await.json();
    assert!(object.get("nodes").is_none(), "{object}");
    assert!(object.get("nodes_reachable").is_none(), "{object}");

    // A node that is not shown on the broker is a node all the same.
    let mut hidden = node(42, "cellar");
    hidden.mirrored = false;
    hub.put(hidden, false, std::collections::BTreeMap::new());
    hub.set_ready();
    let counted = |nodes: u64, reachable: u64| {
        move |message: &Message| {
            let object = message.json();
            object["nodes"] == nodes && object["nodes_reachable"] == reachable
        }
    };
    let message = watcher.expect_where("two nodes", counted(2, 1)).await;
    assert!(!message.text().contains("hall"), "{message:?}");
    hub.reachable(NodeId::new(42), true);
    watcher.expect_where("both reachable", counted(2, 2)).await;
    harness.shutdown().await;
}
