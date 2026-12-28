//! The Wi-Fi of a host whose network is run by `NetworkManager`, over D-Bus.
//!
//! `NetworkManager` does the work. This module asks it for what the contract
//! [`HostWifi`] needs, through the D-Bus interfaces it documents
//! (<https://networkmanager.dev/docs/api/latest/spec.html>):
//!
//! - **what the process may do** (`GetPermissions`): making a connection for the whole
//!   system and switching connections are rights `polkit` gives or withholds;
//! - **the Wi-Fi device** (`GetDevices`, `Device.DeviceType`): the first one, or the one
//!   named;
//! - **the networks in range** (`Device.Wireless.RequestScan`, `GetAllAccessPoints` and the
//!   properties of each `AccessPoint`);
//! - **a connection profile of its own** (`Settings.AddConnection2`, and `Update2` and
//!   `Delete` of the profile), activated on the Wi-Fi device (`ActivateConnection`). How the
//!   activation goes is heard from the device (`Device.StateChanged`, which carries the
//!   reason of a failure) and looked up as well, so that a signal that is missed is no
//!   join that hangs.
//!
//! **Its own profiles are recognised by their identifiers.** The backend has two, with
//! fixed UUIDs ([`SLOTS`]) and the name `matter-rs-wifi`: one holds the connection that was
//! committed, the other one a trial. A profile with another UUID is never changed, never
//! deleted and never read beyond what tells which profile the device is on.
//!
//! **A trial is a profile in memory.** It is added with the flags "in memory" and "do not
//! connect by itself" and is not written to disk, so a restart of the host forgets it;
//! `NetworkManager` shows such a profile as unsaved, which is how a trial is recognised,
//! also one an earlier run of the service left. Committing writes the same profile to disk
//! as it is (`Update2` without settings), so the password is handed to `NetworkManager`
//! exactly once, and then deletes the profile committed before. Taking a trial back
//! deletes the profile and activates the connection the device was on before, which is
//! not changed by that.
//!
//! **Every call is seen through by a task of its own.** What is asked of the backend is
//! queued and done by one worker, one after the other, whoever waits for the answer. A
//! join whose caller gave up is taken back by the worker like one that failed; what is
//! taken back is looked up by UUID, not remembered, so a call whose answer was lost counts
//! as made.
//!
//! **What is logged.** The D-Bus error names of what `NetworkManager` refuses, at the level
//! `debug`, never the text that comes with them, and neither the name of a network nor
//! anything of a password.
//!
//! **What the real service does**, seen on `NetworkManager` 1.52 with simulated radios
//! (`examples/host_wifi_lab.rs` runs the contract suite against it):
//!
//! - A profile added in memory is shown as unsaved and kept below `/run`; `Update2` with
//!   the flag "to disk" and no settings writes it to `/etc` as it is, password included,
//!   and from then on the host joins it by itself, after a restart of the service, after
//!   a reboot, and when the network comes back into range.
//! - The block against connecting by itself is not part of the profile: when the service
//!   restarts while the host does not, a trial is still known and the host joins it by
//!   itself. It is still unsaved, so it is found as a trial and taken back, and a reboot
//!   forgets it.
//! - A password WPA2 refuses ends in "no secrets"; one WPA3 refuses in "network not
//!   found", after the service tried for some twenty seconds. A network that is still in
//!   range was found, so that is named a wrong password here.
//! - A request for a scan is taken while a scan is under way and served by a scan after
//!   it, and refused while the device is not ready; see [`Nm::look_around`].
//! - The strength of an access point is a percentage in which -40 dBm and better are 100.
//! - A service that is there and does not answer: every call ends after the time for one
//!   call with "service unreachable", and the backend works when the service does.
//!
//! What was learned from rs-matter's own `NetworkManager` code
//! (<https://github.com/project-chip/rs-matter/blob/main/rs-matter-dm/src/networks/wifi/nm.rs>):
//! the settings a Wi-Fi profile needs and the calls that add and activate it. It is not
//! used, because it gives its profile a random identifier and removes it when it is dropped,
//! writes the profile to disk at once, and names every failure a wrong password.
//!
//! A host without `NetworkManager` whose Wi-Fi is run by `wpa_supplicant` alone is named
//! as such ([`WifiFault::NotSupported`]), where a `NetworkManager` that is not there yet is
//! "service unreachable" and asked again.
//!
//! Limits: a password that is not UTF-8 cannot be handed to `NetworkManager` and is
//! refused as unsupported security, as are WEP and enterprise networks; a password for a
//! network that takes none is refused instead of joining an open network of that name; the
//! Wi-Fi radio is not switched on.

use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::StreamExt as _;
use futures_lite::future::or;
use matter_rs_engine::{
    BoxFuture, HostWifi, JoinedWifi, WifiBand, WifiCredentials, WifiFault, WifiLimits, WifiNetwork,
    WifiSecurity,
};
use rs_matter::utils::zbus::message::Type;
use rs_matter::utils::zbus::{
    self, Connection, MatchRule, Message, MessageStream, OwnedObjectPath, OwnedVariant, Variant,
};
use zruntime::SharedRuntime;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// The name `wpa_supplicant` has on the bus.
const SUPPLICANT: &str = "fi.w1.wpa_supplicant1";

/// The identifiers of the two connection profiles of the backend. A profile is its own
/// exactly when its UUID is one of these.
const SLOTS: [&str; 2] = [
    "5f0c3b52-7a54-4d0e-9c1b-6d2f8e41a701",
    "5f0c3b52-7a54-4d0e-9c1b-6d2f8e41a702",
];

/// The name `NetworkManager` shows for the profiles of the backend.
const PROFILE_NAME: &str = "matter-rs-wifi";

/// The rights the backend needs, by the names `polkit` has for them: to make a connection
/// for the whole system, to switch connections, and to scan.
const RIGHTS: [&str; 3] = [
    "org.freedesktop.NetworkManager.settings.modify.system",
    "org.freedesktop.NetworkManager.network-control",
    "org.freedesktop.NetworkManager.wifi.scan",
];

