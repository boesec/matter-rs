//! The backend against a `NetworkManager` of the test, on a bus of the test.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::host_wifi::{HostUnderTest, SimulatedHost};
use matter_rs_engine::{HostWifi, JoinedWifi, WifiBand, WifiCredentials, WifiFault, WifiSecurity};

use super::fake::FakeNm;
use super::{
    AccessPoint, Key, NetworkManagerWifi, PROFILE_NAME, RIGHTS, SLOTS, Times, Trouble,
    band_and_channel, bssid_of, key_for, reason_fault, rssi_of, trouble_of, whole_seconds,
};
use crate::contract_on_rsmatter::{capture, line_with_a_secret};

const WAIT: Duration = Duration::from_secs(30);
const LOOK: Duration = Duration::from_millis(5);

const HOME: &[u8] = b"backend-home";
const HOME_PASSWORD: &[u8] = b"backend-home-password";
const ATTIC: &[u8] = b"backend-attic";
const ATTIC_PASSWORD: &[u8] = b"backend-attic-password";
const OTHER: &[u8] = b"backend-other";
const OTHER_PASSWORD: &[u8] = b"backend-other-password";

/// The contract suite: every rule of a backend, on the fake `NetworkManager`.
mod contract {
    use super::{Arc, FakeNm, HostUnderTest, HostWifi, SimulatedHost};

    struct OnFakeNm;

    impl HostUnderTest for OnFakeNm {
        fn host(&self) -> Box<dyn SimulatedHost> {
            Box::new(Host(FakeNm::start()))
        }
    }

    struct Host(FakeNm);

    impl SimulatedHost for Host {
        fn backend(&self) -> Arc<dyn HostWifi> {
            Arc::new(self.0.backend())
        }

        fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
            self.0.put_on_air(ssid, password, rssi);
        }

        fn take_off_air(&self, ssid: &[u8]) {
            self.0.take_off_air(ssid);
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
        /// Whatever a case did, nothing was done to a profile of somebody else.
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert_eq!(self.0.violations(), Vec::<String>::new());
            }
        }
    }

    matter_rs_engine::host_wifi_contract_tests!(OnFakeNm);
}

fn run<T>(future: impl Future<Output = T>) -> T {
    block_on_within(future, WAIT)
}

#[track_caller]
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(LOOK);
    }
}

fn home() -> WifiCredentials {
    WifiCredentials::new(HOME, HOME_PASSWORD)
}

/// A host with two networks in range and somebody else's connection to a third, which it
/// is on.
fn furnished() -> FakeNm {
    let nm = FakeNm::start();
    nm.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    nm.put_on_air(ATTIC, Some(ATTIC_PASSWORD), -60);
    nm.put_on_air(OTHER, Some(OTHER_PASSWORD), -70);
    nm.add_foreign(OTHER, Some(OTHER_PASSWORD), true);
    wait_until("the host is on the other network", || {
        nm.joined().as_deref() == Some(OTHER)
    });
    nm
}

/// Checks that the host is as [`furnished`] left it.
#[track_caller]
fn assert_untouched(nm: &FakeNm, foreign: &str) {
    wait_until("the host is back on the other network", || {
        nm.joined().as_deref() == Some(OTHER)
    });
    assert_eq!(nm.own(), Vec::new(), "something of the backend is left");
    assert_eq!(nm.foreign(), foreign, "somebody else's connection changed");
    assert_eq!(nm.violations(), Vec::<String>::new());
}

/// Polls `call` until the call of the fake that comes after `calls` others waits, then
/// gives it up and lets the fake go on. `false` when `call` ended before that.
fn give_up_at<T>(
    nm: &FakeNm,
    calls: usize,
    mut call: Pin<Box<dyn Future<Output = T> + '_>>,
) -> bool {
    nm.hold_at(calls);
    let mut context = Context::from_waker(Waker::noop());
    let end = Instant::now() + WAIT;
    let mut given_up = true;
    while !nm.waiting() {
        if call.as_mut().poll(&mut context).is_ready() {
            given_up = false;
            break;
        }
        assert!(Instant::now() < end, "call {calls} was never made");
        std::thread::sleep(LOOK);
    }
    drop(call);
    nm.release();
    given_up
}

