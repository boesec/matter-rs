//! The supervisor against the fake engine, driven through the mock adapter.
//!
//! Every test runs on a paused tokio clock: backoff delays and stop timeouts take no real time,
//! and a condition that never comes true fails at its timeout instead of hanging the suite.

#![cfg(feature = "testing")]

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use matter_rs_adapter_api::testing::{CommissioningRequest, MockControl, RecordingCommissioning};
use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterFactory, AdapterId, BoxFuture, CommissioningHost, DeviceChange,
    DeviceDefinition, DeviceSettings, DeviceUpdate, Error, Health, NodeIdentity as MatterIdentity,
    NodeState, PartDefinition, Supervisor, SupervisorOptions, TokioTimer, WindowDuration,
};
use matter_rs_bridge::{
    Attribute, Bridge, BridgeEvent, DEFAULT_RESPONSE_TIMEOUT, DeviceCommand, DeviceHandle,
    DeviceKey, DeviceKind, DeviceOptions, DeviceSpec, InitialValues, Options, PartSpec,
};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, AttributeId, Capabilities, ClusterDescription, ClusterId, CommandId, EndpointId,
    FabricIndex, FabricInfo, MemoryStorage, NetworkConfig, NodeIdentity, ProductId, REDACTED,
    Secret, Status, StopReason, Value, VendorId, bridged_device,
};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const ON_OFF: ClusterId = ClusterId::new(0x0006);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);
const LEVEL_CONTROL: ClusterId = ClusterId::new(0x0008);
const MOVE_TO_LEVEL: CommandId = CommandId::new(0x00);
const CURRENT_LEVEL: AttributeId = AttributeId::new(0x0000);
const VENDOR: ClusterId = ClusterId::new(0xFFF1_FC01);
const VENDOR_ATTRIBUTE: AttributeId = AttributeId::new(0);
const VENDOR_COMMAND: CommandId = CommandId::new(1);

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
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

fn id(instance: &str) -> AdapterId {
    AdapterId::new("mock", instance)
}

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

fn ep(number: u16) -> EndpointId {
    EndpointId::new(number)
}

fn light(name: &str) -> (DeviceSpec, InitialValues) {
    (
        DeviceSpec::single(key(name), name, DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    )
}

fn dimmable_light(name: &str) -> (DeviceSpec, InitialValues) {
    (
        DeviceSpec::single(key(name), name, DeviceKind::DimmableLight),
        // On, so that a level command is not ignored (`ExecuteIfOff` is off by default).
        InitialValues::new()
            .value(Attribute::OnOff, true)
            .value(Attribute::CurrentLevel, Value::U8(10)),
    )
}

/// An on/off light with a vendor cluster, whose commands and writes reach the adapter raw.
fn light_with_vendor_cluster(name: &str) -> (DeviceSpec, InitialValues) {
    let part = PartSpec::new(DeviceKind::OnOffLight).with_extra_cluster(ClusterDescription {
        id: VENDOR,
        revision: 1,
        feature_map: 0,
        attributes: vec![VENDOR_ATTRIBUTE],
        accepted_commands: vec![VENDOR_COMMAND],
        generated_commands: vec![],
        events: vec![],
        manage_writes: vec![],
    });
    (
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key(name),
            name: name.into(),
            parts: vec![part],
        },
        InitialValues::new()
            .value(Attribute::OnOff, false)
            .value(Attribute::Raw(VENDOR, VENDOR_ATTRIBUTE), Value::U8(0)),
    )
}

async fn start_bridge(fake: &FakeEngine) -> Bridge {
    Bridge::start_with(
        Box::new(fake.clone()),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        std::sync::Arc::new(MemoryStorage::new()),
        Options {
            timer: Some(std::sync::Arc::new(TokioTimer)),
            ..Options::default()
        },
    )
    .await
    .expect("the bridge starts")
}

struct Harness {
    fake: FakeEngine,
    supervisor: Supervisor,
    task: JoinHandle<Result<(), Error>>,
}

impl Harness {
    async fn start(options: SupervisorOptions, adapters: &[(&str, &MockControl)]) -> Self {
        let fake = FakeEngine::new();
        let supervisor = Supervisor::new(start_bridge(&fake).await, options);
        for (instance, control) in adapters {
            supervisor.add(id(instance), control.factory()).unwrap();
        }
        let task = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.run().await }
        });
        Self {
            fake,
            supervisor,
            task,
        }
    }

    async fn shutdown(self) -> Result<(), Error> {
        self.supervisor.shutdown();
        self.task.await.expect("the supervisor task does not panic")
    }

    fn health(&self, index: usize) -> Health {
        self.supervisor.health()[index].1.clone()
    }

    /// Waits until the health of adapter `index` satisfies `condition`.
    async fn wait_health(&self, index: usize, condition: impl Fn(&Health) -> bool) -> Health {
        wait_until(|| {
            let health = self.health(index);
            condition(&health).then_some(health)
        })
        .await
    }

    async fn invoke(&self, endpoint: u16, cluster: ClusterId, command: CommandId) -> Status {
        self.invoke_with(endpoint, cluster, command, Value::Null)
            .await
    }

    async fn invoke_with(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
    ) -> Status {
        self.fake
            .invoke(ep(endpoint), cluster, command, payload)
            .await
            .expect("the node runs")
            .status
    }

    fn read(&self, endpoint: u16, cluster: ClusterId, attribute: AttributeId) -> Option<Value> {
        self.fake.read(ep(endpoint), cluster, attribute)
    }
}

