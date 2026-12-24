//! Buttons and remotes against an in-process broker: the action values of a source become the
//! Switch cluster events of `generic-switch` parts, through the `events` table of the mapping.
//!
//! Every test starts its own broker, bridge and adapter. A test client plays the source: an
//! adapter that publishes one JSON object per device, with an `action` value when a button is
//! used, as `Zigbee2MQTT` does.

#![cfg(feature = "role-bridge")]

mod support;

use matter_rs_adapter_mqtt::PartDefinition;
use matter_rs_bridge::{DeviceKey, DeviceKind};
use matter_rs_engine::testing::EmittedEvent;
use matter_rs_engine::{AttributeId, ClusterId, EndpointId, EventId, Value};

use support::{BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, device, start_broker};

const SWITCH: ClusterId = ClusterId::new(0x003B);
const CURRENT_POSITION: AttributeId = AttributeId::new(0x0001);
const MULTI_PRESS_MAX: AttributeId = AttributeId::new(0x0002);
const INITIAL_PRESS: u32 = 0x01;
const LONG_PRESS: u32 = 0x02;
const SHORT_RELEASE: u32 = 0x03;
const LONG_RELEASE: u32 = 0x04;
const MULTI_PRESS_ONGOING: u32 = 0x05;
const MULTI_PRESS_COMPLETE: u32 = 0x06;

/// The endpoint of a single device that is the only one of its adapter.
const BUTTON: u16 = 2;

/// A switch event as the engine records it: the event id, the position and, for the
/// multi-press events, the count.
type Seen = (u32, u8, Option<u8>);

const fn initial() -> Seen {
    (INITIAL_PRESS, 1, None)
}
const fn short_release() -> Seen {
    (SHORT_RELEASE, 1, None)
}
const fn long_press() -> Seen {
    (LONG_PRESS, 1, None)
}
const fn long_release() -> Seen {
    (LONG_RELEASE, 1, None)
}
const fn ongoing(count: u8) -> Seen {
    (MULTI_PRESS_ONGOING, 1, Some(count))
}
const fn complete(count: u8) -> Seen {
    (MULTI_PRESS_COMPLETE, 1, Some(count))
}

fn emitted(endpoint: u16, (event, position, count): Seen) -> EmittedEvent {
    let mut fields = vec![(0, Value::U8(position))];
    fields.extend(count.map(|count| (1, Value::U8(count))));
    EmittedEvent {
        endpoint: EndpointId::new(endpoint),
        cluster: SWITCH,
        event: EventId::new(event),
        payload: Value::Struct(fields),
    }
}

/// The Switch cluster of an endpoint: its feature map and the events it lists.
fn switch_cluster(harness: &Harness, endpoint: u16) -> (u32, Vec<u32>) {
    harness
        .fake
        .endpoints()
        .into_iter()
        .find(|description| description.id == EndpointId::new(endpoint))
        .and_then(|description| {
            description
                .cluster(SWITCH)
                .map(|c| (c.feature_map, c.events.iter().map(|e| e.raw()).collect()))
        })
        .expect("the endpoint has the Switch cluster")
}

/// The Switch cluster events the engine has seen for an endpoint, in order.
fn switch_events(harness: &Harness, endpoint: u16) -> Vec<EmittedEvent> {
    harness
        .fake
        .event_log()
        .into_iter()
        .filter(|event| event.endpoint == EndpointId::new(endpoint) && event.cluster == SWITCH)
        .collect()
}

/// Waits until the endpoint has reported exactly `expected`, and fails with what it reported
/// otherwise.
async fn wait_events(harness: &Harness, endpoint: u16, expected: &[Seen]) {
    let expected: Vec<EmittedEvent> = expected
        .iter()
        .map(|seen| emitted(endpoint, *seen))
        .collect();
    harness
        .wait_for(|| switch_events(harness, endpoint).len() >= expected.len())
        .await;
    assert_eq!(switch_events(harness, endpoint), expected);
}

