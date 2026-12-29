//! The controller of the running service (Cargo feature `role-controller`, `mode =
//! "controller"`).
//!
//! In controller mode the node keeps every bridge function and also holds a fabric of its
//! own, into which it commissions Matter devices. This module is the service's side of it:
//!
//! - [`ControllerService`] is the one interface an operator reaches the controller through.
//!   [`ControllerService::call`] takes a [`Request`] and answers with a JSON value or a
//!   [`Failure`]; the control socket (`matter-rs nodes`) and the management API both call
//!   it, so they do the same.
//! - The node registry of `matter-rs-controller` (structure and last values of every
//!   commissioned node, one subscription per node) is owned by one task, the actor
//!   ([`actor`]), which also runs the one commissioning there is at a time.
//! - [`trust`] wires in the attestation trust roots: the configured directory, the cache
//!   and the ledger, fetched without delaying the node.
//! - [`updates`] finds firmware updates for the nodes, in the ledger and in a folder of the
//!   operator, and installs one when it is asked for.
//! - [`Host`] starts and stops the lot.
//! - `outward` shows the nodes to the adapters (the picture the MQTT adapter mirrors) and
//!   carries out what they ask the devices for; [`bridged`] is the built-in adapter that
//!   bridges the switched-on parts on to the fabrics the node itself is on, and writes down
//!   in [`outcome`] what became of each.
//!
//! # Isolation
//!
//! Nothing here can take the bridge down. A controller that cannot start (a fabric that
//! cannot be read, a registry whose list of nodes is corrupt) is reported in the log and in
//! the state, and every request is answered with
//! [`ErrorCode::ControllerUnavailable`](crate::control::protocol::ErrorCode) and the reason;
//! the node, the adapters and the bridged devices run as in bridge mode. A storage that
//! stops taking writes and a ledger that cannot be reached are reported the same way while
//! the controller goes on with what it has.
//!
//! # Waiting
//!
//! The engine bounds how many requests talk to devices at once and lets further ones wait
//! in order, without a timeout of their own. So everything here that waits for the engine
//! waits for a bounded time: a discovery for its window and a margin, a commissioning for
//! [`COMMISSION_TIMEOUT`], a removal for as long as its caller asked, a request about a
//! device's commissioning window or its administrators for [`DEVICE_TIMEOUT`]. A discovery that is
//! given up is dropped, which the engine honours while it waits. A commissioning is
//! cancelled explicitly: once it has begun, dropping its future would not stop it.
//!
//! # Bluetooth
//!
//! A device that is not on a network yet is found and commissioned over Bluetooth, where the
//! build has it (Cargo feature `ble`) and the configuration switches it on ([`Radio`]). The
//! radio is the engine's; this module only says where to look and which network to offer.
//! Nothing here depends on a radio being there: the state asks the engine every time it is
//! read and names why Bluetooth cannot be used (not built, not switched on, no adapter, a
//! Bluetooth service that does not answer or does not let the service in), a search over
//! both ways goes on over the network, and only a request for Bluetooth alone fails, with
//! that reason. Nothing is remembered, so an adapter that is plugged in later is used.
//!
//! # Secrets
//!
//! The pairing code enters as a [`Secret`] and goes to the engine
//! and nowhere else. So does the Wi-Fi network a device found over Bluetooth is given: its
//! name and its password are in no log line, no answer and no state. Attribute values leave through the answer to a node request only. The
//! log names nodes, states, steps and counts: an engine event that carries a report is
//! logged by its kind, never formatted.
//!
//! The pairing codes of a commissioning window the controller opens on a device come from
//! the engine as secrets and leave in the answer to the request that opened the window,
//! once. They are not kept, not logged and not in the state; the log says that a window was
//! opened, on which node and for how long.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use matter_rs_adapter_api::controlled::ControlledHub;
use matter_rs_controller::AdminConfirmation;
use matter_rs_controller::subscription::Timer;
use matter_rs_engine::{
    AttestationFinding, AttestationPolicy, BluetoothFault, BluetoothState, BoxFuture,
    CommissionableFilter, CommissioningOptions, CommissioningStep, ControllerFabricInfo,
    ControllerRunning, Discriminator, FabricIndex, NetworkCredentials, NodeId, ProductId,
    SearchOver, Secret, Storage, VendorId,
};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::control::protocol::{
    DEFAULT_BLUETOOTH_DISCOVER_WINDOW, DEFAULT_DISCOVER_WINDOW, ErrorCode, ExposureArgs, Failure,
    MAX_WINDOW_MINUTES, MIN_WINDOW_MINUTES, Over, Request, WifiArgs,
};

mod actor;
pub(crate) mod bridged;
#[cfg(feature = "groups")]
mod groups;
#[cfg(not(feature = "groups"))]
#[path = "no_groups.rs"]
mod groups;
pub(crate) mod outcome;
mod outward;
#[cfg(test)]
mod tests;
#[cfg(feature = "thread")]
pub(crate) mod thread;
pub(crate) mod trust;
pub(crate) mod updates;
mod view;

/// The controller's own node id on its fabric.
pub(crate) const OWN_NODE: NodeId = NodeId::new(1);

/// How long a commissioning may take before the service cancels it. A commissioning on the
/// IP network takes some tens of seconds; the device's own fail-safe is shorter than this.
pub(crate) const COMMISSION_TIMEOUT: Duration = Duration::from_secs(180);

/// How long the state waits for the engine to say whether Bluetooth can be used. The engine
/// asks the Bluetooth service of the system, which answers at once or not at all.
const BLUETOOTH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a request waits for the actor: it answers from memory.
const ACTOR_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a request about a device's commissioning window or its administrators waits for
/// the device. The engine gives an absent device up earlier and says that it is unreachable;
/// this bounds the wait for a turn in the engine as well.
pub(crate) const DEVICE_TIMEOUT: Duration = Duration::from_secs(60);

/// What a discovery may take beyond its window before it is given up.
const DISCOVER_MARGIN: Duration = Duration::from_secs(20);

/// How many discoveries run at the same time. The engine has four places for
/// commissionings and discoveries; with two discoveries at most, the one commissioning
/// always finds a place at once.
const DISCOVERIES: usize = 2;

/// How long the controller gets to stop: to cancel a commissioning, end the removals and
/// write the registry. Well inside the service's own limit for the whole shutdown.
const STOP_TIMEOUT: Duration = Duration::from_secs(6);

/// How many ended removals the state lists.
const RECENT_REMOVALS: usize = 16;

/// What the configuration says about the controller.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// The most nodes the registry holds.
    pub(crate) max_nodes: usize,
    /// The longest time without a report the registry asks its devices for.
    pub(crate) report_interval: Duration,
    /// The label of the controller's fabric on its devices; empty leaves their labels alone.
    pub(crate) fabric_label: String,
    /// Which attestation findings a commissioning accepts.
    pub(crate) policy: AttestationPolicy,
    /// Whether the controller has a Bluetooth radio to look for devices with.
    pub(crate) radio: Radio,
    /// The Wi-Fi network a device found over Bluetooth is given when its commissioning
    /// names none. Its `Debug` output shows neither the name nor the password.
    pub(crate) wifi: Option<NetworkCredentials>,
    /// Where firmware updates for the nodes are looked for, and the limits.
    pub(crate) updates: updates::Settings,
    /// The radios other machines lend, where the configuration accepts them.
    #[cfg(feature = "ble-proxy")]
    pub(crate) lent: Option<crate::lent_radio::LentRadios>,
    /// The Thread networks the controller knows, where the build and the configuration
    /// have them.
    pub(crate) threads: Threads,
}

/// What the state says of an optional part the build does not have.
const NOT_BUILT: &str = "not-built";

/// What the build and the configuration say about Thread networks.
#[derive(Debug, Clone)]
#[allow(
    dead_code,
    reason = "a build has Thread networks or it has not: each one constructs its own variants"
)]
pub(crate) enum Threads {
    /// The build keeps no Thread networks (Cargo feature `thread`).
    NotBuilt,
    /// The configuration does not switch them on.
    Disabled,
    /// They are switched on.
    #[cfg(feature = "thread")]
    Enabled(Arc<thread::Part>),
}

impl Threads {
    /// Why no Thread network can be used, for a request that asks for one.
    fn refusal(&self) -> Failure {
        let message = match self {
            Self::NotBuilt => "this build keeps no Thread networks (Cargo feature `thread`)",
            _ => {
                "Thread networks are not switched on: add a `[thread]` section to the \
                 configuration and restart the service"
            }
        };
        Failure::new(ErrorCode::ThreadNotEnabled, message)
    }
}

