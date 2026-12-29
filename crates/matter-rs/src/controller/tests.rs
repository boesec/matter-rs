//! The controller of the service on the fake controller engine: the one interface the
//! control socket and the management API both call.
//!
//! The tests run on a paused tokio clock, so a wait costs no time; the fake engine has a
//! clock of its own, which a test moves where a device is to take its time.

use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::controlled::ControlledHub;
use matter_rs_controller::registry::record::INDEX_KEY;
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeControllerEngine, FakeDevice, FakeDeviceConfig, light,
};
use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    ClusterId, ControllerEngine as _, ControllerIdentity, ControllerRunning, MemoryStorage, Secret,
    Storage, StorageError, VendorId,
};
use serde_json::{Value, json};

use super::{CancelReason, ControllerService, Host, OWN_NODE, Order, Radio, Settings};
use crate::control::protocol::{ErrorCode, ExposureArgs, Failure, Request, request_from};

#[cfg(feature = "groups")]
mod groups;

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
        fabric_label: String::from("cellar"),
        policy,
        radio: Radio::Disabled,
        wifi: None,
        updates: super::updates::Settings::off(),
        #[cfg(feature = "ble-proxy")]
        lent: None,
        threads: super::Threads::Disabled,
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
        self.start_on(settings, ControlledHub::new()).await
    }

    /// Starts them with this picture for the adapters.
    async fn start_on(&self, settings: Settings, hub: Arc<ControlledHub>) -> Host {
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
        let outward = super::Outward {
            hub,
            own_unique_id: String::new(),
            outcomes: Arc::default(),
        };
        Host::start_with(controller, fabric, storage, settings, None, outward)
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
        exposure: ExposureArgs::default(),
        over: None,
        thread: None,
        wifi: None,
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
            window: Some(Duration::from_secs(1)),
            discriminator: None,
            vendor_id: None,
            product_id: None,
            over: None,
            announce: false,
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
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: None,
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
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: None,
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
        .commission(Order {
            code: device.manual_code(),
            label: None,
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: None,
        })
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
                    window: Some(Duration::from_secs(1)),
                    discriminator: None,
                    vendor_id: None,
                    product_id: None,
                    over: None,
                    announce: false,
                })
                .await
        ),
        ErrorCode::ControllerUnavailable
    );
    host.stop().await;
}

/// What the documentation of the management API lists for a controller that did not start:
/// its state, the commissioning there never was, and nothing else that needs the controller.
#[tokio::test(start_paused = true)]
async fn a_controller_that_did_not_start_refuses_what_needs_it() {
    let host = Host::failed(
        String::from("the fabric cannot be read"),
        settings(8, AttestationPolicy::strict()),
        None,
    );
    let service = host.service();
    let call = async |op: &str, arguments: Value| {
        let Value::Object(arguments) = arguments else {
            panic!("arguments are an object");
        };
        let request = request_from(op, &arguments).expect("a request");
        service.call(request).await
    };
    assert!(call("state", json!({})).await.is_ok());
    assert_eq!(
        code_of(call("commissioning", json!({"id": 1})).await),
        ErrorCode::UnknownCommissioning
    );
    for (op, arguments) in [
        ("nodes", json!({})),
        ("node", json!({"node": 2})),
        ("discover", json!({})),
        ("commission", json!({"code": "34970112332"})),
        ("cancel", json!({"id": 1})),
        ("label", json!({"node": 2, "label": "lamp"})),
        ("remove", json!({"node": 2})),
        ("window_open", json!({"node": 2})),
        ("window_close", json!({"node": 2})),
        ("admins", json!({"node": 2})),
        (
            "admin_remove",
            json!({"node": 2, "fabric_index": 2, "vendor_id": 1, "fabric_id": "0B"}),
        ),
        ("exposure", json!({"node": 2})),
        ("expose", json!({"node": 2, "set": true})),
        #[cfg(feature = "groups")]
        ("groups", json!({})),
        #[cfg(feature = "groups")]
        ("group", json!({"group": 1})),
        #[cfg(feature = "groups")]
        ("group_create", json!({"name": "Hall"})),
        #[cfg(feature = "groups")]
        ("group_change", json!({"group": 1, "name": "Hall"})),
        #[cfg(feature = "groups")]
        ("group_delete", json!({"group": 1, "confirm": true})),
        #[cfg(feature = "groups")]
        ("group_add", json!({"group": 1, "node": 2})),
        #[cfg(feature = "groups")]
        ("group_remove", json!({"group": 1, "node": 2})),
        #[cfg(feature = "groups")]
        ("group_send", json!({"group": 1, "command": "on"})),
    ] {
        assert_eq!(
            code_of(call(op, arguments).await),
            ErrorCode::ControllerUnavailable,
            "{op}"
        );
    }
    host.stop().await;
}

