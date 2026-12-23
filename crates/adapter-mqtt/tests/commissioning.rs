//! The instance's `set` item for the commissioning window against an in-process broker: with
//! `commissioning_set = true` a message on `<name>/set/commissioning/window_open` reaches the
//! host's commissioning control; without the key the topic is not even subscribed.
//!
//! Every test starts its own broker, bridge and adapter. The adapter connects through a tap
//! that records what it subscribes, and a recording host stands in for the service.

#![cfg(feature = "role-bridge")]

mod support;

use std::sync::Arc;

use matter_rs_adapter_api::testing::{CommissioningRequest, RecordingCommissioning};
use matter_rs_adapter_api::{AdapterId, Health, WindowDuration};
use matter_rs_bridge::DeviceKind;
use matter_rs_engine::Value;

use support::{
    BRIDGED_DEVICE, Harness, LogCapture, MEASURED, ON_OFF, REACHABLE, Request, Tap, TestClient,
    WAIT, config, device, start_broker,
};

const LAMP: u16 = 2;
const SET_TOPIC: &str = "matter/set/commissioning/window_open";

fn open(seconds: u64) -> CommissioningRequest {
    CommissioningRequest::Open {
        requester: AdapterId::new("mqtt", "test"),
        duration: WindowDuration::from_seconds(seconds).expect("a valid duration"),
    }
}

fn close() -> CommissioningRequest {
    CommissioningRequest::Close {
        requester: AdapterId::new("mqtt", "test"),
    }
}

/// Starts the adapter with one light behind a tap and a recording host, and waits until the
/// light is reachable. The adapter subscribes every topic in one request, so from then on its
/// subscriptions stand, the one of the `set` item included.
async fn start(extra: &str) -> (TestClient, Tap, Harness, RecordingCommissioning) {
    let port = start_broker();
    let source = TestClient::connect(port, "hue").await;
    source.publish("hue/connected", "2", true).await;
    source.publish("hue/status/lamp/on_off", "true", true).await;
    // A retained `set` from some earlier time: it must never open a window.
    source.publish(SET_TOPIC, "true", true).await;
    let tap = Tap::start(port).await;
    let lamp = device("lamp", DeviceKind::OnOffLight, "source = \"hue/lamp\"\n");
    let harness = Harness::start(config(tap.port, extra), vec![lamp]).await;
    let host = RecordingCommissioning::new();
    harness
        .supervisor
        .set_commissioning_host(Arc::new(host.clone()));
    harness.wait_health(&Health::Healthy).await;
    harness
        .wait_value(LAMP, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    (source, tap, harness, host)
}

async fn requests(host: &RecordingCommissioning, count: usize) -> Vec<CommissioningRequest> {
    tokio::time::timeout(WAIT, host.wait_for(count))
        .await
        .unwrap_or_else(|_| panic!("{count} requests reach the host; got {:?}", host.requests()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_reaches_the_host_when_switched_on() {
    let capture = LogCapture::install();
    let (source, tap, harness, host) = start("commissioning_set = true").await;
    assert!(
        tap.requests()
            .contains(&Request::Subscribe(SET_TOPIC.to_owned())),
        "{:?}",
        tap.requests()
    );

    // Every form of a request, in the order sent; the refused payloads in between leave no
    // trace at the host, and neither does the retained message from before the start.
    for payload in [
        "true",
        "false",
        "300",
        "60",
        "open",
        "",
        r#"{"val": 600}"#,
        "1",
        "0",
        "901",
        r#"{"val": "180", "ts": 1}"#,
    ] {
        source.publish(SET_TOPIC, payload, false).await;
    }
    let expected = [
        open(900),
        close(),
        open(300),
        open(600),
        open(900),
        close(),
        open(180),
    ];
    assert_eq!(requests(&host, expected.len()).await, expected);

    // A refusal of the host is logged and costs nothing else: the adapter stays healthy and
    // takes the next request.
    host.refuse(true);
    source.publish(SET_TOPIC, "true", false).await;
    requests(&host, expected.len() + 1).await;
    host.refuse(false);
    source.publish(SET_TOPIC, "false", false).await;
    let all = requests(&host, expected.len() + 2).await;
    assert_eq!(all.len(), expected.len() + 2, "{all:?}");
    assert_eq!(all[expected.len()..], [open(900), close()]);
    assert_eq!(harness.health(), Health::Healthy);

    let lines = capture.lines().join("\n");
    for refused in [
        "retained message on matter/set/commissioning/window_open ignored (payload true)",
        "window_open refused (payload 60): 60 is not a duration a commissioning window can have",
        "window_open refused (payload 901): 901 is not a duration",
        "window_open refused (payload open): the payload is neither a boolean",
        "window_open refused (payload ): the payload is empty",
        "window_open failed (payload true): internal adapter error: the test host refuses",
    ] {
        assert!(
            lines.contains(refused),
            "{refused:?} is not logged:\n{lines}"
        );
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_is_not_subscribed_by_default() {
    let (source, tap, harness, host) = start("").await;
    assert!(
        !tap.requests()
            .iter()
            .any(|request| matches!(request, Request::Subscribe(topic) if topic.contains("/set/"))),
        "{:?}",
        tap.requests()
    );
    // A request all the same, then a value of the light: once the value has arrived, the
    // request would have too.
    source.publish(SET_TOPIC, "true", false).await;
    source
        .publish("hue/status/lamp/on_off", "false", true)
        .await;
    harness
        .wait_value(LAMP, ON_OFF, MEASURED, &Value::Bool(false))
        .await;
    assert_eq!(host.requests(), []);
    harness.shutdown().await;
}
