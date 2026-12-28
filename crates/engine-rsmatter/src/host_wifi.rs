//! The Wi-Fi of the host, set up through the node's Network Commissioning cluster.
//!
//! A node whose host has no network describes itself as a node on Wi-Fi without a network.
//! A commissioner that reaches it over Bluetooth then does what it does with any such
//! device: it scans, adds a network with its password, and tells the node to connect. This
//! module is what stands behind rs-matter's cluster handler for that: its store of
//! networks ([`HostNetworks`]) and its network controller ([`HostNetCtl`]), both of them
//! views on one [`WifiSetup`], which passes the work on to the
//! [`HostWifi`](matter_rs_engine::HostWifi) backend the product gave the engine.
//!
//! **Ethernet unless there is a reason.** The node is a node on Wi-Fi exactly while the
//! backend can do its work and either the host has no network or the node holds a network
//! a commissioner gave it. At every other time the two views answer what rs-matter's own
//! Ethernet types answer, word for word, and nothing is stored: a node on a host with a
//! network is what it was before this module existed. The kind is looked at after every
//! poll of the node's jobs ([`WifiSetup::settle`]) and changes with the network of the
//! host while the node runs.
//!
//! **One network.** A host has one Wi-Fi connection of the node's making, so the list has
//! room for one network. A second one with another name is refused (`BoundsExceeded`)
//! until the first is removed.
//!
//! **The fail-safe is the trial.** What a commissioner adds or removes is staged in memory.
//! `ConnectNetwork` has the backend join on trial. When the commissioning completes,
//! rs-matter commits ([`HostNetworks::set_managed`]) and the trial becomes the permanent
//! connection of the host; when the fail-safe expires, or the commissioner gives up,
//! rs-matter reloads ([`HostNetworks::load`], [`HostNetworks::reset`]) and the trial is
//! taken back. Those two hooks are not async, so they post a command that the job of this
//! module ([`WifiSetup::run`]) carries out; the job and the handlers never talk to the
//! backend at the same time. A network that was added and never joined is dropped at the
//! commit: nothing says the host could be on it. When the last fabric is removed the list
//! is emptied and the connection of the host stays: the host keeps its network.
//!
//! **The password stays here.** rs-matter's store of networks would keep the password in
//! the node's storage and hand it to a manager that reconnects by itself; both are the
//! business of the network service of the host. So the password lives in this module's
//! memory, as a [`Secret`], from `AddOrUpdateWiFiNetwork` until the commit or the way back,
//! and goes nowhere but to the backend. What rs-matter is handed when it asks for the
//! credentials of a network is a placeholder: rs-matter logs what it connects to. The
//! record in the node's storage holds the name of the committed network and nothing else.
//!
//! **One attempt for one command.** rs-matter asks a controller to connect again when an
//! attempt fails. Joining a host to a network is one attempt of the backend, which takes
//! its trial back when it fails; the answer of that attempt is the answer to every further
//! one for the same command.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::Arc;

use embassy_time::{Duration, Timer};
use matter_rs_engine::{
    HostWifi, HostWifiSetup, HostWifiState, Secret, WifiBand, WifiCredentials, WifiFault,
    WifiLimits, WifiNetwork,
};
use rs_matter::dm::clusters::net_comm::{
    NetCtl, NetCtlError, NetCtlStatus, NetworkCommissioningStatusEnum, NetworkScanInfo,
    NetworkType, Networks, NetworksError, NetworksErrorCode, WiFiBandEnum, WiFiSecurityBitmap,
    WirelessCreds,
};
use rs_matter::dm::clusters::wifi_diag::{WifiDiag, WirelessDiag};
use rs_matter::dm::networks::NetChangeNotif;
use rs_matter::dm::networks::eth::EthNetwork;
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::utils::futures::select;
use rs_matter::utils::sync::blocking::raw::NoopRawMutex;

use crate::hostnet::HostNetwork;

/// Wakes a job of the engine thread, which is the only thread that uses it.
type Notification = rs_matter::utils::sync::Notification<NoopRawMutex>;

/// What rs-matter is handed in place of the name of a network when it asks for
/// credentials: it logs what it connects to.
const PLACEHOLDER: &[u8] = b"host";

/// The version of the record in the node's storage.
const RECORD_VERSION: u8 = 1;

/// How much longer than the backend's own limit a commissioner is told to wait for
/// `ConnectNetwork`: the time a failed attempt takes to be taken back.
const WAY_BACK: u64 = 10;

/// How often a backend that could not do its work is asked again while the host has no
/// network.
const PROBE_AGAIN: Duration = Duration::from_secs(30);

/// How often somebody who waits for the backend looks whether it is free.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// What the fail-safe context changed and nobody committed yet.
enum Staged {
    Unchanged,
    /// A network was added or updated.
    Network {
        ssid: Vec<u8>,
        password: Secret<Vec<u8>>,
    },
    /// The network was removed.
    Removed,
}

/// What the job is asked to do with the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// Make the trial permanent.
    Commit,
    /// Take the trial back.
    Revert,
    /// Remove the connection of the node from the host.
    Forget,
}