/// `NM_DEVICE_TYPE_WIFI`.
const DEVICE_TYPE_WIFI: u32 = 2;
/// `NM_DEVICE_STATE_*`
/// (<https://networkmanager.dev/docs/api/latest/nm-dbus-types.html#NMDeviceState>).
const STATE_DISCONNECTED: u32 = 30;
const STATE_ACTIVATED: u32 = 100;
const STATE_FAILED: u32 = 120;
/// `NM_ACTIVE_CONNECTION_STATE_*`.
const ACTIVE_ACTIVATED: u32 = 2;
/// `NM_SETTINGS_ADD_CONNECTION2_FLAG_IN_MEMORY | ..._BLOCK_AUTOCONNECT`.
const ADD_ON_TRIAL: u32 = 0x02 | 0x20;
/// `NM_SETTINGS_UPDATE2_FLAG_TO_DISK`.
const UPDATE_TO_DISK: u32 = 0x01;
/// `NM_802_11_AP_FLAGS_PRIVACY`.
const AP_PRIVACY: u32 = 0x1;
/// `NM_802_11_AP_SEC_KEY_MGMT_PSK` and `..._SAE`.
const AP_PSK: u32 = 0x100;
const AP_SAE: u32 = 0x400;
/// `NM_WIFI_DEVICE_CAP_FREQ_*`.
const CAP_FREQ_VALID: u32 = 0x200;
const CAP_FREQ_2GHZ: u32 = 0x400;
const CAP_FREQ_5GHZ: u32 = 0x800;
const CAP_FREQ_6GHZ: u32 = 0x1000;

/// How long the backend waits, and how often it looks.
#[derive(Debug, Clone, Copy)]
struct Times {
    /// For the answer to one call.
    call: Duration,
    /// For a join, from the call of the node to the address on the network.
    /// `NetworkManager` itself waits 45 seconds for an address.
    join: Duration,
    /// For a scan.
    scan: Duration,
    /// How often the state of a join and the end of a scan are looked up.
    look: Duration,
}

impl Times {
    const DEFAULT: Self = Self {
        call: Duration::from_secs(10),
        join: Duration::from_secs(80),
        scan: Duration::from_secs(20),
        look: Duration::from_millis(500),
    };

    /// What a commissioner is told: the join and the calls around it.
    fn limits(&self, bands: Vec<WifiBand>) -> WifiLimits {
        WifiLimits {
            connect_time: whole_seconds(self.join + self.call),
            scan_time: whole_seconds(self.scan + self.call),
            bands,
        }
    }
}

/// `time` in whole seconds, rounded up, at least 1 and at most 255.
fn whole_seconds(time: Duration) -> Duration {
    let seconds = time.as_secs() + u64::from(time.subsec_nanos() > 0);
    Duration::from_secs(seconds.clamp(1, 255))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What went wrong with a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// The object that was asked is not there: a profile that was deleted, an activation
    /// that ended.
    Gone,
    Fault(WifiFault),
}

impl From<Trouble> for WifiFault {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Gone => Self::Failed,
            Trouble::Fault(fault) => fault,
        }
    }
}

impl From<WifiFault> for Trouble {
    fn from(fault: WifiFault) -> Self {
        Self::Fault(fault)
    }
}

/// The name of a D-Bus error, or what kind of error it is: what is logged of it. The text
/// of an error is left out, because `NetworkManager` may quote a setting in it.
fn error_name(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        zbus::Error::InputOutput(_) => String::from("input/output"),
        zbus::Error::Failure(_) => String::from("failure"),
        _ => String::from("other"),
    }
}

/// What went wrong on the bus, as the contract names it.
fn trouble_of(error: &zbus::Error) -> Trouble {
    let name = match error {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        zbus::Error::InputOutput(_) => return Trouble::Fault(WifiFault::ServiceUnreachable),
        // What zbus says itself, such as the address of a bus that is not there.
        other => other.to_string(),
    };
    // A bus that starts services on demand answers for a service that cannot be started
    // with the error of that attempt.
    let not_started = name.contains("org.freedesktop.systemd1.")
        || name.contains("org.freedesktop.DBus.Error.Spawn.");
    if name.contains("ServiceUnknown") || name.contains("NameHasNoOwner") || not_started {
        Trouble::Fault(WifiFault::ServiceUnreachable)
    } else if name.contains("AccessDenied")
        || name.contains("PermissionDenied")
        || name.contains("NotAuthorized")
    {
        Trouble::Fault(WifiFault::AccessDenied)
    } else if name.contains("UnknownObject")
        || name.contains("UnknownMethod")
        || name.contains("InvalidConnection")
        || name.contains("UnknownConnection")
    {
        Trouble::Gone
    } else {
        Trouble::Fault(WifiFault::Failed)
    }
}

/// Why a device failed to activate a connection, from `NM_DEVICE_STATE_REASON_*`
/// (<https://networkmanager.dev/docs/api/latest/nm-dbus-types.html#NMDeviceStateReason>).
const fn reason_fault(reason: u32) -> WifiFault {
    match reason {
        // No secrets: without somebody to ask for another password, that is what a
        // password the network refused ends in. Supplicant disconnected.
        7 | 8 => WifiFault::AuthFailed,
        // Supplicant configuration failed.
        9 => WifiFault::UnsupportedSecurity,
        // Supplicant timeout.
        11 => WifiFault::TimedOut,
        // No address configuration, it expired, DHCP did not start, failed or errored.
        5 | 6 | 15 | 16 | 17 => WifiFault::NoAddress,
        // The network could not be found.
        53 => WifiFault::NetworkNotFound,
        _ => WifiFault::Failed,
    }
}

/// An access point as `NetworkManager` shows it.
#[derive(Clone, PartialEq, Eq)]
struct AccessPoint {
    ssid: Vec<u8>,
    bssid: [u8; 6],
    flags: u32,
    wpa: u32,
    rsn: u32,
    /// In MHz.
    frequency: u32,
    /// In percent.
    strength: u8,
}

impl AccessPoint {
    fn security(&self) -> WifiSecurity {
        let secured = self.flags & AP_PRIVACY != 0;
        WifiSecurity {
            open: !secured && self.wpa == 0 && self.rsn == 0,
            wep: secured && self.wpa == 0 && self.rsn == 0,
            wpa: self.wpa & AP_PSK != 0,
            wpa2: self.rsn & AP_PSK != 0,
            wpa3: self.rsn & AP_SAE != 0,
        }
    }

    fn network(&self) -> WifiNetwork {
        let (band, channel) = band_and_channel(self.frequency);
        WifiNetwork {
            ssid: self.ssid.clone(),
            bssid: self.bssid,
            security: self.security(),
            band,
            channel,
            rssi: rssi_of(self.strength),
        }
    }
}

/// The signal strength in dBm for the percentage `NetworkManager` makes of it: it shows
/// -100 dBm as 0 % and -40 dBm and better as 100 %.
fn rssi_of(strength: u8) -> i8 {
    let dbm = (i16::from(strength.min(100)) * 6 + 5) / 10 - 100;
    i8::try_from(dbm).unwrap_or(i8::MIN)
}

