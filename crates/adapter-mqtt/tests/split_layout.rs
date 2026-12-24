//! A device of two parts in the split layout: two bridged devices for controllers, one source
//! device for the adapter. Against an in-process rumqttd broker; a test client plays the source
//! and a second one watches what the adapter publishes.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_adapter_mqtt::{DeviceDefinition, PartDefinition};
use matter_rs_bridge::{DeviceKey, DeviceKind, Layout};
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};

use support::{
    BRIDGED_DEVICE, Harness, MEASURED, ON_OFF, REACHABLE, TestClient, config, start_broker,
};

/// The endpoints of the two parts; there is no parent.
const LEFT: u16 = 2;
const RIGHT: u16 = 3;
const ON: CommandId = CommandId::new(0x01);
const NODE_LABEL: AttributeId = AttributeId::new(0x0005);
const UNIQUE_ID: AttributeId = AttributeId::new(0x0012);

/// Far longer than an echo takes, so that a slow machine cannot turn an echo into a timeout.
const ECHO_WAIT: Duration = Duration::from_secs(30);

/// A strip `hue/strip` with two sockets under the items `left/...` and `right/...`, split, and
/// with the device's `name` item so that a rename of the whole device would be published.
fn strip(extra_mapping: &str) -> DeviceDefinition {
    let part = |label: &str| PartDefinition {
        kind: DeviceKind::OnOffPlugInUnit,
        label: Some(label.to_owned()),
        name: None,
    };
    DeviceDefinition {
        key: DeviceKey::new("strip").expect("a valid key"),
        name: "Strip".to_owned(),
        parts: vec![part("Left"), part("Right")],
        layout: Layout::Split,
        mapping: std::sync::Arc::new(
            toml::from_str(&format!(
                "source = \"hue/strip\"\n{extra_mapping}\n[items.name]\n\
                 [[parts]]\nprefix = \"left\"\n[[parts]]\nprefix = \"right\"\n"
            ))
            .expect("the mapping parses"),
        ),
    }
}

/// Starts a broker, the source `hue` with both sockets off, the adapter with the strip, and a
/// watcher of the `set` messages; waits until both parts are reachable.
async fn start(extra: &str, extra_mapping: &str) -> (TestClient, TestClient, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    for side in ["left", "right"] {
        source
            .publish(&format!("hue/status/strip/{side}/on_off"), "false", true)
            .await;
    }
    let harness = Harness::start_with_response_timeout(
        config(port, extra),
        vec![strip(extra_mapping)],
        ECHO_WAIT,
    )
    .await;
    for endpoint in [LEFT, RIGHT] {
        harness
            .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
            .await;
    }
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("hue/set/#").await;
    (source, watcher, harness)
}

fn read(harness: &Harness, endpoint: u16, cluster: ClusterId, attribute: AttributeId) -> Value {
    harness
        .fake
        .read(EndpointId::new(endpoint), cluster, attribute)
        .expect("the attribute exists")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_part_is_a_named_bridged_device_and_shares_the_sources_reachability() {
    let (source, mut watcher, harness) = start("", "").await;
    assert_eq!(harness.fake.endpoints().len(), 2);
    assert_eq!(
        read(&harness, LEFT, BRIDGED_DEVICE, NODE_LABEL),
        Value::from("Strip Left")
    );
    assert_eq!(
        read(&harness, RIGHT, BRIDGED_DEVICE, NODE_LABEL),
        Value::from("Strip Right")
    );
    assert_ne!(
        read(&harness, LEFT, BRIDGED_DEVICE, UNIQUE_ID),
        read(&harness, RIGHT, BRIDGED_DEVICE, UNIQUE_ID)
    );

    // A command on one part goes to that part's item of the one source device.
    let answer = harness
        .fake
        .invoke(EndpointId::new(RIGHT), ON_OFF, ON, Value::Null)
        .await
        .expect("the node runs");
    assert_eq!(answer.status, Status::Success);
    assert_eq!(
        watcher.expect("hue/set/strip/right/on_off").await.text(),
        "true"
    );

    // The source goes away: every part is unreachable; it comes back: every part is reachable.
    source.publish("hue/connected", "0", true).await;
    for endpoint in [LEFT, RIGHT] {
        harness
            .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(false))
            .await;
    }
    source.publish("hue/connected", "2", true).await;
    for endpoint in [LEFT, RIGHT] {
        harness
            .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
            .await;
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_of_one_part_is_not_published_as_the_name_of_the_source_device() {
    let (_source, mut watcher, harness) = start("", "").await;
    let answer = harness
        .fake
        .write(
            EndpointId::new(LEFT),
            BRIDGED_DEVICE,
            NODE_LABEL,
            Value::from("Desk lamp"),
        )
        .await
        .expect("the node runs");
    assert_eq!(answer.status, Status::Success);
    assert_eq!(
        read(&harness, LEFT, BRIDGED_DEVICE, NODE_LABEL),
        Value::from("Desk lamp")
    );
    // The adapter handles commands in order: once the next command's message is out, a message
    // for the rename would have been published before it.
    let answer = harness
        .fake
        .invoke(EndpointId::new(LEFT), ON_OFF, ON, Value::Null)
        .await
        .expect("the node runs");
    assert_eq!(answer.status, Status::Success);
    let set = watcher
        .expect_where("the set of the left socket", |message| {
            assert_ne!(
                message.topic, "hue/set/strip/name",
                "a part rename was published"
            );
            message.topic == "hue/set/strip/left/on_off"
        })
        .await;
    assert_eq!(set.text(), "true");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_on_a_split_part_waits_for_its_echo_in_confirm_mode() {
    let (source, mut watcher, harness) = start("", "confirm_commands = true").await;
    let answer = harness
        .fake
        .invoke(EndpointId::new(RIGHT), ON_OFF, ON, Value::Null);
    let answer = tokio::spawn(async move { answer.await.expect("the node runs").status });
    assert_eq!(
        watcher.expect("hue/set/strip/right/on_off").await.text(),
        "true"
    );
    // The client waits, and the part still shows what its source said.
    assert!(!answer.is_finished());
    assert_eq!(read(&harness, RIGHT, ON_OFF, MEASURED), Value::Bool(false));
    source
        .publish("hue/status/strip/right/on_off", "true", false)
        .await;
    assert_eq!(answer.await.unwrap(), Status::Success);
    assert_eq!(read(&harness, RIGHT, ON_OFF, MEASURED), Value::Bool(true));
    assert_eq!(read(&harness, LEFT, ON_OFF, MEASURED), Value::Bool(false));
    harness.shutdown().await;
}
