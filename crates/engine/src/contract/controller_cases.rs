//! The cases of the controller contract suite. Each one pins a rule of the
//! [`controller`](crate::controller) module documentation.

// Every case panics when the engine breaks the rule it pins: that is what a contract test
// is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;
use std::thread;

use super::RecordingStorage;
use super::controller::{
    BluetoothLight, BluetoothUnderTest, ControllerFixture, ControllerUnderTest, DeviceUnderControl,
    LightNetwork, StartedController, accepting_policy, commission, drain_stopped, run,
    run_passing_time, start_controller, stop_and_drain, wait_for_event, wait_until,
};
use crate::controller::{
    AttestationPolicy, AttributeOutcome, AttributePath, AttributeReport, AttributeWrite,
    BluetoothFault, BluetoothState, CommandPath, CommissionableFilter, CommissioningOptions,
    CommissioningStep, ConcreteAttributePath, ControllerEvent, ControllerIdentity,
    ControllerRunning, Discriminator, GROUP_KEY_LEN, GroupCommand, GroupKey, InvokeResult,
    MAX_FABRIC_LABEL_LEN, MAX_WINDOW_TIMEOUT, MIN_WINDOW_TIMEOUT, Medium, NetworkCredentials,
    NetworkKind, NodeFabric, OpenedWindow, PairingTarget, SearchOver, SubscribeRequest,
    SubscriptionLossCause,
};
use crate::engine::Window;
use crate::error::Error;
use crate::id::{
    AttributeId, ClusterId, CommandId, EndpointId, FabricIndex, GroupId, NodeId, ROOT_ENDPOINT,
    SubscriptionId,
};
use crate::secret::{REDACTED, Secret};
use crate::status::Status;
use crate::storage::Storage;
use crate::value::Value;

/// The On/Off cluster of the light.
const ON_OFF: ClusterId = ClusterId::new(0x0006);
/// `OnOff` of On/Off.
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
/// `Off` of the On/Off cluster.
const OFF: CommandId = CommandId::new(0x00);
/// `On` of On/Off.
const ON: CommandId = CommandId::new(0x01);
/// `Toggle` of On/Off.
const TOGGLE: CommandId = CommandId::new(0x02);
/// Basic Information on the root endpoint.
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
/// `NodeLabel` of Basic Information.
const NODE_LABEL: AttributeId = AttributeId::new(0x0005);
/// Administrator Commissioning on the root endpoint.
const ADMINISTRATOR_COMMISSIONING: ClusterId = ClusterId::new(0x003C);
/// `OpenCommissioningWindow` of Administrator Commissioning.
const OPEN_COMMISSIONING_WINDOW: CommandId = CommandId::new(0x00);
/// A cluster, an endpoint and an attribute or command id the light does not have.
const NO_CLUSTER: ClusterId = ClusterId::new(0xFFF1_FC00);
const NO_ENDPOINT: EndpointId = EndpointId::new(0xFFF0);
const NO_MEMBER: u32 = 0x3FFF;

/// The node ids the cases give their devices.
const NODE: NodeId = NodeId::new(0x11);
const OTHER_NODE: NodeId = NodeId::new(0x12);

fn on_off_path(device: &dyn DeviceUnderControl) -> ConcreteAttributePath {
    ConcreteAttributePath::new(device.endpoint(), ON_OFF, ON_OFF_ATTRIBUTE)
}

/// A started controller with one commissioned light.
struct World {
    fixture: Box<dyn ControllerFixture>,
    controller: StartedController,
    light: Box<dyn DeviceUnderControl>,
}

fn world(eut: &dyn ControllerUnderTest) -> World {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let light = fixture.light();
    commission(eut, &*fixture, &*controller, &*light, NODE);
    World {
        fixture,
        controller,
        light,
    }
}

/// The report for `path` among `reports`; fails when there is none or more than one.
#[track_caller]
fn report_for(reports: &[AttributeReport], path: ConcreteAttributePath) -> &AttributeReport {
    let mut matching = reports.iter().filter(|report| report.path == path);
    let report = matching
        .next()
        .unwrap_or_else(|| panic!("no report for {path:?} in {reports:?}"));
    assert!(
        matching.next().is_none(),
        "more than one report for {path:?} in {reports:?}"
    );
    report
}

/// The `OnOff` value and its data version the controller reads from `node`.
fn read_on_off(
    eut: &dyn ControllerUnderTest,
    controller: &dyn ControllerRunning,
    node: NodeId,
    device: &dyn DeviceUnderControl,
) -> (Value, u32) {
    let path = on_off_path(device);
    let reports = run(eut, controller.read(node, vec![path.into()])).expect("the read succeeds");
    match &report_for(&reports, path).outcome {
        AttributeOutcome::Value {
            value,
            data_version,
        } => (value.clone(), *data_version),
        AttributeOutcome::Status(status) => panic!("OnOff was answered with status {status}"),
    }
}

fn subscribe_on_off(
    eut: &dyn ControllerUnderTest,
    world: &World,
    max_interval: Duration,
) -> SubscriptionId {
    run_passing_time(
        eut,
        &*world.fixture,
        world.controller.subscribe(
            NODE,
            SubscribeRequest {
                attributes: vec![on_off_path(&*world.light).into()],
                events: Vec::new(),
                min_interval: Duration::ZERO,
                max_interval,
                event_min: None,
                keep_subscriptions: true,
            },
        ),
    )
    .expect("the subscription is established")
}

/// Whether `event` is a report of `subscription` that carries `OnOff` with `on`.
fn reports_on_off(
    event: &ControllerEvent,
    subscription: SubscriptionId,
    path: ConcreteAttributePath,
    on: bool,
) -> bool {
    matches!(event, ControllerEvent::Report { subscription: id, attributes, .. }
    if *id == subscription
        && attributes.iter().any(|report| {
            report.path == path && report.value() == Some(&Value::Bool(on))
        }))
}

/// Whether `event` belongs to `subscription`.
fn concerns(event: &ControllerEvent, subscription: SubscriptionId) -> bool {
    match event {
        ControllerEvent::Report {
            subscription: id, ..
        }
        | ControllerEvent::SubscriptionEstablished {
            subscription: id, ..
        }
        | ControllerEvent::SubscriptionLost {
            subscription: id, ..
        } => *id == subscription,
        _ => false,
    }
}

#[track_caller]
fn assert_refused<T: core::fmt::Debug>(
    result: &Result<T, Error>,
    what: &str,
    predicate: impl Fn(&Error) -> bool,
) {
    match result {
        Err(error) if predicate(error) => {}
        Err(error) => panic!("{what}: unexpected error {error:?}"),
        Ok(value) => panic!("{what}: the engine accepted it with {value:?}"),
    }
}

/// Rule "the controller lives and ends with its node": without a node there is no controller,
/// stopping the controller leaves the node to start it again, and stopping the node ends the
/// controller with a stop event.
pub fn controller_lives_and_ends_with_its_node(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let start = || {
        run(
            eut,
            fixture
                .engine()
                .start_controller(fixture.identity(), fixture.trust()),
        )
    };
    assert_refused(&start().map(|_| ()), "a start without a node", |error| {
        matches!(error, Error::NotRunning)
    });

    let node = fixture.start_node(fixture.storage());
    let controller = start().expect("the controller starts on the node");
    let fabric = run(eut, controller.fabric()).expect("the fabric is readable");
    run(eut, controller.stop()).expect("the controller stops");
    assert!(drain_stopped(eut, &*controller).is_empty());

    // The node went on: the controller starts on it again and finds its fabric.
    let controller = start().expect("the controller starts again on the same node");
    assert_eq!(
        run(eut, controller.fabric()).expect("the fabric is readable"),
        fabric
    );
    node.stop();
    assert!(
        drain_stopped(eut, &*controller).is_empty(),
        "a stopping node stops its controller"
    );
    assert_refused(
        &run(eut, controller.fabric()),
        "a request after the node stopped",
        |error| matches!(error, Error::NotRunning),
    );
    assert_refused(&start().map(|_| ()), "a start on a stopped node", |error| {
        matches!(error, Error::NotRunning)
    });
}

/// Rule "one fabric per storage": the first start creates the fabric, a later start with the
/// same storage finds it again, and another storage gets another fabric.
pub fn controller_start_stop_restart_keeps_the_fabric(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let identity = fixture.identity();
    let storage = fixture.storage();

    let controller = start_controller(eut, &*fixture, Arc::clone(&storage));
    let first = run(eut, controller.fabric()).expect("the fabric is readable");
    assert_eq!(first.fabric_id, identity.fabric_id);
    assert_eq!(first.node_id, identity.node_id);
    assert!(
        !first.root_public_key.is_empty(),
        "the fabric has a root key"
    );
    assert!(stop_and_drain(eut, &controller).is_empty());

    let controller = start_controller(eut, &*fixture, storage);
    let again = run(eut, controller.fabric()).expect("the fabric is readable");
    assert_eq!(again, first, "the same storage holds the same fabric");
    stop_and_drain(eut, &controller);

    let controller = start_controller(eut, &*fixture, fixture.storage());
    let other = run(eut, controller.fabric()).expect("the fabric is readable");
    assert_ne!(
        other.root_public_key, first.root_public_key,
        "an empty storage gets a fabric of its own"
    );
    stop_and_drain(eut, &controller);
}

/// Rule: an engine starts one controller at a time.
pub fn second_controller_start_is_already_running(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let second = run(
        eut,
        fixture
            .engine()
            .start_controller(fixture.identity(), fixture.trust()),
    );
    assert!(
        matches!(second, Err(Error::AlreadyRunning)),
        "a second start is refused"
    );
    run(eut, controller.fabric()).expect("the first controller is unharmed");
    stop_and_drain(eut, &controller);
}

/// Rule "a stored fabric is never replaced silently": an identity that contradicts the stored
/// fabric, or that is no identity at all, is refused, and the fabric is still there afterwards.
pub fn contradicting_identity_is_refused(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let storage = fixture.storage();
    let controller = start_controller(eut, &*fixture, Arc::clone(&storage));
    let fabric = run(eut, controller.fabric()).expect("the fabric is readable");
    stop_and_drain(eut, &controller);

    let node = fixture.start_node(Arc::clone(&storage));
    let start = |identity: ControllerIdentity| {
        run(
            eut,
            fixture.engine().start_controller(identity, fixture.trust()),
        )
        .map(|_| ())
    };
    let other_fabric = ControllerIdentity {
        fabric_id: fixture.identity().fabric_id + 1,
        ..fixture.identity()
    };
    assert_refused(&start(other_fabric), "another fabric id", |error| {
        matches!(error, Error::InvalidIdentity { .. })
    });
    let other_node = ControllerIdentity {
        node_id: NodeId::new(fixture.identity().node_id.raw() + 1),
        ..fixture.identity()
    };
    assert_refused(&start(other_node), "another node id", |error| {
        matches!(error, Error::InvalidIdentity { .. })
    });
    let no_node = ControllerIdentity {
        node_id: NodeId::new(0),
        ..fixture.identity()
    };
    assert_refused(&start(no_node), "node id 0", |error| {
        matches!(error, Error::InvalidIdentity { .. })
    });
    node.stop();

    let controller = start_controller(eut, &*fixture, storage);
    assert_eq!(
        run(eut, controller.fabric()).expect("the fabric is readable"),
        fabric,
        "the refused starts left the fabric alone"
    );
    stop_and_drain(eut, &controller);
}

