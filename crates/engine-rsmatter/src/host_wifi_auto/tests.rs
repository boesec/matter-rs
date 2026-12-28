//! The choice between the two network services, each a fake on a bus of its own.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::host_wifi::{HostUnderTest, SimulatedHost};
use matter_rs_engine::{HostWifi, WifiCredentials, WifiFault};

use super::AutoWifi;
use crate::host_wifi_nm::fake::FakeNm;
use crate::host_wifi_wpa::fake::FakeWpa;

const WAIT: Duration = Duration::from_secs(30);

const HOME: &[u8] = b"choice-home";
const HOME_PASSWORD: &[u8] = b"choice-home-password";

fn run<T>(future: impl Future<Output = T>) -> T {
    block_on_within(future, WAIT)
}

fn home() -> WifiCredentials {
    WifiCredentials::new(HOME, HOME_PASSWORD)
}

/// A host with both services, the network in range of both.
fn host() -> (FakeNm, FakeWpa) {
    let nm = FakeNm::start();
    let wpa = FakeWpa::start();
    nm.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    wpa.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    (nm, wpa)
}

fn auto(nm: &FakeNm, wpa: &FakeWpa) -> AutoWifi {
    AutoWifi::of(nm.backend(), wpa.backend())
}

/// The calls that change something at `wpa_supplicant`.
fn changes_of(wpa: &FakeWpa) -> Vec<String> {
    wpa.calls()
        .into_iter()
        .filter(|call| {
            ["AddNetwork", "RemoveNetwork", "SaveConfig", "Scan"].contains(&call.as_str())
        })
        .collect()
}

/// The calls that change something at `NetworkManager`.
fn changes_of_nm(nm: &FakeNm) -> Vec<String> {
    nm.calls()
        .into_iter()
        .filter(|call| {
            matches!(
                call.as_str(),
                "ActivateConnection"
                    | "DeactivateConnection"
                    | "Disconnect"
                    | "RequestScan"
                    | "AddConnection2"
                    | "Update2"
                    | "Delete"
            )
        })
        .collect()
}

/// The contract suite on a host whose Wi-Fi `NetworkManager` manages, with the
/// `wpa_supplicant` it uses beside it: all of it is done through `NetworkManager`.
mod contract_with_network_manager {
    use super::{Arc, FakeNm, FakeWpa, HostUnderTest, HostWifi, SimulatedHost, auto, changes_of};

    struct OnBoth;

    impl HostUnderTest for OnBoth {
        fn host(&self) -> Box<dyn SimulatedHost> {
            Box::new(Host(FakeNm::start(), FakeWpa::start()))
        }
    }

    struct Host(FakeNm, FakeWpa);

    impl SimulatedHost for Host {
        fn backend(&self) -> Arc<dyn HostWifi> {
            Arc::new(auto(&self.0, &self.1))
        }

        fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
            self.0.put_on_air(ssid, password, rssi);
            self.1.put_on_air(ssid, password, rssi);
        }

        fn take_off_air(&self, ssid: &[u8]) {
            self.0.take_off_air(ssid);
            self.1.take_off_air(ssid);
        }

        fn give_no_address(&self, ssid: &[u8]) {
            self.0.give_no_address(ssid);
        }

        fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
            self.0.add_foreign(ssid, password, join);
        }

        fn foreign(&self) -> String {
            self.0.foreign()
        }

        fn joined(&self) -> Option<Vec<u8>> {
            self.0.joined()
        }

        fn own(&self) -> Vec<(Vec<u8>, bool)> {
            self.0.own()
        }

        fn restart(&self) {
            self.0.restart();
        }

        fn deny(&self, denied: bool) {
            self.0.deny(denied);
        }

        fn hold_joins(&self, held: bool) {
            self.0.hold_joins(held);
        }
    }

    impl Drop for Host {
        /// Whatever a case did: `wpa_supplicant` was asked for nothing.
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert_eq!(self.0.violations(), Vec::<String>::new());
                assert_eq!(changes_of(&self.1), Vec::<String>::new());
                assert_eq!(self.1.networks(), Vec::new());
            }
        }
    }

    matter_rs_engine::host_wifi_contract_tests!(OnBoth);
}

