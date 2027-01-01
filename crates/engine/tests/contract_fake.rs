//! The engine contract suite against the fake engine, plus two proofs about the suite itself:
//! it is written against the facade only, and a broken engine fails it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use matter_rs_engine::contract::{
    AdvertisingFixture, AirUnderTest, CASES, EngineUnderTest, HostWifiFixture, ProviderUnderTest,
    SelfUpdateFixture, WifiCommissionerUnderTest,
};
use matter_rs_engine::testing::{FakeEngine, FakeHost, FakeProvider};
use matter_rs_engine::{
    Attestation, AttributeId, AttributeValue, BluetoothFault, BoxFuture, Capabilities, ClusterId,
    CommissioningState, Correlation, EndpointDescription, EndpointId, Engine, Error, Event,
    EventId, FabricIndex, FabricInfo, NetworkConfig, NodeId, NodeIdentity, NodeRole, PairingInfo,
    RequestorState, Response, Running, Storage, UpdateProvider, Value, VendorId, WifiCredentials,
    Window,
};

/// The fake engine as the suite sees it; it keeps the engine it handed out last so that
/// [`EngineUnderTest::read_attribute`] reads through the fake's `read` hook.
#[derive(Default)]
struct FakeUnderTest {
    last: Mutex<Option<FakeEngine>>,
}

impl EngineUnderTest for FakeUnderTest {
    fn engine(&self) -> Box<dyn Engine> {
        let fake = FakeEngine::new();
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(fake.clone());
        Box::new(fake)
    }

    fn read_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Value> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .expect("an engine was handed out")
            .read(endpoint, cluster, attribute)
    }

    fn data_version(&self, endpoint: EndpointId, cluster: ClusterId) -> Option<u32> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .expect("an engine was handed out")
            .data_version(endpoint, cluster)
    }

    fn advertising(&self) -> Option<AdvertisingFixture> {
        let fake = FakeEngine::new().advertising_over_bluetooth();
        Some(AdvertisingFixture {
            engine: Box::new(fake.clone()),
            air: Box::new(FakeAir(fake)),
        })
    }

    fn host_wifi(&self) -> Option<HostWifiFixture> {
        let host = FakeHost::new();
        let fake = FakeEngine::new()
            .advertising_over_bluetooth()
            .setting_up_wifi(&host);
        Some(HostWifiFixture {
            engine: Box::new(fake.clone()),
            host: Box::new(host),
            air: Box::new(FakeAir(fake.clone())),
            commissioner: Box::new(FakeCommissioner(fake)),
        })
    }

    fn self_update(&self) -> Option<SelfUpdateFixture> {
        let fake = FakeEngine::new().taking_updates();
        Some(SelfUpdateFixture {
            engine: Box::new(fake.clone()),
            provider: Box::new(FakeProviderNode(fake)),
            patience: std::time::Duration::from_secs(10),
        })
    }
}

/// The provider of a fake engine: an administrator of fabric 1 with a script.
struct FakeProviderNode(FakeEngine);

impl FakeProviderNode {
    const IT: UpdateProvider = UpdateProvider {
        fabric: FabricIndex::new(1),
        node: NodeId::new(0x0000_0000_0001_B669),
        endpoint: EndpointId::new(0),
    };
}

impl ProviderUnderTest for FakeProviderNode {
    fn join(&self, _node: &dyn Running) -> UpdateProvider {
        self.0
            .add_fabric(FabricInfo {
                index: Self::IT.fabric,
                fabric_id: 0x0000_0000_0000_00FA,
                node_id: 0x0000_0000_0000_0042,
                vendor_id: VendorId::new(0xFFF1),
                label: String::from("provider"),
            })
            .expect("the fake node joins the fabric of the provider");
        Self::IT
    }

    fn become_default(&self) {
        self.0
            .write_default_provider(Self::IT.fabric, Some(Self::IT))
            .expect("the fake node takes its default provider");
    }

    fn offer(&self, image: Vec<u8>) {
        self.0
            .set_provider(Self::IT, FakeProvider::offering(image))
            .expect("the provider is on the fabric of the fake node");
        self.0
            .announce_provider(Self::IT)
            .expect("the fake node hears the announcement");
    }

    fn withdraw(&self) {
        self.0
            .set_provider(Self::IT, FakeProvider::empty())
            .expect("the provider is on the fabric of the fake node");
    }

    fn saw_applied(&self, _patience: std::time::Duration) -> Option<u32> {
        self.0
            .applied_updates()
            .last()
            .map(|applied| applied.version)
    }

    fn node_state(&self) -> Option<RequestorState> {
        self.0.update_state()
    }
}

