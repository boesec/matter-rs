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
    Attribute, Bridge, CommandEvent, Confirmation, DeviceCommand, DeviceHandle, DeviceKey,
    DeviceKind, DeviceOptions, DeviceSpec, Error, InitialValues, Options, PartFeature, PartSpec,
    Timer,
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
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "bridge-confirm".into(),
        setup: Secret::new(20_202_021).into(),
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
            layout: matter_rs_bridge::Layout::Composed,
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
            layout: matter_rs_bridge::Layout::Composed,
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

// --- confirm mode -----------------------------------------------------------------------------------

impl Harness {
    fn add_confirming(&self, spec: DeviceSpec, initial: InitialValues) -> DeviceHandle {
        block_on(self.bridge.add_device_with(
            spec,
            initial,
            DeviceOptions::new().with_confirm_commands(true),
        ))
        .expect("the device is added")
    }

    /// Invokes a command on a client thread; the answer is the thread's result.
    fn invoke_waiting(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
    ) -> JoinHandle<Status> {
        let invoke = self.fake.invoke(ep(endpoint), cluster, command, payload);
        thread::spawn(move || block_on(invoke).expect("the node runs").status)
    }

    /// Writes an attribute on a client thread; the answer is the thread's result.
    fn write_waiting(
        &self,
        endpoint: u16,
        attribute: Attribute,
        value: Value,
    ) -> JoinHandle<Status> {
        let (cluster, id) = attribute.path();
        let write = self.fake.write(ep(endpoint), cluster, id, value);
        thread::spawn(move || block_on(write).expect("the node runs").status)
    }

    /// The next command, which must carry a confirmation.
    fn next_confirmable(&self) -> (DeviceCommand, Confirmation) {
        let event = self.next_command();
        let confirmation = event
            .confirmation
            .unwrap_or_else(|| panic!("{:?} carries a confirmation", event.command));
        (event.command, confirmation)
    }
}

#[test]
fn a_device_is_added_with_or_without_confirm_mode() {
    assert!(!DeviceOptions::default().confirm_commands);
    assert_eq!(DeviceOptions::new(), DeviceOptions::default());
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    let lamp = harness.add(spec, initial);
    assert!(!lamp.confirms_commands());
    let (spec, initial) = covering();
    let blind = harness.add_confirming(spec, initial);
    assert!(blind.confirms_commands());

    // Without confirm mode the command comes without a confirmation.
    assert_eq!(
        harness.invoke(2, on_off::CLUSTER, on_off::ON, Value::Null),
        Status::Success
    );
    assert!(harness.next_command().confirmation.is_none());
}

#[test]
fn a_confirmed_on_off_and_level_command_set_their_targets_only_then() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add_confirming(spec, initial);

    let client = harness.invoke_waiting(2, on_off::CLUSTER, on_off::ON, Value::Null);
    let (command, confirmation) = harness.next_confirmable();
    assert_eq!(command, DeviceCommand::SetOnOff { on: true });
    assert_eq!(confirmation.timeout(), Duration::from_secs(3));
    assert!(!confirmation.is_answered());
    // The client waits, and nothing is set yet.
    assert!(!client.is_finished());
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    assert_eq!(
        block_on(confirmation.confirm()).unwrap(),
        Some(Status::Success)
    );
    assert_eq!(client.join().unwrap(), Status::Success);
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));

    let client = harness.invoke_waiting(2, lc::CLUSTER, lc::MOVE_TO_LEVEL, move_to_level(200));
    let (command, confirmation) = harness.next_confirmable();
    assert!(matches!(
        command,
        DeviceCommand::SetLevel { level: 200, .. }
    ));
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(10))
    );
    block_on(confirmation.confirm()).unwrap();
    assert_eq!(client.join().unwrap(), Status::Success);
    assert_eq!(
        harness.read(2, Attribute::CurrentLevel),
        Some(Value::U8(200))
    );
}

#[test]
fn an_unconfirmed_command_fails_at_the_timeout_and_changes_nothing() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add_confirming(spec, initial);

    let client = harness.invoke_waiting(2, on_off::CLUSTER, on_off::ON, Value::Null);
    let (_, confirmation) = harness.next_confirmable();
    harness.timer.fire();
    assert_eq!(client.join().unwrap(), Status::Failure);
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    // An echo after the timeout is too late.
    assert!(confirmation.is_answered());
    assert!(matches!(
        block_on(confirmation.confirm()),
        Err(Error::Engine(matter_rs_engine::Error::UnknownCorrelation(
            _
        )))
    ));
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
}

#[test]
fn a_failed_or_dropped_confirmation_answers_and_changes_nothing() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add_confirming(spec, initial);

    let client = harness.invoke_waiting(2, on_off::CLUSTER, on_off::ON, Value::Null);
    let (_, confirmation) = harness.next_confirmable();
    block_on(confirmation.fail(Status::Busy)).unwrap();
    assert_eq!(client.join().unwrap(), Status::Busy);
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));

    let client = harness.invoke_waiting(2, on_off::CLUSTER, on_off::ON, Value::Null);
    let (_, confirmation) = harness.next_confirmable();
    drop(confirmation);
    assert_eq!(client.join().unwrap(), Status::Failure);
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
}