/// The contract suite on a host with `wpa_supplicant` and a `NetworkManager` that leaves
/// the Wi-Fi interface alone: all of it is done through `wpa_supplicant`.
mod contract_with_wpa_supplicant {
    use super::{
        Arc, FakeNm, FakeWpa, HostUnderTest, HostWifi, SimulatedHost, auto, changes_of_nm,
    };

    struct OnWpa;

    impl HostUnderTest for OnWpa {
        fn host(&self) -> Box<dyn SimulatedHost> {
            let nm = FakeNm::start();
            nm.leave_unmanaged(true);
            Box::new(Host(nm, FakeWpa::start()))
        }
    }

    struct Host(FakeNm, FakeWpa);

    impl SimulatedHost for Host {
        fn backend(&self) -> Arc<dyn HostWifi> {
            Arc::new(auto(&self.0, &self.1))
        }

        fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
            self.0.put_on_air(ssid, password, rssi);
            self.1.put_on_air(ssid, password, rssi);
        }

        fn take_off_air(&self, ssid: &[u8]) {
            self.0.take_off_air(ssid);
            self.1.take_off_air(ssid);
        }

        fn give_no_address(&self, ssid: &[u8]) {
            self.1.give_no_address(ssid);
        }

        fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
            self.1.add_foreign(ssid, password, join);
        }

        fn foreign(&self) -> String {
            self.1.foreign()
        }

        fn joined(&self) -> Option<Vec<u8>> {
            self.1.joined()
        }

        fn own(&self) -> Vec<(Vec<u8>, bool)> {
            self.1.own()
        }

        fn restart(&self) {
            self.1.restart();
        }

        fn deny(&self, denied: bool) {
            self.1.deny(denied);
        }

        fn hold_joins(&self, held: bool) {
            self.1.hold_joins(held);
        }
    }

    impl Drop for Host {
        /// Whatever a case did: `NetworkManager` was asked to change nothing.
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert_eq!(self.1.violations(), Vec::<String>::new());
                assert_eq!(changes_of_nm(&self.0), Vec::<String>::new());
                assert_eq!(self.0.own(), Vec::new());
            }
        }
    }

    matter_rs_engine::host_wifi_contract_tests!(OnWpa);
}

/// `NetworkManager` manages the interface: it is the one, although `wpa_supplicant` has
/// the interface too.
#[test]
fn network_manager_is_used_where_it_manages_the_interface() {
    let (nm, wpa) = host();
    let backend = auto(&nm, &wpa);
    assert_eq!(backend.name(), "auto");
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(backend.name(), "network-manager");
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(nm.joined().as_deref(), Some(HOME));
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(nm.own(), [(HOME.to_vec(), true)]);
    assert_eq!(changes_of(&wpa), Vec::<String>::new());
    assert_eq!(wpa.networks(), Vec::new());
}

/// No `NetworkManager`, or one that leaves the interface alone: `wpa_supplicant` is the
/// one, and `NetworkManager` is asked to change nothing.
#[test]
fn wpa_supplicant_is_used_where_network_manager_does_not_manage_the_interface() {
    for absent in [true, false] {
        let (nm, wpa) = host();
        if absent {
            nm.supplicant_alone(true);
        } else {
            nm.leave_unmanaged(true);
        }
        let backend = auto(&nm, &wpa);
        assert_eq!(run(backend.probe()), Ok(()), "absent: {absent}");
        assert_eq!(backend.name(), "wpa-supplicant");
        assert_eq!(run(backend.connect(home())), Ok(()));
        assert_eq!(wpa.joined().as_deref(), Some(HOME));
        assert_eq!(run(backend.commit()), Ok(()));
        assert_eq!(wpa.own(), [(HOME.to_vec(), true)]);
        assert_eq!(changes_of_nm(&nm), Vec::<String>::new(), "absent: {absent}");
        assert_eq!(nm.own(), Vec::new());
        assert_eq!(wpa.violations(), Vec::<String>::new());
    }
}

