//! The Wi-Fi of a host whose Wi-Fi is run by `wpa_supplicant` without `NetworkManager`,
//! over the D-Bus interface of `wpa_supplicant`
//! (<https://w1.fi/wpa_supplicant/devel/dbus.html>).
//!
//! `wpa_supplicant` joins networks and nothing else: the address on a network comes from
//! whatever the host runs for that on the interface (`systemd-networkd`, `dhcpcd`,
//! `ifupdown`). This backend adds its network to the ones `wpa_supplicant` knows, waits
//! until the interface is on it and has an address, and names it "no address" when none
//! comes.
//!
//! **Its own networks are recognised by a mark.** A network of the backend carries the
//! `id_str` `matter-rs-wifi` ([`MARK`]). A network without it is never removed, and nothing
//! of any network is ever changed: the backend adds and removes networks of its own and
//! sets no property of anything. In particular it does not select its network
//! (`SelectNetwork` disables every other one, and a later `SaveConfig` would write that
//! down): the network is added enabled, with a priority above the ones that are there, and
//! `wpa_supplicant` picks it after the next scan like any network it knows.
//!
//! **A trial is a network in memory, with a marker beside it.** What is added lives in the
//! memory of `wpa_supplicant` until its configuration is saved. While a network is on
//! trial, a second entry stands beside it that names no network and only carries an
//! `id_str` ([`TRIAL`], followed by the numbers of the networks of the backend that were
//! committed before): the networks of the backend that it does not list are trials, also
//! for a service that starts later. `wpa_supplicant` does not write an entry without a
//! network and a password to its file, so the marker never reaches the disk, whoever
//! saves. The marker is added before the network: a join that is interrupted between the
//! two leaves a marker and no network, never a network that looks committed.
//!
//! **A commit saves the configuration.** The marker is removed and `SaveConfig` writes
//! the running configuration to the file `wpa_supplicant` was started with; when that
//! fails the marker is put back and the trial is a trial as before. The network committed
//! before is removed after that, and the file saved again. `SaveConfig` writes everything
//! `wpa_supplicant` has in memory, as it does for every program that asks for it: what
//! this backend did to that memory is its own networks and nothing else, and what somebody
//! else changed there without saving is written with it. `wpa_supplicant` writes the file
//! in its own words (comments are lost), which is what `update_config=1` allows it to.
//!
//! **What cannot be supported is refused before anything is changed**, each as
//! [`WifiFault::NotSupported`] with a line in the log that says which it is:
//! `wpa_supplicant` runs without its D-Bus interface (control socket only); the Wi-Fi is
//! run by `iwd` or `ConnMan`; the interface has no configuration file, as when another
//! program made it; the file does not say `update_config=1`, so a commit could not be
//! kept. An interface `wpa_supplicant` does not know is [`WifiFault::NoInterface`].
//!
//! **What is logged.** The D-Bus error names of what `wpa_supplicant` refuses, at the
//! level `debug`, never the text that comes with them, and neither the name of a network
//! nor anything of a password. The password goes to `wpa_supplicant` once, with the
//! network, and `wpa_supplicant` does not give it back: the properties of a network it
//! shows leave the password out.
//!
//! **What the real service does**, seen on `wpa_supplicant` 2.10 with simulated radios
//! (`examples/host_wifi_lab.rs` runs the contract suite against it):
//!
//! - A network is added disabled unless the call says `disabled = 0`.
//! - A password WPA2 refuses shows as a four-way handshake that ends without the
//!   interface being on the network; one WPA3 refuses as an authentication that ends with
//!   a status code. `wpa_supplicant` tries again by itself after ten seconds; the backend
//!   takes the first refusal as the answer.
//! - A request for a scan is refused while a scan is under way; the scan under way serves
//!   as well, unless a hidden network is looked for.
//! - Removing the network the interface is on takes the interface off it, and
//!   `wpa_supplicant` goes on with the other networks it knows.
//! - `SaveConfig` keeps the mode and the owner of the file.
//!
//! Limits: a password that is not UTF-8 is refused as unsupported security, as are WEP and
//! enterprise networks; a password for a network that takes none is refused instead of
//! joining an open network of that name; a radio that is blocked is named and not
//! unblocked; a host on which somebody told `wpa_supplicant` to stay disconnected stays
//! so, and a join there takes too long.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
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

use crate::host_wifi_dbus::{
    self as dbus, Job, Queued, Shared, Slot, Times, band_and_channel, error_name, lock, within,
};

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;

const WPA: &str = "fi.w1.wpa_supplicant1";
const WPA_PATH: &str = "/fi/w1/wpa_supplicant1";
const INTERFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const NETWORK: &str = "fi.w1.wpa_supplicant1.Network";
const BSS: &str = "fi.w1.wpa_supplicant1.BSS";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// The names `iwd` and `ConnMan` have on the bus.
const IWD: &str = "net.connman.iwd";
const CONNMAN: &str = "net.connman";

/// The `id_str` of a network of the backend. A network is its own exactly when it carries
/// this.
const MARK: &str = "matter-rs-wifi";

/// What the `id_str` of the marker of a trial begins with. After it, and a colon, come the
/// numbers of the networks of the backend that are no trial.
const TRIAL: &str = "matter-rs-wifi-trial";

/// What the process needs, as the bus names it: to send to `wpa_supplicant`.
const ACCESS: &str = "fi.w1.wpa_supplicant1";

/// Where `wpa_supplicant` keeps its control sockets.
const CONTROL_SOCKETS: &str = "/run/wpa_supplicant";

/// How long the backend waits for an address once the interface is on the network.
const ADDRESS: Duration = Duration::from_secs(30);

/// IEEE 802.11 reason code 15, "4-way handshake timeout": what a password WPA2 refuses
/// ends in.
const REASON_HANDSHAKE_TIMEOUT: i32 = 15;

