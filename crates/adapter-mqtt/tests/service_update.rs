//! The updates of the service itself on the broker: what is published, the message Home
//! Assistant gets and what it makes of it, and the `set` that starts an installation,
//! against an in-process broker.
//!
//! `UPDATE_GOLDEN=1 cargo test -p matter-rs-adapter-mqtt --all-features --test service_update`
//! rewrites the golden discovery message; the change is then reviewed like code.

#![cfg(feature = "role-bridge")]

mod support;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matter_rs_adapter_api::{
    AdapterId, BoxFuture, EndedServiceUpdate, RunningServiceUpdate, ServiceUpdate,
    ServiceUpdateHost, ServiceUpdateHub, ServiceUpdateRefused, SoftwareVersion,
};
use matter_rs_adapter_mqtt::service_update::{document, json_of, version_of};
use serde_json::{Value as Json, json};

use support::{Harness, LogCapture, TestClient, config, render, start_broker};

const STATUS: &str = "matter/status/update";
const SET: &str = "matter/set/update";
const DISCOVERY: &str = "homeassistant/device/matter-rs_matter_service/config";

fn version(number: u32, text: &str) -> SoftwareVersion {
    SoftwareVersion {
        number,
        text: Some(text.to_owned()),
    }
}

/// A service at 1.2.0 that takes updates and knows of none.
fn idle() -> ServiceUpdate {
    ServiceUpdate {
        off: None,
        confirm: "local",
        installed: version(10_200, "1.2.0"),
        offered: None,
        running: None,
        last: None,
    }
}

fn offered() -> ServiceUpdate {
    ServiceUpdate {
        offered: Some(version(10_300, "1.3.0")),
        ..idle()
    }
}

fn ended(number: u32, text: &str, end: &str, reason: Option<&str>) -> EndedServiceUpdate {
    EndedServiceUpdate {
        version: Some(version(number, text)),
        end: end.to_owned(),
        reason: reason.map(str::to_owned),
        ended: 1_798_000_000,
    }
}

#[test]
fn what_is_not_known_is_null_and_never_left_out() {
    assert_eq!(
        json_of(&idle()),
        json!({
            "enabled": true, "reason": null, "confirm": "local",
            "installed": { "version": 10_200, "version_string": "1.2.0" },
            "found": null, "failure": null, "in_progress": null, "last": null,
        })
    );
    let off = ServiceUpdate {
        off: Some("helper-not-enabled"),
        confirm: "administrator",
        installed: SoftwareVersion {
            number: 1,
            text: None,
        },
        ..idle()
    };
    let off = json_of(&off);
    assert_eq!(off["enabled"], false);
    assert_eq!(off["reason"], "helper-not-enabled");
    assert_eq!(off["installed"]["version_string"], Json::Null);

    let busy = ServiceUpdate {
        running: Some(RunningServiceUpdate {
            version: version(10_300, "1.3.0"),
            step: "downloading",
            percent: None,
        }),
        last: Some(EndedServiceUpdate {
            version: None,
            ..ended(0, "", "cancelled", None)
        }),
        ..offered()
    };
    let busy = json_of(&busy);
    assert_eq!(
        busy["found"],
        json!({ "version": 10_300, "version_string": "1.3.0" })
    );
    assert_eq!(
        busy["in_progress"],
        json!({
            "version": 10_300, "version_string": "1.3.0", "step": "downloading", "percent": null,
        })
    );
    // Milliseconds, as the times around it.
    assert_eq!(
        busy["last"],
        json!({
            "version": null, "version_string": null, "ended": 1_798_000_000_000_u64,
            "end": "cancelled", "reason": null,
        })
    );
}