struct Inner {
    /// Whether the backend said it can do its work.
    usable: bool,
    /// Whether the node is one on Wi-Fi right now.
    on_wifi: bool,
    /// The name of the network a commissioner gave the node and committed.
    committed: Option<Vec<u8>>,
    staged: Staged,
    /// Whether the host is on a network on trial.
    trial: bool,
    /// Why the backend cannot do its work, or why the last attempt to join failed.
    fault: Option<WifiFault>,
    /// The answer of the attempt of the `ConnectNetwork` that is being handled.
    answered: Option<Result<(), WifiFault>>,
    /// What the last `ConnectNetwork` came to, and for which network.
    last: Option<(NetworkCommissioningStatusEnum, Vec<u8>)>,
    /// Whether the node's storage has a record of the networks.
    recorded: bool,
}

impl Inner {
    /// The name of the network in the list as a client sees it.
    fn listed(&self) -> Option<&[u8]> {
        match &self.staged {
            Staged::Unchanged => self.committed.as_deref(),
            Staged::Network { ssid, .. } => Some(ssid),
            Staged::Removed => None,
        }
    }
}

/// The Wi-Fi setup of a node: the state both views of rs-matter work on, and the job that
/// talks to the backend for them.
pub(crate) struct WifiSetup {
    /// What the product gave the engine to work on; without it the node is one on
    /// Ethernet for good.
    backend: Option<Arc<dyn HostWifi>>,
    /// Whether there is a backend at all.
    usable_backend: bool,
    limits: WifiLimits,
    inner: RefCell<Inner>,
    commands: RefCell<VecDeque<Command>>,
    posted: Notification,
    /// Whether somebody talks to the backend right now.
    busy: Cell<bool>,
    freed: Notification,
}

/// Holds the backend for one caller.
struct Turn<'a>(&'a WifiSetup);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.busy.set(false);
        self.0.freed.notify();
    }
}

impl WifiSetup {
    /// The setup of a node that works on `backend`, or of a node that was given none.
    /// `probed` is what the backend said when it was asked whether it can do its work.
    ///
    /// Until it is settled for the first time ([`settle`](Self::settle)) the setup is that
    /// of a node on Wi-Fi: rs-matter's handler chain asks once, when it is built, whom to
    /// ask for the liveness of the interface, and a node that may become one on Wi-Fi
    /// needs that to be this module.
    pub(crate) fn new(backend: Option<Arc<dyn HostWifi>>, probed: Result<(), WifiFault>) -> Self {
        let limits = backend
            .as_ref()
            .map_or_else(WifiLimits::default, |backend| backend.limits());
        Self {
            usable_backend: backend.is_some(),
            backend,
            limits,
            inner: RefCell::new(Inner {
                usable: probed.is_ok(),
                on_wifi: true,
                committed: None,
                staged: Staged::Unchanged,
                trial: false,
                fault: probed.err(),
                answered: None,
                last: None,
                recorded: false,
            }),
            commands: RefCell::new(VecDeque::new()),
            posted: Notification::new(),
            busy: Cell::new(false),
            freed: Notification::new(),
        }
    }

