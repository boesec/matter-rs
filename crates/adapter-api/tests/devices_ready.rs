//! When the supervisor tells a commissioned node that its devices are there, on the fake
//! engine: the node answers no controller before, and with every configured device after.
//!
//! The clock is paused, so the time limits take no real time, and what is asserted about them
//! is exact.

#![cfg(all(feature = "std", feature = "role-bridge"))]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterId, BoxFuture, DEFAULT_DEVICES_TIMEOUT, DeviceDefinition,
    DeviceSettings, Error, PartDefinition, Supervisor, SupervisorOptions, TokioTimer,
};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Layout, Options, PartSpec,
};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, ClusterId, CommandId, EndpointId, FabricIndex, FabricInfo, MemoryStorage,
    NetworkConfig, NodeIdentity, ProductId, Secret, Status, Value, VendorId,
};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON: CommandId = CommandId::new(0x01);

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

fn definitions(names: &[&str]) -> Vec<DeviceDefinition> {
    names
        .iter()
        .map(|name| DeviceDefinition {
            key: key(name),
            name: (*name).into(),
            parts: vec![PartDefinition {
                kind: DeviceKind::OnOffLight,
                label: None,
                name: None,
            }],
            layout: Layout::Composed,
            settings: DeviceSettings::new(()),
        })
        .collect()
}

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

/// What a run of [`Scripted`] does.
#[derive(Clone)]
enum Run {
    /// Adds its configured devices, each once the semaphore has a permit for it, says so and
    /// serves them.
    Add(Arc<Semaphore>),
    /// Fails before it has added anything.
    Fail(Error),
    /// Adds the first device and hangs.
    Hang,
}

/// An adapter whose runs follow a script; the last entry is repeated.
struct Scripted(Run);

impl Adapter for Scripted {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let permits = match self.0 {
                Run::Add(permits) => permits,
                Run::Fail(error) => return Err(error),
                Run::Hang => Arc::new(Semaphore::new(1)),
            };
            for definition in ctx.devices().definitions().iter() {
                permits.acquire().await.expect("open").forget();
                let spec = DeviceSpec {
                    key: definition.key.clone(),
                    name: definition.name.clone(),
                    parts: vec![PartSpec::new(DeviceKind::OnOffLight)],
                    layout: definition.layout,
                };
                ctx.devices()
                    .add(spec, InitialValues::new().value(Attribute::OnOff, false))
                    .await?;
            }
            ctx.devices().all_added();
            ctx.shutdown().await;
            Ok(())
        })
    }
}

fn add(supervisor: &Supervisor, name: &str, devices: &[&str], script: &[Run]) {
    let script = Mutex::new(VecDeque::from(script.to_vec()));
    supervisor
        .add_with_devices(
            AdapterId::new("mock", name),
            definitions(devices),
            move || {
                let mut script = script.lock().unwrap();
                let run = if script.len() > 1 {
                    script.pop_front()
                } else {
                    script.front().cloned()
                };
                Ok(Box::new(Scripted(run.expect("a script"))))
            },
        )
        .unwrap();
}

fn free() -> Run {
    Run::Add(Arc::new(Semaphore::new(100)))
}

/// Waits until the node answers; the time that took, and how many endpoints it had then.
async fn released(fake: &FakeEngine) -> (Duration, usize) {
    let started = Instant::now();
    while fake.is_held_back() {
        assert!(started.elapsed() < Duration::from_secs(600), "never");
        sleep(Duration::from_millis(1)).await;
    }
    (started.elapsed(), fake.endpoints().len())
}

async fn end(supervisor: Supervisor, running: JoinHandle<Result<(), Error>>) {
    supervisor.shutdown();
    running.await.unwrap().unwrap();
}

async fn switch(fake: &FakeEngine) -> Status {
    fake.invoke(EndpointId::new(2), ON_OFF, ON, Value::Null)
        .await
        .expect("the node runs")
        .status
}

#[tokio::test(start_paused = true)]
async fn the_node_answers_once_every_adapter_is_through() {
    let (fake, supervisor) = restarted().await;
    let slow = Arc::new(Semaphore::new(1));
    add(&supervisor, "quick", &["a", "b"], &[free()]);
    add(
        &supervisor,
        "slow",
        &["c", "d"],
        &[Run::Add(Arc::clone(&slow))],
    );
    // An adapter without configured devices has nothing to wait for.
    add(&supervisor, "none", &[], &[Run::Hang]);
    let running = run(&supervisor);

    while fake.endpoints().len() < 3 {
        sleep(Duration::from_millis(1)).await;
    }
    sleep(Duration::from_secs(5)).await;
    assert!(fake.is_held_back(), "one device is still missing");
    assert_eq!(switch(&fake).await, Status::Busy);

    slow.add_permits(1);
    assert_eq!(released(&fake).await.1, 4);
    assert_eq!(switch(&fake).await, Status::Success);
    end(supervisor, running).await;
}