#[test]
fn a_failure_is_told_for_as_long_as_it_is_what_there_is_to_say() {
    let failed = |change: &dyn Fn(&mut ServiceUpdate)| {
        let mut update = ServiceUpdate {
            last: Some(ended(10_300, "1.3.0", "rolled-back", Some("did not start"))),
            ..idle()
        };
        change(&mut update);
        json_of(&update)["failure"].clone()
    };
    let text = "The update to version 1.3.0 did not succeed: did not start";
    assert_eq!(failed(&|_| {}), text);
    // The same version is offered again: the failure still says something about it.
    assert_eq!(failed(&|update| update.offered = offered().offered), text);
    // Without a reason the end is the reason.
    assert_eq!(
        failed(&|update| update.last = Some(ended(10_300, "1.3.0", "cancelled", None))),
        "The update to version 1.3.0 did not succeed: cancelled"
    );
    for gone in [
        &(|update: &mut ServiceUpdate| update.last = None) as &dyn Fn(&mut ServiceUpdate),
        &|update| update.last = Some(ended(10_300, "1.3.0", "updated", None)),
        &|update| update.offered = Some(version(10_400, "1.4.0")),
        &|update| update.installed = version(10_300, "1.3.0"),
        &|update| {
            update.running = Some(RunningServiceUpdate {
                version: version(10_300, "1.3.0"),
                step: "applying",
                percent: None,
            });
        },
        &|update| {
            update.last = Some(EndedServiceUpdate {
                version: None,
                ..ended(0, "", "failed", None)
            });
        },
    ] {
        assert_eq!(failed(gone), Json::Null);
    }
    // The name of a version comes from whoever offers it.
    let hostile = failed(&|update| {
        update.last = Some(ended(
            10_300,
            "see https://example.org/x\n now",
            "failed",
            None,
        ));
    });
    assert_eq!(
        hostile,
        "The update to version see [removed] now did not succeed: failed"
    );
}

#[test]
fn a_set_names_a_version_and_nothing_else() {
    for payload in [
        "10300",
        "\"10300\"",
        r#"{"val":10300}"#,
        r#"{"val":"10300"}"#,
    ] {
        assert_eq!(version_of(payload.as_bytes()), Ok(10_300), "{payload}");
    }
    for payload in [
        "",
        "1.3.0",
        "install",
        "latest",
        "true",
        "-1",
        "1e4",
        "4294967296",
        "https://example.org/matter-rs.ota",
        "/var/lib/matter-rs/self-update/offer.ota",
        r#"{"version":10300}"#,
        r#"{"val":null}"#,
        "[10300]",
    ] {
        assert!(version_of(payload.as_bytes()).is_err(), "{payload}");
    }
}

/// Whether the entity is available and the state it is given, as an instance with these
/// payloads publishes it.
fn shown(update: &ServiceUpdate, json_payloads: bool) -> (bool, Json) {
    let document = document("matter", json_payloads, true, update);
    let entity = &document["components"]["update"];
    let item = json_of(update);
    let payload = if json_payloads {
        json!({ "val": item, "ts": 1, "lc": 1 }).to_string()
    } else {
        item.to_string()
    };
    let template = |of: &Json| {
        of["value_template"]
            .as_str()
            .expect("a template")
            .to_owned()
    };
    let available = match &*render(&template(&entity["availability"][1]), &payload) {
        "online" => true,
        "offline" => false,
        other => panic!("{other} is no availability"),
    };
    let state = render(&template(entity), &payload);
    (
        available,
        serde_json::from_str(&state).unwrap_or_else(|error| panic!("{error}: {state}")),
    )
}

#[test]
fn home_assistant_is_told_of_a_version_only_when_somebody_named_one() {
    for json_payloads in [true, false] {
        let state = |more: Json| {
            let mut state = json!({
                "installed_version": "1.2.0 (10200)", "in_progress": false,
                "update_percentage": null, "release_summary": "",
            });
            for (key, value) in more.as_object().unwrap() {
                state[key] = value.clone();
            }
            state
        };
        // Nothing offered is not "up to date": the entity is not available.
        assert_eq!(shown(&idle(), json_payloads), (false, state(json!({}))));
        let off = ServiceUpdate {
            off: Some("no-packages"),
            ..idle()
        };
        assert!(!shown(&off, json_payloads).0);
        let done = ServiceUpdate {
            last: Some(ended(10_200, "1.2.0", "updated", None)),
            ..idle()
        };
        assert!(!shown(&done, json_payloads).0);

        let latest = json!({ "latest_version": "1.3.0 (10300)" });
        assert_eq!(shown(&offered(), json_payloads), (true, state(latest)));
        let nameless = ServiceUpdate {
            offered: Some(SoftwareVersion {
                number: 10_300,
                text: None,
            }),
            ..idle()
        };
        assert_eq!(
            shown(&nameless, json_payloads),
            (true, state(json!({ "latest_version": "10300" })))
        );
        for percent in [None, Some(0), Some(41)] {
            let running = ServiceUpdate {
                running: Some(RunningServiceUpdate {
                    version: version(10_300, "1.3.0"),
                    step: "downloading",
                    percent,
                }),
                ..idle()
            };
            assert_eq!(
                shown(&running, json_payloads),
                (
                    true,
                    state(json!({
                        "latest_version": "1.3.0 (10300)", "in_progress": true,
                        "update_percentage": percent,
                    }))
                )
            );
        }
        // A version that was not installed is a newer one, and the entity says why.
        let failed = ServiceUpdate {
            last: Some(ended(10_300, "1.3.0", "refused", Some("bad signature"))),
            ..idle()
        };
        assert_eq!(
            shown(&failed, json_payloads),
            (
                true,
                state(json!({
                    "latest_version": "1.3.0 (10300)",
                    "release_summary":
                        "The update to version 1.3.0 did not succeed: bad signature",
                }))
            )
        );
        // The item is deleted: nothing, and no error in the log of Home Assistant.
        let document = document("matter", json_payloads, true, &idle());
        let entity = &document["components"]["update"];
        let template = |of: &Json| of["value_template"].as_str().unwrap().to_owned();
        assert_eq!(render(&template(entity), ""), "");
        assert_eq!(render(&template(&entity["availability"][1]), ""), "offline");
    }
}

