//! The backend against a `wpa_supplicant` of the test, on a bus of the test.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::host_wifi::{HostUnderTest, SimulatedHost};
use matter_rs_engine::{HostWifi, JoinedWifi, WifiBand, WifiCredentials, WifiFault};

use super::fake::{FakeWpa, Secured};
use super::{
    AccessPoint, Key, Known, MARK, Mark, Secret, Sorted, TRIAL, Trouble, WpaSupplicantWifi,
    heard_since, key_for, mark_of, marker_for, ssid_of, trouble_of, unquoted,
};
use crate::contract_on_rsmatter::{capture, line_with_a_secret};
use crate::host_wifi_dbus::Times;

const WAIT: Duration = Duration::from_secs(30);
const LOOK: Duration = Duration::from_millis(5);

const HOME: &[u8] = b"backend-home";
const HOME_PASSWORD: &[u8] = b"backend-home-password";
const ATTIC: &[u8] = b"backend-attic";
const ATTIC_PASSWORD: &[u8] = b"backend-attic-password";
const OTHER: &[u8] = b"backend-other";
const OTHER_PASSWORD: &[u8] = b"backend-other-password";

/// The contract suite: every rule of a backend, on the fake `wpa_supplicant`.
mod contract {
    use super::{Arc, FakeWpa, HostUnderTest, HostWifi, SimulatedHost};

    struct OnFakeWpa;

    impl HostUnderTest for OnFakeWpa {
        fn host(&self) -> Box<dyn SimulatedHost> {
            Box::new(Host(FakeWpa::start()))
        }
    }

    struct Host(FakeWpa);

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
        /// Whatever a case did: no network of somebody else was removed, nothing was
        /// selected and no property was set.
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert_eq!(self.0.violations(), Vec::<String>::new());
            }
        }
    }

    matter_rs_engine::host_wifi_contract_tests!(OnFakeWpa);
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

fn attic() -> WifiCredentials {
    WifiCredentials::new(ATTIC, ATTIC_PASSWORD)
}

fn times(call: Duration, join: Duration) -> Times {
    Times {
        call,
        join,
        scan: Duration::from_secs(1),
        look: Duration::from_millis(20),
    }
}

/// A host with two networks in range and somebody else's network, which it is on, and one
/// more of somebody else that is switched off.
fn furnished() -> FakeWpa {
    let wpa = FakeWpa::start();
    wpa.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    wpa.put_on_air(ATTIC, Some(ATTIC_PASSWORD), -60);
    wpa.put_on_air(OTHER, Some(OTHER_PASSWORD), -70);
    wpa.add_foreign(b"backend-switched-off", None, false);
    wpa.add_foreign(OTHER, Some(OTHER_PASSWORD), true);
    wait_until("the host is on the other network", || {
        wpa.joined().as_deref() == Some(OTHER)
    });
    wpa
}

/// Checks that the host is as [`furnished`] left it.
#[track_caller]
fn assert_untouched(wpa: &FakeWpa, foreign: &str) {
    let end = Instant::now() + WAIT;
    while wpa.joined().as_deref() != Some(OTHER) {
        assert!(
            Instant::now() < end,
            "not back on the other network: {:?} {:?}",
            wpa.networks(),
            wpa.calls()
        );
        std::thread::sleep(LOOK);
    }
    assert_eq!(wpa.own(), Vec::new(), "something of the backend is left");
    assert_eq!(wpa.foreign(), foreign, "somebody else's network changed");
    assert!(
        wpa.networks()
            .iter()
            .all(|network| network.id_str.is_none()),
        "a marker is left"
    );
    assert_eq!(wpa.violations(), Vec::<String>::new());
}

/// Polls `call` until the call of the fake that comes after `calls` others waits, then
/// gives it up and lets the fake go on. `false` when `call` ended before that.
fn give_up_at<T>(
    wpa: &FakeWpa,
    calls: usize,
    mut call: Pin<Box<dyn Future<Output = T> + '_>>,
) -> bool {
    wpa.hold_at(calls);
    let mut context = Context::from_waker(Waker::noop());
    let end = Instant::now() + WAIT;
    let mut given_up = true;
    while !wpa.waiting() {
        if call.as_mut().poll(&mut context).is_ready() {
            given_up = false;
            break;
        }
        assert!(Instant::now() < end, "call {calls} was never made");
        std::thread::sleep(LOOK);
    }
    drop(call);
    wpa.release();
    given_up
}

/// "Nothing is left halfway", at every call a join makes: whichever answer the join was
/// waiting for when its caller gave up, the host is as it was afterwards, and the backend
/// is good for the next join.
#[test]
fn a_join_given_up_at_any_call_is_taken_back() {
    // How many calls a join makes: the look-ups while it waits for the interface vary.
    let calls = {
        let wpa = furnished();
        let backend = wpa.backend();
        assert_eq!(run(backend.connect(home())), Ok(()));
        wpa.calls().len()
    };
    assert!(calls > 20, "a join of {calls} calls");
    let mut given_up = 0;
    for at in 0..calls + 4 {
        let wpa = furnished();
        let foreign = wpa.foreign();
        let backend = wpa.backend();
        given_up += usize::from(give_up_at(&wpa, at, backend.connect(home())));
        // Asked after what the worker still has to do, so answered after it.
        assert_eq!(run(backend.revert()), Ok(()), "after call {at}");
        assert_untouched(&wpa, &foreign);

        assert_eq!(run(backend.connect(home())), Ok(()), "after call {at}");
        assert_eq!(wpa.joined().as_deref(), Some(HOME));
        assert_eq!(run(backend.revert()), Ok(()));
        assert_untouched(&wpa, &foreign);
    }
    assert!(
        given_up >= calls - 6,
        "only {given_up} of {calls} joins were given up"
    );
}