/// What was found out about a commissioning that failed, beyond what the engine says.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    not(feature = "thread"),
    allow(dead_code, reason = "only Thread networks look into a failure so far")
)]
pub(crate) struct Found {
    /// The stable name of the reason.
    pub(crate) hint: &'static str,
    /// The reason, for people: added to the message of the failure.
    pub(crate) message: String,
    /// Further members of the failure.
    pub(crate) details: Vec<(&'static str, Value)>,
}

/// What looks into a commissioning that failed: it is given the engine's error and the
/// steps the commissioning took, and names a reason where it finds one out.
pub(crate) type Diagnosis = Box<
    dyn FnOnce(&matter_rs_engine::Error, &[CommissioningStep]) -> BoxFuture<'static, Option<Found>>
        + Send,
>;

/// What the build and the configuration say about Bluetooth.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "a build has Bluetooth or it has not: each one constructs its own variants"
)]
pub(crate) enum Radio {
    /// The build has no Bluetooth (Cargo features `ble` and `ble-proxy`).
    NotBuilt,
    /// The configuration does not switch Bluetooth on.
    Disabled,
    /// Bluetooth is switched on.
    Enabled {
        /// The adapter the configuration names; the first one of the system without a name.
        adapter: Option<String>,
    },
}

impl Radio {
    /// What the configuration says about Bluetooth in this build.
    #[cfg_attr(
        not(any(feature = "ble", feature = "ble-proxy")),
        allow(
            unused_variables,
            reason = "a build without Bluetooth has no such section"
        )
    )]
    pub(crate) fn configured(config: &matter_rs_config::Config) -> Self {
        #[cfg(any(feature = "ble", feature = "ble-proxy"))]
        {
            match &config.bluetooth {
                // A build without a radio of its own has one only where lent ones are
                // accepted.
                Some(bluetooth)
                    if bluetooth.enabled
                        && (cfg!(feature = "ble") || bluetooth.proxy.is_some()) =>
                {
                    Self::Enabled {
                        adapter: bluetooth.adapter.clone(),
                    }
                }
                _ => Self::Disabled,
            }
        }
        #[cfg(not(any(feature = "ble", feature = "ble-proxy")))]
        {
            Self::NotBuilt
        }
    }

    /// Why Bluetooth cannot be used whatever the system has: the stable name and the
    /// sentence. `None` when it is switched on.
    const fn off(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::NotBuilt => Some((
                "not-built",
                "this build has no Bluetooth (Cargo feature `ble` for the radio of this \
                 machine, `ble-proxy` for one that another machine lends)",
            )),
            Self::Disabled => Some((
                "disabled",
                if cfg!(feature = "ble") {
                    "Bluetooth is not switched on: add a `[bluetooth]` section to the \
                     configuration"
                } else {
                    "Bluetooth is not switched on: this build uses radios that other machines \
                     lend, so add `[bluetooth]` and `[bluetooth.proxy]` to the configuration"
                },
            )),
            Self::Enabled { .. } => None,
        }
    }
}

/// What to tell somebody whose Bluetooth does not work, for each reason the engine names.
fn fault_advice(fault: BluetoothFault) -> &'static str {
    match fault {
        BluetoothFault::NoAdapter => {
            "the Bluetooth service has no adapter, or not the one `bluetooth.adapter` names: \
             plug one in (`bluetoothctl list` shows what is there); it is used as soon as it \
             is there"
        }
        BluetoothFault::ServiceUnreachable => {
            "the Bluetooth service of the system does not answer: BlueZ (`bluetooth.service`) \
             or the system's D-Bus is not running, or this is a container, which has no \
             Bluetooth of its own"
        }
        BluetoothFault::AccessDenied => {
            "the system does not let the service use Bluetooth: its user may not talk to \
             BlueZ over D-Bus (the package ships a D-Bus policy for the user `matter-rs`)"
        }
        BluetoothFault::NoRemoteRadio => {
            "no machine that lends its Bluetooth radio is connected: `matter-rs nodes radio \
             open` prints the address to start `matter-ble-proxy` with on a machine next to \
             the device"
        }
        BluetoothFault::NotSupported => {
            "the service has no Bluetooth radio on this platform: it uses the Bluetooth \
             service of Linux"
        }
        _ => "the Bluetooth radio failed; the log of the service has the details",
    }
}

/// The failure for a request that needs Bluetooth when it cannot be used.
fn bluetooth_unavailable(reason: &str, message: &str) -> Failure {
    Failure::new(
        ErrorCode::BluetoothUnavailable,
        format!("Bluetooth is not available: {message}"),
    )
    .with("reason", json!(reason))
}

/// The failure for a fault of the radio.
pub(super) fn bluetooth_fault(fault: BluetoothFault) -> Failure {
    bluetooth_unavailable(fault.name(), fault_advice(fault))
}

/// A commissioning as it is asked for.
#[derive(Debug)]
pub(crate) struct Order {
    /// The pairing code. A secret.
    pub(crate) code: Secret<String>,
    /// The label the node gets.
    pub(crate) label: Option<String>,
    /// How the node is shown to the outside, where that is not the default.
    pub(crate) exposure: ExposureArgs,
    /// Where the device is looked for; the default without it.
    pub(crate) over: Option<Over>,
    /// The Wi-Fi network the device is given; the configured one without it. A secret.
    pub(crate) wifi: Option<WifiArgs>,
    /// The Thread network the device is given, by its name; the default one without it.
    pub(crate) thread: Option<String>,
}

/// The seconds since the Unix epoch, as answers carry a time.
fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The registry's clock on tokio: the time since the controller started.
struct TokioTimer {
    start: tokio::time::Instant,
}

impl Timer for TokioTimer {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep_until(&self, moment: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep_until(self.start + moment))
    }
}

/// Why a commissioning was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelReason {
    /// The operator asked for it.
    Requested,
    /// The client that follows it over the control socket went away.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "for the control socket, which is Unix only")
    )]
    ClientGone,
    /// The service is stopping.
    Stopping,
    /// It took longer than [`COMMISSION_TIMEOUT`].
    Timeout,
}

impl CancelReason {
    /// The reason as answers spell it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::ClientGone => "client-gone",
            Self::Stopping => "stopping",
            Self::Timeout => "timeout",
        }
    }
}

/// Where a commissioning stands.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Progress {
    /// It runs.
    Running,
    /// The device is a node of the registry.
    Succeeded {
        /// The vendor id the device reported.
        vendor_id: Option<VendorId>,
        /// The product id the device reported.
        product_id: Option<ProductId>,
    },
    /// It failed or was cancelled; the device is commissionable as before.
    Ended(Failure),
}

/// One commissioning: the one that runs, or the last one that ended. Nothing in it is a
/// secret: it never holds the pairing code.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Commissioning {
    /// Its id, unique while the service runs.
    pub(crate) id: u64,
    /// The node id the device gets.
    pub(crate) node: NodeId,
    /// The label the node gets.
    pub(crate) label: Option<String>,
    /// The steps taken so far, in order.
    pub(crate) steps: Vec<CommissioningStep>,
    /// What the attestation check found, and whether the policy accepts it.
    pub(crate) findings: Vec<(AttestationFinding, bool)>,
    /// Where it stands.
    pub(crate) progress: Progress,
    /// When it began.
    pub(crate) started: SystemTime,
    /// When it ended.
    pub(crate) ended: Option<SystemTime>,
}

impl Commissioning {
    /// Whether it has ended.
    #[cfg(test)]
    pub(crate) const fn is_over(&self) -> bool {
        !matches!(self.progress, Progress::Running)
    }

    /// The state as answers spell it.
    fn state(&self) -> &'static str {
        match &self.progress {
            Progress::Running => "running",
            Progress::Succeeded { .. } => "succeeded",
            Progress::Ended(failure) if failure.code == ErrorCode::Cancelled => "cancelled",
            Progress::Ended(_) => "failed",
        }
    }

    /// The commissioning as answers carry it.
    pub(crate) fn to_json(&self) -> Value {
        let findings: Vec<Value> = self
            .findings
            .iter()
            .map(|(finding, accepted)| {
                json!({
                    "kind": finding.kind.name(),
                    "detail": finding.detail,
                    "accepted": accepted,
                })
            })
            .collect();
        let mut value = json!({
            "id": self.id,
            "state": self.state(),
            "node": self.node.raw(),
            "label": self.label,
            "step": self.steps.last().map(|step| step.name()),
            "steps": self.steps.iter().map(|step| step.name()).collect::<Vec<_>>(),
            "findings": findings,
            "started": unix_seconds(self.started),
            "ended": self.ended.map(unix_seconds),
        });
        match &self.progress {
            Progress::Running => {}
            Progress::Succeeded {
                vendor_id,
                product_id,
            } => {
                value["vendor_id"] = json!(vendor_id.map(VendorId::raw));
                value["product_id"] = json!(product_id.map(ProductId::raw));
            }
            Progress::Ended(failure) => value["error"] = failure.to_json(),
        }
        value
    }

    /// How it ended, for a client that waited for the end: the commissioning, or its failure
    /// with the id of the commissioning in it.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "for the control socket, which is Unix only")
    )]
    pub(crate) fn outcome(&self) -> Option<Result<Value, Failure>> {
        match &self.progress {
            Progress::Running => None,
            Progress::Succeeded { .. } => Some(Ok(self.to_json())),
            Progress::Ended(failure) => {
                Some(Err(failure.clone().with("commissioning", json!(self.id))))
            }
        }
    }
}

