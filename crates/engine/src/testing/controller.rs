//! An in-memory controller engine with simulated devices, for testing controller code without
//! a Matter stack and without a network.
//!
//! [`FakeControllerEngine`] implements [`ControllerEngine`] and [`ControllerRunning`] over a
//! small world of [`FakeDevice`]s the test adds with [`FakeControllerEngine::add_device`]. A
//! device has endpoints, clusters, attributes with data versions, commands with effects and an
//! event log; it can be commissioned by its pairing code or its address, read, written, invoked
//! and subscribed to. The test keeps the device handle and plays the device and the network
//! through it: change a value, emit an event, take the device off the network, restart it, drop
//! its sessions, make a commissioning step fail or take time, give it attestation findings,
//! let it report on a schedule, add and remove endpoints, let it refuse to be decommissioned.
//! A device that describes the Operational Credentials cluster on its root endpoint with the
//! attributes `Fabrics` and `CurrentFabricIndex` keeps them as the controller reads them: its
//! own entry only.
//!
//! It also plays other administrators: it puts the device on a further fabric
//! ([`FakeDevice::add_fabric`]), opens an enhanced commissioning window as such an
//! administrator would ([`FakeDevice::open_enhanced_window`]) and lets the device refuse a
//! window ([`FakeDevice::refuse_window`]).
//!
//! # Bluetooth
//!
//! A device is on the network, or in radio range only ([`FakeReach`]): then it is found over
//! Bluetooth, and one that joins a network with credentials is on the network once it was
//! given a network the world has ([`FakeControllerEngine::accept_network`]). The fake has a
//! radio unless the test takes it away ([`FakeControllerEngine::set_bluetooth`]), and
//! [`FakeControllerEngine::bluetooth_is_idle`] says whether a commissioning uses it.
//!
//! # Updates
//!
//! A device that describes the OTA Software Update Requestor cluster
//! ([`FakeDeviceConfig::updatable`]) takes firmware updates: the fake reads and checks the
//! image as a real engine does and plays the device, which asks, fetches and applies as its
//! [`FakeUpdateBehaviour`] says, or does not.
//!
//! # The node
//!
//! A controller lives on the node its engine runs. The fake runs no node, so
//! [`FakeControllerEngine::start_node`] stands in for
//! [`Engine::start`](crate::Engine::start): it brings the storage the node would have, and
//! [`FakeControllerEngine::stop_node`] ends a controller that runs as a stopping node does.
//!
//! # Time
//!
//! The fake has a clock of its own that starts at zero and moves only when the test calls
//! [`FakeControllerEngine::advance`]. Nothing in it sleeps. Delays a test configures
//! ([`FakeDevice::set_step_delay`], [`FakeDevice::set_response_delay`]), report schedules and
//! the liveness of subscriptions run on that clock, so a test of timing is exact and takes no
//! time: a request that is delayed stays pending until the clock has moved far enough.
//!
//! # Simplifications
//!
//! The fake keeps the rules of the [`controller`](crate::controller) module with these
//! simplifications: discovery returns at once instead of listening for its window; a device
//! that is off the network fails a request at once instead of after a timeout; the minimum
//! interval of a subscription is ignored (every change is one report); a subscription whose
//! device is on the network and holds it never times out, because the device's empty keep-alive
//! reports are implied instead of sent; a delayed request is answered from the device's state
//! at the moment the request future is polled after the delay; pairing codes are placeholders,
//! not valid Matter payloads (11 digits and `MT:` texts that only this fake understands);
//! nothing is encrypted, and the fabric's root key is a placeholder that is merely unique.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::controller::{
    AttestationFinding, AttestationPolicy, AttestationTrust, AttributeOutcome, AttributePath,
    AttributeReport, AttributeWrite, BluetoothState, CommandPath, Commissionable,
    CommissionableFilter, CommissionedNode, CommissioningOptions, CommissioningStep,
    ConcreteAttributePath, ConcreteEventPath, ControllerCapabilities, ControllerEngine,
    ControllerEvent, ControllerFabricInfo, ControllerIdentity, ControllerRunning, EventOutcome,
    EventPath, EventPriority, EventRecord, EventReport, EventTimestamp, GROUP_KEY_LEN,
    GroupCommand, GroupKey, InvokeResult, MAX_FABRIC_LABEL_LEN, MAX_WINDOW_TIMEOUT,
    MIN_WINDOW_TIMEOUT, Medium, NetworkCredentials, NetworkKind, NodeFabric, OpenedWindow,
    PairingTarget, PeerStatus, SearchOver, SubscribeRequest, SubscriptionLossCause, WriteResult,
};
use crate::engine::{BoxFuture, StopReason, Window};
use crate::error::Error;
use crate::id::{
    AttributeId, ClusterId, CommandId, EndpointId, EventId, FabricIndex, GroupId, NodeId,
    ProductId, ROOT_ENDPOINT, SubscriptionId, VendorId,
};
use crate::identity::{MATTER_PORT, MAX_DISCRIMINATOR};
use crate::secret::Secret;
use crate::status::Status;
use crate::storage::Storage;
use crate::update::{DeviceFirmware, UpdateEnd, UpdateRequest};
use crate::value::Value;

#[path = "controller_update.rs"]
mod updates;

pub use updates::FakeUpdateBehaviour;
use updates::UpdateSlot;

/// How long after the agreed maximum interval the fake declares a subscription dead: the time
/// it allows a report to take on its way.
///
/// A subscription whose device stopped reporting at time `t` (it went off the network or
/// restarted) is lost at `last report + max interval + LIVENESS_ALLOWANCE` on the fake's clock,
/// where the last report is the latest report or implied keep-alive up to `t`.
pub const LIVENESS_ALLOWANCE: Duration = Duration::from_secs(5);

/// The storage key the fake keeps the controller's fabric under.
const FABRIC_KEY: &str = "engine/controller/fabric";

/// Where the fake keeps the keys of the controller's groups in the node's storage.
const GROUP_KEYS_KEY: &str = "engine/controller/group-keys";

/// The length of the placeholder root key: the size of an uncompressed P-256 point.
const ROOT_KEY_LENGTH: usize = 65;

/// Ids of the clusters [`FakeDeviceConfig::light`] carries, from the Matter data model
/// (`data_model/1.6/clusters` in <https://github.com/project-chip/connectedhomeip>).
pub mod light {
    use crate::id::{AttributeId, ClusterId, CommandId, EndpointId};

    /// The endpoint that carries the On/Off cluster.
    pub const ENDPOINT: EndpointId = EndpointId::new(1);
    /// The Basic Information cluster on the root endpoint.
    pub const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
    /// `VendorID` of Basic Information.
    pub const VENDOR_ID: AttributeId = AttributeId::new(0x0002);
    /// `ProductID` of Basic Information.
    pub const PRODUCT_ID: AttributeId = AttributeId::new(0x0004);
    /// `NodeLabel` of Basic Information: writable.
    pub const NODE_LABEL: AttributeId = AttributeId::new(0x0005);
    /// The Administrator Commissioning cluster on the root endpoint.
    pub const ADMINISTRATOR_COMMISSIONING: ClusterId = ClusterId::new(0x003C);
    /// `WindowStatus` of Administrator Commissioning.
    pub const WINDOW_STATUS: AttributeId = AttributeId::new(0x0000);
    /// `OpenCommissioningWindow` of Administrator Commissioning: needs a timed interaction.
    pub const OPEN_COMMISSIONING_WINDOW: CommandId = CommandId::new(0x00);
    /// The On/Off cluster.
    pub const ON_OFF: ClusterId = ClusterId::new(0x0006);
    /// `OnOff` of On/Off.
    pub const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
    /// `Off` of On/Off.
    pub const OFF: CommandId = CommandId::new(0x00);
    /// `On` of On/Off.
    pub const ON: CommandId = CommandId::new(0x01);
    /// `Toggle` of On/Off.
    pub const TOGGLE: CommandId = CommandId::new(0x02);
    /// `SoftwareVersion` of Basic Information: what a device that takes updates runs.
    pub const SOFTWARE_VERSION: AttributeId = AttributeId::new(0x0009);
    /// The OTA Software Update Requestor cluster, on the root endpoint of a device that
    /// takes updates.
    pub const OTA_REQUESTOR: ClusterId = ClusterId::new(0x002A);
    /// `UpdatePossible` of the OTA Software Update Requestor.
    pub const UPDATE_POSSIBLE: AttributeId = AttributeId::new(0x0001);
    /// `UpdateState` of the OTA Software Update Requestor.
    pub const UPDATE_STATE: AttributeId = AttributeId::new(0x0002);
}

/// What a simulated device is made of.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeDeviceConfig {
    /// The vendor id the device announces and reports.
    pub vendor_id: VendorId,
    /// The product id the device announces and reports.
    pub product_id: ProductId,
    /// The 12-bit commissioning discriminator.
    pub discriminator: u16,
    /// The passcode of the device's commissioning window.
    pub passcode: Secret<u32>,
    /// The device name the device announces, if any.
    pub device_name: Option<String>,
    /// What an attestation check finds on the device; empty for a clean device.
    pub findings: Vec<AttestationFinding>,
    /// The endpoints of the device.
    pub endpoints: Vec<FakeEndpoint>,
    /// How the device is reached before it is commissioned.
    pub reach: FakeReach,
}

/// How a simulated device is reached before it is commissioned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FakeReach {
    /// It is on the IP network and announces itself there.
    #[default]
    Network,
    /// It is in radio range and advertises over Bluetooth while its commissioning window is
    /// open. With a `network` it is on no network until it is given one of that kind; without
    /// one it has a cable, and is on the IP network as well.
    Bluetooth {
        /// The kind of network the device joins with credentials.
        network: Option<NetworkKind>,
    },
}

impl FakeDeviceConfig {
    /// A device without endpoints: test vendor `0xFFF1`, product `0x8001`, the development
    /// passcode `20202021`, no attestation findings.
    #[must_use]
    pub fn new(discriminator: u16) -> Self {
        Self {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            discriminator,
            passcode: Secret::new(20_202_021),
            device_name: None,
            findings: Vec::new(),
            endpoints: Vec::new(),
            reach: FakeReach::Network,
        }
    }

    /// The same device, reached as `reach` says.
    #[must_use]
    pub fn reached(mut self, reach: FakeReach) -> Self {
        self.reach = reach;
        self
    }

    /// An on/off light, with the ids of [`light`]: the root endpoint with Basic Information
    /// (`VendorID`, `ProductID`, a writable `NodeLabel`) and Administrator Commissioning
    /// (`WindowStatus`, and `OpenCommissioningWindow`, which needs a timed interaction), and
    /// endpoint 1 with On/Off (`OnOff`, off at first, and `Off`, `On` and `Toggle`, which
    /// change it).
    #[must_use]
    pub fn light(discriminator: u16) -> Self {
        let mut config = Self::new(discriminator);
        config.endpoints = vec![
            FakeEndpoint {
                id: ROOT_ENDPOINT,
                clusters: vec![
                    FakeCluster {
                        id: light::BASIC_INFORMATION,
                        attributes: vec![
                            FakeAttribute::read_only(
                                light::VENDOR_ID,
                                Value::U16(config.vendor_id.raw()),
                            ),
                            FakeAttribute::read_only(
                                light::PRODUCT_ID,
                                Value::U16(config.product_id.raw()),
                            ),
                            FakeAttribute::writable(light::NODE_LABEL, Value::Utf8(String::new())),
                        ],
                        commands: Vec::new(),
                        events: Vec::new(),
                    },
                    FakeCluster {
                        id: light::ADMINISTRATOR_COMMISSIONING,
                        attributes: vec![FakeAttribute::read_only(
                            light::WINDOW_STATUS,
                            Value::U8(0),
                        )],
                        commands: vec![FakeCommand {
                            id: light::OPEN_COMMISSIONING_WINDOW,
                            timed: true,
                            effects: Vec::new(),
                            answer: InvokeResult::Status(PeerStatus::SUCCESS),
                        }],
                        events: Vec::new(),
                    },
                ],
            },
            FakeEndpoint {
                id: light::ENDPOINT,
                clusters: vec![FakeCluster {
                    id: light::ON_OFF,
                    attributes: vec![FakeAttribute::read_only(
                        light::ON_OFF_ATTRIBUTE,
                        Value::Bool(false),
                    )],
                    commands: vec![
                        FakeCommand::setting(
                            light::OFF,
                            light::ON_OFF_ATTRIBUTE,
                            Value::Bool(false),
                        ),
                        FakeCommand::setting(light::ON, light::ON_OFF_ATTRIBUTE, Value::Bool(true)),
                        FakeCommand {
                            id: light::TOGGLE,
                            timed: false,
                            effects: vec![FakeEffect::Toggle(light::ON_OFF_ATTRIBUTE)],
                            answer: InvokeResult::Status(PeerStatus::SUCCESS),
                        },
                    ],
                    events: Vec::new(),
                }],
            },
        ];
        config
    }

