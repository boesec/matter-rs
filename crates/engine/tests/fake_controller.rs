//! The fake controller engine beyond the contract: what a test can make its simulated devices
//! and its clock do. Later controller code is tested against exactly these hooks, so each one
//! is pinned here.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeCommand, FakeControllerEngine, FakeDevice, FakeDeviceConfig,
    FakeEndpoint, FakeEngine, FakeInvocation, FakeReach, LIVENESS_ALLOWANCE, block_on, light,
};
use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeOutcome, AttributePath, AttributeWrite, BluetoothFault, BluetoothState, ClusterId,
    CommandId, CommandPath, CommissionableFilter, CommissioningOptions, CommissioningStep,
    ConcreteAttributePath, ConcreteEventPath, ControllerCapabilities, ControllerEngine,
    ControllerEvent, ControllerIdentity, ControllerRunning, EndpointId, Engine, Error, EventId,
    EventOutcome, EventPath, EventPriority, EventTimestamp, FabricIndex, GROUP_KEY_LEN,
    GroupCommand, GroupId, GroupKey, InvokeResult, MAX_WINDOW_TIMEOUT, MIN_WINDOW_TIMEOUT, Medium,
    MemoryStorage, NetworkCredentials, NetworkKind, NodeId, PairingTarget, PeerStatus, SearchOver,
    Secret, Status, Storage, SubscribeRequest, SubscriptionId, SubscriptionLossCause, Value,
    VendorId, Window,
};

const NODE: NodeId = NodeId::new(0x11);
const ON_OFF: ConcreteAttributePath =
    ConcreteAttributePath::new(light::ENDPOINT, light::ON_OFF, light::ON_OFF_ATTRIBUTE);

/// A cluster with an event and a timed-write attribute, for what the light does not have.
const SWITCH: ClusterId = ClusterId::new(0x003B);
const PRESSED: EventId = EventId::new(0x01);
const GUARDED: AttributeId = AttributeId::new(0x0010);
const PRESS: ConcreteEventPath = ConcreteEventPath {
    endpoint: light::ENDPOINT,
    cluster: SWITCH,
    event: PRESSED,
};

fn identity() -> ControllerIdentity {
    ControllerIdentity {
        fabric_id: 1,
        node_id: NodeId::new(0x0001_B669),
        vendor_id: VendorId::new(0xFFF1),
        fabric_label: String::from("test"),
    }
}

/// Starts the fake's node with `storage`, after stopping the one that ran, and the
/// controller on it.
fn start_on(fake: &FakeControllerEngine, storage: Arc<dyn Storage>) -> Box<dyn ControllerRunning> {
    if fake.node_is_running() {
        fake.stop_node().expect("the node stops");
    }
    fake.start_node(storage).expect("the node starts");
    block_on(fake.start_controller(identity(), AttestationTrust::default()))
        .expect("the controller starts")
}

fn start(fake: &FakeControllerEngine) -> Box<dyn ControllerRunning> {
    start_on(fake, Arc::new(MemoryStorage::new()))
}

/// The steps of a device that is not busy with another controller.
fn all_steps() -> impl Iterator<Item = CommissioningStep> {
    CommissioningStep::ALL
        .into_iter()
        .filter(|step| *step != CommissioningStep::WaitingForDevice)
}

/// The steps of a device that is on the network already: none of Bluetooth.
fn network_steps() -> Vec<CommissioningStep> {
    all_steps()
        .filter(|step| !step.is_bluetooth_only())
        .collect()
}

/// A light with a switch cluster on its endpoint.
fn switch_light() -> FakeDeviceConfig {
    let mut config = FakeDeviceConfig::light(3840);
    config.endpoints[1].clusters.push(FakeCluster {
        id: SWITCH,
        attributes: vec![FakeAttribute {
            id: GUARDED,
            value: Value::U8(0),
            writable: true,
            timed: true,
        }],
        commands: Vec::new(),
        events: vec![PRESSED],
    });
    config
}

/// A fake with a running controller and one commissioned light with a switch.
fn world() -> (FakeControllerEngine, Box<dyn ControllerRunning>, FakeDevice) {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(switch_light());
    block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .expect("the light is commissioned");
    drain(&*controller);
    (fake, controller, device)
}

/// Polls `future` once; `None` while it is pending.
fn poll_once<T>(future: &mut Pin<&mut impl Future<Output = T>>) -> Option<T> {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// Every event that is queued right now.
fn drain(controller: &dyn ControllerRunning) -> Vec<ControllerEvent> {
    let mut events = Vec::new();
    loop {
        let mut next = pin!(controller.next_event());
        match poll_once(&mut next) {
            Some(Ok(event)) => events.push(event),
            Some(Err(error)) => panic!("the event stream ended: {error}"),
            None => return events,
        }
    }
}

fn steps(events: &[ControllerEvent]) -> Vec<CommissioningStep> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::CommissioningStep { step, .. } => Some(*step),
            _ => None,
        })
        .collect()
}

fn request(attributes: Vec<AttributePath>, events: Vec<EventPath>, max: u64) -> SubscribeRequest {
    SubscribeRequest {
        attributes,
        events,
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(max),
        event_min: None,
        keep_subscriptions: true,
    }
}

fn subscribe(controller: &dyn ControllerRunning, max: u64) -> SubscriptionId {
    let id = block_on(controller.subscribe(NODE, request(vec![ON_OFF.into()], Vec::new(), max)))
        .expect("the subscription is established");
    drain(controller);
    id
}

/// The `OnOff` values the reports among `events` carry, in order.
fn reported_on_off(events: &[ControllerEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::Report { attributes, .. } => Some(attributes),
            _ => None,
        })
        .flatten()
        .filter(|report| report.path == ON_OFF)
        .filter_map(|report| match report.value() {
            Some(Value::Bool(on)) => Some(*on),
            _ => None,
        })
        .collect()
}

fn losses(events: &[ControllerEvent]) -> Vec<(SubscriptionId, SubscriptionLossCause)> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::SubscriptionLost {
                subscription,
                cause,
                ..
            } => Some((*subscription, *cause)),
            _ => None,
        })
        .collect()
}

/// The event numbers the reports among `events` carry, in order.
fn event_numbers(events: &[ControllerEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::Report { events, .. } => Some(events),
            _ => None,
        })
        .flatten()
        .filter_map(|report| match &report.outcome {
            EventOutcome::Event(record) => Some(record.number),
            EventOutcome::Status(_) => None,
        })
        .collect()
}

#[test]
fn device_side_fake_is_no_controller() {
    let engine: Box<dyn Engine> = Box::new(FakeEngine::new());
    assert!(
        engine.controller().is_none(),
        "an engine that only serves a device node reports that it is no controller"
    );
    assert_eq!(
        FakeControllerEngine::new().controller_capabilities(),
        ControllerCapabilities::unbounded()
    );
}

#[test]
fn clock_starts_at_zero_and_moves_only_when_advanced() {
    let fake = FakeControllerEngine::new();
    assert_eq!(fake.now(), Duration::ZERO);
    fake.advance(Duration::from_millis(1500));
    fake.advance(Duration::from_millis(500));
    assert_eq!(fake.now(), Duration::from_secs(2));
}