/// A join that ended well and whose answer nobody took is taken back as well: the caller
/// never learned of it.
#[test]
fn a_join_whose_answer_nobody_took_is_taken_back() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    {
        let mut join = backend.connect(home());
        let mut context = Context::from_waker(Waker::noop());
        assert!(join.as_mut().poll(&mut context).is_pending());
        wait_until("the host is on the network", || {
            wpa.joined().as_deref() == Some(HOME)
        });
        // Time for the worker to answer.
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&wpa, &foreign);
}

/// A call that is never polled does nothing.
#[test]
fn a_call_nobody_polled_is_not_made() {
    let wpa = furnished();
    let backend = wpa.backend();
    drop(backend.connect(home()));
    drop(backend.forget());
    assert_eq!(run(backend.probe()), Ok(()));
    assert!(!wpa.calls().iter().any(|call| call == "AddNetwork"));
    assert_eq!(wpa.own(), Vec::new());
}

/// How the backend's network looks to `wpa_supplicant`: marked, enabled, looked for by
/// name, above the networks that are there, with the password handed over once. While it
/// is on trial a marker stands beside it, which names no network and is never joined.
#[test]
fn the_network_is_recognisable_and_the_password_is_handed_over_once() {
    let wpa = furnished();
    let backend = wpa.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));

    let networks = wpa.networks();
    let own: Vec<_> = networks
        .iter()
        .filter(|network| network.id_str.as_deref() == Some(MARK))
        .collect();
    assert_eq!(own.len(), 1);
    let own = own[0];
    assert_eq!(WpaSupplicantWifi::NETWORK_MARK, MARK);
    assert_eq!(own.ssid.as_deref(), Some(HOME));
    assert_eq!(own.password.as_deref(), Some(HOME_PASSWORD));
    assert!(!own.raw_key && !own.disabled && own.scan_ssid);
    assert_eq!(own.key_management.as_deref(), Some("WPA-PSK"));
    assert_eq!(own.protected_frames, None);
    // Somebody else's networks have the priority 3.
    assert_eq!(own.priority, 4);
    let markers: Vec<_> = networks
        .iter()
        .filter(|network| network.id_str.as_deref() == Some("matter-rs-wifi-trial:"))
        .collect();
    assert_eq!(markers.len(), 1, "{networks:?}");
    assert!(markers[0].disabled && markers[0].ssid.is_none() && markers[0].password.is_none());

    let adds = |wpa: &FakeWpa| {
        wpa.calls()
            .iter()
            .filter(|call| *call == "AddNetwork")
            .count()
    };
    assert_eq!(adds(&wpa), 2, "the marker and the network");
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(adds(&wpa), 2, "a commit hands nothing over");
    assert!(
        wpa.networks()
            .iter()
            .all(|network| network.id_str.as_deref() != Some("matter-rs-wifi-trial:")),
        "the marker outlived the commit"
    );
    let saved = wpa.saved();
    let kept: Vec<_> = saved.iter().filter(|n| n.id_str.is_some()).collect();
    assert_eq!(kept.len(), 1, "{saved:?}");
    assert_eq!(kept[0].ssid.as_deref(), Some(HOME));
    assert_eq!(kept[0].password.as_deref(), Some(HOME_PASSWORD));

    // The next trial is above the committed network, and its marker lists that one.
    assert_eq!(run(backend.connect(attic())), Ok(()));
    let networks = wpa.networks();
    let committed = networks
        .iter()
        .find(|network| network.ssid.as_deref() == Some(HOME))
        .expect("the committed network");
    let trial = networks
        .iter()
        .find(|network| network.ssid.as_deref() == Some(ATTIC))
        .expect("the trial");
    assert_eq!(trial.priority, 5);
    let marker = format!("matter-rs-wifi-trial:{}", committed.id);
    assert!(
        networks
            .iter()
            .any(|network| network.id_str.as_deref() == Some(marker.as_str())),
        "{networks:?}"
    );
    assert_eq!(run(backend.forget()), Ok(()));
    assert_eq!(wpa.own(), Vec::new());
    assert_eq!(wpa.violations(), Vec::<String>::new());
}

/// The file of `wpa_supplicant` is written when a network is committed or a committed one
/// is forgotten, and at no other time; what it holds of somebody else's networks is what
/// it held, the switched-off one still switched off.
#[test]
fn the_file_is_written_for_a_commit_only_and_holds_what_it_held() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();

    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(run(backend.revert()), Ok(()));
    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(backend.connect(wrong)), Err(WifiFault::AuthFailed));
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(run(backend.forget()), Ok(()));
    assert_eq!(wpa.saves(), 0, "a trial reached the file");
    assert_untouched(&wpa, &foreign);

    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(wpa.saves(), 1);
    assert_eq!(wpa.foreign(), foreign);
    assert_eq!(run(backend.commit()), Ok(()), "nothing to commit");
    assert_eq!(wpa.saves(), 1);

    // A second network: once with both, once without the one it replaced.
    assert_eq!(run(backend.connect(attic())), Ok(()));
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(wpa.saves(), 3);
    assert_eq!(wpa.own(), [(ATTIC.to_vec(), true)]);
    assert_eq!(wpa.foreign(), foreign);

    assert_eq!(run(backend.forget()), Ok(()));
    assert_eq!(wpa.saves(), 4);
    assert_untouched(&wpa, &foreign);
    assert!(wpa.saved().iter().all(|network| network.id_str.is_none()));
}

