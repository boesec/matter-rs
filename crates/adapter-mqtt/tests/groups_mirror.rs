//! The groups of a controller on the broker, against an in-process rumqttd broker: a `set`
//! message for a group reaches the host as one command for the group, a retained one never
//! does, and what is no command is refused with a warning that names the topic and never
//! the payload.
//!
//! The host of the adapter is played by the test: it knows one group, `stube`, and one
//! that takes no `set` messages, `locked`, and remembers what it is asked for.

#![cfg(all(feature = "role-controller", feature = "groups"))]

mod support;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::Health;
use matter_rs_adapter_api::controlled::{
    ControlRequest, ControlledHost, ControlledHub, GroupSet, SetError,
};
use matter_rs_engine::{BoxFuture, NodeId};

use support::{Harness, LogCapture, TestClient, config, start_broker};

/// A host with groups: it remembers the commands for them.
#[derive(Default)]
struct Host {
    asked: Mutex<Vec<(String, GroupSet)>>,
    nodes: Mutex<usize>,
}

impl Host {
    fn asked(&self) -> Vec<(String, GroupSet)> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ControlledHost for Host {
    fn request(
        &self,
        _node: NodeId,
        _requests: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        *self.nodes.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Box::pin(async { Ok(()) })
    }

    fn group_set(&self, group: &str, set: GroupSet) -> BoxFuture<'static, Result<(), SetError>> {
        let result = match group {
            "stube" => {
                self.asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((group.to_owned(), set));
                Ok(())
            }
            "locked" => Err(SetError::ReadOnly),
            "dark" => Err(SetError::Failed(String::from(
                "the node has no network that reaches a group",
            ))),
            _ => Err(SetError::UnknownGroup),
        };
        Box::pin(async move { result })
    }
}

fn loud_lines(capture: &LogCapture) -> Vec<String> {
    capture
        .lines()
        .into_iter()
        .filter(|line| !line.starts_with("DEBUG") && !line.starts_with("TRACE"))
        .collect()
}

/// Waits for a warning that contains every one of `parts`.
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
async fn a_set_for_a_group_reaches_the_host_and_nothing_is_published_for_it() {
    let capture = LogCapture::install();
    let port = start_broker();
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe("grp/status/#").await;
    let sender = TestClient::connect(port, "sender").await;
    let hub = ControlledHub::new();
    let host = Arc::new(Host::default());
    hub.set_host(Some(host.clone()));
    hub.set_ready();
    // A retained `set` of long ago waits on the broker.
    sender
        .publish(
            "grp/set/groups/stube/on_off",
            r#"{"val": true, "note": "kept-since-long-ago"}"#,
            true,
        )
        .await;
    let harness =
        Harness::start_controlling(config(port, "name = \"grp\"\n"), Vec::new(), hub.clone()).await;
    harness.wait_health(&Health::Healthy).await;

    // The retained set arrives right behind the subscription. It is not carried out, and
    // the warning never shows its payload.
    let line = wait_warning(
        &harness,
        capture,
        &["grp/set/groups/stube/on_off", "ignored the retained set"],
    )
    .await;
    assert!(!line.contains("kept-since-long-ago"), "{line}");

    assert_eq!(host.asked(), []);

    // Plain and as an object, in the order they were sent. A level is one command, which
    // switches a member that is off on.
    for (item, payload) in [
        ("on_off", "true"),
        ("on_off", r#"{"val": false}"#),
        ("level", "173"),
        ("toggle", "true"),
    ] {
        sender
            .publish(&format!("grp/set/groups/stube/{item}"), payload, false)
            .await;
    }
    harness
        .wait_for({
            let host = Arc::clone(&host);
            move || host.asked().len() >= 4
        })
        .await;
    let stube = |set| (String::from("stube"), set);
    assert_eq!(
        host.asked(),
        [
            stube(GroupSet::OnOff(true)),
            stube(GroupSet::OnOff(false)),
            stube(GroupSet::Level(173)),
            stube(GroupSet::Toggle),
        ]
    );
    // What is no command for a group, a group that takes none, and one that is unknown.
    for (topic, payload, reason) in [
        ("grp/set/groups/stube/level", "9173", "not within 1 to 254"),
        ("grp/set/groups/stube/level", "0", "not within 1 to 254"),
        (
            "grp/set/groups/stube/on_off",
            "perhaps-9173",
            "not a boolean",
        ),
        (
            "grp/set/groups/stube/toggle",
            "false",
            "only `true` toggles",
        ),
        ("grp/set/groups/stube/colour", "9173", "no such item"),
        ("grp/set/groups/stube", "true", "<group>/<item>"),
        ("grp/set/groups/stube/1/on_off", "true", "<group>/<item>"),
        ("grp/set/groups/locked/on_off", "true", "read-only"),
        ("grp/set/groups/attic/on_off", "true", "no such group"),
        ("grp/set/groups/dark/on_off", "true", "no network"),
    ] {
        sender.publish(topic, payload, false).await;
        let line = wait_warning(&harness, capture, &[topic, reason]).await;
        assert!(
            payload.len() < 4 || !line.contains(payload),
            "the warning shows the payload: {line}"
        );
    }
    assert_eq!(host.asked().len(), 4, "nothing of this reached a group");
    assert_eq!(
        *host.nodes.lock().unwrap_or_else(PoisonError::into_inner),
        0,
        "no node was asked"
    );
    // A group has no topic of its own on the broker: nothing was published for any of it.
    let published = watcher.collect(Duration::from_millis(300)).await;
    assert!(
        published
            .iter()
            .all(|message| !message.topic.contains("groups")),
        "{published:?}"
    );
}