#[test]
fn a_confirmed_covering_command_starts_the_movement_only_then() {
    let harness = Harness::start();
    let (spec, initial) = covering();
    let blind = harness.add_confirming(spec, initial);
    let go_to = fields(&[(0, Value::U16(7500))]);
    // The covering stands at 20 %, where it is meant to be.
    block_on(blind.set(0, Attribute::LiftPosition, Value::U16(2000))).unwrap();
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(2000))
    );

    let client = harness.invoke_waiting(2, wc::CLUSTER, wc::GO_TO_LIFT_PERCENTAGE, go_to.clone());
    let (command, confirmation) = harness.next_confirmable();
    assert_eq!(
        command,
        DeviceCommand::SetLiftPosition {
            percent100ths: 7500
        }
    );
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(2000))
    );
    assert_eq!(
        harness.read(2, Attribute::CoveringOperationalStatus),
        Some(Value::U8(0))
    );
    block_on(confirmation.confirm()).unwrap();
    assert_eq!(client.join().unwrap(), Status::Success);
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(7500))
    );
    assert_eq!(
        harness.read(2, Attribute::CoveringOperationalStatus),
        Some(Value::U8(0b00_10_10))
    );

    // Unconfirmed: no target, no movement.
    let client = harness.invoke_waiting(2, wc::CLUSTER, wc::UP_OR_OPEN, Value::Null);
    let (command, _confirmation) = harness.next_confirmable();
    assert_eq!(command, DeviceCommand::OpenCovering);
    harness.timer.fire();
    assert_eq!(client.join().unwrap(), Status::Failure);
    assert_eq!(
        harness.read(2, Attribute::TargetLiftPosition),
        Some(Value::U16(7500))
    );
    // The test's timer ends the earlier movement as well; the covering never opens.
    assert_eq!(
        harness.read(2, Attribute::CoveringOperationalStatus),
        Some(Value::U8(0))
    );
}

#[test]
fn a_confirmed_setpoint_write_is_stored_only_then() {
    let harness = Harness::start();
    let (spec, initial) = thermostat();
    harness.add_confirming(spec, initial);

    let client = harness.write_waiting(2, Attribute::OccupiedHeatingSetpoint, Value::I16(2200));
    let (command, confirmation) = harness.next_confirmable();
    assert_eq!(
        command,
        DeviceCommand::SetHeatingSetpoint { temperature: 2200 }
    );
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2000))
    );
    block_on(confirmation.confirm()).unwrap();
    assert_eq!(client.join().unwrap(), Status::Success);
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2200))
    );

    // Unconfirmed: the setpoint stays.
    let client = harness.write_waiting(2, Attribute::OccupiedHeatingSetpoint, Value::I16(2500));
    let _pending = harness.next_confirmable();
    harness.timer.fire();
    assert_eq!(client.join().unwrap(), Status::Failure);
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2200))
    );
}

#[test]
fn a_request_of_several_commands_succeeds_when_all_are_confirmed() {
    let harness = Harness::start();
    let mut part = PartSpec::new(DeviceKind::Thermostat);
    part.features = vec![PartFeature::Heating, PartFeature::Cooling];
    harness.add_confirming(
        DeviceSpec {
            layout: matter_rs_bridge::Layout::Composed,
            key: key("thermostat"),
            name: "Thermostat".into(),
            parts: vec![part],
        },
        InitialValues::new()
            .value(Attribute::LocalTemperature, Value::I16(2150))
            .value(Attribute::SystemMode, Value::U8(0))
            .value(Attribute::OccupiedHeatingSetpoint, Value::I16(2000))
            .value(Attribute::AbsMinHeatSetpointLimit, Value::I16(500))
            .value(Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000))
            .value(Attribute::OccupiedCoolingSetpoint, Value::I16(2600))
            .value(Attribute::AbsMinCoolSetpointLimit, Value::I16(1600))
            .value(Attribute::AbsMaxCoolSetpointLimit, Value::I16(3200)),
    );
    let both = fields(&[(0, Value::U8(th::RAISE_LOWER_BOTH)), (1, Value::I8(10))]);

    let client = harness.invoke_waiting(2, th::CLUSTER, th::SETPOINT_RAISE_LOWER, both.clone());
    let (heat, heat_confirmation) = harness.next_confirmable();
    let (cool, cool_confirmation) = harness.next_confirmable();
    assert_eq!(
        heat,
        DeviceCommand::SetHeatingSetpoint { temperature: 2100 }
    );
    assert_eq!(
        cool,
        DeviceCommand::SetCoolingSetpoint { temperature: 2700 }
    );
    assert_eq!(block_on(heat_confirmation.confirm()).unwrap(), None);
    assert!(!client.is_finished());
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2000))
    );
    assert_eq!(
        block_on(cool_confirmation.confirm()).unwrap(),
        Some(Status::Success)
    );
    assert_eq!(client.join().unwrap(), Status::Success);
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2100))
    );
    assert_eq!(
        harness.read(2, Attribute::OccupiedCoolingSetpoint),
        Some(Value::I16(2700))
    );

    // One of them failed: the request fails, nothing moves, the other is too late.
    let client = harness.invoke_waiting(2, th::CLUSTER, th::SETPOINT_RAISE_LOWER, both);
    let (_, heat_confirmation) = harness.next_confirmable();
    let (_, cool_confirmation) = harness.next_confirmable();
    block_on(cool_confirmation.fail(Status::Failure)).unwrap();
    assert_eq!(client.join().unwrap(), Status::Failure);
    assert!(block_on(heat_confirmation.confirm()).is_err());
    assert_eq!(
        harness.read(2, Attribute::OccupiedHeatingSetpoint),
        Some(Value::I16(2100))
    );
    assert_eq!(
        harness.read(2, Attribute::OccupiedCoolingSetpoint),
        Some(Value::I16(2700))
    );
}