/// Polls `probe` until it yields a value; fails after a minute of virtual time.
async fn wait_until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    timeout(Duration::from_secs(60), async {
        loop {
            if let Some(value) = probe() {
                return value;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the condition comes true")
}

/// Waits for a device handle to report unreachable.
async fn wait_unreachable(device: &DeviceHandle) {
    wait_until(|| (!device.is_reachable()).then_some(())).await;
}

async fn add_light(control: &MockControl, name: &str) -> DeviceHandle {
    let (spec, initial) = light(name);
    control
        .add_device(spec, initial)
        .await
        .expect("the device is added")
}

#[tokio::test(start_paused = true)]
async fn mock_adapter_drives_a_bridged_light() {
    let mock = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("lights", &mock)]).await;
    mock.wait_until_running().await;

    // The adapter adds a dimmable light: endpoint 2 behind the aggregator.
    let (spec, initial) = dimmable_light("lamp");
    let lamp = mock.add_device(spec, initial).await.expect("added");
    assert_eq!(lamp.endpoints().unwrap()[0].endpoint, ep(2));
    assert_eq!(
        harness.read(2, LEVEL_CONTROL, CURRENT_LEVEL),
        Some(Value::U8(10))
    );

    // The adapter reports a value through its own task.
    mock.set(&key("lamp"), 0, Attribute::CurrentLevel, Value::U8(100))
        .await
        .expect("the value is set");
    assert_eq!(
        harness.read(2, LEVEL_CONTROL, CURRENT_LEVEL),
        Some(Value::U8(100))
    );

    // A Matter client moves the level: the bridge answers, the adapter is told.
    let payload = Value::Struct(vec![
        (0, Value::U8(200)),
        (1, Value::U16(10)),
        (2, Value::U8(0)),
        (3, Value::U8(0)),
    ]);
    let status = harness
        .invoke_with(2, LEVEL_CONTROL, MOVE_TO_LEVEL, payload)
        .await;
    assert_eq!(status, Status::Success);
    let command = mock.next_command().await.expect("a command arrives");
    assert_eq!(command.key, key("lamp"));
    assert_eq!(command.part, Some(0));
    assert_eq!(
        command.command,
        DeviceCommand::SetLevel {
            level: 200,
            transition: Some(Duration::from_secs(1)),
            on_off: None,
        }
    );

    // The adapter answers by driving the device and confirming the level it reached.
    mock.set(&key("lamp"), 0, Attribute::CurrentLevel, Value::U8(200))
        .await
        .expect("the value is set");
    assert_eq!(lamp.value(0, Attribute::CurrentLevel), Some(Value::U8(200)));

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn commands_are_routed_by_ownership() {
    let a = MockControl::new();
    let b = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("a", &a), ("b", &b)]).await;
    a.wait_until_running().await;
    b.wait_until_running().await;
    add_light(&a, "lamp-a").await;
    add_light(&b, "lamp-b").await;
    assert_eq!(a.context().unwrap().devices().keys(), vec![key("lamp-a")]);
    assert_eq!(b.context().unwrap().devices().keys(), vec![key("lamp-b")]);

    assert_eq!(harness.invoke(2, ON_OFF, ON).await, Status::Success);
    assert_eq!(harness.invoke(3, ON_OFF, ON).await, Status::Success);
    assert_eq!(harness.invoke(3, ON_OFF, OFF).await, Status::Success);

    let command = a.next_command().await.unwrap();
    assert_eq!(command.key, key("lamp-a"));
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
    let command = b.next_command().await.unwrap();
    assert_eq!(command.key, key("lamp-b"));
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
    let command = b.next_command().await.unwrap();
    assert_eq!(command.key, key("lamp-b"));
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: false });

    // Nothing of B's reached A.
    assert!(
        timeout(Duration::from_secs(1), a.next_command())
            .await
            .is_err()
    );

    // A cannot touch B's device.
    let (spec, initial) = light("lamp-b");
    let error = a.add_device(spec, initial).await.unwrap_err();
    assert!(matches!(error, Error::ForeignDevice { owner, .. } if owner == id("b")));

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn panicking_adapter_is_isolated_and_restarted() {
    let healthy = MockControl::new();
    let panicking = MockControl::new();
    let harness = Harness::start(
        SupervisorOptions::default(),
        &[("healthy", &healthy), ("panicking", &panicking)],
    )
    .await;
    healthy.wait_until_running().await;
    panicking.wait_until_running().await;
    let good = add_light(&healthy, "good").await;
    let bad = add_light(&panicking, "bad").await;

    // The panic takes only its own adapter down.
    panicking.panic("boom");
    panicking.wait_for_ended(1).await;
    let health = harness
        .wait_health(1, |h| matches!(h, Health::Restarting { .. }))
        .await;
    assert_eq!(
        health,
        Health::Restarting {
            attempt: 1,
            next_in: Duration::from_secs(1),
        }
    );
    wait_unreachable(&bad).await;
    assert!(good.is_reachable());

    // The healthy adapter keeps serving values and commands, promptly.
    let served = timeout(Duration::from_secs(1), async {
        healthy
            .set(&key("good"), 0, Attribute::OnOff, true)
            .await
            .expect("value set");
        assert_eq!(harness.invoke(2, ON_OFF, OFF).await, Status::Success);
        healthy.next_command().await.unwrap()
    })
    .await
    .expect("the healthy adapter answers within a second");
    assert_eq!(served.command, DeviceCommand::SetOnOff { on: false });

    // The panicking adapter is rebuilt and started again after the backoff; it re-adds its
    // device, which becomes reachable again with the same endpoint.
    panicking.wait_for_runs(2).await;
    assert_eq!(harness.health(1), Health::Starting);
    let bad_again = add_light(&panicking, "bad").await;
    assert_eq!(bad_again.endpoints().unwrap(), bad.endpoints().unwrap());
    assert!(bad_again.is_reachable());

    // The second failure doubles the delay.
    panicking.panic("boom again");
    let health = harness
        .wait_health(1, |h| matches!(h, Health::Restarting { .. }))
        .await;
    assert_eq!(
        health,
        Health::Restarting {
            attempt: 2,
            next_in: Duration::from_secs(2),
        }
    );
    panicking.wait_for_runs(3).await;

    // A long healthy run resets the backoff.
    sleep(Duration::from_secs(11 * 60)).await;
    panicking.fail(Error::Connection("lost".into()));
    let health = harness
        .wait_health(1, |h| matches!(h, Health::Restarting { .. }))
        .await;
    assert_eq!(
        health,
        Health::Restarting {
            attempt: 1,
            next_in: Duration::from_secs(1),
        }
    );

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn hanging_adapter_does_not_block_others() {
    let healthy = MockControl::new();
    let hanging = MockControl::new();
    let harness = Harness::start(
        SupervisorOptions::default(),
        &[("healthy", &healthy), ("hanging", &hanging)],
    )
    .await;
    healthy.wait_until_running().await;
    hanging.wait_until_running().await;
    add_light(&healthy, "good").await;
    let stuck = add_light(&hanging, "stuck").await;
    hanging.hang();

    // Values and commands of the healthy adapter flow as before.
    for round in 0..3_u8 {
        timeout(Duration::from_secs(1), async {
            healthy
                .set(&key("good"), 0, Attribute::OnOff, round % 2 == 0)
                .await
                .expect("value set");
            assert_eq!(harness.invoke(2, ON_OFF, ON).await, Status::Success);
            let command = healthy.next_command().await.unwrap();
            assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
        })
        .await
        .expect("the healthy adapter answers within a second");
    }

    // A command for the hanging adapter's device is queued, not lost; the bridge still answers
    // the client and the device stays reachable (a hang is not a failure).
    assert_eq!(harness.invoke(3, ON_OFF, ON).await, Status::Success);
    assert!(stuck.is_reachable());

    harness.shutdown().await.expect("orderly shutdown");
    assert_eq!(hanging.status().shutdowns, 0);
    assert_eq!(hanging.status().ended, 1);
}

#[tokio::test(start_paused = true)]
async fn hanging_adapter_is_aborted_at_shutdown() {
    let hanging = MockControl::new();
    let options = SupervisorOptions {
        stop_timeout: Duration::from_secs(10),
        ..SupervisorOptions::default()
    };
    let harness = Harness::start(options, &[("hanging", &hanging)]).await;
    hanging.wait_until_running().await;
    add_light(&hanging, "stuck").await;
    hanging.hang();
    // Give the adapter time to reach the hang before the shutdown is signalled.
    sleep(Duration::from_millis(10)).await;

    let before = Instant::now();
    harness.shutdown().await.expect("orderly shutdown");
    let elapsed = before.elapsed();
    assert!(
        elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(12),
        "the stop timeout bounds the shutdown: {elapsed:?}"
    );
    assert_eq!(hanging.status().ended, 1, "the hanging run was aborted");
    assert_eq!(hanging.status().shutdowns, 0, "it never saw the signal");
}

#[tokio::test(start_paused = true)]
async fn failed_adapter_devices_become_unreachable() {
    let failing = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("failing", &failing)]).await;
    failing.wait_until_running().await;
    let first = add_light(&failing, "first").await;
    let second = add_light(&failing, "second").await;
    assert!(first.is_reachable() && second.is_reachable());

    failing.fail(Error::Connection("broker gone".into()));
    wait_unreachable(&first).await;
    wait_unreachable(&second).await;
    assert_eq!(
        harness.read(2, bridged_device::CLUSTER, bridged_device::REACHABLE),
        Some(Value::Bool(false))
    );
    assert_eq!(
        harness.read(3, bridged_device::CLUSTER, bridged_device::REACHABLE),
        Some(Value::Bool(false))
    );
    let changed: Vec<EndpointId> = harness
        .fake
        .event_log()
        .into_iter()
        .filter(|e| e.event == bridged_device::REACHABLE_CHANGED)
        .map(|e| e.endpoint)
        .collect();
    assert_eq!(changed, vec![ep(2), ep(3)]);
    assert!(matches!(harness.health(0), Health::Restarting { .. }));

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn command_for_down_adapter_fails_cleanly() {
    let failing = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("failing", &failing)]).await;
    failing.wait_until_running().await;
    let (spec, initial) = light_with_vendor_cluster("lamp");
    let lamp = failing.add_device(spec, initial).await.expect("added");

    // While the adapter runs, a raw command reaches it and it answers.
    let pending = tokio::spawn({
        let fake = harness.fake.clone();
        async move {
            fake.invoke(ep(2), VENDOR, VENDOR_COMMAND, Value::Null)
                .await
        }
    });
    let command = failing.next_command().await.unwrap();
    let DeviceCommand::Raw { response, .. } = command.command else {
        panic!("a raw command was expected");
    };
    response.succeed().await.unwrap();
    assert_eq!(pending.await.unwrap().unwrap().status, Status::Success);

    // The adapter fails: a raw command and a raw write for its device are answered `Failure` by
    // the supervisor, a typed command is answered by the bridge as before and dropped.
    failing.fail(Error::Connection("gone".into()));
    wait_unreachable(&lamp).await;
    assert_eq!(
        harness.invoke(2, VENDOR, VENDOR_COMMAND).await,
        Status::Failure
    );
    let write = harness
        .fake
        .write(ep(2), VENDOR, VENDOR_ATTRIBUTE, Value::U8(7))
        .await
        .unwrap();
    assert_eq!(write.status, Status::Failure);
    assert_eq!(
        harness.read(2, VENDOR, VENDOR_ATTRIBUTE),
        Some(Value::U8(0))
    );
    assert_eq!(harness.invoke(2, ON_OFF, ON).await, Status::Success);
    assert!(matches!(harness.health(0), Health::Restarting { .. }));

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn commands_beyond_capacity_are_answered_busy() {
    let hanging = MockControl::new();
    let options = SupervisorOptions {
        command_capacity: 1,
        ..SupervisorOptions::default()
    };
    let harness = Harness::start(options, &[("hanging", &hanging)]).await;
    hanging.wait_until_running().await;
    let (spec, initial) = light_with_vendor_cluster("lamp");
    hanging.add_device(spec, initial).await.expect("added");
    hanging.hang();
    sleep(Duration::from_millis(10)).await;

    // The first raw command fills the queue and waits for the bridge's response timeout; the
    // second is refused at once.
    let first = tokio::spawn({
        let fake = harness.fake.clone();
        async move {
            fake.invoke(ep(2), VENDOR, VENDOR_COMMAND, Value::Null)
                .await
        }
    });
    sleep(Duration::from_millis(10)).await;
    assert_eq!(
        harness.invoke(2, VENDOR, VENDOR_COMMAND).await,
        Status::Busy
    );
    assert_eq!(first.await.unwrap().unwrap().status, Status::Failure);

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn health_follows_adapter_state() {
    let mock = MockControl::new();
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor.add(id("mock"), mock.factory()).unwrap();
    supervisor
        .add(id("broken"), || Err(Error::Config("no topic".into())))
        .unwrap();
    supervisor
        .add(id("flaky"), || Err(Error::Connection("not yet".into())))
        .unwrap();
    assert_eq!(
        supervisor.add(id("mock"), mock.factory()).unwrap_err(),
        Error::Config("adapter mock/mock is configured twice".into())
    );
    assert_eq!(supervisor.health()[0], (id("mock"), Health::Starting));

    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    mock.wait_until_running().await;
    assert_eq!(
        supervisor.add(id("late"), mock.factory()).unwrap_err(),
        Error::Internal("adapters are added before the supervisor runs".into())
    );
    assert_eq!(
        supervisor.run().await.unwrap_err(),
        Error::Internal("the supervisor runs already".into())
    );

    // As reported by the adapter.
    assert_eq!(supervisor.health()[0].1, Health::Starting);
    mock.report(Health::Healthy);
    wait_until(|| (supervisor.health()[0].1 == Health::Healthy).then_some(())).await;
    mock.report(Health::Degraded("reconnecting".into()));
    wait_until(|| {
        (supervisor.health()[0].1 == Health::Degraded("reconnecting".into())).then_some(())
    })
    .await;

    // As observed by the supervisor: a factory that cannot build from its configuration is
    // failed for good, one that fails otherwise is retried with backoff.
    wait_until(|| (supervisor.health()[1].1 == Health::Failed("no topic".into())).then_some(()))
        .await;
    wait_until(|| matches!(supervisor.health()[2].1, Health::Restarting { .. }).then_some(()))
        .await;

    // A failure of the running adapter shows the restart, a configuration error ends it.
    mock.fail(Error::Connection("lost".into()));
    wait_until(|| matches!(supervisor.health()[0].1, Health::Restarting { .. }).then_some(()))
        .await;
    mock.wait_for_runs(2).await;
    assert_eq!(supervisor.health()[0].1, Health::Starting);
    mock.fail(Error::Config("bad mapping".into()));
    wait_until(|| (supervisor.health()[0].1 == Health::Failed("bad mapping".into())).then_some(()))
        .await;
    sleep(Duration::from_secs(10)).await;
    assert_eq!(
        mock.status().runs,
        2,
        "a configuration error is not retried"
    );

    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
    let health = supervisor.health();
    assert_eq!(health[0].1, Health::Failed("bad mapping".into()));
    assert_eq!(health[1].1, Health::Failed("no topic".into()));
    assert_eq!(health[2].1, Health::Stopped);
}

#[tokio::test(start_paused = true)]
async fn statistics_count_what_the_service_has() {
    let fake = FakeEngine::with_capabilities(Capabilities {
        max_endpoints: Some(30),
        ..Capabilities::unbounded()
    });
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    let (good, bad, own) = (MockControl::new(), MockControl::new(), MockControl::new());
    supervisor.add(id("good"), good.factory()).unwrap();
    supervisor.add(id("bad"), bad.factory()).unwrap();
    supervisor.add_built_in(id("own"), own.factory()).unwrap();
    // Before the run nothing is known about the node, and nothing is healthy yet.
    let before = supervisor.statistics();
    assert_eq!(before.fabrics, None);
    assert_eq!(before.endpoints, 0);
    assert_eq!(before.max_endpoints, Some(30));
    assert_eq!(before.nodes, None);
    assert_eq!((before.adapters.total, before.adapters.healthy), (2, 0));

    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    for mock in [&good, &bad, &own] {
        mock.wait_until_running().await;
    }
    let context = good.context().unwrap();
    let statistics = || context.statistics().expect("the supervisor lives");
    assert_eq!(statistics().fabrics, Some(0));

    // A light takes one endpoint, a composed device one per part and one for its parent;
    // the devices of a built-in part count like any other, the part itself does not.
    add_light(&good, "lamp").await;
    let strip = DeviceSpec {
        key: key("strip"),
        name: "strip".into(),
        parts: vec![PartSpec::new(DeviceKind::OnOffPlugInUnit); 2],
        layout: matter_rs_bridge::Layout::Composed,
    };
    let off =
        InitialValues::new()
            .with(0, Attribute::OnOff, false)
            .with(1, Attribute::OnOff, false);
    own.add_device(strip, off).await.expect("added");
    assert_eq!(statistics().endpoints, 4);
    good.remove_device(&key("lamp")).await.expect("removed");
    assert_eq!(statistics().endpoints, 3);

    good.report(Health::Healthy);
    bad.report(Health::Degraded("broker unreachable".into()));
    own.report(Health::Healthy);
    wait_until(|| (statistics().adapters.healthy == 1).then_some(())).await;
    bad.report(Health::Healthy);
    wait_until(|| (statistics().adapters.healthy == 2).then_some(())).await;
    assert_eq!(statistics().adapters.total, 2);

    fake.add_fabric(FabricInfo {
        index: FabricIndex::new(1),
        fabric_id: 7,
        node_id: 42,
        vendor_id: VendorId::new(0xFFF1),
        label: "Home".into(),
    })
    .unwrap();
    wait_until(|| (statistics().fabrics == Some(1)).then_some(())).await;
    assert!(statistics().uptime >= before.uptime);

    // A context an adapter keeps does not keep the supervisor alive.
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
    drop(supervisor);
    assert_eq!(context.statistics(), None);
}

#[tokio::test(start_paused = true)]
async fn adapter_that_stops_on_its_own_is_not_restarted() {
    let mock = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("mock", &mock)]).await;
    mock.wait_until_running().await;
    let lamp = add_light(&mock, "lamp").await;
    mock.stop();
    harness.wait_health(0, |h| *h == Health::Stopped).await;
    wait_unreachable(&lamp).await;
    sleep(Duration::from_secs(10)).await;
    assert_eq!(mock.status().runs, 1);
    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn shutdown_is_orderly() {
    let a = MockControl::new();
    let b = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("a", &a), ("b", &b)]).await;
    a.wait_until_running().await;
    b.wait_until_running().await;
    add_light(&a, "lamp-a").await;
    add_light(&b, "lamp-b").await;
    let events = harness.supervisor.events();

    let before = Instant::now();
    harness.shutdown().await.expect("orderly shutdown");
    assert!(before.elapsed() < Duration::from_secs(10));

    // Both adapters saw the signal and returned, then the bridge stopped.
    assert_eq!(a.status().shutdowns, 1);
    assert_eq!(b.status().shutdowns, 1);
    assert!(!a.status().is_running() && !b.status().is_running());
    assert!(matches!(
        events.next().await,
        Some(BridgeEvent::Stopped(StopReason::Requested))
    ));
}