/// A decision stands: when the service that was chosen goes away, the other one is not
/// taken instead, whatever it would say.
#[test]
fn the_choice_is_kept() {
    // Chosen: `NetworkManager`, which then stops.
    let (nm, wpa) = host();
    let backend = auto(&nm, &wpa);
    assert_eq!(run(backend.connect(home())), Ok(()));
    nm.supplicant_alone(true);
    assert_ne!(run(backend.probe()), Ok(()));
    assert_ne!(run(backend.connect(home())), Ok(()));
    assert_eq!(backend.name(), "network-manager");
    assert_eq!(changes_of(&wpa), Vec::<String>::new());

    // Chosen: `wpa_supplicant`, and then `NetworkManager` takes the interface.
    let (nm, wpa) = host();
    nm.leave_unmanaged(true);
    let backend = auto(&nm, &wpa);
    assert_eq!(run(backend.connect(home())), Ok(()));
    nm.leave_unmanaged(false);
    assert_eq!(run(backend.revert()), Ok(()));
    assert_eq!(wpa.own(), Vec::new());
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(wpa.joined().as_deref(), Some(HOME));
    assert_eq!(backend.name(), "wpa-supplicant");
    assert_eq!(changes_of_nm(&nm), Vec::<String>::new());
}

/// While neither service has the interface, nothing is decided and nothing changed, and
/// the fault says what is missing. The service that turns up later is the one.
#[test]
fn nothing_is_decided_while_neither_has_the_interface() {
    // Neither is there.
    let (nm, wpa) = host();
    nm.supplicant_alone(true);
    wpa.on_bus(false);
    let backend = auto(&nm, &wpa);
    let gone = Err(WifiFault::ServiceUnreachable);
    assert_eq!(run(backend.probe()), gone);
    assert_eq!(run(backend.connect(home())), gone);
    assert_eq!(run(backend.revert()), gone);
    assert_eq!(run(backend.forget()), gone);
    assert_eq!(run(backend.joined()), Err(WifiFault::ServiceUnreachable));
    assert_eq!(run(backend.missing_rights()), Vec::<String>::new());
    assert_eq!(backend.name(), "auto");
    wpa.on_bus(true);
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(backend.name(), "wpa-supplicant");
    assert_eq!(changes_of_nm(&nm), Vec::<String>::new());

    // `NetworkManager` without a Wi-Fi interface, no `wpa_supplicant`: what
    // `NetworkManager` lacks is named.
    let (nm, wpa) = host();
    nm.set_device(None);
    wpa.on_bus(false);
    let backend = auto(&nm, &wpa);
    assert_eq!(run(backend.probe()), Err(WifiFault::NoInterface));
    assert_eq!(run(backend.connect(home())), Err(WifiFault::NoInterface));
    assert_eq!(backend.name(), "auto");
    nm.set_device(Some("wlan0"));
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(backend.name(), "network-manager");

    // A host this build cannot set up is named as that, with `NetworkManager` there or
    // not: `wpa_supplicant` that is reached over its control socket only.
    for unmanaged in [true, false] {
        let (nm, wpa) = host();
        if unmanaged {
            nm.leave_unmanaged(true);
        } else {
            nm.supplicant_alone(true);
        }
        wpa.without_dbus();
        let backend = auto(&nm, &wpa);
        assert_eq!(run(backend.probe()), Err(WifiFault::NotSupported));
        assert_eq!(run(backend.connect(home())), Err(WifiFault::NotSupported));
        assert_eq!(changes_of(&wpa), Vec::<String>::new());
        assert_eq!(changes_of_nm(&nm), Vec::<String>::new());
    }

    // `wpa_supplicant` has no interface, or another one.
    let (nm, wpa) = host();
    nm.supplicant_alone(true);
    wpa.set_interface(None);
    let backend = auto(&nm, &wpa);
    assert_eq!(run(backend.probe()), Err(WifiFault::NoInterface));
    assert_eq!(backend.name(), "auto");
}

/// The interface that was named is the one both are asked about.
#[test]
fn the_interface_that_was_named_decides() {
    let (nm, wpa) = host();
    // `NetworkManager` has `wlan0`, `wpa_supplicant` has `wlan1`.
    wpa.set_interface(Some("wlan1"));
    let backend = auto(&nm, &wpa).with_interface("wlan1");
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(backend.name(), "wpa-supplicant");
    let backend = auto(&nm, &wpa).with_interface("wlan0");
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(backend.name(), "network-manager");
}