/// What went wrong with a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// The object that was asked is not there: a network that was removed, an access
    /// point that is out of range.
    Gone,
    /// `wpa_supplicant` refused, and would not another time: a scan while one is under
    /// way.
    Refused,
    Fault(WifiFault),
}

impl From<Trouble> for WifiFault {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Gone | Trouble::Refused => Self::Failed,
            Trouble::Fault(fault) => fault,
        }
    }
}

impl From<WifiFault> for Trouble {
    fn from(fault: WifiFault) -> Self {
        Self::Fault(fault)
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
    } else if name.contains("AccessDenied") {
        Trouble::Fault(WifiFault::AccessDenied)
    } else if name.contains("InterfaceUnknown") {
        Trouble::Fault(WifiFault::NoInterface)
    } else if name.contains("NetworkUnknown")
        || name.contains("UnknownObject")
        || name.contains("UnknownMethod")
    {
        Trouble::Gone
    } else if name.contains("ScanError") {
        Trouble::Refused
    } else {
        Trouble::Fault(WifiFault::Failed)
    }
}

/// An access point as `wpa_supplicant` shows it.
#[derive(Clone, PartialEq, Eq)]
struct AccessPoint {
    ssid: Vec<u8>,
    bssid: [u8; 6],
    privacy: bool,
    /// The key managements of WPA and of RSN (WPA2 and WPA3) the access point offers.
    wpa: Vec<String>,
    rsn: Vec<String>,
    /// In MHz.
    frequency: u16,
    /// In dBm.
    signal: i16,
    /// How long ago it was last heard, in seconds.
    age: u32,
}

impl AccessPoint {
    fn security(&self) -> WifiSecurity {
        let psk = |list: &[String]| list.iter().any(|name| name.ends_with("psk"));
        let sae = self.rsn.iter().any(|name| name.ends_with("sae"));
        let none = self.wpa.is_empty() && self.rsn.is_empty();
        WifiSecurity {
            open: !self.privacy && none,
            wep: self.privacy && none,
            wpa: psk(&self.wpa),
            wpa2: psk(&self.rsn) || self.rsn.iter().any(|name| name == "wpa-psk-sha256"),
            wpa3: sae,
        }
    }

    fn network(&self) -> WifiNetwork {
        let (band, channel) = band_and_channel(u32::from(self.frequency));
        WifiNetwork {
            ssid: self.ssid.clone(),
            bssid: self.bssid,
            security: self.security(),
            band,
            channel,
            rssi: i8::try_from(self.signal.clamp(-128, 0)).unwrap_or(i8::MIN),
        }
    }
}

/// How a network is joined.
#[derive(PartialEq, Eq)]
enum Key {
    Open,
    /// The key managements of `wpa_supplicant` (`WPA-PSK`, `SAE` or both) and the password.
    Password(&'static str, Secret),
}

/// A password as `wpa_supplicant` takes it.
#[derive(PartialEq, Eq)]
enum Secret {
    /// A passphrase of 8 to 63 characters.
    Phrase(String),
    /// A key of 32 bytes, which a commissioner hands over as 64 hexadecimal digits.
    Raw(Vec<u8>),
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
    let psk = any(|security| security.wpa || security.wpa2);
    let sae = any(|security| security.wpa3);
    if password.len() == 64 {
        // A key, not a passphrase: WPA and WPA2 take it, WPA3 does not.
        let digits = core::str::from_utf8(password).map_err(|_| WifiFault::UnsupportedSecurity)?;
        let raw: Option<Vec<u8>> = (0..32)
            .map(|at| u8::from_str_radix(digits.get(at * 2..at * 2 + 2)?, 16).ok())
            .collect();
        return match raw {
            Some(raw) if psk => Ok(Key::Password("WPA-PSK", Secret::Raw(raw))),
            _ => Err(WifiFault::UnsupportedSecurity),
        };
    }
    let management = match (psk, sae) {
        (true, true) => "WPA-PSK SAE",
        (true, false) => "WPA-PSK",
        (false, true) => "SAE",
        (false, false) => return Err(WifiFault::UnsupportedSecurity),
    };
    match String::from_utf8(password.to_vec()) {
        // Between its quotes `wpa_supplicant` takes everything but the end of a line.
        Ok(phrase) if !phrase.contains(['\n', '\r', '\0']) => {
            Ok(Key::Password(management, Secret::Phrase(phrase)))
        }
        _ => Err(WifiFault::UnsupportedSecurity),
    }
}

/// What a network `wpa_supplicant` knows is to the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    /// Somebody else's.
    Foreign,
    /// A network of the backend.
    Own,
    /// The marker of a trial, with the numbers of the networks that are no trial.
    Marker(Vec<u32>),
}

/// What an `id_str` says.
fn mark_of(id_str: &str) -> Mark {
    if id_str == MARK {
        return Mark::Own;
    }
    match id_str.strip_prefix(TRIAL) {
        Some("") => Mark::Marker(Vec::new()),
        Some(rest) => match rest.strip_prefix(':') {
            Some(list) => Mark::Marker(
                list.split(',')
                    .filter_map(|number| number.parse().ok())
                    .collect(),
            ),
            None => Mark::Foreign,
        },
        None => Mark::Foreign,
    }
}

/// The `id_str` of the marker of a trial beside the committed networks `committed`.
fn marker_for(committed: &[u32]) -> String {
    let list: Vec<String> = committed.iter().map(u32::to_string).collect();
    format!("{TRIAL}:{}", list.join(","))
}

/// A text property of a network without the quotes `wpa_supplicant` puts around it.
fn unquoted(text: &str) -> &str {
    text.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
}

