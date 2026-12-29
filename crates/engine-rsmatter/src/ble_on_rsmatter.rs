//! Commissioning over Bluetooth on rs-matter, in process: what only this engine can show.
//!
//! The Bluetooth cases of the controller contract run in `controller_on_rsmatter`. These
//! tests add what the contract cannot ask of every engine: a device with one radio, the
//! subscriptions of other devices while a commissioning uses the radio, two commissionings
//! that want the radio at once, and the log. The radio and the lamps are those of
//! [`crate::ble_fake`].

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{
    BluetoothLight as _, DeviceUnderControl as _, LightNetwork,
};
use matter_rs_engine::{
    AttributeOutcome, BluetoothFault, BluetoothState, CommissionableFilter, CommissioningOptions,
    CommissioningStep, ConcreteAttributePath, ControllerEvent, ControllerRunning, Discriminator,
    Error, Medium, MemoryStorage, NetworkCredentials, NetworkKind, NodeId, SearchOver,
    SubscribeRequest, Value,
};

use crate::ble_fake::{BluetoothLamp, LAMP_ENDPOINT, LampKind};
use crate::contract_on_rsmatter::{capture, line_with_a_secret};
use crate::controller::commission::BusyRetry;
use crate::controller_on_rsmatter::{
    COMMISSION_TIMEOUT, Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, PASSCODE, accepting,
    alone, renderings, started, stop,
};

fn lamp(fixture: &Fixture, network: LightNetwork) -> BluetoothLamp {
    BluetoothLamp::new(
        &fixture.air,
        LampKind {
            network,
            drops_link: false,
            slow: false,
        },
    )
}

fn over_bluetooth(fixture: &Fixture) -> CommissioningOptions {
    CommissioningOptions::new()
        .over(SearchOver::Bluetooth)
        .with_network(fixture.air.credentials(NetworkKind::Wifi))
        .with_network(fixture.air.credentials(NetworkKind::Thread))
}

/// The events the controller has for the product right now.
fn pending_events(controller: &dyn ControllerRunning) -> Vec<ControllerEvent> {
    let mut events = Vec::new();
    loop {
        let mut event = controller.next_event();
        let mut context = Context::from_waker(Waker::noop());
        match event.as_mut().poll(&mut context) {
            Poll::Ready(Ok(event)) => events.push(event),
            _ => return events,
        }
    }
}

fn steps(events: &[ControllerEvent], node: NodeId) -> Vec<CommissioningStep> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::CommissioningStep { node: of, step } if *of == node => Some(*step),
            _ => None,
        })
        .collect()
}

fn on_off(controller: &dyn ControllerRunning, node: NodeId) -> Value {
    let path = ConcreteAttributePath::new(LAMP_ENDPOINT, ON_OFF, ON_OFF_ATTRIBUTE);
    let reports = block_on_within(controller.read(node, vec![path.into()]), COMMISSION_TIMEOUT)
        .expect("the lamp answers on the network");
    match &reports[0].outcome {
        AttributeOutcome::Value { value, .. } => value.clone(),
        AttributeOutcome::Status(status) => panic!("OnOff was answered with status {status}"),
    }
}

/// A device with one radio for Bluetooth and its network is gone from Bluetooth the moment
/// it is told to join, and never says whether it did. The controller takes the lost link
/// for what it is, finds the device on the network and completes the commissioning there.
#[test]
fn a_lamp_that_drops_bluetooth_to_join_is_found_on_the_network() {
    const NODE: NodeId = NodeId::new(0x51);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = BluetoothLamp::new(
        &fixture.air,
        LampKind {
            network: LightNetwork::Wifi,
            drops_link: true,
            slow: false,
        },
    );

    let commissioned = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect("the lamp is commissioned");
    assert_eq!(commissioned.node, NODE);
    assert!(lamp.joined(), "the lamp is on its network");
    assert!(!lamp.advertises(), "a commissioned lamp advertises no more");
    assert!(fixture.air.is_idle(), "the radio is idle again");

    let reported = steps(&pending_events(&*controller), NODE);
    assert!(
        reported.windows(2).all(|pair| pair[0] < pair[1]),
        "{reported:?}"
    );
    for step in [
        CommissioningStep::ConnectingBluetooth,
        CommissioningStep::ConfiguringNetwork,
        CommissioningStep::JoiningNetwork,
        CommissioningStep::FindingOperational,
        CommissioningStep::Completing,
    ] {
        assert!(reported.contains(&step), "{step} in {reported:?}");
    }
    assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
    stop(&*node);
}