/// Rule of the storage contract: the controller keeps its state under keys that start with
/// `engine/` and touches nothing else.
pub fn controller_keys_are_namespaced(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let recording = Arc::new(RecordingStorage::new(fixture.storage()));
    let storage: Arc<dyn Storage> = Arc::clone(&recording) as Arc<dyn Storage>;
    let controller = start_controller(eut, &*fixture, Arc::clone(&storage));
    let light = fixture.light();
    commission(eut, &*fixture, &*controller, &*light, NODE);
    stop_and_drain(eut, &controller);
    let controller = start_controller(eut, &*fixture, storage);
    stop_and_drain(eut, &controller);

    assert!(
        !recording.touched().is_empty(),
        "the fabric is kept in the storage"
    );
    let outside: Vec<String> = recording
        .touched()
        .into_iter()
        .filter(|key| !key.starts_with("engine/"))
        .collect();
    assert!(
        outside.is_empty(),
        "the controller touched keys outside its namespace: {outside:?}"
    );
}

/// Rule: [`ControllerEvent::Stopped`] is the last event; after the stop every method answers
/// [`Error::NotRunning`] instead of waiting.
pub fn controller_stop_ends_event_stream(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let controller = &*world.controller;
    let path = on_off_path(&*world.light);
    stop_and_drain(eut, &world.controller);

    let not_running = |error: &Error| matches!(error, Error::NotRunning);
    assert_refused(&run(eut, controller.stop()), "stop", not_running);
    assert_refused(&run(eut, controller.fabric()), "fabric", not_running);
    assert_refused(
        &run(
            eut,
            controller.discover(CommissionableFilter::default(), Duration::from_secs(1)),
        ),
        "discover",
        not_running,
    );
    assert_refused(
        &run(
            eut,
            controller.commission(
                world.light.pairing_target(),
                OTHER_NODE,
                accepting_policy(&*world.light),
            ),
        ),
        "commission",
        not_running,
    );
    assert_refused(
        &run(eut, controller.cancel_commissioning(OTHER_NODE)),
        "cancel_commissioning",
        not_running,
    );
    assert_refused(
        &run(eut, controller.read(NODE, vec![path.into()])),
        "read",
        not_running,
    );
    assert_refused(
        &run(
            eut,
            controller.write(
                NODE,
                vec![AttributeWrite::new(path, Value::Bool(true))],
                None,
            ),
        ),
        "write",
        not_running,
    );
    assert_refused(
        &run(
            eut,
            controller.invoke(
                NODE,
                CommandPath::new(path.endpoint, ON_OFF, ON),
                Value::Null,
                None,
            ),
        ),
        "invoke",
        not_running,
    );
    assert_refused(
        &run(
            eut,
            controller.subscribe(
                NODE,
                SubscribeRequest {
                    attributes: vec![path.into()],
                    events: Vec::new(),
                    min_interval: Duration::ZERO,
                    max_interval: Duration::from_secs(10),
                    event_min: None,
                    keep_subscriptions: true,
                },
            ),
        ),
        "subscribe",
        not_running,
    );
    assert_refused(
        &run(eut, controller.unsubscribe(SubscriptionId::new(1))),
        "unsubscribe",
        not_running,
    );
    assert_refused(&run(eut, controller.forget(NODE)), "forget", not_running);
    assert_refused(
        &run(eut, controller.decommission(NODE)),
        "decommission",
        not_running,
    );
}

/// Rule: discovery returns the commissionable devices that fit the filter, and a device that
/// was commissioned is not commissionable any more.
pub fn discovery_finds_commissionable_devices(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let light = fixture.light();
    let discriminator = light.discriminator();
    let filter = CommissionableFilter {
        discriminator: Some(Discriminator::Long(discriminator)),
        ..CommissionableFilter::default()
    };
    let window = Duration::from_secs(3);

    let found = run_passing_time(eut, &*fixture, controller.discover(filter, window))
        .expect("discovery succeeds");
    assert!(
        !found.is_empty(),
        "the commissionable light is found by its discriminator"
    );
    for device in &found {
        assert_eq!(
            device.discriminator, discriminator,
            "the filter is applied: {device:?}"
        );
    }
    let short = CommissionableFilter {
        discriminator: Some(Discriminator::Short(
            u8::try_from(discriminator >> 8).expect("four bits"),
        )),
        ..CommissionableFilter::default()
    };
    let by_short = run_passing_time(eut, &*fixture, controller.discover(short, window))
        .expect("discovery succeeds");
    assert!(
        by_short
            .iter()
            .any(|device| device.discriminator == discriminator),
        "the light is found by its short discriminator"
    );

    commission(eut, &*fixture, &*controller, &*light, NODE);
    let after = run_passing_time(eut, &*fixture, controller.discover(filter, window))
        .expect("discovery succeeds");
    assert!(
        after.is_empty(),
        "a commissioned device is not commissionable: {after:?}"
    );
    stop_and_drain(eut, &controller);
}

/// Rule "commissioning is all or nothing", its progress: the steps are reported for the node,
/// in ascending order, each at most once, up to the last; afterwards the device answers as the
/// node it was made.
pub fn commissioning_reports_steps_in_order(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(false), "the commissioned light answers");

    let events = stop_and_drain(eut, &world.controller);
    let steps: Vec<CommissioningStep> = events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::CommissioningStep { node, step } => {
                assert_eq!(*node, NODE, "the step names the node");
                Some(*step)
            }
            _ => None,
        })
        .collect();
    assert!(
        steps.windows(2).all(|pair| pair[0] < pair[1]),
        "the steps ascend, each once: {steps:?}"
    );
    assert_eq!(
        steps.last(),
        Some(&CommissioningStep::Completing),
        "the last step completes the commissioning: {steps:?}"
    );
    assert!(
        steps.contains(&CommissioningStep::VerifyingAttestation),
        "attestation is a step of every commissioning: {steps:?}"
    );
}

/// Rule "attestation is decided by the policy, and named": with the default policy a device
/// with findings is refused, the error and the event name exactly its findings, and the device
/// is commissionable afterwards. A device without findings passes the default policy.
pub fn attestation_findings_are_rejected_by_default_and_named(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let light = fixture.light();
    let mut expected = light.attestation_findings();
    expected.sort_unstable();

    let strict = run_passing_time(
        eut,
        &*fixture,
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
    );
    if expected.is_empty() {
        strict.expect("a device without findings passes the default policy");
    } else {
        match strict {
            Err(Error::AttestationRejected { node, findings }) => {
                assert_eq!(node, NODE);
                assert_eq!(findings, expected, "the error names the findings");
            }
            other => panic!("the default policy let findings through: {other:?}"),
        }
        let (_, event) = wait_for_event(eut, &*fixture, &*controller, |event| {
            matches!(event, ControllerEvent::AttestationFindings { .. })
        });
        let ControllerEvent::AttestationFindings { node, findings } = event else {
            unreachable!("the wait returned another event");
        };
        assert_eq!(node, NODE);
        let mut reported: Vec<_> = findings.iter().map(|finding| finding.kind).collect();
        reported.sort_unstable();
        reported.dedup();
        assert_eq!(reported, expected, "the event names the findings");
        assert_refused(
            &run_passing_time(
                eut,
                &*fixture,
                controller.read(NODE, vec![on_off_path(&*light).into()]),
            ),
            "a read from the refused device",
            |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
        );

        // Accepting all but one finding is still a refusal, and names the one.
        let partial = AttestationPolicy::accepting(expected[1..].iter().copied());
        match run_passing_time(
            eut,
            &*fixture,
            controller.commission(light.pairing_target(), NODE, partial),
        ) {
            Err(Error::AttestationRejected { findings, .. }) => {
                assert_eq!(findings, vec![expected[0]]);
            }
            other => panic!("one unaccepted finding was let through: {other:?}"),
        }

        commission(eut, &*fixture, &*controller, &*light, NODE);
    }
    let (value, _) = read_on_off(eut, &*controller, NODE, &*light);
    assert_eq!(value, Value::Bool(false));
    stop_and_drain(eut, &controller);
}

/// Rule "attestation is decided by the policy, and named", the accepting side: findings the
/// policy accepts do not end the commissioning, and they are reported with its result and as an
/// event.
pub fn accepted_findings_are_reported(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let light = fixture.light();
    let mut expected = light.attestation_findings();
    expected.sort_unstable();

    let commissioned = commission(eut, &*fixture, &*controller, &*light, NODE);
    assert_eq!(commissioned.node, NODE);
    let mut accepted: Vec<_> = commissioned
        .findings
        .iter()
        .map(|finding| finding.kind)
        .collect();
    accepted.sort_unstable();
    accepted.dedup();
    assert_eq!(accepted, expected, "the result carries the findings");

    let events = stop_and_drain(eut, &controller);
    let reported: Vec<&ControllerEvent> = events
        .iter()
        .filter(|event| matches!(event, ControllerEvent::AttestationFindings { .. }))
        .collect();
    if expected.is_empty() {
        assert!(
            reported.is_empty(),
            "a clean attestation has no findings event: {reported:?}"
        );
    } else {
        assert_eq!(reported.len(), 1, "one findings event: {reported:?}");
        assert_eq!(
            reported[0],
            &ControllerEvent::AttestationFindings {
                node: NODE,
                findings: commissioned.findings,
            }
        );
    }
}

/// Rule "secrets stay secret": a code that is no Matter pairing code is refused as such, and
/// neither the error nor the target's `Debug` output shows it.
pub fn invalid_pairing_code_is_refused_without_leaking_it(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    for code in ["not-a-pairing-code-7391", "7391", ""] {
        let target = PairingTarget::Code(Secret::new(String::from(code)));
        let shown = format!("{target:?}");
        assert!(shown.contains(REDACTED));
        let result = run(
            eut,
            controller.commission(target, NODE, AttestationPolicy::strict()),
        );
        assert_refused(&result, "a malformed pairing code", |error| {
            matches!(error, Error::InvalidPairingCode)
        });
        if !code.is_empty() {
            assert!(!shown.contains(code), "Debug shows the code: {shown}");
            let error = result.expect_err("refused");
            let text = format!("{error} {error:?}");
            assert!(!text.contains(code), "the error shows the code: {text}");
        }
    }
    assert!(
        stop_and_drain(eut, &controller).is_empty(),
        "a refused code starts no commissioning"
    );
}

