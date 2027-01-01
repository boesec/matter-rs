//! The engine contract on rs-matter, in process: the engine-agnostic suite of the facade
//! (`matter_rs_engine::contract`) run against a real node on a dedicated thread, plus what
//! only this engine can show: fabrics minted into the storage and read back, mDNS
//! announcements, the response timeout, the state file permissions, the log capture and the
//! refusals that come from rs-matter itself.
//!
//! Every test starts its own node on an ephemeral Matter port; the mDNS responders share port
//! 5353. The interface comes from the engine's heuristic, or from `MATTER_RS_TEST_INTERFACE`.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::{EngineUnderTest, block_on_within};
use matter_rs_engine::testing::block_on;
use matter_rs_engine::{
    Attestation, AttributeId, Capabilities, ClusterDescription, ClusterId, CommandId,
    CommissioningState, DeviceType, DeviceTypeId, EndpointDescription, EndpointId, Engine, Error,
    Event, FabricIndex, GroupLimits, MemoryStorage, NetworkConfig, NodeIdentity, NodeRole,
    ProductId, Response, Running, Secret, Status, StopReason, Storage, Value, VendorId, Window,
};
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::{
    CanonAeadKeyRef, CanonPkcSecretKey, Crypto, SecretKey, SigningSecretKey, test_only_crypto,
};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::fabric::FabricPersist;
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::transport::network::mdns::{MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT};

use crate::addresses::Interfaces;
use crate::engine::RsMatterEngine;
use crate::matter::new_matter;
use crate::store::{FacadeKvStore, KeyIndex};

const AGGREGATOR: EndpointId = EndpointId::new(1);
const LIGHT: EndpointId = EndpointId::new(2);
const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const ON: CommandId = CommandId::new(0x01);
const TOGGLE: CommandId = CommandId::new(0x02);
const LEVEL: ClusterId = ClusterId::new(0x0008);
const CURRENT_LEVEL: AttributeId = AttributeId::new(0x0000);
const ON_OFF_LIGHT: DeviceTypeId = DeviceTypeId::new(0x0100);

/// The passcode of every test identity; the test vector of the reference study.
const PASSCODE: u32 = 20_202_021;
/// The manual pairing code of `PASSCODE` with discriminator 3840.
const MANUAL_CODE: &str = "34970112332";

/// How long a test waits for an event before it fails.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Test node".into(),
        node_label: "Test node".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "contract-test".into(),
        setup: Secret::new(PASSCODE).into(),
        discriminator: 3840,
    }
}

/// An ephemeral Matter port on the interface the environment names, or the engine's choice.
pub(crate) fn network() -> NetworkConfig {
    NetworkConfig {
        interface: std::env::var("MATTER_RS_TEST_INTERFACE")
            .ok()
            .filter(|name| !name.is_empty()),
        port: 0,
        ..NetworkConfig::default()
    }
}

pub(crate) fn engine() -> RsMatterEngine {
    RsMatterEngine::new().with_response_timeout(Duration::from_millis(200))
}

/// The rs-matter engine as the engine-agnostic suite sees it: a short response timeout and a
/// small endpoint capacity, so that the capacity case exhausts it quickly. It keeps the engine
/// it handed out last, so that [`EngineUnderTest::read_attribute`] reads the engine thread's
/// table, the state the handler answers clients from.
#[derive(Default)]
struct RsMatterUnderTest {
    last: Mutex<Option<Arc<RsMatterEngine>>>,
}

/// An engine shared between the suite, which owns it as a `Box<dyn Engine>`, and the
/// [`RsMatterUnderTest`] that reads through it.
pub(crate) struct SharedEngine(pub(crate) Arc<RsMatterEngine>);

impl Engine for SharedEngine {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: NodeRole,
        storage: Arc<dyn Storage>,
    ) -> matter_rs_engine::BoxFuture<'_, Result<Box<dyn Running>, Error>> {
        self.0.start(identity, network, attestation, role, storage)
    }

    fn capabilities(&self) -> Capabilities {
        Engine::capabilities(&*self.0)
    }

    #[cfg(feature = "controller")]
    fn controller(&self) -> Option<&dyn matter_rs_engine::ControllerEngine> {
        self.0.controller()
    }
}