    /// The light of [`light`](Self::light) as a device that takes updates: its Basic
    /// Information also has `SoftwareVersion`, at 1, and its root endpoint carries the OTA
    /// Software Update Requestor cluster with `UpdatePossible`, true, and `UpdateState`,
    /// idle. What it does with an update is set on the device
    /// ([`FakeDevice::set_update_behaviour`]).
    #[must_use]
    pub fn updatable(discriminator: u16) -> Self {
        let mut config = Self::light(discriminator);
        for endpoint in &mut config.endpoints {
            if endpoint.id != ROOT_ENDPOINT {
                continue;
            }
            for cluster in &mut endpoint.clusters {
                if cluster.id == light::BASIC_INFORMATION {
                    cluster.attributes.push(FakeAttribute::read_only(
                        light::SOFTWARE_VERSION,
                        Value::U32(1),
                    ));
                }
            }
            endpoint.clusters.push(FakeCluster {
                id: light::OTA_REQUESTOR,
                attributes: vec![
                    FakeAttribute::read_only(light::UPDATE_POSSIBLE, Value::Bool(true)),
                    FakeAttribute::read_only(light::UPDATE_STATE, Value::U8(1)),
                ],
                commands: Vec::new(),
                events: Vec::new(),
            });
        }
        config
    }
}

/// An endpoint of a simulated device.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeEndpoint {
    /// The endpoint id.
    pub id: EndpointId,
    /// The clusters on the endpoint.
    pub clusters: Vec<FakeCluster>,
}

/// A cluster of a simulated device.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeCluster {
    /// The cluster id.
    pub id: ClusterId,
    /// The attributes with their first values.
    pub attributes: Vec<FakeAttribute>,
    /// The commands the cluster accepts.
    pub commands: Vec<FakeCommand>,
    /// The events the cluster can emit.
    pub events: Vec<EventId>,
}

/// An attribute of a simulated device.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeAttribute {
    /// The attribute id.
    pub id: AttributeId,
    /// The first value.
    pub value: Value,
    /// Whether a controller may write it; a write to another attribute is answered
    /// `UnsupportedWrite`.
    pub writable: bool,
    /// Whether a write needs a timed interaction; without one it is answered
    /// `NeedsTimedInteraction`.
    pub timed: bool,
}

impl FakeAttribute {
    /// An attribute a controller can only read.
    #[must_use]
    pub const fn read_only(id: AttributeId, value: Value) -> Self {
        Self {
            id,
            value,
            writable: false,
            timed: false,
        }
    }

    /// An attribute a controller can write without a timed interaction.
    #[must_use]
    pub const fn writable(id: AttributeId, value: Value) -> Self {
        Self {
            id,
            value,
            writable: true,
            timed: false,
        }
    }
}

/// A command of a simulated device: what it does to the device and what the device answers.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeCommand {
    /// The command id.
    pub id: CommandId,
    /// Whether the command needs a timed interaction; without one it is answered
    /// `NeedsTimedInteraction` and has no effect.
    pub timed: bool,
    /// What the command changes in its own cluster.
    pub effects: Vec<FakeEffect>,
    /// What the device answers.
    pub answer: InvokeResult,
}

impl FakeCommand {
    /// A command that sets one attribute of its cluster and answers success.
    #[must_use]
    pub fn setting(id: CommandId, attribute: AttributeId, value: Value) -> Self {
        Self {
            id,
            timed: false,
            effects: vec![FakeEffect::Set(attribute, value)],
            answer: InvokeResult::Status(PeerStatus::SUCCESS),
        }
    }
}

/// What a command of a simulated device changes in its cluster.
#[derive(Debug, Clone, PartialEq)]
pub enum FakeEffect {
    /// Sets the attribute to the value.
    Set(AttributeId, Value),
    /// Inverts a boolean attribute; no effect on an attribute that holds no boolean.
    Toggle(AttributeId),
}

/// A command a controller invoked on a simulated device, as [`FakeDevice::invocations`]
/// records it.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeInvocation {
    /// The command.
    pub path: CommandPath,
    /// The fields it came with.
    pub fields: Value,
    /// The timeout of the timed interaction, when the command came in one.
    pub timed: Option<Duration>,
}

/// The in-memory controller engine and its world of devices. Cloning it gives another handle
/// on the same world.
#[derive(Clone, Debug)]
pub struct FakeControllerEngine {
    shared: Arc<Shared>,
}

/// A simulated device: the test's handle on it. Cloning it gives another handle on the same
/// device.
#[derive(Clone, Debug)]
pub struct FakeDevice {
    shared: Arc<Shared>,
    index: usize,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the world and wakes every pending future, so that each looks at the world again.
    fn change<R>(&self, change: impl FnOnce(&mut State) -> R) -> R {
        let (result, wakers) = {
            let mut state = self.lock();
            let result = change(&mut state);
            (result, core::mem::take(&mut state.wakers))
        };
        for waker in wakers {
            waker.wake();
        }
        result
    }

    /// Polls the world: a ready result may have changed it and wakes every pending future;
    /// a pending one is woken by the next change.
    fn poll<R>(&self, cx: &mut Context<'_>, poll: impl FnOnce(&mut State) -> Poll<R>) -> Poll<R> {
        let (result, wakers) = {
            let mut state = self.lock();
            let result = poll(&mut state);
            if result.is_pending() {
                if !state.wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
                    state.wakers.push(cx.waker().clone());
                }
                (result, Vec::new())
            } else {
                (result, core::mem::take(&mut state.wakers))
            }
        };
        for waker in wakers {
            waker.wake();
        }
        result
    }
}

/// The storage of the fake's node; shown without its content.
#[derive(Clone)]
struct NodeStorage(Arc<dyn Storage>);

impl core::fmt::Debug for NodeStorage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("NodeStorage")
    }
}

#[derive(Debug)]
struct State {
    capabilities: ControllerCapabilities,
    /// The fake's clock.
    now: Duration,
    devices: Vec<Device>,
    wakers: Vec<Waker>,
    /// Counts the starts; a handle of an earlier start is not running.
    generation: u64,
    running: bool,
    /// The storage of the node the controller lives on, while that node "runs".
    node: Option<NodeStorage>,
    fabric: Option<ControllerFabricInfo>,
    events: VecDeque<ControllerEvent>,
    jobs: BTreeMap<NodeId, Job>,
    subscriptions: BTreeMap<SubscriptionId, Subscription>,
    next_subscription: u64,
    schedules: Vec<Schedule>,
    /// Counts the enhanced windows opened in this world, so that each has codes of its own.
    windows_opened: u64,
    /// Whether the controller has a radio.
    bluetooth: BluetoothState,
    /// The networks of this world: what a device can join.
    networks: Vec<NetworkCredentials>,
    /// Whether the controller's fabric is gone from the fabric table of its node.
    fabric_missing: bool,
    /// Whether the fabric table of the node has no room for the controller's fabric.
    fabric_table_full: bool,
    /// Whether the failure to install the fabric again was reported.
    restore_failure_reported: bool,
    /// The keys of the groups the controller can send to.
    group_keys: BTreeMap<GroupId, GroupKey>,
    /// Whether the node has a network that reaches a group.
    group_network: bool,
    /// The update in progress.
    update: Option<UpdateSlot>,
    /// Counts the updates of this world.
    updates_begun: u64,
}

/// A fabric a device is on.
#[derive(Debug, Clone)]
struct Fabric {
    index: FabricIndex,
    root_key: Vec<u8>,
    node: NodeId,
    vendor_id: VendorId,
    fabric_id: u64,
    label: String,
}

/// The enhanced window of a device: its codes and when it closes.
#[derive(Debug, Clone)]
struct EnhancedWindow {
    manual_code: Secret<String>,
    qr_text: Secret<String>,
    discriminator: u16,
    until: Duration,
}

#[derive(Debug)]
struct Device {
    vendor_id: VendorId,
    product_id: ProductId,
    discriminator: u16,
    passcode: Secret<u32>,
    device_name: Option<String>,
    address: SocketAddr,
    manual_code: Secret<String>,
    qr_text: Secret<String>,
    findings: Vec<AttestationFinding>,
    clusters: BTreeMap<(EndpointId, ClusterId), Cluster>,
    endpoints: BTreeSet<EndpointId>,
    window: Option<Window>,
    /// The codes and the end of the window, while it is an enhanced one.
    enhanced: Option<EnhancedWindow>,
    /// The fabrics the device is on, in the order it joined them.
    fabrics: Vec<Fabric>,
    /// The index the next fabric gets; a device does not hand an index out twice.
    next_fabric_index: u8,
    /// The status the device refuses to open a window with, when it refuses.
    window_refusal: Option<PeerStatus>,
    online: bool,
    reach: FakeReach,
    /// Whether a device that joins a network with credentials has joined one.
    joined: bool,
    step_delay: Duration,
    response_delay: Duration,
    failure: Option<(CommissioningStep, String)>,
    max_interval: Option<Duration>,
    next_event_number: u64,
    event_log: Vec<(ConcreteEventPath, EventRecord)>,
    invocations: Vec<FakeInvocation>,
    /// The fabric labels the controller asked the device to set, in order.
    label_updates: Vec<String>,
    /// When the device started, on the fake's clock; the base of its event timestamps.
    started: Duration,
    /// Whether the device primes a subscription with its whole event log, whatever event
    /// number the request starts at.
    repeats_events: bool,
    /// The status the device refuses to be decommissioned with, when it refuses.
    decommission_refusal: Option<PeerStatus>,
    /// The groups the device's endpoints are members of, each with the key the device has
    /// for the group.
    groups: Vec<(EndpointId, GroupId, GroupKey)>,
    /// What the device does with an update it is told about.
    update_behaviour: FakeUpdateBehaviour,
    /// How long every stage of an update takes the device.
    update_delay: Duration,
}

#[derive(Debug)]
struct Cluster {
    data_version: u32,
    attributes: BTreeMap<AttributeId, FakeAttribute>,
    commands: BTreeMap<CommandId, FakeCommand>,
    events: BTreeSet<EventId>,
}

impl Cluster {
    /// The cluster a configuration describes, at its first data version.
    fn new(cluster: FakeCluster) -> Self {
        Self {
            data_version: 1,
            attributes: cluster
                .attributes
                .into_iter()
                .map(|attribute| (attribute.id, attribute))
                .collect(),
            commands: cluster
                .commands
                .into_iter()
                .map(|command| (command.id, command))
                .collect(),
            events: cluster.events.into_iter().collect(),
        }
    }
}

/// A commissioning in progress.
#[derive(Debug)]
struct Job {
    target: PairingTarget,
    policy: AttestationPolicy,
    options: CommissioningOptions,
    /// How the device was found, once it was.
    medium: Option<Medium>,
    /// The network the device is given, when it needs one.
    network: Option<NetworkCredentials>,
    device: Option<usize>,
    /// Index into [`CommissioningStep::ALL`] of the step that is next or in progress.
    step: usize,
    /// Whether the step at `step` has begun (its event is out) and ends at `due`.
    begun: bool,
    due: Duration,
    accepted: Vec<AttestationFinding>,
    outcome: Option<Result<CommissionedNode, Error>>,
}

#[derive(Debug)]
struct Subscription {
    node: NodeId,
    device: usize,
    attributes: Vec<AttributePath>,
    events: Vec<EventPath>,
    max_interval: Duration,
    /// The latest report or implied keep-alive.
    last_report: Duration,
    /// Whether the device still knows the subscription; a restart makes it forget.
    held: bool,
    /// Attributes that changed while the device could not report.
    dirty: BTreeSet<ConcreteAttributePath>,
    /// The number of the first event that has not been reported.
    next_event: u64,
}

#[derive(Debug)]
struct Schedule {
    device: usize,
    path: ConcreteAttributePath,
    every: Duration,
    values: Vec<Value>,
    next_value: usize,
    due: Duration,
}