/// Rules "commissioning is all or nothing" and "secrets stay secret": commissioning a device
/// that is not commissionable (it was commissioned a moment ago) fails with the step that
/// failed, the error shows nothing of the pairing target, and the device keeps answering as the
/// node it is.
pub fn commissioning_failure_names_the_step_and_hides_the_code(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let target = world.light.pairing_target();
    let secret = match &target {
        PairingTarget::Code(code) => code.expose().clone(),
        PairingTarget::Address { passcode, .. } => passcode.expose().to_string(),
    };
    let result = run_passing_time(
        eut,
        &*world.fixture,
        world
            .controller
            .commission(target, OTHER_NODE, accepting_policy(&*world.light)),
    );
    match result {
        Err(error @ Error::CommissioningFailed { .. }) => {
            let Error::CommissioningFailed { node, step, .. } = &error else {
                unreachable!("matched above");
            };
            assert_eq!(*node, OTHER_NODE);
            assert!(
                *step <= CommissioningStep::EstablishingPase,
                "a device without a window fails before a session exists, not while {step}"
            );
            let text = format!("{error} {error:?}");
            assert!(
                !text.contains(&secret),
                "the error shows the pairing secret: {text}"
            );
        }
        other => panic!("a commissioned device was commissioned again: {other:?}"),
    }
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(false), "the device is still node {NODE}");
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world
                .controller
                .read(OTHER_NODE, vec![on_off_path(&*world.light).into()]),
        ),
        "a read from the node id of the failed commissioning",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == OTHER_NODE),
    );
    stop_and_drain(eut, &world.controller);
}

/// Rule "commissioning is all or nothing", the cancelled side: a commissioning in progress
/// blocks a second one for the same node id, can be cancelled, resolves as cancelled, and
/// leaves the device commissionable at once.
pub fn cancelled_commissioning_leaves_the_device_commissionable(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let light = fixture.light();
    let slow = fixture.slow_light();
    let policy = accepting_policy(&*slow);

    assert_refused(
        &run(eut, controller.cancel_commissioning(NODE)),
        "cancelling when nothing is in progress",
        |error| matches!(error, Error::NoCommissioning(node) if *node == NODE),
    );

    let cancelled = thread::scope(|scope| {
        let target = slow.pairing_target();
        let first_policy = policy.clone();
        let commissioning =
            scope.spawn(move || run(eut, controller.commission(target, NODE, first_policy)));

        // The first step is out: the commissioning is in progress.
        let event = run(eut, controller.next_event()).expect("an event");
        assert!(
            matches!(event, ControllerEvent::CommissioningStep { node, .. } if node == NODE),
            "the first event of a commissioning is a step: {event:?}"
        );
        assert_refused(
            &run(
                eut,
                controller.commission(light.pairing_target(), NODE, policy.clone()),
            ),
            "a second commissioning for the same node id",
            |error| matches!(error, Error::CommissioningInProgress(node) if *node == NODE),
        );
        run(eut, controller.cancel_commissioning(NODE)).expect("the commissioning is cancelled");
        commissioning
            .join()
            .expect("the commissioning thread ended")
    });
    assert_refused(
        &cancelled,
        "the cancelled commissioning",
        |error| matches!(error, Error::CommissioningCancelled(node) if *node == NODE),
    );
    assert_refused(
        &run(eut, controller.cancel_commissioning(NODE)),
        "cancelling twice",
        |error| matches!(error, Error::NoCommissioning(node) if *node == NODE),
    );

    commission(eut, &*fixture, controller, &*slow, NODE);
    let (value, _) = read_on_off(eut, controller, NODE, &*slow);
    assert_eq!(value, Value::Bool(false));
    stop_and_drain(eut, &started);
}

/// Rule "results are per path", reads: a concrete path yields a value with its data version or
/// a status, and one path that does not exist does not fail the others.
pub fn read_reports_values_and_statuses_per_path(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let endpoint = world.light.endpoint();
    let on_off = on_off_path(&*world.light);
    let no_attribute = ConcreteAttributePath::new(endpoint, ON_OFF, AttributeId::new(NO_MEMBER));
    let no_cluster = ConcreteAttributePath::new(endpoint, NO_CLUSTER, AttributeId::new(0));
    let no_endpoint = ConcreteAttributePath::new(NO_ENDPOINT, ON_OFF, ON_OFF_ATTRIBUTE);

    let reports = run(
        eut,
        world.controller.read(
            NODE,
            vec![
                no_endpoint.into(),
                on_off.into(),
                no_attribute.into(),
                no_cluster.into(),
            ],
        ),
    )
    .expect("a read with paths that do not exist succeeds as a whole");
    assert_eq!(
        reports.len(),
        4,
        "one report per concrete path: {reports:?}"
    );
    assert_eq!(
        report_for(&reports, on_off).value(),
        Some(&Value::Bool(false))
    );
    for (path, status) in [
        (no_attribute, Status::UnsupportedAttribute),
        (no_cluster, Status::UnsupportedCluster),
        (no_endpoint, Status::UnsupportedEndpoint),
    ] {
        match &report_for(&reports, path).outcome {
            AttributeOutcome::Status(reported) => assert_eq!(*reported, status, "{path:?}"),
            AttributeOutcome::Value { value, .. } => {
                panic!("{path:?} does not exist but was reported as {value:?}")
            }
        }
    }

    world.light.set_on_off(true);
    let (_, before) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    world.light.set_on_off(false);
    let (value, after) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(false));
    assert_ne!(before, after, "a change moves the data version");
    stop_and_drain(eut, &world.controller);
}

/// Rule "results are per path", wildcards: a wildcard path yields the attributes that exist,
/// each once, and no status for what does not.
pub fn wildcard_read_reports_only_what_exists(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let endpoint = world.light.endpoint();
    let on_off = on_off_path(&*world.light);

    let cluster = run(
        eut,
        world
            .controller
            .read(NODE, vec![AttributePath::cluster(endpoint, ON_OFF)]),
    )
    .expect("the read succeeds");
    assert_eq!(
        report_for(&cluster, on_off).value(),
        Some(&Value::Bool(false))
    );
    for report in &cluster {
        assert_eq!(
            (report.path.endpoint, report.path.cluster),
            (endpoint, ON_OFF)
        );
        assert!(
            report.value().is_some(),
            "a wildcard yields no status: {report:?}"
        );
    }

    let everything =
        run(eut, world.controller.read(NODE, vec![AttributePath::ALL])).expect("the read succeeds");
    assert_eq!(
        report_for(&everything, on_off).value(),
        Some(&Value::Bool(false))
    );
    report_for(
        &everything,
        ConcreteAttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, NODE_LABEL),
    );
    let mut paths: Vec<ConcreteAttributePath> =
        everything.iter().map(|report| report.path).collect();
    paths.sort_unstable();
    paths.dedup();
    assert_eq!(paths.len(), everything.len(), "every attribute once");

    let nothing = run(
        eut,
        world.controller.read(
            NODE,
            vec![AttributePath {
                endpoint: None,
                cluster: Some(NO_CLUSTER),
                attribute: None,
            }],
        ),
    )
    .expect("a wildcard that fits nothing succeeds");
    assert!(nothing.is_empty(), "nothing exists there: {nothing:?}");
    stop_and_drain(eut, &world.controller);
}

/// Rule "results are per path", writes: every write gets the status the device gave it, a
/// refused write does not fail the accepted one, and the accepted value is read back.
pub fn write_reports_a_status_per_path(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let label = ConcreteAttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, NODE_LABEL);
    let on_off = on_off_path(&*world.light);
    let no_endpoint = ConcreteAttributePath::new(NO_ENDPOINT, ON_OFF, ON_OFF_ATTRIBUTE);
    let written = Value::Utf8(String::from("contract"));

    let results = run(
        eut,
        world.controller.write(
            NODE,
            vec![
                AttributeWrite::new(on_off, Value::Bool(true)),
                AttributeWrite::new(label, written.clone()),
                AttributeWrite::new(no_endpoint, Value::Bool(true)),
            ],
            None,
        ),
    )
    .expect("a write with refused paths succeeds as a whole");
    assert_eq!(results.len(), 3, "one result per write: {results:?}");
    let status_of = |path: ConcreteAttributePath| {
        results
            .iter()
            .find(|result| result.path == path)
            .unwrap_or_else(|| panic!("no result for {path:?} in {results:?}"))
            .status
    };
    assert_eq!(status_of(label), Status::Success);
    assert_eq!(status_of(on_off), Status::UnsupportedWrite);
    assert_eq!(status_of(no_endpoint), Status::UnsupportedEndpoint);

    let reports =
        run(eut, world.controller.read(NODE, vec![label.into()])).expect("the read succeeds");
    assert_eq!(report_for(&reports, label).value(), Some(&written));
    assert!(!world.light.on_off(), "the refused write changed nothing");
    stop_and_drain(eut, &world.controller);
}

/// Rule "results are per path", commands: a command reaches the device and its status comes
/// back; a command, cluster or endpoint that does not exist is a status, not an error.
pub fn invoke_changes_the_device_and_reports_statuses(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let endpoint = world.light.endpoint();
    let invoke = |path: CommandPath| {
        run(eut, world.controller.invoke(NODE, path, Value::Null, None))
            .expect("the invoke reaches the device")
    };

    assert!(!world.light.on_off());
    let on = invoke(CommandPath::new(endpoint, ON_OFF, ON));
    assert!(on.is_success(), "On succeeds: {on:?}");
    assert!(world.light.on_off(), "the device turned on");
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(true));

    for (path, status) in [
        (
            CommandPath::new(endpoint, ON_OFF, CommandId::new(NO_MEMBER)),
            Status::UnsupportedCommand,
        ),
        (
            CommandPath::new(endpoint, NO_CLUSTER, ON),
            Status::UnsupportedCluster,
        ),
        (
            CommandPath::new(NO_ENDPOINT, ON_OFF, ON),
            Status::UnsupportedEndpoint,
        ),
    ] {
        match invoke(path) {
            InvokeResult::Status(reported) => assert_eq!(reported, status, "{path:?}"),
            InvokeResult::Response { .. } => panic!("{path:?} does not exist but responded"),
        }
    }
    assert!(world.light.on_off(), "the refused commands changed nothing");
    stop_and_drain(eut, &world.controller);
}

/// Rule: a timed interaction is carried out as one. A command works when it is sent timed, and
/// a command that needs a timed interaction is answered `NeedsTimedInteraction` without one.
pub fn timed_invoke_is_honoured(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let toggle = CommandPath::new(world.light.endpoint(), ON_OFF, TOGGLE);
    let timed = run(
        eut,
        world
            .controller
            .invoke(NODE, toggle, Value::Null, Some(Duration::from_secs(5))),
    )
    .expect("the timed invoke reaches the device");
    assert!(timed.is_success(), "a timed Toggle succeeds: {timed:?}");
    assert!(world.light.on_off(), "the device toggled");

    let untimed = run(
        eut,
        world.controller.invoke(
            NODE,
            CommandPath::new(
                ROOT_ENDPOINT,
                ADMINISTRATOR_COMMISSIONING,
                OPEN_COMMISSIONING_WINDOW,
            ),
            Value::Null,
            None,
        ),
    )
    .expect("the invoke reaches the device");
    match untimed {
        InvokeResult::Status(status) => assert_eq!(status, Status::NeedsTimedInteraction),
        InvokeResult::Response { .. } => panic!("an untimed OpenCommissioningWindow responded"),
    }
    stop_and_drain(eut, &world.controller);
}