impl EngineUnderTest for RsMatterUnderTest {
    fn engine(&self) -> Box<dyn Engine> {
        let engine = Arc::new(engine().with_endpoint_capacity(8));
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&engine));
        Box::new(SharedEngine(engine))
    }

    fn network(&self) -> NetworkConfig {
        network()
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
            .read_attribute(endpoint, cluster, attribute)
    }

    fn data_version(&self, endpoint: EndpointId, cluster: ClusterId) -> Option<u32> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .expect("an engine was handed out")
            .data_version(endpoint, cluster)
    }

    #[cfg(all(
        feature = "host-wifi",
        feature = "ble-advertise",
        feature = "ble-transport"
    ))]
    fn host_wifi(&self) -> Option<matter_rs_engine::contract::HostWifiFixture> {
        Some(crate::host_wifi_on_rsmatter::fixture(|engine| {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(engine));
        }))
    }

    #[cfg(all(feature = "self-update", feature = "controller"))]
    fn self_update(&self) -> Option<matter_rs_engine::contract::SelfUpdateFixture> {
        Some(crate::self_update_on_rsmatter::fixture(|engine| {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(engine));
        }))
    }

    #[cfg(feature = "ble-advertise")]
    fn advertising(&self) -> Option<matter_rs_engine::contract::AdvertisingFixture> {
        let beacon = crate::beacon_fake::FakeBeacon::new();
        // The host of the fixture has no network until the suite gives it one; the host of
        // the test run has one all along.
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let judge = Arc::clone(&connected);
        let engine = Arc::new(
            engine()
                .with_endpoint_capacity(8)
                .with_beacon(Arc::clone(&beacon) as Arc<dyn crate::ble::Beacon>)
                .with_advertising_patience(crate::advertise_on_rsmatter::short_patience())
                .with_interfaces(quick_looks())
                .with_host_network(Arc::new(move || {
                    judge.load(std::sync::atomic::Ordering::SeqCst)
                })),
        );
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&engine));
        Some(matter_rs_engine::contract::AdvertisingFixture {
            engine: Box::new(SharedEngine(engine)),
            air: Box::new(OnAir(beacon, connected)),
        })
    }
}

/// The fake beacon as the suite looks at it.
#[cfg(feature = "ble-advertise")]
struct OnAir(
    Arc<crate::beacon_fake::FakeBeacon>,
    Arc<std::sync::atomic::AtomicBool>,
);

/// The interfaces of this host, looked at often enough for a test that changes what the
/// host says about its network.
#[cfg(feature = "ble-advertise")]
pub(crate) fn quick_looks() -> crate::addresses::Interfaces {
    crate::addresses::Interfaces {
        interval: Duration::from_millis(100),
        offline_interval: Duration::from_millis(100),
        ..crate::addresses::Interfaces::default()
    }
}

#[cfg(feature = "ble-advertise")]
impl matter_rs_engine::contract::AirUnderTest for OnAir {
    fn advertised(&self) -> Option<u16> {
        self.0
            .advertised()
            .map(|advertised| advertised.discriminator)
    }

    fn unplug(&self) {
        self.0.unplug();
    }

    fn plug(&self) {
        self.0.plug();
    }

    fn set_host_network(&self, connected: bool) {
        self.1.store(connected, std::sync::atomic::Ordering::SeqCst);
    }

    fn names_bluetooth(&self, qr_text: &str) -> bool {
        crate::advertise_on_rsmatter::found_over(qr_text)
            .contains(rs_matter::pairing::DiscoveryCapabilities::BLE)
    }
}

matter_rs_engine::contract_tests!(RsMatterUnderTest::default());

/// The same suite once more on a node whose controller is started: the node's contract holds
/// whether or not the controller's fabric is in its fabric table.
#[cfg(feature = "controller")]
mod with_controller {
    use std::sync::Arc;

    use matter_rs_engine::contract::EngineUnderTest;
    use matter_rs_engine::{
        Attestation, AttestationTrust, AttributeId, BoxFuture, Capabilities, ClusterId,
        ControllerIdentity, EndpointId, Engine, Error, NetworkConfig, NodeId, NodeIdentity,
        NodeRole, Running, Storage, Value, VendorId,
    };

    use super::RsMatterUnderTest;

    /// An engine that starts its controller with every node it starts.
    struct WithController(Box<dyn Engine>);

    impl Engine for WithController {
        fn start(
            &self,
            identity: NodeIdentity,
            network: NetworkConfig,
            attestation: Attestation,
            role: NodeRole,
            storage: Arc<dyn Storage>,
        ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>> {
            Box::pin(async move {
                let node = self
                    .0
                    .start(identity, network, attestation, role, storage)
                    .await?;
                let controller = self.0.controller().expect("the engine has a controller");
                // The handle is not kept: the controller runs until its node stops.
                controller
                    .start_controller(
                        ControllerIdentity {
                            fabric_id: 0xC0,
                            node_id: NodeId::new(0xC1),
                            vendor_id: VendorId::new(0xFFF1),
                            fabric_label: String::from("controller"),
                        },
                        AttestationTrust::default(),
                    )
                    .await?;
                Ok(node)
            })
        }

        fn capabilities(&self) -> Capabilities {
            self.0.capabilities()
        }
    }

    #[derive(Default)]
    struct UnderTest(RsMatterUnderTest);

    impl EngineUnderTest for UnderTest {
        fn engine(&self) -> Box<dyn Engine> {
            Box::new(WithController(self.0.engine()))
        }

