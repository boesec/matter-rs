//! The cases of the engine contract suite about setting up the Wi-Fi of the host.
//!
//! They pin the rule "the node sets up the Wi-Fi of its host" of the
//! [`engine`](crate::engine) module. An engine that cannot do it passes them by saying so:
//! its [`EngineUnderTest::host_wifi`] is `None`, and what is left to check is that it
//! reports [`HostWifiSetup::Off`].

// Every case panics exactly when the engine breaks the rule it pins; that is what a test case
// is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;
use std::thread;
use std::time::Instant;

use super::{EngineUnderTest, HostWifiFixture, next_event, run, start_on};
use crate::bluetooth::BluetoothAdvertising;
use crate::engine::{Event, Running, StopReason};
use crate::host_wifi::{HostWifiSetup, HostWifiState, WifiFault};

/// The network the cases hand to the node.
const HOME: &[u8] = b"contract-home";
/// Its password. Of no network anywhere.
const HOME_PASSWORD: &[u8] = b"contract-home-password";

/// How often a case looks whether the engine got to the state it waits for.
const LOOK: Duration = Duration::from_millis(10);

/// Stops the node and takes its events up to the one that says so: what a commissioning
/// left in the stream is not what these cases are about.
fn stop(eut: &dyn EngineUnderTest, node: &dyn Running) {
    run(eut, node.stop()).expect("the node stops");
    while next_event(eut, node) != Event::Stopped(StopReason::Requested) {}
}

/// Waits until `done` says so.
#[track_caller]
fn wait_until(eut: &dyn EngineUnderTest, what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + eut.timeout();
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(LOOK);
    }
}

/// Waits until the node says `expected` about the Wi-Fi of its host.
#[track_caller]
fn expect_setup(eut: &dyn EngineUnderTest, node: &dyn Running, expected: HostWifiSetup) {
    let end = Instant::now() + eut.timeout();
    loop {
        let state = run(eut, node.host_wifi()).expect("the node says where it stands");
        if state.setup == expected {
            return;
        }
        assert!(
            Instant::now() < end,
            "the node says {state:?} about the Wi-Fi of its host and never {expected:?}"
        );
        thread::sleep(LOOK);
    }
}

/// Waits until the node says `expected` about advertising over Bluetooth.
#[track_caller]
fn expect_advertising(
    eut: &dyn EngineUnderTest,
    node: &dyn Running,
    expected: BluetoothAdvertising,
) {
    let end = Instant::now() + eut.timeout();
    loop {
        let state = run(eut, node.bluetooth_advertising()).expect("the node says what it does");
        if state == expected {
            return;
        }
        assert!(
            Instant::now() < end,
            "the node says {state:?} about advertising over Bluetooth and never {expected:?}"
        );
        thread::sleep(LOOK);
    }
}

/// Rule "the node sets up the Wi-Fi of its host", the node nobody told to: it says
/// [`HostWifiSetup::Off`] and names no fault, whatever its window does.
pub fn host_wifi_is_off_unless_asked_for(eut: &dyn EngineUnderTest) {
    let engine = eut.engine();
    let node = start_on(eut, &*engine, eut.storage());
    assert_eq!(run(eut, node.host_wifi()), Ok(HostWifiState::OFF));
    run(eut, node.close_commissioning_window()).expect("the window closes");
    assert_eq!(run(eut, node.host_wifi()), Ok(HostWifiState::OFF));
    stop(eut, &*node);
    assert_eq!(run(eut, node.host_wifi()), Err(crate::Error::NotRunning));
}

/// Rule "the node sets up the Wi-Fi of its host", the host that has a network: the node
/// offers no Wi-Fi setup and is not advertised over Bluetooth; when the host loses its
/// network while the node runs, the node offers the setup and is advertised, and when the
/// network is back it is neither again. Nothing on the host is changed by any of it.
pub fn a_host_with_a_network_is_offered_no_wifi(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.host_wifi() else {
        return;
    };
    let HostWifiFixture {
        engine, host, air, ..
    } = &fixture;
    let before = host.foreign();
    air.set_host_network(true);
    let node = start_on(eut, &**engine, eut.storage());
    expect_setup(eut, &*node, HostWifiSetup::NotNeeded);
    expect_advertising(eut, &*node, BluetoothAdvertising::NotNeeded);
    assert_eq!(air.advertised(), None);

    air.set_host_network(false);
    expect_setup(eut, &*node, HostWifiSetup::Offered);
    expect_advertising(eut, &*node, BluetoothAdvertising::Advertising);
    wait_until(eut, "the node is on the air", || air.advertised().is_some());

    air.set_host_network(true);
    expect_setup(eut, &*node, HostWifiSetup::NotNeeded);
    expect_advertising(eut, &*node, BluetoothAdvertising::NotNeeded);
    wait_until(eut, "the node is off the air", || {
        air.advertised().is_none()
    });

    assert_eq!(
        run(eut, node.host_wifi()).map(|state| state.fault),
        Ok(None)
    );
    stop(eut, &*node);
    assert_eq!(host.own(), Vec::new());
    assert_eq!(host.foreign(), before);
}

