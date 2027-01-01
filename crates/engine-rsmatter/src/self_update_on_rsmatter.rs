//! A node that takes updates of its own software, in process: a node of this engine, and the
//! engine's controller on another node as the provider of the updates, over real sockets.
//!
//! The cases of the engine suite (`matter_rs_engine::contract`) run against the fixture of
//! this module. The tests here are about what is this engine's own: what a node that was not
//! told to take updates lists and stores, what one that is told lists more, and what becomes
//! of the default providers of a node that takes updates no more.

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::controller::ControllerFixture;
use matter_rs_engine::contract::{
    DEFAULT_PASSCODE, ProviderUnderTest, SelfUpdateFixture, block_on_within,
};
use matter_rs_engine::{
    AppliedUpdate, Attestation, AttributeId, AttributeOutcome, AttributePath, AttributeWrite,
    ClusterId, ConcreteAttributePath, ControllerIdentity, ControllerRunning, Engine, Error,
    ImageHeader, MemoryStorage, NodeId, NodeRole, PairingTarget, ROOT_ENDPOINT, RequestorState,
    Running, Secret, Storage, UpdateEnd, UpdateProvider, UpdateRequest, Value,
};

use crate::contract_on_rsmatter::{SharedEngine, identity, network};
use crate::controller_on_rsmatter::{AGGREGATOR, ControllerNode, Fixture, accepting};
use crate::engine::RsMatterEngine;
use crate::self_update::Patience;
use crate::store::KeyIndex;

/// The node under test in the fabric of the provider.
const NODE: NodeId = NodeId::new(0x51);

/// How long a step between the two nodes may take.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Longer than any update of these tests runs.
const UPDATE_LIMIT: Duration = Duration::from_secs(900);

const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
const DEVICE_TYPE_LIST: AttributeId = AttributeId::new(0x0000);
const SERVER_LIST: AttributeId = AttributeId::new(0x0001);
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const CONFIGURATION_VERSION: AttributeId = AttributeId::new(0x0018);
const REQUESTOR: ClusterId = ClusterId::new(0x002A);
const DEFAULT_PROVIDERS: AttributeId = AttributeId::new(0x0000);
const UPDATE_STATE: AttributeId = AttributeId::new(0x0002);
const ROOT_NODE: u64 = 0x0016;
const OTA_REQUESTOR: u64 = 0x0012;
/// The Interaction Model status `UNSUPPORTED_CLUSTER`.
const UNSUPPORTED_CLUSTER: u8 = 0xC3;

/// The patience of a node of these tests: a provider that is not there is given up
/// sooner than in a product, and a provider that is there has the time a loaded test run
/// needs.
fn patience() -> Patience {
    Patience {
        answer: Duration::from_secs(40),
        block: Duration::from_secs(60),
    }
}

/// An engine whose node takes updates.
fn taking_updates() -> Arc<RsMatterEngine> {
    Arc::new(
        crate::contract_on_rsmatter::engine()
            .with_endpoint_capacity(8)
            .taking_updates()
            .with_update_patience(patience()),
    )
}

/// An engine whose node takes none, of the same build.
fn taking_none() -> Arc<RsMatterEngine> {
    Arc::new(crate::contract_on_rsmatter::engine().with_endpoint_capacity(8))
}

/// The fixture of the engine suite: `seen` is told the engine the cases start.
pub(crate) fn fixture(seen: impl FnOnce(&Arc<RsMatterEngine>)) -> SelfUpdateFixture {
    let engine = taking_updates();
    seen(&engine);
    SelfUpdateFixture {
        provider: Box::new(Provider::new(Arc::clone(&engine))),
        engine: Box::new(SharedEngine(engine)),
        patience: TIMEOUT,
    }
}

type Update = JoinHandle<Result<UpdateEnd, Error>>;

/// The provider: the controller of this engine on a node of its own, which commissions the
/// node under test and updates it.
struct Provider {
    /// The engine of the node under test, which knows the port the node is on.
    under_test: Arc<RsMatterEngine>,
    controller: Arc<dyn ControllerRunning>,
    identity: ControllerIdentity,
    /// The update in progress.
    update: Mutex<Option<Update>>,
    _node: ControllerNode,
    _fixture: Fixture,
}