/// A marker never reaches the file, whoever has it written: `wpa_supplicant` does not keep
/// an entry that names no network. A trial somebody else saved is still found as a trial
/// and taken back.
#[test]
fn a_marker_never_reaches_the_file() {
    let wpa = furnished();
    let backend = wpa.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    wpa.save_as_somebody_else();
    assert!(
        wpa.saved().iter().all(|network| !network
            .id_str
            .as_deref()
            .unwrap_or("")
            .starts_with(TRIAL)),
        "the marker is in the file"
    );
    assert_eq!(
        run(backend.joined()),
        Ok(Some(JoinedWifi {
            ssid: HOME.to_vec(),
            trial: true,
        }))
    );
    assert_eq!(run(backend.revert()), Ok(()));
    assert!(
        wpa.networks()
            .iter()
            .all(|network| network.id_str.is_none())
    );
}

/// A commit whose file cannot be written fails, and the trial is a trial as before: it
/// can be committed later, or taken back.
#[test]
fn a_commit_that_cannot_be_saved_leaves_a_trial() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    wpa.fail_saves(true);
    assert_eq!(run(backend.commit()), Err(WifiFault::Failed));
    let trial = Ok(Some(JoinedWifi {
        ssid: HOME.to_vec(),
        trial: true,
    }));
    assert_eq!(run(backend.joined()), trial);
    assert_eq!(wpa.own(), [(HOME.to_vec(), false)]);
    // Also for a backend that starts now.
    assert_eq!(run(wpa.backend().joined()), trial);

    wpa.fail_saves(false);
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(wpa.own(), [(HOME.to_vec(), true)]);
    assert_eq!(wpa.foreign(), foreign);

    // With a network committed before: that one stays what it is.
    assert_eq!(run(backend.connect(attic())), Ok(()));
    wpa.fail_saves(true);
    assert_eq!(run(backend.commit()), Err(WifiFault::Failed));
    let mut own = wpa.own();
    own.sort();
    assert_eq!(own, [(ATTIC.to_vec(), false), (HOME.to_vec(), true)]);
    assert_eq!(run(backend.revert()), Ok(()));
    assert_eq!(wpa.own(), [(HOME.to_vec(), true)]);
    wpa.fail_saves(false);
    assert_eq!(run(backend.forget()), Ok(()));
    assert_untouched(&wpa, &foreign);
}

/// What a join that was interrupted leaves is cleared away: a marker without a network is
/// no trial, and a network the marker lists is a committed one that stays.
#[test]
fn a_marker_without_its_network_is_cleared_away() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    wpa.leave_entry("matter-rs-wifi-trial:");
    assert_eq!(run(backend.joined()), Ok(None));
    assert_eq!(run(backend.commit()), Ok(()), "nothing to commit");
    assert_eq!(wpa.saves(), 0);
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&wpa, &foreign);

    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(run(backend.commit()), Ok(()));
    let committed = wpa
        .networks()
        .iter()
        .find(|network| network.id_str.as_deref() == Some(MARK))
        .map(|network| network.id)
        .expect("the committed network");
    wpa.leave_entry(&format!("matter-rs-wifi-trial:{committed}"));
    assert_eq!(
        run(backend.joined()),
        Ok(Some(JoinedWifi {
            ssid: HOME.to_vec(),
            trial: false,
        }))
    );
    assert_eq!(run(backend.revert()), Ok(()));
    assert_eq!(wpa.own(), [(HOME.to_vec(), true)]);
    assert_eq!(wpa.joined().as_deref(), Some(HOME));
    // An entry with an `id_str` of somebody else is somebody else's.
    wpa.leave_entry("matter-rs-wifi-of-somebody-else");
    assert_eq!(run(backend.forget()), Ok(()));
    assert_eq!(wpa.violations(), Vec::<String>::new());
    assert!(
        wpa.networks()
            .iter()
            .any(|network| network.id_str.as_deref() == Some("matter-rs-wifi-of-somebody-else"))
    );
}

