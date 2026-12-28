//! The suite of the [`HostWifi`] contract: what every backend that sets up the Wi-Fi of a
//! host must pass.
//!
//! The suite is written against the trait only and knows no network service. A backend is
//! tested on a host that is simulated ([`SimulatedHost`]): networks are put in range, somebody
//! else's connections are on the host, the host restarts. For a backend that talks to a
//! network service, the simulated host is that service on a bus of the test; nothing of the
//! suite reaches the network of the machine it runs on. Each case pins rules of the
//! [`host_wifi`](crate::host_wifi) module documentation and says which.
//!
//! Expand [`host_wifi_contract_tests!`](crate::host_wifi_contract_tests) with an expression
//! that builds the [`HostUnderTest`]; [`CASES`] lists the cases for a harness that runs them
//! one by one.

// Every case panics exactly when the backend breaks the rule it pins; that is what a test
// case is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::thread;
use std::time::Instant;

use super::block_on_within;
use crate::host_wifi::{HostWifi, JoinedWifi, WifiCredentials, WifiFault};

/// The network the cases join.
const HOME: &[u8] = b"contract-home";
/// Its password. Of no network anywhere.
const HOME_PASSWORD: &[u8] = b"contract-home-password";
/// Another network the cases join.
const ATTIC: &[u8] = b"contract-attic";
const ATTIC_PASSWORD: &[u8] = b"contract-attic-password";
/// A network somebody else set the host up with.
const OTHER: &[u8] = b"contract-other";
const OTHER_PASSWORD: &[u8] = b"contract-other-password";

/// How often a case looks whether the host got to the state it waits for.
const LOOK: Duration = Duration::from_millis(10);

/// A backend implementation as the suite sees it.
pub trait HostUnderTest: Sync {
    /// A fresh host with a Wi-Fi interface: no network in range, no connection.
    fn host(&self) -> Box<dyn SimulatedHost>;

    /// How long a case waits for a call of the backend, or for the host to get to a state,
    /// before it fails.
    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// A host as the suite sees it: what is in range, what the host knows, and the backend
/// under test on it.
pub trait SimulatedHost {
    /// A backend on this host, as a service that starts makes it. Every call gives a new
    /// one, which knows nothing of what an earlier one did.
    fn backend(&self) -> Arc<dyn HostWifi>;

    /// Puts a network in range; `password` is `None` for an open one.
    fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8);

    /// Takes a network out of range.
    fn take_off_air(&self, ssid: &[u8]);

    /// Makes the network `ssid`, which is in range, hand out no address.
    fn give_no_address(&self, ssid: &[u8]);

    /// Adds a connection somebody else made, permanent, and joins it when `join` is set.
    fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool);

    /// The connections the host knows that the backend did not make, as a text two of which
    /// are equal exactly when none of them was changed, added or removed. Which connection
    /// the host is on is not part of it.
    fn foreign(&self) -> String;

    /// The name of the network the Wi-Fi interface is on, whoever made the connection.
    fn joined(&self) -> Option<Vec<u8>>;

    /// The connections the backend made: the name of the network, and whether the
    /// connection survives a restart of the host.
    fn own(&self) -> Vec<(Vec<u8>, bool)>;

    /// Restarts the host: what is not permanent is gone, and the host joins a connection it
    /// knows by itself.
    fn restart(&self);

    /// Takes the rights to change the network from the backend, or gives them back.
    fn deny(&self, denied: bool);

    /// Makes a join wait at the point where the host is about to be on the network, or
    /// lets the joins that wait go on.
    fn hold_joins(&self, held: bool);
}

/// One case of the suite.
pub type Case = fn(&dyn HostUnderTest);

/// Every case of the suite with its name.
pub const CASES: &[(&str, Case)] = &[
    (
        "a_scan_lists_the_networks_in_range",
        a_scan_lists_the_networks_in_range,
    ),
    (
        "a_join_is_on_trial_until_committed",
        a_join_is_on_trial_until_committed,
    ),
    (
        "a_committed_join_is_permanent",
        a_committed_join_is_permanent,
    ),
    (
        "a_reverted_trial_leaves_the_host_as_it_was",
        a_reverted_trial_leaves_the_host_as_it_was,
    ),
    (
        "a_failed_join_leaves_the_host_as_it_was",
        a_failed_join_leaves_the_host_as_it_was,
    ),
    (
        "a_trial_left_over_is_taken_back",
        a_trial_left_over_is_taken_back,
    ),
    (
        "a_second_network_replaces_the_first_when_committed",
        a_second_network_replaces_the_first_when_committed,
    ),
    (
        "forgetting_removes_the_own_connection_only",
        forgetting_removes_the_own_connection_only,
    ),
    (
        "without_rights_nothing_is_changed",
        without_rights_nothing_is_changed,
    ),
    (
        "a_join_that_is_given_up_is_taken_back",
        a_join_that_is_given_up_is_taken_back,
    ),
];