/// "Nothing is left halfway", at every call a join makes: whichever answer the join was
/// waiting for when its caller gave up, the host is as it was afterwards, and the backend
/// is good for the next join.
#[test]
fn a_join_given_up_at_any_call_is_taken_back() {
    // How many calls a join makes: the look-ups while it waits for the device vary.
    let calls = {
        let nm = furnished();
        let backend = nm.backend();
        assert_eq!(run(backend.connect(home())), Ok(()));
        nm.calls().len()
    };
    assert!(calls > 20, "a join of {calls} calls");
    let mut given_up = 0;
    for at in 0..calls + 4 {
        let nm = furnished();
        let foreign = nm.foreign();
        let backend = nm.backend();
        given_up += usize::from(give_up_at(&nm, at, backend.connect(home())));
        // Asked after what the worker still has to do, so answered after it.
        assert_eq!(run(backend.revert()), Ok(()), "after call {at}");
        assert_untouched(&nm, &foreign);

        assert_eq!(run(backend.connect(home())), Ok(()), "after call {at}");
        assert_eq!(nm.joined().as_deref(), Some(HOME));
        assert_eq!(run(backend.revert()), Ok(()));
        assert_untouched(&nm, &foreign);
    }
    assert!(
        given_up >= calls - 4,
        "only {given_up} of {calls} joins were given up"
    );
}

/// A join that ended well and whose answer nobody took is taken back as well: the caller
/// never learned of it.
#[test]
fn a_join_whose_answer_nobody_took_is_taken_back() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend();
    {
        let mut join = backend.connect(home());
        let mut context = Context::from_waker(Waker::noop());
        assert!(join.as_mut().poll(&mut context).is_pending());
        wait_until("the host is on the network", || {
            nm.joined().as_deref() == Some(HOME)
        });
        // Time for the worker to answer.
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&nm, &foreign);
}

/// A call that is never polled does nothing.
#[test]
fn a_call_nobody_polled_is_not_made() {
    let nm = furnished();
    let backend = nm.backend();
    drop(backend.connect(home()));
    drop(backend.forget());
    assert_eq!(run(backend.probe()), Ok(()));
    assert!(!nm.calls().iter().any(|call| call == "AddConnection2"));
    assert_eq!(nm.own(), Vec::new());
}

/// What the host does by itself while a join is prepared is not taken for the join: after
/// the earlier trial is deleted the host goes for a connection it knows, and when the new
/// trial is activated the device tells the end of that attempt.
#[test]
fn what_the_host_tries_by_itself_is_not_taken_for_the_join() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));

    nm.hold_joins(true);
    // After the backend listens to the device and before it activates its profile.
    nm.hold_call("AddConnection2");
    let mut join = backend.connect(WifiCredentials::new(ATTIC, ATTIC_PASSWORD));
    let mut context = Context::from_waker(Waker::noop());
    assert!(join.as_mut().poll(&mut context).is_pending());
    wait_until("the backend is about to add its profile", || nm.waiting());
    wait_until("the host goes for the connection it knows", || {
        nm.joining().as_deref() == Some(OTHER)
    });
    nm.release();
    wait_until("the device joins with the profile of the backend", || {
        nm.joining().as_deref() == Some(ATTIC)
    });
    nm.hold_joins(false);
    assert_eq!(run(join), Ok(()));
    assert_eq!(nm.joined().as_deref(), Some(ATTIC));
    assert_eq!(nm.own(), [(ATTIC.to_vec(), false)]);
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&nm, &foreign);
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Commit,
    Revert,
    Forget,
}

impl Action {
    fn call(
        self,
        backend: &NetworkManagerWifi,
    ) -> Pin<Box<dyn Future<Output = Result<(), WifiFault>> + '_>> {
        match self {
            Self::Commit => backend.commit(),
            Self::Revert => backend.revert(),
            Self::Forget => backend.forget(),
        }
    }

    /// Whether the host is where the action leaves it.
    fn done(self, nm: &FakeNm) -> bool {
        match self {
            Self::Commit => {
                nm.own() == [(HOME.to_vec(), true)] && nm.joined().as_deref() == Some(HOME)
            }
            Self::Revert | Self::Forget => {
                nm.own().is_empty() && nm.joined().as_deref() == Some(OTHER)
            }
        }
    }
}