/// Rule: a request that names nothing or contradicts itself is refused before anything is
/// sent.
pub fn malformed_requests_are_refused(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let controller = &*world.controller;
    let path = on_off_path(&*world.light);
    let invalid = |error: &Error| matches!(error, Error::InvalidRequest { .. });

    assert_refused(
        &run(eut, controller.read(NODE, Vec::new())),
        "a read without paths",
        invalid,
    );
    assert_refused(
        &run(eut, controller.write(NODE, Vec::new(), None)),
        "a write without paths",
        invalid,
    );
    let request = |attributes: Vec<AttributePath>, min: u64, max: u64| SubscribeRequest {
        attributes,
        events: Vec::new(),
        min_interval: Duration::from_secs(min),
        max_interval: Duration::from_secs(max),
        event_min: None,
        keep_subscriptions: true,
    };
    assert_refused(
        &run(eut, controller.subscribe(NODE, request(Vec::new(), 0, 10))),
        "a subscription without paths",
        invalid,
    );
    assert_refused(
        &run(
            eut,
            controller.subscribe(NODE, request(vec![path.into()], 10, 1)),
        ),
        "a subscription whose minimum interval exceeds its maximum",
        invalid,
    );
    for node in [NodeId::new(0), NodeId::new(u64::MAX)] {
        assert_refused(
            &run(
                eut,
                controller.commission(
                    world.light.pairing_target(),
                    node,
                    accepting_policy(&*world.light),
                ),
            ),
            "a commissioning with a node id outside the operational range",
            invalid,
        );
    }
    let events = stop_and_drain(eut, &world.controller);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ControllerEvent::SubscriptionEstablished { .. })),
        "a refused subscription is not established: {events:?}"
    );
}

/// Rule "a subscription is established once and lost once", its start: the primed value
/// arrives as a report, then the subscription is established, both queued before `subscribe`
/// resolves; a change on the device arrives as a report with a new data version.
pub fn subscription_primes_then_follows_changes(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let path = on_off_path(&*world.light);
    let subscription = subscribe_on_off(eut, &world, Duration::from_secs(30));

    // Everything up to the established event is queued already: no time has to pass.
    let mut primed = None;
    let max_interval = loop {
        let event = run(eut, world.controller.next_event()).expect("a queued event");
        match event {
            ControllerEvent::Report {
                subscription: id,
                node,
                attributes,
                ..
            } if id == subscription => {
                assert_eq!(node, NODE, "the report names the node");
                if let Some(report) = attributes.iter().find(|report| report.path == path) {
                    primed = Some(report.outcome.clone());
                }
            }
            ControllerEvent::SubscriptionEstablished {
                subscription: id,
                node,
                max_interval,
            } if id == subscription => {
                assert_eq!(node, NODE);
                break max_interval;
            }
            _ => {}
        }
    };
    assert!(!max_interval.is_zero(), "the device agreed to an interval");
    let Some(AttributeOutcome::Value {
        value,
        data_version: primed_version,
    }) = primed
    else {
        panic!("the primed value came before the established event: {primed:?}");
    };
    assert_eq!(value, Value::Bool(false));

    world.light.set_on_off(true);
    let (_, event) = wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        reports_on_off(event, subscription, path, true)
    });
    let ControllerEvent::Report { attributes, .. } = event else {
        unreachable!("the wait returned another event");
    };
    match &report_for(&attributes, path).outcome {
        AttributeOutcome::Value { data_version, .. } => {
            assert_ne!(*data_version, primed_version, "the data version moved");
        }
        AttributeOutcome::Status(status) => panic!("the change was reported as {status}"),
    }

    world.light.set_on_off(false);
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        reports_on_off(event, subscription, path, false)
    });
    stop_and_drain(eut, &world.controller);
}

/// Rule "a subscription is established once and lost once", ended by the product: after
/// `unsubscribe` the id is unknown, nothing is reported for it any more, and no loss is
/// reported either.
pub fn unsubscribe_ends_reports_without_a_loss(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let subscription = subscribe_on_off(eut, &world, Duration::from_secs(30));
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });

    run(eut, world.controller.unsubscribe(subscription)).expect("the subscription ends");
    assert_refused(
        &run(eut, world.controller.unsubscribe(subscription)),
        "ending a subscription twice",
        |error| matches!(error, Error::UnknownSubscription(id) if *id == subscription),
    );

    world.light.set_on_off(true);
    // The change has reached the device's own view; a read confirms the device answers, and
    // gives a report that might still be on its way the time to arrive.
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(true));
    world.fixture.pass_time(super::controller::TIME_STEP);

    let events = stop_and_drain(eut, &world.controller);
    let late: Vec<&ControllerEvent> = events
        .iter()
        .filter(|event| concerns(event, subscription))
        .collect();
    assert!(
        late.is_empty(),
        "an ended subscription reports nothing: {late:?}"
    );
}

/// Rule "a subscription is established once and lost once", the liveness: when the device
/// vanishes, the subscription is reported lost exactly once, its id is unknown afterwards, and
/// the device answers again when it is back.
pub fn vanished_device_loses_the_subscription_once(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let subscription = subscribe_on_off(eut, &world, Duration::from_secs(2));
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });

    world.light.disconnect();
    let (before, lost) = wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionLost { subscription: id, .. }
            if *id == subscription)
    });
    assert!(
        matches!(lost, ControllerEvent::SubscriptionLost { node, .. } if node == NODE),
        "the loss names the node: {lost:?}"
    );
    assert!(
        !before.iter().any(|event| concerns(event, subscription)),
        "a vanished device reports nothing: {before:?}"
    );
    assert_refused(
        &run(eut, world.controller.unsubscribe(subscription)),
        "ending a lost subscription",
        |error| matches!(error, Error::UnknownSubscription(id) if *id == subscription),
    );

    world.light.reconnect();
    let path = on_off_path(&*world.light);
    let reports = run_passing_time(
        eut,
        &*world.fixture,
        world.controller.read(NODE, vec![path.into()]),
    )
    .expect("the device answers again");
    assert_eq!(
        report_for(&reports, path).value(),
        Some(&Value::Bool(false))
    );

    let events = stop_and_drain(eut, &world.controller);
    let late: Vec<&ControllerEvent> = events
        .iter()
        .filter(|event| concerns(event, subscription))
        .collect();
    assert!(
        late.is_empty(),
        "a lost subscription is lost once and stays lost: {late:?}"
    );
}

/// Rule: a node of the controller's fabric that comes back on the network is announced by its
/// node id, and answers.
pub fn restarted_device_is_announced(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    world.light.restart();
    wait_for_event(
        eut,
        &*world.fixture,
        &*world.controller,
        |event| matches!(event, ControllerEvent::NodeAnnounced { node } if *node == NODE),
    );
    let path = on_off_path(&*world.light);
    let reports = run_passing_time(
        eut,
        &*world.fixture,
        world.controller.read(NODE, vec![path.into()]),
    )
    .expect("the restarted device answers");
    assert_eq!(
        report_for(&reports, path).value(),
        Some(&Value::Bool(false))
    );
    stop_and_drain(eut, &world.controller);
}

/// Rule "one node never blocks another": a device that is off the network, and a node id no
/// device has, fail their own requests as unreachable while another device is served.
pub fn unreachable_node_does_not_block_others(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let other = world.fixture.light();
    commission(
        eut,
        &*world.fixture,
        &*world.controller,
        &*other,
        OTHER_NODE,
    );
    let path = on_off_path(&*world.light);

    world.light.disconnect();
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.read(NODE, vec![path.into()]),
        ),
        "a read from a device that is off the network",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
    );
    let (value, _) = read_on_off(eut, &*world.controller, OTHER_NODE, &*other);
    assert_eq!(value, Value::Bool(false), "the other device is served");

    let nobody = NodeId::new(0x99);
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.invoke(
                nobody,
                CommandPath::new(path.endpoint, ON_OFF, ON),
                Value::Null,
                None,
            ),
        ),
        "a command to a node id no device has",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == nobody),
    );
    let on = run(
        eut,
        world.controller.invoke(
            OTHER_NODE,
            CommandPath::new(other.endpoint(), ON_OFF, ON),
            Value::Null,
            None,
        ),
    )
    .expect("the other device is served");
    assert!(on.is_success());
    assert!(other.on_off());
    assert!(!world.light.on_off(), "the unreachable device got nothing");
    stop_and_drain(eut, &world.controller);
}

/// Rule: `decommission` removes the controller's fabric from the device, which does not answer
/// to its node id afterwards; a device that cannot be told stays as it is.
pub fn decommission_removes_the_controller_from_the_device(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let path = on_off_path(&*world.light);

    world.light.disconnect();
    assert_refused(
        &run_passing_time(eut, &*world.fixture, world.controller.decommission(NODE)),
        "decommissioning a device that is off the network",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
    );
    world.light.reconnect();
    let reports = run_passing_time(
        eut,
        &*world.fixture,
        world.controller.read(NODE, vec![path.into()]),
    )
    .expect("the device is still on the fabric");
    assert_eq!(
        report_for(&reports, path).value(),
        Some(&Value::Bool(false))
    );

    run_passing_time(eut, &*world.fixture, world.controller.decommission(NODE))
        .expect("the device is decommissioned");
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.read(NODE, vec![path.into()]),
        ),
        "a read from a decommissioned device",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
    );
    stop_and_drain(eut, &world.controller);
}

/// Rule: `forget` drops what the engine holds for a node without a loss event and without
/// telling the device, which still answers afterwards.
pub fn forget_drops_subscriptions_silently(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let subscription = subscribe_on_off(eut, &world, Duration::from_secs(30));
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });

    run(eut, world.controller.forget(NODE)).expect("the node is forgotten");
    run(eut, world.controller.forget(NODE)).expect("forgetting twice is fine");
    run(eut, world.controller.forget(OTHER_NODE)).expect("forgetting an unknown node is fine");
    assert_refused(
        &run(eut, world.controller.unsubscribe(subscription)),
        "ending a forgotten subscription",
        |error| matches!(error, Error::UnknownSubscription(id) if *id == subscription),
    );
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(false), "the device was not told");

    let events = stop_and_drain(eut, &world.controller);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ControllerEvent::SubscriptionLost { .. })),
        "forgetting reports no loss: {events:?}"
    );
}