#[test]
fn commissioning_without_delay_completes_in_the_call() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    assert!(device.is_commissionable());
    assert!(device.node_ids().is_empty());

    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.qr_text()),
        NODE,
        AttestationPolicy::strict(),
    ));
    let commissioned = poll_once(&mut commissioning)
        .expect("no delay, no waiting")
        .expect("the light is commissioned");
    assert_eq!(commissioned.node, NODE);
    assert_eq!(commissioned.vendor_id, Some(VendorId::new(0xFFF1)));
    assert!(commissioned.findings.is_empty());
    assert_eq!(steps(&drain(&*controller)), network_steps());
    assert!(!device.is_commissionable(), "the window closed");
    assert_eq!(device.node_ids(), vec![NODE]);
    assert_eq!(fake.now(), Duration::ZERO);
}

#[test]
fn commissioning_by_address_skips_discovery_and_checks_the_passcode() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));

    let wrong = block_on(controller.commission(
        PairingTarget::Address {
            address: device.address(),
            passcode: Secret::new(11_111_112),
        },
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(
        matches!(
            wrong,
            Err(Error::CommissioningFailed {
                step: CommissioningStep::EstablishingPase,
                ..
            })
        ),
        "{wrong:?}"
    );
    assert!(device.is_commissionable());
    drain(&*controller);

    block_on(controller.commission(
        PairingTarget::Address {
            address: device.address(),
            passcode: device.passcode(),
        },
        NODE,
        AttestationPolicy::strict(),
    ))
    .expect("the right passcode commissions");
    assert_eq!(
        steps(&drain(&*controller)),
        network_steps()[1..],
        "a device at a known address is not looked for"
    );
}

#[test]
fn step_delay_spreads_commissioning_over_the_clock() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.set_step_delay(Duration::from_secs(2));

    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(poll_once(&mut commissioning).is_none());
    // The device is not known until it is found, so the search itself takes no time and the
    // session setup has begun.
    assert_eq!(
        steps(&drain(&*controller)),
        [
            CommissioningStep::Discovering,
            CommissioningStep::EstablishingPase
        ]
    );

    fake.advance(Duration::from_millis(1999));
    assert!(drain(&*controller).is_empty(), "the step still runs");
    fake.advance(Duration::from_millis(1));
    assert_eq!(
        steps(&drain(&*controller)),
        [CommissioningStep::ReadingDeviceInfo]
    );
    assert!(poll_once(&mut commissioning).is_none());

    // Ten steps take two seconds each; the last ends 20 s after the start.
    fake.advance(Duration::from_millis(17_999));
    assert!(poll_once(&mut commissioning).is_none());
    assert!(
        device.is_commissionable(),
        "not commissioned before the end"
    );
    fake.advance(Duration::from_millis(1));
    poll_once(&mut commissioning)
        .expect("all steps are done")
        .expect("the light is commissioned");
    assert_eq!(
        steps(&drain(&*controller)),
        network_steps()[3..],
        "every later step was reported once"
    );
    assert_eq!(fake.now(), Duration::from_secs(20));
}

#[test]
fn failure_at_a_step_ends_commissioning_there_and_leaves_the_device_commissionable() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.fail_commissioning_at(Some((
        CommissioningStep::InstallingCredentials,
        "the device refused the certificate",
    )));

    let failed = block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert_eq!(
        failed,
        Err(Error::CommissioningFailed {
            node: NODE,
            step: CommissioningStep::InstallingCredentials,
            reason: String::from("the device refused the certificate"),
        })
    );
    assert_eq!(
        steps(&drain(&*controller)).last(),
        Some(&CommissioningStep::InstallingCredentials),
        "no step after the failed one"
    );
    assert!(device.is_commissionable());
    assert!(device.node_ids().is_empty());

    device.fail_commissioning_at(None);
    block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .expect("the device is commissioned once it stops failing");
}

#[test]
fn device_that_vanishes_during_commissioning_fails_the_step() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.set_step_delay(Duration::from_secs(1));
    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(poll_once(&mut commissioning).is_none());
    fake.advance(Duration::from_millis(2500));
    device.go_offline();
    fake.advance(Duration::from_millis(500));
    let failed = poll_once(&mut commissioning).expect("the step ended");
    assert!(
        matches!(
            failed,
            Err(Error::CommissioningFailed {
                step: CommissioningStep::ArmingFailSafe,
                ..
            })
        ),
        "{failed:?}"
    );
    device.go_online();
    assert!(device.is_commissionable());
}

#[test]
fn findings_can_be_changed_and_decide_with_the_policy() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    let expired = AttestationFinding {
        kind: AttestationFindingKind::CertificateExpired,
        detail: String::from("the device certificate expired in 2025"),
    };
    device.set_findings(vec![expired.clone()]);

    let rejected = block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
    ));
    assert_eq!(
        rejected,
        Err(Error::AttestationRejected {
            node: NODE,
            findings: vec![AttestationFindingKind::CertificateExpired],
        })
    );
    let events = drain(&*controller);
    assert!(events.contains(&ControllerEvent::AttestationFindings {
        node: NODE,
        findings: vec![expired.clone()],
    }));
    assert_eq!(
        steps(&events).last(),
        Some(&CommissioningStep::VerifyingAttestation)
    );

    let accepted = block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::accepting([AttestationFindingKind::CertificateExpired]),
    ))
    .expect("the policy accepts the finding");
    assert_eq!(accepted.findings, vec![expired]);
}

#[test]
fn stopping_cancels_a_commissioning_in_progress() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.set_step_delay(Duration::from_secs(1));
    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(poll_once(&mut commissioning).is_none());
    block_on(controller.stop()).unwrap();
    assert_eq!(
        poll_once(&mut commissioning),
        Some(Err(Error::CommissioningCancelled(NODE)))
    );
    assert!(device.is_commissionable());
}

