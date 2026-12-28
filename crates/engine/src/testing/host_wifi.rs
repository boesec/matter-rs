//! A simulated host for the Wi-Fi setup: networks in range, the connections of the host,
//! and a backend ([`FakeHostWifi`]) that keeps the rules of [`HostWifi`] on it.
//!
//! [`FakeHost`] is the machine. It lives longer than a backend: a test makes one host, asks
//! it for a backend as a starting service would ([`FakeHost::backend`]), and looks at the
//! host afterwards. Networks are put in range and taken away, connections that somebody
//! else made are there or not, the host restarts, a cable is plugged in.

use std::string::String;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::vec::Vec;

use crate::contract::host_wifi::SimulatedHost;
use crate::engine::BoxFuture;
use crate::host_wifi::{
    HostWifi, JoinedWifi, WifiBand, WifiCredentials, WifiFault, WifiNetwork, WifiSecurity,
};

/// A network in range of the fake host.
#[derive(Debug, Clone)]
struct OnAir {
    ssid: Vec<u8>,
    /// `None` for an open network.
    password: Option<Vec<u8>>,
    rssi: i8,
    /// Whether the network hides its name from a scan that does not name it.
    hidden: bool,
    /// Whether the network leads nowhere: the host joins and reaches nobody.
    dead_end: bool,
    /// Whether the network hands out no address.
    no_address: bool,
}

/// A connection the host knows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Profile {
    id: u64,
    ssid: Vec<u8>,
    password: Option<Vec<u8>>,
    /// Made by the backend, as opposed to somebody else.
    own: bool,
    /// Survives a restart of the host.
    permanent: bool,
}

#[derive(Debug, Default)]
struct Host {
    air: Vec<OnAir>,
    profiles: Vec<Profile>,
    next_id: u64,
    /// The connection the Wi-Fi interface is on.
    active: Option<u64>,
    /// What the trial displaced: the connection that was active before it.
    displaced: Option<u64>,
    wired: bool,
    fault: Option<WifiFault>,
    /// Whether a join waits before it ends.
    held: bool,
    waiting: Vec<Waker>,
    calls: Vec<&'static str>,
}

impl Host {
    fn on_air(&self, ssid: &[u8]) -> Option<&OnAir> {
        self.air.iter().find(|network| network.ssid == ssid)
    }

    /// Whether the host can be on `profile` right now: its network is in range, takes the
    /// password and hands out an address.
    fn joinable(&self, profile: &Profile) -> bool {
        self.on_air(&profile.ssid)
            .is_some_and(|network| network.password == profile.password && !network.no_address)
    }

    fn profile(&self, id: u64) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    fn trial(&self) -> Option<u64> {
        self.profiles
            .iter()
            .find(|profile| profile.own && !profile.permanent)
            .map(|profile| profile.id)
    }

    /// Takes the trial back, if there is one: the host is on what the trial displaced, as
    /// far as that is still possible.
    fn take_trial_back(&mut self) {
        let Some(trial) = self.trial() else {
            return;
        };
        self.profiles.retain(|profile| profile.id != trial);
        if self.active == Some(trial) {
            self.active = self.displaced.filter(|id| {
                self.profile(*id)
                    .is_some_and(|profile| self.joinable(profile))
            });
        }
        self.displaced = None;
    }

    /// What the network service of a host does by itself: joins a connection it knows.
    fn join_what_is_known(&mut self) {
        if self.active.is_some() {
            return;
        }
        let own_first = |own: bool| {
            self.profiles
                .iter()
                .find(|profile| profile.own == own && profile.permanent && self.joinable(profile))
                .map(|profile| profile.id)
        };
        self.active = own_first(true).or_else(|| own_first(false));
    }

    fn wake(&mut self) {
        for waker in self.waiting.drain(..) {
            waker.wake();
        }
    }
}

/// A simulated host with a Wi-Fi interface. Cloning it gives another handle on the same
/// host.
#[derive(Debug, Clone, Default)]
pub struct FakeHost {
    shared: Arc<Mutex<Host>>,
}

impl FakeHost {
    /// A host with a Wi-Fi interface, no network in range, no connection and no cable.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Host> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A backend on this host, as a service that starts makes it.
    #[must_use]
    pub fn backend(&self) -> Arc<FakeHostWifi> {
        Arc::new(FakeHostWifi { host: self.clone() })
    }

