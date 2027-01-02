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
//! **A commit is owed until it is made.** rs-matter records the committed network when the
//! commissioning completes, whatever the network service of the host says to the commit.
//! A commit the backend could not make is therefore tried again while the node runs, and
//! nothing takes the trial back in the meantime: not a fail-safe that expires later, and
//! not a new attempt to join, which is refused until the commit is made. A node that starts
//! decides by its record: a trial the host is on for the network the record names is the
//! commit that was never made (the process ended between the two), and is committed; any
//! other trial is one nobody completed, and is taken back.
//!
//! **A commissioning can be completed before the join has returned.** The host is on the
//! network a moment before its network service says so, and a commissioner that finds the
//! node there completes at once. The network is committed then, and the trial is made
//! permanent when the join returns. When the join fails after all, what was committed before
//! counts again.
//!
//! **A join that failed leaves the commissioner its Bluetooth link.** When that link is lost,
//! before the failure or after it, nobody can complete the commissioning, and rs-matter ends
//! its fail-safe at once ([`HostNetCtl::may_have_network`]). It does not when the host had a
//! network of its own, when the trial could not be taken back or when that is not known, and
//! when rs-matter stopped waiting for the join: the host may be reachable then.
//!
//! **What the node is changes when the work is done.** While a command for the backend is
//! posted and not carried out, the node stays what it is: a host that is being taken off a
//! trial has a network for a moment longer, and would make a node on Ethernet of it for
//! that moment.
//!
//! **The password stays here.** rs-matter's store of networks would keep the password in
//! the node's storage and hand it to a manager that reconnects by itself; both are the
//! business of the network service of the host. So the password lives in this module's
//! memory, as a [`Secret`], from `AddOrUpdateWiFiNetwork` until the commit or the way back,
//! and goes nowhere but to the backend. What rs-matter is handed when it asks for the
//! credentials of a network is a placeholder: rs-matter logs what it connects to. The
//! record in the node's storage holds the name of the committed network and nothing else.
//!
//! **One attempt for one command.** Joining a host to a network is one attempt of the
//! backend, which waits and tries within it and takes its trial back when it fails. So a
//! failed `ConnectNetwork` is answered at once: rs-matter is told not to repeat it
//! ([`HostNetCtl::should_retry_connect`]). A commissioner that asks again gets a new join.
//! After a success the staged network is joined, and asking again joins nothing.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::Arc;

use embassy_time::{Duration, Instant, Timer};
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

/// How often the backend is asked whether it can do its work while the host has no
/// network and nothing is under way.
const PROBE_AGAIN: Duration = Duration::from_secs(30);

/// How often a commit the backend could not make is tried again.
const COMMIT_AGAIN: Duration = Duration::from_secs(15);

/// How often somebody who waits for the backend looks whether it is free.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// How long the address of a network that is taken back may take to go.
const ADDRESS_GOES: Duration = Duration::from_secs(2);

/// What the fail-safe context changed and nobody committed yet.
enum Staged {
    Unchanged,
    /// A network was added or updated.
    Network {
        ssid: Vec<u8>,
        password: Secret<Vec<u8>>,
        /// Whether the host joined it: a further `ConnectNetwork` has nothing to do.
        joined: bool,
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
    /// The node starts with a record: a trial for the network of the record is committed,
    /// any other is taken back.
    Recover,
}

/// What a command comes to for the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Commit,
    Revert,
    Forget,
}

/// A join for a `ConnectNetwork` that the backend has not answered yet.
struct Joining {
    /// Tells it from the join of a later attempt.
    number: u64,
    ssid: Vec<u8>,
    /// Whether the commissioning was completed meanwhile, and what was committed before.
    completed: Option<Before>,
}

/// The network that was committed before the one that replaced it.
struct Before(Option<Vec<u8>>);

struct Inner {
    /// Why the backend cannot do its work, as it said when it was last asked; `None`
    /// while it can.
    unusable: Option<WifiFault>,
    /// Whether the node is one on Wi-Fi right now.
    on_wifi: bool,
    /// The name of the network a commissioner gave the node and committed.
    committed: Option<Vec<u8>>,
    staged: Staged,
    /// Whether the host is on a network on trial.
    trial: bool,
    /// The join that is under way for the fail-safe context that is open or was completed.
    joining: Option<Joining>,
    /// How many joins there were.
    joins: u64,
    /// How many networks were staged: it tells whether the staged one is still the one a
    /// join was made for.
    stagings: u64,
    /// Why the last attempt to join, or what followed it, failed. It stays until the next
    /// attempt, whatever the backend says about itself meanwhile.
    fault: Option<WifiFault>,
    /// Whether the join of the `ConnectNetwork` that is being handled failed and left the host
    /// without a network, for certain.
    stranded: bool,
    /// What the last `ConnectNetwork` came to, and for which network.
    last: Option<(NetworkCommissioningStatusEnum, Vec<u8>)>,
    /// Whether the node's storage has a record of the networks.
    recorded: bool,
    /// The command the backend could not carry out and that is tried again: a commit, or
    /// the decision of a start.
    owed: Option<Command>,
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

