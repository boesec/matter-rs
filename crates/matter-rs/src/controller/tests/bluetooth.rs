//! Bluetooth in the controller of the service, on the fake engine: where a request looks,
//! which network a device is given, what the state says about a radio that cannot be used,
//! and that the network goes on working without one.

use std::time::Duration;

use matter_rs_engine::testing::{FakeDevice, FakeDeviceConfig, FakeReach};
use matter_rs_engine::{
    AttestationPolicy, BluetoothFault, BluetoothState, NetworkCredentials, NetworkKind, Secret,
};
use serde_json::{Value, json};

use super::{Lines, World, code_of, ended, settings, subscribed, until};
use crate::control::protocol::{ErrorCode, ExposureArgs, Over, Request, WifiArgs, request_from};
use crate::controller::{ControllerService, Order, Radio, Settings};

const SSID: &str = "home-of-the-test";
const PASSWORD: &str = "wifi-password-of-the-test";

/// Settings with Bluetooth switched on and, with `wifi`, the world's network as the default.
fn with_radio(wifi: bool) -> Settings {
    Settings {
        radio: Radio::Enabled { adapter: None },
        wifi: wifi.then(|| NetworkCredentials::wifi(SSID, PASSWORD)),
        ..settings(8, AttestationPolicy::strict())
    }
}

impl World {
    /// A world whose Wi-Fi network is the one of the test.
    fn with_wifi() -> Self {
        let world = Self::new();
        world
            .fake
            .accept_network(NetworkCredentials::wifi(SSID, PASSWORD));
        world
    }

    /// A light that is in radio range only and joins a Wi-Fi network.
    fn wifi_light(&self, discriminator: u16) -> FakeDevice {
        self.fake.add_device(
            FakeDeviceConfig::light(discriminator).reached(FakeReach::Bluetooth {
                network: Some(NetworkKind::Wifi),
            }),
        )
    }
}

fn discover(over: Option<Over>) -> Request {
    Request::Discover {
        window: Some(Duration::from_secs(1)),
        discriminator: None,
        vendor_id: None,
        product_id: None,
        over,
        announce: false,
    }
}

/// The request the management API makes of a body of `POST /controller/discover`, served;
/// the seconds the answer says it listened.
async fn listened(service: &ControllerService, body: Value) -> Value {
    let Value::Object(arguments) = body else {
        panic!("a body is an object");
    };
    let request = request_from("discover", &arguments).expect("a request");
    let found = service.call(request).await.expect("a discovery");
    found["window_s"].clone()
}