impl Default for FakeControllerEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeControllerEngine {
    /// A controller engine without limits and without devices.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capabilities(ControllerCapabilities::unbounded())
    }

    /// A controller engine with the given limits; `None` in a limit means unlimited.
    #[must_use]
    pub fn with_capabilities(capabilities: ControllerCapabilities) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    capabilities,
                    now: Duration::ZERO,
                    devices: Vec::new(),
                    wakers: Vec::new(),
                    generation: 0,
                    running: false,
                    node: None,
                    fabric: None,
                    events: VecDeque::new(),
                    jobs: BTreeMap::new(),
                    subscriptions: BTreeMap::new(),
                    next_subscription: 1,
                    schedules: Vec::new(),
                    windows_opened: 0,
                    bluetooth: BluetoothState::Ready,
                    networks: Vec::new(),
                    fabric_missing: false,
                    fabric_table_full: false,
                    restore_failure_reported: false,
                    group_keys: BTreeMap::new(),
                    group_network: true,
                    update: None,
                    updates_begun: 0,
                }),
            }),
        }
    }

    /// Starts the node the controller lives on, with `storage` as its storage: what
    /// [`Engine::start`](crate::Engine::start) is for an engine with a Matter stack.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyRunning`] while the node runs.
    pub fn start_node(&self, storage: Arc<dyn Storage>) -> Result<(), Error> {
        self.shared.change(|state| {
            if state.node.is_some() {
                return Err(Error::AlreadyRunning);
            }
            state.node = Some(NodeStorage(storage));
            Ok(())
        })
    }

    /// Stops the node. A controller that runs on it stops with it, as
    /// [`ControllerRunning::stop`] stops it.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs.
    pub fn stop_node(&self) -> Result<(), Error> {
        self.shared.change(|state| {
            if state.node.take().is_none() {
                return Err(Error::NotRunning);
            }
            if state.running {
                let generation = state.generation;
                state.stop(generation)?;
            }
            Ok(())
        })
    }

    /// Whether the node runs.
    #[must_use]
    pub fn node_is_running(&self) -> bool {
        self.shared.lock().node.is_some()
    }

    /// An administrator of another fabric of the node removes the controller's fabric from
    /// it. The running controller loses its subscriptions and its commissionings in progress,
    /// reports [`ControllerEvent::FabricLost`] and installs the fabric again at once, unless
    /// the fabric table is full ([`set_fabric_table_full`](Self::set_fabric_table_full)).
    /// Nothing happens without a running controller or while the fabric is missing already.
    pub fn remove_controller_fabric(&self) {
        self.shared.change(State::lose_fabric);
    }

    /// Takes the network that reaches a group from the node, or gives it back: without it
    /// [`ControllerRunning::invoke_group`] fails with [`Error::NetworkUnavailable`].
    pub fn set_group_network(&self, available: bool) {
        self.shared.change(|state| state.group_network = available);
    }

    /// Fills the fabric table of the node, so that the controller's fabric cannot be
    /// installed again, or makes room in it: a fabric that is missing is installed then.
    pub fn set_fabric_table_full(&self, full: bool) {
        self.shared.change(|state| {
            state.fabric_table_full = full;
            state.restore_fabric();
        });
    }

    /// Whether the controller's fabric is missing on its node right now.
    #[must_use]
    pub fn fabric_is_missing(&self) -> bool {
        self.shared.lock().fabric_missing
    }

    /// Gives the controller a radio or takes it away; it has one at first.
    pub fn set_bluetooth(&self, bluetooth: BluetoothState) {
        self.shared.change(|state| state.bluetooth = bluetooth);
    }

    /// Adds a network to the world: a device that is given exactly these credentials joins
    /// it. A Wi-Fi network that is given with another password refuses the device, and a
    /// network the world does not have is not found.
    pub fn accept_network(&self, network: NetworkCredentials) {
        self.shared.change(|state| state.networks.push(network));
    }

    /// Whether no commissioning uses the radio: none that looks for its device over
    /// Bluetooth or has found it there is in progress.
    #[must_use]
    pub fn bluetooth_is_idle(&self) -> bool {
        let state = self.shared.lock();
        !state.jobs.values().any(|job| {
            job.outcome.is_none()
                && match job.medium {
                    Some(medium) => medium == Medium::Bluetooth,
                    None => job.options.search.bluetooth(),
                }
        })
    }

    /// Adds a device to the network: on the network, with its commissioning window open and
    /// on no fabric. It gets an address and pairing codes of its own.
    ///
    /// Of an endpoint, cluster, attribute or command that `config` lists twice, the last one
    /// counts.
    #[must_use]
    pub fn add_device(&self, config: FakeDeviceConfig) -> FakeDevice {
        let index = self.shared.change(|state| {
            let index = state.devices.len();
            let number = u16::try_from(index + 1).unwrap_or(u16::MAX);
            let mut clusters = BTreeMap::new();
            let mut endpoints = BTreeSet::new();
            for endpoint in config.endpoints {
                endpoints.insert(endpoint.id);
                for cluster in endpoint.clusters {
                    clusters.insert((endpoint.id, cluster.id), Cluster::new(cluster));
                }
            }
            state.devices.push(Device {
                vendor_id: config.vendor_id,
                product_id: config.product_id,
                discriminator: config.discriminator & MAX_DISCRIMINATOR,
                passcode: config.passcode,
                device_name: config.device_name,
                address: SocketAddr::new(
                    Ipv6Addr::new(0xFD00, 0, 0, 0, 0, 0, 0, number).into(),
                    MATTER_PORT,
                ),
                manual_code: Secret::new(format!("{:011}", 10_000_000_000_u64 + u64::from(number))),
                qr_text: Secret::new(format!("MT:FAKE{number:05}")),
                findings: config.findings,
                clusters,
                endpoints,
                window: Some(Window::Basic),
                enhanced: None,
                fabrics: Vec::new(),
                next_fabric_index: 1,
                window_refusal: None,
                online: true,
                reach: config.reach,
                joined: false,
                step_delay: Duration::ZERO,
                response_delay: Duration::ZERO,
                failure: None,
                max_interval: None,
                next_event_number: 1,
                event_log: Vec::new(),
                invocations: Vec::new(),
                label_updates: Vec::new(),
                started: state.now,
                repeats_events: false,
                decommission_refusal: None,
                groups: Vec::new(),
                update_behaviour: FakeUpdateBehaviour::default(),
                update_delay: Duration::ZERO,
            });
            index
        });
        FakeDevice {
            shared: Arc::clone(&self.shared),
            index,
        }
    }

    /// The fake's clock: how far [`advance`](Self::advance) has moved it.
    #[must_use]
    pub fn now(&self) -> Duration {
        self.shared.lock().now
    }

    /// Moves the fake's clock forward by `duration` and lets everything happen that is due on
    /// the way, in the order of its time: commissioning steps, scheduled reports, liveness
    /// timeouts. Requests that waited for a delay become ready.
    ///
    /// While a firmware update is in progress the clock moves less than `duration` when the
    /// update has something to do before: up to that moment, and on only once the future of
    /// [`ControllerRunning::update`] has been polled there. Whoever follows an update
    /// advances in a loop and polls it, or has it polled, in between.
    pub fn advance(&self, duration: Duration) {
        self.shared.change(|state| {
            let target = state.now.saturating_add(duration);
            // An update is a task of its own, polled by whoever asked for it, and not
            // something the clock runs. The clock does not go ahead of it: it stands
            // still while the task is at work, and goes up to the moment the task waits
            // for and no further until the task has been there.
            let target = match &state.update {
                Some(update) => target.min(update.due.unwrap_or(state.now).max(state.now)),
                None => target,
            };
            while let Some(due) = state.next_due().filter(|due| *due <= target) {
                state.now = state.now.max(due);
                state.run_due();
            }
            state.now = target;
            state.run_due();
        });
    }

    /// Whether a controller is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.shared.lock().running
    }

    /// How many subscriptions the running controller holds.
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.shared.lock().subscriptions.len()
    }
}