/// The name of a network as `wpa_supplicant` shows it: between quotes, or as hexadecimal
/// digits when it is not printable.
fn ssid_of(text: &str) -> Vec<u8> {
    if let Some(quoted) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return quoted.as_bytes().to_vec();
    }
    let digits = text.as_bytes();
    if digits.len().is_multiple_of(2) && digits.iter().all(u8::is_ascii_hexdigit) {
        return digits
            .chunks(2)
            .filter_map(|pair| {
                core::str::from_utf8(pair)
                    .ok()
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            })
            .collect();
    }
    text.as_bytes().to_vec()
}

/// A network `wpa_supplicant` knows, as far as the backend looks at it.
#[derive(Debug, Clone)]
struct Known {
    path: OwnedObjectPath,
    /// The number `wpa_supplicant` gave it: the end of its path.
    id: Option<u32>,
    mark: Mark,
    priority: i32,
    /// The name of the network; kept of the backend's own networks only.
    ssid: Vec<u8>,
}

/// The networks `wpa_supplicant` knows, sorted into what they are to the backend.
struct Sorted {
    known: Vec<Known>,
}

impl Sorted {
    fn markers(&self) -> impl Iterator<Item = &Known> {
        self.known
            .iter()
            .filter(|network| matches!(network.mark, Mark::Marker(_)))
    }

    fn own(&self) -> impl Iterator<Item = &Known> {
        self.known
            .iter()
            .filter(|network| network.mark == Mark::Own)
    }

    /// Whether a network of the backend is a trial: there is a marker, and no marker lists
    /// the network.
    fn is_trial(&self, network: &Known) -> bool {
        let mut any = false;
        for marker in self.markers() {
            any = true;
            if let (Mark::Marker(committed), Some(id)) = (&marker.mark, network.id)
                && committed.contains(&id)
            {
                return false;
            }
        }
        any
    }

    fn trials(&self) -> impl Iterator<Item = &Known> {
        self.own().filter(|network| self.is_trial(network))
    }

    fn committed(&self) -> impl Iterator<Item = &Known> {
        self.own().filter(|network| !self.is_trial(network))
    }

    /// A priority above every network that is there.
    fn priority_above_all(&self) -> i32 {
        self.known
            .iter()
            .map(|network| network.priority)
            .max()
            .unwrap_or(0)
            .max(0)
            .saturating_add(1)
    }
}

/// Says whether the interface of that name has an address on a network.
pub(crate) type Addressed = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Whether the interface `name` has an address that reaches beyond its link: an IPv4
/// address a host does not give itself, or an IPv6 address that is not link-local.
fn has_address(name: &str) -> bool {
    let Ok(all) = if_addrs::get_if_addrs() else {
        return false;
    };
    all.iter()
        .filter(|entry| entry.name == name)
        .any(|entry| match &entry.addr {
            if_addrs::IfAddr::V4(v4) => !v4.ip.is_link_local() && !v4.ip.is_loopback(),
            if_addrs::IfAddr::V6(v6) => {
                !v6.ip.is_loopback() && (v6.ip.segments()[0] & 0xffc0) != 0xfe80
            }
        })
}

/// Where the backend finds `wpa_supplicant`, and what it uses there.
#[derive(Clone)]
struct Setup {
    /// The address of the bus; the system bus when none is given.
    bus: Option<String>,
    /// The name of the Wi-Fi interface, such as `wlan0`; the first one `wpa_supplicant`
    /// has when none is named.
    interface: Option<String>,
    times: Times,
    /// How long an address may take once the interface is on the network.
    address: Duration,
    addressed: Addressed,
    /// The directory of the control sockets of `wpa_supplicant`.
    control_sockets: PathBuf,
}

/// The Wi-Fi of this machine, through `wpa_supplicant`.
pub struct WpaSupplicantWifi {
    setup: Setup,
    shared: Arc<Shared>,
}

impl Default for WpaSupplicantWifi {
    fn default() -> Self {
        Self::new()
    }
}

impl WpaSupplicantWifi {
    /// The `id_str` of the networks the backend makes.
    pub const NETWORK_MARK: &'static str = MARK;

    /// The name on the bus the process must be allowed to send to.
    pub const BUS_NAME: &'static str = WPA;

    /// The first Wi-Fi interface `wpa_supplicant` has, on the system bus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            setup: Setup {
                bus: None,
                interface: None,
                times: Times::DEFAULT,
                address: ADDRESS,
                addressed: Arc::new(has_address),
                control_sockets: PathBuf::from(CONTROL_SOCKETS),
            },
            shared: Shared::new(),
        }
    }

    /// Uses the Wi-Fi interface called `name`, such as `wlan1`.
    #[must_use]
    pub fn with_interface(mut self, name: impl Into<String>) -> Self {
        self.setup.interface = Some(name.into());
        self
    }

    /// Talks to the `wpa_supplicant` on the bus at `address` instead of the system bus: a
    /// bus of its own, for tests without a network service.
    #[must_use]
    pub fn on_bus(mut self, address: impl Into<String>) -> Self {
        let address = address.into();
        #[cfg(test)]
        dbus::only_a_bus_of_a_test(&address);
        self.setup.bus = Some(address);
        self
    }

    /// Sets how long the backend waits, and who says whether the interface has an address
    /// and where the control sockets are. For tests, which have no interface.
    #[cfg(test)]
    fn on_a_host_of_a_test(
        mut self,
        times: Times,
        address: Duration,
        addressed: Addressed,
        control_sockets: PathBuf,
    ) -> Self {
        self.setup.times = times;
        self.setup.address = address;
        self.setup.addressed = addressed;
        self.setup.control_sockets = control_sockets;
        self
    }

    /// Whether `wpa_supplicant` is there and has the Wi-Fi interface: `Ok(false)` when it
    /// has none, or not the one that was named.
    #[cfg_attr(not(feature = "host-wifi-nm"), allow(dead_code))]
    pub(crate) fn runs(&self) -> BoxFuture<'_, Result<bool, WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Runs))
    }
}