#[tokio::test(start_paused = true)]
async fn a_search_without_a_window_is_longer_when_it_includes_bluetooth() {
    let world = World::new();
    let host = world.start_with(with_radio(false)).await;
    let service = host.service();
    for (body, seconds) in [
        (json!({}), 15),
        (json!({"over": "both"}), 15),
        (json!({"over": "bluetooth"}), 15),
        (json!({"over": "network"}), 5),
        (json!({"window_s": null}), 15),
    ] {
        assert_eq!(listened(&service, body.clone()).await, seconds, "{body}");
    }
    // A window that is given is used as it is, shorter or longer than either default.
    for over in ["network", "bluetooth", "both"] {
        for seconds in [2, 5, 15, 30] {
            let body = json!({"over": over, "window_s": seconds});
            assert_eq!(listened(&service, body.clone()).await, seconds, "{body}");
        }
    }
    // Switched on, but no radio right now: only the network is searched.
    world
        .fake
        .set_bluetooth(BluetoothState::Unavailable(BluetoothFault::NoRemoteRadio));
    assert_eq!(listened(&service, json!({})).await, 5);
    assert_eq!(listened(&service, json!({"over": "both"})).await, 5);
    // A radio that comes, as a lent one does, is searched at once, and as long.
    world.fake.set_bluetooth(BluetoothState::Ready);
    assert_eq!(listened(&service, json!({})).await, 15);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_search_without_bluetooth_keeps_the_short_window() {
    let world = World::new();
    for radio in [Radio::NotBuilt, Radio::Disabled] {
        let host = world
            .start_with(Settings {
                radio,
                ..settings(8, AttestationPolicy::strict())
            })
            .await;
        let service = host.service();
        for body in [
            json!({}),
            json!({"over": "both"}),
            json!({"over": "network"}),
        ] {
            assert_eq!(listened(&service, body.clone()).await, 5, "{body}");
        }
        assert_eq!(listened(&service, json!({"window_s": 20})).await, 20);
        host.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_search_names_where_it_looked_and_why_not_over_bluetooth() {
    let world = World::new();
    let found = async |service: &ControllerService, body: Value| {
        let Value::Object(arguments) = body else {
            panic!("a body is an object");
        };
        let request = request_from("discover", &arguments).expect("a request");
        service.call(request).await.expect("a discovery")
    };
    let host = world.start_with(with_radio(false)).await;
    let service = host.service();
    let anywhere = [
        json!({}),
        json!({"over": "both"}),
        json!({"window_s": 1}),
        json!({"over": "both", "window_s": 1}),
    ];
    for body in &anywhere {
        let answer = found(&service, body.clone()).await;
        assert_eq!(answer["over"], "both", "{body}: {answer}");
        assert_eq!(answer["not_searched"], Value::Null, "{body}: {answer}");
    }
    let answer = found(&service, json!({"over": "bluetooth"})).await;
    assert_eq!(answer["over"], "bluetooth");
    assert_eq!(answer["not_searched"], Value::Null);

    // No radio right now: only the network was searched, whatever the request says of the
    // window, and the answer says why.
    world
        .fake
        .set_bluetooth(BluetoothState::Unavailable(BluetoothFault::NoAdapter));
    for body in &anywhere {
        let answer = found(&service, body.clone()).await;
        assert_eq!(answer["over"], "network", "{body}: {answer}");
        let missed = &answer["not_searched"];
        assert_eq!(missed["over"], "bluetooth", "{body}: {answer}");
        assert_eq!(missed["reason"], "no-adapter", "{body}: {answer}");
        assert!(
            missed["message"]
                .as_str()
                .is_some_and(|m| m.contains("adapter")),
            "{answer}"
        );
    }
    // Who asks for the network misses nothing.
    let answer = found(&service, json!({"over": "network"})).await;
    assert_eq!(answer["over"], "network");
    assert_eq!(answer["not_searched"], Value::Null);
    host.stop().await;

    // Without Bluetooth in the service the usual search is one of the network, and only who
    // names Bluetooth is told that there is none.
    for (radio, reason) in [
        (Radio::NotBuilt, "not-built"),
        (Radio::Disabled, "disabled"),
    ] {
        let host = world
            .start_with(Settings {
                radio,
                ..settings(8, AttestationPolicy::strict())
            })
            .await;
        let service = host.service();
        let answer = found(&service, json!({})).await;
        assert_eq!(answer["over"], "network");
        assert_eq!(answer["not_searched"], Value::Null, "{answer}");
        let answer = found(&service, json!({"over": "both"})).await;
        assert_eq!(answer["over"], "network");
        assert_eq!(answer["not_searched"]["reason"], reason, "{answer}");
        host.stop().await;
    }
}

fn commission(device: &FakeDevice, over: Option<Over>, wifi: Option<(&str, &str)>) -> Request {
    Request::Commission {
        code: device.manual_code(),
        label: None,
        exposure: ExposureArgs::default(),
        over,
        thread: None,
        wifi: wifi.map(|(ssid, password)| WifiArgs {
            ssid: Secret::new(String::from(ssid)),
            password: Secret::new(String::from(password)),
        }),
    }
}

/// Runs the commissioning to its end; the commissioning as answers carry it.
async fn run(service: &ControllerService, request: Request) -> Value {
    let started = service
        .call(request)
        .await
        .expect("the commissioning starts");
    ended(service, started["id"].as_u64().expect("an id")).await
}

async fn bluetooth(service: &ControllerService) -> Value {
    service.call(Request::State).await.expect("the state")["bluetooth"].clone()
}

fn media(found: &Value) -> Vec<&str> {
    found["devices"]
        .as_array()
        .expect("devices")
        .iter()
        .map(|device| device["medium"].as_str().expect("a medium"))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_state_says_why_bluetooth_cannot_be_used_and_when_it_can_again() {
    let world = World::new();
    // What the build and the configuration say comes first, whatever the system has.
    for (radio, reason) in [
        (Radio::NotBuilt, "not-built"),
        (Radio::Disabled, "disabled"),
    ] {
        let host = world
            .start_with(Settings {
                radio,
                ..settings(8, AttestationPolicy::strict())
            })
            .await;
        let state = bluetooth(&host.service()).await;
        assert_eq!(state["enabled"], false, "{state}");
        assert_eq!(state["available"], false, "{state}");
        assert_eq!(state["reason"], reason, "{state}");
        assert!(state["message"].is_string(), "{state}");
        host.stop().await;
    }

    let host = world
        .start_with(Settings {
            radio: Radio::Enabled {
                adapter: Some(String::from("hci1")),
            },
            ..settings(8, AttestationPolicy::strict())
        })
        .await;
    let service = host.service();
    assert_eq!(
        bluetooth(&service).await,
        json!({
            "enabled": true,
            "adapter": "hci1",
            "available": true,
            "reason": null,
            "message": null,
            "default_wifi": false,
            "lent": null,
        })
    );
    // Each thing that can be wrong with the system has its own name, and the controller
    // goes on running through all of them.
    for (fault, reason, word) in [
        (BluetoothFault::NoAdapter, "no-adapter", "adapter"),
        (
            BluetoothFault::ServiceUnreachable,
            "service-unreachable",
            "does not answer",
        ),
        (BluetoothFault::AccessDenied, "access-denied", "D-Bus"),
        (
            BluetoothFault::NoRemoteRadio,
            "no-remote-radio",
            "matter-rs nodes radio open",
        ),
        (BluetoothFault::Failed, "failed", "log"),
    ] {
        world.fake.set_bluetooth(BluetoothState::Unavailable(fault));
        let state = service.call(Request::State).await.expect("the state");
        assert_eq!(state["state"], "running", "{state}");
        let state = &state["bluetooth"];
        assert_eq!(state["enabled"], true, "{state}");
        assert_eq!(state["available"], false, "{state}");
        assert_eq!(state["reason"], reason, "{state}");
        assert!(
            state["message"].as_str().is_some_and(|m| m.contains(word)),
            "{state}"
        );
    }
    // An adapter that is plugged in later is seen: nothing was remembered.
    world.fake.set_bluetooth(BluetoothState::Ready);
    assert_eq!(bluetooth(&service).await["available"], true);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn without_a_radio_the_network_goes_on_and_bluetooth_alone_names_the_reason() {
    let world = World::with_wifi();
    let host = world.start_with(with_radio(true)).await;
    let service = host.service();
    world
        .fake
        .set_bluetooth(BluetoothState::Unavailable(BluetoothFault::NoAdapter));
    let on_network = world.light(1);
    let in_range = world.wifi_light(2);

    // The default is both ways, and both ways without a radio is the network.
    for over in [None, Some(Over::Both), Some(Over::Network)] {
        let found = service.call(discover(over)).await.expect("a discovery");
        assert_eq!(media(&found), ["network"], "{over:?}: {found}");
    }
    let refused = service
        .call(discover(Some(Over::Bluetooth)))
        .await
        .expect_err("no radio");
    assert_eq!(refused.code, ErrorCode::BluetoothUnavailable);
    assert_eq!(refused.details["reason"], "no-adapter");

    let commissioned = run(&service, commission(&on_network, None, None)).await;
    assert_eq!(commissioned["state"], "succeeded", "{commissioned}");
    // Bluetooth alone is refused before a commissioning begins: the last one stays the last.
    let refused = service
        .call(commission(&in_range, Some(Over::Bluetooth), None))
        .await
        .expect_err("no radio");
    assert_eq!(refused.code, ErrorCode::BluetoothUnavailable);
    assert_eq!(refused.details["reason"], "no-adapter");
    let state = service.state().await;
    assert_eq!(state["commissioning"]["id"], commissioned["id"], "{state}");

    // The adapter is plugged in: the same request works, without a restart.
    world.fake.set_bluetooth(BluetoothState::Ready);
    let found = service
        .call(discover(Some(Over::Bluetooth)))
        .await
        .expect("a discovery");
    assert_eq!(media(&found), ["bluetooth"], "{found}");
    let commissioned = run(&service, commission(&in_range, Some(Over::Bluetooth), None)).await;
    assert_eq!(commissioned["state"], "succeeded", "{commissioned}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn bluetooth_alone_is_refused_where_it_is_not_built_or_not_switched_on() {
    let world = World::with_wifi();
    for (radio, reason) in [
        (Radio::NotBuilt, "not-built"),
        (Radio::Disabled, "disabled"),
    ] {
        let host = world
            .start_with(Settings {
                radio,
                ..settings(8, AttestationPolicy::strict())
            })
            .await;
        let service = host.service();
        let on_network = world.light(1);
        let in_range = world.wifi_light(2);

        let refused = service
            .call(discover(Some(Over::Bluetooth)))
            .await
            .expect_err("no Bluetooth");
        assert_eq!(refused.code, ErrorCode::BluetoothUnavailable);
        assert_eq!(refused.details["reason"], reason);
        // Refused before a commissioning exists: nothing was started.
        let refused = service
            .call(commission(&in_range, Some(Over::Bluetooth), None))
            .await
            .expect_err("no Bluetooth");
        assert_eq!(refused.code, ErrorCode::BluetoothUnavailable);
        assert_eq!(refused.details["reason"], reason);
        let state = service.call(Request::State).await.expect("the state");
        assert_eq!(state["commissioning"], Value::Null, "{state}");

        // The fake has a radio, and the service does not use it: only the network is
        // looked at, also when both are asked for.
        for over in [None, Some(Over::Both), Some(Over::Network)] {
            let found = service.call(discover(over)).await.expect("a discovery");
            assert_eq!(found["over"], "network", "{found}");
            assert_eq!(media(&found), ["network"], "{over:?}: {found}");
        }
        let commissioned = run(&service, commission(&on_network, Some(Over::Both), None)).await;
        assert_eq!(commissioned["state"], "succeeded", "{commissioned}");
        host.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_device_found_over_bluetooth_is_given_the_default_network() {
    let world = World::with_wifi();
    let host = world.start_with(with_radio(true)).await;
    let service = host.service();
    let light = world.wifi_light(1);
    assert!(!light.is_on_network());
    assert_eq!(bluetooth(&service).await["default_wifi"], true);

    let found = service.call(discover(None)).await.expect("a discovery");
    assert_eq!(found["over"], "both", "{found}");
    assert_eq!(media(&found), ["bluetooth"], "{found}");

    // Nothing is said about where to look or which network: both ways, the default one.
    let commissioned = run(&service, commission(&light, None, None)).await;
    assert_eq!(commissioned["state"], "succeeded", "{commissioned}");
    let steps: Vec<&str> = commissioned["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for step in [
        "connecting-bluetooth",
        "configuring-network",
        "joining-network",
    ] {
        assert!(steps.contains(&step), "{step} in {steps:?}");
    }
    assert!(light.is_on_network());
    assert!(world.fake.bluetooth_is_idle());
    let node = commissioned["node"].as_u64().expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_commissioning_names_its_own_network_or_fails_by_name() {
    let world = World::with_wifi();
    // The default is a network the world does not have.
    let host = world
        .start_with(Settings {
            wifi: Some(NetworkCredentials::wifi("elsewhere", "another-password")),
            ..with_radio(false)
        })
        .await;
    let service = host.service();

    let light = world.wifi_light(1);
    let wrong = run(
        &service,
        commission(
            &light,
            Some(Over::Bluetooth),
            Some((SSID, "not-the-password")),
        ),
    )
    .await;
    assert_eq!(wrong["state"], "failed", "{wrong}");
    assert_eq!(wrong["error"]["code"], "network_refused", "{wrong}");
    assert_eq!(wrong["error"]["kind"], "wifi", "{wrong}");
    assert!(!light.is_on_network());

    let named = run(&service, commission(&light, None, Some((SSID, PASSWORD)))).await;
    assert_eq!(named["state"], "succeeded", "{named}");
    assert!(light.is_on_network());
    host.stop().await;

    // Without any network a device that needs one is refused, by name.
    let host = world.start_with(with_radio(false)).await;
    let service = host.service();
    let second = world.wifi_light(2);
    let missing = run(&service, commission(&second, None, None)).await;
    assert_eq!(missing["state"], "failed", "{missing}");
    assert_eq!(
        missing["error"]["code"], "network_credentials_missing",
        "{missing}"
    );
    assert_eq!(missing["error"]["kind"], "wifi", "{missing}");
    // A network no device could take never reaches a device.
    let invalid = service
        .commission(Order {
            code: second.manual_code(),
            label: None,
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: Some(WifiArgs {
                ssid: Secret::new(String::new()),
                password: Secret::new(String::from(PASSWORD)),
            }),
        })
        .await
        .expect_err("no network name");
    assert_eq!(invalid.code, ErrorCode::InvalidRequest);
    assert!(!invalid.message.contains(PASSWORD));
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_device_that_is_nowhere_is_not_found() {
    let world = World::with_wifi();
    let host = world.start_with(with_radio(true)).await;
    let service = host.service();
    let light = world.wifi_light(1);
    light.go_offline();
    assert_eq!(
        code_of(run_result(&service, commission(&light, Some(Over::Bluetooth), None)).await),
        ErrorCode::DeviceNotFound
    );
    host.stop().await;
}

/// Runs the commissioning to its end; its failure as a failure.
async fn run_result(
    service: &ControllerService,
    request: Request,
) -> Result<Value, crate::control::protocol::Failure> {
    let ended = run(service, request).await;
    match crate::control::protocol::Failure::from_json(&ended["error"]) {
        Some(failure) => Err(failure),
        None => Ok(ended),
    }
}

#[tokio::test(start_paused = true)]
async fn the_wifi_network_is_in_no_log_line_answer_state_or_debug_output() {
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    // As in the test of the pairing code: this thread's subscriber sees every task, and a
    // second one keeps the decision whether anybody listens per call.
    let _guard = tracing::subscriber::set_default(subscriber);
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    const OTHER_SSID: &str = "named-for-this-one";
    const OTHER_PASSWORD: &str = "password-for-this-one";
    let world = World::with_wifi();
    let settings = with_radio(true);
    let mut shown = format!("{settings:?}");
    let host = world.start_with(settings).await;
    let service = host.service();

    // The default network, a network of the request that is refused, and a failure.
    let first = world.wifi_light(1);
    let second = world.wifi_light(2);
    let request = commission(&second, None, Some((OTHER_SSID, OTHER_PASSWORD)));
    shown.push_str(&format!("{request:?}"));
    for answer in [
        run(&service, commission(&first, None, None)).await,
        run(&service, request).await,
        service.call(Request::State).await.expect("the state"),
        service.call(Request::Nodes).await.expect("the nodes"),
        service.call(discover(None)).await.expect("a discovery"),
    ] {
        shown.push_str(&answer.to_string());
    }
    host.stop().await;

    let log = String::from_utf8(lines.0.lock().unwrap().clone()).expect("the log is text");
    assert!(log.contains("commissioning started"), "{log}");
    assert!(log.contains("over=\"both\""), "{log}");
    for secret in [SSID, PASSWORD, OTHER_SSID, OTHER_PASSWORD] {
        assert!(!log.contains(secret), "a log line holds {secret}: {log}");
        assert!(!shown.contains(secret), "an answer holds {secret}: {shown}");
    }
}

/// A service that accepts no lent radios says so to whoever wants to open the way in, and
/// names what is missing: the part of the configuration, or the feature of the build.
#[tokio::test(start_paused = true)]
async fn lent_radios_are_refused_by_name_where_the_service_accepts_none() {
    let world = World::new();
    let host = world.start_with(with_radio(false)).await;
    let service = host.service();
    for request in [Request::RadioOpen { minutes: 15 }, Request::RadioClose] {
        let refused = service.call(request).await.expect_err("no lent radios");
        assert_eq!(refused.code, ErrorCode::RadioNotEnabled);
        let missing = if cfg!(feature = "ble-proxy") {
            "[bluetooth.proxy]"
        } else {
            "Cargo feature `ble-proxy`"
        };
        assert!(refused.message.contains(missing), "{}", refused.message);
    }
    assert!(bluetooth(&service).await["lent"].is_null());
    host.stop().await;
}

/// The way in for machines that lend their radio is opened and closed through the service:
/// the answer to the opening carries the address with its secret, and nothing else ever
/// does, neither the state nor the debug output of the settings.
#[cfg(feature = "ble-proxy")]
#[tokio::test(start_paused = true)]
async fn the_way_in_for_lent_radios_is_opened_and_closed_through_the_service() {
    let world = World::new();
    let lent = crate::lent_radio::LentRadios::new(None);
    let host = world
        .start_with(Settings {
            lent: Some(lent.clone()),
            ..with_radio(false)
        })
        .await;
    let service = host.service();
    assert_eq!(
        bluetooth(&service).await["lent"],
        json!({"open": false, "open_s": null, "radios": 0, "links": 0, "max_radios": 4})
    );

    let opened = service
        .call(Request::RadioOpen { minutes: 5 })
        .await
        .expect("the way in opens");
    let path = opened["path"].as_str().expect("a path");
    let secret = path.rsplit('/').next().expect("a last segment");
    assert_eq!(opened["minutes"], 5);
    assert!(opened["url"].is_null(), "no address is configured");
    // The secret of the answer is the one the route lets in with.
    drop(lent.hub().admit(secret).expect("the secret lets in"));

    let state = service.call(Request::State).await.expect("the state");
    assert_eq!(state["bluetooth"]["lent"]["open"], true, "{state}");
    assert_eq!(state["bluetooth"]["lent"]["open_s"], 300, "{state}");
    assert!(!state.to_string().contains(secret), "{state}");
    assert!(!format!("{lent:?}").contains(secret));

    // Its time ends by itself.
    tokio::time::sleep(Duration::from_secs(301)).await;
    assert_eq!(bluetooth(&service).await["lent"]["open"], false);
    assert!(lent.hub().admit(secret).is_err());

    // Closing takes the address back at once.
    let again = service
        .call(Request::RadioOpen { minutes: 60 })
        .await
        .expect("the way in opens again");
    let secret = again["path"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .expect("a path")
        .to_owned();
    let closed = service.call(Request::RadioClose).await.expect("closed");
    assert_eq!(
        closed,
        json!({"closed": true, "was_open": true, "disconnected": 0})
    );
    assert!(lent.hub().admit(&secret).is_err());
    assert_eq!(bluetooth(&service).await["lent"]["open"], false);
    host.stop().await;
}