#[test]
fn handle_of_an_earlier_start_is_not_running() {
    let fake = FakeControllerEngine::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let first = start_on(&fake, Arc::clone(&storage));
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    block_on(first.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .unwrap();
    block_on(first.stop()).unwrap();
    assert!(!fake.is_running());

    let second = start_on(&fake, storage);
    assert!(fake.is_running());
    assert_eq!(block_on(first.fabric()), Err(Error::NotRunning));
    assert_eq!(block_on(first.next_event()), Err(Error::NotRunning));
    assert_eq!(block_on(first.stop()), Err(Error::NotRunning));
    // The devices outlive the controller: the same fabric finds its node again.
    let reports = block_on(second.read(NODE, vec![ON_OFF.into()])).expect("the node answers");
    assert_eq!(reports[0].value(), Some(&Value::Bool(false)));

    block_on(second.stop()).unwrap();
    let other_fabric = start(&fake);
    assert_eq!(
        block_on(other_fabric.read(NODE, vec![ON_OFF.into()])),
        Err(Error::NodeUnreachable(NODE)),
        "another fabric does not have the node"
    );
}

/// The fake's controller lives on the fake's stand-in for a node: no node, no controller; a
/// node runs once; and a node that stops ends its controller with the stop event.
#[test]
fn controller_needs_the_node_and_stops_with_it() {
    let fake = FakeControllerEngine::new();
    assert!(!fake.node_is_running());
    assert!(matches!(
        block_on(fake.start_controller(identity(), AttestationTrust::default())),
        Err(Error::NotRunning)
    ));
    assert_eq!(fake.stop_node(), Err(Error::NotRunning));

    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    fake.start_node(Arc::clone(&storage)).unwrap();
    assert_eq!(fake.start_node(storage), Err(Error::AlreadyRunning));
    let controller =
        block_on(fake.start_controller(identity(), AttestationTrust::default())).unwrap();
    assert!(fake.is_running());

    fake.stop_node().unwrap();
    assert!(!fake.is_running());
    assert_eq!(
        block_on(controller.next_event()),
        Ok(ControllerEvent::Stopped(
            matter_rs_engine::StopReason::Requested
        ))
    );
    assert_eq!(block_on(controller.next_event()), Err(Error::NotRunning));
    assert_eq!(block_on(controller.fabric()), Err(Error::NotRunning));
}

#[test]
fn corrupt_stored_fabric_is_an_error_not_a_new_fabric() {
    let fake = FakeControllerEngine::new();
    let storage = Arc::new(MemoryStorage::new());
    storage.store("engine/controller/fabric", b"junk").unwrap();
    fake.start_node(Arc::clone(&storage) as Arc<dyn Storage>)
        .expect("the node starts");
    let started = block_on(fake.start_controller(identity(), AttestationTrust::default()));
    assert!(matches!(started, Err(Error::Engine(_))));
    assert_eq!(
        storage.load("engine/controller/fabric").unwrap(),
        Some(b"junk".to_vec()),
        "the stored record is left for the operator"
    );
}

#[test]
fn response_delay_holds_a_request_until_the_clock_moved() {
    let (fake, controller, device) = world();
    device.set_response_delay(Duration::from_secs(3));

    let mut read = pin!(controller.read(NODE, vec![ON_OFF.into()]));
    assert!(poll_once(&mut read).is_none());
    fake.advance(Duration::from_millis(2999));
    assert!(poll_once(&mut read).is_none());
    // The answer is the device's state when it answers, not when it was asked.
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    fake.advance(Duration::from_millis(1));
    let reports = poll_once(&mut read)
        .expect("the delay is over")
        .expect("the read succeeds");
    assert_eq!(reports[0].value(), Some(&Value::Bool(true)));

    let mut invoke = pin!(controller.invoke(
        NODE,
        CommandPath::new(light::ENDPOINT, light::ON_OFF, light::OFF),
        Value::Null,
        None,
    ));
    assert!(poll_once(&mut invoke).is_none());
    device.go_offline();
    fake.advance(Duration::from_secs(3));
    assert_eq!(
        poll_once(&mut invoke),
        Some(Err(Error::NodeUnreachable(NODE))),
        "a device that vanished before it answered is unreachable"
    );
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(true)));
}

#[test]
fn invocations_are_recorded_with_fields_and_timing() {
    let (_fake, controller, device) = world();
    let toggle = CommandPath::new(light::ENDPOINT, light::ON_OFF, light::TOGGLE);
    for timed in [None, Some(Duration::from_secs(1))] {
        let result = block_on(controller.invoke(NODE, toggle, Value::U8(7), timed)).unwrap();
        assert_eq!(result, InvokeResult::Status(PeerStatus::SUCCESS));
    }
    assert_eq!(
        device.read(ON_OFF),
        Some(Value::Bool(false)),
        "toggled twice"
    );
    // A command that does not reach the device's logic is not recorded.
    block_on(controller.invoke(
        NODE,
        CommandPath::new(light::ENDPOINT, light::ON_OFF, CommandId::new(0x3F)),
        Value::Null,
        None,
    ))
    .unwrap();
    assert_eq!(
        device.invocations(),
        vec![
            FakeInvocation {
                path: toggle,
                fields: Value::U8(7),
                timed: None,
            },
            FakeInvocation {
                path: toggle,
                fields: Value::U8(7),
                timed: Some(Duration::from_secs(1)),
            },
        ]
    );
}

#[test]
fn command_can_answer_with_a_response_command() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let cluster = ClusterId::new(0xFFF1_FC01);
    let mut config = FakeDeviceConfig::new(1);
    config.endpoints.push(FakeEndpoint {
        id: EndpointId::new(1),
        clusters: vec![FakeCluster {
            id: cluster,
            attributes: Vec::new(),
            commands: vec![FakeCommand {
                id: CommandId::new(0),
                timed: false,
                effects: Vec::new(),
                answer: InvokeResult::Response {
                    command: CommandId::new(1),
                    fields: Value::Struct(vec![(0, Value::U16(42))]),
                },
            }],
            events: Vec::new(),
        }],
    });
    let device = fake.add_device(config);
    block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .unwrap();
    let result = block_on(controller.invoke(
        NODE,
        CommandPath::new(EndpointId::new(1), cluster, CommandId::new(0)),
        Value::Null,
        None,
    ))
    .unwrap();
    assert_eq!(
        result,
        InvokeResult::Response {
            command: CommandId::new(1),
            fields: Value::Struct(vec![(0, Value::U16(42))]),
        }
    );
}

#[test]
fn writes_honour_timed_attributes_and_data_versions() {
    let (_fake, controller, device) = world();
    let guarded = ConcreteAttributePath::new(light::ENDPOINT, SWITCH, GUARDED);
    let write = |value: u8, data_version: Option<u32>, timed: Option<Duration>| {
        block_on(controller.write(
            NODE,
            vec![AttributeWrite {
                path: guarded,
                value: Value::U8(value),
                data_version,
            }],
            timed,
        ))
        .expect("the write reaches the device")[0]
            .status
    };
    let timed = Some(Duration::from_secs(1));

    assert_eq!(write(1, None, None), Status::NeedsTimedInteraction);
    assert_eq!(device.read(guarded), Some(Value::U8(0)));
    assert_eq!(write(1, None, timed), Status::Success);
    assert_eq!(device.read(guarded), Some(Value::U8(1)));

    let reports = block_on(controller.read(NODE, vec![guarded.into()])).unwrap();
    let AttributeOutcome::Value { data_version, .. } = reports[0].outcome else {
        panic!("the attribute has a value");
    };
    assert_eq!(
        write(2, Some(data_version.wrapping_sub(1)), timed),
        Status::DataVersionMismatch
    );
    assert_eq!(device.read(guarded), Some(Value::U8(1)));
    assert_eq!(write(2, Some(data_version), timed), Status::Success);
    assert_eq!(device.read(guarded), Some(Value::U8(2)));
}

#[test]
fn scheduled_reports_arrive_on_the_clock() {
    let (fake, controller, device) = world();
    subscribe(&*controller, 60);
    device
        .schedule_reports(
            ON_OFF,
            Duration::from_secs(10),
            vec![Value::Bool(true), Value::Bool(false)],
        )
        .unwrap();

    fake.advance(Duration::from_millis(9999));
    assert!(drain(&*controller).is_empty(), "nothing is due yet");
    fake.advance(Duration::from_millis(1));
    assert_eq!(reported_on_off(&drain(&*controller)), [true]);
    fake.advance(Duration::from_secs(35));
    assert_eq!(
        reported_on_off(&drain(&*controller)),
        [false, true, false],
        "one report per period, the values in turn"
    );

    device.clear_schedules();
    fake.advance(Duration::from_secs(100));
    assert!(drain(&*controller).is_empty());

    assert!(matches!(
        device.schedule_reports(ON_OFF, Duration::ZERO, vec![Value::Bool(true)]),
        Err(Error::InvalidRequest { .. })
    ));
    assert!(matches!(
        device.schedule_reports(ON_OFF, Duration::from_secs(1), Vec::new()),
        Err(Error::InvalidRequest { .. })
    ));
    let missing = ConcreteAttributePath::new(light::ENDPOINT, light::ON_OFF, GUARDED);
    assert!(matches!(
        device.schedule_reports(missing, Duration::from_secs(1), vec![Value::Null]),
        Err(Error::UnknownAttribute { .. })
    ));
}