/// A host this backend cannot set up is named as what it is, for each reason, and nothing
/// is changed on it.
#[test]
fn a_host_that_cannot_be_set_up_is_named_and_left_alone() {
    type Arrange = fn(&FakeWpa);
    let cases: [(&str, Arrange, WifiFault); 8] = [
        (
            "no D-Bus interface",
            FakeWpa::without_dbus,
            WifiFault::NotSupported,
        ),
        (
            "iwd",
            |wpa| {
                wpa.on_bus(false);
                wpa.run_by(true, false);
            },
            WifiFault::NotSupported,
        ),
        (
            "ConnMan",
            |wpa| {
                wpa.on_bus(false);
                wpa.run_by(false, true);
            },
            WifiFault::NotSupported,
        ),
        (
            "no configuration file",
            |wpa| wpa.configure(false, true),
            WifiFault::NotSupported,
        ),
        (
            "no update_config=1",
            |wpa| wpa.configure(true, false),
            WifiFault::NotSupported,
        ),
        (
            "a wpa_supplicant that does not say",
            FakeWpa::be_old,
            WifiFault::NotSupported,
        ),
        (
            "an interface wpa_supplicant does not know",
            |wpa| wpa.set_interface(Some("wlan7")),
            WifiFault::NoInterface,
        ),
        (
            "no wpa_supplicant",
            |wpa| wpa.on_bus(false),
            WifiFault::ServiceUnreachable,
        ),
    ];
    for (what, arrange, fault) in cases {
        let wpa = furnished();
        let foreign = wpa.foreign();
        let before = wpa.networks();
        let backend = wpa.backend().with_interface("wlan0");
        arrange(&wpa);
        assert_eq!(run(backend.probe()), Err(fault), "{what}");
        assert_eq!(run(backend.connect(home())), Err(fault), "{what}");
        assert_eq!(wpa.networks(), before, "{what}");
        assert_eq!(wpa.foreign(), foreign, "{what}");
        assert!(
            !wpa.calls()
                .iter()
                .any(|call| ["AddNetwork", "RemoveNetwork", "SaveConfig"].contains(&call.as_str())),
            "{what}: {:?}",
            wpa.calls()
        );
        assert_eq!(wpa.saves(), 0, "{what}");
        assert_eq!(wpa.violations(), Vec::<String>::new(), "{what}");
    }
}

/// Without a name, the interface is the first `wpa_supplicant` has; without any there is
/// none. A radio that is blocked is named.
#[test]
fn the_interface_is_the_one_named_or_the_first() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(run(backend.runs()), Ok(true));
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&wpa, &foreign);

    wpa.set_interface(None);
    assert_eq!(run(backend.probe()), Err(WifiFault::NoInterface));
    assert_eq!(run(backend.runs()), Ok(false));
    assert_eq!(run(backend.scan(None)), Err(WifiFault::NoInterface));
    wpa.set_interface(Some("wlan0"));

    wpa.switch_radio(false);
    assert_eq!(run(backend.probe()), Err(WifiFault::RadioOff));
    assert_eq!(run(backend.connect(home())), Err(WifiFault::RadioOff));
    assert_eq!(run(backend.scan(None)), Err(WifiFault::RadioOff));
    assert_eq!(wpa.own(), Vec::new());
    wpa.switch_radio(true);
    assert_eq!(run(backend.probe()), Ok(()));
}

/// When the signals of the interface do not arrive, a join is seen through all the same,
/// and a password that is refused is still named.
#[test]
fn a_join_is_seen_through_without_signals() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    wpa.be_silent();
    let backend = wpa.backend();
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(wpa.joined().as_deref(), Some(HOME));
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&wpa, &foreign);

    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(backend.connect(wrong)), Err(WifiFault::AuthFailed));
    assert_untouched(&wpa, &foreign);
}

/// A join that takes longer than the backend allows is named as that and taken back.
#[test]
fn a_join_that_takes_too_long_is_taken_back() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend_with(
        times(Duration::from_secs(10), Duration::from_millis(400)),
        Duration::from_millis(200),
    );
    wpa.hold_joins(true);
    assert_eq!(run(backend.connect(home())), Err(WifiFault::TimedOut));
    wpa.hold_joins(false);
    assert_untouched(&wpa, &foreign);
}

/// A network that hands out no address is named when the time for an address is over, not
/// when the time for the join is.
#[test]
fn an_address_is_waited_for_as_long_as_it_may_take() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend_with(
        times(Duration::from_secs(10), Duration::from_secs(20)),
        Duration::from_millis(300),
    );
    wpa.give_no_address(HOME);
    let begun = Instant::now();
    assert_eq!(run(backend.connect(home())), Err(WifiFault::NoAddress));
    assert!(begun.elapsed() >= Duration::from_millis(300));
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert_untouched(&wpa, &foreign);
}

/// A service that does not answer a call is named as unreachable; the call does not wait
/// for ever.
#[test]
fn a_call_that_is_not_answered_ends() {
    let wpa = furnished();
    let backend = wpa.backend_with(
        times(Duration::from_millis(200), Duration::from_secs(5)),
        Duration::from_millis(200),
    );
    assert_eq!(run(backend.probe()), Ok(()));
    wpa.hold_call("Get");
    assert_eq!(run(backend.probe()), Err(WifiFault::ServiceUnreachable));
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::ServiceUnreachable)
    );
    wpa.release();
    assert_eq!(wpa.own(), Vec::new());
}

/// A `wpa_supplicant` that has its name on the bus and does not answer is unreachable,
/// not one that runs without its D-Bus interface, whatever lies in the place of the
/// control sockets. No call goes to the name itself, which the bus would answer by
/// starting a second `wpa_supplicant`.
#[test]
fn a_wpa_supplicant_that_does_not_answer_is_not_taken_for_one_without_dbus() {
    let wpa = furnished();
    std::fs::create_dir_all(wpa.control_sockets()).expect("the place of the sockets");
    let backend = wpa
        .backend_with(
            times(Duration::from_millis(200), Duration::from_secs(5)),
            Duration::from_millis(200),
        )
        .with_interface("wlan0");
    wpa.hold_call("GetInterface");
    assert_eq!(run(backend.probe()), Err(WifiFault::ServiceUnreachable));
    wpa.release();
    assert_eq!(run(backend.probe()), Ok(()));
    assert_eq!(wpa.violations(), Vec::<String>::new());
}