/// A commissioning over Bluetooth takes nothing from the devices the controller has: while
/// one runs, a light on the network reports every change of its value to its subscription
/// as quickly as ever, and the subscription is not lost.
#[test]
fn a_commissioning_over_bluetooth_disturbs_no_subscription() {
    const ON_NETWORK: NodeId = NodeId::new(0x52);
    const OVER_BLUETOOTH: NodeId = NodeId::new(0x53);
    /// How long a report may take. On the loopback it takes milliseconds; a transport that
    /// waited for the radio would take the seconds of a retransmission.
    const PROMPT: Duration = Duration::from_millis(1500);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    block_on_within(
        controller.commission(light.pairing_target(), ON_NETWORK, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light on the network is commissioned");
    let request = SubscribeRequest {
        attributes: vec![ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE).into()],
        events: vec![],
        min_interval: Duration::ZERO,
        max_interval: Duration::from_secs(600),
        event_min: None,
        keep_subscriptions: false,
    };
    let subscription = block_on_within(
        controller.subscribe(ON_NETWORK, request),
        COMMISSION_TIMEOUT,
    )
    .expect("the light accepts the subscription");
    pending_events(&*controller);

    let lamp = lamp(&fixture, LightNetwork::Wifi);
    let mut commissioning = controller.commission_with(
        lamp.pairing_target(),
        OVER_BLUETOOTH,
        accepting(),
        over_bluetooth(&fixture),
    );
    let mut context = Context::from_waker(Waker::noop());
    let mut on = false;
    let mut changes = 0;
    let mut seen_steps = Vec::new();
    let began = Instant::now();
    let commissioned = loop {
        if let Poll::Ready(result) = commissioning.as_mut().poll(&mut context) {
            break result;
        }
        assert!(
            began.elapsed() < COMMISSION_TIMEOUT,
            "the commissioning hangs"
        );
        // The light changes, and its report is waited for.
        on = !on;
        light.set_on_off(on);
        changes += 1;
        let changed = Instant::now();
        let mut reported = false;
        while !reported {
            assert!(
                changed.elapsed() < PROMPT,
                "change {changes} was not reported within {PROMPT:?}, during {seen_steps:?}"
            );
            for event in pending_events(&*controller) {
                match event {
                    ControllerEvent::Report {
                        subscription: of,
                        attributes,
                        ..
                    } if of == subscription => {
                        reported |= attributes
                            .iter()
                            .any(|report| report.value() == Some(&Value::Bool(on)));
                    }
                    ControllerEvent::SubscriptionLost { .. } => {
                        panic!("the subscription was lost during {seen_steps:?}")
                    }
                    ControllerEvent::CommissioningStep { step, .. } => seen_steps.push(step),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    };
    commissioned.expect("the lamp is commissioned over Bluetooth");
    assert!(
        changes >= 5,
        "only {changes} changes were reported while the commissioning ran"
    );
    assert_eq!(on_off(&*controller, OVER_BLUETOOTH), Value::Bool(false));
    stop(&*node);
}

/// The radio serves one commissioning at a time. Two that are asked for at once both end
/// well, one after the other: the second waits for the radio instead of failing. The fake
/// radio panics when it is asked to connect while it scans or holds a link.
#[test]
fn a_second_commissioning_waits_for_the_radio() {
    const FIRST: NodeId = NodeId::new(0x54);
    const SECOND: NodeId = NodeId::new(0x55);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamps = [
        lamp(&fixture, LightNetwork::Wifi),
        lamp(&fixture, LightNetwork::Thread),
    ];
    let mut first = controller.commission_with(
        lamps[0].pairing_target(),
        FIRST,
        accepting(),
        over_bluetooth(&fixture),
    );
    let mut second = controller.commission_with(
        lamps[1].pairing_target(),
        SECOND,
        accepting(),
        over_bluetooth(&fixture),
    );
    let mut context = Context::from_waker(Waker::noop());
    let began = Instant::now();
    let mut results = [None, None];
    while results.iter().any(Option::is_none) {
        assert!(
            began.elapsed() < COMMISSION_TIMEOUT,
            "a commissioning hangs"
        );
        if results[0].is_none()
            && let Poll::Ready(result) = first.as_mut().poll(&mut context)
        {
            results[0] = Some(result);
        }
        if results[1].is_none()
            && let Poll::Ready(result) = second.as_mut().poll(&mut context)
        {
            results[1] = Some(result);
        }
        thread::sleep(Duration::from_millis(2));
    }
    for (result, name) in results.into_iter().zip(["first", "second"]) {
        result
            .expect("polled until it was there")
            .unwrap_or_else(|error| panic!("the {name} lamp is commissioned: {error}"));
    }
    assert!(fixture.air.is_idle());
    assert_eq!(on_off(&*controller, FIRST), Value::Bool(false));
    assert_eq!(on_off(&*controller, SECOND), Value::Bool(false));
    stop(&*node);
}

/// A lamp that is busy with another controller when it is reached over Bluetooth is asked again
/// over the same link, and is commissioned once it is free.
#[test]
fn a_busy_lamp_is_asked_again_over_bluetooth() {
    const NODE: NodeId = NodeId::new(0x57);
    let fixture = Fixture::coming_back(BusyRetry {
        interval: embassy_time::Duration::from_millis(200),
        limit: embassy_time::Duration::from_secs(60),
    });
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    lamp.set_busy(true);

    let commissioning = controller.commission_with(
        lamp.pairing_target(),
        NODE,
        accepting(),
        over_bluetooth(&fixture),
    );
    loop {
        let event = block_on_within(controller.next_event(), COMMISSION_TIMEOUT)
            .expect("the commissioning reports its steps");
        if matches!(event, ControllerEvent::CommissioningStep { step, .. }
            if step == CommissioningStep::WaitingForDevice)
        {
            break;
        }
    }
    lamp.set_busy(false);
    block_on_within(commissioning, COMMISSION_TIMEOUT).expect("the lamp is commissioned");
    assert!(fixture.air.is_idle(), "the radio is idle again");
    assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
    stop(&*node);
}

/// A lamp that stays busy is named so, and the radio is free afterwards.
#[test]
fn a_lamp_that_stays_busy_is_named_as_busy() {
    const NODE: NodeId = NodeId::new(0x58);
    let fixture = Fixture::coming_back(BusyRetry {
        interval: embassy_time::Duration::from_millis(200),
        limit: embassy_time::Duration::from_secs(1),
    });
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    lamp.set_busy(true);

    let result = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        COMMISSION_TIMEOUT,
    );
    assert!(
        matches!(&result, Err(Error::CommissioningFailed { step, reason, .. })
            if *step == CommissioningStep::WaitingForDevice && reason.contains("busy")),
        "{result:?}"
    );
    assert!(fixture.air.is_idle(), "the radio is idle again");
    stop(&*node);
}

/// A discovery lists what advertises over Bluetooth as such, and one over both lists the
/// devices of both; a device on the network is commissioned there when both are looked at,
/// without a step of Bluetooth.
#[test]
fn both_ways_are_looked_at_and_told_apart() {
    const NODE: NodeId = NodeId::new(0x56);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    let light = Light::new();
    let window = Duration::from_secs(2);

    let filter = |discriminator| CommissionableFilter {
        discriminator: Some(Discriminator::Long(discriminator)),
        ..CommissionableFilter::default()
    };
    let over_bluetooth = block_on_within(
        controller.discover_over(filter(lamp.discriminator()), window, SearchOver::Bluetooth),
        COMMISSION_TIMEOUT,
    )
    .expect("the radio is there");
    assert_eq!(over_bluetooth.len(), 1, "{over_bluetooth:?}");
    assert_eq!(over_bluetooth[0].medium, Medium::Bluetooth);
    assert_eq!(over_bluetooth[0].instance_name, lamp.peripheral());
    assert_eq!(over_bluetooth[0].discriminator, lamp.discriminator());
    assert!(over_bluetooth[0].addresses.is_empty());
    assert!(fixture.air.is_idle(), "the discovery stopped its scan");

    let both = block_on_within(
        controller.discover_over(CommissionableFilter::default(), window, SearchOver::Both),
        COMMISSION_TIMEOUT,
    )
    .expect("both are there");
    assert!(
        both.iter().any(|device| device.medium == Medium::Bluetooth
            && device.discriminator == lamp.discriminator())
    );
    assert!(
        both.iter().any(|device| device.medium == Medium::Network
            && device.discriminator == light.discriminator())
    );
    // The lamp is on no network yet: it is not seen there.
    let on_network = block_on_within(
        controller.discover(filter(lamp.discriminator()), window),
        COMMISSION_TIMEOUT,
    )
    .expect("the network is there");
    assert_eq!(on_network, Vec::new());

    pending_events(&*controller);
    block_on_within(
        controller.commission_with(
            light.pairing_target(),
            NODE,
            accepting(),
            CommissioningOptions::new().over(SearchOver::Both),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect("the light on the network is commissioned");
    let reported = steps(&pending_events(&*controller), NODE);
    assert!(
        !reported.iter().any(|step| step.is_bluetooth_only()),
        "{reported:?}"
    );
    assert!(fixture.air.is_idle());

    // Without the adapter the state says so, a discovery over both lists the network, and
    // one over Bluetooth only fails.
    fixture.air.unplug();
    assert_eq!(
        block_on_within(controller.bluetooth(), COMMISSION_TIMEOUT),
        Ok(BluetoothState::Unavailable(BluetoothFault::NoAdapter))
    );
    assert_eq!(
        block_on_within(
            controller.discover_over(
                CommissionableFilter::default(),
                window,
                SearchOver::Bluetooth
            ),
            COMMISSION_TIMEOUT,
        ),
        Err(Error::BluetoothUnavailable(BluetoothFault::NoAdapter))
    );
    block_on_within(
        controller.discover_over(CommissionableFilter::default(), window, SearchOver::Both),
        COMMISSION_TIMEOUT,
    )
    .expect("the network is still there");
    stop(&*node);
}

/// A radio on another machine can go away at any moment. Whenever it does while a
/// commissioning needs it, the commissioning fails at the step it was in and says that the
/// radio went away; nothing of it stays behind in the controller or at the radio, which the
/// next attempt of the same controller for the same node shows. From the moment the device
/// is told to join its network the radio is not needed any more: the controller looks for
/// the device on the network, whatever became of the radio.
///
/// Every attempt gets a lamp from the factory: what a device keeps of a commissioning that
/// broke off is the device's business (its fail-safe), not the controller's.
#[test]
fn a_radio_that_goes_away_at_any_moment_is_named_and_leaves_nothing_behind() {
    const NODE: NodeId = NodeId::new(0x71);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let mut context = Context::from_waker(Waker::noop());

    let mut failed_at = Vec::new();
    let mut after = 0_u32;
    // Until the radio goes away so late that the commissioning has no more use for it.
    loop {
        let lamp = lamp(&fixture, LightNetwork::Wifi);
        pending_events(&*controller);
        fixture.air.lose_after(after);
        let mut attempt = controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        );
        let began = Instant::now();
        let mut joining = false;
        let mut given_up = false;
        let result = loop {
            if let Poll::Ready(result) = attempt.as_mut().poll(&mut context) {
                break result;
            }
            assert!(
                began.elapsed() < COMMISSION_TIMEOUT,
                "after {after}: the commissioning hangs"
            );
            joining |= steps(&pending_events(&*controller), NODE)
                .contains(&CommissioningStep::JoiningNetwork);
            // The radio went away after the device was told to join: the controller looks
            // for it on the network, for as long as a device may take to get there. This
            // lamp never heard of its network; the test does not wait for that to show.
            if joining && fixture.air.is_gone() && !given_up {
                given_up = true;
                block_on_within(controller.cancel_commissioning(NODE), COMMISSION_TIMEOUT)
                    .expect("a commissioning that runs is cancelled");
            }
            thread::sleep(Duration::from_millis(2));
        };
        drop(attempt);
        fixture.air.come_back();
        assert!(fixture.air.is_idle(), "after {after}: the radio is in use");
        match result {
            // It went away when nothing was asked of it any more.
            Ok(_) => break,
            Err(Error::CommissioningCancelled(cancelled)) if given_up => {
                assert_eq!(cancelled, NODE);
                break;
            }
            Err(Error::CommissioningFailed {
                node: failed,
                step,
                reason,
            }) => {
                assert_eq!(failed, NODE);
                assert!(
                    reason.contains("the Bluetooth radio went away"),
                    "after {after} at {step}: {reason}"
                );
                assert!(!joining, "after {after}: failed at {step} while joining");
                if failed_at.last() != Some(&step) {
                    failed_at.push(step);
                }
            }
            // Gone before the commissioning began to use it: there is no radio.
            Err(Error::BluetoothUnavailable(BluetoothFault::NoRemoteRadio)) => {
                assert_eq!(
                    after, 0,
                    "only the first thing asked is whether it is there"
                );
            }
            Err(other) => panic!("after {after}: {other}"),
        }
        assert!(!lamp.joined(), "after {after}: the lamp joined its network");
        after += 1;
        assert!(
            after < 2_000,
            "the commissioning never needs the radio less"
        );
    }

    // The steps the radio went away in are in the order of a commissioning, and they are
    // the ones that use it.
    assert!(
        failed_at.windows(2).all(|pair| pair[0] < pair[1]),
        "{failed_at:?}"
    );
    for step in [
        CommissioningStep::ConnectingBluetooth,
        CommissioningStep::EstablishingPase,
        CommissioningStep::ConfiguringNetwork,
    ] {
        assert!(failed_at.contains(&step), "{step} in {failed_at:?}");
    }

    // Nothing of all that is left: the same node id is commissioned as if for the first
    // time.
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    let commissioned = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect("the lamp is commissioned with the radio back");
    assert_eq!(commissioned.node, NODE);
    assert!(lamp.joined(), "the lamp is on its network");
    assert!(fixture.air.is_idle(), "the radio is idle again");
    assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
    stop(&*node);
}

/// On a weak signal a link drops after a few packets. Until the passcode session stands
/// nothing is lost with it: the controller connects again and the commissioning goes on,
/// whether the link dropped in the handshake of the transport or while the passcode was
/// checked. Once the session stands a drop ends the attempt, and says why.
#[test]
fn a_link_that_drops_before_the_passcode_session_is_made_again() {
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let mut after = 0;
    let (step, reason) = loop {
        // A lamp from the factory each time: the last one may still be busy with the
        // session of the link that dropped.
        let lamp = lamp(&fixture, LightNetwork::Wifi);
        let id = NodeId::new(0x80 + u64::try_from(after).expect("a small number"));
        let before = fixture.air.connects();
        fixture.air.drop_next_link_after(after);
        let result = block_on_within(
            controller.commission_with(
                lamp.pairing_target(),
                id,
                accepting(),
                over_bluetooth(&fixture),
            ),
            COMMISSION_TIMEOUT,
        );
        assert!(fixture.air.is_idle(), "after {after}: the radio is in use");
        let links = fixture.air.connects() - before;
        match result {
            Ok(_) => {
                assert_eq!(links, 2, "after {after}: the link did not drop");
                assert!(lamp.joined(), "after {after}: the lamp is on its network");
            }
            Err(Error::CommissioningFailed { step, reason, .. }) => {
                assert_eq!(links, 1, "after {after} at {step}: connected again");
                break (step, reason);
            }
            Err(other) => panic!("after {after}: {other}"),
        }
        after += 1;
    };
    // The handshake is one write; the passcode session takes several.
    assert!(after > 2, "a drop after {after} writes ended the attempt");
    assert!(
        step > CommissioningStep::EstablishingPase,
        "{step}: {reason}"
    );
    assert!(reason.contains("0x0e"), "{reason}");
    stop(&*node);
}

/// A device whose link keeps dropping is given up when the time for connecting is over, at
/// the step it was in and with the reason, and the radio is free.
#[test]
fn a_link_that_keeps_dropping_is_given_up_in_time() {
    const NODE: NodeId = NodeId::new(0x91);
    let fixture = Fixture::connecting_for(embassy_time::Duration::from_secs(3));
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    fixture.air.drop_every_link_after(0);
    let failed = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect_err("no link holds");
    match &failed {
        Error::CommissioningFailed { node, step, reason } => {
            assert_eq!(*node, NODE);
            assert_eq!(*step, CommissioningStep::ConnectingBluetooth);
            assert!(reason.contains("0x0e"), "{reason}");
        }
        other => panic!("{other}"),
    }
    assert!(fixture.air.connects() > 1, "it was connected to once");
    assert!(fixture.air.is_idle(), "the radio is idle again");
    assert!(!lamp.holds_fabric_material(), "the lamp has a fabric");
    stop(&*node);
}

/// A cancel ends a commissioning that is connecting again at once, whatever time is left.
#[test]
fn a_cancel_ends_connecting_again() {
    const NODE: NodeId = NodeId::new(0x92);
    let fixture = Fixture::connecting_for(embassy_time::Duration::from_secs(3600));
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    fixture.air.drop_every_link_after(0);
    let mut commissioning = controller.commission_with(
        lamp.pairing_target(),
        NODE,
        accepting(),
        over_bluetooth(&fixture),
    );
    let mut context = Context::from_waker(Waker::noop());
    let began = Instant::now();
    while fixture.air.connects() < 3 {
        assert!(
            commissioning.as_mut().poll(&mut context).is_pending(),
            "the commissioning is over"
        );
        assert!(
            began.elapsed() < COMMISSION_TIMEOUT,
            "it is not connected to again"
        );
        thread::sleep(Duration::from_millis(2));
    }
    block_on_within(controller.cancel_commissioning(NODE), COMMISSION_TIMEOUT)
        .expect("a commissioning that runs is cancelled");
    assert!(matches!(
        block_on_within(commissioning, COMMISSION_TIMEOUT),
        Err(Error::CommissioningCancelled(NODE))
    ));
    let connects = fixture.air.connects();
    assert!(fixture.air.is_idle(), "the radio is idle again");
    // The next one begins at once and has the radio to itself: nothing goes on behind it.
    fixture.air.drop_next_link_after(0);
    block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect("the lamp is commissioned");
    assert_eq!(fixture.air.connects(), connects + 2);
    stop(&*node);
}

/// No log line, at any level, carries the name or the password of a Wi-Fi network, a Thread
/// dataset, a passcode or a pairing code, and neither does an error: with a commissioning
/// over Bluetooth for each kind of network, one whose network the device refuses and one
/// that is offered no network.
#[test]
fn bluetooth_logs_contain_no_secret() {
    alone(
        "ble_on_rsmatter::bluetooth_logs_contain_no_secret",
        bluetooth_logs_case,
    );
}

fn bluetooth_logs_case() {
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let wrong = NetworkCredentials::wifi("another-network-6021", "another-password-1414");

    let mut codes = vec![PASSCODE.to_string()];
    let mut errors = Vec::new();
    for (id, network) in [(0x57_u64, LightNetwork::Wifi), (0x58, LightNetwork::Thread)] {
        let lamp = lamp(&fixture, network);
        codes.push(lamp.qr_text());
        block_on_within(
            controller.commission_with(
                lamp.pairing_target(),
                NodeId::new(id),
                accepting(),
                over_bluetooth(&fixture),
            ),
            COMMISSION_TIMEOUT,
        )
        .expect("the lamp is commissioned");
    }
    let lamp = lamp(&fixture, LightNetwork::Wifi);
    codes.push(lamp.qr_text());
    let refused = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NodeId::new(0x59),
            accepting(),
            CommissioningOptions::new()
                .over(SearchOver::Bluetooth)
                .with_network(wrong.clone()),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect_err("the lamp cannot join that network");
    assert!(matches!(refused, Error::NetworkRefused { .. }), "{refused}");
    errors.push(format!("{refused} {refused:?}"));
    let missing = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NodeId::new(0x59),
            accepting(),
            CommissioningOptions::new()
                .over(SearchOver::Bluetooth)
                .with_network(fixture.air.credentials(NetworkKind::Thread)),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect_err("the lamp is offered no Wi-Fi network");
    assert!(
        matches!(missing, Error::NetworkCredentialsMissing { .. }),
        "{missing}"
    );
    errors.push(format!("{missing} {missing:?}"));
    errors.push(format!("{:?} {wrong:?}", over_bluetooth(&fixture)));
    stop(&*node);

    let mut secrets: Vec<String> = codes;
    let mut binary = fixture.air.secrets().to_vec();
    binary.push(b"another-network-6021".to_vec());
    binary.push(b"another-password-1414".to_vec());
    for bytes in &binary {
        secrets.extend(renderings(bytes));
        secrets.push(String::from_utf8_lossy(bytes).into_owned());
    }
    for text in &errors {
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "secret in {text}");
        }
    }
    let lines = capture.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("DEBUG") && line.contains("over Bluetooth")),
        "the commissioning over Bluetooth logged nothing at debug"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("did not join the wifi network")),
        "the refused network is not in the log"
    );
    assert_eq!(
        line_with_a_secret(&lines, &secrets),
        None,
        "a secret in a log line"
    );
}