impl Drop for WpaSupplicantWifi {
    /// The worker ends once it has done what was asked.
    fn drop(&mut self) {
        dbus::end(&self.shared);
    }
}

impl Queued for WpaSupplicantWifi {
    fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    fn worker(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let worker = Worker {
            setup: self.setup.clone(),
            shared: Arc::clone(&self.shared),
            connection: None,
            told: None,
        };
        Box::pin(worker.run())
    }
}

impl HostWifi for WpaSupplicantWifi {
    fn name(&self) -> &'static str {
        "wpa-supplicant"
    }

    fn limits(&self) -> WifiLimits {
        self.setup.times.limits(lock(&self.shared.bands).clone())
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Probe))
    }

    fn missing_rights(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(dbus::ask(self, Vec::new(), Job::Rights))
    }

    fn scan(&self, ssid: Option<Vec<u8>>) -> BoxFuture<'_, Result<Vec<WifiNetwork>, WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), |slot| {
            Job::Scan(ssid, slot)
        }))
    }

    fn connect(&self, credentials: WifiCredentials) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(
            dbus::ask(self, Err(WifiFault::Failed), |slot| {
                Job::Connect(credentials, slot)
            })
            .taken_back_when_given_up(),
        )
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Commit))
    }

    fn revert(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Revert))
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Forget))
    }

    fn joined(&self) -> BoxFuture<'_, Result<Option<JoinedWifi>, WifiFault>> {
        Box::pin(dbus::ask(self, Err(WifiFault::Failed), Job::Joined))
    }
}

/// The Wi-Fi interface as `wpa_supplicant` has it.
struct Interface {
    path: OwnedObjectPath,
    /// Its name in the system, such as `wlan0`.
    name: String,
}

