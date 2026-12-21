//! Window coverings against an in-process broker: the commands of the Window Covering cluster
//! become `set` messages in the source's own terms, and the positions a source publishes become
//! the cluster's positions, in hundredths of a percent with 0 fully open.
//!
//! Every test starts its own broker, bridge and adapter. A test client plays the source and a
//! second one watches what the adapter publishes.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_bridge::DeviceKind;
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};
use serde_json::json;

use support::{
    BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, device, fields, start_broker,
};

const WINDOW_COVERING: ClusterId = ClusterId::new(0x0102);
const OPERATIONAL_STATUS: AttributeId = AttributeId::new(0x000A);
const TARGET_LIFT: AttributeId = AttributeId::new(0x000B);
const TARGET_TILT: AttributeId = AttributeId::new(0x000C);
const CURRENT_LIFT: AttributeId = AttributeId::new(0x000E);
const CURRENT_TILT: AttributeId = AttributeId::new(0x000F);
const UP_OR_OPEN: CommandId = CommandId::new(0x00);
const DOWN_OR_CLOSE: CommandId = CommandId::new(0x01);
const STOP_MOTION: CommandId = CommandId::new(0x02);
const GO_TO_LIFT_PERCENTAGE: CommandId = CommandId::new(0x05);
const GO_TO_TILT_PERCENTAGE: CommandId = CommandId::new(0x08);

/// `OperationalStatus` of a covering whose lift opens, or closes.
const OPENING: u8 = 0b00_01_01;
const CLOSING: u8 = 0b00_10_10;

/// The endpoint of a single device that is the only one of its adapter.
const BLIND: u16 = 2;

/// Starts the broker, a source `<name>` with `<name>/connected` = 2 retained, the adapter with
/// one covering of this mapping, and a watcher on `filter`. Waits until the covering exists and is
/// reachable, so that everything the source publishes afterwards is a live message.
async fn start(name: &str, mapping: &str, filter: &str) -> (TestClient, TestClient, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, name).await;
    source
        .publish(&format!("{name}/connected"), "2", true)
        .await;
    let harness = Harness::start(
        config(port, ""),
        vec![device("blind", DeviceKind::WindowCovering, mapping)],
    )
    .await;
    // The adapter adds its devices once it runs: wait for the endpoint before anything reads
    // its description. Reachability below only follows once the device is there, but that is
    // a consequence, not the condition the tests rely on.
    harness
        .wait_for(|| {
            harness
                .fake
                .endpoints()
                .iter()
                .any(|endpoint| endpoint.id == EndpointId::new(BLIND))
        })
        .await;
    harness
        .wait_value(BLIND, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe(filter).await;
    (source, watcher, harness)
}

fn read(harness: &Harness, attribute: AttributeId) -> Option<Value> {
    harness
        .fake
        .read(EndpointId::new(BLIND), WINDOW_COVERING, attribute)
}

async fn wait(harness: &Harness, attribute: AttributeId, expected: Value) {
    harness
        .wait_value(BLIND, WINDOW_COVERING, attribute, &expected)
        .await;
}

async fn invoke(harness: &Harness, command: CommandId, payload: Value) -> Status {
    harness
        .fake
        .invoke(EndpointId::new(BLIND), WINDOW_COVERING, command, payload)
        .await
        .expect("the command is answered")
        .status
}

fn feature_map(harness: &Harness) -> u32 {
    harness
        .fake
        .endpoints()
        .into_iter()
        .find(|endpoint| endpoint.id == EndpointId::new(BLIND))
        .and_then(|endpoint| endpoint.cluster(WINDOW_COVERING).map(|c| c.feature_map))
        .expect("the covering has the Window Covering cluster")
}

fn go_to(percent100ths: u16) -> Value {
    fields(&[(0, Value::U16(percent100ths))])
}

