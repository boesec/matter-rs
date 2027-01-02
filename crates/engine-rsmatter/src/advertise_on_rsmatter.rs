//! The node on Bluetooth, on rs-matter, in process: what only this engine can show.
//!
//! The cases every engine has to pass ("advertising follows the window") run in
//! `contract_on_rsmatter`. These tests add what the contract cannot ask of every engine: the
//! QR code, the pause before a radio is asked again, the commissioner that does nothing, the
//! second one, and, with the controller in the build, a commissioning between two nodes of
//! this crate: the passcode session over Bluetooth, everything after it over the network.
//! The radio is the one of [`crate::beacon_fake`]; the tests at the end use the mock of the
//! Bluetooth service of Linux instead.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::testing::block_on;
use matter_rs_engine::{
    BluetoothAdvertising, BluetoothFault, MemoryStorage, NodeIdentity, Running, Window,
};
use rs_matter::pairing::DiscoveryCapabilities;
use rs_matter::pairing::qr::QrPayload;

use crate::advertise::Patience;
use crate::beacon_fake::FakeBeacon;
use crate::ble::RadioError;
use crate::contract_on_rsmatter::{identity, start};
use crate::engine::RsMatterEngine;
use crate::pairing::{pairing_info_for, pairing_info_with_bluetooth};

/// How long a test waits for what it expects.
const WAIT: Duration = Duration::from_secs(20);

/// The times of a node under test: short, so that a test of them takes no minute.
pub(crate) fn short_patience() -> Patience {
    Patience {
        retry: embassy_time::Duration::from_millis(200),
        handshake: embassy_time::Duration::from_millis(400),
        session: embassy_time::Duration::from_millis(1500),
        check: embassy_time::Duration::from_millis(50),
    }
}

/// A node's times with only the pause after a failure shortened: a commissioner gets the
/// time it has in the field.
pub(crate) fn quick_retry() -> Patience {
    Patience {
        retry: embassy_time::Duration::from_millis(200),
        ..Patience::default()
    }
}

fn engine_with(beacon: &Arc<FakeBeacon>, patience: Patience) -> RsMatterEngine {
    crate::contract_on_rsmatter::engine()
        .with_beacon(Arc::clone(beacon) as Arc<dyn crate::ble::Beacon>)
        .with_advertising_patience(patience)
        .with_host_network(without_a_network())
}

#[track_caller]
/// What says that the host has no network, for a node that is to advertise although the
/// host of this test run is on one, which the tests need.
pub(crate) fn without_a_network() -> crate::hostnet::Judge {
    Arc::new(|| false)
}