/// Where the controller stands as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// It runs.
    Running,
    /// It did not start or has ended on its own; the reason.
    Failed(String),
    /// The service is stopping.
    Stopping,
    /// It stopped with the service.
    Stopped,
}

/// What the actor and the handles share besides the channels: the state for the status.
#[derive(Debug)]
struct Health {
    phase: Phase,
    /// The controller's fabric, once it started.
    fabric: Option<ControllerFabricInfo>,
    /// Why the controller's fabric is missing on the node, while it is: another administrator
    /// removed it and it is not installed again yet.
    fabric_problem: Option<String>,
    /// The last failure to write the registry, with its time.
    storage_error: Option<(SystemTime, String)>,
    /// The records that could not be read when the registry was loaded.
    unreadable_records: Vec<Value>,
    /// The removals that ended, the latest last.
    removals: VecDeque<Value>,
}

/// The state shared by the actor and its handles.
struct Shared {
    health: Mutex<Health>,
    settings: Settings,
    trust: Option<trust::Status>,
}

impl Shared {
    fn health(&self) -> MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks the controller as failed; the reason is logged by the caller.
    fn fail(&self, reason: String) {
        self.health().phase = Phase::Failed(reason);
    }

    /// Why requests cannot be served, or `None` while the controller runs.
    fn refusal(&self) -> Option<Failure> {
        match &self.health().phase {
            Phase::Running => None,
            Phase::Failed(reason) => Some(Failure::new(
                ErrorCode::ControllerUnavailable,
                format!("the controller is not running: {reason}"),
            )),
            Phase::Stopping | Phase::Stopped => Some(stopping()),
        }
    }
}

fn stopping() -> Failure {
    Failure::new(ErrorCode::Stopping, "the service is stopping")
}

/// A request to the actor, with the place for its answer.
enum Op {
    /// The nodes by state, for the status.
    Counts(oneshot::Sender<Value>),
    Nodes(oneshot::Sender<Value>),
    Node(u64, oneshot::Sender<Result<Value, Failure>>),
    /// Whether the registry has the node.
    Known(u64, oneshot::Sender<bool>),
    /// What every node is and runs, for the firmware updates.
    Firmware(oneshot::Sender<Vec<updates::NodeFacts>>),
    Commission {
        code: Secret<String>,
        label: Option<String>,
        exposure: ExposureArgs,
        /// Where the device is looked for and which network it may be given.
        options: CommissioningOptions,
        /// What looks into its failure, where something can.
        diagnosis: Option<Diagnosis>,
        reply: oneshot::Sender<Result<Arc<Commissioning>, Failure>>,
    },
    /// How a node is shown to the outside.
    Exposure(u64, oneshot::Sender<Result<Value, Failure>>),
    /// Changes how a node is shown to the outside, if it still is as `expected` says; the
    /// answer is the state afterwards.
    Expose {
        node: u64,
        change: ExposureArgs,
        expected: Option<ExposureArgs>,
        reply: oneshot::Sender<Result<Value, Failure>>,
    },
    Cancel {
        id: u64,
        reason: CancelReason,
        reply: oneshot::Sender<Result<Arc<Commissioning>, Failure>>,
    },
    Label {
        node: u64,
        label: Option<String>,
        reply: oneshot::Sender<Result<Value, Failure>>,
    },
    /// The answer is the place the end of the removal arrives at.
    Remove {
        node: u64,
        reply: oneshot::Sender<Result<oneshot::Receiver<Value>, Failure>>,
    },
    /// A request about the groups.
    #[cfg(feature = "groups")]
    Group(groups::GroupOp),
}

/// Which commissionable devices a request asks for.
pub(crate) fn discovery_filter(
    discriminator: Option<u16>,
    vendor_id: Option<u16>,
    product_id: Option<u16>,
) -> CommissionableFilter {
    CommissionableFilter {
        discriminator: discriminator.map(Discriminator::Long),
        vendor_id: vendor_id.map(VendorId::new),
        product_id: product_id.map(ProductId::new),
    }
}

/// A discovery that is settled and has not listened yet. It holds its place among the
/// discoveries that run at the same time until it is run or dropped.
pub(crate) struct Discovery<'a> {
    controller: &'a Arc<dyn ControllerRunning>,
    _permit: SemaphorePermit<'a>,
    filter: CommissionableFilter,
    window: Duration,
    search: SearchOver,
    /// Why Bluetooth is not searched although it was to be: a reason and the sentence.
    not_searched: Option<(&'static str, &'static str)>,
}

impl Discovery<'_> {
    /// What is known before the answer: for how long it listens, and where it looks.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "for the control socket, which is Unix only")
    )]
    pub(crate) fn announcement(&self) -> Value {
        json!({ "window_s": self.window.as_secs(), "over": self.search.name() })
    }

    /// Listens for the window and answers with what was found.
    ///
    /// # Errors
    ///
    /// What the engine says, and [`ErrorCode::Timeout`] when it does not end in time.
    pub(crate) async fn run(self) -> Result<Value, Failure> {
        // Given up by dropping it: a discovery that still waits for its turn in the engine
        // is then never carried out.
        match tokio::time::timeout(
            self.window + DISCOVER_MARGIN,
            self.controller
                .discover_over(self.filter, self.window, self.search),
        )
        .await
        {
            Ok(Ok(found)) => {
                let devices: Vec<Value> = found.iter().map(view::commissionable).collect();
                Ok(json!({
                    "window_s": self.window.as_secs(),
                    "over": self.search.name(),
                    "not_searched": self.not_searched.map(|(reason, message)| json!({
                        "over": SearchOver::Bluetooth.name(),
                        "reason": reason,
                        "message": message,
                    })),
                    "devices": devices,
                }))
            }
            Ok(Err(error)) => Err(actor::engine_failure(&error)),
            Err(_) => Err(Failure::new(
                ErrorCode::Timeout,
                "the discovery did not finish in time; the controller is busy",
            )),
        }
    }
}

/// The one interface to the running controller. Cheap to clone.
#[derive(Clone)]
pub(crate) struct ControllerService {
    shared: Arc<Shared>,
    ops: mpsc::Sender<Op>,
    commissioning: watch::Receiver<Option<Arc<Commissioning>>>,
    controller: Option<Arc<dyn ControllerRunning>>,
    discoveries: Arc<Semaphore>,
    /// Where commands for groups leave from; none without a controller.
    #[cfg_attr(not(feature = "groups"), allow(dead_code, reason = "used with groups"))]
    groups: Option<Arc<groups::Sender>>,
    /// The firmware updates of the nodes; none without a controller.
    updates: Option<Arc<updates::Updates>>,
    /// Reads what the node does about being paired over Bluetooth; empty where the
    /// configuration does not make it advertise.
    #[cfg(feature = "ble")]
    pairing: Arc<std::sync::OnceLock<crate::pairing_state::Probe>>,
}

impl ControllerService {
    /// Has the state say what the node does about being paired over Bluetooth, for a
    /// service whose configuration makes the node advertise. Only the first one counts.
    #[cfg(feature = "ble")]
    pub(crate) fn report_pairing(&self, probe: crate::pairing_state::Probe) {
        let _ = self.pairing.set(probe);
    }