impl Provider {
    fn new(under_test: Arc<RsMatterEngine>) -> Self {
        let fixture = Fixture::new();
        let node = fixture.node(Arc::new(MemoryStorage::new()));
        let identity = ControllerFixture::identity(&fixture);
        let controller = block_on_within(
            ControllerFixture::engine(&fixture)
                .start_controller(identity.clone(), ControllerFixture::trust(&fixture)),
            TIMEOUT,
        )
        .expect("the controller starts");
        Self {
            under_test,
            controller: Arc::from(controller),
            identity,
            update: Mutex::new(None),
            _node: node,
            _fixture: fixture,
        }
    }

    fn update(&self) -> std::sync::MutexGuard<'_, Option<Update>> {
        self.update.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the update in progress, when there is one, and returns how it ended.
    fn end_update(&self) -> Option<Result<UpdateEnd, Error>> {
        let update = self.update().take()?;
        if !update.is_finished() {
            // An update that ended in the meantime has nothing to cancel.
            let _ = block_on_within(self.controller.cancel_update(NODE), TIMEOUT);
        }
        Some(update.join().expect("the update ends"))
    }

    fn read(&self, cluster: ClusterId, attribute: AttributeId) -> AttributeOutcome {
        let reports = block_on_within(
            self.controller.read(
                NODE,
                vec![AttributePath::new(ROOT_ENDPOINT, cluster, attribute)],
            ),
            TIMEOUT,
        )
        .expect("the node answers its administrator");
        reports
            .into_iter()
            .next()
            .expect("a concrete path has a report")
            .outcome
    }

    fn value(&self, cluster: ClusterId, attribute: AttributeId) -> Value {
        match self.read(cluster, attribute) {
            AttributeOutcome::Value { value, .. } => value,
            AttributeOutcome::Status(status) => {
                panic!("{cluster}/{attribute} was read and the node said {status:?}")
            }
        }
    }

    /// The clusters the root endpoint lists.
    fn server_list(&self) -> Vec<u64> {
        numbers(&self.value(DESCRIPTOR, SERVER_LIST))
    }

    /// The device types the root endpoint lists.
    fn device_types(&self) -> Vec<u64> {
        let Value::List(types) = self.value(DESCRIPTOR, DEVICE_TYPE_LIST) else {
            panic!("the list of device types is no list");
        };
        types
            .iter()
            .map(|entry| {
                let Value::Struct(fields) = entry else {
                    panic!("a device type is no structure: {entry:?}");
                };
                let id = fields.iter().find(|(tag, _)| *tag == 0).expect("an id");
                number(&id.1)
            })
            .collect()
    }

    fn configuration_version(&self) -> u64 {
        number(&self.value(BASIC_INFORMATION, CONFIGURATION_VERSION))
    }
}

fn number(value: &Value) -> u64 {
    match value {
        Value::U8(number) => u64::from(*number),
        Value::U16(number) => u64::from(*number),
        Value::U32(number) => u64::from(*number),
        Value::U64(number) => *number,
        other => panic!("{other:?} is no number"),
    }
}

fn numbers(value: &Value) -> Vec<u64> {
    let Value::List(entries) = value else {
        panic!("{value:?} is no list");
    };
    entries.iter().map(number).collect()
}

impl ProviderUnderTest for Provider {
    fn join(&self, node: &dyn Running) -> UpdateProvider {
        // By its address: the nodes of the engine suite all have one discriminator.
        let port = self.under_test.local_port().expect("the node runs");
        block_on_within(
            self.controller.commission(
                PairingTarget::Address {
                    address: SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                    passcode: Secret::new(DEFAULT_PASSCODE),
                },
                NODE,
                accepting(),
            ),
            TIMEOUT,
        )
        .expect("the provider commissions the node");
        let fabrics = block_on_within(node.fabrics(), TIMEOUT).expect("the node answers");
        let fabric = fabrics
            .iter()
            .find(|fabric| fabric.fabric_id == self.identity.fabric_id)
            .expect("the node is on the fabric of the provider");
        UpdateProvider {
            fabric: fabric.index,
            node: self.identity.node_id,
            endpoint: ROOT_ENDPOINT,
        }
    }

    fn become_default(&self) {
        let location = Value::Struct(vec![
            (1, Value::U64(self.identity.node_id.raw())),
            (2, Value::U16(ROOT_ENDPOINT.raw())),
        ]);
        let written = block_on_within(
            self.controller.write(
                NODE,
                vec![AttributeWrite::new(
                    ConcreteAttributePath {
                        endpoint: ROOT_ENDPOINT,
                        cluster: REQUESTOR,
                        attribute: DEFAULT_PROVIDERS,
                    },
                    Value::List(vec![location]),
                )],
                None,
            ),
            TIMEOUT,
        )
        .expect("the node answers its administrator");
        assert!(
            written.iter().all(|result| result.status.is_success()),
            "the default provider was not written: {written:?}"
        );
    }