/// Rule "capacity is reported, not hidden": the running controller reports the engine's
/// limits, and the subscription after the last one that fits is refused and changes nothing.
pub fn controller_capacity_matches_capabilities(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let capabilities = world.fixture.engine().controller_capabilities();
    assert_eq!(world.controller.capabilities(), capabilities);

    if let Some(max) = capabilities.max_subscriptions {
        let subscriptions: Vec<SubscriptionId> = (0..max)
            .map(|_| subscribe_on_off(eut, &world, Duration::from_secs(30)))
            .collect();
        let path = on_off_path(&*world.light);
        assert_refused(
            &run_passing_time(
                eut,
                &*world.fixture,
                world.controller.subscribe(
                    NODE,
                    SubscribeRequest {
                        attributes: vec![path.into()],
                        events: Vec::new(),
                        min_interval: Duration::ZERO,
                        max_interval: Duration::from_secs(30),
                        event_min: None,
                        keep_subscriptions: true,
                    },
                ),
            ),
            "one subscription more than the engine holds",
            |error| matches!(error, Error::CapacityExceeded { .. }),
        );
        for subscription in subscriptions {
            run(eut, world.controller.unsubscribe(subscription))
                .expect("the subscriptions that fit are alive");
        }
    }
    if let Some(max) = capabilities.max_paths_per_request {
        let path = on_off_path(&*world.light);
        let too_many = vec![AttributePath::from(path); max + 1];
        assert_refused(
            &run(eut, world.controller.read(NODE, too_many)),
            "one path more than a request holds",
            |error| matches!(error, Error::CapacityExceeded { .. }),
        );
    }
    stop_and_drain(eut, &world.controller);
}

/// The devices with an enhanced window that announce themselves with `discriminator`.
fn enhanced_windows(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    discriminator: u16,
) -> usize {
    let filter = CommissionableFilter {
        discriminator: Some(Discriminator::Long(discriminator)),
        ..CommissionableFilter::default()
    };
    run_passing_time(
        eut,
        fixture,
        controller.discover(filter, Duration::from_secs(3)),
    )
    .expect("discovery succeeds")
    .iter()
    .filter(|device| device.window == Window::Enhanced)
    .count()
}

fn open_window(eut: &dyn ControllerUnderTest, world: &World, timeout: Duration) -> OpenedWindow {
    run_passing_time(
        eut,
        &*world.fixture,
        world.controller.open_commissioning_window(NODE, timeout),
    )
    .expect("the window is opened")
}

fn fabrics_of(eut: &dyn ControllerUnderTest, world: &World) -> Vec<NodeFabric> {
    run_passing_time(eut, &*world.fixture, world.controller.fabrics(NODE))
        .expect("the device lists its fabrics")
}

/// The one fabric among `fabrics` that is the controller's.
#[track_caller]
fn own_fabric(fabrics: &[NodeFabric]) -> &NodeFabric {
    let mut ours = fabrics.iter().filter(|fabric| fabric.ours);
    let own = ours.next().expect("one fabric is the controller's");
    assert!(
        ours.next().is_none(),
        "only one fabric is the controller's: {fabrics:?}"
    );
    own
}

/// Rule "a window the controller opens has a code of its own": a window is opened for a time
/// within the limits only, announces itself as an enhanced window, comes with codes that are
/// secrets and differ from window to window, is refused while one is open, and is closed
/// early; a device that is off the network is unreachable for it.
pub fn window_opens_with_fresh_codes_and_closes(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    for timeout in [
        Duration::ZERO,
        MIN_WINDOW_TIMEOUT - Duration::from_secs(1),
        MAX_WINDOW_TIMEOUT + Duration::from_secs(1),
    ] {
        assert_refused(
            &run(
                eut,
                world.controller.open_commissioning_window(NODE, timeout),
            ),
            "a window for a time outside the limits",
            |error| matches!(error, Error::InvalidRequest { .. }),
        );
    }
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.close_commissioning_window(NODE),
        ),
        "closing a window that is not open",
        |error| matches!(error, Error::NoWindowOpen(node) if *node == NODE),
    );

    let first = open_window(eut, &world, MIN_WINDOW_TIMEOUT);
    assert_eq!(first.timeout, MIN_WINDOW_TIMEOUT);
    let manual = first.manual_code.expose().clone();
    assert!(
        manual.len() == 11 && manual.bytes().all(|byte| byte.is_ascii_digit()),
        "the manual code has 11 digits"
    );
    assert!(first.qr_text.expose().starts_with("MT:"));
    let shown = format!("{first:?} {first:#?}");
    assert!(shown.contains(REDACTED), "{shown}");
    assert!(
        !shown.contains(&manual) && !shown.contains(first.qr_text.expose().as_str()),
        "the codes of a window are never shown"
    );
    assert_eq!(
        enhanced_windows(
            eut,
            &*world.fixture,
            &*world.controller,
            first.discriminator
        ),
        1,
        "the device announces the enhanced window"
    );

    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world
                .controller
                .open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT),
        ),
        "a second window on the device",
        |error| matches!(error, Error::WindowAlreadyOpen(node) if *node == NODE),
    );
    assert_eq!(
        enhanced_windows(
            eut,
            &*world.fixture,
            &*world.controller,
            first.discriminator
        ),
        1,
        "the device keeps the window it has"
    );

    run_passing_time(
        eut,
        &*world.fixture,
        world.controller.close_commissioning_window(NODE),
    )
    .expect("the window is closed");
    assert_eq!(
        enhanced_windows(
            eut,
            &*world.fixture,
            &*world.controller,
            first.discriminator
        ),
        0,
        "a closed window is not announced"
    );

    let second = open_window(eut, &world, MAX_WINDOW_TIMEOUT);
    assert_ne!(
        second.manual_code, first.manual_code,
        "every window has a manual code of its own"
    );
    assert_ne!(
        second.qr_text, first.qr_text,
        "every window has a QR text of its own"
    );
    run_passing_time(
        eut,
        &*world.fixture,
        world.controller.close_commissioning_window(NODE),
    )
    .expect("the window is closed");

    world.light.disconnect();
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world
                .controller
                .open_commissioning_window(NODE, MIN_WINDOW_TIMEOUT),
        ),
        "a window on a device that is off the network",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
    );
    world.light.reconnect();
    stop_and_drain(eut, &world.controller);
}

/// Rules "a window the controller opens has a code of its own" and "other administrators are
/// seen, and only they are removed": another administrator commissions the device through
/// the window, both control it, the list of fabrics names both and says which is the
/// controller's, the controller's own fabric and an index the device does not have are
/// refused, and the other administrator's fabric is removed, after which it has lost the
/// device and the controller has not.
pub fn another_administrator_joins_through_the_window_and_is_removed(
    eut: &dyn ControllerUnderTest,
) {
    let world = world(eut);
    let identity = world.fixture.identity();
    let other = world.fixture.other_admin();
    let endpoint = world.light.endpoint();

    let alone = fabrics_of(eut, &world);
    assert_eq!(alone.len(), 1, "the device is on one fabric: {alone:?}");
    let own = own_fabric(&alone).clone();
    assert_eq!(own.fabric_id, Some(identity.fabric_id));
    assert_eq!(own.vendor_id, Some(identity.vendor_id));
    assert_eq!(own.node_id, Some(NODE));

    let window = open_window(eut, &world, MIN_WINDOW_TIMEOUT);
    // By the QR text: it carries the whole discriminator, which names the device among
    // all that are commissionable on the network at this moment.
    other
        .join(PairingTarget::Code(window.qr_text.clone()))
        .expect("the other administrator joins through the window");

    let shared = fabrics_of(eut, &world);
    assert_eq!(shared.len(), 2, "the device is on two fabrics: {shared:?}");
    assert_eq!(
        own_fabric(&shared),
        &own,
        "the controller's fabric is as before"
    );
    let theirs = shared
        .iter()
        .find(|fabric| !fabric.ours)
        .expect("the other fabric")
        .clone();
    assert_eq!(theirs.vendor_id, Some(other.vendor_id()));
    assert_eq!(theirs.fabric_id, Some(other.fabric_id()));
    assert_ne!(theirs.index, own.index);

    // Both control the device.
    assert!(
        other.set_on_off(endpoint, true),
        "the other one controls it"
    );
    assert!(world.light.on_off());
    let toggled = run(
        eut,
        world.controller.invoke(
            NODE,
            CommandPath::new(endpoint, ON_OFF, TOGGLE),
            Value::Null,
            None,
        ),
    )
    .expect("the controller controls it");
    assert!(toggled.is_success());
    assert!(!world.light.on_off());

    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.remove_fabric(NODE, own.index),
        ),
        "removing the controller's own fabric",
        |error| matches!(error, Error::OwnFabric(node) if *node == NODE),
    );
    let absent = FabricIndex::new(200);
    assert_refused(
        &run_passing_time(
            eut,
            &*world.fixture,
            world.controller.remove_fabric(NODE, absent),
        ),
        "removing a fabric the device does not have",
        |error| matches!(error, Error::UnknownFabric(index) if *index == absent),
    );
    assert_eq!(fabrics_of(eut, &world), shared, "nothing was removed");

    run_passing_time(
        eut,
        &*world.fixture,
        world.controller.remove_fabric(NODE, theirs.index),
    )
    .expect("the other fabric is removed");
    assert_eq!(fabrics_of(eut, &world), alone);
    assert!(
        !other.set_on_off(endpoint, true),
        "the removed administrator has lost the device"
    );
    assert!(!world.light.on_off());
    let (value, _) = read_on_off(eut, &*world.controller, NODE, &*world.light);
    assert_eq!(value, Value::Bool(false), "the controller still has it");
    stop_and_drain(eut, &world.controller);
}

/// Rule "the controller names only its own fabric": the label the controller sets is what the
/// device reports for the controller's fabric; a label that is too long is refused before
/// anything is sent, a label another fabric of the device has is refused by the device, and
/// a device that is off the network is not reached. Every refusal leaves the label as it was, and
/// the device still has it when it comes back.
pub fn fabric_label_is_set_and_a_conflict_is_refused(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let label_of_ours = |world: &World| own_fabric(&fabrics_of(eut, world)).label.clone();
    let set = |label: &str| {
        run_passing_time(
            eut,
            &*world.fixture,
            world
                .controller
                .update_fabric_label(NODE, String::from(label)),
        )
    };

    set("contract-home").expect("the device takes the label");
    assert_eq!(label_of_ours(&world).as_deref(), Some("contract-home"));
    set("contract-home").expect("the same label again is no conflict with itself");

    assert_refused(
        &set(&"x".repeat(MAX_FABRIC_LABEL_LEN + 1)),
        "a label of more than 32 bytes",
        |error| matches!(error, Error::InvalidRequest { .. }),
    );

    let other = world.fixture.other_admin();
    let window = open_window(eut, &world, MIN_WINDOW_TIMEOUT);
    other
        .join(PairingTarget::Code(window.qr_text.clone()))
        .expect("the other administrator joins through the window");
    assert!(
        other.set_fabric_label("contract-taken"),
        "the other administrator names its fabric"
    );
    assert_refused(
        &set("contract-taken"),
        "a label another fabric has",
        |error| matches!(error, Error::FabricLabelConflict(node) if *node == NODE),
    );
    assert_eq!(label_of_ours(&world).as_deref(), Some("contract-home"));

    world.light.disconnect();
    assert_refused(
        &set("contract-away"),
        "a label for a device that is off the network",
        |error| matches!(error, Error::NodeUnreachable(node) if *node == NODE),
    );
    // A fixture may start the device anew here: what it reports then comes from its storage.
    world.light.reconnect();
    assert_eq!(label_of_ours(&world).as_deref(), Some("contract-home"));
    stop_and_drain(eut, &world.controller);
}