/// The way in for lent radios is the service's, not the controller's.
#[cfg(feature = "ble-proxy")]
#[tokio::test(start_paused = true)]
async fn a_controller_that_did_not_start_still_lets_lent_radios_in() {
    let host = Host::failed(
        String::from("the fabric cannot be read"),
        Settings {
            lent: Some(crate::lent_radio::LentRadios::new(None)),
            ..settings(8, AttestationPolicy::strict())
        },
        None,
    );
    let service = host.service();
    let opened = service
        .call(Request::RadioOpen { minutes: 5 })
        .await
        .expect("opened");
    assert_eq!(opened["minutes"], 5);
    let closed = service.call(Request::RadioClose).await.expect("closed");
    assert_eq!(closed["was_open"], true);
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

/// Names the test that a process was started for, which then runs it.
const ALONE: &str = "MATTER_RS_TEST_ALONE";

/// Whether the test `name` of this module is to run here, in a process that runs nothing else.
/// Elsewhere this runs the test binary once more for that one test, fails when the test fails
/// there, and says no.
///
/// For the tests that read what was logged: whether a log statement is on is remembered for
/// the whole process, and a test beside them that reaches a statement first can leave it
/// switched off.
fn runs_alone(name: &str) -> bool {
    if std::env::var_os(ALONE).is_some_and(|started_for| started_for == name) {
        return true;
    }
    let module = module_path!();
    let module = module.split_once("::").map_or(module, |(_, path)| path);
    let output = Command::new(std::env::current_exe().expect("the test binary"))
        .args([&format!("{module}::{name}"), "--exact", "--nocapture"])
        .env(ALONE, name)
        .output()
        .expect("the test binary starts");
    let said = String::from_utf8_lossy(&output.stdout);
    print!("{said}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{name} failed, see above");
    assert!(said.contains("1 passed"), "{name} did not run");
    false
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
    if !runs_alone("the_log_names_nodes_and_steps_and_never_a_code_or_a_value") {
        return;
    }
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
            exposure: ExposureArgs::default(),
            over: None,
            thread: None,
            wifi: None,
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

const GOOGLE: VendorId = VendorId::new(0x6006);

/// A commissioned light whose registry entry is subscribed; its node id.
async fn node_of(service: &ControllerService, device: &FakeDevice) -> u64 {
    let node = commissioned(service, device).await["node"]
        .as_u64()
        .expect("a node id");
    until(service, || Request::Node(node), subscribed).await;
    node
}

fn target(code: &Value) -> matter_rs_engine::PairingTarget {
    matter_rs_engine::PairingTarget::Code(Secret::new(String::from(
        code.as_str().expect("a pairing code"),
    )))
}

fn open(node: u64, minutes: u64) -> Request {
    Request::WindowOpen { node, minutes }
}

#[tokio::test(start_paused = true)]
async fn a_window_is_opened_with_codes_of_its_own_and_closed_early() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = node_of(&service, &device).await;
    assert_eq!(device.window(), None, "commissioned: the window is closed");

    let first = service.call(open(node, 15)).await.expect("a window");
    assert_eq!(first["node"], node);
    assert_eq!(first["minutes"], 15);
    assert_eq!(
        device.window(),
        Some(matter_rs_engine::Window::Enhanced),
        "an enhanced window, never the device's own code"
    );
    let manual = first["manual_code"].as_str().expect("a manual code");
    assert!(
        manual.len() == 11 && manual.bytes().all(|byte| byte.is_ascii_digit()),
        "eleven digits"
    );
    assert!(
        first["qr_text"]
            .as_str()
            .is_some_and(|qr| qr.starts_with("MT:"))
    );
    // Another administrator gets in with either code of the window, and not with the code
    // the device was commissioned with.
    assert!(device.answers_to(&target(&first["manual_code"])));
    assert!(device.answers_to(&target(&first["qr_text"])));
    assert!(!device.answers_to(&matter_rs_engine::PairingTarget::Code(device.manual_code())));

    // Closed early: nobody gets in any more.
    assert_eq!(
        service.call(Request::WindowClose(node)).await,
        Ok(json!({ "node": node, "closed": true }))
    );
    assert_eq!(device.window(), None);
    assert!(!device.answers_to(&target(&first["manual_code"])));

    // The next window has other codes and its own duration.
    let second = service.call(open(node, 3)).await.expect("a window");
    assert_eq!(second["minutes"], 3);
    assert_ne!(second["manual_code"], first["manual_code"]);
    assert_ne!(second["qr_text"], first["qr_text"]);
    assert!(device.answers_to(&target(&second["qr_text"])));
    assert!(!device.answers_to(&target(&first["qr_text"])));
    // It ends by itself.
    world.fake.advance(Duration::from_secs(3 * 60));
    assert_eq!(device.window(), None);
    host.stop().await;
}

/// A light that describes its Operational Credentials cluster, so that its subscription says
/// what the controller's fabric is called on it.
fn light_with_credentials(world: &World) -> FakeDevice {
    let mut config = FakeDeviceConfig::light(1);
    let root = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id.raw() == 0)
        .expect("a root endpoint");
    root.clusters.push(FakeCluster {
        id: ClusterId::new(0x003E),
        attributes: vec![
            FakeAttribute::read_only(AttributeId::new(1), matter_rs_engine::Value::List(vec![])),
            FakeAttribute::read_only(AttributeId::new(5), matter_rs_engine::Value::U8(0)),
        ],
        commands: Vec::new(),
        events: Vec::new(),
    });
    world.fake.add_device(config)
}