/// The commissioner of a fake engine: the fake's own.
struct FakeCommissioner(FakeEngine);

impl WifiCommissionerUnderTest for FakeCommissioner {
    fn commission(&self, _node: &dyn Running, ssid: &[u8], password: &[u8]) -> Result<(), String> {
        let fabric = FabricInfo {
            index: FabricIndex::new(1),
            vendor_id: matter_rs_engine::VendorId::new(0xFFF1),
            fabric_id: 0x1234,
            node_id: 1,
            label: String::from("commissioner"),
        };
        self.0
            .commission_over_bluetooth(fabric, WifiCredentials::new(ssid, password))
            .map_err(|error| error.to_string())
    }
}

/// The radio of a fake engine: what the fake says it advertises.
struct FakeAir(FakeEngine);

impl AirUnderTest for FakeAir {
    fn advertised(&self) -> Option<u16> {
        self.0.advertised_over_bluetooth()
    }

    fn unplug(&self) {
        self.0
            .set_bluetooth_adapter(Some(BluetoothFault::NoAdapter));
    }

    fn plug(&self) {
        self.0.set_bluetooth_adapter(None);
    }

    fn set_host_network(&self, connected: bool) {
        self.0.set_host_network(connected);
    }

    fn names_bluetooth(&self, qr_text: &str) -> bool {
        FakeEngine::qr_names_bluetooth(qr_text)
    }
}

matter_rs_engine::contract_tests!(FakeUnderTest::default());

/// A fake engine that serves no groups, as an engine built without them.
#[derive(Default)]
struct FakeWithoutGroups(FakeUnderTest);

impl EngineUnderTest for FakeWithoutGroups {
    fn engine(&self) -> Box<dyn Engine> {
        let fake = FakeEngine::with_capabilities(Capabilities {
            groups: None,
            ..Capabilities::unbounded()
        });
        *self.0.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(fake.clone());
        Box::new(fake)
    }

    fn read_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Value> {
        self.0.read_attribute(endpoint, cluster, attribute)
    }

    fn data_version(&self, endpoint: EndpointId, cluster: ClusterId) -> Option<u32> {
        self.0.data_version(endpoint, cluster)
    }
}

/// The two cases about groups hold for an engine without groups as well: it refuses an
/// endpoint that asks for them and still refuses a listed Groups cluster.
#[test]
fn an_engine_without_groups_keeps_the_group_rules() {
    matter_rs_engine::contract::groups_are_served_where_asked_or_refused(
        &FakeWithoutGroups::default(),
    );
    matter_rs_engine::contract::groups_cluster_in_list_rejected(&FakeWithoutGroups::default());
}

/// The suite names every case once, and the table and the macro agree on the names.
#[test]
fn every_case_is_in_the_table() {
    let names: Vec<&str> = CASES.iter().map(|(name, _)| *name).collect();
    for expected in [
        "start_stop_restart",
        "second_start_is_already_running",
        "duplicate_endpoint_rejected",
        "unknown_parent_rejected",
        "missing_initial_value_rejected",
        "global_attribute_in_list_rejected",
        "manage_write_of_unlisted_attribute_rejected",
        "endpoint_can_be_re_added",
        "endpoints_ready_at_any_time",
        "remove_cascades_to_composed_parts",
        "set_attribute_on_unknown_path_rejected",
        "set_attributes_is_atomic",
        "unchanged_value_is_not_reported",
        "unchanged_values_of_a_batch_are_not_reported",
        "capacity_matches_capabilities",
        "commissioning_state_readable",
        "basic_window_open_close_are_events",
        "pairing_info_redacted_and_stable",
        "a_verifier_in_place_of_the_passcode",
        "factory_reset_reopens_window_and_clears_engine_keys",
        "engine_keys_are_namespaced",
        "stop_ends_event_stream",
        "respond_unknown_correlation_rejected",
        "set_reachable_on_bridged_endpoint",
        "errors_never_contain_the_passcode",
        "tags_are_served_on_the_descriptor",
        "groups_are_served_where_asked_or_refused",
        "groups_cluster_in_list_rejected",
        "bluetooth_advertising_follows_the_network_of_the_host",
        "host_wifi_is_off_unless_asked_for",
        "a_host_with_a_network_is_offered_no_wifi",
        "a_host_without_a_network_is_given_a_wifi",
        "a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was",
        "self_update_is_off_unless_asked_for",
        "self_update_providers_belong_to_their_fabric",
        "self_update_fetches_and_applies_an_offered_image",
        "self_update_refuses_what_was_not_offered",
    ] {
        assert!(names.contains(&expected), "case {expected} is missing");
    }
}