    /// The attempt is over without being completed: its join is not one of the next attempt.
    /// A join whose commissioning was completed stays one.
    fn forget_join(&mut self) {
        self.joining.take_if(|joining| joining.completed.is_none());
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
    /// Whether the record of the node's storage was looked at: the first time is the
    /// start of the node, every later one a fail-safe that expired.
    started: Cell<bool>,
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
                unusable: probed.err(),
                on_wifi: true,
                committed: None,
                staged: Staged::Unchanged,
                trial: false,
                joining: None,
                joins: 0,
                stagings: 0,
                fault: None,
                stranded: false,
                last: None,
                recorded: false,
                owed: None,
            }),
            commands: RefCell::new(VecDeque::new()),
            posted: Notification::new(),
            started: Cell::new(false),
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
    ///
    /// While a command for the backend waits to be carried out, nothing changes: the host
    /// is about to be another one.
    pub(crate) fn settle(&self, host: &HostNetwork) -> bool {
        if !self.commands.borrow().is_empty() {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        let on_wifi = self.usable_backend
            && inner.unusable.is_none()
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
            // What keeps the backend from working now comes before what went wrong
            // the last time it worked.
            fault: inner.unusable.or(inner.fault),
        }
    }

    fn post(&self, command: Command) {
        // Without a backend nobody carries a command out, and nothing waits for one.
        if self.backend.is_none() {
            return;
        }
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

    /// Carries out what the hooks of the fail-safe posted, one after the other, tries a
    /// commit that is owed again, and asks a backend that could not do its work again
    /// while the host has no network. Never returns: the job ends when it is dropped with
    /// the node.
    pub(crate) async fn run(&self, host: &HostNetwork) -> Result<(), RsError> {
        let Some(backend) = &self.backend else {
            return core::future::pending().await;
        };
        loop {
            // The command stays in the queue until it is carried out: a handler waits for
            // an empty queue.
            let command = self.commands.borrow().front().copied();
            let Some(command) = command else {
                let pause = if self.inner.borrow().owed.is_some() {
                    COMMIT_AGAIN
                } else {
                    PROBE_AGAIN
                };
                select(self.posted.wait(), Timer::after(pause)).await;
                if !self.commands.borrow().is_empty() {
                    continue;
                }
                if self.pay(backend).await {
                    host.kick();
                    continue;
                }
                self.ask_again(backend, host).await;
                continue;
            };
            self.carry_out(backend, command).await;
            self.commands.borrow_mut().pop_front();
            host.kick();
        }
    }

    /// Whether the host has no network and nothing is under way with the backend: no
    /// trial, no network a commissioner named and has not committed, no command. That is
    /// when the backend is asked whether it can do its work, also one that could: a radio
    /// that is switched off, a network service that stopped or a right that was taken
    /// away shows, and goes away again, without a restart of the node.
    fn idle_without_network(&self, host: &HostNetwork) -> bool {
        let inner = self.inner.borrow();
        !host.online()
            && !inner.trial
            && inner.owed.is_none()
            && matches!(inner.staged, Staged::Unchanged)
            && self.commands.borrow().is_empty()
    }

    /// Asks the backend whether it can do its work, while the host has no network and
    /// nothing is under way. `None` when it was not asked, otherwise whether its answer
    /// is another one than the last, which is when it is logged.
    async fn ask_again(&self, backend: &Arc<dyn HostWifi>, host: &HostNetwork) -> Option<bool> {
        if !self.idle_without_network(host) {
            return None;
        }
        let _turn = self.turn(false).await;
        // Whoever had the backend meanwhile may have begun something.
        if !self.idle_without_network(host) {
            return None;
        }
        let changed = self.heard(backend.probe().await);
        if changed {
            host.kick();
        }
        Some(changed)
    }

    /// Takes what the backend said about itself, and says it once when it changed. What
    /// the last attempt to join came to is not touched. Returns whether it changed.
    fn heard(&self, probed: Result<(), WifiFault>) -> bool {
        let mut inner = self.inner.borrow_mut();
        let now = probed.err();
        if now == inner.unusable {
            return false;
        }
        match now {
            None => log::info!("the network service of the host can be used now"),
            Some(fault) => log::warn!(
                "the network service of the host cannot set up the Wi-Fi now: {fault}; it is \
                 asked again"
            ),
        }
        inner.unusable = now;
        true
    }

    /// Tries what is owed again, and returns whether something was.
    async fn pay(&self, backend: &Arc<dyn HostWifi>) -> bool {
        let owed = self.inner.borrow().owed;
        let Some(owed) = owed else {
            return false;
        };
        self.carry_out(backend, owed).await;
        true
    }

    /// Carries out one command with the backend.
    async fn carry_out(&self, backend: &Arc<dyn HostWifi>, command: Command) {
        let _turn = self.turn(false).await;
        let owed = self.inner.borrow().owed;
        let step = match (command, owed) {
            (Command::Forget, _) => Step::Forget,
            // While a commit is owed there is no newer trial that could be taken back:
            // the trial on the host is the network of the record.
            (Command::Commit, _) | (Command::Revert, Some(Command::Commit)) => Step::Commit,
            (Command::Recover, _) | (Command::Revert, Some(Command::Recover)) => {
                let committed = self.inner.borrow().committed.clone();
                match backend.joined().await {
                    Ok(Some(on)) if on.trial && Some(&on.ssid) == committed.as_ref() => {
                        Step::Commit
                    }
                    Ok(_) => Step::Revert,
                    Err(fault) => {
                        if owed.is_none() {
                            log::warn!(
                                "the network service of the host could not be asked for \
                                 the Wi-Fi it is on: {fault}; it is asked again"
                            );
                        }
                        let mut inner = self.inner.borrow_mut();
                        inner.owed = Some(Command::Recover);
                        inner.fault = Some(fault);
                        return;
                    }
                }
            }
            (Command::Revert, _) => Step::Revert,
        };
        let done = match step {
            Step::Commit => backend.commit().await,
            Step::Revert => backend.revert().await,
            Step::Forget => backend.forget().await,
        };
        let mut inner = self.inner.borrow_mut();
        match (step, done) {
            (Step::Commit, Ok(())) => {
                log::info!("the Wi-Fi the commissioner gave the host is permanent now");
                inner.owed = None;
                inner.fault = None;
            }
            (Step::Commit, Err(fault)) => {
                if owed.is_none() {
                    log::warn!(
                        "the Wi-Fi of the host was not made permanent: {fault}; it is \
                         tried again"
                    );
                }
                inner.owed = Some(Command::Commit);
                inner.fault = Some(fault);
            }
            (Step::Revert, Ok(())) => {
                inner.owed = None;
                // Also where the trial began after the way back was asked for: the
                // commissioner was gone while the host was still joining.
                inner.trial = false;
            }
            (_, Ok(())) => inner.owed = None,
            (_, Err(fault)) => {
                log::warn!(
                    "the Wi-Fi of the host was not {}: {fault}",
                    if step == Step::Forget {
                        "removed"
                    } else {
                        "put back as it was"
                    }
                );
                inner.owed = None;
                inner.fault = Some(fault);
            }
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

    /// Whether a host that had no network before a join has none after the join failed for the
    /// reason `fault`, and will not get onto the one it was to join.
    ///
    /// A backend takes the trial back before it says that a join failed. When it could not,
    /// because the network service is gone or refuses it, the host may still get onto the
    /// network: that is no for an answer, and so is a backend that cannot tell.
    async fn is_stranded(
        backend: &Arc<dyn HostWifi>,
        host: &HostNetwork,
        fault: WifiFault,
    ) -> bool {
        if fault == WifiFault::ServiceUnreachable {
            return false;
        }
        if backend
            .joined()
            .await
            .map_or(true, |on| on.is_some_and(|on| on.trial))
        {
            return false;
        }
        let end = Instant::now() + ADDRESS_GOES;
        loop {
            host.look();
            if !host.online() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            Timer::after(LOOK_AGAIN).await;
        }
    }

    /// Joins the network that is staged, for the `ConnectNetwork` command.
    async fn connect(&self, host: &HostNetwork) -> Result<(), WifiFault> {
        let Some(backend) = &self.backend else {
            return Err(WifiFault::NotSupported);
        };
        let (credentials, staging) = {
            let inner = self.inner.borrow();
            let credentials = match &inner.staged {
                Staged::Network { joined: true, .. } => return Ok(()),
                Staged::Network { ssid, password, .. } => Some(WifiCredentials {
                    ssid: ssid.clone(),
                    password: password.clone(),
                }),
                Staged::Unchanged | Staged::Removed => None,
            };
            (credentials, inner.stagings)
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
        let attempt = Attempt::begin(self, ssid.clone());
        // A join begins with taking back the trial before it, and a commit that is owed
        // is such a trial: it is made first, or the join is refused.
        while !self.commands.borrow().is_empty() {
            select(self.freed.wait(), Timer::after(LOOK_AGAIN)).await;
        }
        self.pay(backend).await;
        let owed = {
            let inner = self.inner.borrow();
            inner.owed.map(|_| inner.fault.unwrap_or(WifiFault::Failed))
        };
        let (joined, stranded) = if let Some(fault) = owed {
            (Err(fault), false)
        } else {
            let _turn = self.turn(true).await;
            // The trial before this one goes with it; any other network is the host's own.
            host.look();
            let had_network = host.online() && !self.inner.borrow().trial;
            log::info!("joining the Wi-Fi a commissioner gave the host, on trial");
            let joined = backend.connect(credentials).await;
            let stranded = match joined {
                Err(fault) if !had_network => Self::is_stranded(backend, host, fault).await,
                _ => false,
            };
            (joined, stranded)
        };
        let completed = attempt.end(joined.is_ok());
        let mut inner = self.inner.borrow_mut();
        inner.stranded = stranded;
        match joined {
            Ok(()) => {
                log::info!("the host joined the Wi-Fi");
                // Nothing takes back what is completed: the job makes it permanent.
                inner.trial = !completed;
                if completed {
                    inner.owed = Some(Command::Commit);
                    self.posted.notify();
                }
                inner.fault = None;
                // Not when the network was staged anew or taken back meanwhile.
                if inner.stagings == staging
                    && let Staged::Network { joined, .. } = &mut inner.staged
                {
                    *joined = true;
                }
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

/// One join for a `ConnectNetwork`, from the command to the answer of the backend. Dropped
/// before its end, as rs-matter does when a join takes too long, it failed.
struct Attempt<'a> {
    setup: &'a WifiSetup,
    number: u64,
}

impl<'a> Attempt<'a> {
    fn begin(setup: &'a WifiSetup, ssid: Vec<u8>) -> Self {
        let mut inner = setup.inner.borrow_mut();
        inner.joins += 1;
        let number = inner.joins;
        inner.joining = Some(Joining {
            number,
            ssid,
            completed: None,
        });
        Self { setup, number }
    }

    /// The backend answered, and the host is on the network (`joined`) or it is not. Returns
    /// whether the commissioning was completed meanwhile and the network is to be made
    /// permanent.
    fn end(&self, joined: bool) -> bool {
        let mut inner = self.setup.inner.borrow_mut();
        let number = self.number;
        let Some(joining) = inner.joining.take_if(|joining| joining.number == number) else {
            return false;
        };
        let Some(Before(before)) = joining.completed else {
            return false;
        };
        if !joined && inner.committed.as_ref() == Some(&joining.ssid) {
            log::warn!(
                "the commissioning was completed, and the host did not stay on the Wi-Fi of the \
                 commissioner; it is not kept"
            );
            inner.committed = before;
        }
        joined
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.end(false);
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
        // A `ConnectNetwork` begins: nothing is known about its join yet.
        inner.stranded = false;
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
            joined: false,
        };
        inner.stagings += 1;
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
                } else if inner
                    .joining
                    .as_ref()
                    .is_some_and(|joining| joining.ssid == ssid)
                {
                    let before = Before(inner.committed.replace(ssid));
                    if let Some(joining) = &mut inner.joining {
                        joining.completed = Some(before);
                    }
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
        inner.recorded = false;
        inner.forget_join();
        drop(inner);
        self.0.started.set(true);
        self.0.post(Command::Revert);
        Ok(())
    }

    /// The record of the node's storage: at the start, and when the fail-safe expires.
    /// What is staged goes. When the fail-safe expires a trial is taken back; at the start
    /// the record decides what becomes of a trial that is found.
    fn load(&mut self, data: &[u8]) -> Result<(), NetworksError> {
        let mut inner = self.0.inner.borrow_mut();
        inner.committed = recorded(data);
        inner.staged = Staged::Unchanged;
        inner.trial = false;
        inner.recorded = true;
        inner.forget_join();
        drop(inner);
        let start = !self.0.started.replace(true);
        self.0.post(if start {
            Command::Recover
        } else {
            Command::Revert
        });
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

    fn may_have_network(&self) -> bool {
        !self.setup.inner.borrow().stranded
    }

    /// Never: the backend has waited and tried within the one join, and another join would
    /// keep the commissioner waiting for the same answer.
    fn should_retry_connect(&self) -> bool {
        false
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
    use matter_rs_engine::{HostWifi as _, HostWifiSetup, WifiFault};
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

    /// Does what the job does with what was posted.
    fn work(setup: &WifiSetup) {
        let backend = setup.backend.as_ref().expect("a backend");
        loop {
            let Some(command) = setup.commands.borrow().front().copied() else {
                return;
            };
            block_on(setup.carry_out(backend, command));
            setup.commands.borrow_mut().pop_front();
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

    /// Joins `HOME` on trial through the views of `setup`.
    fn join(setup: &WifiSetup, network: &HostNetwork) {
        let mut networks = setup.networks();
        assert_eq!(networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap(), 0);
        networks.creds(HOME, &mut |_| {}).unwrap();
        block_on(setup.controller(network).connect(&wifi(PLACEHOLDER, &[])))
            .expect("the host joins");
    }

    /// A backend that could do its work is asked again while the host has no network and
    /// nothing is under way: what keeps it from working shows without a restart of the
    /// node and goes away by itself, each said once. What the last attempt to join came
    /// to stays until the next attempt.
    fn a_backend_is_asked_again(
        backend: Arc<dyn matter_rs_engine::HostWifi>,
        online: Arc<dyn Fn() -> bool + Send + Sync>,
        break_it: &dyn Fn(bool),
        broken: WifiFault,
    ) {
        let network = HostNetwork::new(
            &Interfaces::default(),
            &crate::contract_on_rsmatter::network(),
            Some(online),
        );
        let setup = WifiSetup::new(Some(Arc::clone(&backend)), Ok(()));
        setup.settle(&network);
        assert!(setup.is_on_wifi());
        let ask = || block_on(setup.ask_again(&backend, &network));
        let fault = || setup.state(&network).fault;
        assert_eq!(ask(), Some(false), "a backend that works is news");
        assert_eq!(fault(), None);

        // It stops working: named once, and the node is no node on Wi-Fi meanwhile.
        break_it(true);
        assert_eq!(ask(), Some(true));
        assert_eq!(ask(), Some(false), "the same fault is said again");
        assert_eq!(fault(), Some(broken));
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
        setup.settle(&network);
        assert!(!setup.is_on_wifi());
        break_it(false);
        assert_eq!(ask(), Some(true));
        assert_eq!(ask(), Some(false));
        assert_eq!(fault(), None);
        setup.settle(&network);
        assert!(setup.is_on_wifi());

        // A join that failed is remembered over every answer of the backend.
        let mut networks = setup.networks();
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(
            networks
                .add_or_update(&wifi(HOME, b"not-the-password"))
                .unwrap(),
            0
        );
        networks.creds(HOME, &mut |_| {}).unwrap();
        assert!(block_on(setup.controller(&network).connect(&wifi(PLACEHOLDER, &[]))).is_err());
        assert_eq!(fault(), Some(WifiFault::AuthFailed));
        // While a commissioner has named a network, the backend is left alone.
        break_it(true);
        assert_eq!(ask(), None);
        assert_eq!(fault(), Some(WifiFault::AuthFailed));
        break_it(false);
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(ask(), Some(false));
        assert_eq!(fault(), Some(WifiFault::AuthFailed), "a probe wiped it");
        break_it(true);
        assert_eq!(ask(), Some(true));
        assert_eq!(fault(), Some(broken));
        break_it(false);
        assert_eq!(ask(), Some(true));
        assert_eq!(fault(), Some(WifiFault::AuthFailed));

        // A trial: the backend is not asked, whatever it would say.
        join(&setup, &network);
        assert_eq!(fault(), None, "the next attempt did not clear the last");
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Trial);
        break_it(true);
        assert_eq!(ask(), None, "asked in the middle of a trial");
        assert_eq!(fault(), None);
        break_it(false);
        networks.reset().unwrap();
        work(&setup);
    }

    #[test]
    fn a_backend_that_stops_working_is_named_and_comes_back() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let judge = host.clone();
        a_backend_is_asked_again(
            host.backend(),
            Arc::new(move || judge.has_network()),
            &|broken| host.set_fault(broken.then_some(WifiFault::ServiceUnreachable)),
            WifiFault::ServiceUnreachable,
        );

        // A host with a network is not asked.
        let host = FakeHost::new();
        host.set_wired(true);
        let (network, setup) = bench(&host);
        let backend = setup.backend.clone().expect("a backend");
        host.set_fault(Some(WifiFault::ServiceUnreachable));
        assert_eq!(block_on(setup.ask_again(&backend, &network)), None);
        assert_eq!(setup.state(&network).fault, None);
    }

    /// The same with the backend for `NetworkManager`, whose Wi-Fi is switched off.
    #[cfg(all(feature = "host-wifi-nm", target_os = "linux"))]
    #[test]
    fn a_radio_network_manager_switched_off_is_named_and_comes_back() {
        let nm = Arc::new(crate::host_wifi_nm::fake::FakeNm::start());
        nm.put_on_air(HOME, Some(PASSWORD), -40);
        let judge = Arc::clone(&nm);
        a_backend_is_asked_again(
            Arc::new(nm.backend()),
            Arc::new(move || judge.joined().is_some()),
            &|broken| nm.switch_radio(!broken),
            WifiFault::RadioOff,
        );
    }

    /// The same with the backend for `wpa_supplicant`, whose radio is blocked.
    #[cfg(all(feature = "host-wifi-wpa", target_os = "linux"))]
    #[test]
    fn a_radio_that_is_blocked_under_wpa_supplicant_is_named_and_comes_back() {
        let wpa = Arc::new(crate::host_wifi_wpa::fake::FakeWpa::start());
        wpa.put_on_air(HOME, Some(PASSWORD), -40);
        let judge = Arc::clone(&wpa);
        a_backend_is_asked_again(
            Arc::new(wpa.backend()),
            Arc::new(move || judge.joined().is_some()),
            &|broken| wpa.switch_radio(!broken),
            WifiFault::RadioOff,
        );
    }

    /// A commit the backend cannot make is owed: it is tried again until it is made, a
    /// fail-safe that expires in the meantime takes nothing back, and a new join is
    /// refused while the network of the record is not safe.
    #[test]
    fn a_commit_that_fails_is_owed_until_it_is_made() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        host.put_on_air(b"unit-attic", Some(PASSWORD), -50);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let backend = setup.backend.clone().expect("a backend");
        let mut networks = setup.networks();
        networks.reset().unwrap();
        work(&setup);
        join(&setup, &network);

        host.set_fault(Some(WifiFault::ServiceUnreachable));
        networks.set_managed(true).unwrap();
        let mut buf = [0u8; 64];
        let len = networks.save(&mut buf).unwrap().expect("a record");
        work(&setup);
        assert_eq!(recorded(&buf[..len]), Some(HOME.to_vec()));
        assert_eq!(
            host.own(),
            [(HOME.to_vec(), false)],
            "nothing was committed"
        );
        assert_eq!(
            setup.state(&network).fault,
            Some(WifiFault::ServiceUnreachable)
        );

        // Tried again in vain: still owed.
        assert!(block_on(setup.pay(&backend)));
        assert_eq!(host.own(), [(HOME.to_vec(), false)]);

        // The fail-safe of a later session expires: the record is loaded again, and
        // the trial, which is the network of the record, stays.
        host.set_fault(None);
        networks.load(&buf[..len]).unwrap();
        host.set_fault(Some(WifiFault::ServiceUnreachable));
        work(&setup);
        host.set_fault(None);
        assert_eq!(
            host.own(),
            [(HOME.to_vec(), false)],
            "the trial was taken back"
        );

        // A join of another network would begin with taking the trial back: refused.
        host.set_fault(Some(WifiFault::ServiceUnreachable));
        networks.remove(HOME).unwrap();
        assert_eq!(
            networks
                .add_or_update(&wifi(b"unit-attic", PASSWORD))
                .unwrap(),
            0
        );
        networks.creds(b"unit-attic", &mut |_| {}).unwrap();
        assert!(block_on(setup.controller(&network).connect(&wifi(PLACEHOLDER, &[]))).is_err());
        host.set_fault(None);
        assert_eq!(host.own(), [(HOME.to_vec(), false)]);

        // The backend works again: what would take a trial back makes the commit that
        // is owed, and nothing is owed any more.
        networks.load(&buf[..len]).unwrap();
        work(&setup);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
        assert_eq!(setup.state(&network).fault, None);
        assert!(!block_on(setup.pay(&backend)), "something is still owed");
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Joined);
    }

    /// A node that starts decides by its record what becomes of a trial an earlier run
    /// left: the trial for the network of the record is the commit that was never made,
    /// any other trial is taken back.
    #[test]
    fn at_a_start_the_record_decides_about_a_trial() {
        let mut buf = [0u8; 64];
        let len = record(Some(HOME), &mut buf).unwrap();
        let trial = |ssid: &[u8]| {
            let host = FakeHost::new();
            host.put_on_air(HOME, Some(PASSWORD), -40);
            host.put_on_air(b"unit-attic", Some(PASSWORD), -50);
            let earlier = host.backend();
            block_on(earlier.connect(matter_rs_engine::WifiCredentials::new(ssid, PASSWORD)))
                .expect("a trial");
            host
        };

        // The process ended between the record and the commit.
        let host = trial(HOME);
        let (network, setup) = bench(&host);
        setup.networks().load(&buf[..len]).unwrap();
        work(&setup);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Joined);

        // A trial for another network than the one of the record.
        let host = trial(b"unit-attic");
        let (_network, setup) = bench(&host);
        setup.networks().load(&buf[..len]).unwrap();
        work(&setup);
        assert_eq!(host.own(), Vec::new());

        // A trial and no record at all.
        let host = trial(HOME);
        let (_network, setup) = bench(&host);
        setup.networks().reset().unwrap();
        work(&setup);
        assert_eq!(host.own(), Vec::new());

        // A network service that cannot be asked at the start is asked again, and the
        // trial is neither lost nor kept by chance.
        let host = trial(HOME);
        let (_network, setup) = bench(&host);
        let backend = setup.backend.clone().expect("a backend");
        host.set_fault(Some(WifiFault::ServiceUnreachable));
        setup.networks().load(&buf[..len]).unwrap();
        work(&setup);
        host.set_fault(None);
        assert_eq!(host.own(), [(HOME.to_vec(), false)]);
        assert!(block_on(setup.pay(&backend)));
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);

        // The second time the record is loaded is a fail-safe that expired: a trial of
        // this run is taken back even when it is for the network of the record.
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.networks().load(&buf[..len]).unwrap();
        work(&setup);
        setup.settle(&network);
        join(&setup, &network);
        assert_eq!(host.own(), [(HOME.to_vec(), false)]);
        setup.networks().load(&buf[..len]).unwrap();
        work(&setup);
        assert_eq!(host.own(), Vec::new());
    }

    /// The attempt ends while the host is still joining: the way back is done after the
    /// join, and leaves no trial, neither on the host nor in what the node says about it.
    #[test]
    fn a_join_that_outlives_its_attempt_leaves_no_trial() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        networks.reset().unwrap();
        work(&setup);
        networks.add_or_update(&wifi(HOME, PASSWORD)).unwrap();
        networks.creds(HOME, &mut |_| {}).unwrap();

        host.hold_joins(true);
        let controller = setup.controller(&network);
        let credentials = wifi(PLACEHOLDER, &[]);
        block_on(async {
            let mut joining = std::pin::pin!(controller.connect(&credentials));
            assert!(
                embassy_time::with_timeout(embassy_time::Duration::from_millis(50), &mut joining)
                    .await
                    .is_err()
            );
            setup.networks().reset().unwrap();
            host.hold_joins(false);
            joining.await.expect("the host joins");
        });
        work(&setup);
        assert_eq!(host.own(), Vec::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
        setup.settle(&network);
        assert!(setup.is_on_wifi());
    }

    /// A failed join leaves the host without a network for certain, or it may have one: its own
    /// from before or from a cable, or the one it was to join where nobody can say that the
    /// trial is gone.
    #[test]
    fn a_failed_join_says_whether_the_host_may_have_a_network() {
        type Case = (&'static str, bool, fn(&FakeHost));
        let wrong = wifi(HOME, b"unit-home-wrong");
        let cases: [Case; 5] = [
            ("refused", false, |_| {}),
            ("out of range", false, |host| host.take_off_air(HOME)),
            ("no address", false, |host| host.give_no_address(HOME)),
            ("a cable", true, |host| host.set_wired(true)),
            ("the service is gone", true, |host| {
                host.set_fault(Some(WifiFault::ServiceUnreachable));
            }),
        ];
        for (what, may, meanwhile) in cases {
            let host = FakeHost::new();
            host.put_on_air(HOME, Some(PASSWORD), -40);
            let (network, setup) = bench(&host);
            setup.networks().reset().unwrap();
            work(&setup);
            setup.settle(&network);
            while_joining(&host, &network, &setup, &wrong, || meanwhile(&host)).unwrap_err();
            let controller = setup.controller(&network);
            assert_eq!(controller.may_have_network(), may, "{what}");

            // The next join is another one.
            setup.networks().creds(HOME, &mut |_| {}).unwrap();
            assert!(controller.may_have_network(), "{what}");
        }
    }

    /// Runs `meanwhile` while the host is joining `HOME`, and then lets the join come to its
    /// end.
    fn while_joining(
        host: &FakeHost,
        network: &HostNetwork,
        setup: &WifiSetup,
        given: &WirelessCreds<'_>,
        meanwhile: impl FnOnce(),
    ) -> Result<(), rs_matter::dm::clusters::net_comm::NetCtlError> {
        let mut networks = setup.networks();
        networks.add_or_update(given).unwrap();
        networks.creds(HOME, &mut |_| {}).unwrap();
        host.hold_joins(true);
        let controller = setup.controller(network);
        let credentials = wifi(PLACEHOLDER, &[]);
        block_on(async {
            let mut joining = std::pin::pin!(controller.connect(&credentials));
            assert!(
                embassy_time::with_timeout(embassy_time::Duration::from_millis(50), &mut joining)
                    .await
                    .is_err()
            );
            meanwhile();
            host.hold_joins(false);
            joining.await
        })
    }

    /// The commissioning is completed before the join returns. The network is the committed one
    /// from then on, and when the join fails after all, it is not.
    #[test]
    fn a_join_that_fails_after_the_commissioning_is_not_kept() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.networks().reset().unwrap();
        work(&setup);
        setup.settle(&network);

        while_joining(&host, &network, &setup, &wifi(HOME, PASSWORD), || {
            setup.networks().set_managed(true).unwrap();
            assert_eq!(listed(&setup), [HOME.to_vec()]);
            assert_eq!(setup.state(&network).setup, HostWifiSetup::Joined);
            host.take_off_air(HOME);
        })
        .unwrap_err();
        assert_eq!(setup.inner.borrow().owed, None);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        assert_eq!(host.own(), Vec::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
    }

    /// The commissioning is completed before the join returns, and then a fail-safe expires or
    /// the last fabric is removed: what is completed is not taken back.
    #[test]
    fn a_way_back_during_the_join_leaves_what_is_completed() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.networks().reset().unwrap();
        work(&setup);
        setup.settle(&network);

        while_joining(&host, &network, &setup, &wifi(HOME, PASSWORD), || {
            setup.networks().set_managed(true).unwrap();
            setup.networks().reset().unwrap();
        })
        .unwrap();
        work(&setup);
        assert_eq!(host.own(), [(HOME.to_vec(), true)]);
    }

    /// While the backend still takes a trial back, the node stays what it is: the host
    /// has the network of the trial for a moment longer, and a node that looked at it
    /// then would be one on Ethernet for that moment.
    #[test]
    fn the_node_stays_what_it_is_until_a_trial_is_taken_back() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        networks.reset().unwrap();
        work(&setup);
        join(&setup, &network);
        network.kick();
        assert!(host.has_network());
        assert!(!setup.settle(&network));
        assert!(setup.is_on_wifi());

        // The fail-safe expires: the trial is not the node's any more, and the host is
        // still on it.
        networks.reset().unwrap();
        assert!(
            host.has_network(),
            "the trial is gone before it was taken back"
        );
        assert!(
            !setup.settle(&network),
            "the node changed while the host is changed"
        );
        assert!(setup.is_on_wifi());
        work(&setup);
        assert!(!host.has_network());
        assert!(!setup.settle(&network));
        assert!(setup.is_on_wifi());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
    }

    /// A node that was given no backend has nobody to carry out what the hooks of the
    /// fail-safe post: nothing is posted, and the node is settled as one on Ethernet.
    #[test]
    fn without_a_backend_nothing_waits_to_be_carried_out() {
        let host = FakeHost::new();
        host.set_wired(true);
        let (network, _) = bench(&host);
        let setup = WifiSetup::new(None, Ok(()));
        setup.networks().reset().unwrap();
        setup.networks().load(&[]).unwrap();
        assert!(setup.commands.borrow().is_empty());
        assert!(setup.settle(&network), "the node did not settle");
        assert!(!setup.is_on_wifi());
    }

    /// A join that fails is named and leaves nothing, and is not to be repeated; the next
    /// `ConnectNetwork` joins again and can succeed. The way back of the fail-safe leaves
    /// the node as it was.
    #[test]
    fn a_failed_join_is_final_and_the_next_command_joins_again() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        assert!(!control.should_retry_connect());
        networks.reset().unwrap();
        work(&setup);
        networks
            .add_or_update(&wifi(HOME, b"unit-wrong-password"))
            .unwrap();
        networks.creds(HOME, &mut |_| {}).unwrap();
        assert!(block_on(control.connect(&wifi(PLACEHOLDER, &[]))).is_err());
        assert_eq!(joins(&host), 1);
        assert_eq!(
            control.last_networking_status().unwrap(),
            Some(NetworkCommissioningStatusEnum::AuthFailure)
        );
        assert_eq!(setup.state(&network).fault, Some(WifiFault::AuthFailed));
        assert_eq!(host.own(), Vec::new());

        // The same credentials, and the network takes them now.
        host.put_on_air(HOME, Some(b"unit-wrong-password"), -40);
        networks.creds(HOME, &mut |_| {}).unwrap();
        block_on(control.connect(&wifi(PLACEHOLDER, &[]))).expect("the host joins");
        assert_eq!(joins(&host), 2);
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Trial);

        // The fail-safe expires: nothing was ever recorded.
        networks.reset().unwrap();
        work(&setup);
        assert_eq!(listed(&setup), Vec::<Vec<u8>>::new());
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Offered);
        let mut buf = [0u8; 64];
        assert_eq!(networks.save(&mut buf).unwrap(), None);
    }

    /// A `ConnectNetwork` after a success joins nothing: the host is on the network. A
    /// network that is staged anew, or again after the way back, is joined.
    #[test]
    fn a_joined_network_is_not_joined_again() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.settle(&network);
        let mut networks = setup.networks();
        let control = setup.controller(&network);
        networks.reset().unwrap();
        work(&setup);
        join(&setup, &network);
        for _ in 0..2 {
            networks.creds(HOME, &mut |_| {}).unwrap();
            block_on(control.connect(&wifi(PLACEHOLDER, &[]))).expect("still joined");
        }
        assert_eq!(joins(&host), 1);
        assert_eq!(setup.state(&network).setup, HostWifiSetup::Trial);
        assert_eq!(
            control.last_networking_status().unwrap(),
            Some(NetworkCommissioningStatusEnum::Success)
        );

        join(&setup, &network);
        assert_eq!(joins(&host), 2, "staged anew");
        networks.reset().unwrap();
        work(&setup);
        join(&setup, &network);
        assert_eq!(joins(&host), 3, "staged after the way back");
    }

    /// The network that is staged while the host joins is not the joined one.
    #[test]
    fn a_network_staged_during_a_join_is_joined_itself() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let (network, setup) = bench(&host);
        setup.networks().reset().unwrap();
        work(&setup);
        setup.settle(&network);

        while_joining(&host, &network, &setup, &wifi(HOME, PASSWORD), || {
            let mut networks = setup.networks();
            networks.add_or_update(&wifi(HOME, b"unit-other")).unwrap();
        })
        .unwrap();
        setup.networks().creds(HOME, &mut |_| {}).unwrap();
        let next = block_on(setup.controller(&network).connect(&wifi(PLACEHOLDER, &[])));
        assert!(next.is_err(), "the other password was never tried");
        assert_eq!(joins(&host), 2);
    }

    /// How often the host was told to join.
    fn joins(host: &FakeHost) -> usize {
        host.calls()
            .iter()
            .filter(|call| **call == "connect")
            .count()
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