    fn offer(&self, image: Vec<u8>) {
        self.end_update();
        let version = ImageHeader::parse(&image)
            .expect("the suite offers an image file")
            .software_version;
        let controller = Arc::clone(&self.controller);
        let request = UpdateRequest::new(version, Arc::new(image));
        *self.update() = Some(thread::spawn(move || {
            block_on_within(controller.update(NODE, request), UPDATE_LIMIT)
        }));
    }

    fn withdraw(&self) {
        self.end_update();
    }

    fn saw_applied(&self, patience: Duration) -> Option<u32> {
        let end = Instant::now() + patience;
        loop {
            if self.update().as_ref()?.is_finished() {
                break;
            }
            if Instant::now() >= end {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let update = self.update().take()?;
        match update.join().expect("the update ends") {
            Ok(UpdateEnd::Updated { version }) => Some(version),
            other => panic!("the update of the provider ended as {other:?}"),
        }
    }

    fn node_state(&self) -> Option<RequestorState> {
        match self.read(REQUESTOR, UPDATE_STATE) {
            AttributeOutcome::Value { value, .. } => Some(RequestorState::from_raw(
                u8::try_from(number(&value)).expect("a state is one octet"),
            )),
            AttributeOutcome::Status(_) => None,
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        // A test that failed is not held up by the update it left.
        if !thread::panicking() {
            self.end_update();
        }
    }
}

/// Starts the node of `engine` as the engine suite does.
fn start(engine: &RsMatterEngine, storage: Arc<dyn Storage>) -> Box<dyn Running> {
    let engine: &dyn Engine = engine;
    let node = block_on_within(
        engine.start(
            identity(),
            network(),
            Attestation::Test,
            NodeRole::Bridge {
                aggregator: AGGREGATOR,
            },
            storage,
        ),
        TIMEOUT,
    )
    .expect("the node starts");
    block_on_within(node.endpoints_ready(), TIMEOUT).expect("the node answers");
    node
}

fn stop(node: &dyn Running) {
    block_on_within(node.stop(), TIMEOUT).expect("the node stops");
}

fn stored(storage: &Arc<dyn Storage>, key: u16) -> bool {
    KeyIndex::load(Arc::clone(storage))
        .expect("the storage is read")
        .keys()
        .contains(&key)
}

/// A node that was not told to take updates is the node of a build that cannot take any:
/// its root endpoint lists no requestor cluster and no device type but the root node's,
/// the cluster is not there for a client that asks for it all the same, the node has no
/// side that takes updates, and nothing of a requestor is in its storage. A node that was
/// told lists exactly the cluster and the device type more.
#[test]
fn a_node_that_takes_no_updates_lists_and_stores_nothing_of_them() {
    let engine = taking_none();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let node = start(&engine, Arc::clone(&storage));
    assert!(node.self_update().is_none());
    let admin = Provider::new(Arc::clone(&engine));
    admin.join(&*node);

    let without = admin.server_list();
    assert!(
        !without.contains(&u64::from(REQUESTOR.raw())),
        "a node that takes no updates lists the requestor cluster: {without:x?}"
    );
    assert_eq!(admin.device_types(), [ROOT_NODE]);
    match admin.read(REQUESTOR, UPDATE_STATE) {
        AttributeOutcome::Status(status) => assert_eq!(status.code, UNSUPPORTED_CLUSTER),
        AttributeOutcome::Value { value, .. } => {
            panic!("a node that takes no updates shows a state of one: {value:?}")
        }
    }
    assert_eq!(admin.node_state(), None);
    // Nothing counted a change of the node either: the version of its configuration is
    // the one every node starts with.
    assert_eq!(admin.configuration_version(), 1);
    stop(&*node);
    for key in [
        rs_matter::persist::OTA_PROVIDERS_KEY,
        rs_matter::persist::RUNNING_VERSION_KEY,
    ] {
        assert!(!stored(&storage, key), "key {key} of a requestor is stored");
    }
    drop(admin);

    let engine = taking_updates();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    assert!(node.self_update().is_some());
    let admin = Provider::new(Arc::clone(&engine));
    admin.join(&*node);
    let mut with_requestor = without;
    with_requestor.push(u64::from(REQUESTOR.raw()));
    with_requestor.sort_unstable();
    let mut listed = admin.server_list();
    listed.sort_unstable();
    assert_eq!(
        listed, with_requestor,
        "a node that takes updates lists the requestor cluster and nothing else more"
    );
    assert_eq!(admin.device_types(), [ROOT_NODE, OTA_REQUESTOR]);
    assert_eq!(admin.node_state(), Some(RequestorState::Idle));
    stop(&*node);
}

/// A provider that answers that it does not want to hear of the new version was reached: it
/// may have ended the update when it saw the version itself. That is no reason to tell it
/// again, unlike a provider that is not there.
#[test]
fn a_provider_that_takes_no_notice_of_the_new_version_was_told() {
    let engine = taking_updates();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let admin = Provider::new(Arc::clone(&engine));
    let provider = admin.join(&*node);
    let updates = node.self_update().expect("the node takes updates");
    let applied = |provider| AppliedUpdate {
        provider,
        token: vec![1; 8],
        version: 2,
    };
    // No update of the node is in progress, so it has no access to the provider.
    assert_eq!(
        block_on_within(updates.notify_applied(applied(provider)), TIMEOUT),
        Ok(())
    );
    let nobody = UpdateProvider {
        node: NodeId::new(0x77),
        ..provider
    };
    assert_eq!(
        block_on_within(updates.notify_applied(applied(nobody)), TIMEOUT),
        Err(Error::ProviderUnreachable(nobody))
    );
    stop(&*node);
}

/// A node that took updates and takes none any more is told so at its start: it forgets
/// the default providers its fabrics gave it and what the requestor kept, lists the
/// cluster no more, and counts that as a change of its configuration. Told to take
/// updates again, it knows no provider.
#[test]
fn a_node_that_takes_updates_no_more_forgets_its_providers() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let engine = taking_updates();
    let node = start(&engine, Arc::clone(&storage));
    let admin = Provider::new(Arc::clone(&engine));
    let provider = admin.join(&*node);
    admin.become_default();
    let updates = node.self_update().expect("the node takes updates");
    // The write is answered after the list changed.
    assert_eq!(
        block_on_within(updates.providers(), TIMEOUT),
        Ok(vec![provider])
    );
    // A product that does not hold the node hears of it through the engine.
    let heard = engine.own_updates().expect("the node takes updates");
    assert_eq!(
        block_on_within(heard.next_signal(), TIMEOUT),
        Ok(matter_rs_engine::Event::UpdateProvidersChanged)
    );
    assert_eq!(
        block_on_within(heard.side().providers(), TIMEOUT),
        Ok(vec![provider])
    );
    let before = admin.configuration_version();
    stop(&*node);
    assert_eq!(
        block_on_within(heard.next_signal(), TIMEOUT),
        Err(Error::NotRunning)
    );
    assert!(engine.own_updates().is_none(), "no node runs");
    assert!(stored(&storage, rs_matter::persist::OTA_PROVIDERS_KEY));
    assert!(stored(&storage, rs_matter::persist::RUNNING_VERSION_KEY));

    // The same node, not told to take updates. The administrator finds it again on its
    // new port.
    let off = taking_none();
    let node = start(&off, Arc::clone(&storage));
    assert!(node.self_update().is_none());
    assert!(off.own_updates().is_none());
    assert!(!admin.server_list().contains(&u64::from(REQUESTOR.raw())));
    assert_eq!(admin.device_types(), [ROOT_NODE]);
    assert_eq!(admin.configuration_version(), before + 1);
    stop(&*node);
    assert!(!stored(&storage, rs_matter::persist::OTA_PROVIDERS_KEY));
    assert!(!stored(&storage, rs_matter::persist::RUNNING_VERSION_KEY));

    // And started once more as it is: nothing changes a second time.
    let node = start(&off, Arc::clone(&storage));
    assert_eq!(admin.configuration_version(), before + 1);
    stop(&*node);

    let node = start(&engine, storage);
    let updates = node.self_update().expect("the node takes updates");
    assert_eq!(
        block_on_within(updates.providers(), TIMEOUT),
        Ok(Vec::new())
    );
    assert_eq!(admin.configuration_version(), before + 2);
    assert_eq!(admin.device_types(), [ROOT_NODE, OTA_REQUESTOR]);
    stop(&*node);
}