#[test]
fn the_button_is_there_only_with_an_offer_and_the_switch() {
    let button = |start_allowed, update: &ServiceUpdate| {
        let document = document("matter", true, start_allowed, update);
        let entity = &document["components"]["update"];
        (
            entity.get("command_topic").cloned(),
            entity.get("payload_install").cloned(),
        )
    };
    assert_eq!(
        button(true, &offered()),
        (Some(json!(SET)), Some(json!("10300")))
    );
    assert_eq!(button(false, &offered()), (None, None));
    assert_eq!(button(true, &idle()), (None, None));

    let document = document("matter", true, true, &offered());
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/discovery/service.json");
    // The version of this build is in the file as a word.
    let text = serde_json::to_string_pretty(&document).unwrap().replace(
        &format!("\"sw_version\": \"{}\"", env!("CARGO_PKG_VERSION")),
        "\"sw_version\": \"VERSION\"",
    );
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, format!("{text}\n")).unwrap();
    }
    let golden: Json = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(serde_json::from_str::<Json>(&text).unwrap(), golden);
}

/// Notes what it is asked for and takes 10300 only.
#[derive(Default)]
struct Host(Mutex<Vec<(String, u32)>>);

impl ServiceUpdateHost for Host {
    fn install(
        &self,
        requester: &AdapterId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), ServiceUpdateRefused>> {
        self.0
            .lock()
            .unwrap()
            .push((requester.to_string(), version));
        Box::pin(std::future::ready(if version == 10_300 {
            Ok(())
        } else {
            Err(ServiceUpdateRefused {
                reason: "no update with this version is offered".into(),
            })
        }))
    }
}