#[test]
fn in_confirm_mode_what_the_bridge_keeps_itself_is_answered_at_once() {
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add_confirming(spec, initial);

    // A rename and a written option are the bridge's: answered at once, no confirmation.
    assert_eq!(
        harness.write(
            2,
            Attribute::Raw(
                matter_rs_bridge::ids::bridged_device_basic_information::CLUSTER,
                matter_rs_bridge::ids::bridged_device_basic_information::NODE_LABEL
            ),
            Value::Utf8("Desk".into())
        ),
        Status::Success
    );
    let event = harness.next_command();
    assert_eq!(event.command, DeviceCommand::Rename("Desk".into()));
    assert!(event.confirmation.is_none());
    assert_eq!(
        harness.write(2, Attribute::OnLevel, Value::U8(50)),
        Status::Success
    );
    let event = harness.next_command();
    assert!(matches!(event.command, DeviceCommand::Written { .. }));
    assert!(event.confirmation.is_none());

    // A command that has nothing for the device (a level change while off) is answered at
    // once as well.
    assert_eq!(
        harness.invoke(2, lc::CLUSTER, lc::MOVE_TO_LEVEL, move_to_level(100)),
        Status::Success
    );
}

#[test]
fn confirmable_names_the_commands_that_ask_the_device_to_act() {
    assert!(DeviceCommand::SetOnOff { on: true }.confirmable());
    assert!(DeviceCommand::OpenCovering.confirmable());
    assert!(DeviceCommand::SetHeatingSetpoint { temperature: 2000 }.confirmable());
    assert!(
        DeviceCommand::Identify {
            duration: Duration::from_secs(1)
        }
        .confirmable()
    );
    assert!(!DeviceCommand::Rename("x".into()).confirmable());
    assert!(
        !DeviceCommand::Written {
            attribute: Attribute::OnLevel,
            value: Value::U8(1)
        }
        .confirmable()
    );
}

/// A member of a group whose device confirms late, or never, holds up no other member: the
/// command for the group reaches every member at once, each device confirms for itself, and
/// what is not confirmed changes nothing.
#[test]
fn a_group_member_that_confirms_late_holds_up_no_other() {
    const GROUP: u16 = 0x0101;
    let harness = Harness::start();
    let (spec, initial) = dimmable_light();
    harness.add_confirming(spec, initial);
    harness.add(
        DeviceSpec::single(key("quick"), "Quick", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    let (spec, initial) = dimmable_light();
    let spec = DeviceSpec {
        key: key("never"),
        ..spec
    };
    harness.add_confirming(spec, initial);
    for member in [2, 3, 4] {
        harness.fake.join_group(GROUP, ep(member)).unwrap();
    }

    let reached = harness
        .fake
        .invoke_group(GROUP, on_off::CLUSTER, on_off::ON, &Value::Null)
        .unwrap();
    assert_eq!(reached, [ep(2), ep(3), ep(4)]);
    // All three commands are at the adapter before any device confirmed.
    let (command, late) = harness.next_confirmable();
    assert_eq!(command, DeviceCommand::SetOnOff { on: true });
    let quick = harness.next_command();
    assert_eq!(quick.key, key("quick"));
    assert!(quick.confirmation.is_none());
    let (_, never) = harness.next_confirmable();
    assert!(!late.is_answered());

    // The light that does not confirm is on already; the two others are not yet.
    assert_eq!(harness.read(3, Attribute::OnOff), Some(Value::Bool(true)));
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    assert_eq!(harness.read(4, Attribute::OnOff), Some(Value::Bool(false)));

    // The late device confirms: its light follows. Nobody waits for the answer.
    block_on(late.confirm()).unwrap();
    assert_eq!(harness.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    // The third never does: at the timeout its command is given up and nothing changed.
    harness.timer.fire();
    while !never.is_answered() {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(harness.read(4, Attribute::OnOff), Some(Value::Bool(false)));
}