    /// The store of networks for rs-matter's cluster handler.
    pub(crate) fn networks(&self) -> HostNetworks<'_> {
        HostNetworks(self)
    }

    /// The network controller for rs-matter's cluster handler.
    pub(crate) fn controller<'a>(&'a self, host: &'a HostNetwork) -> HostNetCtl<'a> {
        HostNetCtl { setup: self, host }
    }

    /// Whether the node is one on Wi-Fi right now.
    fn on_wifi(&self) -> bool {
        self.inner.borrow().on_wifi
    }

    /// Looks at what the node is, and returns whether that changed: a node on Wi-Fi while
    /// the backend can do its work and the host has no network or the node holds a
    /// network a commissioner gave it, a node on Ethernet at every other time.
    pub(crate) fn settle(&self, host: &HostNetwork) -> bool {
        let mut inner = self.inner.borrow_mut();
        let on_wifi = self.usable_backend
            && inner.usable
            && (inner.trial || inner.listed().is_some() || !host.online());
        let changed = inner.on_wifi != on_wifi;
        inner.on_wifi = on_wifi;
        if changed && self.usable_backend {
            log::info!(
                "the node is a node on {} now",
                if on_wifi { "Wi-Fi" } else { "Ethernet" }
            );
        }
        changed
    }

    /// Whether the node is one on Wi-Fi, as [`settle`](Self::settle) left it.
    pub(crate) fn is_on_wifi(&self) -> bool {
        self.on_wifi()
    }

    /// What the node says about the Wi-Fi of its host.
    pub(crate) fn state(&self, host: &HostNetwork) -> HostWifiState {
        if !self.usable_backend {
            return HostWifiState::OFF;
        }
        let inner = self.inner.borrow();
        let setup = if inner.trial {
            HostWifiSetup::Trial
        } else if inner.committed.is_some() {
            HostWifiSetup::Joined
        } else if host.online() {
            HostWifiSetup::NotNeeded
        } else {
            HostWifiSetup::Offered
        };
        HostWifiState {
            setup,
            fault: inner.fault,
        }
    }

    fn post(&self, command: Command) {
        self.commands.borrow_mut().push_back(command);
        self.posted.notify();
    }

    /// Waits until nobody talks to the backend, and takes it. A handler (`after_commands`)
    /// also waits until the job has carried out what was posted: a trial that is to be
    /// taken back is taken back before the next one begins.
    async fn turn(&self, after_commands: bool) -> Turn<'_> {
        while self.busy.get() || (after_commands && !self.commands.borrow().is_empty()) {
            // The notification wakes one of those who wait; the others look again.
            select(self.freed.wait(), Timer::after(LOOK_AGAIN)).await;
        }
        self.busy.set(true);
        Turn(self)
    }

    /// Carries out what the hooks of the fail-safe posted, one after the other, and asks a
    /// backend that could not do its work again while the host has no network. Never
    /// returns: the job ends when it is dropped with the node.
    pub(crate) async fn run(&self, host: &HostNetwork) -> Result<(), RsError> {
        let Some(backend) = &self.backend else {
            return core::future::pending().await;
        };
        loop {
            // The command stays in the queue until it is carried out: a handler waits for
            // an empty queue.
            let command = self.commands.borrow().front().copied();
            let Some(command) = command else {
                select(self.posted.wait(), Timer::after(PROBE_AGAIN)).await;
                let ask = !self.inner.borrow().usable && !host.online();
                if ask && self.commands.borrow().is_empty() {
                    let _turn = self.turn(false).await;
                    let probed = backend.probe().await;
                    let mut inner = self.inner.borrow_mut();
                    if probed.is_ok() && !inner.usable {
                        log::info!("the network service of the host can be used now");
                    }
                    inner.usable = probed.is_ok();
                    inner.fault = probed.err();
                }
                continue;
            };
            let turn = self.turn(false).await;
            let done = match command {
                Command::Commit => backend.commit().await,
                Command::Revert => backend.revert().await,
                Command::Forget => backend.forget().await,
            };
            match (command, done) {
                (Command::Commit, Ok(())) => {
                    log::info!("the Wi-Fi the commissioner gave the host is permanent now");
                }
                (_, Ok(())) => {}
                (_, Err(fault)) => {
                    log::warn!(
                        "the Wi-Fi of the host was not {}: {fault}",
                        match command {
                            Command::Commit => "made permanent",
                            Command::Revert => "put back as it was",
                            Command::Forget => "removed",
                        }
                    );
                    self.inner.borrow_mut().fault = Some(fault);
                }
            }
            self.commands.borrow_mut().pop_front();
            drop(turn);
            host.kick();
        }
    }

    /// Scans, for the `ScanNetworks` command.
    async fn scan(&self, ssid: Option<Vec<u8>>) -> Result<Vec<WifiNetwork>, WifiFault> {
        let Some(backend) = &self.backend else {
            return Err(WifiFault::NotSupported);
        };
        let _turn = self.turn(true).await;
        backend.scan(ssid).await
    }

    /// Joins the network that is staged, for the `ConnectNetwork` command.
    async fn connect(&self, host: &HostNetwork) -> Result<(), WifiFault> {
        let Some(backend) = &self.backend else {
            return Err(WifiFault::NotSupported);
        };
        let credentials = {
            let inner = self.inner.borrow();
            if let Some(answered) = inner.answered {
                return answered;
            }
            match &inner.staged {
                Staged::Network { ssid, password } => Some(WifiCredentials {
                    ssid: ssid.clone(),
                    password: password.clone(),
                }),
                Staged::Unchanged | Staged::Removed => None,
            }
        };
        let Some(credentials) = credentials else {
            // The committed network, whose password went to the host long ago: the host
            // is on it or it is not, and its network service is the one that joins it.
            let _turn = self.turn(true).await;
            let joined = backend.joined().await;
            let committed = self.inner.borrow().committed.clone();
            return match joined {
                Ok(Some(on)) if Some(&on.ssid) == committed.as_ref() => Ok(()),
                Ok(_) => Err(WifiFault::Failed),
                Err(fault) => Err(fault),
            };
        };
        let ssid = credentials.ssid.clone();
        let joined = {
            let _turn = self.turn(true).await;
            log::info!("joining the Wi-Fi a commissioner gave the host, on trial");
            backend.connect(credentials).await
        };
        let mut inner = self.inner.borrow_mut();
        inner.answered = Some(joined);
        match joined {
            Ok(()) => {
                log::info!("the host joined the Wi-Fi");
                inner.trial = true;
                inner.fault = None;
                inner.last = Some((NetworkCommissioningStatusEnum::Success, ssid));
            }
            Err(fault) => {
                log::warn!("the host did not join the Wi-Fi: {fault}");
                // The backend took its trial back; one committed before is as it was.
                inner.trial = false;
                inner.fault = Some(fault);
                inner.last = Some((status_of(fault), ssid));
            }
        }
        drop(inner);
        host.kick();
        joined
    }
}