/// The band and the channel of a frequency in MHz; channel 0 for one that is no Wi-Fi
/// channel.
fn band_and_channel(frequency: u32) -> (WifiBand, u16) {
    let channel = |first: u32| u16::try_from((frequency - first) / 5).unwrap_or(0);
    match frequency {
        2484 => (WifiBand::Band2G4, 14),
        2412..=2472 => (WifiBand::Band2G4, channel(2407)),
        5160..=5885 => (WifiBand::Band5G, channel(5000)),
        5955..=7115 => (WifiBand::Band6G, channel(5950)),
        4000..=5924 => (WifiBand::Band5G, 0),
        5925.. => (WifiBand::Band6G, 0),
        _ => (WifiBand::Band2G4, 0),
    }
}

fn bssid_of(text: &str) -> [u8; 6] {
    let mut bssid = [0; 6];
    for (byte, part) in bssid.iter_mut().zip(text.split(':')) {
        *byte = u8::from_str_radix(part, 16).unwrap_or(0);
    }
    bssid
}

/// How a profile joins a network.
#[derive(PartialEq, Eq)]
enum Key {
    Open,
    /// The key management of `NetworkManager` (`wpa-psk` or `sae`) and the password.
    Password(&'static str, String),
}

/// How the network the `points` belong to is joined with `password`.
fn key_for(points: &[AccessPoint], password: &[u8]) -> Result<Key, WifiFault> {
    let any = |test: fn(WifiSecurity) -> bool| points.iter().any(|point| test(point.security()));
    if password.is_empty() {
        return if any(|security| security.open) {
            Ok(Key::Open)
        } else {
            Err(WifiFault::AuthFailed)
        };
    }
    let management = if any(|security| security.wpa || security.wpa2) {
        "wpa-psk"
    } else if any(|security| security.wpa3) {
        "sae"
    } else {
        return Err(WifiFault::UnsupportedSecurity);
    };
    match String::from_utf8(password.to_vec()) {
        Ok(password) => Ok(Key::Password(management, password)),
        Err(_) => Err(WifiFault::UnsupportedSecurity),
    }
}

/// A profile of the backend that `NetworkManager` has.
struct Own {
    uuid: &'static str,
    path: OwnedObjectPath,
    /// Whether it is written to disk: a profile that is not is a trial.
    saved: bool,
    ssid: Vec<u8>,
}

/// One-shot answer of the worker to a caller.
struct Slot<T> {
    state: Mutex<(Option<T>, Option<Waker>)>,
    /// The caller does not wait any more.
    given_up: AtomicBool,
}

impl<T> Slot<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, None)),
            given_up: AtomicBool::new(false),
        })
    }

    fn answer(&self, answer: T) {
        let mut state = lock(&self.state);
        state.0 = Some(answer);
        let waiter = state.1.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn given_up(&self) -> bool {
        self.given_up.load(Ordering::SeqCst)
    }
}

type Done = Arc<Slot<Result<(), WifiFault>>>;

enum Job {
    Probe(Done),
    Rights(Arc<Slot<Vec<String>>>),
    Scan(
        Option<Vec<u8>>,
        Arc<Slot<Result<Vec<WifiNetwork>, WifiFault>>>,
    ),
    Connect(WifiCredentials, Done),
    Commit(Done),
    Revert(Done),
    Forget(Done),
    Joined(Arc<Slot<Result<Option<JoinedWifi>, WifiFault>>>),
}

#[derive(Default)]
struct Jobs {
    queue: VecDeque<Job>,
    waiter: Option<Waker>,
    ended: bool,
}

/// What the backend and its worker share.
struct Shared {
    jobs: Mutex<Jobs>,
    /// Whether the worker runs.
    running: Mutex<bool>,
    /// The bands of the Wi-Fi device, as the last probe found them.
    bands: Mutex<Vec<WifiBand>>,
}

impl Shared {
    fn push(&self, job: Job) {
        let mut jobs = lock(&self.jobs);
        jobs.queue.push_back(job);
        let waiter = jobs.waiter.take();
        drop(jobs);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    /// The next job; `None` once the backend is gone and everything it asked for is done.
    async fn next(&self) -> Option<Job> {
        poll_fn(|context| {
            let mut jobs = lock(&self.jobs);
            if let Some(job) = jobs.queue.pop_front() {
                return Poll::Ready(Some(job));
            }
            if jobs.ended {
                return Poll::Ready(None);
            }
            jobs.waiter = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// Where the backend finds `NetworkManager`, and what it uses there.
#[derive(Clone)]
struct Setup {
    /// The address of the bus; the system bus when none is given.
    bus: Option<String>,
    /// The name of the Wi-Fi interface, such as `wlan0`; the first one when none is named.
    interface: Option<String>,
    times: Times,
}

/// The Wi-Fi of this machine, through `NetworkManager`.
pub struct NetworkManagerWifi {
    setup: Setup,
    shared: Arc<Shared>,
}

impl Default for NetworkManagerWifi {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkManagerWifi {
    /// The name `NetworkManager` shows for the connection the backend makes.
    pub const PROFILE_NAME: &'static str = PROFILE_NAME;

    /// The rights the process needs, by the names `polkit` has for them.
    pub const RIGHTS: [&'static str; 3] = RIGHTS;

    /// The first Wi-Fi interface `NetworkManager` has, on the system bus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            setup: Setup {
                bus: None,
                interface: None,
                times: Times::DEFAULT,
            },
            shared: Arc::new(Shared {
                jobs: Mutex::new(Jobs::default()),
                running: Mutex::new(false),
                bands: Mutex::new(vec![WifiBand::Band2G4]),
            }),
        }
    }

    /// Uses the Wi-Fi interface called `name`, such as `wlan1`.
    #[must_use]
    pub fn with_interface(mut self, name: impl Into<String>) -> Self {
        self.setup.interface = Some(name.into());
        self
    }

    /// Talks to the `NetworkManager` on the bus at `address` instead of the system bus: a
    /// bus of its own, for tests without a network service.
    #[must_use]
    pub fn on_bus(mut self, address: impl Into<String>) -> Self {
        let address = address.into();
        #[cfg(test)]
        only_a_bus_of_a_test(&address);
        self.setup.bus = Some(address);
        self
    }

    /// Sets how long the backend waits. For tests, which do not wait for a minute.
    #[cfg(test)]
    fn with_times(mut self, times: Times) -> Self {
        self.setup.times = times;
        self
    }

    /// Hands `job` to the worker, which is started when it is first needed. `false` when
    /// there is no worker to be had.
    fn submit(&self, job: Job) -> bool {
        let mut running = lock(&self.shared.running);
        if !*running {
            let worker = Worker {
                setup: self.setup.clone(),
                shared: Arc::clone(&self.shared),
                connection: None,
                previous: None,
                told_supplicant: false,
            };
            match SharedRuntime::current() {
                Ok(runtime) => {
                    runtime.spawn("matter-rs-host-wifi", worker.run()).detach();
                    *running = true;
                }
                Err(error) => {
                    log::warn!("cannot run the task that sets up the Wi-Fi of the host: {error}");
                    return false;
                }
            }
        }
        drop(running);
        self.shared.push(job);
        true
    }

    /// Asks the worker for something. `failed` is the answer when there is no worker.
    fn ask<T: Send + 'static>(
        &self,
        failed: T,
        job: impl FnOnce(Arc<Slot<T>>) -> Job,
    ) -> Asked<'_, T> {
        let slot = Slot::new();
        Asked {
            backend: self,
            job: Some(job(Arc::clone(&slot))),
            slot,
            failed: Some(failed),
            done: false,
            take_back: false,
        }
    }
}

impl Drop for NetworkManagerWifi {
    /// The worker ends once it has done what was asked.
    fn drop(&mut self) {
        let mut jobs = lock(&self.shared.jobs);
        jobs.ended = true;
        let waiter = jobs.waiter.take();
        drop(jobs);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }
}

/// A call that waits for the worker. The worker does what was asked whether or not this
/// is waited for, once it was polled.
struct Asked<'a, T> {
    backend: &'a NetworkManagerWifi,
    slot: Arc<Slot<T>>,
    /// The job, until it is handed to the worker.
    job: Option<Job>,
    failed: Option<T>,
    /// Whether the caller has its answer.
    done: bool,
    /// Whether a call that is given up is taken back.
    take_back: bool,
}

impl<T> Asked<'_, T> {
    fn taken_back_when_given_up(mut self) -> Self {
        self.take_back = true;
        self
    }
}