/// A source that counts 100 % as open, as most do.
const PERCENT_MAPPING: &str = "
source = \"hm/blind\"
[items]
position = { scale = [0, 100], invert = true }
tilt = { scale = [0, 100], invert = true }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn positions_and_commands_are_converted_both_ways() {
    let (source, mut watcher, harness) = start("hm", PERCENT_MAPPING, "hm/set/#").await;
    // Lift and tilt, both with a position.
    assert_eq!(feature_map(&harness), 0x17);
    // A covering is reachable with its source; where it is, is not known before it says so.
    assert_eq!(read(&harness, CURRENT_LIFT), Some(Value::Null));
    assert_eq!(read(&harness, TARGET_LIFT), Some(Value::Null));

    // 100 % at the source is fully open: 0 in Matter.
    source
        .publish("hm/status/blind/position", "100", false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(0)).await;
    source
        .publish("hm/status/blind/position", "25", false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(7500)).await;
    source
        .publish("hm/status/blind/tilt", "{\"val\":50,\"ts\":1}", false)
        .await;
    wait(&harness, CURRENT_TILT, Value::U16(5000)).await;
    // A covering that stands still is where it is meant to be.
    wait(&harness, TARGET_LIFT, Value::U16(7500)).await;
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(0)));

    // GoToLiftPercentage 25 % (Matter) is 75 % at the source.
    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(2500)).await,
        Status::Success
    );
    let set = watcher.expect("hm/set/blind/position").await;
    assert_eq!(set.text(), "75");
    assert!(!set.retain, "a set is never retained");
    assert_eq!(read(&harness, TARGET_LIFT), Some(Value::U16(2500)));
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(OPENING)));
    // The position is the source's to report.
    assert_eq!(read(&harness, CURRENT_LIFT), Some(Value::U16(7500)));
    source
        .publish("hm/status/blind/position", "75", false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(2500)).await;
    wait(&harness, OPERATIONAL_STATUS, Value::U8(0)).await;

    // Hundredths are rounded to the source's whole percent.
    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(3349)).await,
        Status::Success
    );
    assert_eq!(watcher.expect("hm/set/blind/position").await.text(), "67");
    assert_eq!(
        invoke(&harness, GO_TO_TILT_PERCENTAGE, go_to(10000)).await,
        Status::Success
    );
    assert_eq!(watcher.expect("hm/set/blind/tilt").await.text(), "0");

    // Open, close and stop are words.
    for (command, word, target) in [
        (DOWN_OR_CLOSE, "close", Some(10000)),
        (UP_OR_OPEN, "open", Some(0)),
        (STOP_MOTION, "stop", None),
    ] {
        assert_eq!(
            invoke(&harness, command, Value::Null).await,
            Status::Success
        );
        assert_eq!(watcher.expect("hm/set/blind/command").await.text(), word);
        if let Some(target) = target {
            assert_eq!(read(&harness, TARGET_LIFT), Some(Value::U16(target)));
            assert_eq!(read(&harness, TARGET_TILT), Some(Value::U16(target)));
        }
    }
    // The stop: the covering is where it was reported last, and does not move.
    assert_eq!(read(&harness, TARGET_LIFT), Some(Value::U16(2500)));
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(0)));

    // Out of range: the Matter status, and nothing for the source.
    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(10001)).await,
        Status::ConstraintError
    );
    let rest = watcher.collect(Duration::from_millis(300)).await;
    assert!(rest.is_empty(), "{rest:?}");
    harness.shutdown().await;
}

/// A covering as `Zigbee2MQTT` has it when it exposes a state only: one JSON object to set.
const STATE_ONLY_MAPPING: &str = "
source = \"z2m/0x01\"
[items.command]
set = \"z2m/Blind/set\"
path = \"/state\"
map = { OPEN = \"open\", CLOSE = \"close\", STOP = \"stop\" }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_covering_without_position_only_opens_closes_and_stops() {
    let (_source, mut watcher, harness) = start("z2m", STATE_ONLY_MAPPING, "z2m/#").await;
    // The retained `connected` of the source arrives first; it is not the adapter's.
    let _ = watcher.collect(Duration::from_millis(300)).await;
    // Lift only.
    assert_eq!(feature_map(&harness), 0x01);
    assert_eq!(read(&harness, CURRENT_LIFT), None);
    assert_eq!(read(&harness, TARGET_LIFT), None);

    for (command, word) in [
        (UP_OR_OPEN, "OPEN"),
        (DOWN_OR_CLOSE, "CLOSE"),
        (STOP_MOTION, "STOP"),
    ] {
        assert_eq!(
            invoke(&harness, command, Value::Null).await,
            Status::Success
        );
        let set = watcher.expect("z2m/Blind/set").await;
        assert_eq!(set.json(), json!({ "state": word }));
        // Nothing would say when such a covering arrives: it is never shown as moving.
        assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(0)));
    }
    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(5000)).await,
        Status::UnsupportedCommand
    );
    let rest = watcher.collect(Duration::from_millis(300)).await;
    assert!(rest.is_empty(), "{rest:?}");
    harness.shutdown().await;
}