const BUTTON_MAPPING: &str = "
source = \"z2m/0x01\"
[events]
status = \"z2m/Button\"
path = \"/action\"
map = { single = \"press\", double = \"multi-press-2\", triple = \"multi-press-3\", hold = \"long-press\", release = \"long-release\" }
";

fn action(value: &str) -> String {
    format!("{{\"action\":\"{value}\",\"battery\":91,\"linkquality\":120}}")
}

/// Starts the broker, a source with `z2m/connected` = 2 retained and whatever `before` puts on
/// the broker first, then the adapter with `devices`; waits until the device on `endpoint` is
/// reachable. The source's `connected` item arrives through the same subscription as the
/// action topics, so from then on a published action is a live message for the adapter.
async fn start(
    devices: Vec<matter_rs_adapter_mqtt::DeviceDefinition>,
    endpoint: u16,
    before: &[(&str, &str)],
) -> (TestClient, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, "z2m").await;
    source.publish("z2m/connected", "2", true).await;
    for (topic, payload) in before {
        source.publish(topic, payload, true).await;
    }
    let harness = Harness::start(config(port, ""), devices).await;
    harness
        .wait_value(endpoint, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
    (source, harness)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_event_kind_becomes_its_switch_cluster_sequence() {
    let button = device("button", DeviceKind::GenericSwitch, BUTTON_MAPPING);
    let (source, harness) = start(vec![button], BUTTON, &[]).await;
    let read = |attribute: AttributeId| {
        harness
            .fake
            .read(EndpointId::new(BUTTON), SWITCH, attribute)
    };
    // Every gesture of the table: momentary with release, long press and multi-press.
    assert_eq!(
        switch_cluster(&harness, BUTTON),
        (
            0x1E,
            vec![
                INITIAL_PRESS,
                LONG_PRESS,
                SHORT_RELEASE,
                LONG_RELEASE,
                MULTI_PRESS_ONGOING,
                MULTI_PRESS_COMPLETE
            ]
        )
    );
    // The largest press count of the table; a switch with nothing but events is reachable as
    // soon as its source is.
    assert_eq!(read(MULTI_PRESS_MAX), Some(Value::U8(3)));
    assert_eq!(read(CURRENT_POSITION), Some(Value::U8(0)));
    assert!(switch_events(&harness, BUTTON).is_empty());

    let mut expected = vec![initial(), short_release(), complete(1)];
    source.publish("z2m/Button", &action("single"), false).await;
    wait_events(&harness, BUTTON, &expected).await;

    expected.extend([
        initial(),
        short_release(),
        initial(),
        ongoing(2),
        short_release(),
        complete(2),
    ]);
    source.publish("z2m/Button", &action("double"), false).await;
    wait_events(&harness, BUTTON, &expected).await;

    expected.extend([
        initial(),
        short_release(),
        initial(),
        ongoing(2),
        short_release(),
        initial(),
        ongoing(3),
        short_release(),
        complete(3),
    ]);
    source.publish("z2m/Button", &action("triple"), false).await;
    wait_events(&harness, BUTTON, &expected).await;
    assert_eq!(read(CURRENT_POSITION), Some(Value::U8(0)));

    // A long press holds the button until its release.
    expected.extend([initial(), long_press()]);
    source.publish("z2m/Button", &action("hold"), false).await;
    wait_events(&harness, BUTTON, &expected).await;
    assert_eq!(read(CURRENT_POSITION), Some(Value::U8(1)));

    expected.push(long_release());
    source
        .publish("z2m/Button", &action("release"), false)
        .await;
    wait_events(&harness, BUTTON, &expected).await;
    assert_eq!(read(CURRENT_POSITION), Some(Value::U8(0)));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_empty_and_unknown_actions_are_no_events() {
    let capture = support::LogCapture::install();
    let button = device("quiet-button", DeviceKind::GenericSwitch, BUTTON_MAPPING);
    // A press from before the adapter subscribed is still retained at the broker.
    let (source, harness) = start(vec![button], BUTTON, &[("z2m/Button", &action("single"))]).await;

    for payload in [
        // The source cleared the action, or reports something else on the device's topic.
        action(""),
        String::from("{\"battery\":90}"),
        String::from("{\"action\":null}"),
        String::new(),
        String::from("single"),
        // Values the table does not list, one of them twice.
        action("shake"),
        action("shake"),
        action("SHAKE"),
        action("tilt"),
        // A release that ends no long press.
        action("release"),
    ] {
        source.publish("z2m/Button", &payload, false).await;
    }
    // The broker delivers in order: once the double press is there, everything before it
    // was read, and none of it was an event.
    source.publish("z2m/Button", &action("double"), false).await;
    wait_events(
        &harness,
        BUTTON,
        &[
            initial(),
            short_release(),
            initial(),
            ongoing(2),
            short_release(),
            complete(2),
        ],
    )
    .await;
    harness.shutdown().await;

    let lines: Vec<String> = capture
        .lines()
        .into_iter()
        .filter(|line| line.contains("quiet-button:"))
        .collect();
    let unknown = |value: &str| {
        lines
            .iter()
            .filter(|line| {
                line.starts_with("DEBUG")
                    && line.to_lowercase().contains(&format!("action `{value}`"))
                    && line.contains("is in no events table")
            })
            .count()
    };
    // Once per value, whatever its case.
    assert_eq!(unknown("shake"), 1, "{lines:#?}");
    assert_eq!(unknown("tilt"), 1, "{lines:#?}");
    assert!(
        lines.iter().any(|line| line.starts_with("DEBUG")
            && line.contains("retained action `single`")
            && line.contains("is no event")),
        "{lines:#?}"
    );
}

/// A remote with two buttons and a thermometer in between: three parts below one parent.
fn remote() -> matter_rs_adapter_mqtt::DeviceDefinition {
    let part = |kind, label: Option<&str>| PartDefinition {
        kind,
        label: label.map(str::to_owned),
        name: None,
    };
    matter_rs_adapter_mqtt::DeviceDefinition {
        layout: matter_rs_bridge::Layout::Composed,
        key: DeviceKey::new("remote").expect("a valid key"),
        name: String::from("Remote"),
        parts: vec![
            part(DeviceKind::GenericSwitch, Some("1")),
            part(DeviceKind::TemperatureSensor, None),
            part(DeviceKind::GenericSwitch, Some("2")),
        ],
        mapping: std::sync::Arc::new(
            toml::from_str(
                "
source = \"z2m/0x02\"
[[parts]]
events = { status = \"z2m/Remote\", path = \"/action\", map = { \"1_single\" = \"press\", \"1_hold\" = \"long-press\", \"1_release\" = \"long-release\" } }
[[parts]]
items = { temperature = { status = \"z2m/Remote\", path = \"/temperature\", factor = 100 } }
[[parts]]
events = { status = \"z2m/Remote\", path = \"/action\", map = { \"2_single\" = \"press\", \"2_double\" = \"multi-press-2\" } }
",
            )
            .expect("the mapping parses"),
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_button_of_a_remote_is_its_own_part() {
    const PARENT: u16 = 2;
    const FIRST: u16 = 3;
    const THERMOMETER: u16 = 4;
    const SECOND: u16 = 5;
    let capture = support::LogCapture::install();
    // The temperature is required for the device to be reachable.
    let (source, harness) = start(
        vec![remote()],
        PARENT,
        &[("z2m/Remote", "{\"temperature\":20.5}")],
    )
    .await;
    let position = |endpoint: u16| {
        harness
            .fake
            .read(EndpointId::new(endpoint), SWITCH, CURRENT_POSITION)
    };
    let multi_press_max = |endpoint: u16| {
        harness
            .fake
            .read(EndpointId::new(endpoint), SWITCH, MULTI_PRESS_MAX)
    };
    // Each button has the features of its own table: the first holds but counts no
    // presses, the second counts presses but is never held.
    assert_eq!(
        switch_cluster(&harness, FIRST),
        (
            0x0E,
            vec![INITIAL_PRESS, LONG_PRESS, SHORT_RELEASE, LONG_RELEASE]
        )
    );
    assert_eq!(
        switch_cluster(&harness, SECOND),
        (
            0x16,
            vec![
                INITIAL_PRESS,
                SHORT_RELEASE,
                MULTI_PRESS_ONGOING,
                MULTI_PRESS_COMPLETE
            ]
        )
    );
    assert_eq!(multi_press_max(FIRST), None);
    assert_eq!(multi_press_max(SECOND), Some(Value::U8(2)));

    let publish = |value: &'static str| {
        let source = &source;
        async move {
            source
                .publish(
                    "z2m/Remote",
                    &format!("{{\"action\":\"{value}\",\"temperature\":21}}"),
                    false,
                )
                .await;
        }
    };
    publish("2_double").await;
    wait_events(
        &harness,
        SECOND,
        &[
            initial(),
            short_release(),
            initial(),
            ongoing(2),
            short_release(),
            complete(2),
        ],
    )
    .await;
    publish("1_hold").await;
    wait_events(&harness, FIRST, &[initial(), long_press()]).await;
    assert_eq!(position(FIRST), Some(Value::U8(1)));
    assert_eq!(position(SECOND), Some(Value::U8(0)));

    // The other button is used while the first is held: each keeps its own state.
    publish("2_single").await;
    publish("1_release").await;
    wait_events(&harness, FIRST, &[initial(), long_press(), long_release()]).await;
    wait_events(
        &harness,
        SECOND,
        &[
            initial(),
            short_release(),
            initial(),
            ongoing(2),
            short_release(),
            complete(2),
            initial(),
            short_release(),
            complete(1),
        ],
    )
    .await;
    // The state message that carries an action is a value for the thermometer as well.
    harness
        .wait_value(
            THERMOMETER,
            ClusterId::new(0x0402),
            AttributeId::new(0x0000),
            &Value::I16(2100),
        )
        .await;
    assert!(switch_events(&harness, THERMOMETER).is_empty());
    assert!(switch_events(&harness, PARENT).is_empty());
    harness.shutdown().await;

    // A value of the other button is not an unknown value.
    let unknown: Vec<String> = capture
        .lines()
        .into_iter()
        .filter(|line| line.contains("remote:") && line.contains("is in no events table"))
        .collect();
    assert!(unknown.is_empty(), "{unknown:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_button_under_the_convention_reads_plain_and_object_payloads() {
    let button = device(
        "wall",
        DeviceKind::GenericSwitch,
        "source = \"z2m/wall\"\nevents = { map = { \"1\" = \"press\", long = \"long-press\", up = \"long-release\" } }\n",
    );
    let (source, harness) = start(vec![button], BUTTON, &[]).await;
    // No multi-press in the table: no `MultiPressMax`, and a press ends with its release.
    assert_eq!(switch_cluster(&harness, BUTTON).0, 0x0E);
    assert_eq!(
        harness
            .fake
            .read(EndpointId::new(BUTTON), SWITCH, MULTI_PRESS_MAX),
        None
    );
    // A number, as text.
    source.publish("z2m/status/wall/action", "1", false).await;
    let mut expected = vec![initial(), short_release()];
    wait_events(&harness, BUTTON, &expected).await;
    // The mqtt-smarthome object form.
    source
        .publish(
            "z2m/status/wall/action",
            "{\"val\":\"LONG\",\"ts\":1,\"lc\":1}",
            false,
        )
        .await;
    expected.extend([initial(), long_press()]);
    wait_events(&harness, BUTTON, &expected).await;
    // A press while the button is held: the release the source left out comes first.
    source.publish("z2m/status/wall/action", "1", false).await;
    expected.extend([long_release(), initial(), short_release()]);
    wait_events(&harness, BUTTON, &expected).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_button_that_only_presses_reports_press_and_release() {
    let button = device(
        "doorbell",
        DeviceKind::GenericSwitch,
        "source = \"z2m/0x03\"\nevents = { status = \"z2m/Doorbell\", path = \"/action\", map = { single = \"press\" } }\n",
    );
    let (source, harness) = start(vec![button], BUTTON, &[]).await;
    // Momentary with release, nothing else.
    assert_eq!(
        switch_cluster(&harness, BUTTON),
        (0x06, vec![INITIAL_PRESS, SHORT_RELEASE])
    );
    assert_eq!(
        harness
            .fake
            .read(EndpointId::new(BUTTON), SWITCH, MULTI_PRESS_MAX),
        None
    );
    source
        .publish("z2m/Doorbell", &action("single"), false)
        .await;
    let mut expected = vec![initial(), short_release()];
    wait_events(&harness, BUTTON, &expected).await;
    // A second press is a press of its own, never counted.
    source
        .publish("z2m/Doorbell", &action("single"), false)
        .await;
    expected.extend([initial(), short_release()]);
    wait_events(&harness, BUTTON, &expected).await;
    harness.shutdown().await;
}