/// "Nothing is left halfway", for the calls that are not taken back: a commit, a revert
/// and a removal whose caller gave up at any of their calls run to their end.
#[test]
fn commit_revert_and_forget_run_to_their_end_whoever_waits() {
    for action in [Action::Commit, Action::Revert, Action::Forget] {
        let calls = {
            let nm = furnished();
            let backend = nm.backend();
            assert_eq!(run(backend.connect(home())), Ok(()));
            let before = nm.calls().len();
            assert_eq!(run(action.call(&backend)), Ok(()));
            let calls = nm.calls().len() - before;
            wait_until("the action is done", || action.done(&nm));
            calls
        };
        assert!(calls >= 3, "{action:?} of {calls} calls");
        for at in 0..calls {
            let nm = furnished();
            let foreign = nm.foreign();
            let backend = nm.backend();
            assert_eq!(run(backend.connect(home())), Ok(()));
            let before = nm.calls().len();
            assert!(
                give_up_at(&nm, before + at, action.call(&backend)),
                "{action:?} ended before its call {at}"
            );
            wait_until("the action ran to its end", || action.done(&nm));
            assert_eq!(nm.foreign(), foreign, "{action:?} given up at {at}");
            assert_eq!(nm.violations(), Vec::<String>::new());
        }
    }
}

/// What the profile of a trial is: recognisable, bound to the Wi-Fi interface, in memory,
/// and not joined by the host itself. Committing hands no password over again.
#[test]
fn the_profile_is_recognisable_and_the_password_is_handed_over_once() {
    let nm = furnished();
    let backend = nm.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    let own: Vec<_> = nm
        .profiles()
        .into_iter()
        .filter(|profile| SLOTS.contains(&profile.uuid.as_str()))
        .collect();
    assert_eq!(own.len(), 1);
    let trial = &own[0];
    assert_eq!(trial.name, PROFILE_NAME);
    assert_eq!(NetworkManagerWifi::PROFILE_NAME, "matter-rs-wifi");
    assert_eq!(trial.interface.as_deref(), Some("wlan0"));
    assert_eq!(trial.ssid, HOME);
    assert_eq!(trial.key_management.as_deref(), Some("wpa-psk"));
    assert_eq!(
        trial.password.as_deref().map(str::as_bytes),
        Some(HOME_PASSWORD)
    );
    assert!(!trial.saved && trial.blocked && !trial.hidden);

    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(nm.own(), [(HOME.to_vec(), true)]);
    let calls = nm.calls();
    let count = |method: &str| calls.iter().filter(|call| *call == method).count();
    assert_eq!(count("AddConnection2"), 1);
    assert_eq!(count("Update2"), 1);
    assert_eq!(count("GetSecrets"), 0);
}

/// A commit that was interrupted between its two steps leaves both profiles of the
/// backend on disk. The next join makes room, and its commit leaves one.
#[test]
fn two_profiles_left_by_an_interrupted_commit_become_one() {
    let nm = furnished();
    let foreign = nm.foreign();
    nm.add_profile(SLOTS[0], ATTIC, Some(ATTIC_PASSWORD));
    nm.add_profile(SLOTS[1], ATTIC, Some(ATTIC_PASSWORD));
    let backend = nm.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    let mut own = nm.own();
    own.sort();
    assert_eq!(own, [(ATTIC.to_vec(), true), (HOME.to_vec(), false)]);
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(nm.own(), [(HOME.to_vec(), true)]);
    assert_eq!(nm.foreign(), foreign);
}

/// A device that says nothing about its state is looked at: the join still ends, and a
/// join that fails is still named as failed, without its reason.
#[test]
fn a_join_is_seen_through_without_signals() {
    let nm = furnished();
    let foreign = nm.foreign();
    nm.be_silent();
    let backend = nm.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(nm.joined().as_deref(), Some(HOME));
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&nm, &foreign);

    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(backend.connect(wrong)), Err(WifiFault::Failed));
    assert_untouched(&nm, &foreign);
}

/// A join that takes longer than the backend allows is named as that and taken back.
#[test]
fn a_join_that_takes_too_long_is_taken_back() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend_with(Times {
        call: Duration::from_secs(10),
        join: Duration::from_millis(400),
        scan: Duration::from_secs(1),
        look: Duration::from_millis(20),
    });
    nm.hold_joins(true);
    assert_eq!(run(backend.connect(home())), Err(WifiFault::TimedOut));
    nm.hold_joins(false);
    assert_untouched(&nm, &foreign);
}

/// A service that does not answer a call is named as unreachable; the call does not wait
/// for ever.
#[test]
fn a_call_that_is_not_answered_ends() {
    let nm = furnished();
    let backend = nm.backend_with(Times {
        call: Duration::from_millis(200),
        join: Duration::from_secs(5),
        scan: Duration::from_secs(1),
        look: Duration::from_millis(20),
    });
    assert_eq!(run(backend.probe()), Ok(()));
    nm.hold_call("GetDevices");
    assert_eq!(run(backend.probe()), Err(WifiFault::ServiceUnreachable));
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::ServiceUnreachable)
    );
    nm.release();
    assert_eq!(nm.own(), Vec::new());
}