pub(crate) fn wait_until(what: &str, holds: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !holds() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn state(node: &dyn Running) -> BluetoothAdvertising {
    block_on(node.bluetooth_advertising()).expect("the node says what it does")
}

#[track_caller]
pub(crate) fn wait_for_state(node: &dyn Running, expected: BluetoothAdvertising) {
    let end = Instant::now() + WAIT;
    loop {
        let state = state(node);
        if state == expected {
            return;
        }
        assert!(
            Instant::now() < end,
            "the node says {state:?} and never {expected:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// What the QR code `text` says about where the node is found.
pub(crate) fn found_over(text: &str) -> DiscoveryCapabilities {
    let mut buffer = [0_u8; 128];
    QrPayload::parse(text, &mut buffer)
        .expect("a QR text")
        .discovery_capabilities()
}

/// The first packet of a commissioner: the handshake request of the transport protocol,
/// for version 4, the packet size of the fake and a window of five.
const HANDSHAKE_REQUEST: [u8; 9] = [0x65, 0x6C, 0x04, 0x00, 0x00, 0x00, 0xF7, 0x00, 0x05];

/// Whether `packet` is the answer to [`HANDSHAKE_REQUEST`].
fn is_handshake_response(packet: &[u8]) -> bool {
    packet.len() == 6 && packet[..2] == [0x65, 0x6C] && packet[2] == 0x04
}

/// The QR code names Bluetooth exactly where the node advertises there, and the network
/// stays named. Everything else in the code, and the manual code, are what they are without
/// Bluetooth; a node with the feature and without a beacon is what it is without the
/// feature.
#[test]
fn the_qr_code_names_bluetooth_only_where_the_node_advertises() {
    let plain = pairing_info_for(&identity()).unwrap();
    let on_air = pairing_info_with_bluetooth(&identity()).unwrap();
    assert_eq!(
        found_over(plain.qr_text.expose()),
        DiscoveryCapabilities::IP
    );
    assert_eq!(
        found_over(on_air.qr_text.expose()),
        DiscoveryCapabilities::IP | DiscoveryCapabilities::BLE
    );
    assert_eq!(on_air.manual_code.expose(), plain.manual_code.expose());
    assert_eq!(on_air.discriminator, plain.discriminator);
    let mut buffers = ([0_u8; 128], [0_u8; 128]);
    let with = QrPayload::parse(on_air.qr_text.expose(), &mut buffers.0).unwrap();
    let without = QrPayload::parse(plain.qr_text.expose(), &mut buffers.1).unwrap();
    assert_eq!(with.passcode(), without.passcode());
    assert_eq!(with.discriminator(), without.discriminator());
    assert_eq!((with.vid(), with.pid()), (without.vid(), without.pid()));
    assert_eq!(with.version(), without.version());

    // A running node says the same as the functions that need none.
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let said = block_on(node.pairing_info()).unwrap();
    assert_eq!(said.qr_text.expose(), on_air.qr_text.expose());
    assert_eq!(said.manual_code.expose(), on_air.manual_code.expose());
    block_on(node.stop()).unwrap();

    let engine = crate::contract_on_rsmatter::engine();
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let said = block_on(node.pairing_info()).unwrap();
    assert_eq!(said.qr_text.expose(), plain.qr_text.expose());
    assert_eq!(state(&*node), BluetoothAdvertising::Off);
    block_on(node.stop()).unwrap();

    // A node that was told to advertise and whose host has a network is not on the air,
    // and its code does not send a commissioner there.
    let engine = crate::contract_on_rsmatter::engine()
        .with_beacon(FakeBeacon::new() as Arc<dyn crate::ble::Beacon>)
        .with_host_network(Arc::new(|| true));
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    let said = block_on(node.pairing_info()).unwrap();
    assert_eq!(said.qr_text.expose(), plain.qr_text.expose());
    block_on(node.stop()).unwrap();
}

/// A node that was asked to advertise and has nothing to advertise with says why, such as
/// a radio that is only lent, and is otherwise the node without Bluetooth.
#[test]
fn a_node_without_a_beacon_says_why_it_does_not_advertise() {
    let plain = pairing_info_for(&identity()).unwrap();
    for why in [BluetoothFault::RemoteRadio, BluetoothFault::NotSupported] {
        let engine = crate::contract_on_rsmatter::engine().without_beacon(why);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        assert_eq!(state(&*node), BluetoothAdvertising::Unavailable(why));
        let said = block_on(node.pairing_info()).unwrap();
        assert_eq!(said.qr_text.expose(), plain.qr_text.expose());
        block_on(node.close_commissioning_window()).unwrap();
        assert_eq!(state(&*node), BluetoothAdvertising::Unavailable(why));
        block_on(node.stop()).unwrap();
    }
    assert_eq!(BluetoothFault::RemoteRadio.name(), "remote-radio");
}

/// What the node advertises is what the specification asks of a commissionable device: its
/// discriminator, its vendor and its product.
#[test]
fn the_advertisement_carries_the_identity_of_the_node() {
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    let advertised = beacon.advertised().expect("the node is on the air");
    let identity: NodeIdentity = identity();
    assert_eq!(advertised.discriminator, identity.discriminator);
    assert_eq!(advertised.vendor_id, identity.vendor_id.raw());
    assert_eq!(advertised.product_id, identity.product_id.raw());
    block_on(node.stop()).unwrap();
}

/// A node that stops takes itself off the air in an orderly way, not by leaving the radio
/// to clean up after it.
#[test]
fn a_node_that_stops_takes_itself_off_the_air() {
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    assert!(beacon.serves());
    block_on(node.stop()).unwrap();
    assert!(!beacon.serves(), "the node is still on the air");
    assert!(
        !beacon.dropped(),
        "the node left what it had on the air to the radio"
    );
}

/// A radio that cannot advertise is asked again after the pause and not before, for as
/// long as the window is open, and not at all once it is closed. Each reason is named, and
/// the node goes on as it is on the network.
#[test]
fn a_radio_that_fails_is_asked_again_only_after_a_pause() {
    let beacon = FakeBeacon::new();
    beacon.fail(BluetoothFault::AdapterOff);
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(
        &*node,
        BluetoothAdvertising::Unavailable(BluetoothFault::AdapterOff),
    );
    // Asked again, and never more often than the pause allows: the time is taken before
    // the first count and after the last, so it is never shorter than what is counted.
    let began = Instant::now();
    let asked_before = beacon.asked();
    wait_until("the radio is asked again", || {
        beacon.asked() >= asked_before + 3
    });
    thread::sleep(Duration::from_millis(300));
    let asked = beacon.asked() - asked_before;
    let pauses = usize::try_from(began.elapsed().as_millis() / 200).unwrap();
    assert!(
        asked <= pauses + 1,
        "asked {asked} times in {pauses} pauses"
    );
    // The node is commissionable on the network as ever.
    let commissioning = block_on(node.commissioning_state()).unwrap();
    assert_eq!(commissioning.window, Some(Window::Basic));

    // Another reason is named as that.
    beacon.fail(BluetoothFault::AdapterBusy);
    wait_for_state(
        &*node,
        BluetoothAdvertising::Unavailable(BluetoothFault::AdapterBusy),
    );
    beacon.fail(BluetoothFault::AccessDenied);
    wait_for_state(
        &*node,
        BluetoothAdvertising::Unavailable(BluetoothFault::AccessDenied),
    );

    // With the window closed nobody asks the radio.
    block_on(node.close_commissioning_window()).unwrap();
    assert_eq!(state(&*node), BluetoothAdvertising::Idle);
    thread::sleep(Duration::from_millis(100));
    let asked_closed = beacon.asked();
    thread::sleep(Duration::from_millis(700));
    assert_eq!(beacon.asked(), asked_closed, "asked without a window");

    beacon.plug();
    block_on(node.open_commissioning_window(Window::Basic, Duration::from_secs(600))).unwrap();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    block_on(node.stop()).unwrap();
}

/// A commissioner that connects and says nothing is let go of, and the node is advertised
/// again for the next one.
#[test]
fn a_commissioner_that_does_nothing_is_let_go_of() {
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    // One that subscribes and never sets up a transport session.
    let silent = beacon.central("silent").expect("the node is on the air");
    silent.subscribe().unwrap();
    wait_for_state(&*node, BluetoothAdvertising::Connected);
    assert_eq!(beacon.advertised(), None, "advertised beside a link");
    wait_until("the silent commissioner is let go of", || {
        silent.was_released()
    });
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    assert!(beacon.advertised().is_some());

    // One that sets up the transport session and no Matter session.
    let idle = beacon.central("idle").expect("the node is on the air");
    idle.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    idle.subscribe().unwrap();
    let response = block_on_within(idle.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");
    wait_until("the idle commissioner is let go of", || idle.was_released());
    assert_eq!(
        block_on_within(idle.indication(), WAIT),
        Err(RadioError::Disconnected)
    );
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    // The next one is served as the first.
    let next = beacon.central("next").expect("the node is on the air");
    next.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    next.subscribe().unwrap();
    let response = block_on_within(next.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");
    next.disconnect();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    block_on(node.stop()).unwrap();
}

/// The Bluetooth service of Linux reads the battery level of an iPhone or iPad, which ends the
/// connection a second after it was made. The log names that and the guide with the remedy,
/// and it does so for nothing else: not where no battery level was read (a weak signal, a
/// Bluetooth service with the remedy), not for a commissioner that the node let go of, and
/// not for one that ends its first link itself after about eight seconds and comes back, as
/// Google Home does.
#[test]
fn a_link_the_system_ended_is_explained_and_no_other() {
    // Only this test lets the system read a battery level in the process with others.
    let capture = crate::contract_on_rsmatter::capture();
    let _recording = capture.record();
    let explained = || {
        capture
            .lines()
            .iter()
            .filter(|line| line.contains("doc/pairing-over-bluetooth.md"))
            .inspect(|line| {
                assert!(line.starts_with("WARN "), "{line}");
                assert!(line.contains("`matter-rs bluetooth setup`"), "{line}");
            })
            .count()
    };
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, quick_retry());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    // What the system does is set while the link stands: by then the node is done with the
    // link before.
    let link = |name: &str, system_reads: bool, lasts: Duration| {
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let central = beacon.central(name).expect("the node is on the air");
        central.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
        central.subscribe().unwrap();
        block_on_within(central.indication(), WAIT).expect("the handshake is answered");
        wait_for_state(&*node, BluetoothAdvertising::Connected);
        beacon.read_batteries(system_reads);
        thread::sleep(lasts);
        central.disconnect();
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
    };
    link("weak signal", false, Duration::from_millis(300));
    link("google home", true, Duration::from_secs(8));
    // The next one is explained, so what the ones before came to is in the log by then.
    link("ipad", true, Duration::from_secs(1));
    wait_until("the link is explained", || explained() > 0);
    assert_eq!(explained(), 1);
    link("ipad again", true, Duration::from_secs(1));
    wait_until("the second link is explained", || explained() == 2);
    block_on(node.stop()).unwrap();

    // Let go of by the node for doing nothing, which is its own reason and logged as that.
    let beacon = FakeBeacon::new();
    beacon.read_batteries(true);
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    let silent = beacon.central("silent").expect("the node is on the air");
    silent.subscribe().unwrap();
    wait_until("the silent commissioner is let go of", || {
        silent.was_released()
    });
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    block_on(node.stop()).unwrap();
    assert_eq!(explained(), 2);
}

/// A radio says that a commissioner is gone when its connection has ended, and that may be
/// after the node let go of it and began to serve the next one. The late word is about the
/// one that is gone: the next one keeps its link.
#[test]
fn a_late_goodbye_of_one_commissioner_does_not_end_the_next() {
    let beacon = FakeBeacon::new();
    // The first one is let go of for doing nothing; the second has the time of this test.
    let engine = engine_with(
        &beacon,
        Patience {
            session: embassy_time::Duration::from_secs(4),
            ..quick_retry()
        },
    );
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    let first = beacon.central("first").expect("the node is on the air");
    first.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    first.subscribe().unwrap();
    let response = block_on_within(first.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");
    beacon.hold_goodbyes();
    wait_until("the first commissioner is let go of", || {
        first.was_released()
    });
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    let second = beacon.central("second").expect("the node is on the air");
    second.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    second.subscribe().unwrap();
    let response = block_on_within(second.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");
    wait_for_state(&*node, BluetoothAdvertising::Connected);

    beacon.pass_goodbyes();
    wait_until("the node heard that the first one is gone", || {
        beacon.unread() == 0
    });
    assert_eq!(state(&*node), BluetoothAdvertising::Connected);
    assert!(second.is_subscribed());
    assert!(!second.was_released());
    // Its own goodbye is heard.
    second.disconnect();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    block_on(node.stop()).unwrap();
}

/// While one commissioner is served, what another one writes is not heard: the first keeps
/// its session, and the second gets no answer.
#[test]
fn a_second_commissioner_is_not_served() {
    let beacon = FakeBeacon::new();
    // The times of the field: nobody is let go of during this test.
    let engine = engine_with(&beacon, quick_retry());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    let first = beacon.central("first").expect("the node is on the air");
    first.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    first.subscribe().unwrap();
    let response = block_on_within(first.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");

    let second = beacon.central("second").expect("the node is on the air");
    second.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    assert!(second.subscribe().is_err(), "two are subscribed at once");
    // Garbage from the second one does not end the session of the first either.
    second.write(vec![0xFF; 40]).unwrap();
    second.write(Vec::new()).unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(first.is_subscribed());
    assert!(!first.was_released());
    assert_eq!(state(&*node), BluetoothAdvertising::Connected);
    // Nothing was indicated for the second one: the first has nothing more to read.
    assert_eq!(first.waiting(), 0, "a second handshake was answered");
    first.disconnect();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    block_on(node.stop()).unwrap();
}

/// Packets that are no transport protocol at all, of any length, are taken without harm:
/// the node stays up and serves the next commissioner.
#[test]
fn garbage_on_the_air_harms_nothing() {
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, quick_retry());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    let noisy = beacon.central("noisy").expect("the node is on the air");
    for length in [0_usize, 1, 2, 3, 8, 9, 10, 64, 244, 247, 512, 4096] {
        for fill in [0x00_u8, 0x65, 0xFF, 0x0D] {
            noisy.write(vec![fill; length]).unwrap();
        }
    }
    noisy.subscribe().unwrap();
    noisy.write(vec![0x05, 0x00, 0x01, 0x00]).unwrap();
    noisy.disconnect();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);

    let next = beacon.central("next").expect("the node is on the air");
    next.write(HANDSHAKE_REQUEST.to_vec()).unwrap();
    next.subscribe().unwrap();
    let response = block_on_within(next.indication(), WAIT).expect("the handshake is answered");
    assert!(is_handshake_response(&response), "{response:02x?}");
    block_on(node.stop()).unwrap();
}

/// A window that runs out takes the node off the air like one that is closed. The shortest
/// window the specification has is three minutes long, so this test takes that long.
#[test]
#[ignore = "takes three minutes: the shortest commissioning window"]
fn a_window_that_times_out_takes_the_node_off_the_air() {
    let beacon = FakeBeacon::new();
    let engine = engine_with(&beacon, short_patience());
    let node = start(&engine, Arc::new(MemoryStorage::new()));
    block_on(node.close_commissioning_window()).unwrap();
    block_on(node.open_commissioning_window(Window::Basic, Duration::from_secs(180))).unwrap();
    wait_for_state(&*node, BluetoothAdvertising::Advertising);
    let opened = Instant::now();
    while opened.elapsed() < Duration::from_secs(170) {
        assert_eq!(state(&*node), BluetoothAdvertising::Advertising);
        assert!(beacon.advertised().is_some());
        thread::sleep(Duration::from_secs(1));
    }
    while state(&*node) != BluetoothAdvertising::Idle {
        assert!(
            opened.elapsed() < Duration::from_secs(200),
            "still advertising after the window ran out"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(opened.elapsed() >= Duration::from_secs(179));
    wait_until("the node is off the air", || !beacon.serves());
    assert_eq!(
        block_on(node.commissioning_state()).unwrap().window,
        None,
        "the window is still open"
    );
    block_on(node.stop()).unwrap();
}

/// Two nodes of this crate: a controller with a radio, and a node that advertises.
#[cfg(feature = "ble-transport")]
mod between_two_nodes {
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::{
        AttributeOutcome, BluetoothAdvertising, CommissioningOptions, CommissioningStep,
        ConcreteAttributePath, ControllerEvent, ControllerRunning, Error, MemoryStorage, NodeId,
        PairingTarget, SearchOver, Secret, Value,
    };

    use super::{found_over, quick_retry, state, wait_for_state, wait_until};
    use crate::beacon_fake::FakeBeacon;
    use crate::contract_on_rsmatter::{capture, line_with_a_secret};
    use crate::controller_on_rsmatter::{
        COMMISSION_TIMEOUT, Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, PASSCODE, accepting,
        alone, started, stop,
    };
    use crate::pairing::pairing_info_with_bluetooth;
    use rs_matter::pairing::DiscoveryCapabilities;

    fn over_bluetooth() -> CommissioningOptions {
        CommissioningOptions::new().over(SearchOver::Bluetooth)
    }

    /// The steps of commissioning `node` the controller has reported.
    fn steps(controller: &dyn ControllerRunning, node: NodeId) -> Vec<CommissioningStep> {
        use std::task::{Context, Poll, Waker};
        let mut steps = Vec::new();
        loop {
            let mut event = controller.next_event();
            let mut context = Context::from_waker(Waker::noop());
            match event.as_mut().poll(&mut context) {
                Poll::Ready(Ok(ControllerEvent::CommissioningStep { node: of, step }))
                    if of == node =>
                {
                    steps.push(step);
                }
                Poll::Ready(Ok(_)) => {}
                _ => return steps,
            }
        }
    }

    fn on_off(controller: &dyn ControllerRunning, node: NodeId) -> Value {
        let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
        let reports = block_on_within(controller.read(node, vec![path.into()]), COMMISSION_TIMEOUT)
            .expect("the light answers on the network");
        match &reports[0].outcome {
            AttributeOutcome::Value { value, .. } => value.clone(),
            AttributeOutcome::Status(status) => panic!("OnOff was answered with status {status}"),
        }
    }

    /// A light that advertises through `beacon`, in the range of the radio of `fixture`.
    fn light_on_air(fixture: &Fixture, beacon: &Arc<FakeBeacon>) -> Light {
        fixture.air.hear(Arc::clone(beacon));
        Light::on_air(
            Arc::clone(beacon) as Arc<dyn crate::ble::Beacon>,
            quick_retry(),
        )
    }

    /// The code of `light` as a node that advertises shows it.
    fn code(light: &Light) -> Secret<String> {
        pairing_info_with_bluetooth(light.identity())
            .expect("the light has a pairing code")
            .qr_text
    }

    /// The whole of it: a controller that was told to look over Bluetooth finds the node
    /// there, sets up the passcode session over Bluetooth, sees a node on Ethernet that
    /// needs no network, finds it on the network and completes the commissioning there.
    /// With that the window is closed and the node is off the air.
    #[test]
    fn a_node_is_commissioned_over_bluetooth_and_goes_on_over_the_network() {
        const NODE: NodeId = NodeId::new(0x61);
        let _ = capture();
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let beacon = FakeBeacon::new();
        let light = light_on_air(&fixture, &beacon);
        let running = light.running();
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        let code = code(&light);
        assert_eq!(
            found_over(code.expose()),
            DiscoveryCapabilities::IP | DiscoveryCapabilities::BLE
        );

        let commissioned = block_on_within(
            controller.commission_with(
                PairingTarget::Code(code),
                NODE,
                accepting(),
                over_bluetooth(),
            ),
            COMMISSION_TIMEOUT,
        )
        .unwrap_or_else(|error| {
            panic!(
                "the node is not commissioned: {error}\n{}",
                capture().recent()
            )
        });
        assert_eq!(commissioned.node, NODE);

        let reported = steps(&*controller, NODE);
        assert!(
            reported.contains(&CommissioningStep::ConnectingBluetooth),
            "{reported:?}"
        );
        // A node on Ethernet is given no network and joins none.
        for step in [
            CommissioningStep::ConfiguringNetwork,
            CommissioningStep::JoiningNetwork,
        ] {
            assert!(!reported.contains(&step), "{step} in {reported:?}");
        }
        for step in [
            CommissioningStep::FindingOperational,
            CommissioningStep::Completing,
        ] {
            assert!(reported.contains(&step), "{step} in {reported:?}");
        }

        // The commissioning closed the window, and with it the node left the air.
        wait_for_state(&*running, BluetoothAdvertising::Idle);
        wait_until("the node is off the air", || !beacon.serves());
        assert!(fixture.air.is_idle(), "the radio of the controller is idle");
        // The node is used over the network.
        assert_eq!(on_off(&*controller, NODE), Value::Bool(false));

        // A window another administrator opens is advertised too, with the discriminator
        // of that window and not the node's own.
        let opened = block_on_within(
            controller.open_commissioning_window(NODE, Duration::from_secs(180)),
            COMMISSION_TIMEOUT,
        )
        .expect("the controller opens a window on the node");
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        let advertised = beacon.advertised().expect("the node is on the air");
        assert_eq!(advertised.discriminator, opened.discriminator);
        assert_eq!(advertised.vendor_id, light.identity().vendor_id.raw());
        block_on_within(
            controller.close_commissioning_window(NODE),
            COMMISSION_TIMEOUT,
        )
        .expect("the controller closes the window");
        wait_for_state(&*running, BluetoothAdvertising::Idle);
        wait_until("the node is off the air", || !beacon.serves());
        stop(&*node);
    }

    /// The last ecosystem takes the node off its fabric: the window opens, and a node whose
    /// host has no network is on the air again with the code of its own.
    #[test]
    fn a_node_its_last_ecosystem_removed_advertises_again() {
        const NODE: NodeId = NodeId::new(0x65);
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let beacon = FakeBeacon::new();
        let light = light_on_air(&fixture, &beacon);
        let running = light.running();
        block_on_within(
            controller.commission_with(
                PairingTarget::Code(code(&light)),
                NODE,
                accepting(),
                over_bluetooth(),
            ),
            COMMISSION_TIMEOUT,
        )
        .expect("the node is commissioned");
        wait_for_state(&*running, BluetoothAdvertising::Idle);

        block_on_within(controller.decommission(NODE), COMMISSION_TIMEOUT)
            .expect("the ecosystem leaves");
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        let advertised = beacon.advertised().expect("the node is on the air");
        assert_eq!(advertised.discriminator, light.identity().discriminator);
        stop(&*node);
    }

    /// The node is commissioned over the network as ever while it advertises, and while its
    /// radio is gone.
    #[test]
    fn a_node_that_advertises_is_commissioned_over_the_network_too() {
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        for (id, plugged) in [(0x62_u64, true), (0x63, false)] {
            let beacon = FakeBeacon::new();
            if !plugged {
                beacon.unplug();
            }
            let light = light_on_air(&fixture, &beacon);
            let running = light.running();
            wait_until("the node knows about its radio", || {
                state(&*running) != BluetoothAdvertising::Idle
            });
            let commissioned = block_on_within(
                controller.commission(
                    PairingTarget::Code(code(&light)),
                    NodeId::new(id),
                    accepting(),
                ),
                COMMISSION_TIMEOUT,
            )
            .expect("the node is commissioned over the network");
            assert_eq!(commissioned.node, NodeId::new(id));
            let reported = steps(&*controller, NodeId::new(id));
            assert!(
                !reported.contains(&CommissioningStep::ConnectingBluetooth),
                "{reported:?}"
            );
            wait_for_state(&*running, BluetoothAdvertising::Idle);
        }
        stop(&*node);
    }

    /// The radio goes away while the commissioner is in its passcode session over
    /// Bluetooth: the commissioning fails with a named error, the node says why Bluetooth
    /// is gone, and the same node is commissioned over the network right after.
    #[test]
    fn a_radio_that_is_lost_under_a_commissioner_leaves_the_network() {
        const NODE: NodeId = NodeId::new(0x64);
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let beacon = FakeBeacon::new();
        let light = light_on_air(&fixture, &beacon);
        let running = light.running();
        wait_for_state(&*running, BluetoothAdvertising::Advertising);

        let puller = {
            let beacon = Arc::clone(&beacon);
            let running = Arc::clone(&running);
            std::thread::spawn(move || {
                wait_for_state(&*running, BluetoothAdvertising::Connected);
                beacon.unplug();
            })
        };
        let failed = block_on_within(
            controller.commission_with(
                PairingTarget::Code(code(&light)),
                NODE,
                accepting(),
                over_bluetooth(),
            ),
            COMMISSION_TIMEOUT,
        );
        puller.join().expect("the adapter is pulled");
        // Pulled at the first moment the commissioner is connected: nothing completes.
        assert!(failed.is_err(), "commissioned over a radio that was pulled");
        wait_for_state(
            &*running,
            BluetoothAdvertising::Unavailable(matter_rs_engine::BluetoothFault::NoAdapter),
        );

        let commissioned = block_on_within(
            controller.commission(PairingTarget::Code(code(&light)), NODE, accepting()),
            COMMISSION_TIMEOUT,
        )
        .expect("the node is commissioned over the network");
        assert_eq!(commissioned.node, NODE);
        beacon.plug();
        stop(&*node);
    }

    /// The opcode of the message of a passcode handshake that begins in `packet`, a packet of
    /// the Bluetooth transport; `None` if none begins there.
    fn handshake_opcode(packet: &[u8]) -> Option<u8> {
        const BEGINS: u8 = 0x01;
        const ACKNOWLEDGES: u8 = 0x08;
        const MANAGEMENT: u8 = 0x20;
        const NAMES_ITS_SENDER: u8 = 0x04;

        let flags = *packet.first()?;
        if flags & BEGINS == 0 || flags & MANAGEMENT != 0 {
            return None;
        }
        // The flags, a number that is acknowledged, the number of the packet, the length.
        let message = packet.get(4 + usize::from(flags & ACKNOWLEDGES != 0)..)?;
        // An unsecured message: its header, the id of its sender, the flags of the exchange.
        let sender = if message.first()? & NAMES_ITS_SENDER == 0 {
            0
        } else {
            8
        };
        message.get(8 + sender + 1).copied()
    }

    /// The link of a commissioner breaks while the node waits for the next message of its
    /// passcode handshake, the first or the second one. The node ends that handshake with the
    /// link, so the commissioner gets through on its next link at once. A node that waited for
    /// the message would answer that it is busy for about half a minute.
    #[test]
    fn a_link_lost_in_the_passcode_handshake_makes_room_at_once() {
        const PAKE1: u8 = 0x22;
        const PAKE3: u8 = 0x24;
        const AT_ONCE: Duration = Duration::from_secs(15);

        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        for (message, id) in [(PAKE1, 0x66), (PAKE3, 0x67)] {
            let id = NodeId::new(id);
            let beacon = FakeBeacon::new();
            let light = light_on_air(&fixture, &beacon);
            let running = light.running();
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            beacon.cut_when(move |packet| handshake_opcode(packet) == Some(message));

            let (commissioned, took) = std::thread::scope(|scope| {
                let commissioning = scope.spawn(|| {
                    block_on_within(
                        controller.commission_with(
                            PairingTarget::Code(code(&light)),
                            id,
                            accepting(),
                            over_bluetooth(),
                        ),
                        COMMISSION_TIMEOUT,
                    )
                });
                wait_until("the link is cut", || beacon.is_cut());
                let cut = std::time::Instant::now();
                let commissioned = commissioning.join().expect("the commissioning ends");
                (commissioned, cut.elapsed())
            });
            let commissioned = commissioned.unwrap_or_else(|error| {
                panic!("not commissioned after a link lost before {message:#04x}: {error}")
            });
            assert_eq!(commissioned.node, id);
            assert!(
                took < AT_ONCE,
                "after a link lost before {message:#04x} it took {took:?}"
            );
        }
        stop(&*node);
    }

    /// Wrong passcodes are counted for the window, whichever way they come: ten over the
    /// network and ten over Bluetooth are the twenty after which the window is closed, and
    /// with it the node leaves the air. A handshake that fails is counted when the node gives
    /// up waiting for its end, and the next one is refused as long, so this takes minutes.
    /// That one handshake over Bluetooth is counted at all is shown by the test of the log.
    #[test]
    #[ignore = "takes two minutes: twenty passcode handshakes that fail"]
    fn wrong_passcodes_over_bluetooth_and_the_network_add_up() {
        const NODE: NodeId = NodeId::new(0x65);
        const WRONG: u32 = 27_182_818;
        let _ = capture();
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let beacon = FakeBeacon::new();
        let light = light_on_air(&fixture, &beacon);
        let running = light.running();
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        let mut wrong = light.identity().clone();
        wrong.setup = Secret::new(WRONG).into();
        let wrong_code = pairing_info_with_bluetooth(&wrong).unwrap().qr_text;

        let attempt = |options: CommissioningOptions| {
            block_on_within(
                controller.commission_with(
                    PairingTarget::Code(wrong_code.clone()),
                    NODE,
                    accepting(),
                    options,
                ),
                COMMISSION_TIMEOUT,
            )
            .expect_err("a wrong passcode commissions nothing")
        };
        for _ in 0..10 {
            attempt(CommissioningOptions::new());
        }
        assert_eq!(state(&*running), BluetoothAdvertising::Advertising);
        for number in 0..9 {
            let error = attempt(over_bluetooth());
            assert!(
                !matches!(error, Error::DeviceNotFound { .. }),
                "attempt {number} over Bluetooth did not reach the node: {error}"
            );
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
        }
        assert!(beacon.advertised().is_some());
        attempt(over_bluetooth());
        // The twentieth closed the window.
        let end = std::time::Instant::now() + Duration::from_secs(90);
        while state(&*running) != BluetoothAdvertising::Idle {
            assert!(
                std::time::Instant::now() < end,
                "the window is still open:\n{}",
                capture()
                    .recent()
                    .lines()
                    .filter(|line| line.contains("PAKE") || line.contains("PASE"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        wait_until("the node is off the air", || !beacon.serves());
        assert_eq!(
            block_on_within(running.commissioning_state(), COMMISSION_TIMEOUT)
                .unwrap()
                .window,
            None
        );
        stop(&*node);
    }

    /// Nothing the node logs about a commissioning over Bluetooth holds the passcode or a
    /// pairing code, right or wrong.
    #[test]
    fn advertising_logs_contain_no_secret() {
        alone(
            "advertise_on_rsmatter::between_two_nodes::advertising_logs_contain_no_secret",
            logs_case,
        );
    }

    fn logs_case() {
        const NODE: NodeId = NodeId::new(0x66);
        const WRONG: u32 = 16_180_339;
        let capture = capture();
        let _recording = capture.record();
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let beacon = FakeBeacon::new();
        let light = light_on_air(&fixture, &beacon);
        let running = light.running();
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        let right = pairing_info_with_bluetooth(light.identity()).unwrap();
        let mut wrong = light.identity().clone();
        wrong.setup = Secret::new(WRONG).into();
        let wrong = pairing_info_with_bluetooth(&wrong).unwrap();

        block_on_within(
            controller.commission_with(
                PairingTarget::Code(wrong.qr_text.clone()),
                NODE,
                accepting(),
                over_bluetooth(),
            ),
            COMMISSION_TIMEOUT,
        )
        .expect_err("a wrong passcode commissions nothing");
        // Counted once the node gives up waiting for the end of that handshake.
        let end = std::time::Instant::now() + Duration::from_secs(120);
        while !capture
            .lines()
            .iter()
            .any(|line| line.contains("PAKE failure 1 of 20"))
        {
            assert!(
                std::time::Instant::now() < end,
                "the wrong passcode over Bluetooth was not counted"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        beacon.unplug();
        wait_for_state(
            &*running,
            BluetoothAdvertising::Unavailable(matter_rs_engine::BluetoothFault::NoAdapter),
        );
        // Asked a few times in vain: the reason is logged once all the same.
        let asked = beacon.asked();
        wait_until("the radio is asked again", || beacon.asked() >= asked + 3);
        beacon.plug();
        wait_for_state(&*running, BluetoothAdvertising::Advertising);
        // A link that brought a fabric needs no explanation, however short it was.
        beacon.read_batteries(true);
        block_on_within(
            controller.commission_with(
                PairingTarget::Code(right.qr_text.clone()),
                NODE,
                accepting(),
                over_bluetooth(),
            ),
            COMMISSION_TIMEOUT,
        )
        .expect("the node is commissioned");
        wait_for_state(&*running, BluetoothAdvertising::Idle);
        stop(&*node);
        drop(light);

        let secrets = [
            PASSCODE.to_string(),
            WRONG.to_string(),
            right.qr_text.expose().clone(),
            right.manual_code.expose().clone(),
            wrong.qr_text.expose().clone(),
            wrong.manual_code.expose().clone(),
        ];
        let lines = capture.lines();
        for expected in [
            "advertising the commissioning window over Bluetooth",
            "a commissioner is connected over Bluetooth",
            "cannot advertise over Bluetooth",
            "the Bluetooth adapter is back",
            "no longer advertising over Bluetooth",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "`{expected}` is not in the log"
            );
        }
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("doc/pairing-over-bluetooth.md")),
            "a pairing that worked is explained as one that failed"
        );
        // The handshake that failed over Bluetooth is counted for the window, by the count
        // that closes the window at twenty, whichever way they came.
        assert!(
            lines
                .iter()
                .any(|line| line.contains("PAKE failure 1 of 20")),
            "the wrong passcode over Bluetooth was not counted"
        );
        let warned = lines
            .iter()
            .filter(|line| line.contains("cannot advertise over Bluetooth"))
            .count();
        assert_eq!(warned, 1, "the reason is logged with every attempt");
        assert_eq!(
            line_with_a_secret(&lines, &secrets),
            None,
            "a secret in a log line"
        );
    }

    /// The tests below talk to a `BlueZ` over D-Bus: the mock `bluezoo` with two virtual
    /// adapters (`hci0`, `hci1`) on a bus of its own, named in the environment; they plug
    /// further adapters in for themselves. No Bluetooth
    /// hardware and no Bluetooth of the machine is touched: they never fall back to the
    /// system bus.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    mod on_the_bluetooth_service_of_linux {
        use std::sync::Arc;
        use std::time::Duration;

        use matter_rs_engine::contract::block_on_within;
        use matter_rs_engine::{
            BluetoothAdvertising, BluetoothFault, BluetoothState, CommissioningStep, Error,
            MemoryStorage, NodeId, PairingTarget, Value,
        };
        use rs_matter::utils::zbus::{Connection, OwnedObjectPath};
        use rs_matter::utils::zbus_proxies::bluez::adapter::AdapterProxy;
        use rs_matter::utils::zbus_proxies::bluez::le_advertising_manager::LEAdvertisingManagerProxy;

        use super::super::{state, wait_for_state, wait_until};
        use super::{code, on_off, over_bluetooth, steps};
        use crate::advertise::Patience;
        use crate::ble::{Advertisement, Beacon, BluezRadio, RadioError};
        use crate::contract_on_rsmatter::capture;
        use crate::controller_on_rsmatter::{Fixture, Light, accepting, started, stop};
        use crate::node::block_on;

        const BLUEZ_BUS: &str = "MATTER_RS_TEST_BLUEZ_BUS";
        const TIMEOUT: Duration = Duration::from_secs(150);

        fn bus() -> String {
            std::env::var(BLUEZ_BUS).unwrap_or_else(|_| {
                panic!("{BLUEZ_BUS} names no bus; the system bus is never used")
            })
        }

        fn radio(adapter: &str) -> Arc<BluezRadio> {
            Arc::new(BluezRadio::new().on_bus(bus()).with_adapter(adapter))
        }

        /// A second pair of eyes on the bus: what `BlueZ` says, not what the node says.
        struct Eyes(Connection);

        impl Eyes {
            fn new() -> Self {
                use rs_matter::utils::zbus::connection::Builder;
                let connection = block_on(async { Builder::address(bus().as_str()).build().await })
                    .expect("the bus of the test");
                Self(connection)
            }

            fn path(adapter: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from(format!("/org/bluez/{adapter}")).expect("a path")
            }

            fn adapter(&self, adapter: &str) -> AdapterProxy<'static> {
                block_on(
                    AdapterProxy::builder(&self.0)
                        .destination("org.bluez")
                        .path(Self::path(adapter))
                        .build(),
                )
                .expect("the adapter")
            }

            fn powered(&self, adapter: &str) -> bool {
                block_on(self.adapter(adapter).powered()).expect("the adapter says")
            }

            fn set_powered(&self, adapter: &str, on: bool) {
                block_on(self.adapter(adapter).set_powered(on)).expect("the adapter is switched");
            }

            /// How many advertisements `adapter` has.
            fn advertisements(&self, adapter: &str) -> u8 {
                block_on(async {
                    LEAdvertisingManagerProxy::builder(&self.0)
                        .destination("org.bluez")
                        .path(Self::path(adapter))
                        .build()
                        .await?
                        .active_instances()
                        .await
                })
                .expect("the adapter says")
            }

            /// Plugs one more adapter in, `hci<id>`, with an address of its own. A test that
            /// is connected to brings its own adapter: the mock keeps what a scanner saw of
            /// an address, services included, and hands a later test the characteristics of
            /// a node that is long gone.
            fn plug(&self, id: u8) -> String {
                block_on(self.0.call_method(
                    Some("org.bluez"),
                    "/org/bluezoo",
                    Some("org.bluezoo.Manager1"),
                    "AddAdapter",
                    &(id, format!("00:00:00:33:33:{id:02X}")),
                ))
                .expect("the adapter is added");
                format!("hci{id}")
            }

            /// How many objects any process on the bus serves below `/matter_rs`, where a
            /// node puts its Matter service and its advertisement.
            fn objects_of_nodes(&self) -> usize {
                block_on(async {
                    let names: Vec<String> = self
                        .0
                        .call_method(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            Some("org.freedesktop.DBus"),
                            "ListNames",
                            &(),
                        )
                        .await
                        .expect("the bus names who is on it")
                        .body()
                        .deserialize()
                        .expect("names");
                    let own = self.0.unique_name().map(ToString::to_string);
                    let mut objects = 0;
                    for name in names
                        .iter()
                        .filter(|name| name.starts_with(':') && Some(*name) != own.as_ref())
                    {
                        // A process that serves nothing there says so, or says nothing.
                        let asked = self.0.call_method(
                            Some(name.as_str()),
                            "/matter_rs",
                            Some("org.freedesktop.DBus.Introspectable"),
                            "Introspect",
                            &(),
                        );
                        let silence = async {
                            async_io::Timer::after(Duration::from_secs(2)).await;
                            None
                        };
                        let answered = async { asked.await.ok() };
                        let Some(answer) = futures_lite::future::or(answered, silence).await else {
                            continue;
                        };
                        let described: String = answer.body().deserialize().unwrap_or_default();
                        objects += described.matches("<node name=").count();
                    }
                    objects
                })
            }

            fn unplug(&self, id: u8) {
                block_on(self.0.call_method(
                    Some("org.bluez"),
                    "/org/bluezoo",
                    Some("org.bluezoo.Manager1"),
                    "RemoveAdapter",
                    &(id,),
                ))
                .expect("the adapter is removed");
            }
        }

        fn patience() -> Patience {
            Patience {
                retry: embassy_time::Duration::from_millis(500),
                ..Patience::default()
            }
        }

        /// Two nodes of this crate through the Bluetooth service: the controller scans
        /// with one adapter, finds the node that advertises on the other, sets up the
        /// passcode session over Bluetooth and completes the commissioning over the
        /// network. The node then no longer advertises, and nothing of it is left with the
        /// service.
        #[test]
        #[ignore = "needs bluezoo with two virtual adapters on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn a_node_is_commissioned_through_the_bluetooth_service_of_linux() {
            const NODE: NodeId = NodeId::new(0x6A);
            let _ = capture();
            let eyes = Eyes::new();
            let own = eyes.plug(3);
            let before = eyes.advertisements(&own);
            let fixture = Fixture::on_radio(radio("hci1"));
            let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
            assert_eq!(
                block_on_within(controller.bluetooth(), TIMEOUT),
                Ok(BluetoothState::Ready)
            );
            let light = Light::on_air(radio(&own), patience());
            let running = light.running();
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements(&own), before + 1);

            let commissioned = block_on_within(
                controller.commission_with(
                    PairingTarget::Code(code(&light)),
                    NODE,
                    accepting(),
                    over_bluetooth(),
                ),
                TIMEOUT,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "the node is not commissioned: {error}\n{}",
                    capture().recent()
                )
            });
            assert_eq!(commissioned.node, NODE);
            let reported = steps(&*controller, NODE);
            for step in [
                CommissioningStep::ConnectingBluetooth,
                CommissioningStep::FindingOperational,
                CommissioningStep::Completing,
            ] {
                assert!(reported.contains(&step), "{step} in {reported:?}");
            }
            for step in [
                CommissioningStep::ConfiguringNetwork,
                CommissioningStep::JoiningNetwork,
            ] {
                assert!(!reported.contains(&step), "{step} in {reported:?}");
            }
            wait_for_state(&*running, BluetoothAdvertising::Idle);
            wait_until("the advertisement is taken back", || {
                eyes.advertisements(&own) == before
            });
            assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
            assert!(eyes.powered(&own) && eyes.powered("hci1"));
            stop(&*node);
            drop(light);
            eyes.unplug(3);
        }

        /// An adapter that is switched off is named as that and left switched off; one
        /// that is not there is named as that; each is used as soon as it is usable, and
        /// one that goes away while the node advertises is noticed. The node stays
        /// commissionable on the network throughout.
        #[test]
        #[ignore = "needs bluezoo on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn an_adapter_that_is_off_or_gone_is_named_and_used_when_it_is_back() {
            let _ = capture();
            let eyes = Eyes::new();
            // The node is to use an adapter that is not there yet.
            let light = Light::on_air(radio("hci2"), patience());
            let running = light.running();
            wait_for_state(
                &*running,
                BluetoothAdvertising::Unavailable(BluetoothFault::NoAdapter),
            );
            eyes.plug(2);
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements("hci2"), 1);

            // Switched off under the node, by somebody else.
            eyes.set_powered("hci2", false);
            wait_for_state(
                &*running,
                BluetoothAdvertising::Unavailable(BluetoothFault::AdapterOff),
            );
            // Asked again a few times: the node never switches it on.
            std::thread::sleep(Duration::from_secs(3));
            assert!(!eyes.powered("hci2"), "the node switched the adapter on");
            assert_eq!(
                state(&*running),
                BluetoothAdvertising::Unavailable(BluetoothFault::AdapterOff)
            );
            assert_eq!(eyes.advertisements("hci2"), 0);
            eyes.set_powered("hci2", true);
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements("hci2"), 1);

            // Pulled under the node.
            eyes.unplug(2);
            wait_for_state(
                &*running,
                BluetoothAdvertising::Unavailable(BluetoothFault::NoAdapter),
            );
            assert_eq!(
                block_on(running.commissioning_state()).unwrap().window,
                Some(matter_rs_engine::Window::Basic)
            );
            eyes.plug(2);
            wait_for_state(&*running, BluetoothAdvertising::Advertising);

            // A window that closes takes the advertisement back.
            block_on(running.close_commissioning_window()).unwrap();
            wait_until("the advertisement is taken back", || {
                eyes.advertisements("hci2") == 0
            });
            drop(light);
            eyes.unplug(2);
        }

        /// One adapter for both sides of one node: the node advertises on it while its
        /// controller scans with it and connects through it. What the service can do at
        /// once works at once.
        #[test]
        #[ignore = "needs bluezoo with two virtual adapters on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn the_controller_and_the_advertising_share_one_adapter() {
            const NODE: NodeId = NodeId::new(0x6B);
            let _ = capture();
            let eyes = Eyes::new();
            // One radio object, so one connection to the bus, for both sides.
            let shared = radio("hci1");
            let engine = crate::engine::RsMatterEngine::new()
                .with_radio(Arc::clone(&shared) as Arc<dyn crate::ble::Radio>)
                .with_beacon(Arc::clone(&shared) as Arc<dyn Beacon>)
                .with_advertising_patience(patience())
                .with_host_network(super::super::without_a_network());
            let fixture = Fixture::around(engine);
            let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
            wait_for_state(&*node, BluetoothAdvertising::Advertising);
            let before = eyes.advertisements("hci1");
            assert!(before >= 1);

            // The controller looks for a device that is not there: a scan beside the
            // advertisement, which stays.
            let nobody = crate::pairing::pairing_info_with_bluetooth(
                &crate::controller_on_rsmatter::identity("nobody"),
            )
            .unwrap()
            .qr_text;
            let missing = block_on_within(
                controller.commission_with(
                    PairingTarget::Code(nobody),
                    NodeId::new(0x6C),
                    accepting(),
                    over_bluetooth(),
                ),
                TIMEOUT,
            )
            .expect_err("nobody is there");
            assert!(matches!(missing, Error::DeviceNotFound { .. }), "{missing}");
            assert_eq!(state(&*node), BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements("hci1"), before);

            // And commissions a node on the other adapter through it, still advertising.
            let own = eyes.plug(4);
            let light = Light::on_air(radio(&own), patience());
            let running = light.running();
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            block_on_within(
                controller.commission_with(
                    PairingTarget::Code(code(&light)),
                    NODE,
                    accepting(),
                    over_bluetooth(),
                ),
                TIMEOUT,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "the node is not commissioned: {error}\n{}",
                    capture().recent()
                )
            });
            assert_eq!(state(&*node), BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements("hci1"), before);
            assert_eq!(on_off(&*controller, NODE), Value::Bool(false));
            stop(&*node);
            wait_until("the advertisement is taken back", || {
                eyes.advertisements("hci1") == before - 1
            });
            drop(light);
            eyes.unplug(4);
        }

        /// Runs `future` until it looked at its work `looks` times and gives it up then:
        /// `None`, or what it returned when it was over before.
        fn give_up_after<T>(future: impl Future<Output = T>, looks: usize) -> Option<T> {
            let mut future = std::pin::pin!(future);
            let mut left = looks;
            block_on(std::future::poll_fn(|cx| {
                if left == 0 {
                    return std::task::Poll::Ready(None);
                }
                left -= 1;
                future.as_mut().poll(cx).map(Some)
            }))
        }

        /// The window may close, and the node may end, at any moment: while the node is
        /// put on the air, which takes several calls to the Bluetooth service, and while it
        /// is taken off again. Whichever call is given up, nothing of the node stays with
        /// the service or on the bus.
        #[test]
        #[ignore = "needs bluezoo on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn giving_up_halfway_leaves_nothing_with_the_bluetooth_service() {
            let _ = capture();
            let eyes = Eyes::new();
            let own = eyes.plug(6);
            let radio = radio(&own);
            let announced = Advertisement {
                discriminator: 0x0A5A,
                vendor_id: 0xFFF1,
                product_id: 0x8001,
            };
            let nothing_is_left = |when: &str| {
                wait_until(when, || {
                    eyes.advertisements(&own) == 0 && eyes.objects_of_nodes() == 0
                });
            };
            assert_eq!(eyes.objects_of_nodes(), 0);

            // Given up while the node is put on the air, one look later every time.
            let mut looks = 0;
            let whole = loop {
                looks += 1;
                assert!(looks < 1000, "the node never gets on the air");
                match give_up_after(radio.advertise(announced), looks) {
                    Some(on_air) => break on_air.expect("the node is on the air"),
                    None => {
                        nothing_is_left(&format!("given up after {looks} looks, nothing is left"));
                    }
                }
            };
            assert!(looks > 3, "nothing was given up halfway: {looks}");
            assert_eq!(eyes.advertisements(&own), 1);
            assert!(eyes.objects_of_nodes() > 0);
            // Dropped without a word.
            drop(whole);
            nothing_is_left("dropped, nothing is left");

            // Given up while the node is taken off the air.
            let mut looks = 0;
            loop {
                looks += 1;
                assert!(looks < 1000, "the node never gets off the air");
                let on_air = block_on_within(radio.advertise(announced), TIMEOUT)
                    .expect("the node is on the air");
                assert_eq!(eyes.advertisements(&own), 1);
                let stopped = give_up_after(on_air.stop(), looks);
                nothing_is_left(&format!(
                    "stopping given up after {looks} looks, nothing is left"
                ));
                if stopped.is_some() {
                    break;
                }
            }
            assert!(looks > 1, "nothing was given up halfway: {looks}");
            eyes.unplug(6);
        }

        /// A commissioner that subscribed and then says nothing more, not even that it
        /// unsubscribes, is let go of by the node, and that is the end of its subscription
        /// whatever the Bluetooth service does with it: the node is on the air again, and
        /// the next commissioner is served.
        #[test]
        #[ignore = "needs bluezoo with two virtual adapters on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn a_commissioner_that_is_let_go_of_leaves_the_node_on_the_air() {
            use std::collections::HashMap;

            use rs_matter::utils::zbus::OwnedVariant as OwnedValue;

            use crate::ble::{C2_UUID, CentralEvent};

            let _ = capture();
            let eyes = Eyes::new();
            let own = eyes.plug(7);
            let radio = radio(&own);
            let on_air = block_on_within(
                radio.advertise(Advertisement {
                    discriminator: 0x0B7B,
                    vendor_id: 0xFFF1,
                    product_id: 0x8001,
                }),
                TIMEOUT,
            )
            .expect("the node is on the air");
            assert_eq!(eyes.advertisements(&own), 1);

            // A commissioner by hand, on the adapter `hci1`: it finds the node, connects and
            // subscribes to C2, as the commissioner of the SDK does.
            let call = |path: &str, interface: &str, method: &str| {
                block_on(
                    eyes.0
                        .call_method(Some("org.bluez"), path, Some(interface), method, &()),
                )
            };
            type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;
            let objects = || -> Objects {
                call(
                    "/",
                    "org.freedesktop.DBus.ObjectManager",
                    "GetManagedObjects",
                )
                .expect("the service lists its objects")
                .body()
                .deserialize()
                .expect("objects")
            };
            let subscribe = |adapter: &str| {
                let adapter = format!("/org/bluez/{adapter}");
                let device = format!("{adapter}/dev_00_00_00_33_33_07");
                call(&adapter, "org.bluez.Adapter1", "StartDiscovery").expect("a scan");
                wait_until("the commissioner sees the node", || {
                    objects().keys().any(|path| path.as_str() == device)
                });
                call(&adapter, "org.bluez.Adapter1", "StopDiscovery").expect("no scan");
                call(&device, "org.bluez.Device1", "Connect").expect("a connection");
                let characteristic = || {
                    objects().into_iter().find_map(|(path, interfaces)| {
                        let uuid = interfaces
                            .get("org.bluez.GattCharacteristic1")?
                            .get("UUID")?
                            .try_clone()
                            .ok()
                            .and_then(|uuid| String::try_from(uuid).ok())?;
                        (path.as_str().starts_with(&device) && uuid.eq_ignore_ascii_case(C2_UUID))
                            .then(|| path.as_str().to_owned())
                    })
                };
                wait_until("the commissioner sees C2", || characteristic().is_some());
                let c2 = characteristic().expect("C2");
                call(&c2, "org.bluez.GattCharacteristic1", "StartNotify").expect("subscribed");
                match block_on_within(on_air.next(), TIMEOUT).expect("the radio is there") {
                    CentralEvent::Subscribed { central, .. } => central,
                    other => panic!("not a subscription: {other:?}"),
                }
            };

            let central = subscribe("hci1");
            wait_until("a node that is connected to is off the air", || {
                eyes.advertisements(&own) == 0
            });
            // The node lets go; the commissioner never said that it unsubscribes.
            block_on_within(on_air.release(&central), TIMEOUT).expect("let go of");
            match block_on_within(on_air.next(), TIMEOUT).expect("the radio is there") {
                CentralEvent::Unsubscribed { central: gone } => assert_eq!(gone, central),
                other => panic!("not the end of the subscription: {other:?}"),
            }
            wait_until("the node is on the air again", || {
                eyes.advertisements(&own) == 1
            });
            // And the next commissioner is served: one with an adapter of its own, because
            // the mock does not connect an adapter to the same node twice.
            let next = eyes.plug(8);
            let again = subscribe(&next);
            assert_ne!(again, central);
            wait_until("off the air while it is served", || {
                eyes.advertisements(&own) == 0
            });

            block_on_within(on_air.stop(), TIMEOUT).unwrap();
            wait_until("nothing is left", || {
                eyes.advertisements(&own) == 0 && eyes.objects_of_nodes() == 0
            });
            eyes.unplug(8);
            eyes.unplug(7);
        }

        /// What the adapter cannot do beside what it does already is refused with a named
        /// error and leaves nothing behind: an adapter that advertises as much as it can
        /// takes no more, the node says so, and advertises once there is room.
        #[test]
        #[ignore = "needs bluezoo on a private bus, named in MATTER_RS_TEST_BLUEZ_BUS"]
        fn an_adapter_that_advertises_all_it_can_is_named_as_busy() {
            let _ = capture();
            let eyes = Eyes::new();
            let own = eyes.plug(5);
            let radio = radio(&own);
            let advertise = |discriminator: u16| {
                block_on_within(
                    radio.advertise(Advertisement {
                        discriminator,
                        vendor_id: 0xFFF1,
                        product_id: 0x8001,
                    }),
                    TIMEOUT,
                )
            };
            // Others fill the adapter.
            let mut others = Vec::new();
            let refused = loop {
                match advertise(u16::try_from(others.len()).unwrap()) {
                    Ok(announced) => others.push(announced),
                    Err(error) => break error,
                }
                assert!(others.len() < 64, "the adapter never runs full");
            };
            assert_eq!(
                refused,
                RadioError::Unavailable(BluetoothFault::AdapterBusy)
            );
            let full = eyes.advertisements(&own);
            assert_eq!(usize::from(full), others.len());

            let light = Light::on_air(Arc::clone(&radio) as Arc<dyn Beacon>, patience());
            let running = light.running();
            wait_for_state(
                &*running,
                BluetoothAdvertising::Unavailable(BluetoothFault::AdapterBusy),
            );
            std::thread::sleep(Duration::from_secs(2));
            // Refused again and again, and nothing of the attempts is left.
            assert_eq!(eyes.advertisements(&own), full);

            let one = others.pop().expect("at least one");
            block_on_within(one.stop(), TIMEOUT).unwrap();
            wait_for_state(&*running, BluetoothAdvertising::Advertising);
            assert_eq!(eyes.advertisements(&own), full);
            drop(light);
            for other in others {
                block_on_within(other.stop(), TIMEOUT).unwrap();
            }
            wait_until("every advertisement is taken back", || {
                eyes.advertisements(&own) == 0
            });
            eyes.unplug(5);
        }
    }
}