/// Rule "the controller's fabric comes back": an administrator of another fabric of the node
/// removes the controller's fabric from it. The controller says so without being asked
/// anything: the subscription is lost, the loss of the fabric is reported and then its
/// return. The fabric is the one from before, the device answers again and takes a new
/// subscription, and the old one stays unknown.
pub fn removed_controller_fabric_comes_back(eut: &dyn ControllerUnderTest) {
    let world = world(eut);
    let fabric = run(eut, world.controller.fabric()).expect("the controller has a fabric");
    let subscription = subscribe_on_off(eut, &world, Duration::from_secs(60));
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });

    world.controller.node().lose_controller_fabric();

    let (before, _) = wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::FabricLost)
    });
    let losses: Vec<&ControllerEvent> = before
        .iter()
        .filter(|event| matches!(event, ControllerEvent::SubscriptionLost { .. }))
        .collect();
    assert!(
        matches!(
            losses.as_slice(),
            [ControllerEvent::SubscriptionLost {
                subscription: id,
                node,
                cause: SubscriptionLossCause::SessionLost,
            }] if *id == subscription && *node == NODE
        ),
        "the subscription is lost once, before the loss of the fabric is reported: {before:?}"
    );
    let (between, _) = wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::FabricRestored)
    });
    assert!(
        !between.iter().any(|event| concerns(event, subscription)),
        "a subscription that ended with the fabric reports nothing more: {between:?}"
    );
    assert!(
        !between
            .iter()
            .any(|event| matches!(event, ControllerEvent::FabricRestoreFailed { .. })),
        "a fabric table with room takes the fabric again at once: {between:?}"
    );

    let restored = run(eut, world.controller.fabric()).expect("the controller has its fabric");
    assert_eq!(
        restored, fabric,
        "the fabric that came back is the one that was removed"
    );
    assert_refused(
        &run(eut, world.controller.unsubscribe(subscription)),
        "ending a subscription that ended with the fabric",
        |error| matches!(error, Error::UnknownSubscription(id) if *id == subscription),
    );
    let path = on_off_path(&*world.light);
    let reports = run_passing_time(
        eut,
        &*world.fixture,
        world.controller.read(NODE, vec![path.into()]),
    )
    .expect("the device answers the controller again");
    assert_eq!(
        report_for(&reports, path).value(),
        Some(&Value::Bool(false))
    );
    let again = subscribe_on_off(eut, &world, Duration::from_secs(60));
    assert_ne!(again, subscription);
    wait_for_event(eut, &*world.fixture, &*world.controller, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == again)
    });
    stop_and_drain(eut, &world.controller);
}

/// A group of the cases, and another one.
const GROUP: GroupId = GroupId::new(0x0C01);
const OTHER_GROUP: GroupId = GroupId::new(0x0C02);

/// A key for the groups of the cases: a test value, used nowhere else.
fn group_key() -> GroupKey {
    GroupKey {
        key_set: 0x0C5E,
        epoch_key: Secret::new([0xC5; GROUP_KEY_LEN]),
        epoch_start: 1,
    }
}

fn unsupported(error: &Error) -> bool {
    matches!(error, Error::Unsupported { .. })
}

/// Whether the engine sends to groups at all. One that does not says so for both calls and
/// has nothing else to show.
fn sends_to_groups(eut: &dyn ControllerUnderTest, controller: &dyn ControllerRunning) -> bool {
    let on = GroupCommand::new(ON_OFF, ON);
    match run(eut, controller.invoke_group(GROUP, on, Value::Null)) {
        Err(error) if unsupported(&error) => {
            assert_refused(
                &run(eut, controller.set_group_key(GROUP, group_key())),
                "a key for an engine that sends to no group",
                unsupported,
            );
            false
        }
        _ => true,
    }
}

/// A command for a group that has to be sent: it is, or the fixture has no network for it
/// and the engine says exactly that.
fn assert_sent(fixture: &dyn ControllerFixture, result: Result<(), Error>, what: &str) {
    match result {
        Ok(()) => {}
        Err(Error::NetworkUnavailable) if !fixture.carries_group_messages() => {}
        Err(error) => panic!("{what} is sent: {error}"),
    }
}

/// Rule "the key of a group is given once, and never shown": without the key a group is
/// unknown, with it a command is sent, whether or not anybody listens; what is no group, no
/// key set and no command is refused; and a stopped controller sends nothing.
pub fn group_command_needs_the_key_of_the_group(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    if !sends_to_groups(eut, &*controller) {
        stop_and_drain(eut, &controller);
        return;
    }
    let on = GroupCommand::new(ON_OFF, ON);
    let send = |group: GroupId, fields: Value| run(eut, controller.invoke_group(group, on, fields));
    let unknown = |group: GroupId| move |error: &Error| matches!(error, Error::UnknownGroup(id) if *id == group);

    assert_refused(
        &send(GROUP, Value::Null),
        "a command for a group without a key",
        unknown(GROUP),
    );
    assert_refused(
        &run(eut, controller.set_group_key(GroupId::new(0), group_key())),
        "a key for group 0",
        |error| matches!(error, Error::InvalidRequest { .. }),
    );
    assert_refused(
        &run(
            eut,
            controller.set_group_key(
                GROUP,
                GroupKey {
                    key_set: 0,
                    ..group_key()
                },
            ),
        ),
        "a key in the fabric's own key set",
        |error| matches!(error, Error::InvalidRequest { .. }),
    );
    assert_refused(
        &send(GROUP, Value::Null),
        "a command for a group whose key was refused",
        unknown(GROUP),
    );

    run(eut, controller.set_group_key(GROUP, group_key())).expect("the key is taken");
    run(eut, controller.set_group_key(GROUP, group_key())).expect("the same key is taken again");
    assert_sent(
        &*fixture,
        send(GROUP, Value::Null),
        "a command for a group with a key",
    );
    assert_sent(
        &*fixture,
        send(GROUP, Value::Struct(vec![])),
        "a command with an empty structure",
    );
    assert_refused(
        &send(OTHER_GROUP, Value::Null),
        "a command for another group",
        unknown(OTHER_GROUP),
    );
    let shown = format!("{:?}", group_key());
    assert!(shown.contains(REDACTED), "the key is not shown: {shown}");

    stop_and_drain(eut, &controller);
    assert_refused(
        &send(GROUP, Value::Null),
        "a command for a group after the stop",
        |error| matches!(error, Error::NotRunning),
    );
    assert_refused(
        &run(eut, controller.set_group_key(GROUP, group_key())),
        "a key after the stop",
        |error| matches!(error, Error::NotRunning),
    );
}

/// Rule "a command for a group is sent, not answered": one command reaches every member of
/// the group and nobody else, also not a device that has the key and is a member of another
/// group. The key outlasts a restart of the controller's node, and the members take the
/// commands of the restarted controller.
pub fn group_command_reaches_the_members_and_nobody_else(eut: &dyn ControllerUnderTest) {
    const SECOND: NodeId = NodeId::new(0x13);
    const OUTSIDER: NodeId = NodeId::new(0x14);
    let fixture = eut.fixture();
    let storage = fixture.storage();
    let controller = start_controller(eut, &*fixture, Arc::clone(&storage));
    if !sends_to_groups(eut, &*controller) {
        stop_and_drain(eut, &controller);
        return;
    }
    if !fixture.carries_group_messages() {
        eprintln!("skipped: the fixture has no network that carries a message for a group");
        stop_and_drain(eut, &controller);
        return;
    }
    let first = fixture.group_light();
    let second = fixture.group_light();
    let outsider = fixture.group_light();
    let key = group_key();
    for (light, node, group) in [
        (&first, NODE, GROUP),
        (&second, SECOND, GROUP),
        (&outsider, OUTSIDER, OTHER_GROUP),
    ] {
        commission(eut, &*fixture, &*controller, &**light, node);
        light.join_group(eut, &*controller, node, group, &key);
    }
    run(eut, controller.set_group_key(GROUP, key)).expect("the key is taken");

    let send = |controller: &dyn ControllerRunning, command: CommandId| {
        run(
            eut,
            controller.invoke_group(GROUP, GroupCommand::new(ON_OFF, command), Value::Null),
        )
        .expect("the command is sent");
    };
    // The outsider toggles when it is told to itself, after the members followed the group:
    // it is on then exactly if the command for the group passed it by.
    let outsider_is_untouched = |controller: &dyn ControllerRunning, on: bool| {
        let toggled = run(
            eut,
            controller.invoke(
                OUTSIDER,
                CommandPath::new(outsider.endpoint(), ON_OFF, TOGGLE),
                Value::Null,
                None,
            ),
        )
        .expect("the outsider is reached");
        assert!(toggled.is_success(), "Toggle succeeds: {toggled:?}");
        assert_eq!(
            outsider.on_off(),
            on,
            "a device that is no member of the group does not follow it"
        );
    };

    assert!(!first.on_off() && !second.on_off() && !outsider.on_off());
    send(&*controller, ON);
    wait_until(eut, &*fixture, "both members turn on", || {
        first.on_off() && second.on_off()
    });
    outsider_is_untouched(&*controller, true);
    stop_and_drain(eut, &controller);

    // The node starts again on its storage: the key is there, and the members take the
    // commands of the controller that came back.
    let controller = start_controller(eut, &*fixture, storage);
    send(&*controller, OFF);
    wait_until(eut, &*fixture, "both members turn off", || {
        !first.on_off() && !second.on_off()
    });
    outsider_is_untouched(&*controller, false);
    send(&*controller, TOGGLE);
    wait_until(eut, &*fixture, "both members turn on again", || {
        first.on_off() && second.on_off()
    });
    stop_and_drain(eut, &controller);
}

/// Rule "the key of a group is given once": it is kept with the controller's fabric, so it
/// is gone when the fabric was removed from the node and came back, and is given again.
pub fn group_keys_go_with_the_fabric(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    if !sends_to_groups(eut, &*controller) {
        stop_and_drain(eut, &controller);
        return;
    }
    let on = GroupCommand::new(ON_OFF, ON);
    run(eut, controller.set_group_key(GROUP, group_key())).expect("the key is taken");
    let sent = run(eut, controller.invoke_group(GROUP, on, Value::Null));
    assert_sent(&*fixture, sent, "the command");

    controller.node().lose_controller_fabric();
    wait_for_event(eut, &*fixture, &*controller, |event| {
        matches!(event, ControllerEvent::FabricRestored)
    });

    assert_refused(
        &run(eut, controller.invoke_group(GROUP, on, Value::Null)),
        "a command for a group whose key went with the fabric",
        |error| matches!(error, Error::UnknownGroup(id) if *id == GROUP),
    );
    run(eut, controller.set_group_key(GROUP, group_key())).expect("the key is taken again");
    let sent = run(eut, controller.invoke_group(GROUP, on, Value::Null));
    assert_sent(&*fixture, sent, "the command after the key was given again");
    stop_and_drain(eut, &controller);
}

