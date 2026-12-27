//! A commissioned node that starts also waits for an adapter that brings devices of its own:
//! one that has no definitions from the configuration, and knows from elsewhere what was
//! there before the restart. On the fake engine, with a paused clock.

#![cfg(all(feature = "std", feature = "role-bridge"))]

use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterId, BoxFuture, DEFAULT_DEVICES_TIMEOUT, Error, Supervisor,
    SupervisorOptions, TokioTimer,
};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Options,
};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, FabricIndex, FabricInfo, MemoryStorage, NetworkConfig, NodeIdentity, ProductId,
    Secret, VendorId,
};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

async fn start_bridge(fake: &FakeEngine) -> Bridge {
    Bridge::start_with(
        Box::new(fake.clone()),
        NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: "matter-rs".into(),
            product_name: "Bridge".into(),
            node_label: "Bridge".into(),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: "0.1.0".into(),
            unique_id: "bridge-1".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        },
        NetworkConfig::default(),
        Attestation::Test,
        Arc::new(MemoryStorage::new()),
        Options {
            timer: Some(Arc::new(TokioTimer)),
            ..Options::default()
        },
    )
    .await
    .expect("the bridge starts")
}

/// A node that was commissioned before, started again without its devices.
async fn restarted() -> (FakeEngine, Supervisor) {
    let fake = FakeEngine::new();
    let before = start_bridge(&fake).await;
    fake.add_fabric(FabricInfo {
        index: FabricIndex::new(1),
        vendor_id: VendorId::new(0xFFF1),
        fabric_id: 1,
        node_id: 1,
        label: "home".into(),
    })
    .unwrap();
    before.stop().await.unwrap();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    assert!(fake.is_held_back(), "the restarted node is held back");
    (fake, supervisor)
}

fn run(supervisor: &Supervisor) -> JoinHandle<Result<(), Error>> {
    let supervisor = supervisor.clone();
    tokio::spawn(async move { supervisor.run().await })
}

/// Adds one device it knows by itself once the semaphore has a permit; without `says_so` it
/// never tells that it is through.
struct Own {
    permit: Arc<Semaphore>,
    says_so: bool,
}

impl Adapter for Own {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            self.permit.acquire().await.expect("open").forget();
            let spec = DeviceSpec::single(
                DeviceKey::new("node:2:1").unwrap(),
                "Lamp",
                DeviceKind::OnOffLight,
            );
            ctx.devices()
                .add(spec, InitialValues::new().value(Attribute::OnOff, false))
                .await?;
            if self.says_so {
                ctx.devices().all_added();
            }
            ctx.shutdown().await;
            Ok(())
        })
    }
}

async fn released(fake: &FakeEngine) -> Duration {
    let started = Instant::now();
    while fake.is_held_back() {
        assert!(started.elapsed() < Duration::from_secs(600), "never");
        sleep(Duration::from_millis(1)).await;
    }
    started.elapsed()
}

#[tokio::test(start_paused = true)]
async fn the_node_waits_for_an_adapter_with_devices_of_its_own() {
    let (fake, supervisor) = restarted().await;
    let permit = Arc::new(Semaphore::new(0));
    let handed = Arc::clone(&permit);
    supervisor
        .add_with_own_devices(AdapterId::new("own", "nodes"), move || {
            Ok(Box::new(Own {
                permit: Arc::clone(&handed),
                says_so: true,
            }))
        })
        .unwrap();
    let running = run(&supervisor);

    sleep(Duration::from_secs(5)).await;
    assert!(fake.is_held_back(), "its device is not there yet");
    assert!(fake.endpoints().is_empty());

    permit.add_permits(1);
    let after = released(&fake).await;
    assert!(after < Duration::from_secs(1), "{after:?}");
    assert_eq!(fake.endpoints().len(), 1, "the device was there first");
    supervisor.shutdown();
    running.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn one_that_never_says_so_costs_the_limit_and_no_more() {
    let (fake, supervisor) = restarted().await;
    supervisor
        .add_with_own_devices(AdapterId::new("own", "nodes"), || {
            Ok(Box::new(Own {
                permit: Arc::new(Semaphore::new(1)),
                says_so: false,
            }))
        })
        .unwrap();
    let running = run(&supervisor);
    let after = released(&fake).await;
    assert!(after >= DEFAULT_DEVICES_TIMEOUT, "{after:?}");
    assert!(
        after < DEFAULT_DEVICES_TIMEOUT + Duration::from_secs(1),
        "{after:?}"
    );
    supervisor.shutdown();
    running.await.unwrap().unwrap();
}

/// The same adapter added the plain way is not waited for: it has no definitions.
#[tokio::test(start_paused = true)]
async fn a_plain_adapter_without_definitions_is_not_waited_for() {
    let (fake, supervisor) = restarted().await;
    supervisor
        .add(AdapterId::new("own", "nodes"), || {
            Ok(Box::new(Own {
                permit: Arc::new(Semaphore::new(0)),
                says_so: true,
            }))
        })
        .unwrap();
    let running = run(&supervisor);
    let after = released(&fake).await;
    assert!(after < Duration::from_secs(1), "{after:?}");
    supervisor.shutdown();
    running.await.unwrap().unwrap();
}