    /// Puts a network in range; `password` is `None` for an open one. A network of that
    /// name that is in range already is replaced.
    pub fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
        let mut host = self.lock();
        host.air.retain(|network| network.ssid != ssid);
        host.air.push(OnAir {
            ssid: ssid.to_vec(),
            password: password.map(<[u8]>::to_vec),
            rssi,
            hidden: false,
            dead_end: false,
            no_address: false,
        });
        host.join_what_is_known();
    }

    fn change(&self, ssid: &[u8], change: impl FnOnce(&mut OnAir)) {
        let mut host = self.lock();
        if let Some(network) = host.air.iter_mut().find(|network| network.ssid == ssid) {
            change(network);
        }
    }

    /// Makes the network `ssid` hide its name: only a scan that names it finds it.
    pub fn hide(&self, ssid: &[u8]) {
        self.change(ssid, |network| network.hidden = true);
    }

    /// Makes the network `ssid` a dead end: a host joins it and reaches nobody through it.
    pub fn make_dead_end(&self, ssid: &[u8]) {
        self.change(ssid, |network| network.dead_end = true);
    }

    /// Makes the network `ssid` hand out no address.
    pub fn give_no_address(&self, ssid: &[u8]) {
        self.change(ssid, |network| network.no_address = true);
    }

    /// Takes the network `ssid` out of range. A host that was on it is on none.
    pub fn take_off_air(&self, ssid: &[u8]) {
        let mut host = self.lock();
        host.air.retain(|network| network.ssid != ssid);
        let lost = host
            .active
            .and_then(|id| host.profile(id))
            .is_some_and(|profile| profile.ssid == ssid);
        if lost {
            host.active = None;
        }
    }

    /// Adds a connection somebody else made, and joins it when `join` is set and its
    /// network is in range.
    pub fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
        let mut host = self.lock();
        host.next_id += 1;
        let profile = Profile {
            id: host.next_id,
            ssid: ssid.to_vec(),
            password: password.map(<[u8]>::to_vec),
            own: false,
            permanent: true,
        };
        if join && host.joinable(&profile) {
            host.active = Some(profile.id);
        }
        host.profiles.push(profile);
    }

    /// The connections on the host that the backend did not make, as a text two of which
    /// are equal exactly when none of them was changed, added or removed. Which of them
    /// the host is on is not part of it: [`joined`](Self::joined) says that.
    #[must_use]
    pub fn foreign(&self) -> String {
        let host = self.lock();
        let foreign: Vec<_> = host
            .profiles
            .iter()
            .filter(|profile| !profile.own)
            .collect();
        format!("{foreign:?}")
    }

    /// The name of the network the Wi-Fi interface is on, whoever made the connection.
    #[must_use]
    pub fn joined(&self) -> Option<Vec<u8>> {
        let host = self.lock();
        host.active
            .and_then(|id| host.profile(id))
            .map(|profile| profile.ssid.clone())
    }

    /// The connections the backend made: the name of the network, and whether the
    /// connection is permanent.
    #[must_use]
    pub fn own(&self) -> Vec<(Vec<u8>, bool)> {
        self.lock()
            .profiles
            .iter()
            .filter(|profile| profile.own)
            .map(|profile| (profile.ssid.clone(), profile.permanent))
            .collect()
    }

    /// Restarts the host: what was not permanent is gone, and the host joins a connection
    /// it knows, its own before another.
    pub fn restart(&self) {
        let mut host = self.lock();
        host.profiles.retain(|profile| profile.permanent);
        host.active = None;
        host.displaced = None;
        host.join_what_is_known();
    }

    /// Plugs a cable with a network in, or pulls it.
    pub fn set_wired(&self, wired: bool) {
        self.lock().wired = wired;
    }

    /// Whether the host has a network: a cable, or a Wi-Fi that leads somewhere.
    #[must_use]
    pub fn has_network(&self) -> bool {
        let host = self.lock();
        host.wired
            || host
                .active
                .and_then(|id| host.profile(id))
                .and_then(|profile| host.on_air(&profile.ssid))
                .is_some_and(|network| !network.dead_end)
    }

    /// Makes every call of the backend fail with `fault`, or work again with `None`.
    pub fn set_fault(&self, fault: Option<WifiFault>) {
        self.lock().fault = fault;
    }

    /// Makes a join wait at the point where the host is on the network and the backend has
    /// not said so yet, or lets the joins that wait go on.
    pub fn hold_joins(&self, held: bool) {
        let mut host = self.lock();
        host.held = held;
        host.wake();
    }

    /// The calls that were made on backends of this host, in their order: `scan`,
    /// `connect`, `commit`, `revert`, `forget`.
    #[must_use]
    pub fn calls(&self) -> Vec<&'static str> {
        self.lock().calls.clone()
    }
}

/// The backend of a [`FakeHost`].
#[derive(Debug)]
pub struct FakeHostWifi {
    host: FakeHost,
}

/// Takes the trial of a join back unless the join came to its end.
struct Joining<'a> {
    host: &'a FakeHost,
    done: bool,
}

impl Drop for Joining<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.host.lock().take_trial_back();
        }
    }
}