impl FakeDevice {
    /// The address the device answers on.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.shared.lock().devices[self.index].address
    }

    /// The device's manual pairing code: 11 digits that this fake understands.
    #[must_use]
    pub fn manual_code(&self) -> Secret<String> {
        self.shared.lock().devices[self.index].manual_code.clone()
    }

    /// The text of the device's QR code: an `MT:` text that this fake understands.
    #[must_use]
    pub fn qr_text(&self) -> Secret<String> {
        self.shared.lock().devices[self.index].qr_text.clone()
    }

    /// The passcode of the device's commissioning window.
    #[must_use]
    pub fn passcode(&self) -> Secret<u32> {
        self.shared.lock().devices[self.index].passcode.clone()
    }

    /// The device's discriminator.
    #[must_use]
    pub fn discriminator(&self) -> u16 {
        self.shared.lock().devices[self.index].discriminator
    }

    /// The value the device holds for an attribute, or `None` when it has no such attribute.
    #[must_use]
    pub fn read(&self, path: ConcreteAttributePath) -> Option<Value> {
        let state = self.shared.lock();
        state.devices[self.index]
            .attribute(&path)
            .map(|attribute| attribute.value.clone())
    }

    /// Changes an attribute on the device as the device itself would: the data version of its
    /// cluster goes up and every subscription that covers it gets a report. While the device
    /// is off the network the report waits until it is back.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAttribute`] when the device has no such attribute.
    pub fn set_attribute(&self, path: ConcreteAttributePath, value: Value) -> Result<(), Error> {
        self.shared
            .change(|state| state.set_attribute(self.index, path, value))
    }

    /// Adds an endpoint to the device, or replaces the one with the same id. The device
    /// reports nothing by itself, as a device does that only reports the lists naming the
    /// endpoint: the test changes those with [`set_attribute`](Self::set_attribute).
    pub fn add_endpoint(&self, endpoint: FakeEndpoint) {
        self.shared.change(|state| {
            let device = &mut state.devices[self.index];
            device.clusters.retain(|(id, _), _| *id != endpoint.id);
            device.endpoints.insert(endpoint.id);
            for cluster in endpoint.clusters {
                device
                    .clusters
                    .insert((endpoint.id, cluster.id), Cluster::new(cluster));
            }
        });
    }

    /// Removes an endpoint and everything on it from the device. The device reports nothing
    /// by itself; see [`add_endpoint`](Self::add_endpoint).
    pub fn remove_endpoint(&self, endpoint: EndpointId) {
        self.shared.change(|state| {
            let device = &mut state.devices[self.index];
            device.endpoints.remove(&endpoint);
            device.clusters.retain(|(id, _), _| *id != endpoint);
        });
    }

    /// Makes the device refuse to be decommissioned with `status`
    /// ([`Error::InteractionRefused`]); `None` lets it comply again.
    pub fn refuse_decommission(&self, status: Option<PeerStatus>) {
        self.shared
            .change(|state| state.devices[self.index].decommission_refusal = status);
    }

    /// Emits an event on the device and returns its event number. Subscriptions that cover it
    /// get a report; while the device is off the network the report waits until it is back.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownEvent`] when the device has no such event.
    pub fn emit_event(
        &self,
        path: ConcreteEventPath,
        priority: EventPriority,
        payload: Value,
    ) -> Result<u64, Error> {
        self.shared.change(|state| {
            let now = state.now;
            let device = &mut state.devices[self.index];
            let listed = device
                .clusters
                .get(&(path.endpoint, path.cluster))
                .is_some_and(|cluster| cluster.events.contains(&path.event));
            if !listed {
                return Err(Error::UnknownEvent {
                    endpoint: path.endpoint,
                    cluster: path.cluster,
                    event: path.event,
                });
            }
            let number = device.next_event_number;
            device.next_event_number += 1;
            let since_start = now.saturating_sub(device.started);
            device.event_log.push((
                path,
                EventRecord {
                    number,
                    priority,
                    timestamp: EventTimestamp::System(
                        u64::try_from(since_start.as_millis()).unwrap_or(u64::MAX),
                    ),
                    payload,
                },
            ));
            state.flush_device(self.index);
            Ok(number)
        })
    }

    /// Takes the device off the network: it answers nothing and reports nothing until
    /// [`go_online`](Self::go_online). It keeps its state and its subscriptions.
    pub fn go_offline(&self) {
        self.shared.change(|state| {
            if state.devices[self.index].online {
                state.settle_keep_alives(self.index);
                state.devices[self.index].online = false;
            }
        });
    }

    /// Puts the device back on the network. It announces itself and reports what changed
    /// meanwhile on the subscriptions that are still alive.
    pub fn go_online(&self) {
        self.shared.change(|state| {
            if !state.devices[self.index].online {
                state.devices[self.index].online = true;
                let now = state.now;
                for subscription in state.subscriptions.values_mut() {
                    if subscription.device == self.index && subscription.held {
                        subscription.last_report = now;
                    }
                }
                state.flush_device(self.index);
                state.announce(self.index);
            }
        });
    }

    /// Whether the device is on the network.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.shared.lock().devices[self.index].online
    }

    /// Whether the device can be reached over the IP network: it is switched on, and it was
    /// on the network from the start or has joined one.
    #[must_use]
    pub fn is_on_network(&self) -> bool {
        self.shared.lock().devices[self.index].on_network()
    }

    /// Restarts the device: it forgets its subscriptions and its event log, keeps its
    /// attribute values, its fabrics and its event counter, and announces itself when it is on
    /// the network. The controller notices the lost subscriptions by their liveness.
    pub fn restart(&self) {
        self.shared.change(|state| {
            state.settle_keep_alives(self.index);
            for subscription in state.subscriptions.values_mut() {
                if subscription.device == self.index {
                    subscription.held = false;
                }
            }
            let now = state.now;
            let device = &mut state.devices[self.index];
            device.event_log.clear();
            device.started = now;
            state.announce(self.index);
        });
    }

    /// Announces the device on the network as a restart would, without restarting it.
    pub fn announce(&self) {
        self.shared.change(|state| state.announce(self.index));
    }

    /// Loses the sessions between the controller and the device: every subscription on the
    /// device ends with [`SubscriptionLossCause::SessionLost`]. Later requests establish a new
    /// session.
    pub fn drop_sessions(&self) {
        self.shared.change(|state| {
            state.lose_subscriptions(self.index, SubscriptionLossCause::SessionLost);
        });
    }

    /// Makes the device end every subscription with `status`
    /// ([`SubscriptionLossCause::Peer`]).
    pub fn end_subscriptions(&self, status: PeerStatus) {
        self.shared.change(|state| {
            state.lose_subscriptions(self.index, SubscriptionLossCause::Peer(status));
        });
    }

    /// Opens the device's basic commissioning window, the one its own pairing codes are for.
    pub fn open_window(&self) {
        self.shared.change(|state| {
            let device = &mut state.devices[self.index];
            device.window = Some(Window::Basic);
            device.enhanced = None;
        });
    }

    /// Closes the device's commissioning window.
    pub fn close_window(&self) {
        self.shared.change(|state| {
            let device = &mut state.devices[self.index];
            device.window = None;
            device.enhanced = None;
        });
    }

    /// Opens an enhanced commissioning window on the device for `timeout` on the fake's clock,
    /// as another administrator of the device would, and returns its pairing codes. A window
    /// that was open is replaced.
    #[must_use]
    pub fn open_enhanced_window(&self, timeout: Duration) -> OpenedWindow {
        self.shared
            .change(|state| state.open_enhanced_window(self.index, timeout))
    }

    /// The kind of commissioning window the device has open, if any.
    #[must_use]
    pub fn window(&self) -> Option<Window> {
        self.shared.lock().devices[self.index].window
    }

    /// Whether a commissioning with `target` would find the device and be let in by its
    /// window: the device is on the network and the target carries the codes of the window
    /// that is open.
    #[must_use]
    pub fn answers_to(&self, target: &PairingTarget) -> bool {
        self.shared.lock().devices[self.index].answers_to(target)
    }

    /// Makes the device refuse to open a commissioning window with `status`
    /// ([`Error::InteractionRefused`]); `None` lets it comply again.
    pub fn refuse_window(&self, status: Option<PeerStatus>) {
        self.shared
            .change(|state| state.devices[self.index].window_refusal = status);
    }

    /// Puts the device on a further fabric, as another administrator that commissioned it
    /// through the window would, and returns the index the device gave the fabric. The
    /// window closes, as it does after every commissioning.
    pub fn add_fabric(
        &self,
        vendor_id: VendorId,
        fabric_id: u64,
        node: NodeId,
        label: &str,
    ) -> FabricIndex {
        self.shared.change(|state| {
            // A root key that no other fabric of this world has.
            let root_key = fresh_root_key();
            let device = &mut state.devices[self.index];
            device.window = None;
            device.enhanced = None;
            device.join(root_key, node, vendor_id, fabric_id, label)
        })
    }

    /// Sets the label of the fabric with `index`, as the administrator of that fabric would.
    /// `false` when the device has no such fabric.
    pub fn rename_fabric(&self, index: FabricIndex, label: &str) -> bool {
        self.shared.change(|state| {
            state.devices[self.index]
                .fabrics
                .iter_mut()
                .find(|fabric| fabric.index == index)
                .map(|fabric| fabric.label = String::from(label))
                .is_some()
        })
    }

    /// The fabric labels the controller asked the device to set, in order, refused ones
    /// included.
    #[must_use]
    pub fn label_updates(&self) -> Vec<String> {
        self.shared.lock().devices[self.index].label_updates.clone()
    }

    /// The indices of the fabrics the device is on, in the order it joined them.
    #[must_use]
    pub fn fabric_indices(&self) -> Vec<FabricIndex> {
        self.shared.lock().devices[self.index]
            .fabrics
            .iter()
            .map(|fabric| fabric.index)
            .collect()
    }

    /// Whether the device's commissioning window is open.
    #[must_use]
    pub fn is_commissionable(&self) -> bool {
        self.shared.lock().devices[self.index].window.is_some()
    }

    /// The node ids the device has on the fabrics it was commissioned into, in the order of
    /// commissioning.
    #[must_use]
    pub fn node_ids(&self) -> Vec<NodeId> {
        self.shared.lock().devices[self.index]
            .fabrics
            .iter()
            .map(|fabric| fabric.node)
            .collect()
    }

    /// Replaces what an attestation check finds on the device.
    pub fn set_findings(&self, findings: Vec<AttestationFinding>) {
        self.shared
            .change(|state| state.devices[self.index].findings = findings);
    }

    /// Makes every commissioning of the device fail at the end of `step` with `reason`, or,
    /// with `None`, lets commissioning succeed again.
    pub fn fail_commissioning_at(&self, failure: Option<(CommissioningStep, &str)>) {
        self.shared.change(|state| {
            state.devices[self.index].failure =
                failure.map(|(step, reason)| (step, String::from(reason)));
        });
    }

    /// Makes every commissioning step of the device take `delay` on the fake's clock. It
    /// applies to steps that begin after the call.
    pub fn set_step_delay(&self, delay: Duration) {
        self.shared
            .change(|state| state.devices[self.index].step_delay = delay);
    }

    /// Makes the device answer every read, write, invoke, subscribe and decommission `delay`
    /// later on the fake's clock. It applies to requests issued after the call.
    pub fn set_response_delay(&self, delay: Duration) {
        self.shared
            .change(|state| state.devices[self.index].response_delay = delay);
    }

    /// The maximum interval the device settles on for new subscriptions; `None` takes what
    /// the controller asks for.
    pub fn set_max_interval(&self, max_interval: Option<Duration>) {
        self.shared
            .change(|state| state.devices[self.index].max_interval = max_interval);
    }

    /// Makes the device ignore the event number a subscribe request starts at
    /// ([`SubscribeRequest::event_min`]): it primes every new subscription with all the events
    /// it still has, as a device does that does not honour the filter. `false` restores the
    /// filter.
    pub fn set_repeats_events(&self, repeats: bool) {
        self.shared
            .change(|state| state.devices[self.index].repeats_events = repeats);
    }

    /// Lets the device change an attribute on a schedule: every `every` on the fake's clock
    /// it sets the next of `values`, starting over after the last. The first change is due
    /// `every` from now.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAttribute`] when the device has no such attribute,
    /// [`Error::InvalidRequest`] for a zero period or no values.
    pub fn schedule_reports(
        &self,
        path: ConcreteAttributePath,
        every: Duration,
        values: Vec<Value>,
    ) -> Result<(), Error> {
        self.shared.change(|state| {
            if state.devices[self.index].attribute(&path).is_none() {
                return Err(unknown_attribute(&path));
            }
            if every.is_zero() || values.is_empty() {
                return Err(Error::InvalidRequest {
                    reason: String::from("a report schedule needs a period and values"),
                });
            }
            let due = state.now.saturating_add(every);
            state.schedules.push(Schedule {
                device: self.index,
                path,
                every,
                values,
                next_value: 0,
                due,
            });
            Ok(())
        })
    }

    /// Ends every schedule of the device.
    pub fn clear_schedules(&self) {
        self.shared.change(|state| {
            state
                .schedules
                .retain(|schedule| schedule.device != self.index);
        });
    }

    /// Makes `endpoint` of the device a member of `group` with `key` as the key the device
    /// has for the group, as an administrator of the controller's fabric does over the
    /// device's Group Key Management and Groups clusters. A command for the group reaches the
    /// endpoint while the device is on the controller's fabric and on the network, and the
    /// controller sends with the same key.
    pub fn join_group(&self, endpoint: EndpointId, group: GroupId, key: GroupKey) {
        self.shared.change(|state| {
            let groups = &mut state.devices[self.index].groups;
            groups.retain(|(member, of, _)| (*member, *of) != (endpoint, group));
            groups.push((endpoint, group, key));
        });
    }

    /// The groups the device's endpoints are members of, each once.
    #[must_use]
    pub fn groups(&self) -> Vec<GroupId> {
        let groups: BTreeSet<GroupId> = self.shared.lock().devices[self.index]
            .groups
            .iter()
            .map(|(_, group, _)| *group)
            .collect();
        groups.into_iter().collect()
    }

    /// Takes `endpoint` of the device out of `group`.
    pub fn leave_group(&self, endpoint: EndpointId, group: GroupId) {
        self.shared.change(|state| {
            state.devices[self.index]
                .groups
                .retain(|(member, of, _)| (*member, *of) != (endpoint, group));
        });
    }

    /// The software version the device runs: `SoftwareVersion` of its Basic Information,
    /// when it describes it.
    #[must_use]
    pub fn software_version(&self) -> Option<u32> {
        match self.read(ConcreteAttributePath::new(
            ROOT_ENDPOINT,
            light::BASIC_INFORMATION,
            light::SOFTWARE_VERSION,
        )) {
            Some(Value::U32(version)) => Some(version),
            _ => None,
        }
    }

    /// What the device is and runs, as an update compares it with an image: `None` for a
    /// device without a `SoftwareVersion`.
    #[must_use]
    pub fn firmware(&self) -> Option<DeviceFirmware> {
        let software_version = self.software_version()?;
        let state = self.shared.lock();
        let device = &state.devices[self.index];
        Some(DeviceFirmware {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            software_version,
        })
    }

    /// Sets what the device does with an update it is told about; it takes it by default.
    pub fn set_update_behaviour(&self, behaviour: FakeUpdateBehaviour) {
        self.shared
            .change(|state| state.devices[self.index].update_behaviour = behaviour);
    }

    /// Sets how long every stage of an update takes the device on the fake's clock: until
    /// it asks after the announcement, until it begins to fetch the image, until it asks
    /// whether it may apply it, until it is back. Nothing by default.
    pub fn set_update_delay(&self, delay: Duration) {
        self.shared
            .change(|state| state.devices[self.index].update_delay = delay);
    }

    /// The device asks the controller's node for an update by itself, as a device does
    /// from time to time: the version it is offered, `None` for "not available".
    #[must_use]
    pub fn asks_for_update(&self) -> Option<u32> {
        self.shared.lock().offer_for(self.index)
    }

    /// Every command controllers invoked on the device that reached it (an existing command,
    /// timed where it must be), in order.
    #[must_use]
    pub fn invocations(&self) -> Vec<FakeInvocation> {
        self.shared.lock().devices[self.index].invocations.clone()
    }

    /// How many of the running controller's subscriptions the device still knows.
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.shared
            .lock()
            .subscriptions
            .values()
            .filter(|subscription| subscription.device == self.index && subscription.held)
            .count()
    }
}

fn unknown_attribute(path: &ConcreteAttributePath) -> Error {
    Error::UnknownAttribute {
        endpoint: path.endpoint,
        cluster: path.cluster,
        attribute: path.attribute,
    }
}

/// A well-mixed 64-bit value for a counter (the finaliser of `SplitMix64`); the fake's stand-in
/// for key material.
const fn mix(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// A placeholder root key that no other fabric of this process has.
fn fresh_root_key() -> Vec<u8> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seed = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut key = Vec::with_capacity(ROOT_KEY_LENGTH);
    key.push(0x04);
    let mut block = seed;
    while key.len() < ROOT_KEY_LENGTH {
        block = mix(block);
        let room = ROOT_KEY_LENGTH - key.len();
        key.extend_from_slice(&block.to_be_bytes()[..room.min(8)]);
    }
    key
}

fn compressed_fabric_id(root_key: &[u8], fabric_id: u64) -> u64 {
    root_key.chunks(8).fold(fabric_id, |accumulator, chunk| {
        let mut bytes = [0_u8; 8];
        bytes[..chunk.len()].copy_from_slice(chunk);
        mix(accumulator ^ u64::from_be_bytes(bytes))
    })
}

/// The stored form of a fabric: fabric id, node id, vendor id, root key, label.
fn encode_fabric(fabric: &ControllerFabricInfo) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&fabric.fabric_id.to_be_bytes());
    bytes.extend_from_slice(&fabric.node_id.raw().to_be_bytes());
    bytes.extend_from_slice(&fabric.vendor_id.raw().to_be_bytes());
    bytes.extend_from_slice(&fabric.root_public_key);
    bytes.extend_from_slice(fabric.label.as_bytes());
    bytes
}

fn decode_fabric(bytes: &[u8]) -> Option<ControllerFabricInfo> {
    let (fabric_id, rest) = bytes.split_first_chunk::<8>()?;
    let (node_id, rest) = rest.split_first_chunk::<8>()?;
    let (vendor_id, rest) = rest.split_first_chunk::<2>()?;
    let (root_key, label) = rest.split_first_chunk::<ROOT_KEY_LENGTH>()?;
    let fabric_id = u64::from_be_bytes(*fabric_id);
    Some(ControllerFabricInfo {
        fabric_id,
        compressed_fabric_id: compressed_fabric_id(root_key, fabric_id),
        root_public_key: root_key.to_vec(),
        node_id: NodeId::new(u64::from_be_bytes(*node_id)),
        vendor_id: VendorId::new(u16::from_be_bytes(*vendor_id)),
        label: String::from_utf8(label.to_vec()).ok()?,
    })
}