    /// Asks the actor and waits for its answer, for a bounded time.
    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Op) -> Result<T, Failure> {
        if let Some(refusal) = self.shared.refusal() {
            return Err(refusal);
        }
        let (reply, answer) = oneshot::channel();
        let asked = async {
            self.ops.send(make(reply)).await.map_err(|_| ())?;
            answer.await.map_err(|_| ())
        };
        match tokio::time::timeout(ACTOR_TIMEOUT, asked).await {
            Ok(Ok(answer)) => Ok(answer),
            // The actor is gone: it says why, or the service stops.
            Ok(Err(())) => Err(self.shared.refusal().unwrap_or_else(stopping)),
            Err(_) => Err(Failure::new(
                ErrorCode::Timeout,
                "the controller did not answer in time",
            )),
        }
    }

    /// What every node is and runs, as the registry has it now.
    async fn firmware(&self) -> Result<Vec<updates::NodeFacts>, Failure> {
        self.ask(Op::Firmware).await
    }

    /// The firmware updates of a controller that runs.
    fn updates(&self) -> Result<&Arc<updates::Updates>, Failure> {
        if let Some(refusal) = self.shared.refusal() {
            return Err(refusal);
        }
        self.updates.as_ref().ok_or_else(stopping)
    }

    /// Serves one request.
    ///
    /// # Errors
    ///
    /// The [`Failure`] for the request; see [`ErrorCode`] for what each code means.
    pub(crate) async fn call(&self, request: Request) -> Result<Value, Failure> {
        if matches!(
            request,
            Request::ThreadNetworks
                | Request::ThreadNetwork(_)
                | Request::ThreadImport { .. }
                | Request::ThreadForget { .. }
                | Request::ThreadDefault(_)
                | Request::ThreadRouters { .. }
                | Request::ThreadRadio
                | Request::ThreadSurvey { .. }
                | Request::ThreadForm { .. }
                | Request::ThreadJoin { .. }
                | Request::ThreadLeave { .. }
        ) {
            return self.thread_request(request).await;
        }
        if matches!(
            request,
            Request::Groups
                | Request::Group(_)
                | Request::GroupCreate { .. }
                | Request::GroupChange { .. }
                | Request::GroupDelete { .. }
                | Request::GroupAdd { .. }
                | Request::GroupRemove { .. }
                | Request::GroupSend { .. }
        ) {
            return self.group_request(request).await;
        }
        match request {
            Request::State => Ok(self.state().await),
            Request::Nodes => self.ask(Op::Nodes).await,
            Request::Node(node) => self.ask(|reply| Op::Node(node, reply)).await?,
            Request::Discover {
                window,
                discriminator,
                vendor_id,
                product_id,
                over,
                // For a caller that can be told something before the answer: the socket.
                announce: _,
            } => {
                let filter = discovery_filter(discriminator, vendor_id, product_id);
                self.prepare_discovery(filter, window, over)
                    .await?
                    .run()
                    .await
            }
            Request::Commission {
                code,
                label,
                exposure,
                over,
                wifi,
                thread,
            } => self
                .commission(Order {
                    code,
                    label,
                    exposure,
                    over,
                    wifi,
                    thread,
                })
                .await
                .map(|commissioning| commissioning.to_json()),
            Request::Commissioning(id) => self
                .commissioning(id)
                .map(|commissioning| commissioning.to_json()),
            Request::Cancel(Some(id)) => self
                .cancel(id, CancelReason::Requested)
                .await
                .map(|commissioning| commissioning.to_json()),
            Request::Cancel(None) => Err(Failure::new(
                ErrorCode::InvalidRequest,
                "`id` is missing: name the commissioning to cancel",
            )),
            Request::Label { node, label } => {
                self.ask(|reply| Op::Label { node, label, reply }).await?
            }
            Request::Remove { node, wait } => {
                let ended = self.ask(|reply| Op::Remove { node, reply }).await??;
                match tokio::time::timeout(wait, ended).await {
                    Ok(Ok(result)) => Ok(result),
                    // The actor ended first: the service stops, and the node is deleted
                    // with it.
                    Ok(Err(_)) => Err(stopping()),
                    Err(_) => Ok(json!({
                        "node": node,
                        "removed": false,
                        "state": "removing",
                    })),
                }
            }
            Request::Exposure(node) => self.ask(|reply| Op::Exposure(node, reply)).await?,
            Request::Expose {
                node,
                change,
                expected,
            } => {
                self.ask(|reply| Op::Expose {
                    node,
                    change,
                    expected,
                    reply,
                })
                .await?
            }
            Request::WindowOpen { node, minutes } => self.open_window(node, minutes).await,
            Request::WindowClose(node) => self.close_window(node).await,
            Request::RadioOpen { minutes } => self.lend(Some(minutes)),
            Request::RadioClose => self.lend(None),
            Request::Admins(node) => self.admins(node).await,
            Request::Updates => self.updates()?.list(self).await,
            Request::UpdateCheck(node) => self.updates()?.check(self, node).await,
            Request::UpdateStatus(node) => self.updates()?.status(self, node).await,
            Request::UpdateInstall { node, version } => {
                self.updates()?.install(self, node, version).await
            }
            Request::UpdateCancel(node) => self.updates()?.cancel(self, node).await,
            // Answered above.
            Request::ThreadNetworks
            | Request::ThreadNetwork(_)
            | Request::ThreadImport { .. }
            | Request::ThreadForget { .. }
            | Request::ThreadDefault(_)
            | Request::ThreadRouters { .. }
            | Request::ThreadRadio
            | Request::ThreadSurvey { .. }
            | Request::ThreadForm { .. }
            | Request::ThreadJoin { .. }
            | Request::ThreadLeave { .. } => Err(self.shared.settings.threads.refusal()),
            Request::Groups
            | Request::Group(_)
            | Request::GroupCreate { .. }
            | Request::GroupChange { .. }
            | Request::GroupDelete { .. }
            | Request::GroupAdd { .. }
            | Request::GroupRemove { .. }
            | Request::GroupSend { .. } => Err(Failure::new(
                ErrorCode::InvalidRequest,
                "the request is none the controller serves here",
            )),
            Request::AdminRemove {
                node,
                fabric_index,
                vendor_id,
                fabric_id,
            } => {
                let confirmation = AdminConfirmation {
                    fabric_index: FabricIndex::new(fabric_index),
                    vendor_id: vendor_id.map(VendorId::new),
                    fabric_id,
                };
                self.remove_admin(node, confirmation).await
            }
        }
    }

    /// Runs a request to the device of a node of the registry, for [`DEVICE_TIMEOUT`] at
    /// most. A request that is given up is dropped.
    async fn with_device<'a, T>(
        &'a self,
        node: u64,
        run: impl FnOnce(&'a dyn ControllerRunning, NodeId) -> BoxFuture<'a, Result<T, Failure>>,
    ) -> Result<T, Failure> {
        if let Some(refusal) = self.shared.refusal() {
            return Err(refusal);
        }
        let Some(controller) = &self.controller else {
            return Err(stopping());
        };
        // Only nodes of the registry: the engine knows no others, but it says of a node it
        // does not know that it cannot be reached, which is another matter.
        if !self.ask(|reply| Op::Known(node, reply)).await? {
            return Err(actor::unknown_node(node));
        }
        match tokio::time::timeout(DEVICE_TIMEOUT, run(&**controller, NodeId::new(node))).await {
            Ok(result) => result,
            Err(_) => Err(Failure::new(
                ErrorCode::Timeout,
                format!(
                    "node {node} did not answer within {} seconds",
                    DEVICE_TIMEOUT.as_secs()
                ),
            )
            .with("node", json!(node))),
        }
    }

    /// Opens a commissioning window on the node's device. The answer carries the pairing
    /// codes of the window: this is the only time they are given out.
    async fn open_window(&self, node: u64, minutes: u64) -> Result<Value, Failure> {
        if !(MIN_WINDOW_MINUTES..=MAX_WINDOW_MINUTES).contains(&minutes) {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                format!(
                    "a commissioning window stays open for {MIN_WINDOW_MINUTES} to \
                     {MAX_WINDOW_MINUTES} minutes"
                ),
            ));
        }
        let timeout = Duration::from_secs(minutes * 60);
        let window = self
            .with_device(node, |controller, id| {
                Box::pin(async move {
                    controller
                        .open_commissioning_window(id, timeout)
                        .await
                        .map_err(|error| actor::engine_failure(&error))
                })
            })
            .await?;
        info!(node, minutes, "commissioning window opened on a node");
        Ok(json!({
            "node": node,
            "manual_code": window.manual_code.expose(),
            "qr_text": window.qr_text.expose(),
            "minutes": window.timeout.as_secs() / 60,
        }))
    }

    async fn close_window(&self, node: u64) -> Result<Value, Failure> {
        self.with_device(node, |controller, id| {
            Box::pin(async move {
                controller
                    .close_commissioning_window(id)
                    .await
                    .map_err(|error| actor::engine_failure(&error))
            })
        })
        .await?;
        info!(node, "commissioning window closed on a node");
        Ok(json!({ "node": node, "closed": true }))
    }

    async fn admins(&self, node: u64) -> Result<Value, Failure> {
        let admins = self
            .with_device(node, |controller, id| {
                Box::pin(async move {
                    matter_rs_controller::admin::admins(controller, id)
                        .await
                        .map_err(|error| actor::registry_failure(&error))
                })
            })
            .await?;
        let admins: Vec<Value> = admins.iter().map(view::admin).collect();
        Ok(json!({ "node": node, "admins": admins }))
    }

    async fn remove_admin(
        &self,
        node: u64,
        confirmation: AdminConfirmation,
    ) -> Result<Value, Failure> {
        let removed = self
            .with_device(node, |controller, id| {
                Box::pin(async move {
                    matter_rs_controller::admin::remove_admin(controller, id, confirmation)
                        .await
                        .map_err(|error| actor::registry_failure(&error))
                })
            })
            .await?;
        info!(
            node,
            fabric_index = removed.index.raw(),
            vendor_id = removed.vendor_id.map(VendorId::raw),
            "administrator removed from a node"
        );
        Ok(json!({ "node": node, "removed": view::admin(&removed) }))
    }

    /// The radios other machines lend.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::RadioNotEnabled`] when the build or the configuration accepts none.
    #[cfg(feature = "ble-proxy")]
    fn lent_radios(&self) -> Result<&crate::lent_radio::LentRadios, Failure> {
        self.shared.settings.lent.as_ref().ok_or_else(|| {
            Failure::new(
                ErrorCode::RadioNotEnabled,
                "the service accepts no lent Bluetooth radios: add `[bluetooth]` and \
                 `[bluetooth.proxy]` to the configuration and restart it",
            )
        })
    }

    /// Lets machines in that lend their Bluetooth radio, or lets nobody in any more.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::RadioNotEnabled`] when the build or the configuration accepts none.
    #[cfg(feature = "ble-proxy")]
    fn lend(&self, minutes: Option<u64>) -> Result<Value, Failure> {
        let radios = self.lent_radios()?;
        match minutes {
            Some(minutes) => radios.open(minutes),
            None => Ok(radios.close()),
        }
    }

    /// A build without the feature has no lent radios, and says so.
    #[cfg(not(feature = "ble-proxy"))]
    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the same call as in a build that has lent radios"
    )]
    fn lend(&self, _minutes: Option<u64>) -> Result<Value, Failure> {
        Err(Failure::new(
            ErrorCode::RadioNotEnabled,
            "this build accepts no lent Bluetooth radios (Cargo feature `ble-proxy`)",
        ))
    }

    /// Serves a request about the Thread networks. The networks are in the state directory
    /// and are served whether or not the controller's fabric runs.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::ThreadNotEnabled`] where the build or the configuration has none, and
    /// what the request itself fails with.
    #[cfg(feature = "thread")]
    async fn thread_request(&self, request: Request) -> Result<Value, Failure> {
        let Threads::Enabled(part) = &self.shared.settings.threads else {
            return Err(self.shared.settings.threads.refusal());
        };
        match request {
            Request::ThreadNetworks => part.list(),
            Request::ThreadNetwork(name) => part.show(&name),
            Request::ThreadImport {
                name,
                dataset,
                default,
            } => part.import(name.as_deref(), &dataset, default),
            #[cfg(feature = "thread-radio")]
            Request::ThreadForget { name, confirm } => part.forget_unused(&name, confirm).await,
            // Without a radio no network is in use here: there is nothing to confirm.
            #[cfg(not(feature = "thread-radio"))]
            Request::ThreadForget { name, .. } => part.forget(&name),
            Request::ThreadDefault(name) => part.set_default(&name),
            Request::ThreadRouters { window } => part.routers(window).await,
            #[cfg(feature = "thread-radio")]
            Request::ThreadRadio => part.radio_state().await,
            #[cfg(feature = "thread-radio")]
            Request::ThreadSurvey { window } => part.survey(window).await,
            #[cfg(feature = "thread-radio")]
            Request::ThreadForm {
                name,
                network_name,
                channel,
                confirm,
            } => {
                part.form(name.as_deref(), network_name.as_deref(), channel, confirm)
                    .await
            }
            #[cfg(feature = "thread-radio")]
            Request::ThreadJoin { name } => part.join(name.as_deref()).await,
            #[cfg(feature = "thread-radio")]
            Request::ThreadLeave {
                confirm,
                extended_pan_id,
                name,
            } => {
                part.leave(
                    confirm,
                    &thread::radio::Confirmed {
                        id: extended_pan_id.map(u64::to_be_bytes),
                        name,
                    },
                )
                .await
            }
            #[cfg(not(feature = "thread-radio"))]
            Request::ThreadRadio
            | Request::ThreadSurvey { .. }
            | Request::ThreadForm { .. }
            | Request::ThreadJoin { .. }
            | Request::ThreadLeave { .. } => Err(Failure::new(
                ErrorCode::ThreadRadioNotEnabled,
                "this build drives no Thread radio (Cargo feature `thread-radio`)",
            )),
            _ => Err(Failure::new(
                ErrorCode::InvalidRequest,
                "the request is none about Thread networks",
            )),
        }
    }

    /// A build without the feature has no Thread networks, and says so.
    #[cfg(not(feature = "thread"))]
    #[allow(
        clippy::unused_async,
        reason = "the same call as in a build that has Thread networks"
    )]
    async fn thread_request(&self, _request: Request) -> Result<Value, Failure> {
        Err(self.shared.settings.threads.refusal())
    }

    /// The Thread network a commissioning offers, and what looks into its failure. `named`
    /// is the network the request names, `other` whether the device is offered a network
    /// of another kind as well.
    ///
    /// # Errors
    ///
    /// For a network that is named: [`ErrorCode::ThreadNotEnabled`],
    /// [`ErrorCode::UnknownThreadNetwork`], [`ErrorCode::InvalidDataset`].
    #[cfg(feature = "thread")]
    fn thread_offer(
        &self,
        named: Option<&str>,
        other: bool,
    ) -> Result<Option<(NetworkCredentials, Diagnosis)>, Failure> {
        let Threads::Enabled(part) = &self.shared.settings.threads else {
            return match named {
                Some(_) => Err(self.shared.settings.threads.refusal()),
                None => Ok(None),
            };
        };
        Ok(part.offer(named)?.map(|offer| {
            let diagnosis = part.diagnosis(&offer, !other);
            (offer.credentials, diagnosis)
        }))
    }

    /// A build without the feature offers no Thread network, and refuses one that is named.
    #[cfg(not(feature = "thread"))]
    fn thread_offer(
        &self,
        named: Option<&str>,
        _other: bool,
    ) -> Result<Option<(NetworkCredentials, Diagnosis)>, Failure> {
        match named {
            Some(_) => Err(self.shared.settings.threads.refusal()),
            None => Ok(None),
        }
    }

    /// Where a request looks that says `over`, or nothing: both ways where Bluetooth is
    /// switched on, the network otherwise.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::BluetoothUnavailable`] for Bluetooth alone in a build without it or
    /// with a configuration that does not switch it on. Whether the radio is there is the
    /// engine's to say, when it looks.
    fn search(&self, over: Option<Over>) -> Result<SearchOver, Failure> {
        let radio = &self.shared.settings.radio;
        match (over, radio.off()) {
            (None | Some(Over::Both), None) => Ok(SearchOver::Both),
            (Some(Over::Bluetooth), None) => Ok(SearchOver::Bluetooth),
            (Some(Over::Bluetooth), Some((reason, message))) => {
                Err(bluetooth_unavailable(reason, message))
            }
            // Both ways without Bluetooth is the network: that is what "both" does when the
            // radio is missing, too.
            (None | Some(Over::Network | Over::Both), _) => Ok(SearchOver::Network),
        }
    }

    /// Starts a commissioning with the pairing code; the answer is its first state.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::CommissioningInProgress`] while another one runs,
    /// [`ErrorCode::TooManyNodes`] when the registry is full, [`ErrorCode::Storage`] when no
    /// node id can be recorded, [`ErrorCode::TopicTaken`] and [`ErrorCode::InvalidRequest`]
    /// for a topic name that another node has or that is none,
    /// [`ErrorCode::BluetoothUnavailable`] for Bluetooth alone where it is not built, not
    /// switched on or cannot be used right now; nothing was sent to any device then.
    pub(crate) async fn commission(&self, order: Order) -> Result<Arc<Commissioning>, Failure> {
        let Order {
            code,
            label,
            exposure,
            over,
            wifi,
            thread,
        } = order;
        let search = self.search(over)?;
        let mut options = CommissioningOptions::new().over(search);
        let mut diagnosis = None;
        // A network is of use to a device found over Bluetooth only. A Thread network that
        // is named is looked up all the same: a name that is none is said at once.
        let wifi = match wifi {
            Some(wifi) => Some(NetworkCredentials::wifi(
                wifi.ssid.expose().clone(),
                wifi.password.expose().clone(),
            )),
            // Who names a Thread network says what the device joins: the default Wi-Fi
            // network is not offered next to it.
            None if thread.is_some() => None,
            None => self.shared.settings.wifi.clone(),
        };
        let offered = self.thread_offer(thread.as_deref(), wifi.is_some())?;
        if search.bluetooth() {
            if let Some(network) = wifi {
                options = options.with_network(network);
            }
            if let Some((network, looks)) = offered {
                options = options.with_network(network);
                diagnosis = Some(looks);
            }
        }
        // The engine's words name what is wrong and never the value.
        options
            .check()
            .map_err(|error| Failure::new(ErrorCode::InvalidRequest, error.to_string()))?;
        // Bluetooth alone without a radio cannot find anything: said at once, not as the end
        // of a commissioning that looked for nothing.
        if matches!(search, SearchOver::Bluetooth)
            && let Some((reason, message)) = self.radio_unavailable().await
        {
            return Err(bluetooth_unavailable(reason, message));
        }
        self.ask(|reply| Op::Commission {
            code,
            label,
            exposure,
            options,
            diagnosis,
            reply,
        })
        .await?
    }

    /// The commissioning with this id: the one that runs or the last one that ended.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::UnknownCommissioning`] for any other id.
    pub(crate) fn commissioning(&self, id: u64) -> Result<Arc<Commissioning>, Failure> {
        self.commissioning
            .borrow()
            .clone()
            .filter(|commissioning| commissioning.id == id)
            .ok_or_else(|| unknown_commissioning(id))
    }

    /// Follows the commissionings: the receiver sees every change of the one that runs.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "for the control socket, which is Unix only")
    )]
    pub(crate) fn follow(&self) -> watch::Receiver<Option<Arc<Commissioning>>> {
        self.commissioning.clone()
    }

    /// Cancels the commissioning with this id; one that has ended stays as it ended.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::UnknownCommissioning`] for an id that is neither the running nor the
    /// last commissioning.
    pub(crate) async fn cancel(
        &self,
        id: u64,
        reason: CancelReason,
    ) -> Result<Arc<Commissioning>, Failure> {
        self.ask(|reply| Op::Cancel { id, reason, reply }).await?
    }

    /// Everything about a discovery that is settled before it listens: that it may run,
    /// where it looks and for how long. A window that is given is used as it is; without
    /// one it is longer when Bluetooth is searched. A search of both that finds no radio it
    /// can use is one of the network, and knows why.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::Busy`] while [`DISCOVERIES`] run already,
    /// [`ErrorCode::BluetoothUnavailable`] for Bluetooth alone where it is not built, not
    /// switched on or cannot be used right now, and the reason a controller that does not
    /// run gives. Nothing was searched then.
    pub(crate) async fn prepare_discovery(
        &self,
        filter: CommissionableFilter,
        window: Option<Duration>,
        over: Option<Over>,
    ) -> Result<Discovery<'_>, Failure> {
        if let Some(refusal) = self.shared.refusal() {
            return Err(refusal);
        }
        let search = self.search(over)?;
        let Some(controller) = &self.controller else {
            return Err(stopping());
        };
        let Ok(permit) = self.discoveries.try_acquire() else {
            return Err(Failure::new(
                ErrorCode::Busy,
                format!(
                    "{DISCOVERIES} discoveries are running already; try again when one has ended"
                ),
            ));
        };
        // Whoever asked for Bluetooth, or left the choice to a service that has it switched
        // on, is told when it was not searched.
        let wants_bluetooth = search.bluetooth() || matches!(over, Some(Over::Both));
        let not_searched = if wants_bluetooth {
            self.radio_unavailable().await
        } else {
            None
        };
        let search = match (search, not_searched) {
            (SearchOver::Bluetooth, Some((reason, message))) => {
                return Err(bluetooth_unavailable(reason, message));
            }
            // What the answer names is what is searched.
            (_, Some(_)) => SearchOver::Network,
            (search, None) => search,
        };
        let window = window.unwrap_or(if search.bluetooth() {
            DEFAULT_BLUETOOTH_DISCOVER_WINDOW
        } else {
            DEFAULT_DISCOVER_WINDOW
        });
        Ok(Discovery {
            controller,
            _permit: permit,
            filter,
            window,
            search,
            not_searched,
        })
    }

    /// Why Bluetooth cannot be used right now, as a reason and what to do about it; `None`
    /// when it can. The radio is asked every time: it can come and go while the service runs.
    async fn radio_unavailable(&self) -> Option<(&'static str, &'static str)> {
        match (self.shared.settings.radio.off(), &self.controller) {
            (Some(off), _) => Some(off),
            (None, None) => Some(("failed", "the controller is not running")),
            (None, Some(controller)) => {
                match tokio::time::timeout(BLUETOOTH_PROBE_TIMEOUT, controller.bluetooth()).await {
                    Ok(Ok(BluetoothState::Ready)) => None,
                    Ok(Ok(BluetoothState::Unavailable(fault))) => {
                        Some((fault.name(), fault_advice(fault)))
                    }
                    Ok(Err(_)) => Some(("failed", "the controller is not running")),
                    Err(_) => Some((
                        BluetoothFault::ServiceUnreachable.name(),
                        "the Bluetooth service of the system did not answer in time",
                    )),
                }
            }
        }
    }

    /// Whether Bluetooth can be used right now, and why not: what the build and the
    /// configuration say, and for a radio that is switched on what the engine finds when it
    /// asks the system at this moment.
    async fn bluetooth(&self) -> Value {
        let settings = &self.shared.settings;
        let (adapter, enabled) = match &settings.radio {
            Radio::Enabled { adapter } => (adapter.clone(), true),
            _ => (None, false),
        };
        let unavailable = self.radio_unavailable().await;
        json!({
            "enabled": enabled,
            "adapter": adapter,
            "available": unavailable.is_none(),
            "reason": unavailable.map(|(reason, _)| reason),
            "message": unavailable.map(|(_, message)| message),
            // Whether a default network is configured; which one is not said here.
            "default_wifi": settings.wifi.is_some(),
            // The radios other machines lend; `null` where none are accepted.
            "lent": self.lent_status(),
        })
    }

    /// What the lent radios say about themselves; `null` where none are accepted.
    fn lent_status(&self) -> Value {
        #[cfg(feature = "ble-proxy")]
        {
            self.shared
                .settings
                .lent
                .as_ref()
                .map_or(Value::Null, crate::lent_radio::LentRadios::status)
        }
        #[cfg(not(feature = "ble-proxy"))]
        {
            Value::Null
        }
    }

    /// Which of the optional parts this service has: `present`, `not-configured` where the
    /// build has the part and the configuration does not switch it on, and `not-built`.
    fn setup(&self) -> Value {
        let settings = &self.shared.settings;
        let part = |present| if present { "present" } else { "not-configured" };
        #[cfg(feature = "ble-proxy")]
        let lent_radios = part(settings.lent.is_some());
        #[cfg(not(feature = "ble-proxy"))]
        let lent_radios = NOT_BUILT;
        let thread = match &settings.threads {
            Threads::NotBuilt => NOT_BUILT,
            Threads::Disabled => part(false),
            #[cfg(feature = "thread")]
            Threads::Enabled(_) => part(true),
        };
        #[cfg(feature = "thread-radio")]
        let thread_radio =
            part(matches!(&settings.threads, Threads::Enabled(part) if part.has_radio()));
        #[cfg(not(feature = "thread-radio"))]
        let thread_radio = NOT_BUILT;
        json!({
            "lent_radios": lent_radios,
            "thread": thread,
            "thread_radio": thread_radio,
        })
    }

    /// The controller's state and capacity. Always answers, also when the controller is not
    /// running: then it says why. A controller that runs while its fabric is missing on the
    /// node says that as the reason too.
    pub(crate) async fn state(&self) -> Value {
        // The counts come from the actor; without it there are none.
        let nodes = self.ask(Op::Counts).await.ok();
        let bluetooth = self.bluetooth().await;
        // The border router agent is asked before the state of the controller is looked at.
        #[cfg(feature = "thread-radio")]
        let thread_radio = match &self.shared.settings.threads {
            Threads::Enabled(part) => part.radio_status().await,
            _ => json!({ "configured": false }),
        };
        // The groups come from the actor as well. A build without groups says nothing of
        // them, as before.
        #[cfg(feature = "groups")]
        let groups = self.groups_status().await;
        let commissioning = self
            .commissioning
            .borrow()
            .as_ref()
            .map(|commissioning| commissioning.to_json());
        // The node itself on the air: only where the configuration makes it advertise.
        #[cfg(feature = "ble")]
        let pairing = match self.pairing.get() {
            Some(probe) => probe.read().await,
            None => None,
        };
        let health = self.shared.health();
        let (state, reason) = match &health.phase {
            Phase::Running => ("running", health.fabric_problem.clone()),
            Phase::Failed(reason) => ("failed", Some(reason.clone())),
            Phase::Stopping => ("stopping", None),
            Phase::Stopped => ("stopped", None),
        };
        let settings = &self.shared.settings;
        #[allow(unused_mut, reason = "a build with Thread networks adds their state")]
        let mut state = json!({
            "mode": "controller",
            "state": state,
            "reason": reason,
            "fabric": health.fabric.as_ref().map(|fabric| json!({
                "fabric_id": format!("{:016X}", fabric.fabric_id),
                "compressed_fabric_id": format!("{:016X}", fabric.compressed_fabric_id),
                "node_id": fabric.node_id.raw(),
                "vendor_id": fabric.vendor_id.raw(),
                "label": fabric.label,
            })),
            "max_nodes": settings.max_nodes,
            "report_interval_s": settings.report_interval.as_secs(),
            "nodes": nodes,
            "commissioning": commissioning,
            "bluetooth": bluetooth,
            "setup": self.setup(),
            "attestation": {
                "accept": settings.policy.accepted().map(|kind| kind.name()).collect::<Vec<_>>(),
                "trust": self.shared.trust.as_ref().map(trust::Status::to_json),
            },
            "storage": {
                "last_error": health.storage_error.as_ref().map(|(time, message)| json!({
                    "time": unix_seconds(*time),
                    "message": message,
                })),
                "unreadable_records": health.unreadable_records,
            },
            "removals": health.removals,
        });
        #[cfg(feature = "groups")]
        {
            state["groups"] = groups;
        }
        // A service whose node does not advertise says nothing of it, as before.
        #[cfg(feature = "ble")]
        if let Some(pairing) = pairing {
            state["bluetooth_pairing"] = pairing.to_json();
        }
        // A build without Thread networks says nothing of them, as before.
        #[cfg(feature = "thread")]
        {
            state["thread"] = match &settings.threads {
                Threads::Enabled(part) => part.status(),
                _ => json!({ "enabled": false, "networks": null, "default": null, "error": null }),
            };
            // A build without the radio says nothing of it, as before.
            #[cfg(feature = "thread-radio")]
            {
                state["thread"]["radio"] = thread_radio;
            }
        }
        state
    }

    /// Says in the log, once and beside everything else, whether the Bluetooth that is
    /// switched on can be used. A radio that is missing is a warning and stops nothing.
    fn announce_bluetooth(&self) {
        let (Radio::Enabled { adapter }, Some(controller)) =
            (self.shared.settings.radio.clone(), self.controller.clone())
        else {
            return;
        };
        tokio::spawn(async move {
            let adapter = adapter.as_deref().unwrap_or("the first one");
            match tokio::time::timeout(BLUETOOTH_PROBE_TIMEOUT, controller.bluetooth()).await {
                Ok(Ok(BluetoothState::Ready)) => info!(adapter, "Bluetooth is ready"),
                Ok(Ok(BluetoothState::Unavailable(fault))) => warn!(
                    adapter,
                    reason = fault.name(),
                    "Bluetooth is not available: {}; devices on the network are commissioned \
                     as before",
                    fault_advice(fault)
                ),
                Ok(Err(_)) => {}
                Err(_) => warn!(
                    adapter,
                    "Bluetooth is not available: the Bluetooth service of the system did not \
                     answer in time; devices on the network are commissioned as before"
                ),
            }
        });
    }

    /// The controller in one line for the service's status: its state and, when it is not
    /// running or runs without its fabric, why.
    #[cfg(any(feature = "mgmt-api", test))]
    pub(crate) fn summary(&self) -> (&'static str, Option<String>) {
        let health = self.shared.health();
        match &health.phase {
            Phase::Running => ("running", health.fabric_problem.clone()),
            Phase::Failed(reason) => ("failed", Some(reason.clone())),
            Phase::Stopping => ("stopping", None),
            Phase::Stopped => ("stopped", None),
        }
    }
}