#[tokio::test(start_paused = true)]
async fn an_adapter_that_starts_again_is_waited_for() {
    let (fake, supervisor) = restarted().await;
    let failure = Run::Fail(Error::Connection("no bus".into()));
    add(
        &supervisor,
        "flaky",
        &["a", "b"],
        &[failure.clone(), failure, free()],
    );
    let running = run(&supervisor);
    let (after, endpoints) = released(&fake).await;
    assert_eq!(endpoints, 2, "the node answers without the devices");
    // One second before the second run, two more before the third.
    assert!(after >= Duration::from_secs(3), "{after:?}");
    assert!(after < Duration::from_secs(4), "{after:?}");
    end(supervisor, running).await;
}

#[tokio::test(start_paused = true)]
async fn an_adapter_that_is_given_up_holds_nothing_back() {
    let (fake, supervisor) = restarted().await;
    add(
        &supervisor,
        "broken",
        &["a"],
        &[Run::Fail(Error::Config("no such bus".into()))],
    );
    add(&supervisor, "sound", &["b"], &[free()]);
    supervisor
        .add_with_devices(
            AdapterId::new("mock", "unbuilt"),
            definitions(&["c"]),
            || Err(Error::Config("no such port".into())),
        )
        .unwrap();
    let running = run(&supervisor);
    let (after, endpoints) = released(&fake).await;
    assert_eq!(endpoints, 1);
    assert!(after < Duration::from_secs(1), "{after:?}");
    end(supervisor, running).await;
}

#[tokio::test(start_paused = true)]
async fn an_adapter_that_is_removed_holds_nothing_back() {
    let (fake, supervisor) = restarted().await;
    add(&supervisor, "hung", &["a", "b"], &[Run::Hang]);
    add(&supervisor, "sound", &["c"], &[free()]);
    let running = run(&supervisor);
    while fake.endpoints().len() < 2 {
        sleep(Duration::from_millis(1)).await;
    }
    assert!(fake.is_held_back());
    supervisor
        .stop_adapter(&AdapterId::new("mock", "hung"))
        .await
        .unwrap();
    let (after, endpoints) = released(&fake).await;
    assert_eq!(endpoints, 1);
    assert!(after < Duration::from_secs(1), "{after:?}");
    end(supervisor, running).await;
}

/// The lines logged by the tests of this file.
struct Capture;

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        LINES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{} {}", record.level(), record.args()));
    }

    fn flush(&self) {}
}

#[tokio::test(start_paused = true)]
async fn an_adapter_that_never_gets_through_delays_the_node_by_the_limit() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&Capture).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Warn);
    });
    let (fake, supervisor) = restarted().await;
    let names: Vec<String> = (0..14).map(|number| format!("lamp-{number:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    add(&supervisor, "stuck", &names, &[Run::Hang]);
    add(&supervisor, "working", &["porch"], &[free()]);
    let running = run(&supervisor);

    let (after, endpoints) = released(&fake).await;
    assert_eq!(endpoints, 2, "the devices there are");
    assert!(after >= DEFAULT_DEVICES_TIMEOUT, "{after:?}");
    assert!(
        after < DEFAULT_DEVICES_TIMEOUT + Duration::from_secs(1),
        "{after:?}"
    );
    assert_eq!(switch(&fake).await, Status::Success);

    let lines = LINES.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let about: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("not through with adding its devices"))
        .collect();
    assert_eq!(about.len(), 1, "{lines:#?}");
    for expected in [
        "WARN adapter mock/stuck (starting)",
        "after 30s",
        "13 of 14 missing: lamp-01, lamp-02",
        "lamp-10 and 3 more",
    ] {
        assert!(about[0].contains(expected), "{expected:?}: {}", about[0]);
    }
    end(supervisor, running).await;
}

/// A node nobody has commissioned is held back by nothing, whatever its adapters do.
#[tokio::test(start_paused = true)]
async fn a_fresh_node_answers_at_once() {
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    add(&supervisor, "hung", &["a", "b"], &[Run::Hang]);
    assert!(!fake.is_held_back());
    let running = run(&supervisor);
    while fake.endpoints().is_empty() {
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(switch(&fake).await, Status::Success);
    end(supervisor, running).await;
}