/// Expands to one `#[test]` function per case of the [`HostWifi`] contract suite. The
/// argument is an expression that builds the [`HostUnderTest`].
#[macro_export]
macro_rules! host_wifi_contract_tests {
    ($hut:expr) => {
        $crate::host_wifi_contract_tests! {
            @cases $hut;
            a_scan_lists_the_networks_in_range,
            a_join_is_on_trial_until_committed,
            a_committed_join_is_permanent,
            a_reverted_trial_leaves_the_host_as_it_was,
            a_failed_join_leaves_the_host_as_it_was,
            a_trial_left_over_is_taken_back,
            a_second_network_replaces_the_first_when_committed,
            forgetting_removes_the_own_connection_only,
            without_rights_nothing_is_changed,
            a_join_that_is_given_up_is_taken_back,
        }
    };
    (@cases $hut:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                $crate::contract::run_case_within(
                    stringify!($case),
                    $crate::contract::CASE_LIMIT,
                    ::std::string::String::new,
                    || {
                        let under_test = $hut;
                        let under_test: &dyn $crate::contract::host_wifi::HostUnderTest =
                            &under_test;
                        $crate::contract::host_wifi::$case(under_test);
                    },
                );
            }
        )*
    };
}

fn run<T>(hut: &dyn HostUnderTest, future: impl Future<Output = T>) -> T {
    block_on_within(future, hut.timeout())
}

/// Waits until `done` says so.
#[track_caller]
fn wait_until(hut: &dyn HostUnderTest, what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + hut.timeout();
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(LOOK);
    }
}

fn home() -> WifiCredentials {
    WifiCredentials::new(HOME, HOME_PASSWORD)
}

fn attic() -> WifiCredentials {
    WifiCredentials::new(ATTIC, ATTIC_PASSWORD)
}

/// A host with the two networks of the suite in range and somebody else's connection to a
/// third, which the host is on.
fn furnished(hut: &dyn HostUnderTest) -> Box<dyn SimulatedHost> {
    let host = hut.host();
    host.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    host.put_on_air(ATTIC, Some(ATTIC_PASSWORD), -60);
    host.put_on_air(OTHER, Some(OTHER_PASSWORD), -70);
    host.add_foreign(OTHER, Some(OTHER_PASSWORD), true);
    wait_until(hut, "the host is on the other network", || {
        host.joined().as_deref() == Some(OTHER)
    });
    host
}

/// Checks that the host is as [`furnished`] left it.
#[track_caller]
fn assert_untouched(hut: &dyn HostUnderTest, host: &dyn SimulatedHost, foreign: &str) {
    wait_until(hut, "the host is back on the other network", || {
        host.joined().as_deref() == Some(OTHER)
    });
    assert_eq!(host.own(), Vec::new(), "something of the backend is left");
    assert_eq!(
        host.foreign(),
        foreign,
        "somebody else's connection changed"
    );
}

/// Rule "joined means reachable", and what a scan is for: the networks in range are listed,
/// the strongest first, each with how it is secured; a scan for one network lists that one.
pub fn a_scan_lists_the_networks_in_range(hut: &dyn HostUnderTest) {
    let host = hut.host();
    let backend = host.backend();
    assert_eq!(run(hut, backend.probe()), Ok(()));
    host.put_on_air(ATTIC, Some(ATTIC_PASSWORD), -60);
    host.put_on_air(HOME, Some(HOME_PASSWORD), -40);
    host.put_on_air(b"contract-open", None, -80);

    let found = run(hut, backend.scan(None)).expect("a scan");
    let names: Vec<&[u8]> = found.iter().map(|network| &network.ssid[..]).collect();
    assert_eq!(names, [HOME, ATTIC, b"contract-open"]);
    assert!(found[0].security.takes_password());
    assert!(found[2].security.open && !found[2].security.takes_password());
    assert!(found.windows(2).all(|pair| pair[0].rssi >= pair[1].rssi));

    let one = run(hut, backend.scan(Some(ATTIC.to_vec()))).expect("a scan for one network");
    let names: Vec<&[u8]> = one.iter().map(|network| &network.ssid[..]).collect();
    assert_eq!(names, [ATTIC]);
    assert_eq!(host.own(), Vec::new(), "a scan made a connection");
}