#[tokio::test(start_paused = true)]
async fn node_events_are_exposed_and_the_bridge_stop_ends_the_run() {
    let mock = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("mock", &mock)]).await;
    mock.wait_until_running().await;
    let events = harness.supervisor.events();

    harness
        .fake
        .add_fabric(FabricInfo {
            index: FabricIndex::new(1),
            fabric_id: 7,
            node_id: 42,
            vendor_id: VendorId::new(0xFFF1),
            label: "Home".into(),
        })
        .unwrap();
    assert!(matches!(
        events.next().await,
        Some(BridgeEvent::FabricAdded(fabric)) if fabric.fabric_id == 7
    ));
    assert!(matches!(
        events.next().await,
        Some(BridgeEvent::CommissioningChanged(state)) if state.commissioned
    ));

    // The bridge stops on its own: the supervisor stops its adapters and returns.
    harness.supervisor.bridge().stop().await.unwrap();
    harness.task.await.unwrap().expect("the run ends");
    assert!(matches!(
        events.next().await,
        Some(BridgeEvent::Stopped(StopReason::Requested))
    ));
    assert_eq!(mock.status().shutdowns, 1);
    assert_eq!(harness.supervisor.health()[0].1, Health::Stopped);
}

/// The factory of a test adapter kind with a serde and schemars configuration.
struct EchoFactory;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct EchoConfig {
    /// The name of the one light the adapter adds.
    light: String,
    /// Whether the light starts on.
    #[serde(default)]
    on: bool,
}