// Nothing in it is pinned: the answer is moved out of the slot.
impl<T> Unpin for Asked<'_, T> {}

impl<T> Future for Asked<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let asked = &mut *self;
        if let Some(job) = asked.job.take()
            && !asked.backend.submit(job)
        {
            asked.done = true;
            if let Some(failed) = asked.failed.take() {
                return Poll::Ready(failed);
            }
        }
        let mut state = lock(&asked.slot.state);
        if let Some(answer) = state.0.take() {
            drop(state);
            asked.done = true;
            return Poll::Ready(answer);
        }
        state.1 = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for Asked<'_, T> {
    /// A call nobody waits for any more: the worker is told, and a join is taken back
    /// whether the worker was still at it or had just answered.
    fn drop(&mut self) {
        if self.done || self.job.is_some() {
            return;
        }
        self.slot.given_up.store(true, Ordering::SeqCst);
        if self.take_back {
            self.backend.shared.push(Job::Revert(Slot::new()));
        }
    }
}

impl HostWifi for NetworkManagerWifi {
    fn name(&self) -> &'static str {
        "network-manager"
    }

    fn limits(&self) -> WifiLimits {
        self.setup.times.limits(lock(&self.shared.bands).clone())
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), Job::Probe))
    }

    fn missing_rights(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(self.ask(Vec::new(), Job::Rights))
    }

    fn scan(&self, ssid: Option<Vec<u8>>) -> BoxFuture<'_, Result<Vec<WifiNetwork>, WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), |slot| Job::Scan(ssid, slot)))
    }

    fn connect(&self, credentials: WifiCredentials) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(
            self.ask(Err(WifiFault::Failed), |slot| {
                Job::Connect(credentials, slot)
            })
            .taken_back_when_given_up(),
        )
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), Job::Commit))
    }

    fn revert(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), Job::Revert))
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), Job::Forget))
    }

    fn joined(&self) -> BoxFuture<'_, Result<Option<JoinedWifi>, WifiFault>> {
        Box::pin(self.ask(Err(WifiFault::Failed), Job::Joined))
    }
}

/// In the tests of this crate a bus is a socket a test made in the temporary directory,
/// and nothing else.
#[cfg(test)]
fn only_a_bus_of_a_test(address: &str) {
    let own = format!("unix:path={}/mrs-nm-", std::env::temp_dir().display());
    assert!(
        address.starts_with(&own),
        "a test names a bus that is not its own"
    );
}

/// The system bus.
#[cfg(not(test))]
async fn system_bus() -> zbus::Result<Connection> {
    Connection::system().await
}

/// The tests of this crate have no way to the system bus: the network service of the
/// machine they run on is somebody's network. A backend that was given no bus of a test
/// finds no service.
#[cfg(test)]
#[allow(clippy::unused_async)]
async fn system_bus() -> zbus::Result<Connection> {
    Err(zbus::Error::Failure(String::from(
        "org.freedesktop.DBus.Error.ServiceUnknown: tests do not use the system bus",
    )))
}

/// The task that does what the backend is asked for, one call after the other.
struct Worker {
    setup: Setup,
    shared: Arc<Shared>,
    connection: Option<Connection>,
    /// The profile the Wi-Fi device was on before the trial, which taking the trial back
    /// activates again.
    previous: Option<OwnedObjectPath>,
    /// Whether it was said that the host is run by `wpa_supplicant` alone.
    told_supplicant: bool,
}

impl Worker {
    async fn run(mut self) {
        while let Some(job) = self.shared.next().await {
            match job {
                Job::Probe(slot) => slot.answer(self.probe().await),
                Job::Rights(slot) => slot.answer(self.missing_rights().await),
                Job::Scan(ssid, slot) => slot.answer(self.scan(ssid.as_deref()).await),
                Job::Connect(credentials, slot) => {
                    let joined = self.connect(&credentials, &slot).await;
                    drop(credentials);
                    slot.answer(joined);
                }
                Job::Commit(slot) => slot.answer(self.commit().await),
                Job::Revert(slot) => slot.answer(self.revert().await),
                Job::Forget(slot) => slot.answer(self.forget().await),
                Job::Joined(slot) => slot.answer(self.joined().await),
            }
        }
        *lock(&self.shared.running) = false;
    }

    /// `NetworkManager` on the bus; the connection is made when it is first needed and
    /// again when the bus closed it.
    async fn nm(&mut self) -> Result<Nm, WifiFault> {
        if let Some(connection) = &self.connection
            && !connection.is_closed()
        {
            return Ok(Nm {
                connection: connection.clone(),
                times: self.setup.times,
            });
        }
        let connecting = async {
            match &self.setup.bus {
                None => system_bus().await,
                Some(address) => {
                    zbus::connection::Builder::address(address.as_str())
                        .build()
                        .await
                }
            }
        };
        let connection = within(self.setup.times.call, connecting)
            .await
            .ok_or(WifiFault::ServiceUnreachable)?
            .map_err(|error| {
                log::debug!(
                    "no connection to the bus of the network service: {}",
                    error_name(&error)
                );
                WifiFault::ServiceUnreachable
            })?;
        self.connection = Some(connection.clone());
        Ok(Nm {
            connection,
            times: self.setup.times,
        })
    }