        fn network(&self) -> NetworkConfig {
            self.0.network()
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

        /// The node that takes updates is a provider of them too, to the devices of its
        /// controller: the two clusters are on one root endpoint.
        #[cfg(feature = "self-update")]
        fn self_update(&self) -> Option<matter_rs_engine::contract::SelfUpdateFixture> {
            self.0
                .self_update()
                .map(|fixture| matter_rs_engine::contract::SelfUpdateFixture {
                    engine: Box::new(WithController(fixture.engine)),
                    ..fixture
                })
        }

        #[cfg(feature = "ble-advertise")]
        fn advertising(&self) -> Option<matter_rs_engine::contract::AdvertisingFixture> {
            self.0
                .advertising()
                .map(|fixture| matter_rs_engine::contract::AdvertisingFixture {
                    engine: Box::new(WithController(fixture.engine)),
                    air: fixture.air,
                })
        }
    }

    matter_rs_engine::contract_tests!(UnderTest::default());
}

pub(crate) fn start_with(
    engine: &RsMatterEngine,
    identity: NodeIdentity,
    storage: Arc<dyn Storage>,
) -> Arc<dyn Running> {
    let engine: &dyn Engine = engine;
    let node = block_on(engine.start(
        identity,
        network(),
        Attestation::Test,
        NodeRole::Bridge {
            aggregator: AGGREGATOR,
        },
        storage,
    ))
    .expect("the node starts");
    Arc::from(node)
}

pub(crate) fn start(engine: &RsMatterEngine, storage: Arc<dyn Storage>) -> Arc<dyn Running> {
    start_with(engine, identity(), storage)
}

fn on_off_cluster() -> ClusterDescription {
    ClusterDescription {
        id: ON_OFF,
        revision: 6,
        feature_map: 0,
        attributes: vec![ON_OFF_ATTRIBUTE],
        accepted_commands: vec![ON, TOGGLE],
        generated_commands: vec![],
        events: vec![],
        manage_writes: vec![],
    }
}

fn level_cluster() -> ClusterDescription {
    ClusterDescription {
        id: LEVEL,
        revision: 6,
        feature_map: 0,
        attributes: vec![CURRENT_LEVEL],
        accepted_commands: vec![],
        generated_commands: vec![],
        events: vec![],
        manage_writes: vec![],
    }
}

fn light(id: EndpointId) -> EndpointDescription {
    EndpointDescription {
        id,
        device_types: vec![DeviceType {
            id: ON_OFF_LIGHT,
            revision: 3,
        }],
        clusters: vec![on_off_cluster(), level_cluster()],
        parent: None,
        initial_values: vec![
            (ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(false)),
            (LEVEL, CURRENT_LEVEL, Value::U8(0)),
        ],
        tags: vec![],
        groups: false,
    }
}

fn next_event(node: &dyn Running) -> Event {
    block_on_within(node.next_event(), EVENT_TIMEOUT).expect("an event")
}

pub(crate) fn stop(node: &dyn Running) {
    block_on_within(node.stop(), EVENT_TIMEOUT).expect("the node stops");
}

/// The endpoint capacity is a setting of this engine, and its other limits are rs-matter's
/// compile-time constants.
#[test]
fn configured_capacity_is_reported() {
    let engine = engine().with_endpoint_capacity(2);
    let expected = Capabilities {
        max_endpoints: Some(2),
        // One place of rs-matter's fabric table is the controller's when it is built in.
        max_fabrics: Some(if cfg!(feature = "controller") { 15 } else { 16 }),
        max_subscriptions: Some(48),
        enhanced_window: false,
        // rs-matter's group table as the feature `groups` of this crate sizes it.
        groups: cfg!(feature = "groups").then_some(GroupLimits {
            groups_per_fabric: Some(32),
            endpoints_per_group: Some(128),
        }),
    };
    assert_eq!(Engine::capabilities(&engine), expected);
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    assert_eq!(node.capabilities(), expected);
    block_on(node.add_endpoint(light(EndpointId::new(2)))).unwrap();
    block_on(node.add_endpoint(light(EndpointId::new(3)))).unwrap();
    assert_eq!(
        block_on(node.add_endpoint(light(EndpointId::new(4)))),
        Err(Error::CapacityExceeded { what: "endpoints" })
    );
    stop(&*node);
}

/// An endpoint added beyond the capacity is refused on its own: the node keeps running, the
/// endpoints it has keep their values and take new ones, and the room a removal frees is
/// usable again. A composed device that only partly fits leaves what was added before the
/// refusal for the product to remove (the bridge role does).
#[test]
fn add_beyond_capacity_fails_for_that_endpoint_only() {
    let engine = engine().with_endpoint_capacity(3);
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let (first, second, parent, child) = (
        EndpointId::new(2),
        EndpointId::new(3),
        EndpointId::new(10),
        EndpointId::new(11),
    );
    block_on(node.add_endpoint(light(first))).unwrap();
    block_on(node.add_endpoint(light(second))).unwrap();
    block_on(node.set_attribute(first, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(true))).unwrap();

    // A composed device: its parent takes the last free place, its part finds none.
    block_on(node.add_endpoint(light(parent))).unwrap();
    let part = EndpointDescription {
        parent: Some(parent),
        ..light(child)
    };
    for _ in 0..2 {
        assert_eq!(
            block_on(node.add_endpoint(part.clone())),
            Err(Error::CapacityExceeded { what: "endpoints" })
        );
    }

    // Nothing of the refused endpoint exists, and the others are untouched and still served.
    assert_eq!(engine.read_attribute(child, ON_OFF, ON_OFF_ATTRIBUTE), None);
    assert_eq!(
        engine.read_attribute(first, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(true))
    );
    assert_eq!(
        engine.read_attribute(second, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(false))
    );
    block_on(node.set_attribute(second, LEVEL, CURRENT_LEVEL, Value::U8(200))).unwrap();
    assert_eq!(
        engine.read_attribute(second, LEVEL, CURRENT_LEVEL),
        Some(Value::U8(200))
    );
    assert_eq!(
        block_on(node.set_attribute(child, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(true))),
        Err(Error::UnknownEndpoint(child))
    );

    // The product removes the half-added device; the freed place takes another endpoint.
    block_on(node.remove_endpoint(parent)).unwrap();
    block_on(node.add_endpoint(light(child))).unwrap();
    assert_eq!(
        engine.read_attribute(child, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(false))
    );
    assert_eq!(
        block_on(node.add_endpoint(light(parent))),
        Err(Error::CapacityExceeded { what: "endpoints" })
    );
    // The node never stopped over any of it.
    assert_eq!(
        block_on(node.commissioning_state()).map(|state| state.commissioned),
        Ok(false)
    );
    stop(&*node);
}

/// The capacity is a number, not a preallocation: a node sized for several hundred endpoints
/// takes them all, serves the last like the first and refuses the one beyond.
#[test]
fn several_hundred_endpoints_fit_a_capacity_sized_for_them() {
    const ENDPOINTS: u16 = 400;
    let engine = engine().with_endpoint_capacity(usize::from(ENDPOINTS));
    assert_eq!(
        Engine::capabilities(&engine).max_endpoints,
        Some(usize::from(ENDPOINTS))
    );
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    for id in 2..2 + ENDPOINTS {
        block_on(node.add_endpoint(light(EndpointId::new(id)))).unwrap();
    }
    let last = EndpointId::new(ENDPOINTS + 1);
    block_on(node.set_attribute(last, LEVEL, CURRENT_LEVEL, Value::U8(7))).unwrap();
    assert_eq!(
        engine.read_attribute(last, LEVEL, CURRENT_LEVEL),
        Some(Value::U8(7))
    );
    assert_eq!(
        block_on(node.add_endpoint(light(EndpointId::new(ENDPOINTS + 2)))),
        Err(Error::CapacityExceeded { what: "endpoints" })
    );
    stop(&*node);
}

/// Installs a fabric into `storage`, beside those it has, the way a commissioner would leave
/// it: a root CA, a node operational certificate signed by it and the fabric record under
/// rs-matter's keys.
pub(crate) fn install_fabric(storage: &Arc<dyn Storage>, fabric_id: u64, node_id: u64) -> u8 {
    const IPK: [u8; 16] = [0x5a; 16];

    let crypto = test_only_crypto();
    let mut rcac_buffer = [0_u8; 1024];
    let mut rcac_generator = RcacGenerator::new(&mut rcac_buffer);
    let (rcac_key, rcac) = rcac_generator
        .generate(&crypto, fabric_id, VALID_FOREVER)
        .expect("root certificate");

    let node_key = crypto.generate_secret_key().expect("node key");
    let mut node_secret = CanonPkcSecretKey::new();
    node_key
        .write_canon(&mut node_secret)
        .expect("canonical key");
    let mut csr_buffer = [0_u8; 1024];
    let csr = node_key.csr(&mut csr_buffer).expect("csr");

    let mut noc_buffer = [0_u8; 1024];
    let mut generator = NocGenerator::create(rcac_key.reference(), rcac, &[], &mut noc_buffer)
        .expect("noc generator");
    let noc = generator
        .generate(&crypto, csr, node_id, &[], VALID_FOREVER)
        .expect("node certificate");

    // A node object only for its fabric table and persistence; it never runs.
    let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(storage)).expect("key index"));
    let kv = matter.kv(FacadeKvStore::new(Arc::clone(storage), Arc::clone(&index)));
    matter.with_state(|state| {
        state
            .fabrics
            .load_persist(
                FacadeKvStore::new(Arc::clone(storage), index),
                &mut [0_u8; 4096],
            )
            .expect("the fabrics of the storage");
        let fabric = state
            .fabrics
            .add(
                &crypto,
                node_secret.reference(),
                rcac,
                noc,
                &[],
                Some(CanonAeadKeyRef::new(&IPK)),
                0xFFF1,
                node_id,
            )
            .expect("fabric added");
        let index = fabric.fab_idx();
        // No two fabrics of a node have the same label.
        let label = match state.fabrics.iter().count() {
            1 => String::from("contract"),
            count => format!("contract {count}"),
        };
        let fabric = state
            .fabrics
            .update_label(index, &label)
            .expect("label set");
        let mut persist = FabricPersist::new(&kv);
        persist.store(fabric).expect("fabric stored");
        persist
            .store_next_fab_idx(state.fabrics.next_fab_idx())
            .expect("next index stored");
        persist.run().expect("persisted");
        index.get()
    })
}

