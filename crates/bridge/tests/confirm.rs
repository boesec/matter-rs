//! When the bridge answers a typed command: at once (the default), or after the adapter
//! confirmed it.
//!
//! Every test starts its own bridge on a fake engine with a product thread that pulls commands
//! and forwards them over a channel; the test plays both the Matter client (with the fake
//! engine's hooks) and the adapter.

use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use matter_rs_bridge::ids::{level_control as lc, on_off, thermostat as th, window_covering as wc};
use matter_rs_bridge::{
    Attribute, Bridge, CommandEvent, DeviceCommand, DeviceHandle, DeviceKey, DeviceKind,
    DeviceSpec, InitialValues, Options, PartFeature, PartSpec, Timer,
};
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, AttributeId, BoxFuture, ClusterId, CommandId, EndpointId, MemoryStorage,
    NetworkConfig, NodeIdentity, ProductId, Secret, Status, Storage, Value, VendorId,
};

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "bridge-confirm".into(),
        passcode: Secret::new(20_202_021),
        discriminator: 3840,
    }
}

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

fn ep(id: u16) -> EndpointId {
    EndpointId::new(id)
}

fn fields(fields: &[(u64, Value)]) -> Value {
    Value::Struct(fields.to_vec())
}

/// A timer the test fires by hand.
#[derive(Clone, Default)]
struct ManualTimer {
    state: Arc<Mutex<(bool, Vec<Waker>)>>,
}

impl ManualTimer {
    fn fire(&self) {
        let wakers = {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            std::mem::take(&mut state.1)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

impl Timer for ManualTimer {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(core::future::poll_fn(move |cx| {
            let mut state = state.lock().unwrap();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1.push(cx.waker().clone());
                Poll::Pending
            }
        }))
    }
}

/// A bridge on a fake engine with a product thread; the response timeout fires only when the
/// test says so.
struct Harness {
    fake: FakeEngine,
    bridge: Arc<Bridge>,
    timer: ManualTimer,
    commands: Receiver<CommandEvent>,
    product: Option<JoinHandle<()>>,
}

impl Harness {
    fn start() -> Self {
        let fake = FakeEngine::new();
        let timer = ManualTimer::default();
        let bridge = Arc::new(
            block_on(Bridge::start_with(
                Box::new(fake.clone()),
                identity(),
                NetworkConfig::default(),
                Attestation::Test,
                Arc::new(MemoryStorage::new()) as Arc<dyn Storage>,
                Options {
                    response_timeout: Duration::from_secs(3),
                    timer: Some(Arc::new(timer.clone())),
                },
            ))
            .expect("the bridge starts"),
        );
        let (sender, commands) = channel();
        let product = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || {
                while let Ok(command) = block_on(bridge.next_command()) {
                    if sender.send(command).is_err() {
                        break;
                    }
                }
            })
        };
        Self {
            fake,
            bridge,
            timer,
            commands,
            product: Some(product),
        }
    }

    fn add(&self, spec: DeviceSpec, initial: InitialValues) -> DeviceHandle {
        block_on(self.bridge.add_device(spec, initial)).expect("the device is added")
    }

    /// Invokes a command and waits for the answer.
    fn invoke(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
    ) -> Status {
        block_on(self.fake.invoke(ep(endpoint), cluster, command, payload))
            .expect("the node runs")
            .status
    }

    /// Writes an attribute and waits for the answer.
    fn write(&self, endpoint: u16, attribute: Attribute, value: Value) -> Status {
        let (cluster, id) = attribute.path();
        block_on(self.fake.write(ep(endpoint), cluster, id, value))
            .expect("the node runs")
            .status
    }

    fn read(&self, endpoint: u16, attribute: Attribute) -> Option<Value> {
        let (cluster, id) = attribute.path();
        self.fake.read(ep(endpoint), cluster, id)
    }

    fn read_raw(&self, endpoint: u16, cluster: ClusterId, attribute: AttributeId) -> Option<Value> {
        self.fake.read(ep(endpoint), cluster, attribute)
    }

    fn next_command(&self) -> CommandEvent {
        self.commands
            .recv_timeout(Duration::from_secs(5))
            .expect("a command reaches the adapter")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if self.fake.is_running() {
            let _ = block_on(self.bridge.stop());
        }
        if let Some(product) = self.product.take() {
            let _ = product.join();
        }
    }
}