fn unknown_commissioning(id: u64) -> Failure {
    Failure::new(
        ErrorCode::UnknownCommissioning,
        format!(
            "there is no commissioning {id}: the service keeps the one that runs and the last one that ended"
        ),
    )
}

/// Where the controller shows its nodes to the adapters, and what it must know for it.
pub(crate) struct Outward {
    /// The picture the adapters read.
    pub(crate) hub: Arc<ControlledHub>,
    /// The unique id of this node itself, so that it is never bridged on to itself.
    pub(crate) own_unique_id: String,
    /// What became of the parts that are bridged on, as the adapter that does it says.
    pub(crate) outcomes: Arc<outcome::Outcomes>,
}

/// The running controller of the service: its handle, its actor and what stops them.
pub(crate) struct Host {
    service: ControllerService,
    stop: Option<oneshot::Sender<()>>,
    actor: Option<JoinHandle<()>>,
    /// What shows the adapters the firmware of the nodes, and what keeps the findings of
    /// updates current where something is looked at.
    updating: Vec<JoinHandle<()>>,
}

impl Host {
    /// Starts the actor as [`start_with`](Self::start_with) does, with a picture of the
    /// nodes nobody reads. Only the tests of the control socket use it, which is on Unix only.
    #[cfg(all(test, unix))]
    pub(crate) fn start(
        controller: Arc<dyn ControllerRunning>,
        fabric: Option<ControllerFabricInfo>,
        storage: Arc<dyn Storage>,
        settings: Settings,
        trust: Option<trust::Status>,
    ) -> Self {
        let outward = Outward {
            hub: ControlledHub::new(),
            own_unique_id: String::new(),
            outcomes: Arc::default(),
        };
        Self::start_with(controller, fabric, storage, settings, trust, outward)
    }