#[tokio::test(start_paused = true)]
async fn a_commissioned_device_is_given_the_configured_fabric_label() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = light_with_credentials(&world);
    let node = node_of(&service, &device).await;

    let listed = until(
        &service,
        || Request::Admins(node),
        |listed| listed["admins"][0]["label"] == "cellar",
    )
    .await;
    assert_eq!(listed["admins"][0]["ours"], true);
    assert_eq!(device.label_updates(), ["cellar"]);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn another_administrator_joins_through_the_window_and_is_listed() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = node_of(&service, &device).await;

    let before = service.call(Request::Admins(node)).await.expect("the list");
    let admins = before["admins"].as_array().expect("an array");
    assert_eq!(admins.len(), 1);
    assert_eq!(admins[0]["ours"], true);
    assert_eq!(admins[0]["fabric_id"], "0000000000000FAB");
    assert_eq!(admins[0]["vendor_id"], 0xFFF1);

    let window = service.call(open(node, 15)).await.expect("a window");
    assert!(device.answers_to(&target(&window["manual_code"])));
    // The other ecosystem commissions the device through the window.
    let index = device.add_fabric(
        GOOGLE,
        0x1122_3344_5566_7788,
        matter_rs_engine::NodeId::new(0x89AB_CDEF_0123_4567),
        "Google Home",
    );
    assert_eq!(
        device.window(),
        None,
        "the window closed with the commissioning"
    );

    let after = service.call(Request::Admins(node)).await.expect("the list");
    let admins = after["admins"].as_array().expect("an array");
    assert_eq!(admins.len(), 2);
    assert_eq!(
        admins.iter().filter(|admin| admin["ours"] == true).count(),
        1
    );
    let other = admins
        .iter()
        .find(|admin| admin["ours"] == false)
        .expect("the other administrator");
    assert_eq!(other["fabric_index"], index.raw());
    assert_eq!(other["vendor_id"], 0x6006);
    // 64-bit ids as text: every reader keeps them exact.
    assert_eq!(other["fabric_id"], "1122334455667788");
    assert_eq!(other["node_id"], "89ABCDEF01234567");
    assert_eq!(other["label"], "Google Home");
    assert!(other["root_public_key"].is_string());
    // Our node is as it was: both control the device.
    assert_eq!(
        until(&service, || Request::Node(node), subscribed).await["node"],
        node
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_that_is_open_an_absent_node_and_a_refusing_device_fail_each_by_name() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = node_of(&service, &device).await;

    // Anything but 3 to 15 minutes never reaches the device.
    for minutes in [0, 2, 16, 900] {
        let line = format!(r#"{{"v":1,"op":"window_open","node":{node},"minutes":{minutes}}}"#);
        assert_eq!(
            crate::control::protocol::parse_request(line.as_bytes())
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        // And a caller that builds the request itself is refused by the service.
        assert_eq!(
            code_of(service.call(open(node, minutes)).await),
            ErrorCode::InvalidRequest
        );
        assert_eq!(device.window(), None);
    }

    // A node the controller does not have.
    let failure = service.call(open(node + 100, 15)).await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::UnknownNode);
    assert_eq!(
        code_of(service.call(Request::WindowClose(node + 100)).await),
        ErrorCode::UnknownNode
    );
    assert_eq!(
        code_of(service.call(Request::Admins(node + 100)).await),
        ErrorCode::UnknownNode
    );

    // No window to close.
    let failure = service.call(Request::WindowClose(node)).await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::NoWindowOpen);
    assert_eq!(failure.details["node"], node);

    // A window that is open already: the codes of the first one stay valid, no second one
    // is made.
    let window = service.call(open(node, 15)).await.expect("a window");
    let failure = service.call(open(node, 15)).await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::WindowAlreadyOpen);
    assert!(failure.message.contains("open already"), "{failure}");
    assert!(device.answers_to(&target(&window["manual_code"])));
    // Also when another administrator opened it.
    service
        .call(Request::WindowClose(node))
        .await
        .expect("closed");
    let _theirs = device.open_enhanced_window(Duration::from_secs(600));
    assert_eq!(
        code_of(service.call(open(node, 15)).await),
        ErrorCode::WindowAlreadyOpen
    );
    service
        .call(Request::WindowClose(node))
        .await
        .expect("a window of another administrator is closed as well");

    // A device that refuses.
    device.refuse_window(Some(matter_rs_engine::PeerStatus::new(0x7E)));
    let failure = service.call(open(node, 15)).await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::DeviceRefused);
    assert_eq!(failure.details["node"], node);
    assert_eq!(device.window(), None);
    device.refuse_window(None);

    // A device that is gone.
    device.go_offline();
    for request in [
        open(node, 15),
        Request::WindowClose(node),
        Request::Admins(node),
        Request::AdminRemove {
            node,
            fabric_index: 2,
            vendor_id: Some(1),
            fabric_id: Some(1),
        },
    ] {
        let failure = service.call(request).await.unwrap_err();
        assert_eq!(failure.code, ErrorCode::NodeUnreachable, "{failure}");
        assert_eq!(failure.details["node"], node);
    }
    // The node is still the controller's: nothing was forgotten.
    assert_eq!(node_count(&service).await, 1);
    host.stop().await;
}