/// How a network is secured decides how it is joined, and what cannot be joined is named.
#[test]
fn the_security_of_the_network_decides_how_it_is_joined() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend();
    let key_management = || {
        nm.profiles()
            .into_iter()
            .find(|profile| SLOTS.contains(&profile.uuid.as_str()))
            .map(|profile| profile.key_management)
    };

    // An open network takes no password, and is not joined with one.
    nm.put_on_air(b"backend-open", None, -50);
    let open = WifiCredentials::new(&b"backend-open"[..], Vec::new());
    assert_eq!(run(backend.connect(open)), Ok(()));
    assert_eq!(key_management(), Some(None));
    assert_eq!(run(backend.revert()), Ok(()));
    let with_password = WifiCredentials::new(&b"backend-open"[..], HOME_PASSWORD);
    assert_eq!(
        run(backend.connect(with_password)),
        Err(WifiFault::UnsupportedSecurity)
    );
    assert_untouched(&nm, &foreign);

    // A secured network without a password.
    let without = WifiCredentials::new(HOME, Vec::new());
    assert_eq!(run(backend.connect(without)), Err(WifiFault::AuthFailed));

    // A password that is no text cannot be handed to the service.
    let no_text = WifiCredentials::new(HOME, vec![0xff; 12]);
    assert_eq!(
        run(backend.connect(no_text)),
        Err(WifiFault::UnsupportedSecurity)
    );

    // WEP, and a network for enterprise logins only.
    nm.secure(HOME, 0x1, 0, 0);
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::UnsupportedSecurity)
    );
    nm.secure(HOME, 0x1, 0, 0x200 | 0x8);
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::UnsupportedSecurity)
    );
    assert_untouched(&nm, &foreign);

    // WPA3 only.
    nm.secure(HOME, 0x1, 0, 0x400 | 0x8);
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(key_management(), Some(Some(String::from("sae"))));
    assert_eq!(run(backend.revert()), Ok(()));
    // The real service says of a password WPA3 refuses that the network was not found.
    // A network that is still in range was found: it is the password.
    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(backend.connect(wrong)), Err(WifiFault::AuthFailed));
    assert_untouched(&nm, &foreign);
    // WPA2 and WPA3 together.
    nm.secure(HOME, 0x1, 0, 0x100 | 0x400 | 0x8);
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(key_management(), Some(Some(String::from("wpa-psk"))));
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&nm, &foreign);
}

/// The real service takes a request for a scan while one of its own is under way, and
/// scans again after it. The scan that ends first did not look for the name: the backend
/// waits for the one that did.
#[test]
fn a_scan_that_was_under_way_is_not_taken_for_the_one_asked_for() {
    let nm = furnished();
    nm.hide(HOME);
    let backend = nm.backend();
    nm.scan_by_itself();
    let found = run(backend.scan(Some(HOME.to_vec()))).expect("a scan for the network");
    assert_eq!(found.len(), 1);

    let nm = furnished();
    nm.hide(HOME);
    nm.scan_by_itself();
    assert_eq!(run(nm.backend().connect(home())), Ok(()));
}

/// A network that hides its name is found by a scan for it and joined with a profile that
/// says so.
#[test]
fn a_hidden_network_is_found_by_its_name() {
    let nm = furnished();
    nm.hide(HOME);
    let backend = nm.backend();
    let listed = run(backend.scan(None)).expect("a scan");
    assert!(listed.iter().all(|network| network.ssid != HOME));

    assert_eq!(run(backend.connect(home())), Ok(()));
    let hidden: Vec<bool> = nm
        .profiles()
        .into_iter()
        .filter(|profile| SLOTS.contains(&profile.uuid.as_str()))
        .map(|profile| profile.hidden)
        .collect();
    assert_eq!(hidden, [true]);
    assert_eq!(
        run(backend.joined()),
        Ok(Some(JoinedWifi {
            ssid: HOME.to_vec(),
            trial: true,
        }))
    );
    let found = run(backend.scan(Some(HOME.to_vec()))).expect("a scan for the network");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].security, WifiSecurity::wpa2());
    assert_eq!(found[0].band, WifiBand::Band2G4);
    assert_eq!(found[0].channel, 6);
    assert_eq!(found[0].bssid[..5], [2, 0, 0, 0, 0]);
}