/// What a client is told when the host did not join for the reason `fault`.
const fn status_of(fault: WifiFault) -> NetworkCommissioningStatusEnum {
    match fault {
        WifiFault::NetworkNotFound => NetworkCommissioningStatusEnum::NetworkNotFound,
        WifiFault::AuthFailed => NetworkCommissioningStatusEnum::AuthFailure,
        WifiFault::UnsupportedSecurity => NetworkCommissioningStatusEnum::UnsupportedSecurity,
        WifiFault::NoAddress => NetworkCommissioningStatusEnum::IPBindFailed,
        _ => NetworkCommissioningStatusEnum::OtherConnectionFailure,
    }
}

/// The same for rs-matter, which makes the status from it.
fn error_of(fault: WifiFault) -> NetCtlError {
    match fault {
        WifiFault::NetworkNotFound => NetCtlError::NetworkNotFound,
        WifiFault::AuthFailed => NetCtlError::AuthFailure,
        WifiFault::UnsupportedSecurity => NetCtlError::UnsupportedSecurity,
        WifiFault::NoAddress => NetCtlError::IpBindFailed,
        _ => NetCtlError::OtherConnectionFailure,
    }
}

fn unsupported() -> NetworksError {
    NetworksErrorCode::Unsupported.into()
}

/// The record of the node's storage for the committed network `ssid`: the version, the
/// length of the name, the name. Never a password.
fn record(ssid: Option<&[u8]>, buf: &mut [u8]) -> Result<usize, NetworksError> {
    let ssid = ssid.unwrap_or_default();
    let len = u8::try_from(ssid.len()).map_err(|_| NetworksErrorCode::InvalidValue)?;
    let end = 2 + ssid.len();
    let out = buf
        .get_mut(..end)
        .ok_or(NetworksErrorCode::BoundsExceeded)?;
    out[0] = RECORD_VERSION;
    out[1] = len;
    out[2..].copy_from_slice(ssid);
    Ok(end)
}

/// The committed network of a record; `None` for a record without one and for bytes that
/// are no record of this version.
fn recorded(data: &[u8]) -> Option<Vec<u8>> {
    let [RECORD_VERSION, len, name @ ..] = data else {
        return None;
    };
    let len = usize::from(*len);
    (len > 0 && len <= matter_rs_engine::MAX_SSID_LEN && name.len() == len).then(|| name.to_vec())
}

/// The node's store of networks as rs-matter's cluster handler sees it.
pub(crate) struct HostNetworks<'a>(&'a WifiSetup);