/// The variable that names the bus of the test below.
#[cfg(all(feature = "ble", target_os = "linux"))]
const BLUEZ_BUS: &str = "MATTER_RS_TEST_BLUEZ_BUS";

/// The radio of this machine for real, as far as the engine can tell: the engine talks to a
/// `BlueZ` over D-Bus, scans with one adapter, finds the lamp that rs-matter's own GATT
/// peripheral advertises on another, connects, and commissions it. The `BlueZ` is the mock
/// `bluezoo` with two virtual adapters on a bus of its own, so no Bluetooth hardware and
/// no Bluetooth of the machine is touched: the test takes its bus from the environment and
/// never falls back to the system bus.
#[cfg(all(feature = "ble", target_os = "linux"))]
#[test]
#[ignore = "needs bluezoo with two virtual adapters on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
fn a_lamp_is_commissioned_through_the_bluetooth_service_of_linux() {
    use crate::ble::BluezRadio;
    use crate::ble_fake::OnBluez;

    const NODE: NodeId = NodeId::new(0x5A);
    const TIMEOUT: Duration = Duration::from_secs(150);
    // Installed for what it remembers: the last lines say why a commissioning failed.
    let _ = capture();
    let bus = std::env::var(BLUEZ_BUS)
        .unwrap_or_else(|_| panic!("{BLUEZ_BUS} names no bus; the system bus is never used"));
    let radio = BluezRadio::new().on_bus(bus.as_str()).with_adapter("hci1");
    let fixture = Fixture::on_radio(Arc::new(radio));
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    assert_eq!(
        block_on_within(controller.bluetooth(), TIMEOUT),
        Ok(BluetoothState::Ready)
    );
    let lamp = BluetoothLamp::on_bluez(
        &fixture.air,
        LampKind {
            network: LightNetwork::Wifi,
            drops_link: false,
            slow: false,
        },
        OnBluez {
            bus,
            adapter: String::from("hci0"),
        },
    );

    let commissioned = block_on_within(
        controller.commission_with(
            lamp.pairing_target(),
            NODE,
            accepting(),
            over_bluetooth(&fixture),
        ),
        TIMEOUT,
    )
    .unwrap_or_else(|error| {
        panic!(
            "the lamp is not commissioned: {error}\n{}",
            capture().recent()
        )
    });
    assert_eq!(commissioned.node, NODE);
    assert!(lamp.joined(), "the lamp is on its network");
    let reported = steps(&pending_events(&*controller), NODE);
    for step in [
        CommissioningStep::ConnectingBluetooth,
        CommissioningStep::ConfiguringNetwork,
        CommissioningStep::JoiningNetwork,
        CommissioningStep::Completing,
    ] {
        assert!(reported.contains(&step), "{step} in {reported:?}");
    }
    assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
    stop(&*node);
}