/// Rule "the node sets up the Wi-Fi of its host", the whole of it: a node whose host has no
/// network starts all the same, offers the setup and is advertised; a commissioner that
/// reaches it over Bluetooth hands it a Wi-Fi, the host joins, and the commissioning is
/// completed on that network. From then on the connection is permanent: it is there after
/// the node stopped and started, and after the host restarted.
pub fn a_host_without_a_network_is_given_a_wifi(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.host_wifi() else {
        return;
    };
    let HostWifiFixture {
        engine,
        host,
        air,
        commissioner,
    } = &fixture;
    host.put_on_air(HOME, Some(HOME_PASSWORD), -50);
    let storage: Arc<dyn crate::Storage> = eut.storage();
    let node = start_on(eut, &**engine, Arc::clone(&storage));
    expect_setup(eut, &*node, HostWifiSetup::Offered);
    expect_advertising(eut, &*node, BluetoothAdvertising::Advertising);
    wait_until(eut, "the node is on the air", || air.advertised().is_some());
    assert_eq!(
        host.own(),
        Vec::new(),
        "the node changed the host by itself"
    );

    commissioner
        .commission(&*node, HOME, HOME_PASSWORD)
        .unwrap_or_else(|why| panic!("the node is not commissioned: {why}"));
    expect_setup(eut, &*node, HostWifiSetup::Joined);
    assert_eq!(host.joined().as_deref(), Some(HOME));
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    assert_eq!(
        run(eut, node.host_wifi()).map(|state| state.fault),
        Ok(None)
    );
    let state = run(eut, node.commissioning_state()).expect("the commissioning state");
    assert!(state.commissioned);
    wait_until(eut, "the node is off the air", || {
        air.advertised().is_none()
    });

    // The node stops and starts: the host stays on its Wi-Fi, and the node knows it.
    stop(eut, &*node);
    assert_eq!(host.joined().as_deref(), Some(HOME));
    let again = start_on(eut, &**engine, storage);
    expect_setup(eut, &*again, HostWifiSetup::Joined);
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    assert_eq!(
        run(eut, again.commissioning_state()).map(|state| state.commissioned),
        Ok(true)
    );

    // The host restarts: it joins the Wi-Fi by itself.
    host.restart();
    wait_until(eut, "the host is on its Wi-Fi after a restart", || {
        host.joined().as_deref() == Some(HOME)
    });
    expect_setup(eut, &*again, HostWifiSetup::Joined);
    stop(eut, &*again);
}

/// Rule "the node sets up the Wi-Fi of its host", the attempt that fails: a wrong password
/// ends the commissioning, the fault is named, the node has no fabric, and the host is as
/// it was, with nothing of the node left on it. The node is advertised again and can be
/// commissioned with the right password.
pub fn a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.host_wifi() else {
        return;
    };
    let HostWifiFixture {
        engine,
        host,
        air,
        commissioner,
    } = &fixture;
    host.put_on_air(HOME, Some(HOME_PASSWORD), -50);
    host.put_on_air(b"contract-other", Some(b"contract-other-password"), -70);
    host.add_foreign(b"contract-other", Some(b"not-its-password"), false);
    let before = host.foreign();
    let node = start_on(eut, &**engine, eut.storage());
    expect_setup(eut, &*node, HostWifiSetup::Offered);
    wait_until(eut, "the node is on the air", || air.advertised().is_some());

    let refused = commissioner.commission(&*node, HOME, b"not-the-password");
    assert!(refused.is_err(), "a wrong password commissioned the node");
    wait_until(eut, "the trial is taken back", || host.own().is_empty());
    wait_until(eut, "the fault is named", || {
        run(eut, node.host_wifi())
            == Ok(HostWifiState {
                setup: HostWifiSetup::Offered,
                fault: Some(WifiFault::AuthFailed),
            })
    });
    assert_eq!(host.joined(), None);
    assert_eq!(host.foreign(), before);
    assert_eq!(
        run(eut, node.commissioning_state()).map(|state| state.commissioned),
        Ok(false)
    );
    assert_eq!(run(eut, node.fabrics()), Ok(Vec::new()));

    // The node is there for the next attempt.
    expect_advertising(eut, &*node, BluetoothAdvertising::Advertising);
    wait_until(eut, "the node is on the air again", || {
        air.advertised().is_some()
    });
    commissioner
        .commission(&*node, HOME, HOME_PASSWORD)
        .unwrap_or_else(|why| panic!("the node is not commissioned: {why}"));
    expect_setup(eut, &*node, HostWifiSetup::Joined);
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    assert_eq!(host.foreign(), before);
    assert_eq!(
        run(eut, node.host_wifi()).map(|state| state.fault),
        Ok(None)
    );
    stop(eut, &*node);
}