/// How a network is secured decides how it is joined, and what cannot be joined is named.
#[test]
fn the_security_of_the_network_decides_how_it_is_joined() {
    const KEY: &[u8] = b"00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    let management = |wpa: &FakeWpa| {
        wpa.networks()
            .iter()
            .find(|network| network.id_str.as_deref() == Some(MARK))
            .map(|network| {
                (
                    network.key_management.clone().unwrap_or_default(),
                    network.protected_frames,
                )
            })
    };

    // WPA3 only: the password is proved while authenticating, protected frames required.
    wpa.secure(HOME, Secured::Wpa3);
    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(backend.connect(wrong)), Err(WifiFault::AuthFailed));
    assert_untouched(&wpa, &foreign);
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(management(&wpa), Some((String::from("SAE"), Some(2))));
    let found = run(backend.scan(Some(HOME.to_vec()))).expect("a scan");
    assert!(found[0].security.wpa3 && !found[0].security.wpa2);
    assert_eq!(run(backend.revert()), Ok(()));
    // A key of 64 digits is no password WPA3 takes.
    let key = WifiCredentials::new(HOME, KEY);
    assert_eq!(
        run(backend.connect(key)),
        Err(WifiFault::UnsupportedSecurity)
    );

    // WPA2 and WPA3: both are offered to `wpa_supplicant`, protected frames optional.
    wpa.secure(HOME, Secured::Wpa2AndWpa3);
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(
        management(&wpa),
        Some((String::from("WPA-PSK SAE"), Some(1)))
    );
    assert_eq!(run(backend.revert()), Ok(()));

    // A key of 64 digits goes to `wpa_supplicant` as the 32 bytes it is.
    wpa.put_on_air(b"backend-keyed", Some(&KEY.to_ascii_lowercase()), -45);
    let keyed = WifiCredentials::new(&b"backend-keyed"[..], KEY);
    assert_eq!(run(backend.connect(keyed)), Ok(()));
    let own = wpa.networks();
    let own = own
        .iter()
        .find(|network| network.id_str.as_deref() == Some(MARK))
        .expect("the network");
    assert!(own.raw_key);
    assert_eq!(own.password.as_ref().map(Vec::len), Some(32));
    assert_eq!(run(backend.revert()), Ok(()));

    // An open network: no password joins it, and a password does not.
    wpa.put_on_air(b"backend-open", None, -50);
    let with_password = WifiCredentials::new(&b"backend-open"[..], HOME_PASSWORD);
    assert_eq!(
        run(backend.connect(with_password)),
        Err(WifiFault::UnsupportedSecurity)
    );
    let open = WifiCredentials::new(&b"backend-open"[..], &b""[..]);
    assert_eq!(run(backend.connect(open)), Ok(()));
    assert_eq!(management(&wpa), Some((String::from("NONE"), None)));
    assert_eq!(wpa.joined().as_deref(), Some(&b"backend-open"[..]));
    assert_eq!(run(backend.revert()), Ok(()));

    // A network with a password is not joined without one.
    let without = WifiCredentials::new(ATTIC, &b""[..]);
    assert_eq!(run(backend.connect(without)), Err(WifiFault::AuthFailed));

    // WEP, enterprise logins and a password that is no text are not set up.
    for secured in [Secured::Wep, Secured::Enterprise] {
        wpa.secure(ATTIC, secured);
        assert_eq!(
            run(backend.connect(attic())),
            Err(WifiFault::UnsupportedSecurity)
        );
    }
    wpa.secure(ATTIC, Secured::Wpa2);
    let no_text = WifiCredentials::new(ATTIC, &[0xff_u8; 12][..]);
    assert_eq!(
        run(backend.connect(no_text)),
        Err(WifiFault::UnsupportedSecurity)
    );
    assert_untouched(&wpa, &foreign);
}

/// A network that hides its name is found by a scan for it and joined, also when a scan
/// of the host's own was under way and refused the first request.
#[test]
fn a_hidden_network_is_found_by_its_name() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    wpa.hide(HOME);
    let all = run(backend.scan(None)).expect("a scan");
    assert!(all.iter().all(|network| network.ssid != HOME));
    assert_eq!(all.len(), 2);

    wpa.scan_by_itself();
    let one = run(backend.scan(Some(HOME.to_vec()))).expect("a scan for the network");
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].ssid, HOME);
    assert_eq!(one[0].rssi, -40);
    assert_eq!(one[0].channel, 6);
    assert!(one[0].security.wpa2);

    wpa.hide(HOME);
    wpa.scan_by_itself();
    assert_eq!(run(backend.connect(home())), Ok(()));
    assert_eq!(wpa.joined().as_deref(), Some(HOME));
    assert_eq!(run(backend.revert()), Ok(()));
    assert_untouched(&wpa, &foreign);
}

/// `wpa_supplicant` remembers an access point after it went out of range. What it
/// remembers is not taken for a network in range: nothing is added for it.
#[test]
fn a_network_that_went_out_of_range_is_not_found() {
    let wpa = furnished();
    let foreign = wpa.foreign();
    let backend = wpa.backend();
    assert_eq!(run(backend.scan(None)).map(|found| found.len()), Ok(3));
    wpa.take_off_air(HOME);
    assert_eq!(
        run(backend.connect(home())),
        Err(WifiFault::NetworkNotFound)
    );
    assert!(!wpa.calls().iter().any(|call| call == "AddNetwork"));
    let found = run(backend.scan(None)).expect("a scan");
    assert!(found.iter().all(|network| network.ssid != HOME));
    assert_untouched(&wpa, &foreign);
}