#[test]
fn fabrics_survive_restart_in_storage() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let index = install_fabric(&storage, 0x1234, 0x5678);

    let engine = engine();
    let node = start(&engine, Arc::clone(&storage));
    let fabrics = block_on(node.fabrics()).unwrap();
    assert_eq!(fabrics.len(), 1);
    assert_eq!(fabrics[0].index, FabricIndex::new(index));
    assert_eq!(fabrics[0].vendor_id, VendorId::new(0xFFF1));
    assert_eq!(fabrics[0].fabric_id, 0x1234);
    assert_eq!(fabrics[0].node_id, 0x5678);
    assert_eq!(fabrics[0].label, "contract");
    // A commissioned node starts without a window.
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        CommissioningState {
            commissioned: true,
            window: None,
        }
    );
    stop(&*node);
    assert_eq!(next_event(&*node), Event::Stopped(StopReason::Requested));

    // The fabric lives in the storage, under the engine's keys.
    let memory = Arc::new(MemoryStorage::new());
    let memory_storage: Arc<dyn Storage> = memory.clone();
    install_fabric(&memory_storage, 1, 2);
    assert!(
        memory
            .keys()
            .iter()
            .all(|key| key.starts_with("engine/rsmatter/")),
        "{:?}",
        memory.keys()
    );

    // Restart: still there. Removing it reports the events, opens the window, because it was
    // the last one, and persists the removal.
    let node = start(&engine, Arc::clone(&storage));
    assert_eq!(block_on(node.fabrics()).unwrap().len(), 1);
    block_on(node.remove_fabric(FabricIndex::new(index))).unwrap();
    assert_eq!(
        block_on(node.remove_fabric(FabricIndex::new(index))),
        Err(Error::UnknownFabric(FabricIndex::new(index)))
    );
    assert_eq!(
        next_event(&*node),
        Event::FabricRemoved(FabricIndex::new(index))
    );
    assert_eq!(
        next_event(&*node),
        Event::CommissioningChanged(CommissioningState {
            commissioned: false,
            window: Some(Window::Basic),
        })
    );
    stop(&*node);
    assert_eq!(next_event(&*node), Event::Stopped(StopReason::Requested));

    let node = start(&engine, Arc::clone(&storage));
    assert_eq!(block_on(node.fabrics()).unwrap(), vec![]);
    stop(&*node);
}

