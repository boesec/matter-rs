//! The name of a device when a controller writes one while the adapter gives another.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use common::Forward;
use matter_rs_bridge::ids::bridged_device_basic_information as bdbi;
use matter_rs_bridge::{Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, InitialValues};
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, BoxFuture, Capabilities, Engine, Error, MemoryStorage, NetworkConfig,
    NodeIdentity, NodeRole, ProductId, Running, Secret, Status, Storage, Value, VendorId,
};

/// An engine a controller of which writes the name `Written` once: when the bridge has just
/// decided on a name of its own and the engine does not have it yet.
struct WritesInBetween(FakeEngine);

impl Engine for WritesInBetween {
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
            let fake = self.0.clone();
            let written = AtomicBool::new(false);
            let node: Box<dyn Running> = Box::new(Forward::new(Arc::from(node)).before_set(
                move |endpoint, cluster, attribute| {
                    if (cluster, attribute) == (bdbi::CLUSTER, bdbi::NODE_LABEL)
                        && !written.swap(true, Ordering::SeqCst)
                    {
                        let name = Value::from("Written");
                        let answer = block_on(fake.write(endpoint, cluster, attribute, name));
                        assert_eq!(answer.expect("the node runs").status, Status::Success);
                    }
                },
            ));
            Ok(node)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[test]
fn a_name_a_controller_writes_meanwhile_has_the_last_word() {
    let fake = FakeEngine::new();
    let bridge = block_on(Bridge::start(
        Box::new(WritesInBetween(fake.clone())),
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
            unique_id: "names-test".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        },
        NetworkConfig::default(),
        Attestation::Test,
        Arc::new(MemoryStorage::new()),
    ))
    .expect("the bridge starts");
    let bridge = Arc::new(bridge);
    let (sender, commands) = channel();
    let product = thread::spawn({
        let bridge = Arc::clone(&bridge);
        move || {
            while let Ok(command) = block_on(bridge.next_command()) {
                let _ = sender.send(command);
            }
        }
    });
    let key = DeviceKey::new("lamp").unwrap();
    let lamp = block_on(bridge.add_device(
        DeviceSpec::single(key, "Lamp", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    ))
    .expect("the device is added");
    let endpoint = lamp.endpoints().unwrap()[0].endpoint;

    block_on(lamp.set_name("Given")).unwrap();
    commands
        .recv_timeout(Duration::from_secs(5))
        .expect("the adapter is told of the name");
    assert_eq!(
        fake.read(endpoint, bdbi::CLUSTER, bdbi::NODE_LABEL),
        Some(Value::from("Written"))
    );
    block_on(bridge.stop()).unwrap();
    product.join().unwrap();
}