/// A radio that is switched off and a host without the Wi-Fi interface are named, and
/// nothing is tried.
#[test]
fn a_host_that_cannot_join_says_why() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend();
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(
        backend.limits().bands,
        [WifiBand::Band2G4, WifiBand::Band5G]
    );

    nm.switch_radio(false);
    assert_eq!(run(backend.probe()), Err(WifiFault::RadioOff));
    assert_eq!(run(backend.scan(None)), Err(WifiFault::RadioOff));
    assert_eq!(run(backend.connect(home())), Err(WifiFault::RadioOff));
    nm.switch_radio(true);

    let elsewhere = nm.backend().with_interface("wlan1");
    assert_eq!(run(elsewhere.probe()), Err(WifiFault::NoInterface));
    assert_eq!(run(elsewhere.connect(home())), Err(WifiFault::NoInterface));
    let named = nm.backend().with_interface("wlan0");
    assert_eq!(run(named.probe()), Ok(()));

    nm.set_device(None);
    assert_eq!(run(backend.probe()), Err(WifiFault::NoInterface));
    assert_eq!(run(backend.joined()), Err(WifiFault::NoInterface));
    nm.set_device(Some("wlan0"));
    assert!(!nm.calls().iter().any(|call| call == "AddConnection2"));
    assert_untouched(&nm, &foreign);
}

/// A bus that is gone is a service that is unreachable, for every call.
#[test]
fn a_bus_that_is_gone_is_named() {
    let nm = furnished();
    let backend = nm.backend();
    assert_eq!(run(backend.probe()), Ok(()));
    drop(nm);
    let gone = Err(WifiFault::ServiceUnreachable);
    wait_until("the end of the bus is seen", || {
        run(backend.probe()) == gone
    });
    assert_eq!(run(backend.connect(home())), gone);
    assert_eq!(run(backend.commit()), gone);
    assert_eq!(run(backend.revert()), gone);
    assert_eq!(run(backend.forget()), gone);
    assert_eq!(run(backend.joined()), Err(WifiFault::ServiceUnreachable));
    assert_eq!(run(backend.scan(None)), Err(WifiFault::ServiceUnreachable));
    assert_eq!(run(backend.missing_rights()), Vec::<String>::new());
}

/// The tests of this crate cannot reach the network service of the machine they run on:
/// a backend without a bus of a test finds no service, and a bus that is not a socket of a
/// test is refused.
#[test]
fn tests_have_no_way_to_the_system_bus() {
    let backend = NetworkManagerWifi::new();
    assert_eq!(run(backend.probe()), Err(WifiFault::ServiceUnreachable));
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::ServiceUnreachable)
    );
    assert_eq!(run(backend.forget()), Err(WifiFault::ServiceUnreachable));
    for address in [
        "unix:path=/run/dbus/system_bus_socket",
        "unix:path=/var/run/dbus/system_bus_socket",
        "tcp:host=localhost,port=1",
    ] {
        let refused = std::panic::catch_unwind(|| NetworkManagerWifi::new().on_bus(address));
        assert!(refused.is_err(), "{address}");
    }
}

/// What a commissioner is told about the time a join takes covers the join and the calls
/// around it.
#[test]
fn the_limits_cover_what_the_backend_waits_for() {
    let limits = NetworkManagerWifi::new().limits();
    assert_eq!(limits.connect_time, Duration::from_secs(90));
    assert_eq!(limits.scan_time, Duration::from_secs(30));
    assert_eq!(limits.bands, [WifiBand::Band2G4]);
    assert_eq!(
        whole_seconds(Duration::from_millis(1)),
        Duration::from_secs(1)
    );
    assert_eq!(
        whole_seconds(Duration::from_secs(900)),
        Duration::from_secs(255)
    );
    assert_eq!(NetworkManagerWifi::new().name(), "network-manager");
    assert_eq!(NetworkManagerWifi::RIGHTS, RIGHTS);
}

/// The first line that holds one of the secrets, as text, as hexadecimal digits or as the
/// numbers of its bytes.
fn secret_in(lines: &[Arc<str>], secrets: &[&[u8]]) -> Option<String> {
    let mut renderings = Vec::new();
    for secret in secrets {
        renderings.push(String::from_utf8_lossy(secret).into_owned());
        renderings.push(secret.iter().map(|byte| format!("{byte:02x}")).collect());
        renderings.push(secret.iter().map(|byte| format!("{byte:02X}")).collect());
        let numbers: Vec<String> = secret.iter().map(u8::to_string).collect();
        renderings.push(numbers.join(", "));
    }
    line_with_a_secret(lines, &renderings).map(str::to_owned)
}