#[test]
fn factory_reset_removes_fabrics_and_keys() {
    let memory = Arc::new(MemoryStorage::new());
    let storage: Arc<dyn Storage> = memory.clone();
    let index = install_fabric(&storage, 0x42, 0x43);
    memory.store("bridge/own", b"kept").unwrap();

    let engine = engine();
    let node = start(&engine, Arc::clone(&storage));
    block_on(node.add_endpoint(light(LIGHT))).unwrap();
    block_on(node.factory_reset()).unwrap();
    assert_eq!(
        next_event(&*node),
        Event::FabricRemoved(FabricIndex::new(index))
    );
    assert_eq!(
        next_event(&*node),
        Event::CommissioningChanged(CommissioningState {
            commissioned: false,
            window: None,
        })
    );
    assert_eq!(block_on(node.fabrics()).unwrap(), vec![]);
    // The engine's keys are gone, the product's stay; the node keeps running.
    assert_eq!(memory.keys(), vec!["bridge/own"]);
    block_on(node.set_attribute(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(true))).unwrap();
    block_on(node.open_commissioning_window(Window::Basic, Duration::from_secs(300))).unwrap();
    assert_eq!(
        next_event(&*node),
        Event::CommissioningChanged(CommissioningState {
            commissioned: false,
            window: Some(Window::Basic),
        })
    );
    stop(&*node);
}

#[test]
fn unanswered_command_times_out() {
    use crate::channel::Shared;
    use crate::handler::DynamicHandler;
    use crate::matter::new_matter;
    use crate::table::Table;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use std::cell::RefCell;
    use std::rc::Rc;

    // The handler waits for the product's response with its timeout; the Interaction Model
    // turns the error into a `Failure` status for the client.
    let shared = Arc::new(Shared::new());
    let table = Rc::new(RefCell::new(Table::new(AGGREGATOR, 4)));
    let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let handler = DynamicHandler::new(
        table,
        Arc::clone(&shared),
        Duration::from_millis(100),
        &matter,
    );

    let correlation = shared.issue();
    let started = Instant::now();
    let error = block_on_within(handler.response(correlation), Duration::from_secs(5)).unwrap_err();
    assert_eq!(
        error.code(),
        rs_matter::dm::DmErrorCode::Status(rs_matter::dm::ImStatusErrorCode::Failure)
    );
    assert!(started.elapsed() >= Duration::from_millis(100));
    // A late response is unknown.
    assert_eq!(
        shared.respond(correlation, Response::success()),
        Err(Error::UnknownCorrelation(correlation))
    );

    // Answered in time, the response gets through. The product answers before the handler
    // waits: the response is queued for the correlation and the first poll of the wait finds
    // it, so no scheduler or clock decides the outcome (the wait polls the response before
    // its timer, so even an elapsed timeout cannot win).
    let correlation = shared.issue();
    shared
        .respond(correlation, Response::status(Status::ConstraintError))
        .unwrap();
    let response = block_on_within(handler.response(correlation), Duration::from_secs(5)).unwrap();
    assert_eq!(response.status, Status::ConstraintError);
    // The answer was consumed; a second one is unknown.
    assert_eq!(
        shared.respond(correlation, Response::success()),
        Err(Error::UnknownCorrelation(correlation))
    );
}