/// The stored form of the group keys: for every group its id, the id of the key set, the
/// start of the key and the key.
fn encode_group_keys(keys: &BTreeMap<GroupId, GroupKey>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (group, key) in keys {
        bytes.extend_from_slice(&group.raw().to_be_bytes());
        bytes.extend_from_slice(&key.key_set.to_be_bytes());
        bytes.extend_from_slice(&key.epoch_start.to_be_bytes());
        bytes.extend_from_slice(key.epoch_key.expose());
    }
    bytes
}

fn decode_group_keys(mut bytes: &[u8]) -> Option<BTreeMap<GroupId, GroupKey>> {
    let mut keys = BTreeMap::new();
    while !bytes.is_empty() {
        let (group, rest) = bytes.split_first_chunk::<2>()?;
        let (key_set, rest) = rest.split_first_chunk::<2>()?;
        let (epoch_start, rest) = rest.split_first_chunk::<8>()?;
        let (epoch_key, rest) = rest.split_first_chunk::<GROUP_KEY_LEN>()?;
        keys.insert(
            GroupId::new(u16::from_be_bytes(*group)),
            GroupKey {
                key_set: u16::from_be_bytes(*key_set),
                epoch_key: Secret::new(*epoch_key),
                epoch_start: u64::from_be_bytes(*epoch_start),
            },
        );
        bytes = rest;
    }
    Some(keys)
}

/// Whether `code` has the shape of a pairing code: 11 or 21 digits, or an `MT:` text.
fn is_pairing_code(code: &str) -> bool {
    let digits = code.bytes().all(|byte| byte.is_ascii_digit());
    (digits && (code.len() == 11 || code.len() == 21))
        || code
            .strip_prefix("MT:")
            .is_some_and(|payload| !payload.is_empty())
}

impl Device {
    /// Puts the device on a fabric and returns the index the fabric gets.
    fn join(
        &mut self,
        root_key: Vec<u8>,
        node: NodeId,
        vendor_id: VendorId,
        fabric_id: u64,
        label: &str,
    ) -> FabricIndex {
        let index = FabricIndex::new(self.next_fabric_index);
        self.next_fabric_index = self.next_fabric_index.saturating_add(1);
        self.fabrics.push(Fabric {
            index,
            root_key,
            node,
            vendor_id,
            fabric_id,
            label: String::from(label),
        });
        index
    }

    /// Whether the device can be reached over the IP network.
    fn on_network(&self) -> bool {
        self.online
            && match self.reach {
                FakeReach::Network | FakeReach::Bluetooth { network: None } => true,
                FakeReach::Bluetooth { network: Some(_) } => self.joined,
            }
    }

    /// Whether the device advertises over Bluetooth.
    fn advertises(&self) -> bool {
        self.online && self.window.is_some() && matches!(self.reach, FakeReach::Bluetooth { .. })
    }

    /// Whether the device is seen over `medium`.
    fn seen_over(&self, medium: Medium) -> bool {
        match medium {
            Medium::Network => self.on_network(),
            Medium::Bluetooth => self.advertises(),
        }
    }

    /// Whether the window that is open lets `target` in.
    fn answers_to(&self, target: &PairingTarget) -> bool {
        if !self.online {
            return false;
        }
        match (self.window, target, &self.enhanced) {
            (Some(Window::Enhanced), PairingTarget::Code(code), Some(window)) => {
                window.manual_code == *code || window.qr_text == *code
            }
            (Some(Window::Basic), PairingTarget::Code(code), _) => {
                self.manual_code == *code || self.qr_text == *code
            }
            (Some(Window::Basic), PairingTarget::Address { address, passcode }, _) => {
                self.address == *address && self.passcode == *passcode
            }
            _ => false,
        }
    }

    fn attribute(&self, path: &ConcreteAttributePath) -> Option<&FakeAttribute> {
        self.clusters
            .get(&(path.endpoint, path.cluster))?
            .attributes
            .get(&path.attribute)
    }

    /// The status a device gives a path that does not exist.
    fn missing(&self, endpoint: EndpointId, cluster: ClusterId) -> Status {
        if !self.endpoints.contains(&endpoint) {
            Status::UnsupportedEndpoint
        } else if !self.clusters.contains_key(&(endpoint, cluster)) {
            Status::UnsupportedCluster
        } else {
            Status::UnsupportedAttribute
        }
    }

    /// What the device reports for `paths`: a value or a status for every concrete path, the
    /// existing attributes for every wildcard path, each attribute once.
    fn read(&self, paths: &[AttributePath]) -> Vec<AttributeReport> {
        let mut reports: Vec<AttributeReport> = Vec::new();
        let mut seen = BTreeSet::new();
        for path in paths {
            if let Some(concrete) = path.concrete() {
                if seen.insert(concrete) {
                    reports.push(self.report(concrete));
                }
                continue;
            }
            for ((endpoint, cluster), content) in &self.clusters {
                for attribute in content.attributes.keys() {
                    let concrete = ConcreteAttributePath::new(*endpoint, *cluster, *attribute);
                    if path.covers(&concrete) && seen.insert(concrete) {
                        reports.push(self.report(concrete));
                    }
                }
            }
        }
        reports
    }

    fn report(&self, path: ConcreteAttributePath) -> AttributeReport {
        let outcome = match self.clusters.get(&(path.endpoint, path.cluster)) {
            Some(cluster) => match cluster.attributes.get(&path.attribute) {
                Some(attribute) => AttributeOutcome::Value {
                    value: attribute.value.clone(),
                    data_version: cluster.data_version,
                },
                None => AttributeOutcome::Status(Status::UnsupportedAttribute.into()),
            },
            None => AttributeOutcome::Status(self.missing(path.endpoint, path.cluster).into()),
        };
        AttributeReport { path, outcome }
    }

    /// The logged events from number `from` on that `paths` cover.
    fn events_from(&self, paths: &[EventPath], from: u64) -> Vec<EventReport> {
        self.event_log
            .iter()
            .filter(|(path, record)| {
                record.number >= from && paths.iter().any(|wanted| wanted.covers(path))
            })
            .map(|(path, record)| EventReport {
                path: *path,
                outcome: EventOutcome::Event(record.clone()),
            })
            .collect()
    }

    /// Stores a value and bumps the data version; `false` when the device has no such
    /// attribute.
    fn store(&mut self, path: &ConcreteAttributePath, value: Value) -> bool {
        let Some(cluster) = self.clusters.get_mut(&(path.endpoint, path.cluster)) else {
            return false;
        };
        let Some(attribute) = cluster.attributes.get_mut(&path.attribute) else {
            return false;
        };
        attribute.value = value;
        cluster.data_version = cluster.data_version.wrapping_add(1);
        true
    }
}

impl State {
    fn require(&self, generation: u64) -> Result<(), Error> {
        if self.running && self.generation == generation {
            Ok(())
        } else {
            Err(Error::NotRunning)
        }
    }

    fn push(&mut self, event: ControllerEvent) {
        if self.running {
            self.events.push_back(event);
        }
    }

    /// The device that is `node` on the running controller's fabric.
    fn device_of(&self, node: NodeId) -> Option<usize> {
        let root_key = &self.fabric.as_ref()?.root_public_key;
        self.devices.iter().position(|device| {
            device
                .fabrics
                .iter()
                .any(|fabric| fabric.root_key == *root_key && fabric.node == node)
        })
    }

    /// The node id `device` has on the running controller's fabric.
    fn node_of(&self, device: usize) -> Option<NodeId> {
        let root_key = &self.fabric.as_ref()?.root_public_key;
        self.devices[device]
            .fabrics
            .iter()
            .find(|fabric| fabric.root_key == *root_key)
            .map(|fabric| fabric.node)
    }

