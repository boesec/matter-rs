//! The cases of the engine contract suite about advertising over Bluetooth.
//!
//! They pin the rule "advertising over Bluetooth follows the commissioning window and the
//! network of the host" of the [`engine`](crate::engine) module. The host of the engine
//! they run on has no network, except where a case gives it one. An engine that has no Bluetooth passes them by saying
//! so: its [`EngineUnderTest::advertising`] is `None`, and what is left to check is that it
//! reports [`BluetoothAdvertising::Off`].

// Every case panics exactly when the engine breaks the rule it pins; that is what a test case
// is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::sync::Arc;
use core::time::Duration;
use std::thread;
use std::time::Instant;

use super::{AirUnderTest, EngineUnderTest, next_event, run, start_on, stop};
use crate::bluetooth::{BluetoothAdvertising, BluetoothFault};
use crate::engine::{CommissioningState, Event, Running, Window};

/// How often a case looks whether the engine got to the state it waits for.
const LOOK: Duration = Duration::from_millis(10);

/// Waits until the node says `expected` about its advertising. What a radio does takes its
/// time, so the state is waited for; it must be reached within the timeout of `eut`.
#[track_caller]
fn expect_state(eut: &dyn EngineUnderTest, node: &dyn Running, expected: BluetoothAdvertising) {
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

/// Waits until what is on the air is what `fits` describes, and returns it.
#[track_caller]
fn expect_air(
    eut: &dyn EngineUnderTest,
    air: &dyn AirUnderTest,
    what: &str,
    fits: impl Fn(Option<u16>) -> bool,
) -> Option<u16> {
    let end = Instant::now() + eut.timeout();
    loop {
        let advertised = air.advertised();
        if fits(advertised) {
            return advertised;
        }
        assert!(
            Instant::now() < end,
            "{what}: a commissioner in radio range sees {advertised:?}"
        );
        thread::sleep(LOOK);
    }
}

/// Opens a window and takes the event that reports it.
fn open(eut: &dyn EngineUnderTest, node: &dyn Running, window: Window) {
    run(
        eut,
        node.open_commissioning_window(window, Duration::from_secs(300)),
    )
    .expect("the window opens");
    assert_eq!(
        next_event(eut, node),
        Event::CommissioningChanged(CommissioningState {
            commissioned: false,
            window: Some(window),
        })
    );
}

/// Closes the window and takes the event that reports it.
fn close(eut: &dyn EngineUnderTest, node: &dyn Running) {
    run(eut, node.close_commissioning_window()).expect("the window closes");
    assert_eq!(
        next_event(eut, node),
        Event::CommissioningChanged(CommissioningState {
            commissioned: false,
            window: None,
        })
    );
}

/// Rule "advertising over Bluetooth follows the commissioning window", the node nobody told
/// to advertise: it says [`BluetoothAdvertising::Off`] whatever its window does, and its
/// pairing data do not name Bluetooth. Where the engine can advertise, the text of the QR
/// code of a node that does is another one and names Bluetooth, and the manual code is the
/// same.
pub fn bluetooth_advertising_is_off_unless_asked_for(eut: &dyn EngineUnderTest) {
    let engine = eut.engine();
    let node = start_on(eut, &*engine, eut.storage());
    let off = Ok(BluetoothAdvertising::Off);
    assert_eq!(run(eut, node.bluetooth_advertising()), off);
    let plain = run(eut, node.pairing_info()).expect("pairing data");
    close(eut, &*node);
    assert_eq!(run(eut, node.bluetooth_advertising()), off);
    open(eut, &*node, Window::Basic);
    assert_eq!(run(eut, node.bluetooth_advertising()), off);
    assert_eq!(
        run(eut, node.pairing_info()).expect("pairing data"),
        plain,
        "the pairing data of the basic window never change"
    );
    stop(eut, &*node);
    assert_eq!(
        run(eut, node.bluetooth_advertising()),
        Err(crate::Error::NotRunning)
    );

    let Some(fixture) = eut.advertising() else {
        return;
    };
    assert!(
        !fixture.air.names_bluetooth(plain.qr_text.expose()),
        "the QR code of a node that does not advertise names Bluetooth"
    );
    let node = start_on(eut, &*fixture.engine, eut.storage());
    let advertising = run(eut, node.pairing_info()).expect("pairing data");
    assert!(
        fixture.air.names_bluetooth(advertising.qr_text.expose()),
        "the QR code of a node that advertises does not name Bluetooth"
    );
    assert_ne!(advertising.qr_text, plain.qr_text);
    assert_eq!(advertising.manual_code, plain.manual_code);
    assert_eq!(advertising.discriminator, plain.discriminator);
    stop(eut, &*node);
}

/// Rule "advertising over Bluetooth follows the commissioning window", the window: a node
/// that starts without a fabric advertises the discriminator of its identity; closing the
/// window takes it off the air and opening it puts it back; an enhanced window is advertised
/// with the discriminator the pairing data name for it; and a node that stops advertises
/// nothing.
pub fn bluetooth_advertising_follows_the_window(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.advertising() else {
        return;
    };
    let air = &*fixture.air;
    let own = eut.identity().discriminator;
    let node = start_on(eut, &*fixture.engine, eut.storage());

    // The window a node without a fabric opens at its start.
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    assert_eq!(
        expect_air(eut, air, "the first window", |seen| seen.is_some()),
        Some(own)
    );

    close(eut, &*node);
    expect_state(eut, &*node, BluetoothAdvertising::Idle);
    expect_air(eut, air, "after the window closed", |seen| seen.is_none());

    open(eut, &*node, Window::Basic);
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "the window opened again", |seen| {
        seen == Some(own)
    });

    if node.capabilities().enhanced_window {
        close(eut, &*node);
        expect_air(eut, air, "between two windows", |seen| seen.is_none());
        open(eut, &*node, Window::Enhanced);
        let enhanced = run(eut, node.pairing_info())
            .expect("the pairing data of the enhanced window")
            .discriminator;
        expect_state(eut, &*node, BluetoothAdvertising::Advertising);
        expect_air(eut, air, "the enhanced window", |seen| {
            seen == Some(enhanced)
        });
    }

    stop(eut, &*node);
    expect_air(eut, air, "after the node stopped", |seen| seen.is_none());

    // The same engine, started again on a storage of its own, advertises again.
    let again = start_on(eut, &*fixture.engine, eut.storage());
    expect_state(eut, &*again, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "the node started again", |seen| seen == Some(own));
    stop(eut, &*again);
    expect_air(eut, air, "after the second stop", |seen| seen.is_none());
}