/// A DNS query for the commissionable service type.
fn mdns_query() -> Vec<u8> {
    mdns_query_for(["_matterc", "_udp"])
}

/// A DNS query for a service type, or for a subtype of one.
pub(crate) fn mdns_query_for<const N: usize>(service: [&str; N]) -> Vec<u8> {
    let mut packet = vec![
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    for label in service.into_iter().chain(["local"]) {
        packet.push(u8::try_from(label.len()).unwrap());
        packet.extend_from_slice(label.as_bytes());
    }
    packet.extend_from_slice(&[0x00, 0x00, 0x0C, 0x00, 0x01]);
    packet
}

pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// A listener on the mDNS port, joined to the group on the node's interface, sees the
/// node's announcements and its multicast answers. Its multicast interface is set
/// explicitly, as the engine does, so that a multi-homed host loops the packets back.
pub(crate) fn mdns_listener(ipv4: Ipv4Addr) -> UdpSocket {
    let listener = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .unwrap();
    listener.set_reuse_address(true).unwrap();
    #[cfg(unix)]
    listener.set_reuse_port(true).unwrap();
    listener
        .bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT)).into())
        .unwrap();
    listener.set_multicast_if_v4(&ipv4).unwrap();
    listener.set_multicast_loop_v4(true).unwrap();
    let listener: UdpSocket = listener.into();
    listener
        .join_multicast_v4(&MDNS_IPV4_BROADCAST_ADDR, &ipv4)
        .unwrap();
    listener
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    listener
}

/// Starts a node with `discriminator` and returns its answer to `query`, for the commissionable
/// service type or a subtype of it, as received over multicast or by a legacy unicast querier.
/// Only an answer with `label` in it counts: the node also announces itself and answers others,
/// and which of the packets comes first is not defined.
fn commissionable_answer(
    discriminator: u16,
    unique_id: &str,
    query: &[u8],
    label: &[u8],
) -> Option<Vec<u8>> {
    let config = network();
    let interface = Interfaces::default().select(&config).expect("an interface");
    let Some(ipv4) = interface.ipv4 else {
        panic!("the test needs an interface with an IPv4 address");
    };

    let listener = mdns_listener(ipv4);
    // A legacy (unicast) querier on an ephemeral port gets a unicast answer.
    let querier = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    querier
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();

    let mut identity = identity();
    identity.discriminator = discriminator;
    identity.unique_id = unique_id.into();
    let engine = engine();
    let node = start_with(&engine, identity, Arc::new(MemoryStorage::new()));

    let group = SocketAddr::V4(SocketAddrV4::new(MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT));
    let direct = SocketAddr::V4(SocketAddrV4::new(ipv4, MDNS_PORT));
    // DNS wire format puts a length byte before every label, so the service name is matched
    // by its first label and the node by the discriminator in its TXT record. The answer to
    // the query carries the address records too, which the announcement of another service
    // of the same node need not.
    let key = format!("D={discriminator}");
    let is_answer = |packet: &[u8]| {
        contains(packet, b"_matterc")
            && contains(packet, key.as_bytes())
            && contains(packet, label)
            && packet[7] > 0
    };
    // Other tests of this process run their own nodes, which answer the same queries; every
    // packet that is waiting is read, not just the first one, so that their announcements
    // cannot crowd this node's out.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = None;
    let mut buffer = [0_u8; 2048];
    while Instant::now() < deadline && seen.is_none() {
        listener.send_to(query, group).unwrap();
        querier.send_to(query, direct).unwrap();
        for socket in [&listener, &querier] {
            while seen.is_none()
                && let Ok((len, _)) = socket.recv_from(&mut buffer)
            {
                if is_answer(&buffer[..len]) {
                    seen = Some(buffer[..len].to_vec());
                }
            }
        }
    }
    stop(&*node);
    seen
}

#[test]
fn node_announces_on_mdns() {
    assert!(
        commissionable_answer(2345, "mdns-test", &mdns_query(), b"_matterc").is_some(),
        "no _matterc._udp answer with D=2345 was received"
    );
}