    /// Starts the actor over a controller the engine has started: it loads the registry
    /// from `storage`, subscribes to its nodes and shows them in the hub of `outward`. A
    /// registry that cannot be loaded leaves a controller that says so.
    pub(crate) fn start_with(
        controller: Arc<dyn ControllerRunning>,
        fabric: Option<ControllerFabricInfo>,
        storage: Arc<dyn Storage>,
        settings: Settings,
        trust: Option<trust::Status>,
        outward: Outward,
    ) -> Self {
        let shared = Arc::new(Shared {
            health: Mutex::new(Health {
                phase: Phase::Running,
                fabric,
                fabric_problem: None,
                storage_error: None,
                unreadable_records: Vec::new(),
                removals: VecDeque::new(),
            }),
            settings,
            trust,
        });
        let (ops, received) = mpsc::channel(32);
        let (changes, commissioning) = watch::channel(None);
        let (stop, stopped) = oneshot::channel();
        let groups = groups::Sender::new(Arc::clone(&controller));
        let updates = updates::Updates::load(
            shared.settings.updates.clone(),
            Arc::clone(&storage),
            Arc::clone(&controller),
        );
        let hub = Arc::clone(&outward.hub);
        let looks = shared.settings.updates.check || shared.settings.updates.dir.is_some();
        let service = ControllerService {
            shared: Arc::clone(&shared),
            ops,
            commissioning,
            controller: Some(Arc::clone(&controller)),
            discoveries: Arc::new(Semaphore::new(DISCOVERIES)),
            groups: Some(Arc::clone(&groups)),
            updates: Some(Arc::clone(&updates)),
            #[cfg(feature = "ble")]
            pairing: Arc::default(),
        };
        let actor = tokio::spawn(actor::run(actor::Parts {
            controller,
            storage,
            updates: Arc::clone(&updates),
            shared,
            ops: received,
            commissioning: changes,
            stop: stopped,
            outward,
            service: service.clone(),
            groups,
        }));
        let mut updating = vec![tokio::spawn(
            Arc::clone(&updates).run_shown(service.clone(), hub),
        )];
        // Without a ledger and without a folder there is nothing to keep current.
        if looks {
            updating.push(tokio::spawn(updates.run(service.clone())));
        }
        Self {
            service,
            stop: Some(stop),
            actor: Some(actor),
            updating,
        }
    }