/// Rule "on trial until committed", the trial: a join puts the host on the network with a
/// connection of the backend that does not survive a restart of the host.
pub fn a_join_is_on_trial_until_committed(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    assert_eq!(run(hut, backend.joined()), Ok(None));

    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(HOME));
    assert_eq!(host.own(), [(HOME.to_vec(), false)]);
    assert_eq!(
        run(hut, backend.joined()),
        Ok(Some(JoinedWifi {
            ssid: HOME.to_vec(),
            trial: true,
        }))
    );
    assert_eq!(host.foreign(), foreign);

    host.restart();
    assert_untouched(hut, &*host, &foreign);
    assert_eq!(run(hut, host.backend().joined()), Ok(None));
}

/// Rule "on trial until committed", the commit: a committed join is there again after a
/// restart of the host and of the service, and there is nothing left to take back.
pub fn a_committed_join_is_permanent(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    assert_eq!(run(hut, backend.commit()), Ok(()), "nothing to commit");
    assert_eq!(host.own(), Vec::new());

    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(run(hut, backend.commit()), Ok(()));
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    let committed = Ok(Some(JoinedWifi {
        ssid: HOME.to_vec(),
        trial: false,
    }));
    assert_eq!(run(hut, backend.joined()), committed);
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(HOME));
    drop(backend);

    host.restart();
    wait_until(hut, "the host is on its Wi-Fi after a restart", || {
        host.joined().as_deref() == Some(HOME)
    });
    let after = host.backend();
    assert_eq!(run(hut, after.revert()), Ok(()));
    assert_eq!(run(hut, after.joined()), committed);
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    assert_eq!(host.foreign(), foreign);
}

/// Rule "on trial until committed", the way back: a trial that is taken back leaves the
/// host on the network it was on, with nothing of the backend and nothing changed of
/// anybody else's. Taking back nothing is no error.
pub fn a_reverted_trial_leaves_the_host_as_it_was(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);

    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(HOME));
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
    assert_eq!(run(hut, backend.joined()), Ok(None));

    // A second trial replaces the first, and goes the same way.
    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(run(hut, backend.connect(attic())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(ATTIC));
    assert_eq!(host.own(), [(ATTIC.to_vec(), false)]);
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
}

/// Rule "a failed join leaves the host as it was": a wrong password, a network out of reach
/// and a network without addresses are each named, and after each the host is on the
/// network it was on, with nothing of the backend left.
pub fn a_failed_join_leaves_the_host_as_it_was(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();

    let wrong = WifiCredentials::new(HOME, &b"not-the-password"[..]);
    assert_eq!(run(hut, backend.connect(wrong)), Err(WifiFault::AuthFailed));
    assert_untouched(hut, &*host, &foreign);

    let nowhere = WifiCredentials::new(&b"contract-nowhere"[..], HOME_PASSWORD);
    assert_eq!(
        run(hut, backend.connect(nowhere)),
        Err(WifiFault::NetworkNotFound)
    );
    assert_untouched(hut, &*host, &foreign);

    host.give_no_address(ATTIC);
    assert_eq!(
        run(hut, backend.connect(attic())),
        Err(WifiFault::NoAddress)
    );
    assert_untouched(hut, &*host, &foreign);

    // A join that failed is no obstacle to the next.
    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(HOME));
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
}