/// A source that says itself whether the covering moves, in one JSON object with its position.
const MOVING_MAPPING: &str = "
source = \"z2m/0x02\"
[items.command]
set = \"z2m/Blind/set\"
path = \"/state\"
map = { OPEN = \"open\", CLOSE = \"close\", STOP = \"stop\" }
[items.position]
status = \"z2m/Blind\"
set = \"z2m/Blind/set\"
path = \"/position\"
scale = [0, 100]
invert = true
[items.moving]
status = \"z2m/Blind\"
path = \"/moving\"
map = { UP = \"opening\", DOWN = \"closing\", STOP = \"stopped\" }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_reports_its_movement_owns_the_status() {
    let (source, mut watcher, harness) = start("z2m", MOVING_MAPPING, "z2m/Blind/set").await;
    // Lift with a position; the movement is no cluster feature.
    assert_eq!(feature_map(&harness), 0x05);
    source
        .publish("z2m/Blind", r#"{"position":20,"moving":"STOP"}"#, false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(8000)).await;
    wait(&harness, TARGET_LIFT, Value::U16(8000)).await;

    // The command sets the target; whether the covering moves is the source's to say.
    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(1000)).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("z2m/Blind/set").await.json(),
        json!({ "position": 90 })
    );
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(0)));

    // On the way: the position changes, the target stays.
    source
        .publish("z2m/Blind", r#"{"position":50,"moving":"UP"}"#, false)
        .await;
    wait(&harness, OPERATIONAL_STATUS, Value::U8(OPENING)).await;
    wait(&harness, CURRENT_LIFT, Value::U16(5000)).await;
    assert_eq!(read(&harness, TARGET_LIFT), Some(Value::U16(1000)));

    // Stopped short of the target: where it is, is where it is meant to be.
    source
        .publish("z2m/Blind", r#"{"position":70,"moving":"STOP"}"#, false)
        .await;
    wait(&harness, OPERATIONAL_STATUS, Value::U8(0)).await;
    wait(&harness, CURRENT_LIFT, Value::U16(3000)).await;
    wait(&harness, TARGET_LIFT, Value::U16(3000)).await;

    // A word the map does not have changes nothing; the position of the message still counts.
    source
        .publish("z2m/Blind", r#"{"position":0,"moving":"DOWN"}"#, false)
        .await;
    wait(&harness, OPERATIONAL_STATUS, Value::U8(CLOSING)).await;
    source
        .publish("z2m/Blind", r#"{"position":5,"moving":"JAMMED"}"#, false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(9500)).await;
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(CLOSING)));
    harness.shutdown().await;
}

/// The covering of `PERCENT_MAPPING` with a travel timeout of one second, the least there is.
const TIMEOUT_MAPPING: &str = "
source = \"hm/blind\"
travel_timeout = 1
[items]
position = { scale = [0, 100], invert = true }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_covering_the_source_never_reports_stops_after_its_travel_timeout() {
    let (source, mut watcher, harness) = start("hm", TIMEOUT_MAPPING, "hm/set/#").await;
    source
        .publish("hm/status/blind/position", "100", false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(0)).await;

    assert_eq!(
        invoke(&harness, GO_TO_LIFT_PERCENTAGE, go_to(5000)).await,
        Status::Success
    );
    assert_eq!(watcher.expect("hm/set/blind/position").await.text(), "50");
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(CLOSING)));
    // The source says nothing more: the movement ends on its own, the target stays.
    wait(&harness, OPERATIONAL_STATUS, Value::U8(0)).await;
    assert_eq!(read(&harness, TARGET_LIFT), Some(Value::U16(5000)));
    assert_eq!(read(&harness, CURRENT_LIFT), Some(Value::U16(0)));

    // A late report is taken as it is.
    source
        .publish("hm/status/blind/position", "50", false)
        .await;
    wait(&harness, CURRENT_LIFT, Value::U16(5000)).await;
    assert_eq!(read(&harness, OPERATIONAL_STATUS), Some(Value::U8(0)));
}
