//! The controller of the service on the fake controller engine: the one interface the
//! control socket and the management API both call.
//!
//! The tests run on a paused tokio clock, so a wait costs no time; the fake engine has a
//! clock of its own, which a test moves where a device is to take its time.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_controller::registry::record::INDEX_KEY;
use matter_rs_engine::testing::{FakeControllerEngine, FakeDevice, FakeDeviceConfig, light};
use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttestationTrust,
    ControllerEngine as _, ControllerIdentity, ControllerRunning, MemoryStorage, Secret, Storage,
    StorageError, VendorId,
};
use serde_json::{Value, json};

use super::{CancelReason, ControllerService, Host, OWN_NODE, Settings};
use crate::control::protocol::{ErrorCode, Failure, Request};

/// A storage that can be told to refuse every write.
#[derive(Default)]
struct Flaky {
    inner: MemoryStorage,
    refuse: AtomicBool,
}

impl Flaky {
    fn refused(&self) -> Result<(), StorageError> {
        if self.refuse.load(Ordering::SeqCst) {
            Err(StorageError::Backend {
                message: String::from("the disk is full"),
            })
        } else {
            Ok(())
        }
    }
}

impl Storage for Flaky {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        self.refused()?;
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.refused()?;
        self.inner.remove(key)
    }
}

struct World {
    fake: FakeControllerEngine,
    storage: Arc<Flaky>,
}

fn settings(max_nodes: usize, policy: AttestationPolicy) -> Settings {
    Settings {
        max_nodes,
        report_interval: Duration::from_secs(60),
        policy,
    }
}

impl World {
    fn new() -> Self {
        Self {
            fake: FakeControllerEngine::new(),
            storage: Arc::new(Flaky::default()),
        }
    }

    /// Starts the node and the controller on the world's storage, as a start of the service
    /// does, after stopping the node that ran.
    async fn start_with(&self, settings: Settings) -> Host {
        if self.fake.node_is_running() {
            self.fake.stop_node().expect("the node stops");
        }
        let storage: Arc<dyn Storage> = self.storage.clone();
        self.fake
            .start_node(Arc::clone(&storage))
            .expect("the node starts");
        let controller = self
            .fake
            .start_controller(
                ControllerIdentity {
                    fabric_id: 0xFAB,
                    node_id: OWN_NODE,
                    vendor_id: VendorId::new(0xFFF1),
                    fabric_label: String::from("test"),
                },
                AttestationTrust::default(),
            )
            .await
            .expect("the controller starts");
        let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
        let fabric = controller.fabric().await.ok();
        Host::start(controller, fabric, storage, settings, None)
    }

    async fn start(&self) -> Host {
        self.start_with(settings(8, AttestationPolicy::strict()))
            .await
    }

    fn light(&self, discriminator: u16) -> FakeDevice {
        self.fake.add_device(FakeDeviceConfig::light(discriminator))
    }
}