/// "The password is a secret": nothing the backend logs, at any level, holds a password or
/// the name of a network, whether the join works, fails or is refused, and neither does
/// what it answers.
#[test]
fn nothing_logged_holds_a_password_or_a_name() {
    const NAME: &[u8] = b"logged-network-name";
    const PASSWORD: &[u8] = b"logged-network-password";
    const WRONG: &[u8] = b"logged-wrong-password";
    let capture = capture();
    let recording = capture.record();
    let nm = furnished();
    nm.put_on_air(NAME, Some(PASSWORD), -30);
    let backend = nm.backend();
    let mut said = Vec::new();

    let wrong = backend.connect(WifiCredentials::new(NAME, WRONG));
    said.push(format!("{:?}", run(wrong)));
    nm.deny(true);
    let denied = backend.connect(WifiCredentials::new(NAME, PASSWORD));
    said.push(format!("{:?}", run(denied)));
    nm.deny(false);
    let nowhere = backend.connect(WifiCredentials::new(&b"logged-nowhere-name"[..], PASSWORD));
    said.push(format!("{:?}", run(nowhere)));
    assert_eq!(
        run(backend.connect(WifiCredentials::new(NAME, PASSWORD))),
        Ok(())
    );
    said.push(format!("{:?}", run(backend.joined())));
    said.push(format!("{:?}", run(backend.scan(None))));
    assert_eq!(run(backend.commit()), Ok(()));
    // A removal that is refused is logged with the name of the error.
    nm.deny(true);
    said.push(format!("{:?}", run(backend.forget())));
    nm.deny(false);
    assert_eq!(run(backend.forget()), Ok(()));
    drop(backend);
    drop(nm);
    drop(recording);

    assert_eq!(
        said[..3],
        [
            "Err(AuthFailed)",
            "Err(AccessDenied)",
            "Err(NetworkNotFound)"
        ]
    );
    let said: Vec<Arc<str>> = said.into_iter().map(Arc::from).collect();
    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.contains(
            "the network service refused Delete: org.freedesktop.NetworkManager.PermissionDenied"
        )),
        "the log does not say what was refused"
    );
    let secrets: [&[u8]; 4] = [PASSWORD, WRONG, NAME, b"logged-nowhere-name"];
    assert_eq!(secret_in(&lines, &secrets), None, "a secret in a log line");
    assert_eq!(secret_in(&said, &secrets), None, "a secret in an answer");
}

#[test]
fn reasons_of_the_device_are_named() {
    for (reason, fault) in [
        (7, WifiFault::AuthFailed),
        (8, WifiFault::AuthFailed),
        (9, WifiFault::UnsupportedSecurity),
        (11, WifiFault::TimedOut),
        (5, WifiFault::NoAddress),
        (6, WifiFault::NoAddress),
        (15, WifiFault::NoAddress),
        (16, WifiFault::NoAddress),
        (17, WifiFault::NoAddress),
        (53, WifiFault::NetworkNotFound),
        (0, WifiFault::Failed),
        (1, WifiFault::Failed),
        (u32::MAX, WifiFault::Failed),
    ] {
        assert_eq!(reason_fault(reason), fault, "reason {reason}");
    }
}

/// A host whose Wi-Fi is run by `wpa_supplicant` without `NetworkManager` is named as
/// what it is, and nothing is changed on it; with `NetworkManager` the backend works.
#[test]
fn a_host_run_by_wpa_supplicant_alone_is_named() {
    let nm = furnished();
    let foreign = nm.foreign();
    let backend = nm.backend();
    nm.supplicant_alone(true);
    assert_eq!(run(backend.probe()), Err(WifiFault::NotSupported));
    assert_eq!(run(backend.connect(home())), Err(WifiFault::NotSupported));
    // Nothing was asked of a name nobody has: the bus would start what is installed.
    assert_eq!(nm.violations(), Vec::<String>::new());
    nm.supplicant_alone(false);
    assert_untouched(&nm, &foreign);
    assert_eq!(run(backend.probe()), Ok(()));
}

/// A `NetworkManager` that is there and does not answer is unreachable, not a host run by
/// `wpa_supplicant` alone, although `wpa_supplicant` is on the bus beside it.
#[test]
fn a_network_manager_that_does_not_answer_is_not_taken_for_none() {
    let nm = furnished();
    let backend = nm.backend_with(Times {
        call: Duration::from_millis(200),
        join: Duration::from_secs(5),
        scan: Duration::from_secs(1),
        look: Duration::from_millis(20),
    });
    nm.hold_call("GetPermissions");
    assert_eq!(run(backend.probe()), Err(WifiFault::ServiceUnreachable));
    nm.release();
    assert_eq!(run(backend.probe()), Ok(()));
}