#[test]
fn changes_while_off_the_network_are_reported_once_on_return() {
    let (fake, controller, device) = world();
    let subscription = subscribe(&*controller, 60);
    device.go_offline();
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    device.set_attribute(ON_OFF, Value::Bool(false)).unwrap();
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    fake.advance(Duration::from_secs(30));
    assert!(drain(&*controller).is_empty(), "nothing gets through");

    device.go_online();
    let events = drain(&*controller);
    assert_eq!(
        reported_on_off(&events),
        [true],
        "one report with the value the device has now"
    );
    assert!(events.contains(&ControllerEvent::NodeAnnounced { node: NODE }));
    assert!(losses(&events).is_empty());
    assert_eq!(fake.subscription_count(), 1);
    block_on(controller.unsubscribe(subscription)).unwrap();
}

#[test]
fn liveness_fires_at_max_interval_plus_allowance_and_not_before() {
    let (fake, controller, device) = world();
    let subscription = subscribe(&*controller, 10);

    // On the network the device keeps the subscription alive without visible reports.
    fake.advance(Duration::from_secs(25));
    assert!(drain(&*controller).is_empty());

    // It vanishes at 25 s. Its last keep-alive was at 20 s, so the subscription is dead at
    // 20 s + 10 s + the allowance.
    device.go_offline();
    let deadline = Duration::from_secs(30) + LIVENESS_ALLOWANCE;
    fake.advance(deadline - fake.now() - Duration::from_millis(1));
    assert!(drain(&*controller).is_empty(), "not before the deadline");
    fake.advance(Duration::from_millis(1));
    assert_eq!(
        losses(&drain(&*controller)),
        [(subscription, SubscriptionLossCause::LivenessTimeout)]
    );
    assert_eq!(fake.subscription_count(), 0);
    fake.advance(Duration::from_secs(100));
    assert!(drain(&*controller).is_empty(), "lost once");
    assert_eq!(
        block_on(controller.unsubscribe(subscription)),
        Err(Error::UnknownSubscription(subscription))
    );
}

#[test]
fn device_back_before_the_deadline_keeps_the_subscription() {
    let (fake, controller, device) = world();
    subscribe(&*controller, 10);
    device.go_offline();
    fake.advance(Duration::from_secs(10) + LIVENESS_ALLOWANCE - Duration::from_millis(1));
    device.go_online();
    fake.advance(Duration::from_secs(1000));
    assert!(losses(&drain(&*controller)).is_empty());
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    assert_eq!(reported_on_off(&drain(&*controller)), [true]);
}

#[test]
fn restart_announces_the_device_and_loses_its_subscriptions_by_liveness() {
    let (fake, controller, device) = world();
    let subscription = subscribe(&*controller, 10);
    assert_eq!(device.subscription_count(), 1);
    fake.advance(Duration::from_secs(3));

    device.restart();
    assert_eq!(
        drain(&*controller),
        [ControllerEvent::NodeAnnounced { node: NODE }]
    );
    assert_eq!(device.subscription_count(), 0, "the device forgot it");
    assert_eq!(
        fake.subscription_count(),
        1,
        "the controller has not noticed"
    );

    // The restarted device does not report on the forgotten subscription.
    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    assert!(drain(&*controller).is_empty());

    // The last report was the priming at 0 s.
    fake.advance(Duration::from_secs(10) + LIVENESS_ALLOWANCE - Duration::from_secs(3));
    assert_eq!(
        losses(&drain(&*controller)),
        [(subscription, SubscriptionLossCause::LivenessTimeout)]
    );

    // A new subscription primes with the value the device has now.
    block_on(controller.subscribe(NODE, request(vec![ON_OFF.into()], Vec::new(), 10))).unwrap();
    assert_eq!(reported_on_off(&drain(&*controller)), [true]);
}

#[test]
fn dropped_sessions_and_ended_subscriptions_are_lost_at_once_with_their_cause() {
    let (_fake, controller, device) = world();
    let first = subscribe(&*controller, 10);
    device.drop_sessions();
    assert_eq!(
        losses(&drain(&*controller)),
        [(first, SubscriptionLossCause::SessionLost)]
    );
    // The next request sets up a new session.
    let second = subscribe(&*controller, 10);
    assert_ne!(second, first, "ids are not reused");
    device.end_subscriptions(Status::Busy.into());
    assert_eq!(
        losses(&drain(&*controller)),
        [(second, SubscriptionLossCause::Peer(Status::Busy.into()))]
    );
}

/// Another administrator removes the controller's fabric while the fabric table has room:
/// the subscription is lost, the loss and the return are reported, and the device answers.
#[test]
fn removed_fabric_is_reported_and_installed_again_at_once() {
    let (fake, controller, _device) = world();
    let subscription = subscribe(&*controller, 60);
    drain(&*controller);

    fake.remove_controller_fabric();

    assert!(!fake.fabric_is_missing());
    assert_eq!(
        drain(&*controller),
        [
            ControllerEvent::SubscriptionLost {
                subscription,
                node: NODE,
                cause: SubscriptionLossCause::SessionLost,
            },
            ControllerEvent::FabricLost,
            ControllerEvent::FabricRestored,
        ]
    );
    block_on(controller.read(NODE, vec![ON_OFF.into()])).expect("the device answers");
}

/// With a full fabric table the fabric stays missing: that is said once, every request to a
/// node and every commissioning fails with the reason, and the fabric comes back as soon as
/// the table has room. A fabric that is missing cannot be removed again.
#[test]
fn full_fabric_table_keeps_the_fabric_missing_until_there_is_room() {
    let (fake, controller, _device) = world();
    let subscription = subscribe(&*controller, 60);
    drain(&*controller);
    fake.set_fabric_table_full(true);
    assert_eq!(drain(&*controller), [], "nothing is missing yet");

    fake.remove_controller_fabric();
    fake.remove_controller_fabric();

    assert!(fake.fabric_is_missing());
    assert_eq!(
        drain(&*controller),
        [
            ControllerEvent::SubscriptionLost {
                subscription,
                node: NODE,
                cause: SubscriptionLossCause::SessionLost,
            },
            ControllerEvent::FabricLost,
            ControllerEvent::FabricRestoreFailed {
                error: Error::CapacityExceeded { what: "fabrics" },
            },
        ]
    );
    assert_eq!(
        block_on(controller.read(NODE, vec![ON_OFF.into()])),
        Err(Error::FabricMissing)
    );
    assert_eq!(
        block_on(controller.subscribe(NODE, request(vec![ON_OFF.into()], Vec::new(), 60))),
        Err(Error::FabricMissing)
    );
    let other = fake.add_device(FakeDeviceConfig::light(3841));
    assert_eq!(
        block_on(controller.commission(
            PairingTarget::Code(other.manual_code()),
            NodeId::new(0x12),
            AttestationPolicy::strict(),
        )),
        Err(Error::FabricMissing)
    );
    assert!(other.is_commissionable());
    // Still full: nothing more is said.
    fake.set_fabric_table_full(true);
    assert_eq!(drain(&*controller), []);

    fake.set_fabric_table_full(false);

    assert!(!fake.fabric_is_missing());
    assert_eq!(drain(&*controller), [ControllerEvent::FabricRestored]);
    subscribe(&*controller, 60);
}