impl FakeHostWifi {
    fn begin(&self, call: &'static str) -> Result<MutexGuard<'_, Host>, WifiFault> {
        let mut host = self.host.lock();
        host.calls.push(call);
        match host.fault {
            Some(fault) => Err(fault),
            None => Ok(host),
        }
    }

    async fn join(&self, credentials: WifiCredentials) -> Result<(), WifiFault> {
        credentials.check().map_err(|_| WifiFault::AuthFailed)?;
        let password = credentials.password.expose();
        let password = (!password.is_empty()).then(|| password.clone());
        {
            let mut host = self.begin("connect")?;
            host.take_trial_back();
            if host.on_air(&credentials.ssid).is_none() {
                return Err(WifiFault::NetworkNotFound);
            }
            host.next_id += 1;
            let trial = Profile {
                id: host.next_id,
                ssid: credentials.ssid.clone(),
                password,
                own: true,
                permanent: false,
            };
            host.displaced = host.active;
            host.active = Some(trial.id);
            host.profiles.push(trial);
        }
        // From here on the host is on the trial: whoever gives up leaves that to the guard.
        let mut joining = Joining {
            host: &self.host,
            done: false,
        };
        core::future::poll_fn(|context| {
            let mut host = self.host.lock();
            if host.held {
                host.waiting.push(context.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
        let mut host = self.host.lock();
        let outcome = match host.trial().and_then(|id| host.profile(id)) {
            None => Err(WifiFault::Failed),
            Some(trial) => match host.on_air(&trial.ssid) {
                None => Err(WifiFault::NetworkNotFound),
                Some(network) if network.password != trial.password => Err(WifiFault::AuthFailed),
                Some(network) if network.no_address => Err(WifiFault::NoAddress),
                Some(_) => Ok(()),
            },
        };
        if outcome.is_err() {
            host.take_trial_back();
        }
        joining.done = true;
        outcome
    }
}

impl HostWifi for FakeHostWifi {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async {
            match self.host.lock().fault {
                Some(fault) => Err(fault),
                None => Ok(()),
            }
        })
    }

    fn missing_rights(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async {
            if self.host.lock().fault == Some(WifiFault::AccessDenied) {
                vec![String::from("fake.change-the-network")]
            } else {
                Vec::new()
            }
        })
    }

    fn scan(&self, ssid: Option<Vec<u8>>) -> BoxFuture<'_, Result<Vec<WifiNetwork>, WifiFault>> {
        Box::pin(async move {
            let host = self.begin("scan")?;
            let mut found: Vec<_> = host
                .air
                .iter()
                .filter(|network| match &ssid {
                    Some(ssid) => network.ssid == *ssid,
                    None => !network.hidden,
                })
                .zip(1_u8..)
                .map(|(network, number)| WifiNetwork {
                    ssid: network.ssid.clone(),
                    bssid: [0x02, 0, 0, 0, 0, number],
                    security: if network.password.is_some() {
                        WifiSecurity::wpa2()
                    } else {
                        WifiSecurity::open()
                    },
                    band: WifiBand::Band2G4,
                    channel: 6,
                    rssi: network.rssi,
                })
                .collect();
            found.sort_by_key(|network| core::cmp::Reverse(network.rssi));
            Ok(found)
        })
    }

    fn connect(&self, credentials: WifiCredentials) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(self.join(credentials))
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async {
            let mut host = self.begin("commit")?;
            let Some(trial) = host.trial() else {
                return Ok(());
            };
            host.profiles
                .retain(|profile| !profile.own || profile.id == trial);
            for profile in &mut host.profiles {
                if profile.id == trial {
                    profile.permanent = true;
                }
            }
            host.displaced = None;
            Ok(())
        })
    }

    fn revert(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async {
            let mut host = self.begin("revert")?;
            host.take_trial_back();
            Ok(())
        })
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async {
            let mut host = self.begin("forget")?;
            let on_own = host
                .active
                .and_then(|id| host.profile(id))
                .is_some_and(|profile| profile.own);
            host.profiles.retain(|profile| !profile.own);
            host.displaced = None;
            if on_own {
                host.active = None;
                host.join_what_is_known();
            }
            Ok(())
        })
    }

    fn joined(&self) -> BoxFuture<'_, Result<Option<JoinedWifi>, WifiFault>> {
        Box::pin(async {
            let host = self.host.lock();
            if let Some(fault) = host.fault {
                return Err(fault);
            }
            Ok(host
                .active
                .and_then(|id| host.profile(id))
                .filter(|profile| profile.own)
                .map(|profile| JoinedWifi {
                    ssid: profile.ssid.clone(),
                    trial: !profile.permanent,
                }))
        })
    }
}

impl SimulatedHost for FakeHost {
    fn backend(&self) -> Arc<dyn HostWifi> {
        FakeHost::backend(self)
    }

    fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
        FakeHost::put_on_air(self, ssid, password, rssi);
    }

    fn take_off_air(&self, ssid: &[u8]) {
        FakeHost::take_off_air(self, ssid);
    }

    fn give_no_address(&self, ssid: &[u8]) {
        FakeHost::give_no_address(self, ssid);
    }

    fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
        FakeHost::add_foreign(self, ssid, password, join);
    }

    fn foreign(&self) -> String {
        FakeHost::foreign(self)
    }

    fn joined(&self) -> Option<Vec<u8>> {
        FakeHost::joined(self)
    }

    fn own(&self) -> Vec<(Vec<u8>, bool)> {
        FakeHost::own(self)
    }

    fn restart(&self) {
        FakeHost::restart(self);
    }

    fn deny(&self, denied: bool) {
        self.set_fault(denied.then_some(WifiFault::AccessDenied));
    }

    fn hold_joins(&self, held: bool) {
        FakeHost::hold_joins(self, held);
    }
}