impl Networks for HostNetworks<'_> {
    fn max_networks(&self) -> Result<u8, NetworksError> {
        Ok(1)
    }

    fn networks(&self, f: &mut dyn FnMut(&[u8]) -> ControlFlow<()>) -> Result<(), NetworksError> {
        let inner = self.0.inner.borrow();
        if !inner.on_wifi {
            return EthNetwork::new_default().networks(f);
        }
        if let Some(ssid) = inner.listed() {
            let _ = f(ssid);
        }
        Ok(())
    }

    fn creds(
        &self,
        network_id: &[u8],
        f: &mut dyn FnMut(&WirelessCreds),
    ) -> Result<u8, NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        if !inner.on_wifi {
            return Err(unsupported());
        }
        if inner.listed() != Some(network_id) {
            return Err(NetworksErrorCode::NetworkIdNotFound.into());
        }
        // A `ConnectNetwork` begins: its attempt is yet to be made.
        inner.answered = None;
        f(&WirelessCreds::Wifi {
            ssid: PLACEHOLDER,
            pass: &[],
        });
        Ok(0)
    }

    fn next_creds(
        &self,
        _last_network_id: Option<&[u8]>,
        _f: &mut dyn FnMut(&WirelessCreds),
    ) -> Result<bool, NetworksError> {
        if self.0.on_wifi() {
            // Nobody reconnects for the host but its network service.
            Ok(false)
        } else {
            Err(unsupported())
        }
    }

    fn enabled(&self) -> Result<bool, NetworksError> {
        Ok(true)
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), NetworksError> {
        if enabled { Ok(()) } else { Err(unsupported()) }
    }

    fn add_or_update(&mut self, creds: &WirelessCreds<'_>) -> Result<u8, NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        let WirelessCreds::Wifi { ssid, pass } = creds else {
            return Err(unsupported());
        };
        if !inner.on_wifi {
            return Err(unsupported());
        }
        if inner.listed().is_some_and(|listed| listed != *ssid) {
            return Err(NetworksErrorCode::BoundsExceeded.into());
        }
        inner.staged = Staged::Network {
            ssid: ssid.to_vec(),
            password: Secret::new(pass.to_vec()),
        };
        inner.answered = None;
        Ok(0)
    }

    fn reorder(&mut self, index: u8, network_id: &[u8]) -> Result<u8, NetworksError> {
        let inner = self.0.inner.borrow();
        if !inner.on_wifi {
            return Err(unsupported());
        }
        if inner.listed() != Some(network_id) {
            return Err(NetworksErrorCode::NetworkIdNotFound.into());
        }
        if index > 0 {
            return Err(NetworksErrorCode::OutOfRange.into());
        }
        Ok(0)
    }

    fn remove(&mut self, network_id: &[u8]) -> Result<u8, NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        if !inner.on_wifi {
            return Err(unsupported());
        }
        if inner.listed() != Some(network_id) {
            return Err(NetworksErrorCode::NetworkIdNotFound.into());
        }
        inner.staged = Staged::Removed;
        inner.answered = None;
        Ok(0)
    }

    fn managed(&self) -> Result<bool, NetworksError> {
        // On Ethernet as rs-matter's own type; on Wi-Fi never: nobody reconnects for the
        // host but its network service.
        Ok(!self.0.on_wifi())
    }

    /// The commit of the fail-safe (`true`), and the note that something is staged
    /// (`false`), which needs no note here.
    fn set_managed(&mut self, managed: bool) -> Result<(), NetworksError> {
        if !managed {
            return Ok(());
        }
        let mut inner = self.0.inner.borrow_mut();
        match core::mem::replace(&mut inner.staged, Staged::Unchanged) {
            Staged::Unchanged => {}
            Staged::Network { ssid, .. } => {
                if inner.trial {
                    inner.trial = false;
                    inner.committed = Some(ssid);
                    self.0.post(Command::Commit);
                } else {
                    log::warn!(
                        "a commissioner added a Wi-Fi and never had the host join it; it \
                         is not kept"
                    );
                }
            }
            Staged::Removed => {
                inner.trial = false;
                inner.committed = None;
                self.0.post(Command::Forget);
            }
        }
        inner.answered = None;
        Ok(())
    }

    /// Nothing is recorded: at the start of a node that never had a network, when the
    /// fail-safe of such a node expires, and when the last fabric is removed. What is
    /// staged goes, a trial is taken back, and the connection of the host stays.
    fn reset(&mut self) -> Result<(), NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        inner.committed = None;
        inner.staged = Staged::Unchanged;
        inner.trial = false;
        inner.answered = None;
        inner.recorded = false;
        self.0.post(Command::Revert);
        Ok(())
    }

    /// The record of the node's storage: at the start, and when the fail-safe expires.
    /// What is staged goes and a trial is taken back.
    fn load(&mut self, data: &[u8]) -> Result<(), NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        inner.committed = recorded(data);
        inner.staged = Staged::Unchanged;
        inner.trial = false;
        inner.answered = None;
        inner.recorded = true;
        self.0.post(Command::Revert);
        Ok(())
    }

    /// A node that never held a network records nothing, as a node on Ethernet.
    fn save(&self, buf: &mut [u8]) -> Result<Option<usize>, NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        if inner.committed.is_none() && !inner.recorded {
            return Ok(None);
        }
        let len = record(inner.committed.as_deref(), buf)?;
        inner.recorded = true;
        Ok(Some(len))
    }

    fn net_type(&self) -> Option<NetworkType> {
        Some(if self.0.on_wifi() {
            NetworkType::Wifi
        } else {
            NetworkType::Ethernet
        })
    }
}

/// The network controller of the node as rs-matter's cluster handler sees it.
pub(crate) struct HostNetCtl<'a> {
    setup: &'a WifiSetup,
    host: &'a HostNetwork,
}

/// Whole seconds for an attribute of one byte.
fn seconds(time: core::time::Duration, more: u64) -> u8 {
    u8::try_from(time.as_secs().saturating_add(more).max(1)).unwrap_or(u8::MAX)
}

impl NetCtl for HostNetCtl<'_> {
    fn net_type(&self) -> NetworkType {
        if self.setup.on_wifi() {
            NetworkType::Wifi
        } else {
            NetworkType::Ethernet
        }
    }

    fn connect_max_time_seconds(&self) -> u8 {
        seconds(self.setup.limits.connect_time, WAY_BACK)
    }

    fn scan_max_time_seconds(&self) -> u8 {
        seconds(self.setup.limits.scan_time, 0)
    }

    fn supported_wifi_bands<F>(&self, mut f: F) -> Result<(), RsError>
    where
        F: FnMut(WiFiBandEnum) -> Result<(), RsError>,
    {
        for band in &self.setup.limits.bands {
            f(match band {
                WifiBand::Band5G => WiFiBandEnum::V5G,
                WifiBand::Band6G => WiFiBandEnum::V6G,
                _ => WiFiBandEnum::V2G4,
            })?;
        }
        Ok(())
    }

    async fn scan<F>(&self, network: Option<&[u8]>, mut f: F) -> Result<(), NetCtlError>
    where
        F: FnMut(&NetworkScanInfo) -> Result<(), RsError>,
    {
        if !self.setup.on_wifi() {
            return Err(NetCtlError::Other(ErrorCode::InvalidAction.into()));
        }
        let found = self
            .setup
            .scan(network.map(<[u8]>::to_vec))
            .await
            .map_err(|fault| {
                log::warn!("the host could not scan for Wi-Fi networks: {fault}");
                error_of(fault)
            })?;
        for network in &found {
            let mut security = WiFiSecurityBitmap::empty();
            let secured = network.security;
            security.set(WiFiSecurityBitmap::UNENCRYPTED, secured.open);
            security.set(WiFiSecurityBitmap::WEP, secured.wep);
            security.set(WiFiSecurityBitmap::WPA_PERSONAL, secured.wpa);
            security.set(WiFiSecurityBitmap::WPA_2_PERSONAL, secured.wpa2);
            security.set(WiFiSecurityBitmap::WPA_3_PERSONAL, secured.wpa3);
            f(&NetworkScanInfo::Wifi {
                security,
                ssid: &network.ssid,
                bssid: &network.bssid,
                channel: network.channel,
                band: match network.band {
                    WifiBand::Band5G => WiFiBandEnum::V5G,
                    WifiBand::Band6G => WiFiBandEnum::V6G,
                    _ => WiFiBandEnum::V2G4,
                },
                rssi: network.rssi,
            })?;
        }
        Ok(())
    }

    async fn connect(&self, _creds: &WirelessCreds<'_>) -> Result<(), NetCtlError> {
        if !self.setup.on_wifi() {
            return Err(NetCtlError::Other(ErrorCode::InvalidAction.into()));
        }
        self.setup.connect(self.host).await.map_err(error_of)
    }
}