struct Echo {
    config: EchoConfig,
}

impl Adapter for Echo {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let spec = DeviceSpec::single(
                DeviceKey::new(self.config.light.as_str())?,
                self.config.light.as_str(),
                DeviceKind::OnOffLight,
            );
            ctx.devices()
                .add(
                    spec,
                    InitialValues::new().value(Attribute::OnOff, self.config.on),
                )
                .await?;
            ctx.set_health(Health::Healthy);
            ctx.shutdown().await;
            Ok(())
        })
    }
}

impl AdapterFactory for EchoFactory {
    const KIND: &'static str = "echo";
    type Config = EchoConfig;

    fn build(_id: AdapterId, config: Self::Config) -> Result<Box<dyn Adapter>, Error> {
        if config.light.is_empty() {
            return Err(Error::Config("light is empty".into()));
        }
        Ok(Box::new(Echo { config }))
    }
}

#[tokio::test(start_paused = true)]
async fn factory_builds_from_config() {
    let config: EchoConfig = serde_json::from_str(r#"{"light": "porch", "on": true}"#).unwrap();
    let schema = serde_json::to_value(schemars::schema_for!(EchoConfig)).unwrap();
    assert!(schema["properties"]["light"].is_object());
    assert_eq!(
        EchoFactory::build(
            AdapterId::new(EchoFactory::KIND, "x"),
            EchoConfig {
                light: String::new(),
                on: false,
            }
        )
        .err(),
        Some(Error::Config("light is empty".into()))
    );

    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    let id = AdapterId::new(EchoFactory::KIND, "porch");
    supervisor
        .add(id.clone(), move || {
            EchoFactory::build(id.clone(), config.clone())
        })
        .unwrap();
    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    wait_until(|| (supervisor.health()[0].1 == Health::Healthy).then_some(())).await;
    assert_eq!(
        fake.read(ep(2), ON_OFF, AttributeId::new(0)),
        Some(Value::Bool(true))
    );
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

struct CaptureLogger;

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

impl log::Log for CaptureLogger {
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

fn captured_lines() -> Vec<String> {
    LINES.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

#[tokio::test(start_paused = true)]
async fn failure_logs_redact() {
    INSTALL.call_once(|| {
        log::set_logger(&CaptureLogger).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Trace);
    });
    let leaky = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("leaky", &leaky)]).await;
    leaky.wait_until_running().await;
    let password = Secret::new("hunter2");
    leaky.fail(Error::Connection(format!(
        "broker refused password {password}"
    )));
    harness
        .wait_health(0, |h| matches!(h, Health::Restarting { .. }))
        .await;
    leaky.wait_for_runs(2).await;
    leaky.panic(format!("token {password} rejected"));
    leaky.wait_for_runs(3).await;

    let lines = captured_lines();
    let about_leaky: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("mock/leaky failed"))
        .collect();
    assert_eq!(about_leaky.len(), 2, "{lines:#?}");
    assert!(about_leaky.iter().all(|line| line.contains(REDACTED)));
    assert!(about_leaky[0].contains("connection failed"));
    assert!(about_leaky[1].contains("panicked"));
    assert!(
        lines.iter().all(|line| !line.contains("hunter2")),
        "{lines:#?}"
    );

    harness.shutdown().await.expect("orderly shutdown");
}

/// The adapter-specific part of a test device definition: what a real adapter keeps in its own
/// settings type (for MQTT, the topic mapping).
#[derive(Debug, Clone, PartialEq, Eq)]
struct LampSettings {
    topic: String,
}

fn definition(name: &str, settings: DeviceSettings) -> DeviceDefinition {
    DeviceDefinition {
        layout: matter_rs_bridge::Layout::Composed,
        key: key(name),
        name: name.to_uppercase(),
        parts: vec![PartDefinition {
            kind: DeviceKind::OnOffLight,
            label: None,
            name: None,
        }],
        settings,
    }
}

fn lamp_definitions() -> Vec<DeviceDefinition> {
    vec![
        definition(
            "lamp",
            DeviceSettings::new(LampSettings {
                topic: "hue/lamp".into(),
            }),
        ),
        definition(
            "porch",
            DeviceSettings::new(LampSettings {
                topic: "hue/porch".into(),
            }),
        ),
    ]
}

/// Starts a supervisor with one mock adapter that was added with `definitions`.
async fn start_with_definitions(mock: &MockControl, definitions: Vec<DeviceDefinition>) -> Harness {
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor
        .add_with_devices(id("lights"), definitions, mock.factory())
        .unwrap();
    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    Harness {
        fake,
        supervisor,
        task,
    }
}

#[tokio::test(start_paused = true)]
async fn node_state_reaches_adapter() {
    let mock = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("mock", &mock)]).await;
    harness.supervisor.set_node_identity(MatterIdentity {
        vendor_id: 0xFFF1,
        product_id: 0x8001,
    });
    mock.wait_until_running().await;

    // The supervisor reads the state before the adapters start: a fresh node is not
    // commissioned and has its basic window open.
    let ctx = mock.context().expect("the adapter runs");
    assert_eq!(
        ctx.node().state().current(),
        Some(NodeState {
            commissioned: false,
            window_open: true,
            fabric_count: 0,
        })
    );
    assert_eq!(
        ctx.node().identity(),
        Some(MatterIdentity {
            vendor_id: 0xFFF1,
            product_id: 0x8001,
        })
    );

    // A commissioner joins: the adapter's own watch sees the state the supervisor feeds.
    harness
        .fake
        .add_fabric(FabricInfo {
            index: FabricIndex::new(1),
            fabric_id: 7,
            node_id: 42,
            vendor_id: VendorId::new(0xFFF1),
            label: "Home".into(),
        })
        .unwrap();
    let seen = timeout(
        Duration::from_secs(60),
        mock.wait_node_state(|state| state.is_some_and(|state| state.commissioned)),
    )
    .await
    .expect("the change reaches the adapter");
    assert_eq!(
        seen,
        Some(NodeState {
            commissioned: true,
            window_open: false,
            fabric_count: 1,
        })
    );
    assert_eq!(harness.supervisor.node().state().current(), seen);

    // The host still sees the events.
    let events = harness.supervisor.events();
    assert!(matches!(
        events.next().await,
        Some(BridgeEvent::FabricAdded(_))
    ));

    harness.shutdown().await.expect("orderly shutdown");
}

