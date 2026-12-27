//! The bridge keeps the engine it was started on for as long as it runs.
//!
//! Some engines stop their node when they are dropped. The test imitates such an engine with a
//! wrapper around the fake engine and checks that the bridge does not drop it early.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::Forward;
use matter_rs_bridge::Bridge;
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, BoxFuture, Capabilities, Engine, Error, MemoryStorage, NetworkConfig,
    NodeIdentity, NodeRole, ProductId, Running, Secret, Storage, VendorId,
};

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "lifetime-test".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

type Node = Arc<Mutex<Option<Arc<dyn Running>>>>;

/// An engine that stops its node when it is dropped, as the rs-matter engine does, and records
/// the drop.
struct StopsOnDrop {
    inner: FakeEngine,
    node: Node,
    dropped: Arc<AtomicBool>,
}

impl Drop for StopsOnDrop {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
        let node = self.node.lock().unwrap().take();
        if let Some(node) = node {
            let _ = block_on(node.stop());
        }
    }
}

impl Engine for StopsOnDrop {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: NodeRole,
        storage: Arc<dyn Storage>,
    ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>> {
        Box::pin(async move {
            let running = self
                .inner
                .start(identity, network, attestation, role, storage)
                .await?;
            let running: Arc<dyn Running> = Arc::from(running);
            *self.node.lock().unwrap() = Some(Arc::clone(&running));
            let forward: Box<dyn Running> = Box::new(Forward::new(running));
            Ok(forward)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
}

#[test]
fn bridge_keeps_the_engine_alive() {
    let fake = FakeEngine::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let engine = StopsOnDrop {
        inner: fake.clone(),
        node: Node::default(),
        dropped: Arc::clone(&dropped),
    };

    let bridge = block_on(Bridge::start(
        Box::new(engine),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        Arc::new(MemoryStorage::new()),
    ))
    .unwrap();

    // `start` has returned: the engine is still there and the node still serves.
    assert!(!dropped.load(Ordering::SeqCst), "the engine was dropped");
    assert!(fake.is_running(), "the node stopped");
    block_on(bridge.commissioning_state()).unwrap();

    block_on(bridge.stop()).unwrap();
    drop(bridge);
    assert!(
        dropped.load(Ordering::SeqCst),
        "the engine was not dropped with the bridge"
    );
}