/// Rule "a trial nobody committed is found again": a backend that starts on a host where
/// an earlier one left a trial takes it back with its first `revert`.
pub fn a_trial_left_over_is_taken_back(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let earlier = host.backend();
    assert_eq!(run(hut, earlier.connect(home())), Ok(()));
    drop(earlier);
    assert_eq!(host.own(), [(HOME.to_vec(), false)]);

    let later = host.backend();
    assert_eq!(
        run(hut, later.joined()),
        Ok(Some(JoinedWifi {
            ssid: HOME.to_vec(),
            trial: true,
        }))
    );
    assert_eq!(run(hut, later.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
}

/// Rules "its own connection, and no other" and "on trial until committed", with a
/// connection committed before: a trial of another network leaves the committed one alone
/// until it is committed itself, and takes its place then.
pub fn a_second_network_replaces_the_first_when_committed(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(run(hut, backend.commit()), Ok(()));

    assert_eq!(run(hut, backend.connect(attic())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(ATTIC));
    let mut own = host.own();
    own.sort();
    assert_eq!(own, [(ATTIC.to_vec(), false), (HOME.to_vec(), true)]);
    assert_eq!(run(hut, backend.revert()), Ok(()));
    wait_until(hut, "the host is back on its committed Wi-Fi", || {
        host.joined().as_deref() == Some(HOME)
    });
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);

    // A wrong password for the second network changes nothing of the first either.
    let wrong = WifiCredentials::new(ATTIC, &b"not-the-password"[..]);
    assert_eq!(run(hut, backend.connect(wrong)), Err(WifiFault::AuthFailed));
    wait_until(hut, "the host is back on its committed Wi-Fi", || {
        host.joined().as_deref() == Some(HOME)
    });
    assert_eq!(host.own(), [(HOME.to_vec(), true)]);

    assert_eq!(run(hut, backend.connect(attic())), Ok(()));
    assert_eq!(run(hut, backend.commit()), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(ATTIC));
    assert_eq!(host.own(), [(ATTIC.to_vec(), true)]);
    assert_eq!(host.foreign(), foreign);
}

/// Rule "its own connection, and no other", the removal: forgetting removes what the
/// backend made, committed or on trial, and nothing else; forgetting nothing is no error.
pub fn forgetting_removes_the_own_connection_only(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    assert_eq!(run(hut, backend.forget()), Ok(()));
    assert_untouched(hut, &*host, &foreign);

    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(run(hut, backend.commit()), Ok(()));
    assert_eq!(run(hut, backend.connect(attic())), Ok(()));
    assert_eq!(run(hut, backend.forget()), Ok(()));
    assert_eq!(host.own(), Vec::new());
    assert_eq!(host.foreign(), foreign);
    assert_eq!(run(hut, backend.joined()), Ok(None));
    assert_ne!(host.joined().as_deref(), Some(HOME));
    assert_ne!(host.joined().as_deref(), Some(ATTIC));
}

/// What a backend without rights does: it says so, names the rights where it can tell,
/// changes nothing, and works once it has them.
pub fn without_rights_nothing_is_changed(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    host.deny(true);
    assert_eq!(run(hut, backend.probe()), Err(WifiFault::AccessDenied));
    assert!(
        !run(hut, backend.missing_rights()).is_empty(),
        "the backend does not say which rights it lacks"
    );
    assert_eq!(
        run(hut, backend.connect(home())),
        Err(WifiFault::AccessDenied)
    );
    assert_untouched(hut, &*host, &foreign);

    host.deny(false);
    assert_eq!(run(hut, backend.probe()), Ok(()));
    assert_eq!(run(hut, backend.missing_rights()), Vec::<String>::new());
    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
}

/// Rule "nothing is left halfway": a join whose future is dropped before the host is on
/// the network is taken back by the backend itself, and the next call finds the host as it
/// was.
pub fn a_join_that_is_given_up_is_taken_back(hut: &dyn HostUnderTest) {
    let host = furnished(hut);
    let foreign = host.foreign();
    let backend = host.backend();
    host.hold_joins(true);
    {
        let mut join = pin!(backend.connect(home()));
        let mut context = Context::from_waker(Waker::noop());
        let end = Instant::now() + hut.timeout();
        // Polled until the backend has begun, then given up.
        while host.own().is_empty() {
            assert!(
                matches!(join.as_mut().poll(&mut context), Poll::Pending),
                "a join that is held ended"
            );
            assert!(Instant::now() < end, "the join never began");
            thread::sleep(LOOK);
        }
    }
    host.hold_joins(false);
    wait_until(hut, "the join that was given up is taken back", || {
        host.own().is_empty()
    });
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);

    // The backend is as good as new.
    assert_eq!(run(hut, backend.connect(home())), Ok(()));
    assert_eq!(host.joined().as_deref(), Some(HOME));
    assert_eq!(run(hut, backend.revert()), Ok(()));
    assert_untouched(hut, &*host, &foreign);
}