    async fn probe(&mut self) -> Result<(), WifiFault> {
        let nm = self.nm().await?;
        match nm.allowed().await {
            // No `NetworkManager`. A host whose Wi-Fi is run by `wpa_supplicant` alone is
            // one this backend cannot set up, which is another thing than a network
            // service that has not started yet.
            Err(Trouble::Fault(WifiFault::ServiceUnreachable)) => {
                return Err(if nm.has_name(SUPPLICANT).await {
                    if !core::mem::replace(&mut self.told_supplicant, true) {
                        log::warn!(
                            "the Wi-Fi of this host is run by wpa_supplicant without \
                             NetworkManager; this build sets up Wi-Fi through NetworkManager \
                             only"
                        );
                    }
                    WifiFault::NotSupported
                } else {
                    WifiFault::ServiceUnreachable
                });
            }
            other => other?,
        }
        let device = nm.device(self.setup.interface.as_deref()).await?;
        nm.radio_on().await?;
        if let Ok(bands) = nm.bands(&device).await {
            *lock(&self.shared.bands) = bands;
        }
        Ok(())
    }

    async fn missing_rights(&mut self) -> Vec<String> {
        match self.nm().await {
            Ok(nm) => nm.missing_rights().await.unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn scan(&mut self, ssid: Option<&[u8]>) -> Result<Vec<WifiNetwork>, WifiFault> {
        let nm = self.nm().await?;
        let device = nm.device(self.setup.interface.as_deref()).await?;
        nm.radio_on().await?;
        nm.look_around(&device, ssid).await;
        let mut found: Vec<WifiNetwork> = nm
            .access_points(&device)
            .await?
            .iter()
            .filter(|point| ssid.is_none_or(|ssid| point.ssid == ssid))
            .map(AccessPoint::network)
            .collect();
        found.sort_by_key(|network| core::cmp::Reverse(network.rssi));
        Ok(found)
    }

    async fn connect(
        &mut self,
        credentials: &WifiCredentials,
        slot: &Slot<Result<(), WifiFault>>,
    ) -> Result<(), WifiFault> {
        if slot.given_up() {
            return Err(WifiFault::Failed);
        }
        if let Err(wrong) = credentials.check() {
            log::debug!("the Wi-Fi a commissioner named cannot be joined: {wrong}");
            return Err(WifiFault::Failed);
        }
        let end = Instant::now() + self.setup.times.join;
        let nm = self.nm().await?;
        nm.allowed().await?;
        let device = nm.device(self.setup.interface.as_deref()).await?;
        nm.radio_on().await?;

        // An earlier trial goes first. What the device was on before it stays what a
        // trial is taken back to.
        let own = nm.own().await?;
        if own.iter().all(|profile| profile.saved) {
            self.previous = nm.profile_on(&device).await?;
        }
        for trial in own.iter().filter(|profile| !profile.saved) {
            nm.delete(&trial.path).await?;
        }

        let joined = self.join(&nm, &device, credentials, slot, end).await;
        if joined.is_err()
            && let Err(fault) = self.take_back(&nm, &device).await
        {
            log::warn!(
                "a Wi-Fi connection on trial could not be taken back ({}); it is taken \
                 back when the service next starts",
                fault.name()
            );
        }
        joined
    }

    /// Adds the trial and activates it. Whatever it returns, the caller takes back what is
    /// left when it is an error.
    async fn join(
        &self,
        nm: &Nm,
        device: &OwnedObjectPath,
        credentials: &WifiCredentials,
        slot: &Slot<Result<(), WifiFault>>,
        end: Instant,
    ) -> Result<(), WifiFault> {
        let ssid = &credentials.ssid[..];
        let of_network = |points: Vec<AccessPoint>| -> Vec<AccessPoint> {
            points
                .into_iter()
                .filter(|point| point.ssid == ssid)
                .collect()
        };
        let mut points = of_network(nm.access_points(device).await?);
        // A network that is not listed may hide its name, or the last scan is old.
        let hidden = points.is_empty();
        if hidden {
            nm.look_around(device, Some(ssid)).await;
            points = of_network(nm.access_points(device).await?);
        }
        if points.is_empty() {
            return Err(WifiFault::NetworkNotFound);
        }
        let key = key_for(&points, credentials.password.expose())?;

        // The slot of the trial: the one the committed profile is not in.
        let own = nm.own().await?;
        let uuid = match SLOTS
            .iter()
            .find(|uuid| own.iter().all(|profile| profile.uuid != **uuid))
        {
            Some(uuid) => *uuid,
            None => {
                // Both are taken, which a commit that was interrupted leaves: the one the
                // device is not on makes room.
                let on = nm.profile_on(device).await?;
                let spare = own
                    .iter()
                    .rev()
                    .find(|profile| Some(&profile.path) != on.as_ref())
                    .ok_or(WifiFault::Failed)?;
                nm.delete(&spare.path).await?;
                spare.uuid
            }
        };
        let interface = nm.text(device.as_str(), DEVICE, "Interface").await?;
        let owner = nm.owner().await?;
        let states = nm.states(device, &owner).await?;
        if slot.given_up() {
            return Err(WifiFault::Failed);
        }

        let secured = !matches!(key, Key::Open);
        let profile = nm.add(uuid, &interface, ssid, hidden, key).await?;
        if slot.given_up() {
            return Err(WifiFault::Failed);
        }
        let active = nm.activate(&profile, device).await?;
        let joined = self
            .wait_for_join(nm, device, &profile, &active, states, slot, end)
            .await;
        // `NetworkManager` says "network not found" of a password that WPA3 refuses. A
        // network that is still in range was found: what it refused is the password.
        if joined == Err(WifiFault::NetworkNotFound)
            && secured
            && nm
                .access_points(device)
                .await
                .is_ok_and(|points| points.iter().any(|point| point.ssid == ssid))
        {
            return Err(WifiFault::AuthFailed);
        }
        joined
    }

    /// Waits until the device is on `profile`, or says why it is not.
    #[allow(clippy::too_many_arguments)]
    async fn wait_for_join(
        &self,
        nm: &Nm,
        device: &OwnedObjectPath,
        profile: &OwnedObjectPath,
        active: &OwnedObjectPath,
        mut states: MessageStream,
        slot: &Slot<Result<(), WifiFault>>,
        end: Instant,
    ) -> Result<(), WifiFault> {
        loop {
            if slot.given_up() {
                return Err(WifiFault::Failed);
            }
            if Instant::now() >= end {
                return Err(WifiFault::TimedOut);
            }
            let heard = or(async { Some(states.next().await) }, async {
                Timer::after(self.setup.times.look).await;
                None
            })
            .await;
            match heard {
                Some(Some(Ok(signal))) => {
                    let Ok((new, _old, reason)) = signal.body().deserialize::<(u32, u32, u32)>()
                    else {
                        continue;
                    };
                    // The device also tells the end of what it was on before, and of what
                    // the host tried by itself in between: a bad state counts only once
                    // this activation is over.
                    match new {
                        STATE_ACTIVATED if nm.is_on(device, profile).await? => return Ok(()),
                        STATE_FAILED if !nm.is_under_way(active).await? => {
                            return Err(why(&mut states, Some(reason)).await);
                        }
                        0..=STATE_DISCONNECTED if !nm.is_under_way(active).await? => {
                            return Err(why(&mut states, None).await);
                        }
                        _ => {}
                    }
                }
                // The bus is gone.
                Some(_) => return Err(WifiFault::ServiceUnreachable),
                // Nothing was heard for a while: the activation is looked at itself.
                None => {
                    if !nm.is_under_way(active).await? {
                        return Err(why(&mut states, None).await);
                    }
                    if nm.is_on(device, profile).await? {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Deletes the trial and puts the device back on what it was on before.
    async fn take_back(&mut self, nm: &Nm, device: &OwnedObjectPath) -> Result<(), WifiFault> {
        let own = nm.own().await?;
        let mut deleted = false;
        for trial in own.iter().filter(|profile| !profile.saved) {
            nm.delete(&trial.path).await?;
            deleted = true;
        }
        let Some(previous) = self.previous.take() else {
            return Ok(());
        };
        // Without a trial that was deleted, the device may never have left it.
        let on = nm.profile_on(device).await.ok().flatten();
        if deleted || on.as_ref() != Some(&previous) {
            // A profile that is gone by now is nothing to go back to.
            let _ = nm.activate(&previous, device).await;
        }
        Ok(())
    }

    async fn commit(&mut self) -> Result<(), WifiFault> {
        let nm = self.nm().await?;
        let own = nm.own().await?;
        let Some(trial) = own.iter().find(|profile| !profile.saved) else {
            return Ok(());
        };
        nm.save(&trial.path).await?;
        self.previous = None;
        for replaced in own.iter().filter(|profile| profile.saved) {
            if let Err(trouble) = nm.delete(&replaced.path).await {
                log::warn!(
                    "the Wi-Fi connection that was replaced could not be removed ({})",
                    WifiFault::from(trouble).name()
                );
            }
        }
        Ok(())
    }

    async fn revert(&mut self) -> Result<(), WifiFault> {
        let nm = self.nm().await?;
        let own = nm.own().await?;
        if own.iter().all(|profile| profile.saved) {
            self.previous = None;
            return Ok(());
        }
        let device = nm.device(self.setup.interface.as_deref()).await?;
        self.take_back(&nm, &device).await
    }

    async fn forget(&mut self) -> Result<(), WifiFault> {
        let nm = self.nm().await?;
        self.previous = None;
        for profile in nm.own().await? {
            nm.delete(&profile.path).await?;
        }
        Ok(())
    }

    async fn joined(&mut self) -> Result<Option<JoinedWifi>, WifiFault> {
        let nm = self.nm().await?;
        let device = nm.device(self.setup.interface.as_deref()).await?;
        if nm.number(device.as_str(), DEVICE, "State").await? != STATE_ACTIVATED {
            return Ok(None);
        }
        let Some(on) = nm.profile_on(&device).await? else {
            return Ok(None);
        };
        Ok(nm
            .own()
            .await?
            .into_iter()
            .find(|profile| profile.path == on)
            .map(|profile| JoinedWifi {
                ssid: profile.ssid,
                trial: !profile.saved,
            }))
    }
}

/// Why an activation that is over failed: the reason of the last failure the device told,
/// `heard` when it told none after that.
///
/// The look at the activation that found it over was answered after the device told its
/// failure, and answers and signals arrive in the order they were sent: what the device
/// said is in the stream by now, and nothing is waited for.
async fn why(states: &mut MessageStream, heard: Option<u32>) -> WifiFault {
    let mut reason = heard;
    while let Some(Some(Ok(signal))) = futures_lite::future::poll_once(states.next()).await {
        if let Ok((STATE_FAILED, _old, told)) = signal.body().deserialize::<(u32, u32, u32)>() {
            reason = Some(told);
        }
    }
    reason.map_or(WifiFault::Failed, reason_fault)
}

/// `future`, or `None` when it takes longer than `time`.
async fn within<T>(time: Duration, future: impl Future<Output = T>) -> Option<T> {
    or(async { Some(future.await) }, async {
        Timer::after(time).await;
        None
    })
    .await
}

/// Calls a method of `NetworkManager` and waits for the answer, for as long as a call may
/// take.
macro_rules! call {
    ($nm:expr, $path:expr, $interface:expr, $member:expr, $body:expr) => {
        $nm.answered(
            $member,
            $nm.connection
                .call_method(Some(NM), $path, Some($interface), $member, $body),
        )
        .await
    };
}

/// The body of an answer as `$kind`.
macro_rules! read {
    ($answer:expr, $kind:ty) => {
        $answer
            .body()
            .deserialize::<$kind>()
            .map_err(|_| Trouble::Fault(WifiFault::Failed))
    };
}

type Properties = HashMap<String, OwnedVariant>;

/// `NetworkManager` on a connection to its bus.
struct Nm {
    connection: Connection,
    times: Times,
}

impl Nm {
    async fn answered(
        &self,
        member: &str,
        call: impl Future<Output = zbus::Result<Message>>,
    ) -> Result<Message, Trouble> {
        match within(self.times.call, call).await {
            Some(Ok(answer)) => Ok(answer),
            Some(Err(error)) => {
                let trouble = trouble_of(&error);
                if trouble != Trouble::Gone {
                    log::debug!(
                        "the network service refused {member}: {}",
                        error_name(&error)
                    );
                }
                Err(trouble)
            }
            None => {
                log::debug!("the network service did not answer {member}");
                Err(Trouble::Fault(WifiFault::ServiceUnreachable))
            }
        }
    }

    async fn property(
        &self,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Result<OwnedVariant, Trouble> {
        let answer = call!(self, path, PROPERTIES, "Get", &(interface, name))?;
        read!(answer, OwnedVariant)
    }

    async fn number(&self, path: &str, interface: &str, name: &str) -> Result<u32, Trouble> {
        let value = self.property(path, interface, name).await?;
        u32::try_from(value).map_err(|_| Trouble::Fault(WifiFault::Failed))
    }

    async fn text(&self, path: &str, interface: &str, name: &str) -> Result<String, Trouble> {
        let value = self.property(path, interface, name).await?;
        String::try_from(value).map_err(|_| Trouble::Fault(WifiFault::Failed))
    }

    /// The rights the process lacks. A right `NetworkManager` does not list is one its
    /// version does not ask for.
    async fn missing_rights(&self) -> Result<Vec<String>, Trouble> {
        let answer = call!(self, NM_PATH, NM, "GetPermissions", &())?;
        let permissions = read!(answer, HashMap<String, String>)?;
        Ok(RIGHTS
            .iter()
            .filter(|right| {
                permissions
                    .get(**right)
                    .is_some_and(|granted| granted != "yes")
            })
            .map(|right| String::from(*right))
            .collect())
    }

    async fn allowed(&self) -> Result<(), Trouble> {
        if self.missing_rights().await?.is_empty() {
            Ok(())
        } else {
            Err(Trouble::Fault(WifiFault::AccessDenied))
        }
    }

    async fn radio_on(&self) -> Result<(), Trouble> {
        let enabled = self.property(NM_PATH, NM, "WirelessEnabled").await?;
        if bool::try_from(enabled).unwrap_or(true) {
            Ok(())
        } else {
            Err(Trouble::Fault(WifiFault::RadioOff))
        }
    }

    /// The Wi-Fi device: the one whose interface is `named`, or the first.
    async fn device(&self, named: Option<&str>) -> Result<OwnedObjectPath, Trouble> {
        let answer = call!(self, NM_PATH, NM, "GetDevices", &())?;
        for device in read!(answer, Vec<OwnedObjectPath>)? {
            match self.number(device.as_str(), DEVICE, "DeviceType").await {
                Ok(DEVICE_TYPE_WIFI) => {}
                Ok(_) | Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            }
            if let Some(named) = named
                && self.text(device.as_str(), DEVICE, "Interface").await? != named
            {
                continue;
            }
            return Ok(device);
        }
        Err(Trouble::Fault(WifiFault::NoInterface))
    }

    async fn bands(&self, device: &OwnedObjectPath) -> Result<Vec<WifiBand>, Trouble> {
        let capabilities = self
            .number(device.as_str(), WIRELESS, "WirelessCapabilities")
            .await?;
        let mut bands = Vec::new();
        if capabilities & CAP_FREQ_VALID != 0 {
            for (flag, band) in [
                (CAP_FREQ_2GHZ, WifiBand::Band2G4),
                (CAP_FREQ_5GHZ, WifiBand::Band5G),
                (CAP_FREQ_6GHZ, WifiBand::Band6G),
            ] {
                if capabilities & flag != 0 {
                    bands.push(band);
                }
            }
        }
        if bands.is_empty() {
            bands.push(WifiBand::Band2G4);
        }
        Ok(bands)
    }

    async fn last_scan(&self, device: &OwnedObjectPath) -> Option<i64> {
        let value = self
            .property(device.as_str(), WIRELESS, "LastScan")
            .await
            .ok()?;
        i64::try_from(value).ok()
    }

    /// Has the device scan, for the network `ssid` or for all, and waits until it has.
    ///
    /// `NetworkManager` refuses a scan while the device is not ready for one (its radio
    /// was just switched on, or it is joining a network): the request is repeated for a
    /// while, and then what the device knows is what there is.
    ///
    /// It takes a request while a scan is under way and scans again after it, so the
    /// first scan that ends may be one that began before the request and did not look for
    /// `ssid`: when it did not find the network that is looked for, the next one is waited
    /// for as well.
    async fn look_around(&self, device: &OwnedObjectPath, ssid: Option<&[u8]>) {
        let pause = self.times.look.min(Duration::from_millis(200));
        let mut end = Instant::now() + self.times.scan;
        let refused_until = Instant::now() + self.times.scan / 2;
        let mut before = self.last_scan(device).await;
        loop {
            let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
            if let Some(ssid) = ssid {
                options.insert("ssids", Variant::from(vec![ssid.to_vec()]));
            }
            match call!(self, device.as_str(), WIRELESS, "RequestScan", &(options,)) {
                Ok(_) => break,
                // `Device.NotAllowed`, which is what a device that is not ready says.
                Err(Trouble::Fault(WifiFault::Failed)) if Instant::now() < refused_until => {
                    Timer::after(pause * 5).await;
                }
                Err(_) => return,
            }
        }
        let mut ended = 0;
        while Instant::now() < end {
            Timer::after(pause).await;
            let last = self.last_scan(device).await;
            if last == before {
                continue;
            }
            before = last;
            ended += 1;
            let Some(ssid) = ssid else {
                return;
            };
            if ended == 2 {
                return;
            }
            let found = self
                .access_points(device)
                .await
                .is_ok_and(|points| points.iter().any(|point| point.ssid == ssid));
            if found {
                return;
            }
            end = end.min(Instant::now() + self.times.scan / 2);
        }
    }

    /// The access points the device knows, those that hide their name left out.
    async fn access_points(&self, device: &OwnedObjectPath) -> Result<Vec<AccessPoint>, Trouble> {
        let answer = call!(self, device.as_str(), WIRELESS, "GetAllAccessPoints", &())?;
        let mut points = Vec::new();
        for path in read!(answer, Vec<OwnedObjectPath>)? {
            let answer = match call!(self, path.as_str(), PROPERTIES, "GetAll", &(ACCESS_POINT,)) {
                Ok(answer) => answer,
                // Out of range since it was listed.
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let Ok(mut properties) = read!(answer, Properties) else {
                continue;
            };
            let mut number = |name: &str| {
                properties
                    .remove(name)
                    .and_then(|value| u32::try_from(value).ok())
                    .unwrap_or(0)
            };
            let (flags, wpa, rsn, frequency) = (
                number("Flags"),
                number("WpaFlags"),
                number("RsnFlags"),
                number("Frequency"),
            );
            let Some(ssid) = properties
                .remove("Ssid")
                .and_then(|value| Vec::<u8>::try_from(value).ok())
                .filter(|ssid| !ssid.is_empty())
            else {
                continue;
            };
            let bssid = properties
                .remove("HwAddress")
                .and_then(|value| String::try_from(value).ok())
                .map_or([0; 6], |text| bssid_of(&text));
            let strength = properties
                .remove("Strength")
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or(0);
            points.push(AccessPoint {
                ssid,
                bssid,
                flags,
                wpa,
                rsn,
                frequency,
                strength,
            });
        }
        Ok(points)
    }

    /// The profiles of the backend `NetworkManager` has.
    async fn own(&self) -> Result<Vec<Own>, Trouble> {
        let mut own = Vec::new();
        for uuid in SLOTS {
            let answer = match call!(
                self,
                SETTINGS_PATH,
                SETTINGS,
                "GetConnectionByUuid",
                &(uuid,)
            ) {
                Ok(answer) => answer,
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let path = read!(answer, OwnedObjectPath)?;
            let unsaved = match self.property(path.as_str(), PROFILE, "Unsaved").await {
                Ok(unsaved) => bool::try_from(unsaved).unwrap_or(false),
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let settings = match call!(self, path.as_str(), PROFILE, "GetSettings", &()) {
                Ok(answer) => read!(answer, HashMap<String, Properties>)?,
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let ssid = settings
                .get("802-11-wireless")
                .and_then(|wireless| wireless.get("ssid"))
                .and_then(|ssid| ssid.try_clone().ok())
                .and_then(|ssid| Vec::<u8>::try_from(ssid).ok())
                .unwrap_or_default();
            own.push(Own {
                uuid,
                path,
                saved: !unsaved,
                ssid,
            });
        }
        Ok(own)
    }

    /// The profile the device is on or is activating.
    async fn profile_on(
        &self,
        device: &OwnedObjectPath,
    ) -> Result<Option<OwnedObjectPath>, Trouble> {
        let active = self
            .property(device.as_str(), DEVICE, "ActiveConnection")
            .await?;
        let Ok(active) = OwnedObjectPath::try_from(active) else {
            return Ok(None);
        };
        if active.as_str() == "/" {
            return Ok(None);
        }
        match self.property(active.as_str(), ACTIVE, "Connection").await {
            Ok(profile) => Ok(OwnedObjectPath::try_from(profile)
                .ok()
                .filter(|profile| profile.as_str() != "/")),
            Err(Trouble::Gone) => Ok(None),
            Err(trouble) => Err(trouble),
        }
    }

    /// Whether the device is on `profile`, with an address.
    async fn is_on(
        &self,
        device: &OwnedObjectPath,
        profile: &OwnedObjectPath,
    ) -> Result<bool, Trouble> {
        Ok(
            self.number(device.as_str(), DEVICE, "State").await? == STATE_ACTIVATED
                && self.profile_on(device).await?.as_ref() == Some(profile),
        )
    }

    /// Whether the activation is still there, on its way or done: `false` once it failed,
    /// was replaced or is gone.
    async fn is_under_way(&self, active: &OwnedObjectPath) -> Result<bool, Trouble> {
        match self.number(active.as_str(), ACTIVE, "State").await {
            Ok(state) => Ok(state <= ACTIVE_ACTIVATED),
            Err(Trouble::Gone) => Ok(false),
            Err(trouble) => Err(trouble),
        }
    }

    /// Whether somebody has the name `name` on the bus.
    async fn has_name(&self, name: &str) -> bool {
        let body = (name,);
        let call =
            self.connection
                .call_method(Some(BUS), BUS_PATH, Some(BUS), "NameHasOwner", &body);
        match self.answered("NameHasOwner", call).await {
            Ok(answer) => answer.body().deserialize::<bool>().unwrap_or(false),
            Err(_) => false,
        }
    }

    /// The name `NetworkManager` has on the bus right now: what its signals come from.
    async fn owner(&self) -> Result<String, Trouble> {
        let call =
            self.connection
                .call_method(Some(BUS), BUS_PATH, Some(BUS), "GetNameOwner", &(NM,));
        let answer = self.answered("GetNameOwner", call).await?;
        read!(answer, String)
    }

    /// What the device says about its state from now on.
    async fn states(
        &self,
        device: &OwnedObjectPath,
        owner: &str,
    ) -> Result<MessageStream, Trouble> {
        let failed = |_| Trouble::Fault(WifiFault::Failed);
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(owner)
            .interface(DEVICE)
            .member("StateChanged")
            .path(device.as_str())
            .build()
            .map_err(failed)?;
        within(
            self.times.call,
            MessageStream::for_match_rule(rule, &self.connection, None),
        )
        .await
        .ok_or(Trouble::Fault(WifiFault::ServiceUnreachable))?
        .map_err(|error| trouble_of(&error))
    }

    /// Adds the profile of a trial: in memory, and not joined by `NetworkManager` itself.
    async fn add(
        &self,
        uuid: &str,
        interface: &str,
        ssid: &[u8],
        hidden: bool,
        key: Key,
    ) -> Result<OwnedObjectPath, Trouble> {
        type Section<'a> = HashMap<&'static str, Variant<'a>>;
        let mut wireless: Section<'_> = HashMap::from([
            ("ssid", Variant::from(ssid.to_vec())),
            ("mode", Variant::from("infrastructure")),
        ]);
        if hidden {
            wireless.insert("hidden", Variant::from(true));
        }
        let mut settings: HashMap<&str, Section<'_>> = HashMap::from([
            (
                "connection",
                HashMap::from([
                    ("id", Variant::from(PROFILE_NAME)),
                    ("uuid", Variant::from(uuid)),
                    ("type", Variant::from("802-11-wireless")),
                    ("interface-name", Variant::from(interface)),
                ]),
            ),
            ("802-11-wireless", wireless),
            ("ipv4", HashMap::from([("method", Variant::from("auto"))])),
            ("ipv6", HashMap::from([("method", Variant::from("auto"))])),
        ]);
        if let Key::Password(management, password) = key {
            settings.insert(
                "802-11-wireless-security",
                HashMap::from([
                    ("key-mgmt", Variant::from(management)),
                    ("psk", Variant::from(password)),
                ]),
            );
        }
        let arguments: Section<'_> = HashMap::new();
        let body = (settings, ADD_ON_TRIAL, arguments);
        let answer = call!(self, SETTINGS_PATH, SETTINGS, "AddConnection2", &body);
        drop(body);
        let (path, _result) = read!(answer?, (OwnedObjectPath, Properties))?;
        Ok(path)
    }

    /// Writes a profile to disk as it is.
    async fn save(&self, profile: &OwnedObjectPath) -> Result<(), Trouble> {
        let settings: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();
        let arguments: HashMap<&str, Variant<'_>> = HashMap::new();
        let body = (settings, UPDATE_TO_DISK, arguments);
        call!(self, profile.as_str(), PROFILE, "Update2", &body).map(drop)
    }

    /// Deletes a profile; one that is gone already is deleted.
    async fn delete(&self, profile: &OwnedObjectPath) -> Result<(), Trouble> {
        match call!(self, profile.as_str(), PROFILE, "Delete", &()) {
            Ok(_) | Err(Trouble::Gone) => Ok(()),
            Err(trouble) => Err(trouble),
        }
    }

    /// Has the device join with `profile`; the answer is the activation.
    async fn activate(
        &self,
        profile: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<OwnedObjectPath, Trouble> {
        let nothing =
            OwnedObjectPath::try_from("/").map_err(|_| Trouble::Fault(WifiFault::Failed))?;
        let body = (profile, device, &nothing);
        let answer = call!(self, NM_PATH, NM, "ActivateConnection", &body)?;
        read!(answer, OwnedObjectPath)
    }
}