impl NetCtlStatus for HostNetCtl<'_> {
    fn last_networking_status(&self) -> Result<Option<NetworkCommissioningStatusEnum>, RsError> {
        let inner = self.setup.inner.borrow();
        if !inner.on_wifi {
            return Ok(Some(NetworkCommissioningStatusEnum::Success));
        }
        Ok(inner.last.as_ref().map(|(status, _)| *status))
    }

    fn last_network_id<F, R>(&self, f: F) -> Result<R, RsError>
    where
        F: FnOnce(Option<&[u8]>) -> Result<R, RsError>,
    {
        let inner = self.setup.inner.borrow();
        if !inner.on_wifi {
            return f(Some(EthNetwork::DEFAULT_ID.as_bytes()));
        }
        // After a restart nothing was connected by this node, and the host is on the
        // committed network when it has a network at all.
        let id = inner
            .last
            .as_ref()
            .map(|(_, ssid)| ssid.as_slice())
            .or(inner.committed.as_deref());
        f(id)
    }

    fn last_connect_error_value(&self) -> Result<Option<i32>, RsError> {
        Ok(None)
    }
}

impl WirelessDiag for HostNetCtl<'_> {
    fn connected(&self) -> Result<bool, RsError> {
        let inner = self.setup.inner.borrow();
        Ok(!inner.on_wifi || (self.host.online() && (inner.trial || inner.committed.is_some())))
    }
}

/// Nothing of the Wi-Fi diagnostics is served; the trait is what rs-matter's handler chain
/// asks for the liveness of the interface.
impl WifiDiag for HostNetCtl<'_> {}