    /// A controller that did not start: it answers every request with the reason, and its
    /// state says it.
    pub(crate) fn failed(reason: String, settings: Settings, trust: Option<trust::Status>) -> Self {
        let (ops, _) = mpsc::channel(1);
        let (_, commissioning) = watch::channel(None);
        Self {
            service: ControllerService {
                shared: Arc::new(Shared {
                    health: Mutex::new(Health {
                        phase: Phase::Failed(reason),
                        fabric: None,
                        fabric_problem: None,
                        storage_error: None,
                        unreadable_records: Vec::new(),
                        removals: VecDeque::new(),
                    }),
                    settings,
                    trust,
                }),
                ops,
                commissioning,
                controller: None,
                discoveries: Arc::new(Semaphore::new(DISCOVERIES)),
                groups: None,
                updates: None,
                #[cfg(feature = "ble")]
                pairing: Arc::default(),
            },
            stop: None,
            actor: None,
            updating: Vec::new(),
        }
    }

    /// The interface to the controller.
    pub(crate) fn service(&self) -> ControllerService {
        self.service.clone()
    }

    /// Stops the controller before the node stops: a commissioning in progress is
    /// cancelled, removals in flight are ended (their nodes are deleted), the registry is
    /// written and the engine's controller stopped. Bounded by [`STOP_TIMEOUT`].
    pub(crate) async fn stop(mut self) {
        {
            let mut health = self.service.shared.health();
            if health.phase == Phase::Running {
                health.phase = Phase::Stopping;
            }
        }
        for task in self.updating.drain(..) {
            task.abort();
            let _ = task.await;
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(mut actor) = self.actor.take() {
            match tokio::time::timeout(STOP_TIMEOUT, &mut actor).await {
                Ok(Ok(())) => info!("controller stopped"),
                Ok(Err(error)) => warn!(%error, "the controller task failed"),
                Err(_) => {
                    warn!(
                        "the controller did not stop within {} seconds and was aborted; values \
                         collected since the last write may be lost",
                        STOP_TIMEOUT.as_secs()
                    );
                    actor.abort();
                }
            }
        }
        let mut health = self.service.shared.health();
        if matches!(health.phase, Phase::Running | Phase::Stopping) {
            health.phase = Phase::Stopped;
        }
    }
}

/// The storage key of the fabric id of the controller's fabric.
pub(crate) const FABRIC_ID_KEY: &str = "service/controller-fabric-id";

/// The fabric id of the controller's fabric: drawn at random at the first start in
/// controller mode and kept in the state directory, so that two installations do not share
/// one. A service that goes back to bridge mode keeps it, unused.
fn fabric_id(storage: &dyn Storage) -> Result<u64, String> {
    let stored = storage
        .load(FABRIC_ID_KEY)
        .map_err(|error| format!("the fabric id cannot be read: {error}"))?;
    if let Some(bytes) = stored {
        return std::str::from_utf8(&bytes)
            .ok()
            .filter(|text| text.len() == 16)
            .and_then(|text| u64::from_str_radix(text, 16).ok())
            .filter(|id| *id != 0)
            .ok_or_else(|| {
                // Not replaced: a new id would be another fabric, and the devices of the
                // old one would be lost to it.
                format!(
                    "the stored fabric id `{FABRIC_ID_KEY}` is corrupt; restore the state \
                     directory from a backup"
                )
            });
    }
    let mut bytes = [0_u8; 8];
    let id = loop {
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("no fabric id can be drawn: {error}"))?;
        let id = u64::from_be_bytes(bytes);
        if id != 0 {
            break id;
        }
    };
    storage
        .store(FABRIC_ID_KEY, format!("{id:016X}").as_bytes())
        .map_err(|error| format!("the fabric id cannot be stored: {error}"))?;
    Ok(id)
}