fn dimmable_light() -> (DeviceSpec, InitialValues) {
    (
        DeviceSpec::single(key("lamp"), "Lamp", DeviceKind::DimmableLight),
        InitialValues::new()
            .value(Attribute::OnOff, false)
            .value(Attribute::CurrentLevel, Value::U8(10)),
    )
}

fn covering() -> (DeviceSpec, InitialValues) {
    let mut part = PartSpec::new(DeviceKind::WindowCovering);
    part.features = vec![PartFeature::LiftPosition];
    (
        DeviceSpec {
            key: key("blind"),
            name: "Blind".into(),
            parts: vec![part],
        },
        InitialValues::new().value(Attribute::LiftPosition, Value::U16(2000)),
    )
}

fn thermostat() -> (DeviceSpec, InitialValues) {
    let mut part = PartSpec::new(DeviceKind::Thermostat);
    part.features = vec![PartFeature::Heating];
    (
        DeviceSpec {
            key: key("thermostat"),
            name: "Thermostat".into(),
            parts: vec![part],
        },
        InitialValues::new()
            .value(Attribute::LocalTemperature, Value::I16(2150))
            .value(Attribute::SystemMode, Value::U8(0))
            .value(Attribute::OccupiedHeatingSetpoint, Value::I16(2000))
            .value(Attribute::AbsMinHeatSetpointLimit, Value::I16(500))
            .value(Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000)),
    )
}

fn move_to_level(level: u8) -> Value {
    fields(&[
        (0, Value::U8(level)),
        (1, Value::U16(0)),
        (2, Value::U8(0)),
        (3, Value::U8(0)),
    ])
}

// --- the default: answer first, deliver after ---------------------------------------------------

#[test]
fn by_default_typed_commands_are_answered_and_set_before_the_adapter_acts() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add(spec, initial);

    // The adapter never answers; the client has its `Success` and the targets all the same.
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::ON, Value::Null),
        Status::Success
    );
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    let event = harness.next_command();
    assert_eq!(event.command, DeviceCommand::SetOnOff { on: true });

    assert_eq!(
        harness.invoke(2, lc::CLUSTER, lc::MOVE_TO_LEVEL, move_to_level(200)),
        Status::Success
    );
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(200))
    );
    assert!(matches!(
        harness.next_command().command,
        DeviceCommand::SetLevel { level: 200, .. }
    ));
}

#[test]
fn by_default_covering_and_thermostat_commands_are_answered_first() {
    let harness = Harness::start();
    let (spec, initial) = covering();
    harness.add(spec, initial);
    let (spec, initial) = thermostat();
    harness.add(spec, initial);

    assert_eq!(
        harness.invoke(
            2,
            wc::CLUSTER,
            wc::GO_TO_LIFT_PERCENTAGE,
            fields(&[(0, Value::U16(7500))])
        ),
        Status::Success
    );
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(7500))
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetLiftPosition {
            percent100ths: 7500
        }
    );

    assert_eq!(
        harness.write(3, Attribute::OccupiedHeatingSetpoint, Value::I16(2200)),
        Status::Success
    );
    assert_eq!(
        harness.read(3, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2200))
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetHeatingSetpoint { temperature: 2200 }
    );

    assert_eq!(
        harness.invoke(
            3,
            th::CLUSTER,
            th::SETPOINT_RAISE_LOWER,
            fields(&[(0, Value::U8(th::RAISE_LOWER_HEAT)), (1, Value::I8(10))])
        ),
        Status::Success
    );
    assert_eq!(
        harness.read_raw(3, th::CLUSTER, th::OCCUPIED_HEATING_SETPOINT),
        Some(Value::I16(2300))
    );
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetHeatingSetpoint { temperature: 2300 }
    );
}

#[test]
fn by_default_an_unreachable_device_is_answered_success_and_told() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    let lamp = harness.add(spec, initial);
    block_on(lamp.set_reachable(false)).unwrap();

    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::ON, Value::Null),
        Status::Success
    );
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(
        harness.next_command().command,
        DeviceCommand::SetOnOff { on: true }
    );
    // Nothing waits for a timeout.
    harness.timer.fire();
}