#[test]
fn errors_of_the_bus_are_named_without_their_text() {
    use rs_matter::utils::zbus;

    let named = |name: &str| zbus::Error::Failure(String::from(name));
    for (error, trouble) in [
        (
            "org.freedesktop.DBus.Error.ServiceUnknown: no service",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.NameHasNoOwner: nobody",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.systemd1.NoSuchUnit: Unit NetworkManager.service not found.",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.Spawn.ChildExited: exited",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.AccessDenied: rejected",
            Trouble::Fault(WifiFault::AccessDenied),
        ),
        (
            "org.freedesktop.NetworkManager.PermissionDenied: no",
            Trouble::Fault(WifiFault::AccessDenied),
        ),
        (
            "org.freedesktop.NetworkManager.Settings.NotAuthorized: no",
            Trouble::Fault(WifiFault::AccessDenied),
        ),
        (
            "org.freedesktop.DBus.Error.UnknownObject: gone",
            Trouble::Gone,
        ),
        (
            "org.freedesktop.DBus.Error.UnknownMethod: gone",
            Trouble::Gone,
        ),
        (
            "org.freedesktop.NetworkManager.Settings.InvalidConnection: none",
            Trouble::Gone,
        ),
        (
            "org.freedesktop.NetworkManager.Settings.InvalidProperty: psk",
            Trouble::Fault(WifiFault::Failed),
        ),
    ] {
        assert_eq!(trouble_of(&named(error)), trouble, "{error}");
    }
    assert_eq!(
        trouble_of(&zbus::Error::InputOutput(Arc::new(std::io::Error::other(
            "gone"
        )))),
        Trouble::Fault(WifiFault::ServiceUnreachable)
    );
    // What is logged of an error is its kind, never its text.
    assert_eq!(
        super::error_name(&named("the password is hunter2hunter2")),
        "failure"
    );
    assert_eq!(WifiFault::from(Trouble::Gone), WifiFault::Failed);
}

#[test]
fn frequencies_and_strengths_are_translated() {
    for (frequency, band, channel) in [
        (2412, WifiBand::Band2G4, 1),
        (2437, WifiBand::Band2G4, 6),
        (2472, WifiBand::Band2G4, 13),
        (2484, WifiBand::Band2G4, 14),
        (5180, WifiBand::Band5G, 36),
        (5825, WifiBand::Band5G, 165),
        (5955, WifiBand::Band6G, 1),
        (6115, WifiBand::Band6G, 33),
        (0, WifiBand::Band2G4, 0),
        (4950, WifiBand::Band5G, 0),
        (u32::MAX, WifiBand::Band6G, 0),
    ] {
        assert_eq!(band_and_channel(frequency), (band, channel), "{frequency}");
    }
    assert_eq!(rssi_of(0), -100);
    assert_eq!(rssi_of(50), -70);
    assert_eq!(rssi_of(84), -50);
    assert_eq!(rssi_of(100), -40);
    assert_eq!(rssi_of(255), -40);
    assert_eq!(bssid_of("02:00:5E:10:00:FF"), [2, 0, 0x5e, 0x10, 0, 0xff]);
    assert_eq!(bssid_of("not an address"), [0; 6]);
    assert_eq!(bssid_of(""), [0; 6]);
}

#[test]
fn the_key_follows_the_access_points() {
    let point = |flags, wpa, rsn| AccessPoint {
        ssid: HOME.to_vec(),
        bssid: [0; 6],
        flags,
        wpa,
        rsn,
        frequency: 2412,
        strength: 50,
    };
    let open = point(0, 0, 0);
    let wpa = point(1, 0x100, 0);
    let wpa2 = point(1, 0, 0x100);
    let wpa3 = point(1, 0, 0x400);
    let wep = point(1, 0, 0);
    let password = |management| Ok(Key::Password(management, String::from("a password")));
    let key = |points: &[AccessPoint], given: &[u8]| key_for(points, given);
    let from_ref = core::slice::from_ref::<AccessPoint>;

    assert!(key(from_ref(&open), b"") == Ok(Key::Open));
    assert!(key(from_ref(&open), b"a password") == Err(WifiFault::UnsupportedSecurity));
    assert!(key(&[wpa], b"a password") == password("wpa-psk"));
    assert!(key(from_ref(&wpa2), b"a password") == password("wpa-psk"));
    assert!(key(from_ref(&wpa3), b"a password") == password("sae"));
    assert!(key(&[wpa3, wpa2.clone()], b"a password") == password("wpa-psk"));
    assert!(key(from_ref(&wpa2), b"") == Err(WifiFault::AuthFailed));
    assert!(key(from_ref(&wep), b"12345") == Err(WifiFault::UnsupportedSecurity));
    assert!(key(from_ref(&wpa2), &[0xff; 8]) == Err(WifiFault::UnsupportedSecurity));
    // Two access points of one name, an open one among them.
    assert!(key(&[open, wpa2], b"") == Ok(Key::Open));
    assert!(wep.security().wep && !wep.security().takes_password());
}