/// The task that does what the backend is asked for, one call after the other.
struct Worker {
    setup: Setup,
    shared: Arc<Shared>,
    connection: Option<Connection>,
    /// What was last said about a host this backend cannot set up, so that it is said
    /// once.
    told: Option<&'static str>,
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
                Job::Runs(slot) => slot.answer(self.runs().await),
            }
        }
    }

    /// `wpa_supplicant` on the bus; the connection is made when it is first needed and
    /// again when the bus closed it.
    ///
    /// Every call goes to the connection that has the name of `wpa_supplicant` right now,
    /// by the name of that connection, never to the name itself: the bus starts a
    /// `wpa_supplicant` for whoever calls the name while nobody has it, and that one would
    /// have no interface and would keep the one that has from taking the name later. A
    /// host on which nobody has the name is left as it is.
    async fn wpa(&mut self) -> Result<Wpa, WifiFault> {
        let connection = match &self.connection {
            Some(connection) if !connection.is_closed() => connection.clone(),
            _ => {
                let connection = dbus::connect(self.setup.bus.as_deref(), self.setup.times.call)
                    .await
                    .ok_or(WifiFault::ServiceUnreachable)?
                    .map_err(|error| {
                        log::debug!(
                            "no connection to the bus of wpa_supplicant: {}",
                            error_name(&error)
                        );
                        WifiFault::ServiceUnreachable
                    })?;
                self.connection = Some(connection.clone());
                connection
            }
        };
        let mut wpa = Wpa {
            connection,
            times: self.setup.times,
            peer: String::new(),
        };
        if wpa.has_name(WPA).await? {
            wpa.peer = wpa.owner().await?;
            return Ok(wpa);
        }
        // No `wpa_supplicant` on the bus. Who runs the Wi-Fi instead says whether that
        // may change.
        Err(if wpa.has_name(IWD).await? {
            self.not_supported("the Wi-Fi is run by iwd")
        } else if wpa.has_name(CONNMAN).await? {
            self.not_supported("the Wi-Fi is run by ConnMan")
        } else if self.setup.control_sockets.exists() {
            self.not_supported(
                "wpa_supplicant runs without its D-Bus interface (it was not started with -u)",
            )
        } else {
            WifiFault::ServiceUnreachable
        })
    }

    /// Says once why this host cannot be set up.
    fn not_supported(&mut self, why: &'static str) -> WifiFault {
        if self.told.replace(why) != Some(why) {
            log::warn!("the Wi-Fi of this host cannot be set up through wpa_supplicant: {why}");
        }
        WifiFault::NotSupported
    }

    /// The Wi-Fi interface: the one that was named, or the first `wpa_supplicant` has.
    async fn interface(&mut self, wpa: &Wpa) -> Result<Interface, WifiFault> {
        let found = match &self.setup.interface {
            Some(name) => wpa.interface_named(name).await,
            None => wpa.first_interface().await,
        };
        let path = found?;
        let name = match &self.setup.interface {
            Some(name) => name.clone(),
            None => wpa.text(path.as_str(), INTERFACE, "Ifname").await?,
        };
        Ok(Interface { path, name })
    }

    /// Whether what is joined here can be kept: the interface has a configuration file
    /// that `wpa_supplicant` may write. Changes nothing.
    async fn can_keep(&mut self, wpa: &Wpa, interface: &Interface) -> Result<(), WifiFault> {
        let file = wpa
            .text(interface.path.as_str(), INTERFACE, "ConfigFile")
            .await?;
        if file.is_empty() {
            return Err(self.not_supported(
                "the interface has no configuration file: another program runs it through \
                 wpa_supplicant",
            ));
        }
        match wpa
            .text(interface.path.as_str(), INTERFACE, "UpdateConfig")
            .await
        {
            Ok(update) if update == "1" => Ok(()),
            Ok(_) => Err(self.not_supported(
                "its configuration file does not say update_config=1, so a network could \
                 not be kept",
            )),
            Err(Trouble::Fault(WifiFault::Failed) | Trouble::Gone) => Err(self.not_supported(
                "this wpa_supplicant does not say whether it may write its configuration file",
            )),
            Err(trouble) => Err(trouble.into()),
        }
    }

    async fn radio_on(wpa: &Wpa, interface: &Interface) -> Result<(), WifiFault> {
        if wpa.state(interface).await? == "interface_disabled" {
            Err(WifiFault::RadioOff)
        } else {
            Ok(())
        }
    }

    async fn probe(&mut self) -> Result<(), WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        self.can_keep(&wpa, &interface).await?;
        Self::radio_on(&wpa, &interface).await?;
        self.told = None;
        Ok(())
    }

    async fn runs(&mut self) -> Result<bool, WifiFault> {
        let wpa = self.wpa().await?;
        match self.interface(&wpa).await {
            Ok(_) => Ok(true),
            Err(WifiFault::NoInterface) => Ok(false),
            Err(fault) => Err(fault),
        }
    }

    async fn missing_rights(&mut self) -> Vec<String> {
        let Ok(wpa) = self.wpa().await else {
            return Vec::new();
        };
        match wpa.first_interface().await {
            Err(Trouble::Fault(WifiFault::AccessDenied)) => vec![String::from(ACCESS)],
            _ => Vec::new(),
        }
    }

    async fn scan(&mut self, ssid: Option<&[u8]>) -> Result<Vec<WifiNetwork>, WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        Self::radio_on(&wpa, &interface).await?;
        let begun = Instant::now();
        wpa.look_around(&interface, ssid).await;
        let points = wpa.access_points(&interface).await?;
        let mut bands = vec![WifiBand::Band2G4];
        for point in &points {
            let (band, _) = band_and_channel(u32::from(point.frequency));
            if !bands.contains(&band) {
                bands.push(band);
            }
        }
        bands.sort();
        *lock(&self.shared.bands) = bands;
        let mut found: Vec<WifiNetwork> = points
            .iter()
            .filter(|point| heard_since(point, begun))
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
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        self.can_keep(&wpa, &interface).await?;
        Self::radio_on(&wpa, &interface).await?;

        // An earlier trial goes first.
        Self::take_back(&wpa, &interface).await?;

        let joined = self.join(&wpa, &interface, credentials, slot, end).await;
        if joined.is_err()
            && let Err(fault) = Self::take_back(&wpa, &interface).await
        {
            log::warn!(
                "a Wi-Fi network on trial could not be taken back ({}); it is taken back \
                 when the service next starts",
                fault.name()
            );
        }
        joined
    }

    /// Adds the marker and the network and waits until the interface is on it, with an
    /// address. Whatever it returns, the caller takes back what is left when it is an
    /// error.
    async fn join(
        &self,
        wpa: &Wpa,
        interface: &Interface,
        credentials: &WifiCredentials,
        slot: &Slot<Result<(), WifiFault>>,
        end: Instant,
    ) -> Result<(), WifiFault> {
        let ssid = &credentials.ssid[..];
        // What is in range is asked anew: `wpa_supplicant` remembers an access point for
        // minutes after it was last heard.
        let begun = Instant::now();
        wpa.look_around(interface, Some(ssid)).await;
        let points: Vec<AccessPoint> = wpa
            .access_points(interface)
            .await?
            .into_iter()
            .filter(|point| point.ssid == ssid && heard_since(point, begun))
            .collect();
        if points.is_empty() {
            return Err(WifiFault::NetworkNotFound);
        }
        let key = key_for(&points, credentials.password.expose())?;
        let sae = matches!(&key, Key::Password(management, _) if management.contains("SAE"));

        let sorted = wpa.networks(interface).await?;
        let committed: Vec<u32> = sorted
            .committed()
            .filter_map(|network| network.id)
            .collect();
        let priority = sorted.priority_above_all();
        let mut changes = wpa.changes(interface, &wpa.peer).await?;
        let before = Seen {
            reason: wpa.code(interface, "DisconnectReason").await,
            auth: wpa.code(interface, "AuthStatusCode").await,
        };
        if slot.given_up() {
            return Err(WifiFault::Failed);
        }

        wpa.add_marker(interface, &marker_for(&committed)).await?;
        if slot.given_up() {
            return Err(WifiFault::Failed);
        }
        let network = wpa.add(interface, ssid, key, priority).await?;
        // A scan has `wpa_supplicant` look at its networks again; one that is under way
        // does that as well.
        wpa.request_scan(interface, Some(ssid)).await.ok();

        let mut handshake = false;
        let mut on_since: Option<Instant> = None;
        loop {
            if slot.given_up() {
                return Err(WifiFault::Failed);
            }
            if Instant::now() >= end {
                return Err(WifiFault::TimedOut);
            }
            let heard = or(async { Some(changes.next().await) }, async {
                Timer::after(self.setup.times.look).await;
                None
            })
            .await;
            let refused = match heard {
                Some(Some(Ok(signal))) => {
                    let Ok(changed) = signal.body().deserialize::<Properties>() else {
                        continue;
                    };
                    let code = |name: &str| {
                        changed
                            .get(name)
                            .and_then(|value| value.try_clone().ok())
                            .and_then(|value| i32::try_from(value).ok())
                    };
                    // An authentication that ended with a status code.
                    code("AuthStatusCode").is_some_and(|status| status != 0)
                }
                // The bus is gone.
                Some(_) => return Err(WifiFault::ServiceUnreachable),
                // Nothing was heard for a while: what the interface says is looked up.
                None => {
                    let reason = wpa.code(interface, "DisconnectReason").await;
                    if reason != before.reason && reason == Some(REASON_HANDSHAKE_TIMEOUT) {
                        handshake = true;
                    }
                    let auth = wpa.code(interface, "AuthStatusCode").await;
                    auth != before.auth && auth.is_some_and(|status| status != 0)
                }
            };
            let state = wpa.state(interface).await?;
            let on_it = wpa.current(interface).await?.as_ref() == Some(&network);
            match state.as_str() {
                "completed" if on_it => {
                    // The network took the password.
                    handshake = false;
                    let since = *on_since.get_or_insert_with(Instant::now);
                    if (self.setup.addressed)(&interface.name) {
                        return Ok(());
                    }
                    if since.elapsed() >= self.setup.address {
                        return Err(WifiFault::NoAddress);
                    }
                    continue;
                }
                "4way_handshake" | "group_handshake" if on_it => handshake = true,
                "interface_disabled" => return Err(WifiFault::RadioOff),
                _ => {}
            }
            on_since = None;
            let trying = matches!(
                state.as_str(),
                "authenticating"
                    | "associating"
                    | "associated"
                    | "4way_handshake"
                    | "group_handshake"
                    | "completed"
            ) && on_it;
            // The handshake that proves the password was begun and the interface is not
            // on the network: the network refused the password.
            if handshake && !trying {
                return Err(WifiFault::AuthFailed);
            }
            // WPA3 proves the password while it authenticates.
            if refused && sae {
                return Err(WifiFault::AuthFailed);
            }
        }
    }

    /// Removes the trials and their markers. `wpa_supplicant` goes on with the networks
    /// that are left.
    async fn take_back(wpa: &Wpa, interface: &Interface) -> Result<(), WifiFault> {
        let sorted = wpa.networks(interface).await?;
        for trial in sorted.trials() {
            wpa.remove(interface, &trial.path).await?;
        }
        for marker in sorted.markers() {
            wpa.remove(interface, &marker.path).await?;
        }
        Ok(())
    }

    async fn commit(&mut self) -> Result<(), WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        let sorted = wpa.networks(&interface).await?;
        if sorted.trials().next().is_none() {
            return Ok(());
        }
        // Without its marker a trial is a network like the committed one, and that is
        // what is saved.
        let markers: Vec<String> = sorted
            .markers()
            .filter_map(|marker| match &marker.mark {
                Mark::Marker(committed) => Some(marker_for(committed)),
                _ => None,
            })
            .collect();
        for marker in sorted.markers() {
            wpa.remove(&interface, &marker.path).await?;
        }
        if let Err(trouble) = wpa.save(&interface).await {
            for marker in &markers {
                if wpa.add_marker(&interface, marker).await.is_err() {
                    log::warn!(
                        "a Wi-Fi network that could not be saved is kept until wpa_supplicant \
                         restarts"
                    );
                }
            }
            return Err(trouble.into());
        }
        let mut replaced = false;
        for old in sorted.committed() {
            match wpa.remove(&interface, &old.path).await {
                Ok(()) => replaced = true,
                Err(trouble) => log::warn!(
                    "the Wi-Fi network that was replaced could not be removed ({})",
                    WifiFault::from(trouble).name()
                ),
            }
        }
        if replaced && let Err(trouble) = wpa.save(&interface).await {
            log::warn!(
                "the Wi-Fi network that was replaced is still in the file of wpa_supplicant \
                 ({})",
                WifiFault::from(trouble).name()
            );
        }
        Ok(())
    }

    async fn revert(&mut self) -> Result<(), WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        Self::take_back(&wpa, &interface).await
    }

    async fn forget(&mut self) -> Result<(), WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        let sorted = wpa.networks(&interface).await?;
        let saved = sorted.committed().next().is_some();
        for network in sorted.own() {
            wpa.remove(&interface, &network.path).await?;
        }
        for marker in sorted.markers() {
            wpa.remove(&interface, &marker.path).await?;
        }
        if saved {
            wpa.save(&interface).await?;
        }
        Ok(())
    }

    async fn joined(&mut self) -> Result<Option<JoinedWifi>, WifiFault> {
        let wpa = self.wpa().await?;
        let interface = self.interface(&wpa).await?;
        if wpa.state(&interface).await? != "completed" {
            return Ok(None);
        }
        let Some(on) = wpa.current(&interface).await? else {
            return Ok(None);
        };
        let sorted = wpa.networks(&interface).await?;
        let Some(network) = sorted.own().find(|network| network.path == on) else {
            return Ok(None);
        };
        if !(self.setup.addressed)(&interface.name) {
            return Ok(None);
        }
        Ok(Some(JoinedWifi {
            ssid: network.ssid.clone(),
            trial: sorted.is_trial(network),
        }))
    }
}