/// Waits until `check` holds for what `request` answers, and returns the answer.
async fn until(
    service: &ControllerService,
    request: impl Fn() -> Request,
    check: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..100_000 {
        if let Ok(answer) = service.call(request()).await
            && check(&answer)
        {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition was never met");
}

/// Waits for the end of the commissioning `id` and returns it.
async fn ended(service: &ControllerService, id: u64) -> Value {
    let mut follow = service.follow();
    let commissioning = follow
        .wait_for(|commissioning| {
            commissioning
                .as_ref()
                .is_some_and(|commissioning| commissioning.id == id && commissioning.is_over())
        })
        .await
        .expect("the controller runs")
        .clone()
        .expect("a commissioning");
    commissioning.to_json()
}

fn commission(device: &FakeDevice, label: Option<&str>) -> Request {
    Request::Commission {
        code: device.manual_code(),
        label: label.map(String::from),
    }
}

/// Commissions the device and waits for the end; the commissioning as answers carry it.
async fn commissioned(service: &ControllerService, device: &FakeDevice) -> Value {
    let started = service
        .call(commission(device, None))
        .await
        .expect("the commissioning starts");
    ended(service, started["id"].as_u64().expect("an id")).await
}

fn code_of(result: Result<Value, Failure>) -> ErrorCode {
    result.expect_err("a failure").code
}

async fn node_count(service: &ControllerService) -> usize {
    service.call(Request::Nodes).await.expect("the list")["nodes"]
        .as_array()
        .expect("an array")
        .len()
}

fn subscribed(node: &Value) -> bool {
    node["state"] == "subscribed"
}

fn on_off(detail: &Value) -> &Value {
    detail["endpoints"]
        .as_array()
        .and_then(|endpoints| endpoints.iter().find(|endpoint| endpoint["endpoint"] == 1))
        .and_then(|endpoint| endpoint["clusters"].as_array())
        .and_then(|clusters| clusters.iter().find(|cluster| cluster["cluster"] == 6))
        .and_then(|cluster| cluster["attributes"].as_array())
        .and_then(|attributes| {
            attributes
                .iter()
                .find(|attribute| attribute["attribute"] == 0)
        })
        .map_or(&Value::Null, |attribute| &attribute["value"])
}

#[tokio::test(start_paused = true)]
async fn a_device_is_commissioned_shown_labelled_and_removed() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);

    let found = service
        .call(Request::Discover {
            window: Duration::from_secs(1),
            discriminator: None,
            vendor_id: None,
            product_id: None,
        })
        .await
        .expect("the discovery answers");
    assert_eq!(found["devices"][0]["discriminator"], 1);
    assert_eq!(found["devices"][0]["window"], "basic");

    let started = service
        .call(commission(&device, Some("lamp")))
        .await
        .expect("the commissioning starts");
    assert_eq!(started["state"], "running");
    let id = started["id"].as_u64().expect("an id");
    let end = ended(&service, id).await;
    assert_eq!(end["state"], "succeeded");
    assert_eq!(end["vendor_id"], 0xFFF1);
    assert_eq!(
        end["steps"].as_array().expect("steps").last(),
        Some(&json!("completing"))
    );
    assert_eq!(
        service.call(Request::Commissioning(id)).await,
        Ok(end.clone())
    );
    let node = end["node"].as_u64().expect("a node id");
    assert_eq!(device.node_ids().len(), 1);

    let detail = until(&service, || Request::Node(node), subscribed).await;
    assert_eq!(detail["label"], "lamp");
    assert_eq!(detail["freshness"], "current");
    assert_eq!(on_off(&detail), &json!(false), "{detail}");

    let list = service.call(Request::Nodes).await.expect("the list");
    assert_eq!(list["nodes"][0]["node"], node);
    assert_eq!(list["nodes"][0]["label"], "lamp");
    assert_eq!(list["max_nodes"], 8);
    // The list says what the registry knows about a node, and nothing the device reported.
    assert!(!list.to_string().contains("value"), "{list}");

    let labelled = service
        .call(Request::Label {
            node,
            label: Some(String::from("desk")),
        })
        .await
        .expect("the label is set");
    assert_eq!(labelled["label"], "desk");
    assert_eq!(
        code_of(
            service
                .call(Request::Label {
                    node: 99,
                    label: None
                })
                .await
        ),
        ErrorCode::UnknownNode
    );
    assert_eq!(
        code_of(service.call(Request::Node(99)).await),
        ErrorCode::UnknownNode
    );

    let state = service.state().await;
    assert_eq!(state["state"], "running");
    assert_eq!(state["nodes"]["count"], 1);
    assert_eq!(state["nodes"]["subscribed"], 1);
    assert_eq!(state["fabric"]["node_id"], 1);

    let removed = service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("the removal ends");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["fabric"], "removed");
    assert_eq!(device.node_ids(), []);
    assert_eq!(node_count(&service).await, 0);
    assert_eq!(
        code_of(
            service
                .call(Request::Remove {
                    node,
                    wait: Duration::ZERO
                })
                .await
        ),
        ErrorCode::UnknownNode
    );
    assert_eq!(service.state().await["removals"][0]["node"], node);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_removed_node_whose_device_is_gone_says_that_the_fabric_may_remain() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = commissioned(&service, &device).await["node"]
        .as_u64()
        .expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;
    device.go_offline();

    let removed = service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(300),
        })
        .await
        .expect("the removal ends");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["fabric"], "may-remain");
    assert!(removed["reason"].is_string());
    assert_eq!(node_count(&service).await, 0);
    assert_eq!(device.node_ids().len(), 1, "the device was not told");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_wrong_pairing_code_fails_by_name_and_leaves_the_device_commissionable() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);

    // No pairing code at all.
    let started = service
        .call(Request::Commission {
            code: Secret::new(String::from("12345")),
            label: None,
        })
        .await
        .expect("the commissioning starts");
    let end = ended(&service, started["id"].as_u64().expect("an id")).await;
    assert_eq!(end["state"], "failed");
    assert_eq!(end["error"]["code"], "invalid_pairing_code");

    // A pairing code no device answers to.
    let other = FakeControllerEngine::new();
    let _first = other.add_device(FakeDeviceConfig::light(2));
    let other = other.add_device(FakeDeviceConfig::light(3)).manual_code();
    let started = service
        .call(Request::Commission {
            code: other,
            label: None,
        })
        .await
        .expect("the commissioning starts");
    let end = ended(&service, started["id"].as_u64().expect("an id")).await;
    assert_eq!(end["state"], "failed");
    assert_eq!(end["error"]["code"], "commissioning_failed");
    assert!(end["error"]["step"].is_string(), "{end}");

    assert!(device.is_commissionable());
    assert_eq!(device.node_ids(), []);
    assert_eq!(node_count(&service).await, 0);
    // The device is still to be had.
    assert_eq!(commissioned(&service, &device).await["state"], "succeeded");
    host.stop().await;
}