/// A bus that is gone is a service that is unreachable, for every call.
#[test]
fn a_bus_that_is_gone_is_named() {
    let wpa = furnished();
    let backend = wpa.backend();
    assert_eq!(run(backend.probe()), Ok(()));
    drop(wpa);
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
    let backend = WpaSupplicantWifi::new();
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
        let refused = std::panic::catch_unwind(|| WpaSupplicantWifi::new().on_bus(address));
        assert!(refused.is_err(), "{address}");
    }
}

/// What a commissioner is told about the time a join takes covers the join and the calls
/// around it; a missing right is named by what the bus calls it.
#[test]
fn the_limits_cover_what_the_backend_waits_for() {
    let backend = WpaSupplicantWifi::new();
    let limits = backend.limits();
    assert_eq!(limits.connect_time, Duration::from_secs(90));
    assert_eq!(limits.scan_time, Duration::from_secs(30));
    assert_eq!(limits.bands, [WifiBand::Band2G4]);
    assert_eq!(backend.name(), "wpa-supplicant");

    let wpa = furnished();
    let backend = wpa.backend();
    wpa.deny(true);
    assert_eq!(
        run(backend.missing_rights()),
        [WpaSupplicantWifi::BUS_NAME.to_owned()]
    );
    assert_eq!(WpaSupplicantWifi::BUS_NAME, "fi.w1.wpa_supplicant1");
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
/// what it answers. The text of an error of the bus, which may quote a setting, is not
/// logged either.
#[test]
fn nothing_logged_holds_a_password_or_a_name() {
    const NAME: &[u8] = b"logged-network-name";
    const PASSWORD: &[u8] = b"logged-network-password";
    const WRONG: &[u8] = b"logged-wrong-password";
    let capture = capture();
    let recording = capture.record();
    let wpa = furnished();
    wpa.put_on_air(NAME, Some(PASSWORD), -30);
    let backend = wpa.backend();
    let mut said = Vec::new();

    let wrong = backend.connect(WifiCredentials::new(NAME, WRONG));
    said.push(format!("{:?}", run(wrong)));
    wpa.deny(true);
    let denied = backend.connect(WifiCredentials::new(NAME, PASSWORD));
    said.push(format!("{:?}", run(denied)));
    wpa.deny(false);
    let nowhere = backend.connect(WifiCredentials::new(&b"logged-nowhere-name"[..], PASSWORD));
    said.push(format!("{:?}", run(nowhere)));
    // A password `wpa_supplicant` refuses to take, with an error that quotes it.
    let short = backend.connect(WifiCredentials::new(NAME, &b"short"[..]));
    said.push(format!("{:?}", run(short)));
    assert_eq!(
        run(backend.connect(WifiCredentials::new(NAME, PASSWORD))),
        Ok(())
    );
    said.push(format!("{:?}", run(backend.joined())));
    said.push(format!("{:?}", run(backend.scan(None))));
    wpa.fail_saves(true);
    said.push(format!("{:?}", run(backend.commit())));
    wpa.fail_saves(false);
    assert_eq!(run(backend.commit()), Ok(()));
    assert_eq!(run(backend.forget()), Ok(()));
    drop(backend);
    drop(wpa);
    drop(recording);

    assert_eq!(
        said[..4],
        [
            "Err(AuthFailed)",
            "Err(AccessDenied)",
            "Err(NetworkNotFound)",
            "Err(Failed)"
        ]
    );
    let said: Vec<Arc<str>> = said.into_iter().map(Arc::from).collect();
    let lines = capture.lines();
    for refused in [
        "wpa_supplicant refused AddNetwork: fi.w1.wpa_supplicant1.InvalidArgs",
        "wpa_supplicant refused SaveConfig: fi.w1.wpa_supplicant1.UnknownError",
    ] {
        assert!(
            lines.iter().any(|line| line.contains(refused)),
            "the log does not say what was refused: {refused}"
        );
    }
    let secrets: [&[u8]; 6] = [
        PASSWORD,
        WRONG,
        NAME,
        b"logged-nowhere-name",
        b"quoted-password",
        b"the fake refuses",
    ];
    assert_eq!(secret_in(&lines, &secrets), None, "a secret in a log line");
    assert_eq!(secret_in(&said, &secrets), None, "a secret in an answer");
}

#[test]
fn an_id_str_says_whose_a_network_is() {
    assert_eq!(mark_of("matter-rs-wifi"), Mark::Own);
    assert_eq!(mark_of("matter-rs-wifi-trial"), Mark::Marker(vec![]));
    assert_eq!(mark_of("matter-rs-wifi-trial:"), Mark::Marker(vec![]));
    assert_eq!(mark_of("matter-rs-wifi-trial:3"), Mark::Marker(vec![3]));
    assert_eq!(
        mark_of("matter-rs-wifi-trial:3,11,x"),
        Mark::Marker(vec![3, 11])
    );
    for foreign in [
        "",
        "home",
        "matter-rs",
        "matter-rs-wifi ",
        "Matter-rs-wifi",
        "matter-rs-wifi-trials",
        "matter-rs-wifi-of-somebody-else",
    ] {
        assert_eq!(mark_of(foreign), Mark::Foreign, "{foreign:?}");
    }
    assert_eq!(marker_for(&[]), "matter-rs-wifi-trial:");
    assert_eq!(marker_for(&[0, 12]), "matter-rs-wifi-trial:0,12");
    assert_eq!(mark_of(&marker_for(&[0, 12])), Mark::Marker(vec![0, 12]));
    assert_eq!(unquoted("\"matter-rs-wifi\""), "matter-rs-wifi");
    assert_eq!(unquoted("matter-rs-wifi"), "matter-rs-wifi");
}

#[test]
fn the_name_of_a_network_is_read_as_wpa_supplicant_shows_it() {
    assert_eq!(ssid_of("\"home\""), b"home");
    assert_eq!(ssid_of("\"a \"quoted\" name\""), b"a \"quoted\" name");
    assert_eq!(ssid_of("686f6d65ff"), b"home\xff");
    assert_eq!(ssid_of("\"\""), b"");
    // Neither of the two: taken as it is.
    assert_eq!(ssid_of("home"), b"home");
}

fn known(id: u32, mark: Mark, priority: i32) -> Known {
    Known {
        path: format!("/fi/w1/wpa_supplicant1/Interfaces/0/Networks/{id}")
            .try_into()
            .expect("a path"),
        id: Some(id),
        mark,
        priority,
        ssid: Vec::new(),
    }
}

#[test]
fn a_trial_is_a_network_of_the_backend_no_marker_lists() {
    let ids = |networks: Vec<&Known>| -> Vec<u32> {
        networks.iter().filter_map(|network| network.id).collect()
    };
    // No marker: nothing is a trial.
    let sorted = Sorted {
        known: vec![known(0, Mark::Foreign, 7), known(1, Mark::Own, 8)],
    };
    assert_eq!(ids(sorted.trials().collect()), Vec::<u32>::new());
    assert_eq!(ids(sorted.committed().collect()), [1]);
    assert_eq!(sorted.priority_above_all(), 9);

    // A marker that lists the committed network: the other one is the trial.
    let sorted = Sorted {
        known: vec![
            known(0, Mark::Foreign, -2),
            known(1, Mark::Own, 0),
            known(2, Mark::Marker(vec![1]), 0),
            known(3, Mark::Own, 1),
        ],
    };
    assert_eq!(ids(sorted.trials().collect()), [3]);
    assert_eq!(ids(sorted.committed().collect()), [1]);
    assert_eq!(ids(sorted.markers().collect()), [2]);
    assert_eq!(sorted.priority_above_all(), 2);

    // Somebody else's network is never a trial, whatever a marker says.
    let sorted = Sorted {
        known: vec![
            known(0, Mark::Foreign, 0),
            known(1, Mark::Marker(vec![]), 0),
        ],
    };
    assert_eq!(ids(sorted.trials().collect()), Vec::<u32>::new());
    assert_eq!(ids(sorted.own().collect()), Vec::<u32>::new());
    assert_eq!(
        Sorted { known: Vec::new() }.priority_above_all(),
        1,
        "above the priority a network has when none is given"
    );
    let sorted = Sorted {
        known: vec![known(0, Mark::Foreign, i32::MAX)],
    };
    assert_eq!(sorted.priority_above_all(), i32::MAX);
}

fn point(wpa: &[&str], rsn: &[&str], privacy: bool) -> AccessPoint {
    let list = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    AccessPoint {
        ssid: b"net".to_vec(),
        bssid: [2, 0, 0, 0, 0, 1],
        privacy,
        wpa: list(wpa),
        rsn: list(rsn),
        frequency: 5180,
        signal: -55,
        age: 0,
    }
}

#[test]
fn the_key_follows_the_access_points() {
    let open = point(&[], &[], false);
    let wep = point(&[], &[], true);
    let wpa1 = point(&["wpa-psk"], &[], true);
    let wpa2 = point(&[], &["wpa-psk"], true);
    let wpa3 = point(&[], &["sae"], true);
    let mixed = point(&[], &["wpa-psk", "sae"], true);
    let enterprise = point(&[], &["wpa-eap"], true);

    assert!(open.security().open && !open.security().takes_password());
    assert!(wep.security().wep && !wep.security().open);
    assert!(wpa1.security().wpa && !wpa1.security().wpa2);
    assert!(wpa2.security().wpa2 && !wpa2.security().wpa3);
    assert!(wpa3.security().wpa3 && !wpa3.security().wpa2);
    assert!(mixed.security().wpa2 && mixed.security().wpa3);
    assert!(!enterprise.security().takes_password() && !enterprise.security().open);
    let network = wpa2.network();
    assert_eq!((network.channel, network.rssi), (36, -55));
    assert_eq!(network.band, WifiBand::Band5G);

    let phrase = |management: &'static str| {
        Ok(Key::Password(
            management,
            Secret::Phrase(String::from("password")),
        ))
    };
    assert!(key_for(core::slice::from_ref(&open), b"") == Ok(Key::Open));
    assert!(key_for(core::slice::from_ref(&wpa2), b"") == Err(WifiFault::AuthFailed));
    assert!(
        key_for(core::slice::from_ref(&open), b"password") == Err(WifiFault::UnsupportedSecurity)
    );
    assert!(key_for(core::slice::from_ref(&wep), b"abcde") == Err(WifiFault::UnsupportedSecurity));
    assert!(
        key_for(core::slice::from_ref(&enterprise), b"password")
            == Err(WifiFault::UnsupportedSecurity)
    );
    assert!(key_for(core::slice::from_ref(&wpa1), b"password") == phrase("WPA-PSK"));
    assert!(key_for(core::slice::from_ref(&wpa2), b"password") == phrase("WPA-PSK"));
    assert!(key_for(core::slice::from_ref(&wpa3), b"password") == phrase("SAE"));
    assert!(key_for(core::slice::from_ref(&mixed), b"password") == phrase("WPA-PSK SAE"));
    // Two access points of one network, one with each.
    assert!(key_for(&[wpa2.clone(), wpa3.clone()], b"password") == phrase("WPA-PSK SAE"));
    assert!(
        key_for(core::slice::from_ref(&wpa2), &[0xff; 9]) == Err(WifiFault::UnsupportedSecurity)
    );
    assert!(
        key_for(core::slice::from_ref(&wpa2), b"pass\nword") == Err(WifiFault::UnsupportedSecurity)
    );
    let key = [b'a'; 64];
    assert!(
        key_for(core::slice::from_ref(&wpa2), &key)
            == Ok(Key::Password("WPA-PSK", Secret::Raw(vec![0xaa; 32])))
    );
    assert!(key_for(core::slice::from_ref(&wpa3), &key) == Err(WifiFault::UnsupportedSecurity));
}