/// Rule "commissioning is all or nothing", for a device that has an administrator already:
/// it is commissioned through the window that administrator opened, both control it, and
/// decommissioning it takes only the controller's fabric off it.
pub fn device_of_another_administrator_is_joined_through_its_window(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let controller = start_controller(eut, &*fixture, fixture.storage());
    let light = fixture.light();
    let other = fixture.other_admin();
    let endpoint = light.endpoint();
    other
        .join(light.pairing_target())
        .expect("the other administrator commissions the device first");
    let target = other.open_window();

    let commissioned = run_passing_time(
        eut,
        &*fixture,
        controller.commission(target, NODE, accepting_policy(&*light)),
    )
    .expect("the device is commissioned through the other administrator's window");
    assert_eq!(commissioned.node, NODE);

    let fabrics = run_passing_time(eut, &*fixture, controller.fabrics(NODE))
        .expect("the device lists its fabrics");
    assert_eq!(
        fabrics.len(),
        2,
        "the device is on two fabrics: {fabrics:?}"
    );
    assert_eq!(own_fabric(&fabrics).node_id, Some(NODE));
    assert!(
        fabrics.iter().any(|fabric| !fabric.ours
            && fabric.vendor_id == Some(other.vendor_id())
            && fabric.fabric_id == Some(other.fabric_id())),
        "the other administrator is listed: {fabrics:?}"
    );

    assert!(
        other.set_on_off(endpoint, true),
        "the other one controls it"
    );
    let (value, _) = read_on_off(eut, &*controller, NODE, &*light);
    assert_eq!(value, Value::Bool(true), "the controller reads what it set");
    let off = run(
        eut,
        controller.invoke(
            NODE,
            CommandPath::new(endpoint, ON_OFF, TOGGLE),
            Value::Null,
            None,
        ),
    )
    .expect("the controller controls it");
    assert!(off.is_success());
    assert!(!light.on_off());

    run_passing_time(eut, &*fixture, controller.decommission(NODE))
        .expect("the controller leaves the device");
    assert!(
        other.set_on_off(endpoint, true),
        "the other administrator keeps the device"
    );
    assert!(light.on_off());
    stop_and_drain(eut, &controller);
}

/// The policy that accepts exactly what an attestation check finds on `light`.
fn accepting_bluetooth_policy(light: &dyn BluetoothLight) -> AttestationPolicy {
    AttestationPolicy::accepting(light.attestation_findings())
}

/// Looks over Bluetooth only and offers both networks of the world, so that the engine has
/// to pick the one the device joins.
fn bluetooth_options(bluetooth: &dyn BluetoothUnderTest) -> CommissioningOptions {
    CommissioningOptions::new()
        .over(SearchOver::Bluetooth)
        .with_network(bluetooth.network(NetworkKind::Thread))
        .with_network(bluetooth.network(NetworkKind::Wifi))
}

/// The `OnOff` value the controller reads from a light that was commissioned over Bluetooth.
fn read_bluetooth_light(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
    light: &dyn BluetoothLight,
) -> Value {
    let path = ConcreteAttributePath::new(light.endpoint(), ON_OFF, ON_OFF_ATTRIBUTE);
    let reports = run_passing_time(eut, fixture, controller.read(node, vec![path.into()]))
        .expect("the read succeeds");
    match &report_for(&reports, path).outcome {
        AttributeOutcome::Value { value, .. } => value.clone(),
        AttributeOutcome::Status(status) => panic!("OnOff was answered with status {status}"),
    }
}

/// The steps reported for `node` among `events`, in the order they came.
fn steps_of(events: &[ControllerEvent], node: NodeId) -> Vec<CommissioningStep> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::CommissioningStep { node: of, step } if *of == node => Some(*step),
            _ => None,
        })
        .collect()
}

/// Pulls the events up to the step that completes the commissioning of `node` and returns
/// every step reported for `node`, that one included.
fn steps_until_complete(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
) -> Vec<CommissioningStep> {
    let (mut events, last) = wait_for_event(eut, fixture, controller, |event| {
        matches!(event, ControllerEvent::CommissioningStep { node: of, step }
            if *of == node && *step == CommissioningStep::Completing)
    });
    events.push(last);
    steps_of(&events, node)
}

/// Rule "Bluetooth is a second way to a device, and optional", the way itself: a light that
/// joins Wi-Fi, one that joins Thread and one with a cable are each commissioned over
/// Bluetooth; the engine picks the network of the device's kind among those on offer, the
/// steps are reported in order with those of Bluetooth and of the network where they belong,
/// the device answers on the network as the node it was made, and the radio is idle again.
pub fn bluetooth_commissioning_gives_the_device_its_network(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let Some(bluetooth) = fixture.bluetooth() else {
        // An engine without Bluetooth has no such way; what it says instead is pinned by
        // `bluetooth_that_is_not_available_is_named_and_the_network_goes_on`.
        stop_and_drain(eut, &started);
        return;
    };
    assert_eq!(
        run(eut, controller.bluetooth()),
        Ok(BluetoothState::Ready),
        "the radio of the fixture is there"
    );

    let networks = [
        LightNetwork::Wifi,
        LightNetwork::Thread,
        LightNetwork::Cable,
    ];
    for (node, network) in (0x21_u64..).map(NodeId::new).zip(networks) {
        let light = bluetooth.light(network);
        let commissioned = run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                light.pairing_target(),
                node,
                accepting_bluetooth_policy(&*light),
                bluetooth_options(&*bluetooth),
            ),
        )
        .unwrap_or_else(|error| panic!("the {network:?} light is commissioned: {error:?}"));
        assert_eq!(commissioned.node, node);

        let steps = steps_until_complete(eut, &*fixture, controller, node);
        assert!(
            steps.windows(2).all(|pair| pair[0] < pair[1]),
            "the steps of the {network:?} light ascend, each once: {steps:?}"
        );
        assert_eq!(
            steps.get(..2),
            Some(
                &[
                    CommissioningStep::Discovering,
                    CommissioningStep::ConnectingBluetooth
                ][..]
            ),
            "the {network:?} light is looked for and connected to over Bluetooth: {steps:?}"
        );
        let network_steps = [
            CommissioningStep::ConfiguringNetwork,
            CommissioningStep::JoiningNetwork,
        ];
        for step in network_steps {
            assert_eq!(
                steps.contains(&step),
                network.kind().is_some(),
                "{step} is a step of a device that joins a network with credentials, and of \
                 no other; the {network:?} light: {steps:?}"
            );
        }

        assert_eq!(
            read_bluetooth_light(eut, &*fixture, controller, node, &*light),
            Value::Bool(false),
            "the {network:?} light answers on the network"
        );
        assert!(
            bluetooth.is_idle(),
            "the commissioning of the {network:?} light left a scan or a connection behind"
        );
    }
    stop_and_drain(eut, &started);
}

/// Rule "Bluetooth is a second way to a device, and optional", without a radio: an engine
/// that has no Bluetooth, or whose adapter is gone, says which it is; looking and
/// commissioning over Bluetooth alone fail with that reason, and over both they go on over
/// the network. An adapter that comes back is used.
pub fn bluetooth_that_is_not_available_is_named_and_the_network_goes_on(
    eut: &dyn ControllerUnderTest,
) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let light = fixture.light();
    let policy = accepting_policy(&*light);
    let bluetooth = fixture.bluetooth();
    let fault = match &bluetooth {
        None => BluetoothFault::NotSupported,
        Some(bluetooth) => {
            bluetooth.unplug();
            BluetoothFault::NoAdapter
        }
    };

    assert_eq!(
        run(eut, controller.bluetooth()),
        Ok(BluetoothState::Unavailable(fault)),
        "the engine says why it has no Bluetooth"
    );
    let window = Duration::from_secs(2);
    assert_refused(
        &run_passing_time(
            eut,
            &*fixture,
            controller.discover_over(
                CommissionableFilter::default(),
                window,
                SearchOver::Bluetooth,
            ),
        ),
        "looking over Bluetooth without a radio",
        |error| *error == Error::BluetoothUnavailable(fault),
    );
    let target = light.pairing_target();
    let by_address = matches!(target, PairingTarget::Address { .. });
    assert_refused(
        &run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                target,
                NODE,
                policy.clone(),
                CommissioningOptions::new().over(SearchOver::Bluetooth),
            ),
        ),
        "commissioning over Bluetooth without a radio",
        |error| {
            if by_address {
                // An address is never looked for over Bluetooth, radio or not.
                matches!(error, Error::InvalidRequest { .. })
            } else {
                *error == Error::BluetoothUnavailable(fault)
            }
        },
    );

    let found = run_passing_time(
        eut,
        &*fixture,
        controller.discover_over(CommissionableFilter::default(), window, SearchOver::Both),
    )
    .expect("looking over both goes on over the network");
    assert!(
        found.iter().all(|device| device.medium == Medium::Network),
        "without a radio nothing is seen over Bluetooth: {found:?}"
    );
    assert!(!found.is_empty(), "the light on the network is seen");
    run_passing_time(
        eut,
        &*fixture,
        controller.commission_with(
            light.pairing_target(),
            NODE,
            policy,
            CommissioningOptions::new().over(SearchOver::Both),
        ),
    )
    .expect("commissioning over both goes on over the network");
    let steps = steps_until_complete(eut, &*fixture, controller, NODE);
    assert!(
        !steps.iter().any(|step| step.is_bluetooth_only()),
        "the refused attempt reported no step, and the other took none of Bluetooth: {steps:?}"
    );
    let (value, _) = read_on_off(eut, controller, NODE, &*light);
    assert_eq!(value, Value::Bool(false));

    if let Some(bluetooth) = &bluetooth {
        bluetooth.plug();
        assert_eq!(
            run(eut, controller.bluetooth()),
            Ok(BluetoothState::Ready),
            "an adapter that comes back is seen"
        );
    }
    stop_and_drain(eut, &started);
}