/// The control of the commissioning window reaches the host the supervisor was given, with
/// the adapter's id, also for an adapter that ran before the host was set; without a host a
/// request is refused.
#[tokio::test(start_paused = true)]
async fn commissioning_requests_reach_the_host() {
    let mock = MockControl::new();
    let harness = Harness::start(SupervisorOptions::default(), &[("mock", &mock)]).await;
    mock.wait_until_running().await;
    let control = mock.context().expect("the adapter runs").commissioning();
    assert!(!control.is_available());
    assert_eq!(
        control.open(WindowDuration::DEFAULT).await,
        Err(Error::NoCommissioningControl)
    );
    assert_eq!(control.close().await, Err(Error::NoCommissioningControl));

    let host = RecordingCommissioning::new();
    harness
        .supervisor
        .set_commissioning_host(std::sync::Arc::new(host.clone()));
    assert!(control.is_available());
    let five_minutes = WindowDuration::from_seconds(300).unwrap();
    control.open(five_minutes).await.expect("the host opens");
    control.close().await.expect("the host closes");
    assert_eq!(
        host.wait_for(2).await,
        [
            CommissioningRequest::Open {
                requester: id("mock"),
                duration: five_minutes,
            },
            CommissioningRequest::Close {
                requester: id("mock"),
            },
        ]
    );

    // The host's refusal is the adapter's error.
    host.refuse(true);
    assert!(matches!(
        control.open(WindowDuration::DEFAULT).await,
        Err(Error::Internal(_))
    ));
    assert_eq!(host.requests().len(), 3);

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn definitions_reach_adapter_with_settings() {
    let mock = MockControl::new();
    mock.require_settings::<LampSettings>();
    let harness = start_with_definitions(&mock, lamp_definitions()).await;
    mock.wait_until_running().await;
    mock.report(Health::Healthy);
    harness.wait_health(0, |h| *h == Health::Healthy).await;

    let definitions = mock.context().unwrap().devices().definitions();
    let keys: Vec<&str> = definitions.iter().map(|d| d.key.as_str()).collect();
    assert_eq!(keys, ["lamp", "porch"]);
    assert_eq!(definitions[0].name, "LAMP");
    assert_eq!(definitions[0].parts[0].kind, DeviceKind::OnOffLight);
    assert_eq!(
        definitions[1].settings.get::<LampSettings>(),
        Some(&LampSettings {
            topic: "hue/porch".into()
        })
    );
    // A definition is only a definition: nothing is added until the adapter adds it.
    assert!(harness.supervisor.bridge().device(&key("lamp")).is_none());

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn definitions_survive_restart() {
    let mock = MockControl::new();
    mock.require_settings::<LampSettings>();
    let harness = start_with_definitions(&mock, lamp_definitions()).await;
    mock.wait_until_running().await;
    let first = mock.context().unwrap().devices().definitions();

    mock.fail(Error::Connection("lost".into()));
    mock.wait_for_ended(1).await;
    mock.wait_for_runs(2).await;
    let second = mock.context().unwrap().devices().definitions();
    // The restarted instance gets the very same list.
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert_eq!(second.len(), 2);
    assert_eq!(
        second[0].settings.get::<LampSettings>().unwrap().topic,
        "hue/lamp"
    );

    harness.shutdown().await.expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn wrong_settings_type_is_a_start_error() {
    let mock = MockControl::new();
    mock.require_settings::<LampSettings>();
    let definitions = vec![
        definition(
            "lamp",
            DeviceSettings::new(LampSettings {
                topic: "hue/lamp".into(),
            }),
        ),
        definition("porch", DeviceSettings::new(String::from("hue/porch"))),
    ];
    let harness = start_with_definitions(&mock, definitions).await;

    // The run ends with a configuration error, which is final: no restart, no panic.
    let health = harness
        .wait_health(0, |h| matches!(h, Health::Failed(_)))
        .await;
    let Health::Failed(reason) = health else {
        unreachable!()
    };
    assert!(reason.contains("`porch`"), "{reason}");
    assert!(reason.contains("LampSettings"), "{reason}");
    sleep(Duration::from_secs(600)).await;
    assert_eq!(mock.status().runs, 1);
    assert_eq!(mock.status().ended, 1);

    // Missing settings are refused the same way.
    let missing = MockControl::new();
    missing.require_settings::<LampSettings>();
    let other =
        start_with_definitions(&missing, vec![definition("lamp", DeviceSettings::none())]).await;
    let health = other
        .wait_health(0, |h| matches!(h, Health::Failed(_)))
        .await;
    assert!(health.to_string().contains("no settings"), "{health}");

    harness.shutdown().await.expect("orderly shutdown");
    other.shutdown().await.expect("orderly shutdown");
}

/// What the engine holds for one endpoint: its description, and every attribute change and
/// event it has seen for it. Two equal snapshots mean that nothing touched the endpoint in
/// between: it was not removed or added again, no value was reported, no event emitted.
fn endpoint_trace(fake: &FakeEngine, endpoint: EndpointId) -> String {
    let description: Vec<_> = fake
        .endpoints()
        .into_iter()
        .filter(|description| description.id == endpoint)
        .collect();
    let attributes: Vec<_> = fake
        .attribute_log()
        .into_iter()
        .filter(|change| change.endpoint == endpoint)
        .collect();
    let events: Vec<_> = fake
        .event_log()
        .into_iter()
        .filter(|event| event.endpoint == endpoint)
        .collect();
    format!("{description:?}\n{attributes:?}\n{events:?}")
}

/// One adapter failing, restarting and adding its device again never touches the device of
/// another adapter: the endpoint stays, with its number, and the engine sees no report for it.
#[tokio::test(start_paused = true)]
async fn restart_of_one_adapter_leaves_the_devices_of_another_alone() {
    let (failing, steady) = (MockControl::new(), MockControl::new());
    let harness = Harness::start(
        SupervisorOptions::default(),
        &[("failing", &failing), ("steady", &steady)],
    )
    .await;
    failing.wait_until_running().await;
    steady.wait_until_running().await;
    let lamp = add_light(&failing, "lamp").await;
    let plug = add_light(&steady, "plug").await;
    let lamp_numbers = lamp.endpoints().unwrap();
    let plug_endpoint = plug.endpoints().unwrap()[0].endpoint;
    let before = endpoint_trace(&harness.fake, plug_endpoint);
    let health_order: Vec<String> = harness
        .supervisor
        .health()
        .into_iter()
        .map(|(id, _)| id.instance)
        .collect();
    assert_eq!(health_order, ["failing", "steady"]);

    failing.fail(Error::Connection("lost".into()));
    wait_unreachable(&lamp).await;
    failing.wait_for_runs(2).await;
    // The restarted run adds its device again: it is replaced and keeps its numbers.
    let again = add_light(&failing, "lamp").await;
    assert_eq!(again.endpoints().unwrap(), lamp_numbers);

    assert_eq!(endpoint_trace(&harness.fake, plug_endpoint), before);
    assert!(plug.is_reachable());
    assert_eq!(steady.status().runs, 1);
    assert_eq!(
        harness.invoke(plug_endpoint.raw(), ON_OFF, ON).await,
        Status::Success
    );
    assert_eq!(harness.health(1), Health::Starting);

    harness.shutdown().await.expect("orderly shutdown");
}

/// The instances the supervisor reports, in order.
fn instances(supervisor: &Supervisor) -> Vec<String> {
    supervisor
        .health()
        .into_iter()
        .map(|(id, _)| id.instance)
        .collect()
}

fn lamp_settings(topic: &str) -> DeviceSettings {
    DeviceSettings::new(LampSettings {
        topic: topic.into(),
    })
}

fn keys(definitions: &[DeviceDefinition]) -> Vec<&str> {
    definitions.iter().map(|d| d.key.as_str()).collect()
}

/// An adapter added while the supervisor runs starts at once and is an adapter like any other.
#[tokio::test(start_paused = true)]
async fn adapter_started_at_run_time_runs_and_serves_its_device() {
    let (first, late) = (MockControl::new(), MockControl::new());
    let harness = Harness::start(SupervisorOptions::default(), &[("first", &first)]).await;
    first.wait_until_running().await;
    let lamp = add_light(&first, "lamp").await;
    let before = endpoint_trace(&harness.fake, lamp.endpoints().unwrap()[0].endpoint);

    harness
        .supervisor
        .start_adapter(
            id("late"),
            vec![definition("plug", lamp_settings("z/plug"))],
            late.factory(),
        )
        .await
        .expect("the adapter is added");
    late.wait_until_running().await;
    assert_eq!(instances(&harness.supervisor), ["first", "late"]);
    assert_eq!(
        keys(&late.context().unwrap().devices().definitions()),
        ["plug"]
    );
    let plug = add_light(&late, "plug").await;
    let endpoint = plug.endpoints().unwrap()[0].endpoint.raw();
    assert_eq!(harness.invoke(endpoint, ON_OFF, ON).await, Status::Success);
    let command = late.next_command().await.expect("the command is routed");
    assert_eq!(command.key, key("plug"));
    late.report(Health::Healthy);
    harness.wait_health(1, |h| *h == Health::Healthy).await;
    // The adapter that ran already saw nothing of it.
    assert_eq!(
        endpoint_trace(&harness.fake, lamp.endpoints().unwrap()[0].endpoint),
        before
    );
    assert_eq!(first.status().runs, 1);

    // An id is still unique.
    assert_eq!(
        harness
            .supervisor
            .start_adapter(id("late"), Vec::new(), late.factory())
            .await,
        Err(Error::Config(
            "adapter mock/late is configured twice".into()
        ))
    );

    // The shutdown stops it with the others, and nothing starts afterwards.
    let supervisor = harness.supervisor.clone();
    harness.shutdown().await.expect("orderly shutdown");
    assert_eq!(late.status().shutdowns, 1);
    assert_eq!(supervisor.health()[1].1, Health::Stopped);
    let after = MockControl::new();
    assert_eq!(
        supervisor
            .start_adapter(id("after"), Vec::new(), after.factory())
            .await,
        Err(Error::Internal("the supervisor is shutting down".into()))
    );
    assert_eq!(instances(&supervisor), ["first", "late"]);
    assert_eq!(after.status().runs, 0);
}

/// Before the supervisor runs, `start_adapter` only adds: the run starts the adapter.
#[tokio::test(start_paused = true)]
async fn adapter_started_before_the_run_starts_with_it() {
    let mock = MockControl::new();
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor
        .start_adapter(id("early"), Vec::new(), mock.factory())
        .await
        .unwrap();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(mock.status().runs, 0);
    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    mock.wait_until_running().await;
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

/// A stopped adapter leaves with its devices; the other adapter and its device stay as they
/// are.
#[tokio::test(start_paused = true)]
async fn stopped_adapter_is_removed_with_its_devices_and_others_stay() {
    let (leaving, staying) = (MockControl::new(), MockControl::new());
    let harness = Harness::start(
        SupervisorOptions::default(),
        &[("leaving", &leaving), ("staying", &staying)],
    )
    .await;
    leaving.wait_until_running().await;
    staying.wait_until_running().await;
    let lamp = add_light(&leaving, "lamp").await;
    let plug = add_light(&staying, "plug").await;
    let lamp_endpoint = lamp.endpoints().unwrap()[0].endpoint;
    let plug_endpoint = plug.endpoints().unwrap()[0].endpoint;
    let before = endpoint_trace(&harness.fake, plug_endpoint);

    harness
        .supervisor
        .stop_adapter(&id("leaving"))
        .await
        .expect("the adapter stops");
    assert_eq!(leaving.status().shutdowns, 1);
    assert!(!leaving.status().is_running());
    assert_eq!(instances(&harness.supervisor), ["staying"]);
    // The device is gone for good: its endpoint, its number and its ownership.
    let bridge = harness.supervisor.bridge();
    assert!(bridge.device(&key("lamp")).is_none());
    assert!(!bridge.reserved_endpoints().contains(&lamp_endpoint));
    assert!(
        harness
            .fake
            .endpoints()
            .iter()
            .all(|endpoint| endpoint.id != lamp_endpoint)
    );
    add_light(&staying, "lamp").await;

    assert_eq!(endpoint_trace(&harness.fake, plug_endpoint), before);
    assert_eq!(staying.status().runs, 1);
    // Commands are still routed by ownership, although the adapters moved up in the list.
    assert_eq!(
        harness.invoke(plug_endpoint.raw(), ON_OFF, ON).await,
        Status::Success
    );
    assert_eq!(staying.next_command().await.unwrap().key, key("plug"));

    assert_eq!(
        harness.supervisor.stop_adapter(&id("leaving")).await,
        Err(Error::Config("adapter mock/leaving is not known".into()))
    );
    harness.shutdown().await.expect("orderly shutdown");
}

/// An adapter that ignores the request to stop is aborted after the stop timeout; the other
/// adapter is not held up longer than that and keeps its device.
#[tokio::test(start_paused = true)]
async fn hanging_adapter_is_aborted_when_it_is_stopped_at_run_time() {
    let (hanging, steady) = (MockControl::new(), MockControl::new());
    let harness = Harness::start(
        SupervisorOptions::default(),
        &[("hanging", &hanging), ("steady", &steady)],
    )
    .await;
    hanging.wait_until_running().await;
    steady.wait_until_running().await;
    add_light(&hanging, "lamp").await;
    let plug = add_light(&steady, "plug").await;
    hanging.hang();
    sleep(Duration::from_millis(10)).await;

    let started = Instant::now();
    harness
        .supervisor
        .stop_adapter(&id("hanging"))
        .await
        .expect("the adapter is removed");
    assert!(
        started.elapsed() <= Duration::from_secs(11),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(hanging.status().ended, 1);
    assert_eq!(hanging.status().shutdowns, 0);
    assert!(harness.supervisor.bridge().device(&key("lamp")).is_none());
    assert!(plug.is_reachable());
    assert_eq!(steady.status().runs, 1);

    harness.shutdown().await.expect("orderly shutdown");
}

/// A restart with a new factory: the old instance stops, the removed device is forgotten, the
/// new instance gets the new definitions and its remaining device keeps its numbers.
#[tokio::test(start_paused = true)]
async fn restarted_adapter_gets_the_new_factory_and_definitions() {
    let (old, new, other) = (MockControl::new(), MockControl::new(), MockControl::new());
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor
        .add_with_devices(id("lights"), lamp_definitions(), old.factory())
        .unwrap();
    supervisor.add(id("other"), other.factory()).unwrap();
    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    old.wait_until_running().await;
    other.wait_until_running().await;
    let lamp = add_light(&old, "lamp").await;
    let porch = add_light(&old, "porch").await;
    let plug = add_light(&other, "plug").await;
    let lamp_numbers = lamp.endpoints().unwrap();
    let porch_endpoint = porch.endpoints().unwrap()[0].endpoint;
    let plug_endpoint = plug.endpoints().unwrap()[0].endpoint;
    let before = endpoint_trace(&fake, plug_endpoint);

    supervisor
        .restart_adapter(
            &id("lights"),
            vec![definition("lamp", lamp_settings("z/lamp"))],
            &[key("porch")],
            new.factory(),
        )
        .await
        .expect("the adapter restarts");
    assert_eq!(old.status().shutdowns, 1);
    assert!(!old.status().is_running());
    new.wait_until_running().await;
    assert_eq!(instances(&supervisor), ["lights", "other"]);
    let definitions = new.context().unwrap().devices().definitions();
    assert_eq!(keys(&definitions), ["lamp"]);
    assert_eq!(
        definitions[0].settings.get::<LampSettings>().unwrap().topic,
        "z/lamp"
    );

    // The removed device is forgotten; the one that stays waits, unreachable, for the new run.
    assert!(supervisor.bridge().device(&key("porch")).is_none());
    assert!(
        !supervisor
            .bridge()
            .reserved_endpoints()
            .contains(&porch_endpoint)
    );
    assert!(!lamp.is_reachable());
    let again = add_light(&new, "lamp").await;
    assert_eq!(again.endpoints().unwrap(), lamp_numbers);
    assert!(again.is_reachable());

    assert_eq!(endpoint_trace(&fake, plug_endpoint), before);
    assert_eq!(other.status().runs, 1);

    assert_eq!(
        supervisor
            .restart_adapter(&id("nobody"), Vec::new(), &[], new.factory())
            .await,
        Err(Error::Config("adapter mock/nobody is not known".into()))
    );
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

/// An adapter that watches its definitions is handed a change while it runs: no restart, and
/// the device the change does not name is not touched.
#[tokio::test(start_paused = true)]
async fn device_change_reaches_a_watching_adapter_without_a_restart() {
    let mock = MockControl::new();
    mock.watch_definitions();
    let harness = start_with_definitions(&mock, lamp_definitions()).await;
    mock.wait_until_running().await;
    let lamp = add_light(&mock, "lamp").await;
    let porch = add_light(&mock, "porch").await;
    let lamp_endpoint = lamp.endpoints().unwrap()[0].endpoint;
    let porch_endpoint = porch.endpoints().unwrap()[0].endpoint;
    let before = endpoint_trace(&harness.fake, lamp_endpoint);

    let new_list = vec![
        definition("lamp", lamp_settings("hue/lamp")),
        definition("hall", lamp_settings("hue/hall")),
    ];
    let change = DeviceChange {
        added: vec![definition("hall", lamp_settings("hue/hall"))],
        changed: Vec::new(),
        removed: vec![key("porch")],
    };
    assert!(!change.is_empty());
    let update = harness
        .supervisor
        .update_devices(&id("lights"), new_list, change)
        .await
        .expect("the change is applied");
    assert_eq!(update, DeviceUpdate::Live);

    let received = timeout(Duration::from_secs(60), mock.next_device_change())
        .await
        .expect("the change reaches the adapter")
        .expect("a change");
    assert_eq!(keys(&received.added), ["hall"]);
    assert!(received.changed.is_empty());
    assert_eq!(received.removed, vec![key("porch")]);
    assert_eq!(
        keys(&mock.context().unwrap().devices().definitions()),
        ["lamp", "hall"]
    );
    // The removed device was forgotten by the supervisor; the adapter can add the new one.
    assert!(harness.supervisor.bridge().device(&key("porch")).is_none());
    assert!(
        !harness
            .supervisor
            .bridge()
            .reserved_endpoints()
            .contains(&porch_endpoint)
    );
    assert!(mock.context().unwrap().devices().keys() == vec![key("lamp")]);
    add_light(&mock, "hall").await;

    assert_eq!(mock.status().runs, 1);
    assert_eq!(mock.status().ended, 0);
    assert_eq!(endpoint_trace(&harness.fake, lamp_endpoint), before);
    assert!(lamp.is_reachable());

    // A run that starts later begins with the new list.
    mock.fail(Error::Connection("lost".into()));
    mock.wait_for_runs(2).await;
    assert_eq!(
        keys(&mock.context().unwrap().devices().definitions()),
        ["lamp", "hall"]
    );

    harness.shutdown().await.expect("orderly shutdown");
}

/// An adapter that does not watch its definitions is restarted with the new list. Its own
/// devices leave the node for a moment; the devices of another adapter are not touched.
#[tokio::test(start_paused = true)]
async fn device_change_restarts_an_adapter_that_does_not_watch() {
    let (mock, other) = (MockControl::new(), MockControl::new());
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor
        .add_with_devices(id("lights"), lamp_definitions(), mock.factory())
        .unwrap();
    supervisor.add(id("other"), other.factory()).unwrap();

    // Before the run there is nothing to restart: the first start uses the new list.
    let update = supervisor
        .update_devices(&id("lights"), lamp_definitions(), DeviceChange::default())
        .await
        .unwrap();
    assert_eq!(update, DeviceUpdate::Restarted);
    assert_eq!(mock.status().runs, 0);

    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    mock.wait_until_running().await;
    other.wait_until_running().await;
    let lamp = add_light(&mock, "lamp").await;
    add_light(&mock, "porch").await;
    let plug = add_light(&other, "plug").await;
    let lamp_numbers = lamp.endpoints().unwrap();
    let plug_endpoint = plug.endpoints().unwrap()[0].endpoint;
    let before = endpoint_trace(&fake, plug_endpoint);

    let update = supervisor
        .update_devices(
            &id("lights"),
            vec![definition("lamp", lamp_settings("hue/lamp"))],
            DeviceChange {
                removed: vec![key("porch")],
                ..DeviceChange::default()
            },
        )
        .await
        .expect("the change is applied");
    assert_eq!(update, DeviceUpdate::Restarted);
    mock.wait_for_runs(2).await;
    assert_eq!(mock.status().shutdowns, 1);
    assert_eq!(
        keys(&mock.context().unwrap().devices().definitions()),
        ["lamp"]
    );
    assert!(supervisor.bridge().device(&key("porch")).is_none());
    assert!(!lamp.is_reachable());
    let again = add_light(&mock, "lamp").await;
    assert_eq!(again.endpoints().unwrap(), lamp_numbers);

    assert_eq!(endpoint_trace(&fake, plug_endpoint), before);
    assert_eq!(other.status().runs, 1);

    assert_eq!(
        supervisor
            .update_devices(&id("nobody"), Vec::new(), DeviceChange::default())
            .await,
        Err(Error::Config("adapter mock/nobody is not known".into()))
    );
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

/// An adapter that gave up on its configuration gets a fresh start when its devices change.
#[tokio::test(start_paused = true)]
async fn device_change_starts_a_failed_adapter_again() {
    let mock = MockControl::new();
    mock.require_settings::<LampSettings>();
    let harness = start_with_definitions(
        &mock,
        vec![definition("lamp", DeviceSettings::new(String::from("x")))],
    )
    .await;
    harness
        .wait_health(0, |h| matches!(h, Health::Failed(_)))
        .await;

    let update = harness
        .supervisor
        .update_devices(
            &id("lights"),
            vec![definition("lamp", lamp_settings("hue/lamp"))],
            DeviceChange {
                changed: vec![definition("lamp", lamp_settings("hue/lamp"))],
                ..DeviceChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(update, DeviceUpdate::Restarted);
    mock.wait_for(|status| status.runs == 2 && status.is_running())
        .await;
    assert_eq!(harness.health(0), Health::Starting);

    harness.shutdown().await.expect("orderly shutdown");
}

/// A storage that counts the writes of the bridge's endpoint numbering.
#[derive(Default)]
struct CountingStorage {
    inner: MemoryStorage,
    numbering_writes: std::sync::atomic::AtomicUsize,
}

impl CountingStorage {
    fn numbering_writes(&self) -> usize {
        self.numbering_writes
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl matter_rs_engine::Storage for CountingStorage {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, matter_rs_engine::StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), matter_rs_engine::StorageError> {
        if key == matter_rs_bridge::numbering::MAP_KEY {
            self.numbering_writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), matter_rs_engine::StorageError> {
        self.inner.remove(key)
    }
}

/// The devices of a run and those of a live change are each one batch: the bridge writes its
/// numbering once per batch, before the adapter adds the devices, not once per device.
#[tokio::test(start_paused = true)]
async fn each_batch_of_devices_writes_the_numbering_once() {
    let names: Vec<String> = (0..12).map(|i| format!("lamp-{i:02}")).collect();
    let definitions: Vec<DeviceDefinition> = names
        .iter()
        .map(|name| definition(name, lamp_settings(name)))
        .collect();
    let storage = std::sync::Arc::new(CountingStorage::default());
    let fake = FakeEngine::new();
    let bridge = Bridge::start_with(
        Box::new(fake.clone()),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        std::sync::Arc::clone(&storage) as std::sync::Arc<dyn matter_rs_engine::Storage>,
        Options {
            timer: Some(std::sync::Arc::new(TokioTimer)),
            ..Options::default()
        },
    )
    .await
    .expect("the bridge starts");
    let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
    let mock = MockControl::new();
    mock.watch_definitions();
    supervisor
        .add_with_devices(id("lights"), definitions.clone(), mock.factory())
        .unwrap();
    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    mock.wait_until_running().await;

    // The run's devices are numbered before the adapter adds any of them, with one write.
    assert_eq!(storage.numbering_writes(), 1);
    assert_eq!(supervisor.bridge().reserved_endpoints().len(), names.len());
    for (index, name) in names.iter().enumerate() {
        let lamp = add_light(&mock, name).await;
        let expected = u16::try_from(index).unwrap() + 2;
        assert_eq!(lamp.endpoints().unwrap()[0].endpoint, ep(expected));
    }
    assert_eq!(storage.numbering_writes(), 1);

    // A live change with new devices: one more write for the batch.
    let added: Vec<DeviceDefinition> = (0..5)
        .map(|i| format!("spot-{i}"))
        .map(|name| definition(&name, lamp_settings(&name)))
        .collect();
    let mut list = definitions;
    list.extend(added.iter().cloned());
    let change = DeviceChange {
        added,
        ..DeviceChange::default()
    };
    let update = supervisor
        .update_devices(&id("lights"), list, change)
        .await
        .expect("the change is applied");
    assert_eq!(update, DeviceUpdate::Live);
    timeout(Duration::from_secs(60), mock.next_device_change())
        .await
        .expect("the change reaches the adapter")
        .expect("a change");
    assert_eq!(storage.numbering_writes(), 2);
    for i in 0..5 {
        add_light(&mock, &format!("spot-{i}")).await;
    }
    assert_eq!(storage.numbering_writes(), 2);

    // A restart of the run reserves the same devices again, which writes nothing.
    mock.fail(Error::Connection("lost".into()));
    mock.wait_for_runs(2).await;
    assert_eq!(storage.numbering_writes(), 2);

    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

#[tokio::test(start_paused = true)]
async fn confirm_mode_waits_for_the_adapter_and_fails_at_once_when_nobody_can_confirm() {
    const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
    let mock = MockControl::new();
    // A failed adapter stays down for the test.
    let options = SupervisorOptions {
        initial_backoff: Duration::from_secs(3600),
        ..SupervisorOptions::default()
    };
    let harness = Harness::start(options, &[("lights", &mock)]).await;
    mock.wait_until_running().await;
    let (spec, initial) = light("lamp");
    let lamp = mock
        .add_device_with(
            spec,
            initial,
            DeviceOptions::new().with_confirm_commands(true),
        )
        .await
        .expect("added");
    assert!(lamp.confirms_commands());

    // The adapter runs and the lamp is reachable: the client waits for the confirmation.
    let pending = tokio::spawn({
        let fake = harness.fake.clone();
        async move { fake.invoke(ep(2), ON_OFF, ON, Value::Null).await }
    });
    let command = mock.next_command().await.expect("a command arrives");
    assert_eq!(command.command, DeviceCommand::SetOnOff { on: true });
    assert_eq!(
        harness.read(2, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(false))
    );
    let confirmation = command.confirmation.expect("a confirmation");
    assert_eq!(confirmation.confirm().await.unwrap(), Some(Status::Success));
    assert_eq!(pending.await.unwrap().unwrap().status, Status::Success);
    assert_eq!(
        harness.read(2, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(true))
    );

    // The lamp is unreachable: `Failure` at once, well before the response timeout, and the
    // adapter never sees the command.
    lamp.set_reachable(false).await.unwrap();
    let asked = Instant::now();
    assert_eq!(harness.invoke(2, ON_OFF, OFF).await, Status::Failure);
    assert!(asked.elapsed() < DEFAULT_RESPONSE_TIMEOUT);
    assert_eq!(
        harness.read(2, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(true))
    );

    // The adapter is down; even a lamp that still counts as reachable is answered `Failure` at
    // once.
    mock.fail(Error::Connection("gone".into()));
    harness
        .wait_health(0, |health| matches!(health, Health::Restarting { .. }))
        .await;
    lamp.set_reachable(true).await.unwrap();
    let asked = Instant::now();
    assert_eq!(harness.invoke(2, ON_OFF, OFF).await, Status::Failure);
    assert!(asked.elapsed() < DEFAULT_RESPONSE_TIMEOUT);
    assert_eq!(
        harness.read(2, ON_OFF, ON_OFF_ATTRIBUTE),
        Some(Value::Bool(true))
    );

    harness.shutdown().await.expect("orderly shutdown");
}

/// Runs a closure on the thread that wakes, at the moment it wakes. A test double that wakes a
/// waiting test before it has finished its own work is caught with this in every run, without
/// depending on how two threads happen to be scheduled.
struct OnWake(Box<dyn Fn() + Send + Sync>);

impl Wake for OnWake {
    fn wake(self: Arc<Self>) {
        (self.0)();
    }
}

fn on_wake(action: impl Fn() + Send + Sync + 'static) -> Waker {
    Waker::from(Arc::new(OnWake(Box::new(action))))
}

/// A test that waits for a request may change `refuse` as soon as the request shows: the
/// outcome of that request is decided by then.
#[tokio::test]
async fn a_recorded_request_is_decided_before_it_shows() {
    let requester = id("lights");
    for open in [true, false] {
        let host = RecordingCommissioning::new();
        host.refuse(true);
        let waker = on_wake({
            let host = host.clone();
            move || host.refuse(false)
        });
        let mut waiting = pin!(host.wait_for(1));
        let mut cx = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        let result = if open {
            host.open(&requester, WindowDuration::DEFAULT).await
        } else {
            host.close(&requester).await
        };

        assert_eq!(
            result,
            Err(Error::Internal("the test host refuses".into())),
            "open: {open}"
        );
        assert_eq!(waiting.await.len(), 1);
        // The waker did run, so the next request succeeds.
        assert_eq!(host.close(&requester).await, Ok(()));
    }
}

/// A test that waits for a run of the mock adapter may change its devices as soon as the run
/// shows: a run that watches its definitions does so by then and is not restarted.
#[tokio::test(start_paused = true)]
async fn a_counted_run_already_watches_its_definitions() {
    let mock = MockControl::new();
    mock.watch_definitions();
    let fake = FakeEngine::new();
    let supervisor = Supervisor::new(start_bridge(&fake).await, SupervisorOptions::default());
    supervisor.add(id("lights"), mock.factory()).unwrap();

    let update = Arc::new(Mutex::new(None));
    let waker = on_wake({
        let supervisor = supervisor.clone();
        let update = Arc::clone(&update);
        move || {
            let lights = id("lights");
            let change =
                pin!(supervisor.update_devices(&lights, Vec::new(), DeviceChange::default()))
                    .poll(&mut Context::from_waker(Waker::noop()));
            *update.lock().unwrap() = Some(change);
        }
    });
    let mut running = pin!(mock.wait_for_runs(1));
    assert!(
        running
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    let task = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.run().await }
    });
    // A second wait: polling `running` again would replace its waker.
    mock.wait_for_runs(1).await;

    assert_eq!(
        update.lock().unwrap().take(),
        Some(Poll::Ready(Ok(DeviceUpdate::Live)))
    );
    supervisor.shutdown();
    task.await.unwrap().expect("orderly shutdown");
}

/// The devices the product controls itself: one adapter shows them, another never asks.
#[cfg(feature = "role-controller")]
mod controlled {
    use std::collections::BTreeMap;

    use matter_rs_adapter_api::controlled::{
        ControlRequest, ControlledChange, ControlledDevice, ControlledHost, ControlledHub,
        ControlledSet, SetError, ValueChange, reverse,
    };
    use matter_rs_controller::NodeStructure;
    use matter_rs_controller::registry::{ClusterStructure, EndpointStructure};
    use matter_rs_engine::{DeviceType, DeviceTypeId, NodeId};

    use super::*;

    const NODE: NodeId = NodeId::new(7);

    /// A dimmable light on endpoint 1 of a commissioned device, as the host describes it.
    fn controlled_lamp() -> ControlledDevice {
        let cluster = |attributes: &[u32]| ClusterStructure {
            attributes: attributes.iter().map(|id| AttributeId::new(*id)).collect(),
            feature_map: Some(0),
            ..ClusterStructure::default()
        };
        let endpoint = EndpointStructure {
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x0101),
                revision: 3,
            }],
            clusters: [(ON_OFF, cluster(&[0])), (LEVEL_CONTROL, cluster(&[0]))].into(),
            ..EndpointStructure::default()
        };
        let structure = NodeStructure {
            endpoints: [(ep(1), endpoint)].into(),
        };
        let (parts, not_exposed) = reverse::describe(&structure, |_, _, _| None);
        ControlledDevice {
            node: NODE,
            name: "Hall".into(),
            topic: "hall".into(),
            mirrored: true,
            set_allowed: true,
            parts,
            not_exposed,
            meters: Vec::new(),
        }
    }

    /// A host that takes every request and remembers it.
    #[derive(Default)]
    struct Taking(Mutex<Vec<(NodeId, Vec<ControlRequest>)>>);

    impl ControlledHost for Taking {
        fn request(
            &self,
            node: NodeId,
            requests: Vec<ControlRequest>,
        ) -> BoxFuture<'static, Result<(), SetError>> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((node, requests));
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_controller_the_context_has_no_controlled_devices() {
        let mock = MockControl::new();
        let harness = Harness::start(SupervisorOptions::default(), &[("a", &mock)]).await;
        mock.wait_until_running().await;
        assert!(mock.context().unwrap().controlled().is_none());
        // The adapter works as ever.
        add_light(&mock, "lamp").await;
        assert_eq!(harness.invoke(2, ON_OFF, ON).await, Status::Success);
        assert_eq!(
            mock.next_command().await.unwrap().command,
            DeviceCommand::SetOnOff { on: true }
        );
        harness.shutdown().await.expect("orderly shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn one_adapter_shows_the_controlled_devices_and_another_is_not_concerned() {
        let shows = MockControl::new();
        let plain = MockControl::new();
        let harness = Harness::start(
            SupervisorOptions::default(),
            &[("shows", &shows), ("plain", &plain)],
        )
        .await;
        shows.wait_until_running().await;
        plain.wait_until_running().await;

        // The host says that it controls devices while the adapters run already.
        let hub = ControlledHub::new();
        let host = Arc::new(Taking::default());
        hub.set_host(Some(host.clone()));
        harness.supervisor.set_controlled(Arc::clone(&hub));
        hub.put(
            controlled_lamp(),
            false,
            BTreeMap::from([((ep(1), Attribute::CurrentLevel), Value::U8(10))]),
        );
        hub.set_ready();

        // The adapter that shows them: snapshot, watch, set.
        let devices = shows
            .context()
            .unwrap()
            .controlled()
            .expect("a controller runs");
        assert!(devices.is_ready());
        let (snapshot, mut changes) = devices.watch();
        assert_eq!(snapshot.len(), 1);
        let lamp = &snapshot[0];
        assert_eq!(lamp.device.topic, "hall");
        assert_eq!(lamp.device.parts[0].kind, DeviceKind::DimmableLight);
        assert!(!lamp.reachable);
        assert_eq!(
            lamp.values.get(&(ep(1), Attribute::CurrentLevel)),
            Some(&Value::U8(10))
        );

        hub.reachable(NODE, true);
        hub.values(
            NODE,
            vec![ValueChange {
                endpoint: ep(1),
                attribute: Attribute::OnOff,
                value: Some(Value::Bool(true)),
            }],
        );
        assert_eq!(
            changes.next().await,
            Some(ControlledChange::Reachable {
                node: NODE,
                reachable: true
            })
        );
        assert!(matches!(
            changes.next().await,
            Some(ControlledChange::Values { node, values })
                if node == NODE && values[0].attribute == Attribute::OnOff
        ));

        let set = ControlledSet::Value {
            attribute: Attribute::OnOff,
            value: Value::Bool(false),
        };
        assert_eq!(devices.set(NODE, ep(1), &set).await, Ok(()));
        assert_eq!(
            host.0.lock().unwrap().as_slice(),
            [(
                NODE,
                vec![ControlRequest::Invoke {
                    endpoint: ep(1),
                    cluster: ON_OFF,
                    command: OFF,
                    fields: Value::Null,
                }]
            )]
        );
        // The value set is not served back: only the device's report changes it.
        assert_eq!(
            devices
                .device(NODE)
                .unwrap()
                .values
                .get(&(ep(1), Attribute::OnOff)),
            Some(&Value::Bool(true))
        );

        // The adapter that never asks: its devices and commands are as without any of it,
        // and nothing of the controlled devices reaches it.
        add_light(&plain, "lamp").await;
        assert_eq!(plain.context().unwrap().devices().keys(), vec![key("lamp")]);
        assert_eq!(harness.invoke(2, ON_OFF, ON).await, Status::Success);
        assert_eq!(
            plain.next_command().await.unwrap().command,
            DeviceCommand::SetOnOff { on: true }
        );
        assert!(
            timeout(Duration::from_secs(1), plain.next_command())
                .await
                .is_err()
        );
        assert!(shows.context().unwrap().devices().keys().is_empty());

        // The host stops: the watch ends, the adapters stop in order.
        hub.remove(NODE);
        hub.close();
        assert_eq!(changes.next().await, Some(ControlledChange::Removed(NODE)));
        assert_eq!(changes.next().await, None);
        harness.shutdown().await.expect("orderly shutdown");
    }
}