    /// The controller's fabric leaves the fabric table of the node.
    fn lose_fabric(&mut self) {
        if !self.running || self.fabric_missing {
            return;
        }
        for (id, subscription) in core::mem::take(&mut self.subscriptions) {
            self.push(ControllerEvent::SubscriptionLost {
                subscription: id,
                node: subscription.node,
                cause: SubscriptionLossCause::SessionLost,
            });
        }
        let interrupted: Vec<NodeId> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.outcome.is_none())
            .map(|(node, _)| *node)
            .collect();
        for node in interrupted {
            if let Some(job) = self.jobs.get_mut(&node) {
                job.outcome = Some(Err(Error::FabricMissing));
            }
            self.roll_back(node);
        }
        // The device of an update in progress loses its access with the fabric.
        if let Some(update) = &mut self.update {
            update.interrupted = true;
        }
        // The keys of the groups are kept with the fabric, and go with it.
        self.group_keys.clear();
        if let Some(NodeStorage(storage)) = &self.node {
            // A storage that fails keeps keys the next start reads again: more than the
            // contract promises, never less.
            let _ = storage.remove(GROUP_KEYS_KEY);
        }
        self.fabric_missing = true;
        self.restore_failure_reported = false;
        self.push(ControllerEvent::FabricLost);
        self.restore_fabric();
    }

    /// Installs a missing fabric again when the fabric table has room, and says so once
    /// when it has none.
    fn restore_fabric(&mut self) {
        if !self.running || !self.fabric_missing {
            return;
        }
        if self.fabric_table_full {
            if !core::mem::replace(&mut self.restore_failure_reported, true) {
                self.push(ControllerEvent::FabricRestoreFailed {
                    error: Error::CapacityExceeded { what: "fabrics" },
                });
            }
        } else {
            self.fabric_missing = false;
            self.restore_failure_reported = false;
            self.push(ControllerEvent::FabricRestored);
        }
    }

    /// The device `node` names, when it is on the network.
    fn reachable(&self, node: NodeId) -> Result<usize, Error> {
        if self.fabric_missing {
            return Err(Error::FabricMissing);
        }
        self.device_of(node)
            .filter(|device| self.devices[*device].on_network())
            .ok_or(Error::NodeUnreachable(node))
    }

    fn announce(&mut self, device: usize) {
        if self.devices[device].on_network()
            && let Some(node) = self.node_of(device)
        {
            self.push(ControllerEvent::NodeAnnounced { node });
        }
    }

    fn start(&mut self, identity: &ControllerIdentity) -> Result<u64, Error> {
        let Some(NodeStorage(storage)) = self.node.clone() else {
            return Err(Error::NotRunning);
        };
        if self.running {
            return Err(Error::AlreadyRunning);
        }
        if !identity.node_id.is_operational() {
            return Err(Error::InvalidIdentity {
                reason: format!("{} is no operational node id", identity.node_id),
            });
        }
        if identity.fabric_id == 0 {
            return Err(Error::InvalidIdentity {
                reason: String::from("the fabric id 0 is reserved"),
            });
        }
        let fabric = match storage.load(FABRIC_KEY)? {
            Some(bytes) => {
                let stored = decode_fabric(&bytes).ok_or_else(|| {
                    Error::Engine(String::from("the stored fabric cannot be read"))
                })?;
                if stored.fabric_id != identity.fabric_id || stored.node_id != identity.node_id {
                    return Err(Error::InvalidIdentity {
                        reason: format!(
                            "the storage holds fabric 0x{:016X} with the controller as node {}; \
                             the identity names fabric 0x{:016X} and node {}",
                            stored.fabric_id, stored.node_id, identity.fabric_id, identity.node_id
                        ),
                    });
                }
                // The label is a name only: the one of this start counts.
                ControllerFabricInfo {
                    label: identity.fabric_label.clone(),
                    ..stored
                }
            }
            None => {
                let root_public_key = fresh_root_key();
                let fabric = ControllerFabricInfo {
                    fabric_id: identity.fabric_id,
                    compressed_fabric_id: compressed_fabric_id(
                        &root_public_key,
                        identity.fabric_id,
                    ),
                    root_public_key,
                    node_id: identity.node_id,
                    vendor_id: identity.vendor_id,
                    label: identity.fabric_label.clone(),
                };
                storage.store(FABRIC_KEY, &encode_fabric(&fabric))?;
                fabric
            }
        };
        self.group_keys = match storage.load(GROUP_KEYS_KEY)? {
            Some(bytes) => decode_group_keys(&bytes).ok_or_else(|| {
                Error::Engine(String::from("the stored group keys cannot be read"))
            })?,
            None => BTreeMap::new(),
        };
        self.fabric = Some(fabric);
        // A start installs the fabric when the table does not hold it.
        self.fabric_missing = false;
        self.restore_failure_reported = false;
        self.running = true;
        self.generation += 1;
        self.events.clear();
        // An update of an earlier start finds itself gone.
        self.update = None;
        self.jobs.clear();
        self.subscriptions.clear();
        Ok(self.generation)
    }

    fn stop(&mut self, generation: u64) -> Result<(), Error> {
        self.require(generation)?;
        for (node, job) in &mut self.jobs {
            if job.outcome.is_none() {
                job.outcome = Some(Err(Error::CommissioningCancelled(*node)));
            }
        }
        self.subscriptions.clear();
        if let Some(update) = &mut self.update {
            update.interrupted = true;
        }
        self.push(ControllerEvent::Stopped(StopReason::Requested));
        self.running = false;
        Ok(())
    }

    /// The next event of the start `generation`: the queue is served to its end, the stop
    /// event included, before the handle counts as not running.
    fn poll_event(&mut self, generation: u64) -> Poll<Result<ControllerEvent, Error>> {
        if self.generation != generation {
            return Poll::Ready(Err(Error::NotRunning));
        }
        match self.events.pop_front() {
            Some(event) => Poll::Ready(Ok(event)),
            None if self.running => Poll::Pending,
            None => Poll::Ready(Err(Error::NotRunning)),
        }
    }

    /// The earliest moment after now at which something is due: a commissioning step, a
    /// scheduled report, a liveness timeout.
    fn next_due(&self) -> Option<Duration> {
        let jobs = self
            .jobs
            .values()
            .filter(|job| job.outcome.is_none())
            .map(|job| job.due);
        let schedules = self.schedules.iter().map(|schedule| schedule.due);
        let liveness = self
            .subscriptions
            .values()
            .filter_map(|subscription| self.liveness_deadline(subscription));
        let windows = self
            .devices
            .iter()
            .filter_map(|device| device.enhanced.as_ref().map(|window| window.until));
        let update = self.update.as_ref().and_then(|update| update.due);
        jobs.chain(schedules)
            .chain(liveness)
            .chain(windows)
            .chain(update)
            .filter(|due| *due > self.now)
            .min()
    }

    /// When `subscription` times out, or `None` while its device reports.
    fn liveness_deadline(&self, subscription: &Subscription) -> Option<Duration> {
        if subscription.held && self.devices[subscription.device].online {
            return None;
        }
        Some(
            subscription
                .last_report
                .saturating_add(subscription.max_interval)
                .saturating_add(LIVENESS_ALLOWANCE),
        )
    }

    /// Lets everything happen that is due at the current time.
    fn run_due(&mut self) {
        let nodes: Vec<NodeId> = self.jobs.keys().copied().collect();
        for node in nodes {
            self.run_job(node);
        }

        let now = self.now;
        // An enhanced window closes by itself when its time is up.
        for device in &mut self.devices {
            if device
                .enhanced
                .as_ref()
                .is_some_and(|window| window.until <= now)
            {
                device.enhanced = None;
                device.window = None;
            }
        }
        for index in 0..self.schedules.len() {
            while self.schedules[index].due <= now {
                let schedule = &mut self.schedules[index];
                let value = schedule.values[schedule.next_value % schedule.values.len()].clone();
                schedule.next_value = (schedule.next_value + 1) % schedule.values.len();
                schedule.due = schedule.due.saturating_add(schedule.every);
                let (device, path) = (schedule.device, schedule.path);
                // The attribute was checked when the schedule was made and devices never lose
                // attributes.
                let _ = self.set_attribute(device, path, value);
            }
        }

        let timed_out: Vec<SubscriptionId> = self
            .subscriptions
            .iter()
            .filter(|(_, subscription)| {
                self.liveness_deadline(subscription)
                    .is_some_and(|deadline| deadline <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in timed_out {
            if let Some(subscription) = self.subscriptions.remove(&id) {
                self.push(ControllerEvent::SubscriptionLost {
                    subscription: id,
                    node: subscription.node,
                    cause: SubscriptionLossCause::LivenessTimeout,
                });
            }
        }
    }

    /// Moves the commissioning of `node` as far as the clock allows.
    fn run_job(&mut self, node: NodeId) {
        loop {
            let Some(job) = self.jobs.get(&node) else {
                return;
            };
            if job.outcome.is_some() || job.due > self.now {
                return;
            }
            let step = CommissioningStep::ALL[job.step];
            // The steps of Bluetooth are taken for a device found there, and those that give
            // a device its network for one that needs a network. No device here is ever busy.
            let over_bluetooth = job.medium == Some(Medium::Bluetooth);
            if step == CommissioningStep::WaitingForDevice
                || (step.is_bluetooth_only() && !over_bluetooth)
                || (step.is_network_setup() && job.network.is_none())
            {
                if let Some(job) = self.jobs.get_mut(&node) {
                    job.step += 1;
                }
                continue;
            }
            if !job.begun {
                let delay = job
                    .device
                    .map_or(Duration::ZERO, |device| self.devices[device].step_delay);
                self.push(ControllerEvent::CommissioningStep { node, step });
                if let Some(job) = self.jobs.get_mut(&node) {
                    job.begun = true;
                    job.due = job.due.saturating_add(delay);
                }
                continue;
            }
            let last = job.step + 1 == CommissioningStep::ALL.len();
            let outcome = match self.finish_step(node, step) {
                Err(error) => Some(Err(error)),
                Ok(()) if last => {
                    let (device, accepted) = self.jobs.get_mut(&node).map_or_else(
                        || (None, Vec::new()),
                        |job| (job.device, core::mem::take(&mut job.accepted)),
                    );
                    Some(self.complete(node, device, accepted))
                }
                Ok(()) => None,
            };
            let Some(job) = self.jobs.get_mut(&node) else {
                return;
            };
            match outcome {
                Some(outcome) => {
                    let failed = outcome.is_err();
                    job.outcome = Some(outcome);
                    if failed {
                        self.roll_back(node);
                    }
                }
                None => {
                    job.step += 1;
                    job.begun = false;
                }
            }
        }
    }

    /// Undoes what a commissioning that did not succeed left on its device: a device that
    /// joined a network for it leaves that network again, as its fail-safe makes it.
    fn roll_back(&mut self, node: NodeId) {
        let Some(job) = self.jobs.get(&node) else {
            return;
        };
        if let (Some(device), Some(_)) = (job.device, &job.network) {
            self.devices[device].joined = false;
        }
    }

    /// What the end of `step` decides for the commissioning of `node`.
    fn finish_step(&mut self, node: NodeId, step: CommissioningStep) -> Result<(), Error> {
        let failed = |reason: &str| Error::CommissioningFailed {
            node,
            step,
            reason: String::from(reason),
        };
        let Some((target, known, policy, options, medium)) = self.jobs.get(&node).map(|job| {
            (
                job.target.clone(),
                job.device,
                job.policy.clone(),
                job.options.clone(),
                job.medium,
            )
        }) else {
            return Err(Error::NoCommissioning(node));
        };
        let (device, medium) = match (&target, known) {
            (_, Some(device)) => (device, medium.unwrap_or(Medium::Network)),
            (PairingTarget::Code(code), None) => {
                // The network first: a device that is there already needs no radio.
                let media = [
                    options.search.network().then_some(Medium::Network),
                    options.search.bluetooth().then_some(Medium::Bluetooth),
                ];
                let found = media.into_iter().flatten().find_map(|medium| {
                    self.devices
                        .iter()
                        .position(|device| {
                            device.seen_over(medium)
                                && device.answers_to(&PairingTarget::Code(code.clone()))
                        })
                        .map(|device| (device, medium))
                });
                match found {
                    Some(found) => found,
                    None if options.search.bluetooth() => return Err(Error::DeviceNotFound(node)),
                    None => {
                        return Err(failed(
                            "no commissionable device answers to the pairing code",
                        ));
                    }
                }
            }
            (PairingTarget::Address { address, .. }, None) => (
                self.devices
                    .iter()
                    .position(|device| device.on_network() && device.address == *address)
                    .ok_or_else(|| failed("no device answers at the address"))?,
                Medium::Network,
            ),
        };
        if !self.devices[device].online {
            return Err(failed("the device stopped answering"));
        }
        if let Some(job) = self.jobs.get_mut(&node) {
            job.device = Some(device);
            job.medium = Some(medium);
        }
        if step == CommissioningStep::ReadingDeviceInfo
            && medium == Medium::Bluetooth
            && let FakeReach::Bluetooth {
                network: Some(kind),
            } = self.devices[device].reach
        {
            // Before the fail-safe is armed: the device gets nothing of the fabric.
            let offered = options
                .network(kind)
                .cloned()
                .ok_or(Error::NetworkCredentialsMissing { node, kind })?;
            if let Some(job) = self.jobs.get_mut(&node) {
                job.network = Some(offered);
            }
        }
        if step == CommissioningStep::JoiningNetwork
            && let Some(network) = self.jobs.get(&node).and_then(|job| job.network.clone())
        {
            if !self.networks.contains(&network) {
                let known_name = match &network {
                    NetworkCredentials::Wifi { ssid, .. } => {
                        self.networks.iter().any(|known| {
                            matches!(known, NetworkCredentials::Wifi { ssid: other, .. } if other == ssid)
                        })
                    }
                    NetworkCredentials::Thread { .. } => false,
                };
                return Err(Error::NetworkRefused {
                    node,
                    kind: network.kind(),
                    reason: String::from(if known_name {
                        "the network did not accept the credentials"
                    } else {
                        "the device did not find the network"
                    }),
                });
            }
            self.devices[device].joined = true;
        }
        if step == CommissioningStep::EstablishingPase {
            if self.devices[device].window.is_none() {
                return Err(failed("the device has no commissioning window open"));
            }
            // The passcode of an enhanced window is its own; the device's does not open it.
            if let PairingTarget::Address { .. } = &target
                && !self.devices[device].answers_to(&target)
            {
                return Err(failed("the device refused the passcode"));
            }
        }
        if let Some((failing, reason)) = &self.devices[device].failure
            && *failing == step
        {
            return Err(failed(reason));
        }
        let mut accepted = None;
        if step == CommissioningStep::VerifyingAttestation {
            let findings = self.devices[device].findings.clone();
            let rejected = policy.rejected(&findings);
            if !findings.is_empty() {
                self.push(ControllerEvent::AttestationFindings {
                    node,
                    findings: findings.clone(),
                });
            }
            if !rejected.is_empty() {
                return Err(Error::AttestationRejected {
                    node,
                    findings: rejected,
                });
            }
            accepted = Some(findings);
        }
        if let Some(job) = self.jobs.get_mut(&node) {
            job.device = Some(device);
            if let Some(accepted) = accepted {
                job.accepted = accepted;
            }
        }
        Ok(())
    }

    /// Puts the device on the controller's fabric at the end of the last step.
    fn complete(
        &mut self,
        node: NodeId,
        device: Option<usize>,
        findings: Vec<AttestationFinding>,
    ) -> Result<CommissionedNode, Error> {
        let (Some(device), Some(fabric)) = (device, self.fabric.as_ref()) else {
            return Err(Error::NotRunning);
        };
        let root_key = fabric.root_public_key.clone();
        let (vendor_id, fabric_id) = (fabric.vendor_id, fabric.fabric_id);
        let index = device;
        let device = &mut self.devices[index];
        device.fabrics.retain(|fabric| fabric.root_key != root_key);
        // The new fabric has no label until the controller sets one.
        device.join(root_key, node, vendor_id, fabric_id, "");
        device.window = None;
        device.enhanced = None;
        self.sync_credentials(index);
        let device = &self.devices[index];
        Ok(CommissionedNode {
            node,
            vendor_id: Some(device.vendor_id),
            product_id: Some(device.product_id),
            findings,
        })
    }

    fn begin_commissioning(
        &mut self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        mut options: CommissioningOptions,
    ) -> Result<(), Error> {
        if !node.is_operational() {
            return Err(Error::InvalidRequest {
                reason: format!("{node} is no operational node id"),
            });
        }
        options.check()?;
        if options.search == SearchOver::Bluetooth
            && matches!(target, PairingTarget::Address { .. })
        {
            return Err(Error::InvalidRequest {
                reason: String::from("a device at an address is not looked for over Bluetooth"),
            });
        }
        if let PairingTarget::Code(code) = &target
            && !is_pairing_code(code.expose())
        {
            return Err(Error::InvalidPairingCode);
        }
        if self.fabric_missing {
            return Err(Error::FabricMissing);
        }
        if self.jobs.contains_key(&node) {
            return Err(Error::CommissioningInProgress(node));
        }
        if let (Some(max), Some(fabric)) = (self.capabilities.max_nodes, self.fabric.as_ref()) {
            let nodes = self
                .devices
                .iter()
                .filter(|device| {
                    device
                        .fabrics
                        .iter()
                        .any(|joined| joined.root_key == fabric.root_public_key)
                })
                .count();
            if nodes >= max {
                return Err(Error::CapacityExceeded { what: "nodes" });
            }
        }
        if let BluetoothState::Unavailable(fault) = self.bluetooth {
            match options.search {
                SearchOver::Bluetooth => return Err(Error::BluetoothUnavailable(fault)),
                // Without a radio the device is looked for on the network alone.
                SearchOver::Both => options.search = SearchOver::Network,
                SearchOver::Network => {}
            }
        }
        // A device at a known address is not looked for.
        let step = match target {
            PairingTarget::Code(_) => 0,
            PairingTarget::Address { .. } => 2,
        };
        self.jobs.insert(
            node,
            Job {
                target,
                policy,
                options,
                medium: None,
                network: None,
                device: None,
                step,
                begun: false,
                due: self.now,
                accepted: Vec::new(),
                outcome: None,
            },
        );
        self.run_job(node);
        Ok(())
    }

    /// Brings the implied keep-alive reports of the device's subscriptions up to now, before
    /// the device stops reporting.
    fn settle_keep_alives(&mut self, device: usize) {
        if !self.devices[device].online {
            return;
        }
        let now = self.now;
        for subscription in self.subscriptions.values_mut() {
            if subscription.device != device || !subscription.held {
                continue;
            }
            let period = subscription.max_interval.as_nanos();
            let silent = now.saturating_sub(subscription.last_report).as_nanos();
            subscription.last_report = if period == 0 {
                now
            } else {
                let since_keep_alive = u64::try_from(silent % period).unwrap_or(0);
                now.saturating_sub(Duration::from_nanos(since_keep_alive))
            };
        }
    }

    fn lose_subscriptions(&mut self, device: usize, cause: SubscriptionLossCause) {
        let lost: Vec<SubscriptionId> = self
            .subscriptions
            .iter()
            .filter(|(_, subscription)| subscription.device == device)
            .map(|(id, _)| *id)
            .collect();
        for id in lost {
            if let Some(subscription) = self.subscriptions.remove(&id) {
                self.push(ControllerEvent::SubscriptionLost {
                    subscription: id,
                    node: subscription.node,
                    cause,
                });
            }
        }
    }

    fn drop_subscriptions(&mut self, node: NodeId) {
        self.subscriptions
            .retain(|_, subscription| subscription.node != node);
    }

    fn set_attribute(
        &mut self,
        device: usize,
        path: ConcreteAttributePath,
        value: Value,
    ) -> Result<(), Error> {
        if !self.devices[device].store(&path, value) {
            return Err(unknown_attribute(&path));
        }
        for subscription in self.subscriptions.values_mut() {
            if subscription.device == device
                && subscription.held
                && subscription
                    .attributes
                    .iter()
                    .any(|wanted| wanted.covers(&path))
            {
                subscription.dirty.insert(path);
            }
        }
        self.flush_device(device);
        Ok(())
    }

    /// Reports what the device's subscriptions have not seen yet, when the device can report.
    fn flush_device(&mut self, device: usize) {
        if !self.devices[device].online {
            return;
        }
        let now = self.now;
        let mut reports = Vec::new();
        for (id, subscription) in &mut self.subscriptions {
            if subscription.device != device || !subscription.held {
                continue;
            }
            let content = &self.devices[device];
            let attributes: Vec<AttributeReport> = core::mem::take(&mut subscription.dirty)
                .into_iter()
                .map(|path| content.report(path))
                .collect();
            let events = content.events_from(&subscription.events, subscription.next_event);
            subscription.next_event = content.next_event_number;
            if attributes.is_empty() && events.is_empty() {
                continue;
            }
            subscription.last_report = now;
            reports.push(ControllerEvent::Report {
                subscription: *id,
                node: subscription.node,
                attributes,
                events,
            });
        }
        for report in reports {
            self.push(report);
        }
    }

    fn check_paths(&self, paths: usize) -> Result<(), Error> {
        if paths == 0 {
            return Err(Error::InvalidRequest {
                reason: String::from("the request names no path"),
            });
        }
        match self.capabilities.max_paths_per_request {
            Some(max) if paths > max => Err(Error::CapacityExceeded {
                what: "paths in one request",
            }),
            _ => Ok(()),
        }
    }

    fn write(
        &mut self,
        device: usize,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> Vec<WriteResult> {
        let mut results = Vec::with_capacity(writes.len());
        for write in writes {
            let path = write.path;
            let content = &self.devices[device];
            let status = match content.clusters.get(&(path.endpoint, path.cluster)) {
                None => content.missing(path.endpoint, path.cluster),
                Some(cluster) => match cluster.attributes.get(&path.attribute) {
                    None => Status::UnsupportedAttribute,
                    Some(attribute) if !attribute.writable => Status::UnsupportedWrite,
                    Some(attribute) if attribute.timed && timed.is_none() => {
                        Status::NeedsTimedInteraction
                    }
                    Some(_)
                        if write
                            .data_version
                            .is_some_and(|version| version != cluster.data_version) =>
                    {
                        Status::DataVersionMismatch
                    }
                    Some(_) => Status::Success,
                },
            };
            if status.is_success() {
                // The path was just found, so the write cannot miss it.
                let _ = self.set_attribute(device, path, write.value);
            }
            results.push(WriteResult {
                path,
                status: status.into(),
            });
        }
        results
    }

    fn invoke(
        &mut self,
        device: usize,
        path: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> InvokeResult {
        let content = &self.devices[device];
        let command = match content.clusters.get(&(path.endpoint, path.cluster)) {
            None => {
                let status = match content.missing(path.endpoint, path.cluster) {
                    Status::UnsupportedAttribute => Status::UnsupportedCommand,
                    other => other,
                };
                return InvokeResult::Status(status.into());
            }
            Some(cluster) => match cluster.commands.get(&path.command) {
                None => return InvokeResult::Status(Status::UnsupportedCommand.into()),
                Some(command) => command.clone(),
            },
        };
        if command.timed && timed.is_none() {
            return InvokeResult::Status(Status::NeedsTimedInteraction.into());
        }
        self.devices[device].invocations.push(FakeInvocation {
            path,
            fields,
            timed,
        });
        for effect in command.effects {
            let (attribute, value) = match effect {
                FakeEffect::Set(attribute, value) => (attribute, value),
                FakeEffect::Toggle(attribute) => {
                    let current =
                        ConcreteAttributePath::new(path.endpoint, path.cluster, attribute);
                    match self.devices[device].attribute(&current).map(|a| &a.value) {
                        Some(Value::Bool(on)) => (attribute, Value::Bool(!on)),
                        _ => continue,
                    }
                }
            };
            // An effect on an attribute the cluster does not have changes nothing.
            let _ = self.set_attribute(
                device,
                ConcreteAttributePath::new(path.endpoint, path.cluster, attribute),
                value,
            );
        }
        command.answer
    }

    /// Keeps `key` as the key of `group`, in the node's storage too.
    fn set_group_key(&mut self, group: GroupId, key: GroupKey) -> Result<(), Error> {
        if self.fabric_missing {
            return Err(Error::FabricMissing);
        }
        if group.raw() == 0 {
            return Err(Error::InvalidRequest {
                reason: String::from("0 names no group"),
            });
        }
        if key.key_set == 0 {
            return Err(Error::InvalidRequest {
                reason: String::from("key set 0 is the fabric's own key set"),
            });
        }
        let Some(NodeStorage(storage)) = self.node.clone() else {
            return Err(Error::NotRunning);
        };
        let mut keys = self.group_keys.clone();
        // A key set has one key: the groups that name it share the last one given.
        for other in keys.values_mut() {
            if other.key_set == key.key_set {
                *other = key.clone();
            }
        }
        keys.insert(group, key);
        storage.store(GROUP_KEYS_KEY, &encode_group_keys(&keys))?;
        self.group_keys = keys;
        Ok(())
    }

    /// Sends a command to the members of `group`: every endpoint of a device on the
    /// controller's fabric and on the network that is a member with the controller's key.
    fn invoke_group(
        &mut self,
        group: GroupId,
        command: GroupCommand,
        fields: &Value,
    ) -> Result<(), Error> {
        if self.fabric_missing {
            return Err(Error::FabricMissing);
        }
        let Some(key) = self.group_keys.get(&group).cloned() else {
            return Err(Error::UnknownGroup(group));
        };
        if !self.group_network {
            return Err(Error::NetworkUnavailable);
        }
        let mut members = Vec::new();
        for device in 0..self.devices.len() {
            if self.node_of(device).is_none() || !self.devices[device].on_network() {
                continue;
            }
            for (endpoint, of, held) in &self.devices[device].groups {
                if *of == group && *held == key {
                    members.push((device, *endpoint));
                }
            }
        }
        members.sort_unstable();
        for (device, endpoint) in members {
            // What the member makes of the command is not answered to anybody.
            let path = CommandPath::new(endpoint, command.cluster, command.command);
            let _ = self.invoke(device, path, fields.clone(), None);
        }
        Ok(())
    }

    fn subscribe(
        &mut self,
        node: NodeId,
        device: usize,
        request: SubscribeRequest,
    ) -> Result<SubscriptionId, Error> {
        if let Some(max) = self.capabilities.max_subscriptions
            && self.subscriptions.len() >= max
        {
            return Err(Error::CapacityExceeded {
                what: "subscriptions",
            });
        }
        if !request.keep_subscriptions {
            // The device drops the controller's other subscriptions; the controller notices
            // by their liveness.
            self.settle_keep_alives(device);
            for subscription in self.subscriptions.values_mut() {
                if subscription.device == device {
                    subscription.held = false;
                }
            }
        }
        let id = SubscriptionId::new(self.next_subscription);
        self.next_subscription += 1;
        let content = &self.devices[device];
        let max_interval = content.max_interval.unwrap_or(request.max_interval);
        let attributes = content.read(&request.attributes);
        let first_event = if content.repeats_events {
            0
        } else {
            request.event_min.unwrap_or(0)
        };
        let events = content.events_from(&request.events, first_event);
        let next_event = content.next_event_number;
        if !attributes.is_empty() || !events.is_empty() {
            self.push(ControllerEvent::Report {
                subscription: id,
                node,
                attributes,
                events,
            });
        }
        self.push(ControllerEvent::SubscriptionEstablished {
            subscription: id,
            node,
            max_interval,
        });
        self.subscriptions.insert(
            id,
            Subscription {
                node,
                device,
                attributes: request.attributes,
                events: request.events,
                max_interval,
                last_report: self.now,
                held: true,
                dirty: BTreeSet::new(),
                next_event,
            },
        );
        Ok(id)
    }

    fn decommission(&mut self, node: NodeId, device: usize) {
        if let Some(fabric) = self.fabric.as_ref() {
            let root_key = fabric.root_public_key.clone();
            let device = &mut self.devices[device];
            device.fabrics.retain(|fabric| fabric.root_key != root_key);
            if device.fabrics.is_empty() {
                // A device without a fabric is commissionable again.
                device.window = Some(Window::Basic);
                device.enhanced = None;
            }
        }
        self.drop_subscriptions(node);
    }

    /// Opens an enhanced window on `device` with codes no other window of this world has.
    fn open_enhanced_window(&mut self, device: usize, timeout: Duration) -> OpenedWindow {
        self.windows_opened += 1;
        let number = self.windows_opened;
        let window = EnhancedWindow {
            manual_code: Secret::new(format!("{:011}", 20_000_000_000_u64 + number)),
            qr_text: Secret::new(format!("MT:WINDOW{number:05}")),
            // Spread over the 12 bits, and another one for every window.
            discriminator: u16::try_from(mix(number) & u64::from(MAX_DISCRIMINATOR))
                .unwrap_or(MAX_DISCRIMINATOR),
            until: self.now.saturating_add(timeout),
        };
        let opened = OpenedWindow {
            manual_code: window.manual_code.clone(),
            qr_text: window.qr_text.clone(),
            discriminator: window.discriminator,
            timeout,
        };
        let device = &mut self.devices[device];
        device.window = Some(Window::Enhanced);
        device.enhanced = Some(window);
        opened
    }

    /// Sets the label `device` keeps for the controller's fabric, unless another of its
    /// fabrics has it.
    fn update_fabric_label(&mut self, device: usize, label: String) -> Result<(), Error> {
        let Some(root_key) = self.fabric.as_ref().map(|own| own.root_public_key.clone()) else {
            return Err(Error::NotRunning);
        };
        let node = self.node_of(device).ok_or(Error::NotRunning)?;
        let content = &mut self.devices[device];
        content.label_updates.push(label.clone());
        if !label.is_empty()
            && content
                .fabrics
                .iter()
                .any(|fabric| fabric.root_key != root_key && fabric.label == label)
        {
            return Err(Error::FabricLabelConflict(node));
        }
        for fabric in &mut content.fabrics {
            if fabric.root_key == root_key {
                fabric.label.clone_from(&label);
            }
        }
        self.sync_credentials(device);
        Ok(())
    }

    /// Keeps the Operational Credentials attributes of a device that describes the cluster in
    /// step with its fabrics, as a read of the controller sees them: filtered to the
    /// controller's own entry.
    fn sync_credentials(&mut self, device: usize) {
        let Some(root_key) = self.fabric.as_ref().map(|own| own.root_public_key.clone()) else {
            return;
        };
        let own = self.devices[device]
            .fabrics
            .iter()
            .find(|fabric| fabric.root_key == root_key);
        let entries = own.map_or_else(Vec::new, |fabric| {
            vec![Value::Struct(vec![
                (5, Value::Utf8(fabric.label.clone())),
                (0xFE, Value::U8(fabric.index.raw())),
            ])]
        });
        let index = own.map_or(0, |fabric| fabric.index.raw());
        let path = |attribute| {
            ConcreteAttributePath::new(
                EndpointId::new(0),
                ClusterId::new(0x003E),
                AttributeId::new(attribute),
            )
        };
        // A device that does not describe the cluster has no such attributes to change.
        let _ = self.set_attribute(device, path(1), Value::List(entries));
        let _ = self.set_attribute(device, path(5), Value::U8(index));
    }

    /// The fabrics of `device` as the controller sees them.
    fn fabrics_of(&self, device: usize) -> Vec<NodeFabric> {
        let own = self.fabric.as_ref().map(|fabric| &fabric.root_public_key);
        self.devices[device]
            .fabrics
            .iter()
            .map(|fabric| NodeFabric {
                index: fabric.index,
                vendor_id: Some(fabric.vendor_id),
                fabric_id: Some(fabric.fabric_id),
                node_id: Some(fabric.node),
                label: Some(fabric.label.clone()),
                root_public_key: Some(fabric.root_key.clone()),
                ours: own == Some(&fabric.root_key),
            })
            .collect()
    }
}

impl ControllerEngine for FakeControllerEngine {
    fn start_controller(
        &self,
        identity: ControllerIdentity,
        _trust: AttestationTrust,
    ) -> BoxFuture<'_, Result<Box<dyn ControllerRunning>, Error>> {
        Box::pin(async move {
            let generation = self.shared.change(|state| state.start(&identity))?;
            let running: Box<dyn ControllerRunning> = Box::new(FakeControllerRunning {
                shared: Arc::clone(&self.shared),
                generation,
            });
            Ok(running)
        })
    }

    fn controller_capabilities(&self) -> ControllerCapabilities {
        self.shared.lock().capabilities
    }
}

/// The running handle of a [`FakeControllerEngine`].
#[derive(Debug)]
struct FakeControllerRunning {
    shared: Arc<Shared>,
    generation: u64,
}

impl FakeControllerRunning {
    /// A request to the device that is `node`: it fails at once when the device cannot be
    /// reached, waits for the device's response delay on the fake's clock, and is then
    /// answered by `answer` from the state of that moment.
    fn request<T: Send + 'static>(
        &self,
        node: NodeId,
        check: impl FnOnce(&State) -> Result<(), Error> + Send + 'static,
        answer: impl FnOnce(&mut State, usize) -> Result<T, Error> + Send + 'static,
    ) -> BoxFuture<'_, Result<T, Error>> {
        let mut check = Some(check);
        let mut answer = Some(answer);
        let mut ready_at = None;
        Box::pin(core::future::poll_fn(move |cx| {
            self.shared.poll(cx, |state| {
                if let Err(error) = state.require(self.generation) {
                    return Poll::Ready(Err(error));
                }
                if let Some(check) = check.take()
                    && let Err(error) = check(state)
                {
                    return Poll::Ready(Err(error));
                }
                let device = match state.reachable(node) {
                    Ok(device) => device,
                    Err(error) => return Poll::Ready(Err(error)),
                };
                let due = *ready_at.get_or_insert_with(|| {
                    state
                        .now
                        .saturating_add(state.devices[device].response_delay)
                });
                if state.now < due {
                    return Poll::Pending;
                }
                match answer.take() {
                    Some(answer) => Poll::Ready(answer(state, device)),
                    // Polled again after completion.
                    None => Poll::Ready(Err(Error::NotRunning)),
                }
            })
        }))
    }
}

impl ControllerRunning for FakeControllerRunning {
    fn fabric(&self) -> BoxFuture<'_, Result<ControllerFabricInfo, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require(self.generation)?;
            state.fabric.clone().ok_or(Error::NotRunning)
        })
    }

    fn discover_over(
        &self,
        filter: CommissionableFilter,
        _window: Duration,
        search: SearchOver,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require(self.generation)?;
            let radio = match (state.bluetooth, search) {
                (BluetoothState::Unavailable(fault), SearchOver::Bluetooth) => {
                    return Err(Error::BluetoothUnavailable(fault));
                }
                (bluetooth, search) => search.bluetooth() && bluetooth == BluetoothState::Ready,
            };
            let media = [
                search.network().then_some(Medium::Network),
                radio.then_some(Medium::Bluetooth),
            ];
            Ok(media
                .into_iter()
                .flatten()
                .flat_map(|medium| {
                    state
                        .devices
                        .iter()
                        .enumerate()
                        .filter_map(move |(index, device)| {
                            let window = device.window.filter(|_| device.seen_over(medium))?;
                            let (instance_name, addresses, window) = match medium {
                                Medium::Bluetooth => {
                                    (format!("FAKE-BLE-{index}"), Vec::new(), Window::Basic)
                                }
                                _ => (
                                    format!("{:016X}", mix(index as u64)),
                                    vec![device.address],
                                    window,
                                ),
                            };
                            Some(Commissionable {
                                instance_name,
                                addresses,
                                // An enhanced window is announced with its own discriminator.
                                discriminator: device
                                    .enhanced
                                    .as_ref()
                                    .map_or(device.discriminator, |window| window.discriminator),
                                vendor_id: Some(device.vendor_id),
                                product_id: Some(device.product_id),
                                device_type: None,
                                device_name: device.device_name.clone(),
                                window,
                                medium,
                            })
                        })
                })
                .filter(|device| filter.fits(device))
                .collect())
        })
    }

    fn bluetooth(&self) -> BoxFuture<'_, Result<BluetoothState, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require(self.generation)?;
            Ok(state.bluetooth)
        })
    }

    fn commission_with(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        options: CommissioningOptions,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        let mut begin = Some((target, policy, options));
        Box::pin(core::future::poll_fn(move |cx| {
            // The first poll begins the commissioning; its first step is an event at once, so
            // the world changes even though this future stays pending.
            if let Some((target, policy, options)) = begin.take() {
                let begun = self.shared.change(|state| {
                    state.require(self.generation)?;
                    state.begin_commissioning(target, node, policy, options)
                });
                if let Err(error) = begun {
                    return Poll::Ready(Err(error));
                }
            }
            self.shared.poll(cx, |state| {
                if state.generation != self.generation {
                    return Poll::Ready(Err(Error::NotRunning));
                }
                match state.jobs.get(&node) {
                    Some(job) if job.outcome.is_none() => Poll::Pending,
                    Some(_) => {
                        let outcome = state.jobs.remove(&node).and_then(|job| job.outcome);
                        Poll::Ready(outcome.unwrap_or(Err(Error::NotRunning)))
                    }
                    None => Poll::Ready(Err(Error::NotRunning)),
                }
            })
        }))
    }

    fn cancel_commissioning(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                match state.jobs.get_mut(&node) {
                    Some(job) if job.outcome.is_none() => {
                        job.outcome = Some(Err(Error::CommissioningCancelled(node)));
                        state.roll_back(node);
                        Ok(())
                    }
                    _ => Err(Error::NoCommissioning(node)),
                }
            })
        })
    }

    fn decommission(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.request(
            node,
            |_| Ok(()),
            move |state, device| {
                if let Some(status) = state.devices[device].decommission_refusal {
                    return Err(Error::InteractionRefused { node, status });
                }
                state.decommission(node, device);
                Ok(())
            },
        )
    }

    fn forget(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                state.drop_subscriptions(node);
                Ok(())
            })
        })
    }

    fn open_commissioning_window(
        &self,
        node: NodeId,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenedWindow, Error>> {
        self.request(
            node,
            move |_| {
                if (MIN_WINDOW_TIMEOUT..=MAX_WINDOW_TIMEOUT).contains(&timeout) {
                    Ok(())
                } else {
                    Err(Error::InvalidRequest {
                        reason: format!(
                            "a commissioning window is opened for {} to {} seconds",
                            MIN_WINDOW_TIMEOUT.as_secs(),
                            MAX_WINDOW_TIMEOUT.as_secs()
                        ),
                    })
                }
            },
            move |state, device| {
                if let Some(status) = state.devices[device].window_refusal {
                    return Err(Error::InteractionRefused { node, status });
                }
                if state.devices[device].window.is_some() {
                    return Err(Error::WindowAlreadyOpen(node));
                }
                Ok(state.open_enhanced_window(device, timeout))
            },
        )
    }

    fn close_commissioning_window(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.request(
            node,
            |_| Ok(()),
            move |state, device| {
                let device = &mut state.devices[device];
                if device.window.take().is_none() {
                    return Err(Error::NoWindowOpen(node));
                }
                device.enhanced = None;
                Ok(())
            },
        )
    }

    fn update_fabric_label(&self, node: NodeId, label: String) -> BoxFuture<'_, Result<(), Error>> {
        let checked = label.len();
        self.request(
            node,
            move |_| {
                if checked > MAX_FABRIC_LABEL_LEN {
                    return Err(Error::InvalidRequest {
                        reason: format!("a fabric label has at most {MAX_FABRIC_LABEL_LEN} bytes"),
                    });
                }
                Ok(())
            },
            move |state, device| state.update_fabric_label(device, label),
        )
    }

    fn fabrics(&self, node: NodeId) -> BoxFuture<'_, Result<Vec<NodeFabric>, Error>> {
        self.request(
            node,
            |_| Ok(()),
            |state, device| Ok(state.fabrics_of(device)),
        )
    }

    fn remove_fabric(&self, node: NodeId, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.request(
            node,
            |_| Ok(()),
            move |state, device| {
                let known = state.fabrics_of(device);
                match known.iter().find(|entry| entry.index == fabric) {
                    None => Err(Error::UnknownFabric(fabric)),
                    Some(entry) if entry.ours => Err(Error::OwnFabric(node)),
                    Some(_) => {
                        state.devices[device]
                            .fabrics
                            .retain(|entry| entry.index != fabric);
                        Ok(())
                    }
                }
            },
        )
    }

    fn read(
        &self,
        node: NodeId,
        attributes: Vec<AttributePath>,
    ) -> BoxFuture<'_, Result<Vec<AttributeReport>, Error>> {
        let paths = attributes.len();
        self.request(
            node,
            move |state| state.check_paths(paths),
            move |state, device| Ok(state.devices[device].read(&attributes)),
        )
    }

    fn write(
        &self,
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<Vec<WriteResult>, Error>> {
        let paths = writes.len();
        self.request(
            node,
            move |state| state.check_paths(paths),
            move |state, device| Ok(state.write(device, writes, timed)),
        )
    }

    fn invoke(
        &self,
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<InvokeResult, Error>> {
        self.request(
            node,
            |_| Ok(()),
            move |state, device| Ok(state.invoke(device, command, fields, timed)),
        )
    }

    fn set_group_key(&self, group: GroupId, key: GroupKey) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                state.set_group_key(group, key)
            })
        })
    }

    fn invoke_group(
        &self,
        group: GroupId,
        command: GroupCommand,
        fields: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                state.invoke_group(group, command, &fields)
            })
        })
    }

    fn update(
        &self,
        node: NodeId,
        request: UpdateRequest,
    ) -> BoxFuture<'_, Result<UpdateEnd, Error>> {
        Box::pin(updates::run(&self.shared, self.generation, node, request))
    }

    fn cancel_update(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                state.cancel_update(node)
            })
        })
    }

    fn subscribe(
        &self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> BoxFuture<'_, Result<SubscriptionId, Error>> {
        let paths = request.attributes.len() + request.events.len();
        let ordered = request.min_interval <= request.max_interval;
        self.request(
            node,
            move |state| {
                state.check_paths(paths)?;
                if ordered {
                    Ok(())
                } else {
                    Err(Error::InvalidRequest {
                        reason: String::from("the minimum interval exceeds the maximum interval"),
                    })
                }
            },
            move |state, device| state.subscribe(node, device, request),
        )
    }

    fn unsubscribe(&self, subscription: SubscriptionId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.change(|state| {
                state.require(self.generation)?;
                state
                    .subscriptions
                    .remove(&subscription)
                    .map(|_| ())
                    .ok_or(Error::UnknownSubscription(subscription))
            })
        })
    }

    fn capabilities(&self) -> ControllerCapabilities {
        self.shared.lock().capabilities
    }

    fn next_event(&self) -> BoxFuture<'_, Result<ControllerEvent, Error>> {
        Box::pin(core::future::poll_fn(move |cx| {
            self.shared
                .poll(cx, |state| state.poll_event(self.generation))
        }))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.change(|state| state.stop(self.generation)) })
    }
}
