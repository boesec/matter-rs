//! A commissioned node that starts waits for the devices of its adapters before it answers a
//! controller. The MQTT adapter is through with them without a broker, and with a device the
//! engine refuses.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::{Duration, Instant};

use matter_rs_adapter_api::DEFAULT_DEVICES_TIMEOUT;
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{Capabilities, FabricIndex, FabricInfo, VendorId};
use support::{ClosedPort, Harness, config, two_devices};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neither_a_dead_broker_nor_a_refused_device_holds_the_node_back() {
    let closed = ClosedPort::new();
    // Room for one of the two devices.
    let fake = FakeEngine::with_capabilities(Capabilities {
        max_endpoints: Some(1),
        ..Capabilities::unbounded()
    });
    let before = Harness::start_on(fake.clone(), config(closed.port, ""), two_devices()).await;
    fake.add_fabric(FabricInfo {
        index: FabricIndex::new(1),
        vendor_id: VendorId::new(0xFFF1),
        fabric_id: 1,
        node_id: 1,
        label: "home".into(),
    })
    .unwrap();
    before.shutdown().await;

    let started = Instant::now();
    let harness = Harness::start_on(fake.clone(), config(closed.port, ""), two_devices()).await;
    harness.wait_for(|| !fake.is_held_back()).await;
    assert!(
        started.elapsed() < DEFAULT_DEVICES_TIMEOUT - Duration::from_secs(5),
        "the node waited for the time limit"
    );
    assert_eq!(fake.endpoints().len(), 1);
    harness.shutdown().await;
}