/// Rule "advertising over Bluetooth follows the commissioning window", the adapter: one that
/// is gone when the window opens, or goes while it is open, is named and changes nothing
/// about the window; the node advertises again by itself once the adapter is back; and
/// while no window is open the node says nothing about an adapter it does not use.
pub fn bluetooth_adapter_that_is_lost_is_named_and_comes_back(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.advertising() else {
        return;
    };
    let air = &*fixture.air;
    let own = eut.identity().discriminator;
    let window_open = CommissioningState {
        commissioned: false,
        window: Some(Window::Basic),
    };
    let lost = BluetoothAdvertising::Unavailable(BluetoothFault::NoAdapter);

    // Gone before the node starts.
    air.unplug();
    let storage: Arc<dyn crate::Storage> = eut.storage();
    let node = start_on(eut, &*fixture.engine, storage);
    expect_state(eut, &*node, lost);
    assert_eq!(air.advertised(), None);
    assert_eq!(run(eut, node.commissioning_state()), Ok(window_open));
    assert!(
        run(eut, node.pairing_info()).is_ok(),
        "the node gives its pairing data without an adapter"
    );

    // Back while the window is open.
    air.plug();
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "the adapter is back", |seen| seen == Some(own));

    // Lost while the window is open, and back again.
    air.unplug();
    expect_state(eut, &*node, lost);
    assert_eq!(run(eut, node.commissioning_state()), Ok(window_open));
    air.plug();
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "the adapter is back again", |seen| {
        seen == Some(own)
    });

    // Without a window the adapter is nobody's business.
    close(eut, &*node);
    expect_state(eut, &*node, BluetoothAdvertising::Idle);
    air.unplug();
    assert_eq!(
        run(eut, node.bluetooth_advertising()),
        Ok(BluetoothAdvertising::Idle)
    );
    open(eut, &*node, Window::Basic);
    expect_state(eut, &*node, lost);
    air.plug();
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    stop(eut, &*node);
    expect_air(eut, air, "after the node stopped", |seen| seen.is_none());
}

/// Rule "advertising over Bluetooth follows the commissioning window and the network of the
/// host", the network: a node whose host has a network is not advertised and says why,
/// and its window is open as ever; when the host loses the network the node is advertised,
/// and when the network is back it is taken off the air. Without a window the network of
/// the host changes nothing. The text of the QR code names Bluetooth while the host has
/// no network, and only then.
pub fn bluetooth_advertising_follows_the_network_of_the_host(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.advertising() else {
        return;
    };
    let air = &*fixture.air;
    let own = eut.identity().discriminator;
    let window_open = CommissioningState {
        commissioned: false,
        window: Some(Window::Basic),
    };

    // On a network before the node starts.
    air.set_host_network(true);
    let node = start_on(eut, &*fixture.engine, eut.storage());
    expect_state(eut, &*node, BluetoothAdvertising::NotNeeded);
    assert_eq!(air.advertised(), None);
    assert_eq!(run(eut, node.commissioning_state()), Ok(window_open));
    let names_bluetooth = || {
        let code = run(eut, node.pairing_info()).expect("pairing data");
        air.names_bluetooth(code.qr_text.expose())
    };
    assert!(
        !names_bluetooth(),
        "the QR code of a node on a network names Bluetooth, where nothing is advertised"
    );

    // The network goes and comes back while the window is open.
    air.set_host_network(false);
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "the host lost its network", |seen| {
        seen == Some(own)
    });
    assert!(
        names_bluetooth(),
        "the QR code of a node that is advertised does not name Bluetooth"
    );
    air.set_host_network(true);
    expect_state(eut, &*node, BluetoothAdvertising::NotNeeded);
    expect_air(eut, air, "the host has a network again", |seen| {
        seen.is_none()
    });
    assert!(!names_bluetooth(), "the QR code still names Bluetooth");
    assert_eq!(run(eut, node.commissioning_state()), Ok(window_open));

    // An adapter nobody uses is nobody's business.
    air.unplug();
    assert_eq!(
        run(eut, node.bluetooth_advertising()),
        Ok(BluetoothAdvertising::NotNeeded)
    );
    air.plug();

    // Without a window there is nothing to advertise, network or not.
    close(eut, &*node);
    expect_state(eut, &*node, BluetoothAdvertising::Idle);
    air.set_host_network(false);
    assert_eq!(
        run(eut, node.bluetooth_advertising()),
        Ok(BluetoothAdvertising::Idle)
    );
    open(eut, &*node, Window::Basic);
    expect_state(eut, &*node, BluetoothAdvertising::Advertising);
    expect_air(eut, air, "a window on a host without a network", |seen| {
        seen == Some(own)
    });
    stop(eut, &*node);
    expect_air(eut, air, "after the node stopped", |seen| seen.is_none());
}