/// What a commissioner needs from the commissionable record before it connects: a pairing
/// hint that is not zero (a zero one is invalid, and the key is always written), the device
/// type, and the link-local IPv6 address next to the routable ones.
#[test]
fn commissionable_record_is_complete() {
    let answer = commissionable_answer(2346, "mdns-record-test", &mdns_query(), b"_matterc")
        .expect("a _matterc._udp answer with D=2346");
    // TXT strings are length-prefixed, so a key is matched with the length byte in front.
    let txt = |entry: &str| {
        let mut bytes = vec![u8::try_from(entry.len()).unwrap()];
        bytes.extend_from_slice(entry.as_bytes());
        contains(&answer, &bytes)
    };
    assert!(txt("PH=33"), "pairing hint: power cycle and device manual");
    assert!(txt("DT=14"), "device type: aggregator");
    // A commissioner that looks for a kind of device asks for the subtype.
    let subtype = mdns_query_for(["_T14", "_sub", "_matterc", "_udp"]);
    assert!(
        commissionable_answer(2347, "mdns-subtype-test", &subtype, b"\x04_T14").is_some(),
        "device type subtype"
    );

    let interface = Interfaces::default()
        .select(&network())
        .expect("an interface");
    for address in &interface.ipv6 {
        assert!(
            contains(&answer, &address.octets()),
            "the answer has no AAAA record for an IPv6 address of the interface"
        );
    }
    #[cfg(target_os = "linux")]
    if !interface.ipv6.is_empty() {
        assert!(
            interface
                .ipv6
                .iter()
                .any(|ip| ip.segments()[0] & 0xFFC0 == 0xFE80),
            "an interface with IPv6 has a link-local address, and the node announces it"
        );
    }
}

#[cfg(unix)]
#[test]
fn state_files_are_restricted() {
    use std::os::unix::fs::PermissionsExt as _;

    use matter_rs_engine::DirectoryStorage;

    let directory = std::env::temp_dir().join(format!(
        "matter-rs-engine-rsmatter-{}-state",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    let storage = Arc::new(DirectoryStorage::open(&directory).unwrap());
    let engine = engine();
    let node = start(&engine, storage);
    // Adding an endpoint bumps the configuration version, which rs-matter persists.
    block_on(node.add_endpoint(light(LIGHT))).unwrap();
    stop(&*node);

    let mode = std::fs::metadata(&directory).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "directory mode {mode:o}");
    let mut files = 0;
    for entry in std::fs::read_dir(&directory).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(name.starts_with("engine%2Frsmatter%2F"), "{name}");
        let mode = entry.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}: mode {mode:o}");
        files += 1;
    }
    assert!(
        files >= 2,
        "the configuration version and the key index are persisted"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// A logger that keeps every line, so that tests can look for secrets in them.
///
/// Lines are kept only while a test records, so that the other tests of the process do not
/// pile up theirs.
pub(crate) struct Capture(Mutex<Vec<Arc<str>>>, Mutex<VecDeque<String>>, AtomicUsize);

/// Keeps the capture recording until it is dropped.
pub(crate) struct Recording(&'static Capture);

impl Drop for Recording {
    fn drop(&mut self) {
        self.0.2.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many of the latest lines are kept for a failure message: those at `info` and above,
/// and at `debug` those of the controller and of DNS-SD.
const RECENT_LINES: usize = 2000;

impl Capture {
    /// Starts keeping every line, of every thread of the process.
    pub(crate) fn record(&'static self) -> Recording {
        self.2.fetch_add(1, Ordering::SeqCst);
        Recording(self)
    }

    /// Every line logged while a test recorded.
    ///
    /// The lines are shared, not copied: a copy of a long log would hold up every node of
    /// the process that logs meanwhile.
    pub(crate) fn lines(&self) -> Vec<Arc<str>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The latest lines (see [`RECENT_LINES`]), each with the time since the first line and
    /// the thread that logged it: what a case that is given up shows of the engine.
    #[cfg_attr(not(feature = "controller"), allow(dead_code))]
    pub(crate) fn recent(&self) -> String {
        let recent = self.1.lock().unwrap_or_else(PoisonError::into_inner);
        recent.iter().fold(String::new(), |mut text, line| {
            text.push_str(line);
            text.push('\n');
            text
        })
    }
}

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // A test device on a thread of its own is the other side: what it logs about the
        // network it is given is not what this engine logs.
        let other_side = std::thread::current().name() == Some("bluetooth-lamp");
        if self.2.load(Ordering::SeqCst) > 0 && !other_side {
            // Formatted before the lock is taken, here and below: every node of the process
            // logs each packet of the network, and on a busy one they would all wait in turn.
            let line = format!("{} {}", record.level(), record.args()).into();
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line);
        }
        let target = record.target();
        let detail = target.contains("::controller") || target.contains("mdns");
        if record.level() <= log::Level::Info || (detail && record.level() <= log::Level::Debug) {
            static START: OnceLock<std::time::Instant> = OnceLock::new();
            let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
            let thread = std::thread::current();
            let line = format!(
                "{:>8.3} [{}] {} {}: {}",
                elapsed.as_secs_f64(),
                thread.name().unwrap_or("?"),
                record.level(),
                record.target(),
                record.args()
            );
            let mut recent = self.1.lock().unwrap_or_else(PoisonError::into_inner);
            if recent.len() == RECENT_LINES {
                recent.pop_front();
            }
            recent.push_back(line);
        }
    }

    fn flush(&self) {}
}

/// The first of `lines` that holds one of `secrets`.
///
/// The secrets are built by the caller, once: rendering them again for every line takes minutes
/// on a long log.
#[cfg_attr(not(feature = "controller"), allow(dead_code))]
pub(crate) fn line_with_a_secret<'a>(lines: &'a [Arc<str>], secrets: &[String]) -> Option<&'a str> {
    lines
        .iter()
        .find(|line| secrets.iter().any(|secret| line.contains(secret.as_str())))
        .map(|line| &**line)
}