/// A commissioning in progress ends with the fabric and leaves its device commissionable.
#[test]
fn removed_fabric_ends_a_commissioning_in_progress() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.set_step_delay(Duration::from_secs(1));
    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(poll_once(&mut commissioning).is_none());

    fake.remove_controller_fabric();

    assert_eq!(
        poll_once(&mut commissioning),
        Some(Err(Error::FabricMissing))
    );
    assert!(device.is_commissionable());
    assert_eq!(device.node_ids(), Vec::<NodeId>::new());
    let events = drain(&*controller);
    assert!(
        events.ends_with(&[ControllerEvent::FabricLost, ControllerEvent::FabricRestored]),
        "{events:?}"
    );
    device.set_step_delay(Duration::ZERO);
    block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .expect("the device is commissioned once the fabric is back");
}

#[test]
fn endpoints_come_and_go_without_a_report_of_their_own() {
    let (_fake, controller, device) = world();
    let everything =
        block_on(controller.subscribe(NODE, request(vec![AttributePath::ALL], Vec::new(), 10)))
            .expect("the subscription is established");
    drain(&*controller);
    let level = ConcreteAttributePath::new(
        EndpointId::new(7),
        ClusterId::new(0x0008),
        AttributeId::new(0),
    );

    device.add_endpoint(FakeEndpoint {
        id: level.endpoint,
        clusters: vec![FakeCluster {
            id: level.cluster,
            attributes: vec![FakeAttribute::read_only(level.attribute, Value::U8(9))],
            commands: Vec::new(),
            events: Vec::new(),
        }],
    });
    assert!(
        drain(&*controller).is_empty(),
        "a new endpoint is reported by the lists that name it, which the test changes"
    );
    assert_eq!(device.read(level), Some(Value::U8(9)));
    let read = block_on(controller.read(NODE, vec![level.into()])).expect("the device answers");
    assert_eq!(read[0].value(), Some(&Value::U8(9)));
    // Once it is there, its changes are reported to a subscription that covers it.
    device.set_attribute(level, Value::U8(10)).unwrap();
    assert!(matches!(
        drain(&*controller).as_slice(),
        [ControllerEvent::Report { subscription, attributes, .. }]
            if *subscription == everything && attributes[0].path == level
    ));

    device.remove_endpoint(level.endpoint);
    assert!(drain(&*controller).is_empty());
    assert_eq!(device.read(level), None);
    let read = block_on(controller.read(NODE, vec![level.into()])).expect("the device answers");
    assert_eq!(
        read[0].outcome,
        AttributeOutcome::Status(Status::UnsupportedEndpoint.into())
    );
    assert!(matches!(
        device.set_attribute(level, Value::U8(1)),
        Err(Error::UnknownAttribute { .. })
    ));
}

#[test]
fn a_device_can_refuse_to_be_decommissioned() {
    let (_fake, controller, device) = world();
    device.refuse_decommission(Some(Status::Busy.into()));
    assert_eq!(
        block_on(controller.decommission(NODE)),
        Err(Error::InteractionRefused {
            node: NODE,
            status: Status::Busy.into(),
        })
    );
    assert_eq!(device.node_ids(), [NODE], "the device keeps the fabric");
    device.refuse_decommission(None);
    block_on(controller.decommission(NODE)).expect("the device complies again");
    assert!(device.node_ids().is_empty());
}

#[test]
fn subscribing_without_keeping_drops_the_earlier_subscription_on_the_device() {
    let (fake, controller, device) = world();
    let first = subscribe(&*controller, 10);
    let mut replacing = request(vec![ON_OFF.into()], Vec::new(), 10);
    replacing.keep_subscriptions = false;
    let second = block_on(controller.subscribe(NODE, replacing)).unwrap();
    drain(&*controller);
    assert_eq!(device.subscription_count(), 1);

    device.set_attribute(ON_OFF, Value::Bool(true)).unwrap();
    let events = drain(&*controller);
    assert_eq!(
        events.len(),
        1,
        "only the new subscription reports: {events:?}"
    );
    assert!(matches!(
        events[0],
        ControllerEvent::Report { subscription, .. } if subscription == second
    ));
    fake.advance(Duration::from_secs(10) + LIVENESS_ALLOWANCE);
    assert_eq!(
        losses(&drain(&*controller)),
        [(first, SubscriptionLossCause::LivenessTimeout)]
    );
}

#[test]
fn device_decides_the_maximum_interval() {
    let (_fake, controller, device) = world();
    device.set_max_interval(Some(Duration::from_secs(3600)));
    let id =
        block_on(controller.subscribe(NODE, request(vec![ON_OFF.into()], Vec::new(), 10))).unwrap();
    assert!(
        drain(&*controller).contains(&ControllerEvent::SubscriptionEstablished {
            subscription: id,
            node: NODE,
            max_interval: Duration::from_secs(3600),
        })
    );
}

#[test]
fn events_are_numbered_reported_and_not_repeated_past_the_watermark() {
    let (fake, controller, device) = world();
    fake.advance(Duration::from_secs(7));
    let first = device
        .emit_event(PRESS, EventPriority::Info, Value::U8(1))
        .unwrap();
    assert_eq!(first, 1);

    // The subscription primes with the event that is already logged.
    let subscription =
        block_on(controller.subscribe(NODE, request(Vec::new(), vec![EventPath::ALL], 10)))
            .unwrap();
    let primed = drain(&*controller);
    assert_eq!(event_numbers(&primed), [1]);
    let ControllerEvent::Report { events, .. } = &primed[0] else {
        panic!("the first event is the primed report");
    };
    assert_eq!(events[0].path, PRESS);
    let EventOutcome::Event(record) = &events[0].outcome else {
        panic!("an event record");
    };
    assert_eq!(record.priority, EventPriority::Info);
    assert_eq!(record.timestamp, EventTimestamp::System(7000));
    assert_eq!(record.payload, Value::U8(1));

    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(2))
        .unwrap();
    assert_eq!(event_numbers(&drain(&*controller)), [2]);

    // Events while off the network are delivered on return, in order, once.
    device.go_offline();
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(3))
        .unwrap();
    device
        .emit_event(PRESS, EventPriority::Info, Value::U8(4))
        .unwrap();
    assert!(drain(&*controller).is_empty());
    device.go_online();
    assert_eq!(event_numbers(&drain(&*controller)), [3, 4]);

    // Subscribing again from the watermark repeats nothing.
    block_on(controller.unsubscribe(subscription)).unwrap();
    let mut from_watermark = request(Vec::new(), vec![EventPath::ALL], 10);
    from_watermark.event_min = Some(5);
    block_on(controller.subscribe(NODE, from_watermark.clone())).unwrap();
    assert!(event_numbers(&drain(&*controller)).is_empty());
    from_watermark.event_min = Some(3);
    block_on(controller.subscribe(NODE, from_watermark)).unwrap();
    assert_eq!(event_numbers(&drain(&*controller)), [3, 4]);

    // A restart empties the log; the numbers go on.
    device.restart();
    assert_eq!(
        device
            .emit_event(PRESS, EventPriority::Critical, Value::Null)
            .unwrap(),
        5
    );
    let unknown = ConcreteEventPath {
        event: EventId::new(0x7F),
        ..PRESS
    };
    assert!(matches!(
        device.emit_event(unknown, EventPriority::Info, Value::Null),
        Err(Error::UnknownEvent { .. })
    ));
}

