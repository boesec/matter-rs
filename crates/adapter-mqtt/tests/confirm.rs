//! When a controller hears back about a command: at once (the default), or once the device
//! echoed it on its status topic (`confirm_commands`).
//!
//! Every test starts its own broker, bridge and adapter. A test client plays the source and a
//! second one watches what the adapter publishes.

#![cfg(feature = "role-bridge")]

mod support;

use matter_rs_bridge::DeviceKind;
use matter_rs_engine::{ClusterId, CommandId, EndpointId, Status, Value};

use support::{
    BRIDGED_DEVICE, Harness, MEASURED, ON_OFF, REACHABLE, TestClient, config, device, start_broker,
};

const LAMP: u16 = 2;
const ON: CommandId = CommandId::new(0x01);

async fn invoke(
    harness: &Harness,
    cluster: ClusterId,
    command: CommandId,
    payload: Value,
) -> Status {
    harness
        .fake
        .invoke(EndpointId::new(LAMP), cluster, command, payload)
        .await
        .expect("the command is answered")
        .status
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_default_an_unreachable_device_is_answered_success_and_the_set_is_published() {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    let harness = Harness::start(
        config(port, ""),
        vec![device(
            "lamp",
            DeviceKind::OnOffLight,
            "source = \"hue/lamp\"\n",
        )],
    )
    .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    // The source goes away: the lamp is unreachable.
    source.publish("hue/connected", "0", true).await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(false))
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("hue/set/#").await;

    assert_eq!(
        invoke(&harness, ON_OFF, ON, Value::Null).await,
        Status::Success
    );
    assert_eq!(
        harness.fake.read(EndpointId::new(LAMP), ON_OFF, MEASURED),
        Some(Value::Bool(true))
    );
    let set = watcher.expect("hue/set/lamp/on_off").await;
    assert_eq!(set.text(), "true");
    harness.shutdown().await;
}