/// What the interface said about its last failures before a join.
struct Seen {
    reason: Option<i32>,
    auth: Option<i32>,
}

/// Whether the access point was heard since `begun`, give or take a second.
fn heard_since(point: &AccessPoint, begun: Instant) -> bool {
    u64::from(point.age) <= begun.elapsed().as_secs() + 1
}

/// Calls a method of `wpa_supplicant` and waits for the answer, for as long as a call may
/// take.
macro_rules! call {
    ($wpa:expr, $path:expr, $interface:expr, $member:expr, $body:expr) => {
        $wpa.answered(
            $member,
            $wpa.connection.call_method(
                Some($wpa.peer.as_str()),
                $path,
                Some($interface),
                $member,
                $body,
            ),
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

/// `wpa_supplicant` on a connection to its bus.
struct Wpa {
    connection: Connection,
    times: Times,
    /// The name of the connection of `wpa_supplicant` on the bus, such as `:1.7`: where
    /// every call goes, and what its signals come from.
    peer: String,
}

impl Wpa {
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
                    log::debug!("wpa_supplicant refused {member}: {}", error_name(&error));
                }
                Err(trouble)
            }
            None => {
                log::debug!("wpa_supplicant did not answer {member}");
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

    async fn text(&self, path: &str, interface: &str, name: &str) -> Result<String, Trouble> {
        let value = self.property(path, interface, name).await?;
        String::try_from(value).map_err(|_| Trouble::Fault(WifiFault::Failed))
    }

    async fn paths(
        &self,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Result<Vec<OwnedObjectPath>, Trouble> {
        let value = self.property(path, interface, name).await?;
        Vec::<OwnedObjectPath>::try_from(value).map_err(|_| Trouble::Fault(WifiFault::Failed))
    }

    /// A status or reason code of the interface; `None` when it cannot be read.
    async fn code(&self, interface: &Interface, name: &str) -> Option<i32> {
        let value = self
            .property(interface.path.as_str(), INTERFACE, name)
            .await
            .ok()?;
        i32::try_from(value).ok()
    }

    async fn interface_named(&self, name: &str) -> Result<OwnedObjectPath, Trouble> {
        let answer = call!(self, WPA_PATH, WPA, "GetInterface", &(name,))?;
        read!(answer, OwnedObjectPath)
    }

    async fn first_interface(&self) -> Result<OwnedObjectPath, Trouble> {
        self.paths(WPA_PATH, WPA, "Interfaces")
            .await?
            .into_iter()
            .next()
            .ok_or(Trouble::Fault(WifiFault::NoInterface))
    }

    async fn state(&self, interface: &Interface) -> Result<String, Trouble> {
        self.text(interface.path.as_str(), INTERFACE, "State").await
    }

    /// The network the interface is on or is joining.
    async fn current(&self, interface: &Interface) -> Result<Option<OwnedObjectPath>, Trouble> {
        let value = self
            .property(interface.path.as_str(), INTERFACE, "CurrentNetwork")
            .await?;
        Ok(OwnedObjectPath::try_from(value)
            .ok()
            .filter(|path| path.as_str() != "/"))
    }

    /// Whether somebody has the name `name` on the bus. Asking starts nobody.
    async fn has_name(&self, name: &str) -> Result<bool, Trouble> {
        let body = (name,);
        let call =
            self.connection
                .call_method(Some(BUS), BUS_PATH, Some(BUS), "NameHasOwner", &body);
        let answer = self.answered("NameHasOwner", call).await?;
        read!(answer, bool)
    }

    /// The connection that has the name of `wpa_supplicant` right now.
    async fn owner(&self) -> Result<String, Trouble> {
        let call =
            self.connection
                .call_method(Some(BUS), BUS_PATH, Some(BUS), "GetNameOwner", &(WPA,));
        let answer = self.answered("GetNameOwner", call).await?;
        read!(answer, String)
    }

    /// The signal `member` of the interface from now on.
    async fn signals(
        &self,
        interface: &Interface,
        owner: &str,
        member: &str,
    ) -> Result<MessageStream, Trouble> {
        let failed = |_| Trouble::Fault(WifiFault::Failed);
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(owner)
            .interface(INTERFACE)
            .member(member)
            .path(interface.path.as_str())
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

    /// What the interface says about its state from now on.
    async fn changes(&self, interface: &Interface, owner: &str) -> Result<MessageStream, Trouble> {
        self.signals(interface, owner, "PropertiesChanged").await
    }

    /// Asks for a scan, for the network `ssid` or for all.
    async fn request_scan(
        &self,
        interface: &Interface,
        ssid: Option<&[u8]>,
    ) -> Result<(), Trouble> {
        let mut options: HashMap<&str, Variant<'_>> =
            HashMap::from([("Type", Variant::from("active"))]);
        if let Some(ssid) = ssid {
            options.insert("SSIDs", Variant::from(vec![ssid.to_vec()]));
        }
        call!(
            self,
            interface.path.as_str(),
            INTERFACE,
            "Scan",
            &(options,)
        )
        .map(drop)
    }

    /// Has the interface scan, for the network `ssid` or for all, and waits until it has.
    ///
    /// `wpa_supplicant` refuses a scan while one is under way. The scan under way is
    /// waited for then: it serves as well, unless it is a hidden network that is looked
    /// for, which only a scan that names it finds; so the request is made again after it.
    /// When no scan can be had in the time a scan may take, what the interface knows is
    /// what there is.
    async fn look_around(&self, interface: &Interface, ssid: Option<&[u8]>) {
        let end = Instant::now() + self.times.scan;
        let Ok(mut done) = self.signals(interface, &self.peer, "ScanDone").await else {
            return;
        };
        let mut asked = false;
        while Instant::now() < end {
            match self.request_scan(interface, ssid).await {
                Ok(()) => asked = true,
                Err(Trouble::Refused | Trouble::Fault(WifiFault::Failed)) => {}
                Err(_) => return,
            }
            let left = end.saturating_duration_since(Instant::now());
            let ended = within(left, done.next()).await;
            if !matches!(ended, Some(Some(Ok(_)))) {
                return;
            }
            // The scan that was asked for ended, or one that looked at everything.
            if asked || ssid.is_none() {
                return;
            }
        }
    }

    /// The access points the interface knows, those that hide their name left out.
    async fn access_points(&self, interface: &Interface) -> Result<Vec<AccessPoint>, Trouble> {
        let mut points = Vec::new();
        for path in self
            .paths(interface.path.as_str(), INTERFACE, "BSSs")
            .await?
        {
            let answer = match call!(self, path.as_str(), PROPERTIES, "GetAll", &(BSS,)) {
                Ok(answer) => answer,
                // Out of range since it was listed.
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let Ok(mut properties) = read!(answer, Properties) else {
                continue;
            };
            let Some(ssid) = properties
                .remove("SSID")
                .and_then(|value| Vec::<u8>::try_from(value).ok())
                .filter(|ssid| !ssid.is_empty() && ssid.iter().any(|byte| *byte != 0))
            else {
                continue;
            };
            let mut bssid = [0; 6];
            if let Some(address) = properties
                .remove("BSSID")
                .and_then(|value| Vec::<u8>::try_from(value).ok())
                .filter(|address| address.len() == 6)
            {
                bssid.copy_from_slice(&address);
            }
            let mut key_management = |name: &str| -> Vec<String> {
                properties
                    .remove(name)
                    .and_then(|value| Properties::try_from(value).ok())
                    .and_then(|mut suite| suite.remove("KeyMgmt"))
                    .and_then(|value| Vec::<String>::try_from(value).ok())
                    .unwrap_or_default()
            };
            let (wpa, rsn) = (key_management("WPA"), key_management("RSN"));
            points.push(AccessPoint {
                ssid,
                bssid,
                privacy: properties
                    .remove("Privacy")
                    .and_then(|value| bool::try_from(value).ok())
                    .unwrap_or(false),
                wpa,
                rsn,
                frequency: properties
                    .remove("Frequency")
                    .and_then(|value| u16::try_from(value).ok())
                    .unwrap_or(0),
                signal: properties
                    .remove("Signal")
                    .and_then(|value| i16::try_from(value).ok())
                    .unwrap_or(-100),
                age: properties
                    .remove("Age")
                    .and_then(|value| u32::try_from(value).ok())
                    .unwrap_or(0),
            });
        }
        Ok(points)
    }

    /// The networks `wpa_supplicant` knows on the interface. Of a network that is not the
    /// backend's, only what tells that and its priority are looked at.
    async fn networks(&self, interface: &Interface) -> Result<Sorted, Trouble> {
        let mut known = Vec::new();
        for path in self
            .paths(interface.path.as_str(), INTERFACE, "Networks")
            .await?
        {
            let properties = match self.property(path.as_str(), NETWORK, "Properties").await {
                Ok(properties) => properties,
                // Removed since it was listed.
                Err(Trouble::Gone) => continue,
                Err(trouble) => return Err(trouble),
            };
            let Ok(mut properties) = Properties::try_from(properties) else {
                continue;
            };
            let mut text = |name: &str| {
                properties
                    .remove(name)
                    .and_then(|value| String::try_from(value).ok())
            };
            let mark = text("id_str").map_or(Mark::Foreign, |id_str| mark_of(unquoted(&id_str)));
            let priority = text("priority")
                .and_then(|priority| priority.parse().ok())
                .unwrap_or(0);
            let ssid = match mark {
                Mark::Own => text("ssid").map(|ssid| ssid_of(&ssid)).unwrap_or_default(),
                _ => Vec::new(),
            };
            let id = path
                .as_str()
                .rsplit('/')
                .next()
                .and_then(|number| number.parse().ok());
            known.push(Known {
                path,
                id,
                mark,
                priority,
                ssid,
            });
        }
        Ok(Sorted { known })
    }

    /// Adds the marker of a trial: an entry that names no network and is never joined.
    async fn add_marker(&self, interface: &Interface, id_str: &str) -> Result<(), Trouble> {
        let settings: HashMap<&str, Variant<'_>> = HashMap::from([
            ("id_str", Variant::from(id_str)),
            ("disabled", Variant::from(1_i32)),
        ]);
        call!(
            self,
            interface.path.as_str(),
            INTERFACE,
            "AddNetwork",
            &(settings,)
        )
        .map(drop)
    }

    /// Adds the network of a trial, enabled, so that `wpa_supplicant` joins it like any
    /// network it knows.
    async fn add(
        &self,
        interface: &Interface,
        ssid: &[u8],
        key: Key,
        priority: i32,
    ) -> Result<OwnedObjectPath, Trouble> {
        let mut settings: HashMap<&str, Variant<'_>> = HashMap::from([
            // As bytes: the name of a network is not always text.
            ("ssid", Variant::from(ssid.to_vec())),
            ("id_str", Variant::from(MARK)),
            ("priority", Variant::from(priority)),
            // Looked for by name, which also finds a network that hides it.
            ("scan_ssid", Variant::from(1_i32)),
            ("disabled", Variant::from(0_i32)),
        ]);
        match key {
            Key::Open => {
                settings.insert("key_mgmt", Variant::from("NONE"));
            }
            Key::Password(management, secret) => {
                settings.insert("key_mgmt", Variant::from(management));
                if management.contains("SAE") {
                    // WPA3 needs protected management frames; WPA2 can do without.
                    let required = i32::from(management == "SAE") + 1;
                    settings.insert("ieee80211w", Variant::from(required));
                }
                settings.insert(
                    "psk",
                    match secret {
                        Secret::Phrase(phrase) => Variant::from(phrase),
                        Secret::Raw(raw) => Variant::from(raw),
                    },
                );
            }
        }
        let body = (settings,);
        let answer = call!(
            self,
            interface.path.as_str(),
            INTERFACE,
            "AddNetwork",
            &body
        );
        drop(body);
        read!(answer?, OwnedObjectPath)
    }

    /// Removes a network; one that is gone already is removed.
    async fn remove(
        &self,
        interface: &Interface,
        network: &OwnedObjectPath,
    ) -> Result<(), Trouble> {
        match call!(
            self,
            interface.path.as_str(),
            INTERFACE,
            "RemoveNetwork",
            &(network,)
        ) {
            Ok(_) | Err(Trouble::Gone) => Ok(()),
            Err(trouble) => Err(trouble),
        }
    }

    /// Has `wpa_supplicant` write its configuration to its file.
    async fn save(&self, interface: &Interface) -> Result<(), Trouble> {
        call!(self, interface.path.as_str(), INTERFACE, "SaveConfig", &()).map(drop)
    }
}