#[test]
fn node_limit_refuses_one_device_too_many() {
    let fake = FakeControllerEngine::with_capabilities(ControllerCapabilities {
        max_nodes: Some(1),
        ..ControllerCapabilities::unbounded()
    });
    let controller = start(&fake);
    let first = fake.add_device(FakeDeviceConfig::light(1));
    let second = fake.add_device(FakeDeviceConfig::light(2));
    block_on(controller.commission(
        PairingTarget::Code(first.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .unwrap();
    assert_eq!(
        block_on(controller.commission(
            PairingTarget::Code(second.manual_code()),
            NodeId::new(0x12),
            AttestationPolicy::strict(),
        )),
        Err(Error::CapacityExceeded { what: "nodes" })
    );
    assert!(second.is_commissionable());

    // A decommissioned device makes room, and is commissionable again.
    block_on(controller.decommission(NODE)).unwrap();
    assert!(first.is_commissionable());
    block_on(controller.commission(
        PairingTarget::Code(second.manual_code()),
        NodeId::new(0x12),
        AttestationPolicy::strict(),
    ))
    .expect("there is room again");
}

#[test]
fn closed_window_hides_the_device_from_discovery_and_commissioning() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::light(3840));
    device.close_window();
    let everything = CommissionableFilter::default();
    let found = block_on(controller.discover(everything, Duration::from_secs(1))).unwrap();
    assert!(found.is_empty());
    let failed = block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(
        matches!(
            failed,
            Err(Error::CommissioningFailed {
                step: CommissioningStep::Discovering,
                ..
            })
        ),
        "{failed:?}"
    );
    device.open_window();
    let found = block_on(controller.discover(everything, Duration::from_secs(1))).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].addresses, vec![device.address()]);
    assert_eq!(found[0].discriminator, 3840);
}

#[test]
fn debug_output_of_the_fake_shows_no_pairing_secret() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let mut config = FakeDeviceConfig::light(3840);
    config.passcode = Secret::new(34_567_890);
    let device = fake.add_device(config.clone());
    device.set_step_delay(Duration::from_secs(1));
    // A commissioning in progress keeps its pairing target in the fake's state.
    let mut commissioning = pin!(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(poll_once(&mut commissioning).is_none());

    let output = format!("{fake:?} {device:?} {config:?} {:?}", drain(&*controller));
    for secret in [
        device.manual_code().expose().as_str(),
        device.qr_text().expose().as_str(),
        "34567890",
        "34_567_890",
    ] {
        assert!(
            !output.contains(secret),
            "Debug output shows the pairing secret {secret}"
        );
    }
    assert!(output.contains("[REDACTED]"));
}

#[test]
fn enhanced_window_has_its_own_codes_and_closes_when_its_time_is_up() {
    let (fake, controller, device) = world();
    assert_eq!(device.window(), None);
    let window =
        block_on(controller.open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT)).expect("opened");
    assert_eq!(device.window(), Some(Window::Enhanced));
    // The device's own codes are for its basic window and do not open this one.
    assert!(!device.answers_to(&PairingTarget::Code(device.manual_code())));
    assert!(!device.answers_to(&PairingTarget::Address {
        address: device.address(),
        passcode: device.passcode(),
    }));
    assert!(device.answers_to(&PairingTarget::Code(window.manual_code.clone())));
    assert!(device.answers_to(&PairingTarget::Code(window.qr_text.clone())));
    let found =
        block_on(controller.discover(CommissionableFilter::default(), Duration::from_secs(1)))
            .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].window, Window::Enhanced);
    assert_eq!(found[0].discriminator, window.discriminator);

    fake.advance(MIN_WINDOW_TIMEOUT - Duration::from_secs(1));
    assert_eq!(device.window(), Some(Window::Enhanced));
    fake.advance(Duration::from_secs(1));
    assert_eq!(device.window(), None, "the window closed by itself");
    assert!(!device.answers_to(&PairingTarget::Code(window.manual_code.clone())));
    assert_eq!(
        block_on(controller.close_commissioning_window(NODE)),
        Err(Error::NoWindowOpen(NODE))
    );

    // The codes of a window that was closed open no later one.
    let later =
        block_on(controller.open_commissioning_window(NODE, MAX_WINDOW_TIMEOUT)).expect("opened");
    assert_ne!(later.manual_code, window.manual_code);
    assert!(!device.answers_to(&PairingTarget::Code(window.manual_code)));
    block_on(controller.close_commissioning_window(NODE)).expect("closed");
    assert_eq!(device.window(), None);
}

#[test]
fn device_refuses_a_window_with_its_status_and_waits_for_its_delay() {
    let (fake, controller, device) = world();
    device.refuse_window(Some(Status::Failure.into()));
    assert_eq!(
        block_on(controller.open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT)),
        Err(Error::InteractionRefused {
            node: NODE,
            status: Status::Failure.into(),
        })
    );
    assert_eq!(device.window(), None);
    device.refuse_window(None);

    device.set_response_delay(Duration::from_secs(2));
    let mut opening = pin!(controller.open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT));
    assert!(poll_once(&mut opening).is_none());
    assert_eq!(
        device.window(),
        None,
        "nothing happens before the device answers"
    );
    fake.advance(Duration::from_secs(2));
    assert!(poll_once(&mut opening).expect("answered").is_ok());
    assert_eq!(device.window(), Some(Window::Enhanced));

    device.go_offline();
    assert_eq!(
        block_on(controller.open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT)),
        Err(Error::NodeUnreachable(NODE))
    );
    assert_eq!(
        block_on(controller.fabrics(NODE)),
        Err(Error::NodeUnreachable(NODE))
    );
}

#[test]
fn fabrics_of_other_administrators_are_listed_and_removed_by_index() {
    let (_fake, controller, device) = world();
    let window = device.open_enhanced_window(MIN_WINDOW_TIMEOUT);
    assert!(device.answers_to(&PairingTarget::Code(window.qr_text)));
    let theirs = device.add_fabric(VendorId::new(0x1349), 0xABCD, NodeId::new(9), "Home");
    assert_eq!(device.window(), None, "a commissioning closes the window");
    assert_eq!(device.fabric_indices(), vec![FabricIndex::new(1), theirs]);

    let fabrics = block_on(controller.fabrics(NODE)).expect("listed");
    assert_eq!(fabrics.len(), 2);
    assert!(fabrics[0].ours);
    assert_eq!(fabrics[0].node_id, Some(NODE));
    assert_eq!(
        fabrics[0].label.as_deref(),
        Some(""),
        "a commissioning gives the fabric no label"
    );
    assert!(!fabrics[1].ours);
    assert_eq!(fabrics[1].index, theirs);
    assert_eq!(fabrics[1].vendor_id, Some(VendorId::new(0x1349)));
    assert_eq!(fabrics[1].fabric_id, Some(0xABCD));
    assert_eq!(fabrics[1].label.as_deref(), Some("Home"));

    assert_eq!(
        block_on(controller.remove_fabric(NODE, FabricIndex::new(1))),
        Err(Error::OwnFabric(NODE))
    );
    block_on(controller.remove_fabric(NODE, theirs)).expect("removed");
    assert_eq!(
        block_on(controller.remove_fabric(NODE, theirs)),
        Err(Error::UnknownFabric(theirs))
    );
    // The index is not handed out again.
    let next = device.add_fabric(VendorId::new(0x1349), 0xABCD, NodeId::new(9), "Home");
    assert_ne!(next, theirs);
}