/// The controller of a running service with what keeps its trust roots current.
pub(crate) struct Started {
    host: Host,
    trust: Option<JoinHandle<()>>,
}

impl Started {
    /// The interface to the controller.
    pub(crate) fn service(&self) -> ControllerService {
        self.host.service()
    }

    /// Stops the controller; see [`Host::stop`]. The engine is no longer referred to when
    /// this returns.
    pub(crate) async fn stop(self) {
        if let Some(trust) = self.trust {
            trust.abort();
            let _ = trust.await;
        }
        self.host.stop().await;
    }
}

/// Starts the controller on the running node of `engine`, as the configuration says.
///
/// Never fails: a controller that cannot start is one that says why to whoever asks, and
/// the node runs as a bridge. The start does not wait for the network: the controller
/// begins with the trust roots on disk and the ledgers are fetched behind it.
pub(crate) async fn start(
    engine: Arc<matter_rs_engine_rsmatter::RsMatterEngine>,
    config: &matter_rs_config::Config,
    storage: Arc<dyn Storage>,
    state_dir: &std::path::Path,
    outward: Outward,
    #[cfg(feature = "ble-proxy")] lent: Option<crate::lent_radio::LentRadios>,
) -> Started {
    use matter_rs_engine::Engine as _;

    let section = config.controller.clone().unwrap_or_default();
    let settings = Settings {
        max_nodes: section.max_nodes,
        report_interval: section.report_interval,
        fabric_label: section.fabric_label.clone(),
        policy: section.attestation.policy.clone(),
        radio: Radio::configured(config),
        #[cfg(any(feature = "ble", feature = "ble-proxy"))]
        wifi: section.wifi.as_ref().map(|wifi| {
            NetworkCredentials::wifi(wifi.ssid.clone(), wifi.password.expose().clone())
        }),
        #[cfg(not(any(feature = "ble", feature = "ble-proxy")))]
        wifi: None,
        updates: updates::Settings::configured(&section.updates, state_dir),
        #[cfg(feature = "ble-proxy")]
        lent,
        #[cfg(feature = "thread")]
        threads: if config.thread {
            let part = thread::Part::load(Arc::clone(&storage), Arc::new(thread::MdnsLan::new()));
            #[cfg(feature = "thread-radio")]
            let part = match &config.thread_radio {
                Some(radio) => {
                    part.with_radio(thread::radio::Radio::of_this_machine(radio.clone()))
                }
                None => part,
            };
            let part = Arc::new(part);
            #[cfg(feature = "thread-radio")]
            part.watch_radio();
            Threads::Enabled(part)
        } else {
            Threads::Disabled
        },
        #[cfg(not(feature = "thread"))]
        threads: Threads::NotBuilt,
    };
    let trust = trust::Trust::new(
        &section.attestation,
        state_dir,
        Arc::new(|der: &[u8]| {
            matter_rs_engine_rsmatter::paa_key_id(der).map_err(|error| error.to_string())
        }),
    );
    let status = trust.status();
    // A controller that does not start shows no nodes: whoever waits for the picture is told
    // at once that none comes.
    let hub = Arc::clone(&outward.hub);
    let failed = |reason: String, settings: Settings| {
        warn!("the controller did not start: {reason}; the bridge runs without it");
        hub.close();
        Started {
            host: Host::failed(reason, settings, Some(status.clone())),
            trust: None,
        }
    };

    let fabric_id = match fabric_id(&*storage) {
        Ok(id) => id,
        Err(reason) => return failed(reason, settings),
    };
    let roots = trust.load().await;
    let Some(controller_engine) = engine.controller() else {
        return failed(String::from("the engine has no controller"), settings);
    };
    let identity = matter_rs_engine::ControllerIdentity {
        fabric_id,
        node_id: OWN_NODE,
        vendor_id: VendorId::new(config.node.vendor_id),
        fabric_label: section.fabric_label,
    };
    let controller = match controller_engine.start_controller(identity, roots).await {
        Ok(controller) => controller,
        Err(error) => {
            let mut reason = error.to_string();
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                reason.push_str(": ");
                reason.push_str(&cause.to_string());
                source = cause.source();
            }
            return failed(reason, settings);
        }
    };
    let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
    let fabric = match controller.fabric().await {
        Ok(fabric) => {
            tracing::info!(
                fabric = %format_args!("{:016X}", fabric.compressed_fabric_id),
                node = fabric.node_id.raw(),
                "controller fabric"
            );
            Some(fabric)
        }
        Err(error) => {
            warn!(%error, "the controller's fabric cannot be read");
            None
        }
    };
    let host = Host::start_with(controller, fabric, storage, settings, Some(status), outward);
    host.service().announce_bluetooth();
    let trust = trust.follow(Arc::new(move |roots| {
        let engine = Arc::clone(&engine);
        Box::pin(async move { engine.set_attestation_trust(roots).await })
    }));
    Started { host, trust }
}