#[test]
fn an_access_point_counts_when_it_was_heard_since_the_scan() {
    let mut heard = point(&[], &["wpa-psk"], true);
    let begun = Instant::now();
    assert!(heard_since(&heard, begun));
    heard.age = 1;
    assert!(heard_since(&heard, begun));
    heard.age = 100;
    assert!(!heard_since(&heard, begun));
}

/// What the bus and `wpa_supplicant` refuse is named by the contract's faults, from the
/// name of the error alone.
#[test]
fn errors_of_the_bus_are_named_without_their_text() {
    use rs_matter::utils::zbus;
    let failure = |name: &str| trouble_of(&zbus::Error::Failure(name.to_owned()));
    for (name, trouble) in [
        (
            "org.freedesktop.DBus.Error.ServiceUnknown",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.Spawn.ChildExited",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.systemd1.NoSuchUnit",
            Trouble::Fault(WifiFault::ServiceUnreachable),
        ),
        (
            "org.freedesktop.DBus.Error.AccessDenied",
            Trouble::Fault(WifiFault::AccessDenied),
        ),
        (
            "fi.w1.wpa_supplicant1.InterfaceUnknown",
            Trouble::Fault(WifiFault::NoInterface),
        ),
        ("fi.w1.wpa_supplicant1.NetworkUnknown", Trouble::Gone),
        ("org.freedesktop.DBus.Error.UnknownObject", Trouble::Gone),
        ("org.freedesktop.DBus.Error.UnknownMethod", Trouble::Gone),
        (
            "fi.w1.wpa_supplicant1.Interface.ScanError",
            Trouble::Refused,
        ),
        (
            "fi.w1.wpa_supplicant1.InvalidArgs",
            Trouble::Fault(WifiFault::Failed),
        ),
        (
            "fi.w1.wpa_supplicant1.UnknownError",
            Trouble::Fault(WifiFault::Failed),
        ),
    ] {
        assert_eq!(failure(name), trouble, "{name}");
    }
    assert_eq!(WifiFault::from(Trouble::Gone), WifiFault::Failed);
    assert_eq!(WifiFault::from(Trouble::Refused), WifiFault::Failed);
}