#[test]
fn debug_output_of_the_fake_shows_no_window_code() {
    let (fake, controller, device) = world();
    let window =
        block_on(controller.open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT)).expect("opened");
    let output = format!("{fake:?} {device:?} {window:?}");
    for secret in [
        window.manual_code.expose().as_str(),
        window.qr_text.expose().as_str(),
    ] {
        assert!(
            !output.contains(secret),
            "Debug output shows a code of the window"
        );
    }
}

fn wifi() -> NetworkCredentials {
    NetworkCredentials::wifi("attic", "correct horse battery")
}

/// A light in radio range that joins a network of `network`, or has a cable.
fn bluetooth_light(fake: &FakeControllerEngine, network: Option<NetworkKind>) -> FakeDevice {
    fake.add_device(FakeDeviceConfig::light(3840).reached(FakeReach::Bluetooth { network }))
}

#[test]
fn a_device_in_radio_range_joins_the_network_it_is_given() {
    let fake = FakeControllerEngine::new();
    fake.accept_network(wifi());
    let controller = start(&fake);
    let device = bluetooth_light(&fake, Some(NetworkKind::Wifi));
    assert!(!device.is_on_network(), "it has no network yet");
    assert!(fake.bluetooth_is_idle());

    // On the network it is not seen, and not found.
    let seen = |search| {
        block_on(controller.discover_over(
            CommissionableFilter::default(),
            Duration::from_secs(1),
            search,
        ))
        .expect("the discovery succeeds")
    };
    assert!(seen(SearchOver::Network).is_empty());
    let over_bluetooth = seen(SearchOver::Bluetooth);
    assert_eq!(over_bluetooth.len(), 1);
    assert_eq!(over_bluetooth[0].medium, Medium::Bluetooth);
    assert!(over_bluetooth[0].addresses.is_empty());
    assert_eq!(seen(SearchOver::Both), over_bluetooth);
    let on_network = block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ));
    assert!(
        matches!(
            on_network,
            Err(Error::CommissioningFailed {
                step: CommissioningStep::Discovering,
                ..
            })
        ),
        "{on_network:?}"
    );
    drain(&*controller);

    block_on(
        controller.commission_with(
            PairingTarget::Code(device.manual_code()),
            NODE,
            AttestationPolicy::strict(),
            CommissioningOptions::new()
                .over(SearchOver::Both)
                .with_network(wifi()),
        ),
    )
    .expect("the light is commissioned over Bluetooth");
    assert_eq!(steps(&drain(&*controller)), all_steps().collect::<Vec<_>>());
    assert!(device.is_on_network());
    assert!(fake.bluetooth_is_idle());
    assert!(
        seen(SearchOver::Both).is_empty(),
        "a commissioned device advertises no more"
    );
}

#[test]
fn a_device_with_a_cable_takes_no_network_over_bluetooth() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = bluetooth_light(&fake, None);
    assert!(device.is_on_network(), "the cable is in");

    block_on(
        controller.commission_with(
            PairingTarget::Code(device.manual_code()),
            NODE,
            AttestationPolicy::strict(),
            CommissioningOptions::new()
                .over(SearchOver::Bluetooth)
                .with_network(wifi()),
        ),
    )
    .expect("the light is commissioned over Bluetooth");
    let expected: Vec<_> = all_steps()
        .filter(|step| !step.is_network_setup())
        .collect();
    assert_eq!(steps(&drain(&*controller)), expected);
}

#[test]
fn the_radio_is_busy_while_a_commissioning_uses_it_and_a_cancel_leaves_the_network() {
    let fake = FakeControllerEngine::new();
    fake.accept_network(wifi());
    let controller = start(&fake);
    let device = bluetooth_light(&fake, Some(NetworkKind::Wifi));
    device.set_step_delay(Duration::from_secs(1));
    let options = CommissioningOptions::new()
        .over(SearchOver::Bluetooth)
        .with_network(wifi());

    let mut commissioning = pin!(controller.commission_with(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
        options,
    ));
    assert!(poll_once(&mut commissioning).is_none());
    assert!(!fake.bluetooth_is_idle());
    // Up to the search for the device under its new identity: it has joined the network.
    while !steps(&drain(&*controller)).contains(&CommissioningStep::FindingOperational) {
        fake.advance(Duration::from_secs(1));
        assert!(poll_once(&mut commissioning).is_none());
    }
    assert!(device.is_on_network());

    block_on(controller.cancel_commissioning(NODE)).expect("it is cancelled");
    assert_eq!(
        poll_once(&mut commissioning),
        Some(Err(Error::CommissioningCancelled(NODE)))
    );
    assert!(!device.is_on_network(), "the device rolled back");
    assert!(device.is_commissionable());
    assert!(fake.bluetooth_is_idle());
}

#[test]
fn the_fake_without_a_radio_says_so() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    assert_eq!(block_on(controller.bluetooth()), Ok(BluetoothState::Ready));
    let unavailable = BluetoothState::Unavailable(BluetoothFault::AccessDenied);
    fake.set_bluetooth(unavailable);
    assert_eq!(block_on(controller.bluetooth()), Ok(unavailable));
    let device = bluetooth_light(&fake, None);
    assert_eq!(
        block_on(controller.commission_with(
            PairingTarget::Code(device.manual_code()),
            NODE,
            AttestationPolicy::strict(),
            CommissioningOptions::new().over(SearchOver::Bluetooth),
        )),
        Err(Error::BluetoothUnavailable(BluetoothFault::AccessDenied))
    );
    assert!(drain(&*controller).is_empty(), "no step was reported");
}

#[test]
fn requests_that_no_device_could_take_are_refused() {
    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = bluetooth_light(&fake, Some(NetworkKind::Wifi));
    let commission = |target, options| {
        block_on(controller.commission_with(target, NODE, AttestationPolicy::strict(), options))
    };
    let code = || PairingTarget::Code(device.manual_code());
    let bluetooth = || CommissioningOptions::new().over(SearchOver::Bluetooth);

    for network in [
        NetworkCredentials::wifi("", "password"),
        NetworkCredentials::wifi("s".repeat(33), "password"),
        NetworkCredentials::wifi("attic", "p".repeat(65)),
        NetworkCredentials::thread(Vec::new()),
        NetworkCredentials::thread(vec![0; 255]),
    ] {
        let refused = commission(code(), bluetooth().with_network(network));
        assert!(
            matches!(refused, Err(Error::InvalidRequest { .. })),
            "{refused:?}"
        );
    }
    let at_address = commission(
        PairingTarget::Address {
            address: device.address(),
            passcode: device.passcode(),
        },
        bluetooth(),
    );
    assert!(
        matches!(at_address, Err(Error::InvalidRequest { .. })),
        "{at_address:?}"
    );
    assert!(drain(&*controller).is_empty(), "no step was reported");
}

#[test]
fn debug_output_of_the_fake_shows_no_network_secret() {
    let fake = FakeControllerEngine::new();
    let dataset = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42, 0x17];
    fake.accept_network(wifi());
    fake.accept_network(NetworkCredentials::thread(dataset.clone()));
    let controller = start(&fake);
    let device = bluetooth_light(&fake, Some(NetworkKind::Wifi));
    device.set_step_delay(Duration::from_secs(1));
    // A commissioning in progress keeps the networks it was offered in the fake's state.
    let options = CommissioningOptions::new()
        .over(SearchOver::Bluetooth)
        .with_network(wifi())
        .with_network(NetworkCredentials::thread(dataset.clone()));
    let mut commissioning = pin!(controller.commission_with(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
        options.clone(),
    ));
    assert!(poll_once(&mut commissioning).is_none());

    let output = format!(
        "{fake:?} {device:?} {options:?} {options:#?} {:?}",
        drain(&*controller)
    );
    for secret in [
        String::from("attic"),
        String::from("correct horse battery"),
        format!("{dataset:?}"),
        String::from("222, 173"),
        String::from("deadbeef"),
        String::from("DEADBEEF"),
    ] {
        assert!(
            !output.contains(&secret),
            "Debug output shows the network secret {secret}"
        );
    }
    assert!(output.contains("[REDACTED]"));
}