/// The directory the lamp below leaves its pairing code in and is told to stop through.
#[cfg(all(feature = "ble", target_os = "linux"))]
const LAMP_DIRECTORY: &str = "MATTER_RS_TEST_LAMP_DIR";

/// The kind of network the lamp below asks for: `thread`, or `wifi`, which it also is
/// without the variable.
#[cfg(all(feature = "ble", target_os = "linux"))]
const LAMP_NETWORK: &str = "MATTER_RS_TEST_LAMP_NETWORK";

/// The lamp of the test above on its own, for a controller in another process: the service
/// binary, which the interoperability harness operates through its command line and its
/// management API. The lamp advertises on the adapter `hci0` of the `bluezoo` on the bus of
/// the environment, writes the text of its QR code into the file `code` of the directory the
/// environment names, and stays until a file `stop` appears there. It passes when it was
/// commissioned by then: it is on its network and holds a fabric. The network it asks for is
/// the Wi-Fi network of its world, or the Thread network when the environment says so.
#[cfg(all(feature = "ble", target_os = "linux"))]
#[test]
#[ignore = "needs bluezoo on a private bus (MATTER_RS_TEST_BLUEZ_BUS), a directory (MATTER_RS_TEST_LAMP_DIR) and a controller"]
fn a_lamp_waits_on_the_bluetooth_service_of_linux_for_a_controller() {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::{fs, io::Write as _, path::PathBuf};

    use crate::ble_fake::{Air, OnBluez};

    const PATIENCE: Duration = Duration::from_secs(1200);
    let bus = std::env::var(BLUEZ_BUS)
        .unwrap_or_else(|_| panic!("{BLUEZ_BUS} names no bus; the system bus is never used"));
    let directory = PathBuf::from(
        std::env::var(LAMP_DIRECTORY).unwrap_or_else(|_| panic!("{LAMP_DIRECTORY} is not set")),
    );
    let network = match std::env::var(LAMP_NETWORK).as_deref() {
        Err(_) | Ok("wifi") => LightNetwork::Wifi,
        Ok("thread") => LightNetwork::Thread,
        Ok(other) => panic!("{LAMP_NETWORK} is `wifi` or `thread`, not {other:?}"),
    };
    let lamp = BluetoothLamp::on_bluez(
        &Air::new(),
        LampKind {
            network,
            drops_link: false,
            slow: false,
        },
        OnBluez {
            bus,
            adapter: String::from("hci0"),
        },
    );
    // Written under another name and renamed, so that whoever finds the file finds all of it.
    let unfinished = directory.join("code.new");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&unfinished)
        .and_then(|mut file| file.write_all(lamp.qr_text().as_bytes()))
        .expect("the code is written");
    fs::rename(&unfinished, directory.join("code")).expect("the code is in place");

    let started = Instant::now();
    while !directory.join("stop").exists() {
        assert!(started.elapsed() < PATIENCE, "nobody stopped the lamp");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(lamp.joined(), "the lamp is not on its network");
    assert!(lamp.holds_fabric_material(), "the lamp has no fabric");
}
