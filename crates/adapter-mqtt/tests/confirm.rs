//! When a controller hears back about a command: at once (the default), or once the device
//! echoed it on its status topic (`confirm_commands`).
//!
//! Every test starts its own broker, bridge and adapter. A test client plays the source and a
//! second one watches what the adapter publishes.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_bridge::DeviceKind;
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};
use tokio::task::JoinHandle;

use support::{
    BRIDGED_DEVICE, Harness, MEASURED, ON_OFF, REACHABLE, TestClient, config, device, fields,
    start_broker,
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

// --- confirm mode ---------------------------------------------------------------------------------

const LEVEL_CONTROL_CLUSTER: ClusterId = support::LEVEL_CONTROL;
const MOVE_TO_LEVEL_WITH_ON_OFF: CommandId = CommandId::new(0x04);
const WINDOW_COVERING: ClusterId = ClusterId::new(0x0102);
const GO_TO_LIFT_PERCENTAGE: CommandId = CommandId::new(0x05);
const TARGET_LIFT: AttributeId = AttributeId::new(0x000B);
const CURRENT_LIFT: AttributeId = AttributeId::new(0x000E);
const THERMOSTAT: ClusterId = ClusterId::new(0x0201);
const HEATING_SETPOINT: AttributeId = AttributeId::new(0x0012);

/// The response timeout of the tests in which the echo comes: far longer than any echo takes,
/// so that a slow machine cannot turn an echo into a timeout.
const ECHO_WAIT: Duration = Duration::from_secs(30);

/// A dimmable lamp `hue/lamp` whose level is a percentage.
const LAMP_MAPPING: &str = "source = \"hue/lamp\"\n[items.level]\nscale = [0, 100]\n";

/// Starts a broker, a source `hue` with a dimmable lamp that is off at level 10 and reachable,
/// the adapter with `extra` keys and these devices, and a watcher of the `set` messages.
async fn start(
    extra: &str,
    devices: Vec<matter_rs_adapter_mqtt::DeviceDefinition>,
    response_timeout: Duration,
) -> (TestClient, TestClient, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    for name in devices.iter().map(|device| device.key.as_str()) {
        source
            .publish(&format!("hue/status/{name}/on_off"), "false", true)
            .await;
        source
            .publish(&format!("hue/status/{name}/level"), "4", true)
            .await;
    }
    let endpoints: Vec<u16> = (0..devices.len())
        .map(|index| 2 + u16::try_from(index).unwrap())
        .collect();
    let harness =
        Harness::start_with_response_timeout(config(port, extra), devices, response_timeout).await;
    for endpoint in endpoints {
        harness
            .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
            .await;
    }
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("hue/set/#").await;
    (source, watcher, harness)
}

fn lamp(name: &str, extra_mapping: &str) -> matter_rs_adapter_mqtt::DeviceDefinition {
    device(
        name,
        DeviceKind::DimmableLight,
        &format!("source = \"hue/{name}\"\n{extra_mapping}\n[items.level]\nscale = [0, 100]\n"),
    )
}

/// Invokes a command on endpoint `endpoint` in a task of its own; the client's answer is the
/// task's result.
fn invoke_on(
    harness: &Harness,
    endpoint: u16,
    cluster: ClusterId,
    command: CommandId,
    payload: Value,
) -> JoinHandle<Status> {
    let answer = harness
        .fake
        .invoke(EndpointId::new(endpoint), cluster, command, payload);
    tokio::spawn(async move { answer.await.expect("the node runs").status })
}

fn read(harness: &Harness, endpoint: u16, cluster: ClusterId, attribute: AttributeId) -> Value {
    harness
        .fake
        .read(EndpointId::new(endpoint), cluster, attribute)
        .expect("the attribute exists")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_is_answered_once_the_device_echoed_it() {
    let (source, mut watcher, harness) = start(
        "confirm_commands = true",
        vec![device("lamp", DeviceKind::DimmableLight, LAMP_MAPPING)],
        ECHO_WAIT,
    )
    .await;

    let answer = invoke_on(&harness, LAMP, ON_OFF, ON, Value::Null);
    assert_eq!(watcher.expect("hue/set/lamp/on_off").await.text(), "true");
    // The client waits, and the lamp still shows what its source said.
    assert!(!answer.is_finished());
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(false));
    source
        .publish("hue/status/lamp/on_off", "true", false)
        .await;
    assert_eq!(answer.await.unwrap(), Status::Success);
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(true));

    // A level: the lamp is on already, so the level alone is the echo; the source counts in
    // percent and reports a step on the way first.
    let answer = invoke_on(
        &harness,
        LAMP,
        LEVEL_CONTROL_CLUSTER,
        MOVE_TO_LEVEL_WITH_ON_OFF,
        fields(&[
            (0, Value::U8(254)),
            (1, Value::U16(20)),
            (2, Value::U8(0)),
            (3, Value::U8(0)),
        ]),
    );
    assert_eq!(watcher.expect("hue/set/lamp/level").await.text(), "100");
    assert!(!answer.is_finished());
    source.publish("hue/status/lamp/level", "40", false).await;
    assert_eq!(answer.await.unwrap(), Status::Success);
    // The target the command set, now that the device took it.
    assert_eq!(
        read(&harness, LAMP, LEVEL_CONTROL_CLUSTER, MEASURED),
        Value::U8(254)
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_without_echo_fails_and_changes_nothing() {
    let capture = support::LogCapture::install();
    let (_source, mut watcher, harness) = start(
        "confirm_commands = true",
        vec![lamp("silent", "")],
        Duration::from_millis(300),
    )
    .await;

    let answer = invoke_on(&harness, LAMP, ON_OFF, ON, Value::Null);
    assert_eq!(watcher.expect("hue/set/silent/on_off").await.text(), "true");
    assert_eq!(answer.await.unwrap(), Status::Failure);
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(false));
    // One line at `info` names the device and nothing of the command. The device's key is
    // this test's alone: the log capture serves every test of the binary.
    harness
        .wait_for(|| {
            capture
                .lines()
                .iter()
                .any(|line| line.starts_with("INFO") && line.contains("silent: no echo"))
        })
        .await;
    let lines: Vec<String> = capture
        .lines()
        .into_iter()
        .filter(|line| line.contains("silent: no echo"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines[0].contains("true"), "{lines:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_covering_is_confirmed_by_the_first_position_on_its_way() {
    let port = start_broker();
    let source = TestClient::connect(port, "hm").await;
    source.publish("hm/connected", "2", true).await;
    // The source counts 100 % as open; the blind is at 80 %, which is 20 % closed.
    source.publish("hm/status/blind/position", "80", true).await;
    let harness = Harness::start_with_response_timeout(
        config(port, "confirm_commands = true"),
        vec![device(
            "blind",
            DeviceKind::WindowCovering,
            "source = \"hm/blind\"\n[items]\nposition = { scale = [0, 100], invert = true }\n",
        )],
        ECHO_WAIT,
    )
    .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("hm/set/#").await;

    let answer = invoke_on(
        &harness,
        LAMP,
        WINDOW_COVERING,
        GO_TO_LIFT_PERCENTAGE,
        fields(&[(0, Value::U16(7500))]),
    );
    assert_eq!(watcher.expect("hm/set/blind/position").await.text(), "25");
    assert!(!answer.is_finished());
    assert_eq!(
        read(&harness, LAMP, WINDOW_COVERING, TARGET_LIFT),
        Value::U16(2000)
    );
    // The blind moves: the first position on the way is the echo; the movement goes on.
    source
        .publish("hm/status/blind/position", "60", false)
        .await;
    assert_eq!(answer.await.unwrap(), Status::Success);
    assert_eq!(
        read(&harness, LAMP, WINDOW_COVERING, TARGET_LIFT),
        Value::U16(7500)
    );
    assert_eq!(
        read(&harness, LAMP, WINDOW_COVERING, CURRENT_LIFT),
        Value::U16(4000)
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setpoint_is_confirmed_by_its_echo() {
    let port = start_broker();
    let source = TestClient::connect(port, "hm").await;
    source.publish("hm/connected", "2", true).await;
    source
        .publish("hm/status/valve/local_temperature", "21.5", true)
        .await;
    source
        .publish("hm/status/valve/heating_setpoint", "19", true)
        .await;
    source
        .publish("hm/status/valve/system_mode", "heat", true)
        .await;
    let harness = Harness::start_with_response_timeout(
        config(port, "confirm_commands = true"),
        vec![device(
            "valve",
            DeviceKind::Thermostat,
            "source = \"hm/valve\"\n[items]\nlocal-temperature = { factor = 100 }\n\
             heating-setpoint = { factor = 100 }\nheating-setpoint-min = { value = 500 }\n\
             heating-setpoint-max = { value = 3000 }\n",
        )],
        ECHO_WAIT,
    )
    .await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("hm/set/#").await;

    let written = harness.fake.write(
        EndpointId::new(LAMP),
        THERMOSTAT,
        HEATING_SETPOINT,
        Value::I16(2250),
    );
    let answer = tokio::spawn(async move { written.await.expect("the node runs").status });
    assert_eq!(
        watcher.expect("hm/set/valve/heating_setpoint").await.text(),
        "22.5"
    );
    assert!(!answer.is_finished());
    assert_eq!(
        read(&harness, LAMP, THERMOSTAT, HEATING_SETPOINT),
        Value::I16(1900)
    );
    source
        .publish("hm/status/valve/heating_setpoint", "22.5", false)
        .await;
    assert_eq!(answer.await.unwrap(), Status::Success);
    assert_eq!(
        read(&harness, LAMP, THERMOSTAT, HEATING_SETPOINT),
        Value::I16(2250)
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_device_setting_wins_over_the_adapters() {
    // The adapter confirms, the lamp does not: it is answered at once; the other lamp waits
    // and, without an echo, fails.
    let (_source, mut watcher, harness) = start(
        "confirm_commands = true",
        vec![lamp("lamp", "confirm_commands = false"), lamp("other", "")],
        Duration::from_millis(300),
    )
    .await;
    assert_eq!(
        invoke(&harness, ON_OFF, ON, Value::Null).await,
        Status::Success
    );
    assert_eq!(watcher.expect("hue/set/lamp/on_off").await.text(), "true");
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(true));
    let answer = invoke_on(&harness, LAMP + 1, ON_OFF, ON, Value::Null);
    assert_eq!(answer.await.unwrap(), Status::Failure);
    assert_eq!(
        read(&harness, LAMP + 1, ON_OFF, MEASURED),
        Value::Bool(false)
    );
    harness.shutdown().await;

    // The adapter does not confirm, the lamp does.
    let (_source, _watcher, harness) = start(
        "",
        vec![lamp("lamp", "confirm_commands = true")],
        Duration::from_millis(300),
    )
    .await;
    let answer = invoke_on(&harness, LAMP, ON_OFF, ON, Value::Null);
    assert_eq!(answer.await.unwrap(), Status::Failure);
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(false));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_device_fails_at_once_and_hears_nothing() {
    // A response timeout far beyond the wait: a `Failure` that arrives is the immediate one.
    let (source, mut watcher, harness) = start(
        "confirm_commands = true",
        vec![device("lamp", DeviceKind::DimmableLight, LAMP_MAPPING)],
        Duration::from_secs(600),
    )
    .await;
    source.publish("hue/connected", "0", true).await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(false))
        .await;
    let answer = tokio::time::timeout(support::WAIT, invoke(&harness, ON_OFF, ON, Value::Null))
        .await
        .expect("answered at once");
    assert_eq!(answer, Status::Failure);
    assert_eq!(read(&harness, LAMP, ON_OFF, MEASURED), Value::Bool(false));
    let sent = watcher.collect(Duration::from_millis(300)).await;
    assert!(sent.is_empty(), "{sent:?}");
    harness.shutdown().await;
}