/// A node with a second and a third administrator on its device; the node id and their
/// fabric indices.
async fn administered(world: &World, service: &ControllerService) -> (FakeDevice, u64, u8, u8) {
    let device = world.light(1);
    let node = node_of(service, &device).await;
    let google = device.add_fabric(
        GOOGLE,
        0x1111,
        matter_rs_engine::NodeId::new(0x51),
        "Google Home",
    );
    let amazon = device.add_fabric(
        VendorId::new(0x1217),
        0x2222,
        matter_rs_engine::NodeId::new(0x52),
        "Alexa",
    );
    (device, node, google.raw(), amazon.raw())
}

fn remove_admin(node: u64, index: u8, vendor: Option<u16>, fabric: Option<u64>) -> Request {
    Request::AdminRemove {
        node,
        fabric_index: index,
        vendor_id: vendor,
        fabric_id: fabric,
    }
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_administrator_is_removed_and_nobody_else() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (device, node, google, amazon) = administered(&world, &service).await;

    let answer = service
        .call(remove_admin(node, google, Some(0x6006), Some(0x1111)))
        .await
        .expect("the confirmed administrator is removed");
    assert_eq!(answer["node"], node);
    assert_eq!(answer["removed"]["fabric_index"], google);
    assert_eq!(answer["removed"]["label"], "Google Home");
    assert_eq!(answer["removed"]["ours"], false);

    let left = service.call(Request::Admins(node)).await.expect("the list");
    let indices: Vec<u64> = left["admins"]
        .as_array()
        .expect("an array")
        .iter()
        .filter_map(|admin| admin["fabric_index"].as_u64())
        .collect();
    assert_eq!(indices.len(), 2);
    assert!(indices.contains(&u64::from(amazon)));
    assert!(!indices.contains(&u64::from(google)));
    assert_eq!(device.fabric_indices().len(), 2);
    // The node stays ours and in the registry.
    assert_eq!(node_count(&service).await, 1);
    assert_eq!(
        until(&service, || Request::Node(node), subscribed).await["node"],
        node
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_controllers_own_fabric_is_not_removed_as_an_administrator() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (device, node, _, _) = administered(&world, &service).await;
    let listed = service.call(Request::Admins(node)).await.expect("the list");
    let ours = listed["admins"]
        .as_array()
        .expect("an array")
        .iter()
        .find(|admin| admin["ours"] == true)
        .expect("our entry")
        .clone();
    let index = u8::try_from(ours["fabric_index"].as_u64().expect("an index")).expect("small");

    // Even with the right confirmation.
    let failure = service
        .call(remove_admin(node, index, Some(0xFFF1), Some(0xFAB)))
        .await
        .unwrap_err();
    assert_eq!(failure.code, ErrorCode::OwnFabric);
    assert!(failure.message.contains("removing node"), "{failure}");
    assert_eq!(device.fabric_indices().len(), 3, "nothing was removed");
    assert_eq!(node_count(&service).await, 1);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_removal_without_its_confirmation_is_refused() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (device, node, google, _) = administered(&world, &service).await;
    for (vendor, fabric) in [(None, None), (Some(0x6006), None), (None, Some(0x1111))] {
        let failure = service
            .call(remove_admin(node, google, vendor, fabric))
            .await
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::ConfirmationMissing);
        assert_eq!(failure.details["fabric_index"], google);
    }
    assert_eq!(device.fabric_indices().len(), 3, "nothing was removed");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_administrator_that_changed_meanwhile_is_not_removed() {
    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let (device, node, google, amazon) = administered(&world, &service).await;

    // The requester confirms what an earlier list showed at an index; the device has
    // another administrator there.
    for request in [
        remove_admin(node, amazon, Some(0x6006), Some(0x1111)),
        remove_admin(node, google, Some(0x6006), Some(0x2222)),
        remove_admin(node, google, Some(0x1217), Some(0x1111)),
    ] {
        let failure = service.call(request).await.unwrap_err();
        assert_eq!(failure.code, ErrorCode::AdminChanged);
        assert!(failure.message.contains("Nothing was removed"), "{failure}");
    }
    assert_eq!(device.fabric_indices().len(), 3, "nothing was removed");

    // An entry that is gone by now has its own name.
    service
        .call(remove_admin(node, google, Some(0x6006), Some(0x1111)))
        .await
        .expect("removed");
    let failure = service
        .call(remove_admin(node, google, Some(0x6006), Some(0x1111)))
        .await
        .unwrap_err();
    assert_eq!(failure.code, ErrorCode::UnknownAdmin);
    assert_eq!(failure.details["fabric_index"], google);
    assert_eq!(device.fabric_indices().len(), 2);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_codes_of_a_window_are_in_its_answer_and_nowhere_else() {
    if !runs_alone("the_codes_of_a_window_are_in_its_answer_and_nowhere_else") {
        return;
    }
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    let _guard = tracing::subscriber::set_default(subscriber);
    // See the other log test: a second subscriber makes every statement ask per call.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let world = World::new();
    let host = world.start().await;
    let service = host.service();
    let device = world.light(1);
    let node = node_of(&service, &device).await;

    let mut secrets = Vec::new();
    let mut answers = Vec::new();
    for minutes in [15, 3] {
        let window = service.call(open(node, minutes)).await.expect("a window");
        secrets.push(String::from(
            window["manual_code"].as_str().expect("a code"),
        ));
        secrets.push(String::from(window["qr_text"].as_str().expect("a code")));
        // What the service answers afterwards, to anybody.
        for request in [
            Request::State,
            Request::Nodes,
            Request::Node(node),
            Request::Admins(node),
        ] {
            answers.push(service.call(request).await.expect("an answer").to_string());
        }
        // Failures as well.
        answers.push(
            service
                .call(open(node, minutes))
                .await
                .unwrap_err()
                .to_json()
                .to_string(),
        );
        answers.push(
            service
                .call(Request::WindowClose(node))
                .await
                .expect("closed")
                .to_string(),
        );
    }
    // The request itself names a node and a duration.
    answers.push(format!("{:?}", open(node, 15)));
    // The registry writes its values when the controller stops.
    host.stop().await;

    let text = String::from_utf8(
        lines
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )
    .expect("the log is text");
    assert!(
        text.contains("commissioning window opened on a node"),
        "{text}"
    );
    assert!(
        text.contains("commissioning window closed on a node"),
        "{text}"
    );
    assert_eq!(secrets.len(), 4);
    for secret in &secrets {
        assert!(!text.contains(secret), "the log shows a code:\n{text}");
        for answer in &answers {
            assert!(!answer.contains(secret), "an answer shows a code: {answer}");
        }
    }
    // Nothing of a window is in the state.
    let keys = world.storage.inner.keys();
    assert!(!keys.is_empty(), "the controller has state");
    for key in keys {
        let value = world
            .storage
            .inner
            .load(&key)
            .expect("readable")
            .expect("stored");
        for secret in &secrets {
            assert!(!key.contains(secret));
            assert!(
                !value
                    .windows(secret.len())
                    .any(|part| part == secret.as_bytes()),
                "{key} holds a code"
            );
        }
    }
}

mod bluetooth;
mod outward;
#[cfg(feature = "thread")]
mod thread;
#[cfg(all(feature = "thread-radio", target_os = "linux"))]
mod thread_radio;
mod updates;