const GROUP: GroupId = GroupId::new(0x0C01);

fn group_key(byte: u8) -> GroupKey {
    GroupKey {
        key_set: 0x0C5E,
        epoch_key: Secret::new([byte; GROUP_KEY_LEN]),
        epoch_start: 1,
    }
}

fn group_on(controller: &dyn ControllerRunning, group: GroupId) -> Result<(), Error> {
    block_on(controller.invoke_group(
        group,
        GroupCommand::new(light::ON_OFF, light::ON),
        Value::Null,
    ))
}

/// A command for a group reaches an endpoint that is a member with the controller's key, is
/// recorded like any other command, and passes by a device that left the group, is off the
/// network or holds another key.
#[test]
fn group_command_reaches_members_with_the_same_key() {
    let (fake, controller, device) = world();
    block_on(controller.set_group_key(GROUP, group_key(1))).expect("the key is taken");

    group_on(&*controller, GROUP).expect("sent to a group nobody is in");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));

    device.join_group(light::ENDPOINT, GROUP, group_key(1));
    assert_eq!(device.groups(), [GROUP]);
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(true)));
    assert_eq!(
        device
            .invocations()
            .last()
            .map(|invocation| invocation.path),
        Some(CommandPath::new(light::ENDPOINT, light::ON_OFF, light::ON))
    );

    let off = || {
        device
            .set_attribute(ON_OFF, Value::Bool(false))
            .expect("the light has OnOff");
    };
    off();
    device.go_offline();
    group_on(&*controller, GROUP).expect("sent, whoever listens");
    device.go_online();
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));

    // The device was given another key than the controller sends with.
    device.join_group(light::ENDPOINT, GROUP, group_key(2));
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));
    block_on(controller.set_group_key(GROUP, group_key(2))).expect("the key is replaced");
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(true)));

    off();
    device.leave_group(light::ENDPOINT, GROUP);
    assert!(device.groups().is_empty());
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));
    drop(fake);
}

/// A key set has one key: a key given for one group is the key of every group that names
/// the same key set.
#[test]
fn groups_of_one_key_set_share_the_last_key() {
    let (_fake, controller, device) = world();
    let other = GroupId::new(0x0C02);
    block_on(controller.set_group_key(GROUP, group_key(1))).expect("the key is taken");
    block_on(controller.set_group_key(other, group_key(2))).expect("the key is taken");

    // The device still has the first key for the first group.
    device.join_group(light::ENDPOINT, GROUP, group_key(1));
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));
    device.join_group(light::ENDPOINT, GROUP, group_key(2));
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(true)));
}

/// The keys are kept in the node's storage: a controller that starts on it again sends to
/// the group, one on another storage does not know it.
#[test]
fn group_keys_are_kept_in_the_storage_of_the_node() {
    let fake = FakeControllerEngine::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let controller = start_on(&fake, Arc::clone(&storage));
    block_on(controller.set_group_key(GROUP, group_key(1))).expect("the key is taken");

    let controller = start_on(&fake, storage);
    group_on(&*controller, GROUP).expect("the key outlasted the restart");

    let controller = start(&fake);
    assert_eq!(
        group_on(&*controller, GROUP),
        Err(Error::UnknownGroup(GROUP))
    );
}

/// Without a network that reaches a group nothing is sent, and that is said.
#[test]
fn group_command_needs_a_network() {
    let (fake, controller, device) = world();
    device.join_group(light::ENDPOINT, GROUP, group_key(1));
    block_on(controller.set_group_key(GROUP, group_key(1))).expect("the key is taken");

    fake.set_group_network(false);
    assert_eq!(
        group_on(&*controller, GROUP),
        Err(Error::NetworkUnavailable)
    );
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(false)));
    // A group without a key is unknown whatever the network is.
    let other = GroupId::new(0x0C02);
    assert_eq!(
        group_on(&*controller, other),
        Err(Error::UnknownGroup(other))
    );

    fake.set_group_network(true);
    group_on(&*controller, GROUP).expect("sent");
    assert_eq!(device.read(ON_OFF), Some(Value::Bool(true)));
}

/// The clock of the fake does not run ahead of an update. An update is a task of its own,
/// polled by whoever asked for it, and what it does is due at moments of the clock: a clock
/// that moved on while the task had not run yet would let the device's time for a step be
/// over in the same moment the step begins. So the clock stands still while the task is at
/// work, and goes no further than the next moment the task waits for.
///
/// Here the clock is asked for an hour at every turn, and the update still takes the two
/// seconds its device has to apply the image: the step is seen while it lasts, and the
/// update cannot be cancelled in it.
#[test]
fn the_clock_does_not_run_ahead_of_an_update() {
    use matter_rs_engine::testing::FakeUpdateBehaviour;
    use matter_rs_engine::testing::update::TestImage;
    use matter_rs_engine::{UpdateEnd, UpdateRequest, UpdateStep};

    let fake = FakeControllerEngine::new();
    let controller = start(&fake);
    let device = fake.add_device(FakeDeviceConfig::updatable(3841));
    device.set_update_delay(Duration::from_millis(500));
    device.set_update_behaviour(FakeUpdateBehaviour::Vanishes);
    block_on(controller.commission(
        PairingTarget::Code(device.manual_code()),
        NODE,
        AttestationPolicy::strict(),
    ))
    .expect("the light is commissioned");
    drain(&*controller);
    let firmware = device.firmware().expect("an updatable light has a version");
    let version = firmware.software_version + 1;
    let image = TestImage::new(firmware.vendor_id, firmware.product_id, version).build();
    let mut request = UpdateRequest::new(version, Arc::new(image));
    request.timing.apply = Duration::from_secs(2);
    request.timing.extensions = 0;

    let begun = fake.now();
    let mut update = pin!(controller.update(NODE, request));
    let mut refused = false;
    let end = loop {
        if let Some(end) = poll_once(&mut update) {
            break end;
        }
        for event in drain(&*controller) {
            if event
                == (ControllerEvent::UpdateStep {
                    node: NODE,
                    step: UpdateStep::Applying,
                })
            {
                assert_eq!(
                    block_on(controller.cancel_update(NODE)),
                    Err(Error::UpdateNotCancellable(NODE))
                );
                refused = true;
            }
        }
        fake.advance(Duration::from_secs(3600));
    };

    assert!(refused, "the step was seen while it lasted");
    assert_eq!(
        end,
        Ok(UpdateEnd::NoAnswer {
            step: UpdateStep::Applying
        })
    );
    assert!(
        fake.now() - begun < Duration::from_secs(60),
        "the update took {:?} of the clock",
        fake.now() - begun
    );
    // Without an update the clock moves as far as it is asked to.
    let before = fake.now();
    fake.advance(Duration::from_secs(3600));
    assert_eq!(fake.now() - before, Duration::from_secs(3600));
}