/// The suite must stay engine-agnostic: its source names nothing of the fake engine.
#[test]
fn contract_module_uses_only_the_facade() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/contract");
    let mut files = 0;
    for entry in std::fs::read_dir(&directory).expect("the contract module directory") {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_some_and(|e| e == "rs") {
            files += 1;
            let source = std::fs::read_to_string(&path).expect("readable source");
            // The cases about updates build their image files with the helpers for it,
            // which are no engine.
            let source = source.replace("testing::update::", "");
            for forbidden in ["FakeEngine", "testing::", "mod testing", "EmittedEvent"] {
                assert!(
                    !source.contains(forbidden),
                    "{} names {forbidden}, which belongs to the fake engine",
                    path.display()
                );
            }
        }
    }
    assert!(files >= 2, "the module has a root and its cases");
}

/// A wrapper around the fake engine that breaks one rule: the commissioning state it reports
/// is wrong. The suite must catch it, and only the cases that pin that rule may fail.
#[derive(Clone)]
struct BrokenEngine(FakeEngine);

struct BrokenRunning(Box<dyn Running>);

impl Engine for BrokenEngine {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: NodeRole,
        storage: Arc<dyn Storage>,
    ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>> {
        Box::pin(async move {
            let inner = self
                .0
                .start(identity, network, attestation, role, storage)
                .await?;
            let broken: Box<dyn Running> = Box::new(BrokenRunning(inner));
            Ok(broken)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

impl Running for BrokenRunning {
    fn add_endpoint(&self, description: EndpointDescription) -> BoxFuture<'_, Result<(), Error>> {
        self.0.add_endpoint(description)
    }

    fn remove_endpoint(&self, endpoint: EndpointId) -> BoxFuture<'_, Result<(), Error>> {
        self.0.remove_endpoint(endpoint)
    }

    fn endpoints_ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.0.endpoints_ready()
    }

    fn set_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.set_attribute(endpoint, cluster, attribute, value)
    }

    fn set_attributes(&self, values: Vec<AttributeValue>) -> BoxFuture<'_, Result<(), Error>> {
        self.0.set_attributes(values)
    }

    fn emit_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.emit_event(endpoint, cluster, event, payload)
    }

    fn set_reachable(
        &self,
        endpoint: EndpointId,
        reachable: bool,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.set_reachable(endpoint, reachable)
    }

    fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.respond(correlation, response)
    }

    /// Wrong: always reports a commissioned node without a window.
    fn commissioning_state(&self) -> BoxFuture<'_, Result<CommissioningState, Error>> {
        Box::pin(async move {
            self.0.commissioning_state().await?;
            Ok(CommissioningState {
                commissioned: true,
                window: None,
            })
        })
    }

    fn open_commissioning_window(
        &self,
        window: Window,
        timeout: std::time::Duration,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.open_commissioning_window(window, timeout)
    }

    fn close_commissioning_window(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.0.close_commissioning_window()
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>> {
        self.0.fabrics()
    }

    fn remove_fabric(&self, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.0.remove_fabric(fabric)
    }

    fn pairing_info(&self) -> BoxFuture<'_, Result<PairingInfo, Error>> {
        self.0.pairing_info()
    }

    fn factory_reset(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.0.factory_reset()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn next_event(&self) -> BoxFuture<'_, Result<Event, Error>> {
        self.0.next_event()
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.0.stop()
    }
}

struct BrokenUnderTest;

impl EngineUnderTest for BrokenUnderTest {
    fn engine(&self) -> Box<dyn Engine> {
        Box::new(BrokenEngine(FakeEngine::new()))
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(2)
    }
}

/// The suite is not vacuous: an engine that reports the commissioning state wrong fails the
/// cases that pin that rule, named, and the cases that do not read the state still pass.
#[test]
fn broken_engine_fails_the_suite() {
    let mut failed: Vec<&str> = Vec::new();
    for (name, case) in CASES {
        let outcome = catch_unwind(AssertUnwindSafe(|| case(&BrokenUnderTest)));
        if outcome.is_err() {
            failed.push(name);
        }
    }
    for expected in [
        "commissioning_state_readable",
        "start_stop_restart",
        "basic_window_open_close_are_events",
        "factory_reset_reopens_window_and_clears_engine_keys",
    ] {
        assert!(
            failed.contains(&expected),
            "the wrong commissioning state went unnoticed by {expected}; failed: {failed:?}"
        );
    }
    for unrelated in [
        "duplicate_endpoint_rejected",
        "stop_ends_event_stream",
        "set_attributes_is_atomic",
    ] {
        assert!(
            !failed.contains(&unrelated),
            "{unrelated} does not read the state and must pass; failed: {failed:?}"
        );
    }
}