/// A commissioner pairs a node over Bluetooth and gives its host a Wi-Fi: the same as with
/// `NetworkManager`, through the backend for `wpa_supplicant`.
#[cfg(all(feature = "ble-advertise", feature = "ble-transport"))]
mod under_a_node {
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::{
        BluetoothAdvertising, HostWifiSetup, HostWifiState, MemoryStorage, Running, WifiFault,
    };

    use super::{FakeWpa, HOME, HOME_PASSWORD};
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
    fn a_commissioner_gives_the_host_its_wifi_through_wpa_supplicant() {
        let wpa = Arc::new(FakeWpa::start());
        wpa.put_on_air(HOME, Some(HOME_PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let real = Interfaces::default().source;
        let interfaces = Interfaces {
            source: Arc::new({
                let wpa = Arc::clone(&wpa);
                move || {
                    if wpa.joined().is_some() {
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
            .with_host_wifi(Arc::new(wpa.backend()))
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
        wait_until("the trial is taken back", || wpa.own().is_empty());
        assert_eq!(wpa.joined(), None);
        assert_eq!(wpa.saves(), 0);
        wait_for_state(&*node, BluetoothAdvertising::Advertising);

        commissioner
            .commission_as(code(&*node), HOME, HOME_PASSWORD)
            .expect("the node is commissioned");
        wait_until("the Wi-Fi is permanent", || {
            wpa.own() == [(HOME.to_vec(), true)]
        });
        assert_eq!(wpa.joined().as_deref(), Some(HOME));
        wait_until("the node says that it is set up", || {
            wifi_state(&*node)
                == HostWifiState {
                    setup: HostWifiSetup::Joined,
                    fault: None,
                }
        });
        stop(&*node);
        assert_eq!(wpa.own(), [(HOME.to_vec(), true)]);
        assert_eq!(wpa.violations(), Vec::<String>::new());
    }
}