impl NetChangeNotif for HostNetCtl<'_> {
    async fn wait_changed(&self) {
        // Nobody reconnects for the host but its network service.
        core::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use matter_rs_engine::testing::FakeHost;
    use matter_rs_engine::{HostWifiSetup, WifiFault};
    use rs_matter::dm::clusters::net_comm::{
        NetCtl as _, NetCtlStatus as _, NetworkCommissioningStatusEnum, NetworkType, Networks as _,
        NetworksErrorCode, WirelessCreds,
    };
    use rs_matter::dm::clusters::wifi_diag::WirelessDiag as _;
    use rs_matter::dm::networks::eth::{EthNetCtl, EthNetwork};

    use super::{PLACEHOLDER, WifiSetup, record, recorded};
    use crate::addresses::Interfaces;
    use crate::hostnet::HostNetwork;
    use crate::node::block_on;

    const HOME: &[u8] = b"unit-home";
    const PASSWORD: &[u8] = b"unit-home-password";

    /// A host, the node's view of its network, and a setup on it.
    fn bench(host: &FakeHost) -> (HostNetwork, WifiSetup) {
        let judge = host.clone();
        let network = HostNetwork::new(
            &Interfaces::default(),
            &crate::contract_on_rsmatter::network(),
            Some(Arc::new(move || judge.has_network())),
        );
        let setup = WifiSetup::new(Some(host.backend()), Ok(()));
        (network, setup)
    }

    /// Does what the job would do with what was posted.
    fn work(setup: &WifiSetup) {
        let backend = setup.backend.as_ref().expect("a backend");
        loop {
            let Some(command) = setup.commands.borrow_mut().pop_front() else {
                return;
            };
            match command {
                super::Command::Commit => block_on(backend.commit()),
                super::Command::Revert => block_on(backend.revert()),
                super::Command::Forget => block_on(backend.forget()),
            }
            .expect("the fake host does as it is told");
        }
    }

    fn listed(setup: &WifiSetup) -> Vec<Vec<u8>> {
        let mut list = Vec::new();
        setup
            .networks()
            .networks(&mut |id| {
                list.push(id.to_vec());
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        list
    }

    fn wifi<'a>(ssid: &'a [u8], pass: &'a [u8]) -> WirelessCreds<'a> {
        WirelessCreds::Wifi { ssid, pass }
    }

    /// On a host with a network the two views answer what rs-matter's Ethernet types
    /// answer, and nothing is recorded.
    #[test]
    fn on_a_network_the_views_are_those_of_ethernet() {
        let host = FakeHost::new();
        host.set_wired(true);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        assert!(!setup.is_on_wifi(), "a node on a network is one on Wi-Fi");
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        let mut eth = EthNetwork::new_default();
        let eth_control = EthNetCtl::new_default();

        assert_eq!(networks.net_type(), eth.net_type());
        assert_eq!(control.net_type(), NetworkType::Ethernet);
        assert_eq!(
            networks.max_networks().unwrap(),
            eth.max_networks().unwrap()
        );
        assert_eq!(listed(&setup), [b"eth".to_vec()]);
        assert_eq!(networks.enabled().unwrap(), eth.enabled().unwrap());
        assert_eq!(networks.managed().unwrap(), eth.managed().unwrap());
        let code = |result: Result<u8, _>| {
            result.map_err(|error: rs_matter::dm::clusters::net_comm::NetworksError| error.code())
        };
        assert_eq!(
            code(networks.add_or_update(&wifi(HOME, PASSWORD))),
            code(eth.add_or_update(&wifi(HOME, PASSWORD)))
        );
        assert_eq!(code(networks.remove(b"eth")), code(eth.remove(b"eth")));
        assert_eq!(
            code(networks.reorder(0, b"eth")),
            code(eth.reorder(0, b"eth"))
        );
        assert_eq!(
            code(networks.creds(b"eth", &mut |_| {})),
            code(eth.creds(b"eth", &mut |_| {}))
        );
        assert!(networks.set_enabled(true).is_ok());
        assert!(networks.set_enabled(false).is_err());
        let mut buf = [0u8; 64];
        networks.reset().unwrap();
        networks.set_managed(true).unwrap();
        assert_eq!(
            networks.save(&mut buf).unwrap(),
            eth.save(&mut buf).unwrap()
        );

        assert_eq!(
            control.last_networking_status().unwrap(),
            eth_control.last_networking_status().unwrap()
        );
        assert_eq!(
            control
                .last_network_id(|id| Ok(id.map(<[u8]>::to_vec)))
                .unwrap(),
            eth_control
                .last_network_id(|id| Ok(id.map(<[u8]>::to_vec)))
                .unwrap()
        );
        assert_eq!(
            control.last_connect_error_value().unwrap(),
            eth_control.last_connect_error_value().unwrap()
        );
        assert_eq!(
            control.connected().unwrap(),
            eth_control.connected().unwrap()
        );
        assert!(block_on(control.connect(&wifi(HOME, PASSWORD))).is_err());
        assert!(block_on(control.scan(None, |_| Ok(()))).is_err());
        assert_eq!(
            host.calls(),
            Vec::<&str>::new(),
            "the host was asked for something"
        );
        assert_eq!(setup.state(&network).setup, HostWifiSetup::NotNeeded);
    }

    /// The whole of a commissioning: staged, joined on trial, committed; the record holds
    /// the name and nothing of the password, and rs-matter never sees either in the
    /// credentials it is handed.
    #[test]
    fn a_network_is_staged_joined_and_committed() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        assert!(setup.is_on_wifi());
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
        assert_eq!(control.last_networking_status().unwrap(), None);

        assert_eq!(networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap(), 0);
        assert_eq!(listed(&setup), [HOME.to_vec()]);
        assert_eq!(
            networks
                .add_or_update(&wifi(b"unit-other", PASSWORD))
                .unwrap_err()
                .code(),
            NetworksErrorCode::BoundsExceeded
        );
        assert!(!control.connected().unwrap());

        let mut handed = Vec::new();
        networks
            .creds(HOME, &mut |creds| handed.push(format!("{creds:?}")))
            .unwrap();
        assert_eq!(handed, [format!("{:?}", wifi(PLACEHOLDER, &[]))]);
        block_on(control.connect(&wifi(PLACEHOLDER, &[]))).expect("the host joins");
        network.kick();
        assert_eq!(host.own(), [(HOME.to_vec(), false)]);
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Trial);
        assert_eq!(
            control.last_networking_status().unwrap(),
            Some(NetworkCommissioningStatusEnum::Success)
        );

        networks.set_managed(true).unwrap();
        let mut buf = [0u8; 64];
        let len = networks.save(&mut buf).unwrap().expect("a record");
        work(&setup);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Joined);
        assert_eq!(recorded(&buf[..len]), Some(HOME.to_vec()));
        assert!(
            !buf[..len]
                .windows(PASSWORD.len())
                .any(|part| part == PASSWORD),
            "the record holds the password"
        );

        // The record makes the same node of the next start.
        let (network, again) = bench(&host);
        again.networks().load(&buf[..len]).unwrap();
        work(&again);
        again.settle(&network);
        assert!(again.is_on_wifi());
        assert_eq!(listed(&again), [HOME.to_vec()]);
        assert_eq!(again.state(&network).setup, HostWifiSetup::Joined);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    }

    /// A join that fails is named, answered once for the whole command, and leaves
    /// nothing; the way back of the fail-safe leaves the node as it was.
    #[test]
    fn a_failed_join_is_answered_once_and_taken_back() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        networks.reset().unwrap();
        work(&setup);
        networks
            .add_or_update(&wifi(HOME, b"unit-wrong-password"))
            .unwrap();
        networks.creds(HOME, &mut |_| {}).unwrap();
        let joins = |host: &FakeHost| {
            host.calls()
                .iter()
                .filter(|call| **call == "connect")
                .count()
        };
        for _ in 0..3 {
            assert!(block_on(control.connect(&wifi(PLACEHOLDER, &[]))).is_err());
        }
        assert_eq!(
            joins(&host),
            1,
            "the host was asked again for the same command"
        );
        assert_eq!(
            control.last_networking_status().unwrap(),
            Some(NetworkCommissioningStatusEnum::AuthFailure)
        );
        assert_eq!(setup.state(&network).fault, Some(WifiFault::AuthFailed));
        assert_eq!(host.own(), Vec::new());

        // The next command is a new attempt.
        networks.creds(HOME, &mut |_| {}).unwrap();
        assert!(block_on(control.connect(&wifi(PLACEHOLDER, &[]))).is_err());
        assert_eq!(joins(&host), 2);

        // The fail-safe expires: nothing was ever recorded.
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
        let mut buf = [0u8; 64];
        assert_eq!(networks.save(&mut buf).unwrap(), None);
    }

    /// A trial that is not committed is taken back by the way back of the fail-safe, and a
    /// network that was added and never joined is not kept by a commit.
    #[test]
    fn what_is_not_committed_or_never_joined_is_not_kept() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        networks.reset().unwrap();
        work(&setup);

        networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap();
        networks.creds(HOME, &mut |_| {}).unwrap();
        block_on(control.connect(&wifi(PLACEHOLDER, &[]))).unwrap();
        assert_eq!(host.joined().as_deref(), Some(HOME));
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(host.joined(), None);
        assert_eq!(host.own(), Vec::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);

        networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap();
        networks.set_managed(true).unwrap();
        work(&setup);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        assert_eq!(host.own(), Vec::new());
        let mut buf = [0u8; 64];
        assert_eq!(networks.save(&mut buf).unwrap(), None);
    }

    /// A committed network that is removed is forgotten on the host with the commit, and
    /// stays when the removal is not committed. The list emptied with the last fabric
    /// leaves the host on its network.
    #[test]
    fn removing_follows_the_fail_safe_and_the_last_fabric_keeps_the_network() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        networks.reset().unwrap();
        work(&setup);
        let commission = |networks: &mut super::HostNetworks<'_>| {
            networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap();
            networks.creds(HOME, &mut |_| {}).unwrap();
            block_on(control.connect(&wifi(PLACEHOLDER, &[]))).unwrap();
            networks.set_managed(true).unwrap();
            work(&setup);
        };
        commission(&mut networks);
        let mut buf = [0u8; 64];
        let len = networks.save(&mut buf).unwrap().unwrap();
        let committed = buf[..len].to_vec();

        // Removed and not committed: the record is loaded again.
        assert_eq!(networks.remove(HOME).unwrap(), 0);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        networks.load(&committed).unwrap();
        work(&setup);
        assert_eq!(listed(&setup), [HOME.to_vec()]);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);

        // Removed and committed.
        networks.remove(HOME).unwrap();
        networks.set_managed(true).unwrap();
        let len = networks
            .save(&mut buf)
            .unwrap()
            .expect("a record without a network");
        assert_eq!(recorded(&buf[..len]), None);
        work(&setup);
        assert_eq!(host.own(), Vec::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);

        // The last fabric goes: the list is emptied, the host keeps its Wi-Fi, and the
        // node on a host with a network is a node on Ethernet.
        commission(&mut networks);
        networks.reset().unwrap();
        work(&setup);
        network.kick();
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
        assert_eq!(host.joined().as_deref(), Some(HOME));
    }

    /// Bytes that are no record are no network, whatever they are.
    #[test]
    fn a_record_is_read_tolerantly() {
        let mut buf = [0u8; 40];
        let len = record(Some(HOME), &mut buf).unwrap();
        assert_eq!(recorded(&buf[..len]), Some(HOME.to_vec()));
        let len = record(None, &mut buf).unwrap();
        assert_eq!(recorded(&buf[..len]), None);
        for bytes in [
            &[][..],
            &[1],
            &[1, 4, 1],
            &[2, 1, 65],
            &[1, 0, 65],
            &[1, 200],
        ] {
            assert_eq!(recorded(bytes), None, "{bytes:?}");
        }
        assert!(record(Some(HOME), &mut [0u8; 3]).is_err());
    }
}