/// The backend under a node: a commissioner that pairs the node over Bluetooth gives the
/// host its Wi-Fi through the `NetworkManager` of the test. The interfaces of this host
/// are there for the node exactly while that `NetworkManager` is on a network.
#[cfg(all(feature = "ble-advertise", feature = "ble-transport"))]
mod under_a_node {
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::{
        BluetoothAdvertising, HostWifiSetup, HostWifiState, MemoryStorage, Running, WifiFault,
    };

    use super::{FakeNm, HOME, HOME_PASSWORD};
    use crate::addresses::Interfaces;
    use crate::advertise_on_rsmatter::{quick_retry, wait_for_state, wait_until};
    use crate::beacon_fake::FakeBeacon;
    use crate::contract_on_rsmatter::{engine, start, stop};
    use crate::controller_on_rsmatter::COMMISSION_TIMEOUT;
    use crate::host_wifi_on_rsmatter::Commissioner;

    fn wifi_state(node: &dyn Running) -> HostWifiState {
        block_on_within(node.host_wifi(), COMMISSION_TIMEOUT).expect("the node says it")
    }

    fn code(node: &dyn Running) -> matter_rs_engine::Secret<String> {
        block_on_within(node.pairing_info(), COMMISSION_TIMEOUT)
            .expect("pairing data")
            .qr_text
    }

    #[test]
    fn a_commissioner_gives_the_host_its_wifi_through_network_manager() {
        let nm = Arc::new(FakeNm::start());
        nm.put_on_air(HOME, Some(HOME_PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let real = Interfaces::default().source;
        let interfaces = Interfaces {
            source: Arc::new({
                let nm = Arc::clone(&nm);
                move || {
                    if nm.joined().is_some() {
                        real()
                    } else {
                        Ok(Vec::new())
                    }
                }
            }),
            interval: Duration::from_millis(100),
            offline_interval: Duration::from_millis(100),
            settle: Duration::from_millis(50),
            ..Interfaces::default()
        };
        let engine = engine()
            .with_endpoint_capacity(8)
            .with_beacon(Arc::clone(&beacon) as Arc<dyn crate::ble::Beacon>)
            .with_advertising_patience(quick_retry())
            .with_host_wifi(Arc::new(nm.backend()))
            .with_interfaces(interfaces);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        assert_eq!(
            wifi_state(&*node),
            HostWifiState {
                setup: HostWifiSetup::Offered,
                fault: None,
            }
        );
        let commissioner = Commissioner::hearing(&beacon);

        // A wrong password: the host is as it was, and the node says why.
        commissioner
            .commission_as(code(&*node), HOME, b"not-the-password")
            .expect_err("a wrong password");
        wait_until("the fault is named", || {
            wifi_state(&*node).fault == Some(WifiFault::AuthFailed)
        });
        wait_until("the trial is taken back", || nm.own().is_empty());
        assert_eq!(nm.joined(), None);
        wait_for_state(&*node, BluetoothAdvertising::Advertising);

        commissioner
            .commission_as(code(&*node), HOME, HOME_PASSWORD)
            .expect("the node is commissioned");
        wait_until("the Wi-Fi is permanent", || {
            nm.own() == [(HOME.to_vec(), true)]
        });
        assert_eq!(nm.joined().as_deref(), Some(HOME));
        wait_until("the node says that it is set up", || {
            wifi_state(&*node)
                == HostWifiState {
                    setup: HostWifiSetup::Joined,
                    fault: None,
                }
        });
        stop(&*node);
        assert_eq!(nm.own(), [(HOME.to_vec(), true)]);
        assert_eq!(nm.violations(), Vec::<String>::new());
    }
}