async fn wait_log(parts: &[&str]) {
    let capture = LogCapture::install();
    for _ in 0..1000 {
        if capture
            .lines()
            .iter()
            .any(|line| parts.iter().all(|part| line.contains(part)))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no log line with {parts:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_follows_the_service_and_goes_before_the_discovery_message() {
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe(STATUS).await;
    watcher.subscribe(DISCOVERY).await;
    let hub = ServiceUpdateHub::new(true);
    let harness =
        Harness::start_updating(config(port, "ha_discovery = true\n"), Arc::clone(&hub)).await;
    hub.set(idle());

    let first = watcher.expect_where("a message", |_| true).await;
    assert_eq!(first.topic, STATUS);
    assert_eq!(first.val(), json_of(&idle()));
    assert!(first.json()["ts"].is_u64() && first.json()["lc"].is_u64());
    let second = watcher.expect_where("a message", |_| true).await;
    assert_eq!(second.topic, DISCOVERY);
    assert_eq!(second.json(), document("matter", true, true, &idle()));

    hub.set(offered());
    let first = watcher.expect_where("a message", |_| true).await;
    assert_eq!(first.topic, STATUS);
    assert_eq!(first.val()["found"]["version"], 10_300);
    let second = watcher.expect(DISCOVERY).await.json();
    assert_eq!(second["components"]["update"]["payload_install"], "10300");

    // Retained, for whoever comes later.
    let mut late = TestClient::connect(port, "late").await;
    late.subscribe("matter/status/#").await;
    let stored = late.expect(STATUS).await;
    assert!(stored.retain);
    assert_eq!(stored.val(), json_of(&offered()));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_goes_to_the_service_and_a_retained_one_does_not() {
    LogCapture::install();
    let port = start_broker();
    let mut client = TestClient::connect(port, "client").await;
    // Somebody retained a request long ago.
    client.publish(SET, "10300", true).await;
    client.subscribe(STATUS).await;
    let hub = ServiceUpdateHub::new(true);
    let host = Arc::new(Host::default());
    hub.serve(Arc::clone(&host) as Arc<dyn ServiceUpdateHost>);
    hub.set(offered());
    let harness = Harness::start_updating(config(port, ""), Arc::clone(&hub)).await;
    client.expect(STATUS).await;
    wait_log(&[SET, "ignored the retained set"]).await;
    assert!(host.0.lock().unwrap().is_empty());

    client
        .publish(SET, "https://example.org/x.ota", false)
        .await;
    wait_log(&[SET, "not the number of a version"]).await;
    client.publish(SET, "10299", false).await;
    wait_log(&[SET, "no update with this version is offered"]).await;
    client.publish(SET, r#"{"val":10300}"#, false).await;
    wait_log(&["version 10300 was started by", SET]).await;
    assert_eq!(
        *host.0.lock().unwrap(),
        [
            (String::from("mqtt/test"), 10_299),
            (String::from("mqtt/test"), 10_300)
        ]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_switch_the_topic_is_not_subscribed() {
    let port = start_broker();
    let mut client = TestClient::connect(port, "client").await;
    client.subscribe(STATUS).await;
    let hub = ServiceUpdateHub::new(false);
    let host = Arc::new(Host::default());
    hub.serve(Arc::clone(&host) as Arc<dyn ServiceUpdateHost>);
    hub.set(offered());
    // The window item is subscribed: the answer to a message on it says that the one
    // before it, on the topic of the update, has gone by as well.
    let harness =
        Harness::start_updating(config(port, "commissioning_set = true\n"), Arc::clone(&hub)).await;
    client.expect(STATUS).await;
    LogCapture::install();
    client.publish(SET, "10300", false).await;
    client
        .publish("matter/set/commissioning/window_open", "soon", false)
        .await;
    wait_log(&["matter/set/commissioning/window_open", "soon"]).await;
    assert!(host.0.lock().unwrap().is_empty());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_earlier_run_left_is_deleted_once_there_is_nothing_to_say() {
    let port = start_broker();
    let mut client = TestClient::connect(port, "client").await;
    client.publish(STATUS, r#"{"val":{}}"#, true).await;
    client.publish(DISCOVERY, "{}", true).await;
    client.subscribe(STATUS).await;
    client.subscribe(DISCOVERY).await;
    for topic in [STATUS, DISCOVERY] {
        assert!(client.expect(topic).await.retain);
    }
    let harness = Harness::start(config(port, "ha_discovery = true\n"), Vec::new()).await;
    for topic in [STATUS, DISCOVERY] {
        assert_eq!(client.expect(topic).await.text(), "", "{topic}");
    }
    harness.shutdown().await;

    // Only the announcement is switched off: the status stays, the message goes.
    client.publish(DISCOVERY, "{}", true).await;
    client.expect(DISCOVERY).await;
    let hub = ServiceUpdateHub::new(false);
    hub.set(idle());
    let harness = Harness::start_updating(config(port, ""), hub).await;
    assert_eq!(client.expect(STATUS).await.val(), json_of(&idle()));
    assert_eq!(client.expect(DISCOVERY).await.text(), "");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_announces_nothing_writes_nothing_outside_its_name() {
    let port = start_broker();
    let mut client = TestClient::connect(port, "client").await;
    client.publish(DISCOVERY, "{}", true).await;
    client.subscribe("#").await;
    client.expect(DISCOVERY).await;
    let harness = Harness::start(config(port, ""), Vec::new()).await;
    // The deletion of the status comes with the connect; what would follow it has come by
    // the time the clean stop is announced.
    assert_eq!(client.expect(STATUS).await.text(), "");
    harness.shutdown().await;
    client
        .expect_where("the stop, and no discovery message", |message| {
            assert!(message.topic.starts_with("matter/"), "{}", message.topic);
            message.topic == "matter/connected" && message.text() == "0"
        })
        .await;
}