fn finding(kind: AttestationFindingKind) -> AttestationFinding {
    AttestationFinding {
        kind,
        detail: String::from("as the fake says"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_attestation_names_its_findings() {
    let world = World::new();
    let host = world
        .start_with(settings(
            8,
            AttestationPolicy::accepting([AttestationFindingKind::TestDeclarationSigner]),
        ))
        .await;
    let service = host.service();
    let device = world.light(1);
    device.set_findings(vec![
        finding(AttestationFindingKind::UnknownRoot),
        finding(AttestationFindingKind::TestDeclarationSigner),
    ]);

    let end = commissioned(&service, &device).await;
    assert_eq!(end["state"], "failed");
    assert_eq!(end["error"]["code"], "attestation_rejected");
    assert_eq!(end["error"]["findings"], json!(["unknown-root"]));
    assert_eq!(
        end["findings"],
        json!([
            {"kind": "unknown-root", "detail": "as the fake says", "accepted": false},
            {"kind": "test-declaration-signer", "detail": "as the fake says", "accepted": true},
        ])
    );
    assert!(device.is_commissionable());
    assert_eq!(device.node_ids(), []);
    assert_eq!(node_count(&service).await, 0);

    // What the policy accepts is shown and does not stop the commissioning.
    device.set_findings(vec![finding(AttestationFindingKind::TestDeclarationSigner)]);
    let end = commissioned(&service, &device).await;
    assert_eq!(end["state"], "succeeded");
    assert_eq!(end["findings"][0]["accepted"], true);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_commissioning_is_cancelled_and_a_second_one_is_refused_meanwhile() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let second = world.light(2);
    device.set_step_delay(Duration::from_secs(1));

    let started = service
        .call(commission(&device, None))
        .await
        .expect("the commissioning starts");
    let id = started["id"].as_u64().expect("an id");
    until(
        &service,
        || Request::Commissioning(id),
        |commissioning| {
            world.fake.advance(Duration::from_millis(100));
            commissioning["steps"]
                .as_array()
                .is_some_and(|steps| steps.len() >= 2)
        },
    )
    .await;

    // One at a time: the second is refused by name and its device is not touched.
    let refused = service
        .call(commission(&second, None))
        .await
        .expect_err("a second commissioning is refused");
    assert_eq!(refused.code, ErrorCode::CommissioningInProgress);
    assert_eq!(refused.details["commissioning"], id);
    assert!(second.is_commissionable());

    assert_eq!(
        code_of(service.call(Request::Cancel(Some(id + 1))).await),
        ErrorCode::UnknownCommissioning
    );
    service
        .call(Request::Cancel(Some(id)))
        .await
        .expect("the cancellation is taken");
    let end = ended(&service, id).await;
    assert_eq!(end["state"], "cancelled");
    assert_eq!(end["error"]["code"], "cancelled");
    assert_eq!(end["error"]["reason"], "requested");
    assert!(device.is_commissionable());
    assert_eq!(device.node_ids(), []);
    assert_eq!(node_count(&service).await, 0);
    // Cancelling what has ended changes nothing.
    assert_eq!(service.call(Request::Cancel(Some(id))).await, Ok(end));

    // The controller is free again.
    assert_eq!(commissioned(&service, &second).await["state"], "succeeded");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_client_that_went_away_cancels_with_its_own_reason() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    device.set_step_delay(Duration::from_secs(1));
    let started = service
        .commission(device.manual_code(), None)
        .await
        .expect("the commissioning starts");
    service
        .cancel(started.id, CancelReason::ClientGone)
        .await
        .expect("the cancellation is taken");
    let end = ended(&service, started.id).await;
    assert_eq!(end["error"]["reason"], "client-gone");
    assert!(device.is_commissionable());
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_commissioning_that_takes_too_long_is_cancelled() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    // The fake's clock stands still: the device never gets past its first step.
    device.set_step_delay(Duration::from_secs(1));
    let end = commissioned(&service, &device).await;
    assert_eq!(end["state"], "failed");
    assert_eq!(end["error"]["code"], "timeout");
    assert!(device.is_commissionable());
    assert_eq!(node_count(&service).await, 0);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn more_nodes_than_the_limit_are_refused_before_the_device_is_touched() {
    let world = World::new();
    let host = world
        .start_with(settings(1, AttestationPolicy::strict()))
        .await;
    let service = host.service();
    let first = world.light(1);
    let second = world.light(2);
    let done = commissioned(&service, &first).await;
    assert_eq!(done["state"], "succeeded");

    let refused = service
        .call(commission(&second, None))
        .await
        .expect_err("the registry is full");
    assert_eq!(refused.code, ErrorCode::TooManyNodes);
    assert_eq!(refused.details["max_nodes"], 1);
    // Nothing began: the last commissioning is still the first, and the device is as it was.
    assert_eq!(
        service
            .follow()
            .borrow()
            .as_ref()
            .map(|commissioning| commissioning.id),
        done["id"].as_u64()
    );
    assert!(second.is_commissionable());
    assert_eq!(second.node_ids(), []);
    assert_eq!(service.state().await["max_nodes"], 1);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_ends_a_removal_in_flight_and_a_commissioning() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let slow = world.light(2);
    let node = commissioned(&service, &device).await["node"]
        .as_u64()
        .expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;

    // The device answers the removal an hour later on the fake's clock, which stands still.
    device.set_response_delay(Duration::from_secs(3600));
    let removing = service
        .call(Request::Remove {
            node,
            wait: Duration::ZERO,
        })
        .await
        .expect("the removal begins");
    assert_eq!(
        removing,
        json!({"node": node, "removed": false, "state": "removing"})
    );
    let listed = service.call(Request::Nodes).await.expect("the list");
    assert_eq!(listed["nodes"][0]["state"], "removing");
    // A second caller waits for the same removal.
    let waiting = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .call(Request::Remove {
                    node,
                    wait: Duration::from_secs(300),
                })
                .await
        })
    };

    slow.set_step_delay(Duration::from_secs(1));
    let started = service
        .call(commission(&slow, None))
        .await
        .expect("the commissioning starts");
    let id = started["id"].as_u64().expect("an id");

    let begun = tokio::time::Instant::now();
    host.stop().await;
    assert!(
        begun.elapsed() < super::STOP_TIMEOUT,
        "{:?}",
        begun.elapsed()
    );

    let end = service
        .follow()
        .borrow()
        .clone()
        .expect("the commissioning");
    assert_eq!(end.id, id);
    assert_eq!(end.to_json()["error"]["reason"], "stopping");
    assert!(slow.is_commissionable());
    let answer = waiting
        .await
        .expect("the task ends")
        .expect("the removal ended");
    assert_eq!(answer["removed"], true);
    assert_eq!(answer["fabric"], "may-remain");
    assert_eq!(
        code_of(service.call(Request::Nodes).await),
        ErrorCode::Stopping
    );
    assert_eq!(service.state().await["state"], "stopped");
    assert!(
        !world.fake.is_running(),
        "the engine's controller was stopped"
    );

    // No entry is left: the next start has no node.
    let host = world.start().await;
    assert_eq!(node_count(&host.service()).await, 0);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_serves_the_last_known_values_and_then_the_current_ones() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = commissioned(&service, &device).await["node"]
        .as_u64()
        .expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;
    host.stop().await;

    device.go_offline();
    let host = world.start().await;
    let service = host.service();
    let detail = service.call(Request::Node(node)).await.expect("the node");
    assert_eq!(detail["freshness"], "last-known");
    assert_ne!(detail["state"], "subscribed");
    assert_eq!(on_off(&detail), &json!(false), "{detail}");

    device
        .set_attribute(
            matter_rs_engine::ConcreteAttributePath::new(
                light::ENDPOINT,
                light::ON_OFF,
                light::ON_OFF_ATTRIBUTE,
            ),
            matter_rs_engine::Value::Bool(true),
        )
        .expect("the device has the attribute");
    device.go_online();
    let detail = until(&service, || Request::Node(node), subscribed).await;
    assert_eq!(detail["freshness"], "current");
    assert_eq!(on_off(&detail), &json!(true), "{detail}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_registry_that_cannot_be_read_leaves_a_controller_that_says_so() {
    let world = World::new();
    world
        .storage
        .store(INDEX_KEY, b"\xFFthis is no list of nodes")
        .expect("the storage takes it");
    let host = world.start().await;
    let service = host.service();
    let state = until(
        &service,
        || Request::State,
        |state| state["state"] == "failed",
    )
    .await;
    assert!(
        state["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("controller/nodes/index")),
        "{state}"
    );
    let refused = service.call(Request::Nodes).await.expect_err("no registry");
    assert_eq!(refused.code, ErrorCode::ControllerUnavailable);
    assert!(
        refused.message.contains("controller/nodes/index"),
        "{refused:?}"
    );
    let device = world.light(1);
    assert_eq!(
        code_of(service.call(commission(&device, None)).await),
        ErrorCode::ControllerUnavailable
    );
    assert_eq!(service.summary().0, "failed");
    // The record is left as it is.
    assert_eq!(
        world.storage.load(INDEX_KEY),
        Ok(Some(b"\xFFthis is no list of nodes".to_vec()))
    );
    host.stop().await;
    assert_eq!(service.state().await["state"], "failed");
}

#[tokio::test(start_paused = true)]
async fn a_controller_that_did_not_start_answers_with_the_reason() {
    let host = Host::failed(
        String::from("the fabric cannot be read"),
        settings(8, AttestationPolicy::strict()),
        None,
    );
    let service = host.service();
    let state = service.state().await;
    assert_eq!(state["state"], "failed");
    assert_eq!(state["reason"], "the fabric cannot be read");
    assert_eq!(state["nodes"], Value::Null);
    let refused = service
        .call(Request::Nodes)
        .await
        .expect_err("no controller");
    assert_eq!(refused.code, ErrorCode::ControllerUnavailable);
    assert!(refused.message.contains("the fabric cannot be read"));
    assert_eq!(
        code_of(
            service
                .call(Request::Discover {
                    window: Duration::from_secs(1),
                    discriminator: None,
                    vendor_id: None,
                    product_id: None
                })
                .await
        ),
        ErrorCode::ControllerUnavailable
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_storage_that_refuses_writes_is_reported_and_the_controller_goes_on() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let second = world.light(2);
    let node = commissioned(&service, &device).await["node"]
        .as_u64()
        .expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;

    world.storage.refuse.store(true, Ordering::SeqCst);
    let refused = service
        .call(Request::Label {
            node,
            label: Some(String::from("desk")),
        })
        .await
        .expect_err("the label cannot be written");
    assert_eq!(refused.code, ErrorCode::Storage);
    assert!(refused.message.contains("the disk is full"), "{refused:?}");
    // A commissioning needs a node id on record first: refused, the device untouched.
    assert_eq!(
        code_of(service.call(commission(&second, None)).await),
        ErrorCode::Storage
    );
    assert!(second.is_commissionable());

    let state = service.state().await;
    assert_eq!(state["state"], "running");
    assert!(
        state["storage"]["last_error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("the disk is full")),
        "{state}"
    );
    // What is in memory is served as before.
    let detail = service.call(Request::Node(node)).await.expect("the node");
    assert_eq!(detail["state"], "subscribed");
    assert_eq!(detail["label"], Value::Null);

    world.storage.refuse.store(false, Ordering::SeqCst);
    assert_eq!(commissioned(&service, &second).await["state"], "succeeded");
    host.stop().await;
}

/// The lines the controller logs while the test runs, down to the finest level.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn the_log_names_nodes_and_steps_and_never_a_code_or_a_value() {
    const CANARY: &str = "canary-label-7f3a";
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    // The test's runtime has one thread, so the default of this thread sees every task.
    let _guard = tracing::subscriber::set_default(subscriber);
    // While a process has one subscriber, `tracing` decides once per log statement whether
    // anybody listens, by asking the thread that reaches the statement first: a test on
    // another thread, which has no subscriber, would switch the statement off for this one.
    // With a second subscriber alive every one is asked, and the decision is made per call.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let world = World::new();
    let host = world
        .start_with(settings(
            8,
            AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
        ))
        .await;
    let service = host.service();
    let device = world.light(1);
    device.set_findings(vec![finding(AttestationFindingKind::UnknownRoot)]);
    let code = device.manual_code();
    let qr = device.qr_text();
    let passcode = device.passcode().expose().to_string();

    let node = commissioned(&service, &device).await["node"]
        .as_u64()
        .expect("a node id");
    until(&service, || Request::Node(node), subscribed).await;
    // A value that would be recognised in a line: the device's own label.
    device
        .set_attribute(
            matter_rs_engine::ConcreteAttributePath::new(
                matter_rs_engine::EndpointId::new(0),
                light::BASIC_INFORMATION,
                light::NODE_LABEL,
            ),
            matter_rs_engine::Value::Utf8(String::from(CANARY)),
        )
        .expect("the device has the attribute");
    until(
        &service,
        || Request::Node(node),
        |detail| detail.to_string().contains(CANARY),
    )
    .await;
    // A cancelled commissioning logs as well.
    let second = world.light(2);
    second.set_step_delay(Duration::from_secs(1));
    let started = service
        .call(Request::Commission {
            code: second.qr_text(),
            label: None,
        })
        .await
        .expect("the commissioning starts");
    let id = started["id"].as_u64().expect("an id");
    service
        .call(Request::Cancel(Some(id)))
        .await
        .expect("cancelled");
    ended(&service, id).await;
    service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("the removal ends");
    host.stop().await;

    let text = String::from_utf8(
        lines
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )
    .expect("the log is text");
    assert!(text.contains("commissioning started"), "{text}");
    assert!(text.contains("commissioning step"), "{text}");
    assert!(text.contains("unknown-root"), "{text}");
    assert!(text.contains("node values changed"), "{text}");
    for secret in [
        code.expose().as_str(),
        qr.expose().as_str(),
        second.qr_text().expose().as_str(),
        passcode.as_str(),
        CANARY,
    ] {
        assert!(!text.contains(secret), "the log shows {secret:?}:\n{text}");
    }
}