pub(crate) fn capture() -> &'static Capture {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture(
            Mutex::new(Vec::new()),
            Mutex::new(VecDeque::new()),
            AtomicUsize::new(0),
        )));
        log::set_logger(capture).expect("the first logger of the process");
        log::set_max_level(log::LevelFilter::Trace);
        capture
    })
}

#[test]
fn logs_contain_no_secret() {
    let capture = capture();
    let _recording = capture.record();
    let engine = engine();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let info = block_on(node.pairing_info()).unwrap();
    assert_eq!(info.manual_code.expose(), MANUAL_CODE);
    block_on(node.close_commissioning_window()).unwrap();
    assert!(matches!(next_event(&*node), Event::CommissioningChanged(_)));
    block_on(node.open_commissioning_window(Window::Basic, Duration::from_secs(600))).unwrap();
    assert!(matches!(next_event(&*node), Event::CommissioningChanged(_)));
    block_on(node.add_endpoint(light(LIGHT))).unwrap();
    stop(&*node);
    assert_eq!(next_event(&*node), Event::Stopped(StopReason::Requested));

    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.contains("node started")),
        "the engine logged nothing; the capture is not installed"
    );
    let qr = info.qr_text.expose().as_str();
    for line in &lines {
        assert!(
            !line.contains(&PASSCODE.to_string()),
            "passcode in log: {line}"
        );
        assert!(!line.contains(MANUAL_CODE), "manual code in log: {line}");
        assert!(
            !line.contains("3497-011-2332"),
            "manual code in log: {line}"
        );
        assert!(!line.contains(qr), "QR text in log: {line}");
        assert!(!line.contains("MT:"), "QR text in log: {line}");
    }
}

/// A second window while one is open is rs-matter's refusal, reported as an engine error.
#[test]
fn second_window_while_open_is_refused() {
    let engine = engine();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    assert!(matches!(
        block_on(node.open_commissioning_window(Window::Basic, Duration::from_secs(60))),
        Err(Error::Engine(_))
    ));
    stop(&*node);
    assert_eq!(next_event(&*node), Event::Stopped(StopReason::Requested));
}

/// The running node's pairing information is rs-matter's own computation, and it matches
/// the offline computation of `pairing_info_for` and the known manual code of the test vector.
#[test]
fn pairing_info_matches_the_offline_computation() {
    let engine = engine();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let info = block_on(node.pairing_info()).unwrap();
    assert_eq!(info.manual_code.expose(), MANUAL_CODE);
    assert_eq!(
        crate::pairing_info_for(&identity()).unwrap().qr_text,
        info.qr_text
    );
    stop(&*node);
}

/// The text of the QR code of [`identity`]: the standard flow, found on the IP network and
/// nowhere else. A node that is not told to advertise over Bluetooth shows exactly this, in
/// every build.
const QR_TEXT: &str = "MT:-24J0AFN00KA0648G00";

/// What a commissioner is given of a node that does not advertise over Bluetooth is pinned
/// byte for byte: the text of the QR code, the manual code and the discriminator, from the
/// running node and from the computation without one.
#[test]
fn pairing_data_without_bluetooth_is_pinned() {
    let engine = engine();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let info = block_on(node.pairing_info()).unwrap();
    assert_eq!(info.qr_text.expose(), QR_TEXT);
    assert_eq!(info.manual_code.expose(), MANUAL_CODE);
    assert_eq!(info.discriminator, 3840);
    assert_eq!(crate::pairing_info_for(&identity()).unwrap(), info);
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        CommissioningState {
            commissioned: false,
            window: Some(Window::Basic),
        }
    );
    stop(&*node);
}

/// A network configuration naming an interface the host does not have is refused before the
/// node starts, and the engine is free afterwards.
#[test]
fn missing_interface_rejected() {
    let engine = engine();
    let engine_ref: &dyn Engine = &engine;
    let missing_interface = NetworkConfig {
        interface: Some(String::from("no-such-interface")),
        ..network()
    };
    let error = block_on(engine_ref.start(
        identity(),
        missing_interface,
        Attestation::Test,
        NodeRole::Bridge {
            aggregator: AGGREGATOR,
        },
        Arc::new(MemoryStorage::new()),
    ))
    .map(|_| ())
    .unwrap_err();
    assert!(matches!(&error, Error::InvalidIdentity { reason } if reason.contains("interface")));

    let node = start(&engine, Arc::new(MemoryStorage::new()));
    stop(&*node);
}