/// Rule "Bluetooth is a second way to a device, and optional", a device that is not there: a
/// light that is on the network only is not found where only Bluetooth is looked at, the
/// error says so, the radio is idle afterwards, and over both the same light is found.
pub fn bluetooth_device_that_is_not_there_is_not_found(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let light = fixture.light();
    let (Some(bluetooth), PairingTarget::Code(_)) = (fixture.bluetooth(), light.pairing_target())
    else {
        // Without a radio nothing is looked for there, and an address is not looked for.
        stop_and_drain(eut, &started);
        return;
    };
    let policy = accepting_policy(&*light);

    assert_refused(
        &run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                light.pairing_target(),
                NODE,
                policy.clone(),
                CommissioningOptions::new().over(SearchOver::Bluetooth),
            ),
        ),
        "commissioning a device that is not in radio range over Bluetooth",
        |error| *error == Error::DeviceNotFound(NODE),
    );
    assert!(bluetooth.is_idle(), "the search left a scan behind");

    run_passing_time(
        eut,
        &*fixture,
        controller.commission_with(
            light.pairing_target(),
            NODE,
            policy,
            CommissioningOptions::new().over(SearchOver::Both),
        ),
    )
    .expect("over both the light is found on the network");
    assert!(bluetooth.is_idle(), "the search left a scan behind");
    let (value, _) = read_on_off(eut, controller, NODE, &*light);
    assert_eq!(value, Value::Bool(false));
    stop_and_drain(eut, &started);
}

/// Rule "Bluetooth is a second way to a device, and optional", a device nobody has a network
/// for: it is refused with the kind of network it needs before anything of the fabric is
/// installed on it, no step past the look at the device is reported, and it is commissioned
/// at once when the network is offered.
pub fn missing_network_credentials_are_refused_before_the_fabric(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let Some(bluetooth) = fixture.bluetooth() else {
        stop_and_drain(eut, &started);
        return;
    };

    let cases = [
        (LightNetwork::Wifi, NetworkKind::Wifi, NetworkKind::Thread),
        (LightNetwork::Thread, NetworkKind::Thread, NetworkKind::Wifi),
    ];
    for (node, (network, kind, other)) in (0x31_u64..).map(NodeId::new).zip(cases) {
        let light = bluetooth.light(network);
        let policy = accepting_bluetooth_policy(&*light);
        // The network of the other kind is on offer: it is of no use to this device.
        let without = CommissioningOptions::new()
            .over(SearchOver::Bluetooth)
            .with_network(bluetooth.network(other));
        assert_refused(
            &run_passing_time(
                eut,
                &*fixture,
                controller.commission_with(light.pairing_target(), node, policy.clone(), without),
            ),
            "commissioning a device that needs a network nobody offered",
            |error| *error == Error::NetworkCredentialsMissing { node, kind },
        );
        assert!(
            !light.holds_fabric_material(),
            "the refused {network:?} light got something of the fabric"
        );
        assert!(bluetooth.is_idle(), "the refusal left a connection behind");

        run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                light.pairing_target(),
                node,
                policy,
                bluetooth_options(&*bluetooth),
            ),
        )
        .expect("the refused device is commissionable at once");
        let steps = steps_until_complete(eut, &*fixture, controller, node);
        let second = steps
            .iter()
            .rposition(|step| *step == CommissioningStep::Discovering)
            .expect("the second attempt looked for the device");
        let refused = &steps[..second];
        assert!(
            refused
                .iter()
                .all(|step| *step <= CommissioningStep::ReadingDeviceInfo),
            "the refused attempt went past the look at the device: {refused:?}"
        );
        assert_eq!(
            read_bluetooth_light(eut, &*fixture, controller, node, &*light),
            Value::Bool(false)
        );
    }
    stop_and_drain(eut, &started);
}

/// The texts of `network` that must appear nowhere.
fn secrets_of(network: &NetworkCredentials) -> Vec<String> {
    match network {
        NetworkCredentials::Wifi { ssid, password } => {
            vec![ssid.expose().clone(), password.expose().clone()]
        }
        NetworkCredentials::Thread { dataset } => {
            let hex = |upper: bool| {
                dataset
                    .expose()
                    .iter()
                    .map(|byte| {
                        if upper {
                            format!("{byte:02X}")
                        } else {
                            format!("{byte:02x}")
                        }
                    })
                    .collect::<String>()
            };
            vec![hex(false), hex(true), format!("{:?}", dataset.expose())]
        }
    }
}

/// Rule "Bluetooth is a second way to a device, and optional", a network the device cannot
/// join: the error names the kind of network and shows nothing of the credentials, the radio
/// is idle afterwards, and the device is commissioned at once with the right network.
pub fn refused_network_is_named_and_rolled_back(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let Some(bluetooth) = fixture.bluetooth() else {
        stop_and_drain(eut, &started);
        return;
    };

    let cases = [
        (LightNetwork::Wifi, NetworkKind::Wifi),
        (LightNetwork::Thread, NetworkKind::Thread),
    ];
    for (node, (network, kind)) in (0x41_u64..).map(NodeId::new).zip(cases) {
        let light = bluetooth.light(network);
        let policy = accepting_bluetooth_policy(&*light);
        let wrong = bluetooth.refused_network(kind);
        let secrets: Vec<String> = secrets_of(&wrong)
            .into_iter()
            .filter(|secret| !secret.is_empty())
            .collect();
        let refused = run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                light.pairing_target(),
                node,
                policy.clone(),
                CommissioningOptions::new()
                    .over(SearchOver::Bluetooth)
                    .with_network(wrong),
            ),
        );
        assert_refused(
            &refused,
            "commissioning with a network the device cannot join",
            |error| {
                matches!(error, Error::NetworkRefused { node: of, kind: refused, .. }
                    if *of == node && *refused == kind)
            },
        );
        let shown = refused.map_or_else(|error| format!("{error} {error:?}"), |_| String::new());
        for secret in &secrets {
            assert!(
                !shown.contains(secret.as_str()),
                "the error shows the network it was about"
            );
        }
        assert!(bluetooth.is_idle(), "the failure left a connection behind");

        run_passing_time(
            eut,
            &*fixture,
            controller.commission_with(
                light.pairing_target(),
                node,
                policy,
                bluetooth_options(&*bluetooth),
            ),
        )
        .expect("the device is commissionable at once with the right network");
        assert_eq!(
            read_bluetooth_light(eut, &*fixture, controller, node, &*light),
            Value::Bool(false)
        );
    }
    stop_and_drain(eut, &started);
}

/// How long [`wait_for_step`] lets pass between two looks at the events: short, so that a
/// cancel reaches a commissioning in the step it was meant for.
const STEP_WATCH: Duration = Duration::from_millis(5);

/// Waits until the commissioning of `node` reports a step that is `at` or comes after it,
/// and returns that step; `None` when `finished` says that the commissioning ended first.
/// Events of an earlier attempt, which may still be queued, are older than the search this
/// attempt begins with and are skipped.
fn wait_for_step(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
    at: CommissioningStep,
    finished: impl Fn() -> bool,
) -> Option<CommissioningStep> {
    let deadline = std::time::Instant::now() + eut.timeout();
    let mut begun = false;
    loop {
        // Asked before the events are looked at: what a commissioning reported before it
        // ended is still seen.
        let ended = finished();
        let mut waited = true;
        loop {
            let mut event = controller.next_event();
            let mut context = core::task::Context::from_waker(core::task::Waker::noop());
            let core::task::Poll::Ready(event) = event.as_mut().poll(&mut context) else {
                break;
            };
            waited = false;
            let event = event.unwrap_or_else(|error| panic!("the event stream ended ({error})"));
            let ControllerEvent::CommissioningStep { node: of, step } = event else {
                continue;
            };
            if of != node {
                continue;
            }
            begun = begun || step == CommissioningStep::Discovering;
            if begun && step >= at {
                return Some(step);
            }
        }
        if ended {
            return None;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no step from {at} on was reported within {:?}",
            eut.timeout()
        );
        if waited {
            fixture.pass_time(STEP_WATCH);
        }
    }
}

/// Rule "Bluetooth is a second way to a device, and optional", its end: a commissioning over
/// Bluetooth that is cancelled in any of its steps resolves as cancelled, leaves no scan and
/// no connection behind and leaves the device commissionable, which the next attempt shows.
/// A cancel that comes when the device is being told that it is complete may be too late;
/// then the device is commissioned.
pub fn bluetooth_cancel_in_every_step_leaves_nothing_behind(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let controller = &*started;
    let Some(bluetooth) = fixture.bluetooth() else {
        stop_and_drain(eut, &started);
        return;
    };
    let options = bluetooth_options(&*bluetooth);

    let mut light = bluetooth.slow_light(LightNetwork::Wifi);
    for at in CommissioningStep::ALL {
        // A commissioning that was through before the cancel reached it says nothing about
        // the step: it is given back and the step is tried again on a new light. An engine
        // that ignores a cancel is through every time.
        let mut too_late = 0;
        loop {
            let policy = accepting_bluetooth_policy(&*light);
            let (outcome, cancelled_in) = thread::scope(|scope| {
                let target = light.pairing_target();
                let options = options.clone();
                let commissioning = scope.spawn(move || {
                    run(
                        eut,
                        controller.commission_with(target, NODE, policy, options),
                    )
                });
                // The first step that is `at` or comes after it: an engine may leave a step
                // out. Without one the commissioning ended by itself, and how says why.
                let reached = wait_for_step(eut, &*fixture, controller, NODE, at, || {
                    commissioning.is_finished()
                });
                // Whether the cancel still found the commissioning shows in how it ended.
                let _ = run(eut, controller.cancel_commissioning(NODE));
                (
                    commissioning
                        .join()
                        .expect("the commissioning thread ended"),
                    reached,
                )
            });
            let cancelled_in = cancelled_in.map_or_else(
                || String::from("a step that was never reached"),
                |step| step.to_string(),
            );
            match outcome {
                Err(Error::CommissioningCancelled(node)) => {
                    assert_eq!(node, NODE);
                    assert!(
                        bluetooth.is_idle(),
                        "a cancel while {cancelled_in} left a scan or a connection behind"
                    );
                    break;
                }
                Ok(_) => {
                    too_late += 1;
                    assert!(
                        at >= CommissioningStep::FindingOperational || too_late < 4,
                        "a cancel while {cancelled_in} was ignored {too_late} times"
                    );
                    // Too late: the device is commissioned. It is given back, and the
                    // steps that are left are cancelled on a new one.
                    run_passing_time(eut, &*fixture, controller.decommission(NODE))
                        .expect("the device that was commissioned after all is given back");
                    light = bluetooth.slow_light(LightNetwork::Wifi);
                    assert!(
                        bluetooth.is_idle(),
                        "a commissioning that was cancelled too late left a scan or a connection behind"
                    );
                    if at >= CommissioningStep::FindingOperational {
                        break;
                    }
                }
                Err(other) => panic!("a cancel while {cancelled_in} ended with {other:?}"),
            }
        }
    }

    run_passing_time(
        eut,
        &*fixture,
        controller.commission_with(
            light.pairing_target(),
            NODE,
            accepting_bluetooth_policy(&*light),
            options,
        ),
    )
    .expect("the device is commissionable after every cancel");
    assert_eq!(
        read_bluetooth_light(eut, &*fixture, controller, NODE, &*light),
        Value::Bool(false)
    );
    assert!(bluetooth.is_idle());
    stop_and_drain(eut, &started);
}
