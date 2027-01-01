//! An in-memory engine for testing product code without a Matter stack.
//!
//! [`FakeEngine`] implements [`Engine`] and [`Running`] completely in memory. Besides the
//! contract it offers test hooks that play the part of a Matter client and of the network:
//! [`FakeEngine::invoke`] and [`FakeEngine::write`] inject a command or a write and wait for the
//! product's response, [`FakeEngine::read`] looks at the value the engine would report,
//! [`FakeEngine::add_fabric`] and [`FakeEngine::set_commissioning_state`] simulate
//! commissioning, [`FakeEngine::attribute_log`] and [`FakeEngine::event_log`] record every
//! attribute value set and every emitted event, [`FakeEngine::data_version`] shows whether a
//! value would be reported to subscribers, and [`FakeEngine::join_group`] with
//! [`FakeEngine::invoke_group`] play a controller that forms a group and sends it a command.
//! Capacity limits are configurable so that the error
//! paths of a product can be tested.
//!
//! The controller side has a fake of its own: [`FakeControllerEngine`] with its simulated
//! [`FakeDevice`]s and a clock the test moves; see the documentation of those types.
//!
//! This is how product crates are tested: the product gets a `Box<dyn Engine>` (a clone of the
//! fake), the test keeps the fake and drives it. [`block_on`] runs a future to completion on the
//! current thread, so a test needs no runtime.
//!
//! The fake keeps the contract described in the [`engine`](crate::engine) module with these
//! simplifications: it has no timeout for responses (an unanswered request waits until the
//! product answers or the node stops), commissioning window timeouts are ignored, the pairing
//! information is a placeholder that encodes the discriminator and the passcode but is not a
//! valid Matter payload, and fabrics live in memory of the fake instead of in the storage: a
//! fake that is started again still has them. Until the product has called
//! [`Running::endpoints_ready`] on such a node, the fake answers clients [`Status::Busy`]; a test
//! sees with [`FakeEngine::is_held_back`] whether that is so.
//!
//! Bluetooth is a switch: a fake built with [`FakeEngine::advertising_over_bluetooth`]
//! advertises while a window is open, [`FakeEngine::advertised_over_bluetooth`] is what a
//! commissioner in radio range would see, and [`FakeEngine::set_bluetooth_adapter`] takes the
//! adapter away and gives it back. An enhanced window of the fake has the discriminator of
//! the identity, where a real engine draws one. The host of a fake has no network until
//! [`FakeEngine::set_host_network`] gives it one, and a node whose host has a network does
//! not advertise.
//!
//! Setting up the Wi-Fi of the host is a switch too: a fake built with
//! [`FakeEngine::setting_up_wifi`] works on a [`FakeHost`], and
//! [`FakeEngine::commission_over_bluetooth`] is the commissioner that reaches the node over
//! Bluetooth and hands it a Wi-Fi.
//!
//! And so are updates of the node's own software: a fake built with
//! [`FakeEngine::taking_updates`] takes them from the providers a test scripts
//! ([`FakeProvider`], [`FakeEngine::set_provider`]), which an administrator writes as the
//! default of its fabric ([`FakeEngine::write_default_provider`]) or which announce
//! themselves ([`FakeEngine::announce_provider`]). What the node shows and what it told its
//! providers is in [`FakeEngine::update_state`], [`FakeEngine::reported_update_states`] and
//! [`FakeEngine::applied_updates`]. The default providers live in the memory of the fake,
//! as its fabrics do. The fake answers every call at once: it has no time before
//! [`Running::endpoints_ready`] in which a call would wait.

mod controller;
mod host_wifi;
mod self_update;
pub mod update;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use crate::bluetooth::{BluetoothAdvertising, BluetoothFault};
use crate::contract::block_on_within;
use crate::description::EndpointDescription;
use crate::engine::{
    AttributeValue, BoxFuture, Capabilities, CommissioningState, Correlation, Engine, Event,
    FabricInfo, GroupLimits, PairingInfo, Response, Running, StopReason, Window, bridged_device,
    descriptor, groups,
};
use crate::error::Error;
use crate::host_wifi::{HostWifi as _, HostWifiSetup, HostWifiState, WifiCredentials, WifiFault};
use crate::id::{
    AttributeId, ClusterId, CommandId, EndpointId, EventId, FabricIndex, ROOT_ENDPOINT,
};
use crate::identity::{Attestation, MAX_DISCRIMINATOR, NetworkConfig, NodeIdentity, NodeRole};
use crate::secret::Secret;
use crate::status::Status;
use crate::storage::Storage;
use crate::value::Value;

pub use host_wifi::{FakeHost, FakeHostWifi};
pub use self_update::{FakeProvider, FakeQuery, ReportedState};

pub use controller::{
    FakeAttribute, FakeCluster, FakeCommand, FakeControllerEngine, FakeDevice, FakeDeviceConfig,
    FakeEffect, FakeEndpoint, FakeInvocation, FakeReach, FakeUpdateBehaviour, LIVENESS_ALLOWANCE,
    light,
};

/// The global `FeatureMap` attribute, which the fake reports for the clusters it serves
/// itself: the Descriptor and Groups.
const FEATURE_MAP: AttributeId = AttributeId::new(0xFFFC);

/// An event the product emitted, as recorded by [`FakeEngine::event_log`].
#[derive(Debug, Clone, PartialEq)]
pub struct EmittedEvent {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// The cluster on the endpoint.
    pub cluster: ClusterId,
    /// The event.
    pub event: EventId,
    /// The event fields.
    pub payload: Value,
}

/// How long [`block_on`] waits for its future: far more than any answer of an engine takes,
/// also on a busy machine, so that only a hang reaches it.
#[cfg(not(test))]
const BLOCK_ON_LIMIT: Duration = Duration::from_secs(120);
/// In the unit tests of this crate, short enough to see it pass.
#[cfg(test)]
const BLOCK_ON_LIMIT: Duration = Duration::from_secs(2);

/// Runs a future to completion on the current thread, failing when it is not ready within two
/// minutes, so that a test of an engine that hangs ends with a message.
///
/// A minimal executor for tests: the thread parks until the future's waker is called. It drives
/// one future at a time; concurrency between the product and the test comes from threads. A
/// thread that waits for whatever happens next, for as long as that takes, uses
/// [`block_on_unbounded`].
///
/// # Panics
///
/// When the future is not ready within two minutes.
pub fn block_on<F: Future>(future: F) -> F::Output {
    block_on_within(future, BLOCK_ON_LIMIT)
}

/// Like [`block_on`], without a limit: for the event loop of a product, which waits for
/// [`Running::next_event`] for as long as nothing happens.
pub fn block_on_unbounded<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let mut future = core::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

/// The in-memory engine. Cloning it gives another handle on the same engine.
#[derive(Clone, Debug)]
pub struct FakeEngine {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    capabilities: Capabilities,
    running: bool,
    /// Started with fabrics, and the product has not said yet that its endpoints are there.
    held_back: bool,
    identity: Option<NodeIdentity>,
    role: Option<NodeRole>,
    endpoints: BTreeMap<EndpointId, Endpoint>,
    fabrics: BTreeMap<FabricIndex, FabricInfo>,
    commissioned: bool,
    window: Option<Window>,
    events: VecDeque<Event>,
    event_waker: Option<Waker>,
    pending: BTreeMap<Correlation, Pending>,
    next_correlation: u64,
    attribute_log: Vec<AttributeValue>,
    event_log: Vec<EmittedEvent>,
    /// The members of every group, by endpoint id; kept while an endpoint is absent.
    groups: BTreeMap<u16, BTreeSet<EndpointId>>,
    /// Whether the node advertises over Bluetooth while a window is open.
    advertise: bool,
    /// Why the Bluetooth adapter cannot be used right now, if it cannot.
    adapter_fault: Option<BluetoothFault>,
    /// Whether the host has a network, where the node does not set up its Wi-Fi.
    host_network: bool,
    /// The host whose Wi-Fi the node sets up, if it does.
    wifi: Option<FakeHost>,
    /// Why the last attempt to join a Wi-Fi failed.
    wifi_fault: Option<WifiFault>,
    /// What the node keeps of the updates of its own software, if it takes them.
    updates: Option<self_update::Updates>,
}

/// What marks the placeholder QR text of a fake that advertises over Bluetooth.
const FAKE_BLUETOOTH_MARK: &str = "-BLE";

#[derive(Debug)]
struct Endpoint {
    description: EndpointDescription,
    values: BTreeMap<(ClusterId, AttributeId), Value>,
    /// How often something was reported, per cluster with such a report.
    data_versions: BTreeMap<ClusterId, u32>,
}

#[derive(Debug)]
struct Pending {
    kind: PendingKind,
    response: Option<Result<Response, Error>>,
    waker: Option<Waker>,
}

#[derive(Debug)]
enum PendingKind {
    Command,
    /// A command that came for a group: nobody waits for its answer.
    GroupCommand,
    Write {
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    },
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEngine {
    /// An engine without limits.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capabilities(Capabilities::unbounded())
    }

    /// An engine with the given limits; `None` in a limit means unlimited.
    #[must_use]
    pub fn with_capabilities(capabilities: Capabilities) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    capabilities,
                    running: false,
                    held_back: false,
                    identity: None,
                    role: None,
                    endpoints: BTreeMap::new(),
                    fabrics: BTreeMap::new(),
                    commissioned: false,
                    window: None,
                    events: VecDeque::new(),
                    event_waker: None,
                    pending: BTreeMap::new(),
                    next_correlation: 1,
                    attribute_log: Vec::new(),
                    event_log: Vec::new(),
                    groups: BTreeMap::new(),
                    advertise: false,
                    adapter_fault: None,
                    host_network: false,
                    wifi: None,
                    wifi_fault: None,
                    updates: None,
                }),
            }),
        }
    }

    /// Makes the node of this engine advertise over Bluetooth while a commissioning window
    /// is open. The fake has an adapter that works until
    /// [`set_bluetooth_adapter`](Self::set_bluetooth_adapter) says otherwise.
    #[must_use]
    pub fn advertising_over_bluetooth(self) -> Self {
        self.shared.lock().advertise = true;
        self
    }

    /// Takes the Bluetooth adapter away for the reason `fault`, or gives it back with
    /// `None`.
    pub fn set_bluetooth_adapter(&self, fault: Option<BluetoothFault>) {
        self.shared.lock().adapter_fault = fault;
    }

    /// Gives the host of the node a network that no commissioner gave it, a cable, or takes
    /// it away. The host of a fake starts without one.
    pub fn set_host_network(&self, connected: bool) {
        let mut state = self.shared.lock();
        state.host_network = connected;
        if let Some(host) = &state.wifi {
            host.set_wired(connected);
        }
    }

    /// Makes the node of this engine set up the Wi-Fi of `host` while that host has no
    /// network.
    #[must_use]
    pub fn setting_up_wifi(self, host: &FakeHost) -> Self {
        {
            let mut state = self.shared.lock();
            host.set_wired(state.host_network);
            state.wifi = Some(host.clone());
        }
        self
    }

    /// Commissions the node as a commissioner does that found it over Bluetooth: it hands
    /// the node `credentials`, has the host join that network, and completes with `fabric`.
    /// A failure leaves the node without the fabric and the host as it was, and
    /// [`Running::host_wifi`] names the fault.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs; [`Error::Engine`] when the node is not
    /// advertised, offers no Wi-Fi setup, or the host could not join; what
    /// [`add_fabric`](Self::add_fabric) says about `fabric`.
    pub fn commission_over_bluetooth(
        &self,
        fabric: FabricInfo,
        credentials: WifiCredentials,
    ) -> Result<(), Error> {
        let host = {
            let state = self.shared.lock();
            state.require_running()?;
            if state.bluetooth_advertising() != BluetoothAdvertising::Advertising {
                return Err(Error::Engine(String::from(
                    "the node is not advertised over Bluetooth",
                )));
            }
            match &state.wifi {
                Some(host) if state.host_wifi().setup == HostWifiSetup::Offered => host.clone(),
                _ => {
                    return Err(Error::Engine(String::from(
                        "the node offers no Wi-Fi setup",
                    )));
                }
            }
        };
        let backend = host.backend();
        let limit = Duration::from_secs(30);
        let joined = match credentials.check() {
            Ok(()) => block_on_within(backend.connect(credentials), limit),
            Err(_) => Err(WifiFault::Failed),
        };
        let outcome = match joined {
            Ok(()) => self
                .add_fabric(fabric)
                .map_err(|error| (None, error))
                .and_then(|()| {
                    block_on_within(backend.commit(), limit).map_err(|fault| {
                        (
                            Some(fault),
                            Error::Engine(format!("the Wi-Fi was not kept: {fault}")),
                        )
                    })
                }),
            Err(fault) => Err((
                Some(fault),
                Error::Engine(format!("the host did not join the Wi-Fi: {fault}")),
            )),
        };
        match outcome {
            Ok(()) => {
                self.shared.lock().wifi_fault = None;
                Ok(())
            }
            Err((fault, error)) => {
                // The way back of an abandoned commissioning.
                let _ = block_on_within(backend.revert(), limit);
                if let Some(fault) = fault {
                    self.shared.lock().wifi_fault = Some(fault);
                }
                Err(error)
            }
        }
    }

    /// The discriminator a commissioner in radio range sees the node advertise, or `None`
    /// when nothing is advertised.
    #[must_use]
    pub fn advertised_over_bluetooth(&self) -> Option<u16> {
        let state = self.shared.lock();
        (state.bluetooth_advertising() == BluetoothAdvertising::Advertising)
            .then(|| {
                state
                    .identity
                    .as_ref()
                    .map(|identity| identity.discriminator)
            })
            .flatten()
    }

    /// Whether `qr_text`, the placeholder QR text of a fake engine, names Bluetooth as a
    /// way to find the node.
    #[must_use]
    pub fn qr_names_bluetooth(qr_text: &str) -> bool {
        qr_text.ends_with(FAKE_BLUETOOTH_MARK)
    }

    /// Whether a node is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.shared.lock().running
    }

    /// Whether the node runs and waits for [`Running::endpoints_ready`] before it answers
    /// clients.
    #[must_use]
    pub fn is_held_back(&self) -> bool {
        let state = self.shared.lock();
        state.running && state.held_back
    }

    /// Injects a command as a Matter client would and waits for the product's response.
    ///
    /// A path the node does not describe is answered by the engine without an event, as the
    /// contract says. The returned future resolves when the product calls
    /// [`Running::respond`].
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs, or when the node stops before the product
    /// answers.
    pub fn invoke(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        command: CommandId,
        payload: Value,
    ) -> BoxFuture<'static, Result<Response, Error>> {
        let outcome = {
            let mut state = self.shared.lock();
            if !state.running {
                Err(Error::NotRunning)
            } else {
                match state.check_command_path(endpoint, cluster, command) {
                    Some(status) => Ok(Err(Response::status(status))),
                    None => {
                        let correlation = state.issue(PendingKind::Command);
                        state.push_event(Event::CommandInvoked {
                            correlation,
                            endpoint,
                            cluster,
                            command,
                            payload,
                            fabric: None,
                        });
                        Ok(Ok(correlation))
                    }
                }
            }
        };
        self.await_outcome(outcome)
    }

    /// Injects a write as a Matter client would and waits for the product's response.
    ///
    /// On [`Status::Success`] the value is stored and logged; any other status leaves it
    /// unchanged. A path the node does not describe is answered by the engine without an
    /// event; a global attribute is answered [`Status::UnsupportedWrite`].
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs, or when the node stops before the product
    /// answers.
    pub fn write(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'static, Result<Response, Error>> {
        let outcome = {
            let mut state = self.shared.lock();
            if !state.running {
                Err(Error::NotRunning)
            } else {
                match state.check_attribute_path(endpoint, cluster, attribute) {
                    Some(status) => Ok(Err(Response::status(status))),
                    None => {
                        let correlation = state.issue(PendingKind::Write {
                            endpoint,
                            cluster,
                            attribute,
                            value: value.clone(),
                        });
                        state.push_event(Event::WriteRequested {
                            correlation,
                            endpoint,
                            cluster,
                            attribute,
                            value,
                            fabric: None,
                        });
                        Ok(Ok(correlation))
                    }
                }
            }
        };
        self.await_outcome(outcome)
    }

    /// Makes `endpoint` a member of `group`, as a controller does with `AddGroup`.
    ///
    /// The membership stays while the endpoint is absent, as the contract says.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs, [`Error::UnknownEndpoint`] when the endpoint
    /// does not exist, [`Error::Unsupported`] when it was described without
    /// [`EndpointDescription::groups`], [`Error::CapacityExceeded`] when the group or the
    /// group table is full by the fake's [`Capabilities::groups`].
    pub fn join_group(&self, group: u16, endpoint: EndpointId) -> Result<(), Error> {
        let mut state = self.shared.lock();
        state.require_running()?;
        let Some(present) = state.endpoints.get(&endpoint) else {
            return Err(Error::UnknownEndpoint(endpoint));
        };
        if !present.description.groups {
            return Err(Error::Unsupported {
                operation: "groups on an endpoint described without them",
            });
        }
        let limits = state
            .capabilities
            .groups
            .unwrap_or(GroupLimits::unbounded());
        let known = state.groups.contains_key(&group);
        if !known
            && limits
                .groups_per_fabric
                .is_some_and(|max| state.groups.len() >= max)
        {
            return Err(Error::CapacityExceeded { what: "groups" });
        }
        let members = state.groups.entry(group).or_default();
        if !members.contains(&endpoint)
            && limits
                .endpoints_per_group
                .is_some_and(|max| members.len() >= max)
        {
            return Err(Error::CapacityExceeded {
                what: "endpoints of a group",
            });
        }
        members.insert(endpoint);
        Ok(())
    }

    /// Takes `endpoint` out of `group`, as a controller does with `RemoveGroup`; nothing
    /// happens when it is no member.
    pub fn leave_group(&self, group: u16, endpoint: EndpointId) {
        let mut state = self.shared.lock();
        if let Some(members) = state.groups.get_mut(&group) {
            members.remove(&endpoint);
            if members.is_empty() {
                state.groups.remove(&group);
            }
        }
    }

    /// The members of `group`, present or not, in the order of their ids.
    #[must_use]
    pub fn group_members(&self, group: u16) -> Vec<EndpointId> {
        let state = self.shared.lock();
        state
            .groups
            .get(&group)
            .map(|members| members.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Injects a command for a group as a Matter client would: one
    /// [`Event::CommandInvoked`] for every member that is present and accepts the command, in
    /// the order of the endpoint ids, all queued before this returns. Nothing waits for the
    /// product's answers; they are taken and dropped. Returns the endpoints the command went
    /// to.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs.
    pub fn invoke_group(
        &self,
        group: u16,
        cluster: ClusterId,
        command: CommandId,
        payload: &Value,
    ) -> Result<Vec<EndpointId>, Error> {
        let mut state = self.shared.lock();
        state.require_running()?;
        let members: Vec<EndpointId> = state
            .groups
            .get(&group)
            .map(|members| members.iter().copied().collect())
            .unwrap_or_default();
        let mut reached = Vec::new();
        for endpoint in members {
            if state
                .check_command_path(endpoint, cluster, command)
                .is_some()
            {
                continue;
            }
            let correlation = state.issue(PendingKind::GroupCommand);
            state.push_event(Event::CommandInvoked {
                correlation,
                endpoint,
                cluster,
                command,
                payload: payload.clone(),
                fabric: None,
            });
            reached.push(endpoint);
        }
        Ok(reached)
    }

    /// Turns the outcome of injecting a request into the future that yields its response:
    /// an error or an engine-made response immediately, a correlation when the product answers.
    fn await_outcome(
        &self,
        outcome: Result<Result<Correlation, Response>, Error>,
    ) -> BoxFuture<'static, Result<Response, Error>> {
        let shared = Arc::clone(&self.shared);
        Box::pin(core::future::poll_fn(move |cx| match &outcome {
            Err(error) => Poll::Ready(Err(error.clone())),
            Ok(Err(response)) => Poll::Ready(Ok(response.clone())),
            Ok(Ok(correlation)) => shared.lock().poll_response(*correlation, cx),
        }))
    }

    /// The value the engine reports for an attribute, or `None` when the endpoint does not
    /// exist or does not list the attribute.
    ///
    /// Of the Descriptor cluster, which the engine serves itself, the fake answers the parts
    /// that come from the description beyond its ids: `TagList` (present only when the
    /// endpoint has semantic tags) and `FeatureMap` (with the `TagList` feature exactly then).
    /// Of the Groups cluster, on an endpoint described with it, the fake answers
    /// `NameSupport` and `FeatureMap`.
    #[must_use]
    pub fn read(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Value> {
        let state = self.shared.lock();
        let e = state.endpoints.get(&endpoint)?;
        if cluster == descriptor::CLUSTER {
            return match attribute {
                descriptor::TAG_LIST => e.description.tag_list(),
                FEATURE_MAP => Some(Value::U32(if e.description.tags.is_empty() {
                    0
                } else {
                    descriptor::FEATURE_TAG_LIST
                })),
                _ => None,
            };
        }
        if cluster == groups::CLUSTER {
            return match attribute {
                _ if !e.description.groups => None,
                groups::NAME_SUPPORT => Some(Value::U8(groups::NAME_SUPPORT_GROUP_NAMES)),
                FEATURE_MAP => Some(Value::U32(groups::FEATURE_GROUP_NAMES)),
                _ => None,
            };
        }
        e.values.get(&(cluster, attribute)).cloned()
    }

    /// The data version of a cluster the product described, or `None` when the node has no such
    /// endpoint or cluster. It moves whenever subscribers would be told of a value of the
    /// cluster, and is 0 when the endpoint is added.
    #[must_use]
    pub fn data_version(&self, endpoint: EndpointId, cluster: ClusterId) -> Option<u32> {
        let state = self.shared.lock();
        let endpoint = state.endpoints.get(&endpoint)?;
        endpoint.description.cluster(cluster)?;
        Some(endpoint.data_versions.get(&cluster).copied().unwrap_or(0))
    }

    /// The endpoints the product has added, in id order.
    #[must_use]
    pub fn endpoints(&self) -> Vec<EndpointDescription> {
        self.shared
            .lock()
            .endpoints
            .values()
            .map(|e| e.description.clone())
            .collect()
    }

    /// Sets the commissioning state as if the network had changed it and reports it as an
    /// event.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs.
    pub fn set_commissioning_state(&self, state: CommissioningState) -> Result<(), Error> {
        let mut inner = self.shared.lock();
        inner.require_running()?;
        inner.commissioned = state.commissioned;
        inner.window = state.window;
        inner.push_commissioning_changed();
        Ok(())
    }

    /// Adds a fabric as if a commissioner had just finished. Reports [`Event::FabricAdded`];
    /// a window that was open closes, and the node counts as commissioned.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs, [`Error::CapacityExceeded`] when
    /// `max_fabrics` is reached, [`Error::Engine`] when the index is in use.
    pub fn add_fabric(&self, fabric: FabricInfo) -> Result<(), Error> {
        let mut state = self.shared.lock();
        state.require_running()?;
        if state.fabrics.contains_key(&fabric.index) {
            return Err(Error::Engine(format!(
                "fabric {} exists already",
                fabric.index
            )));
        }
        if let Some(max) = state.capabilities.max_fabrics
            && state.fabrics.len() >= max
        {
            return Err(Error::CapacityExceeded { what: "fabrics" });
        }
        state.fabrics.insert(fabric.index, fabric.clone());
        state.push_event(Event::FabricAdded(fabric));
        state.commissioned = true;
        state.window = None;
        state.push_commissioning_changed();
        Ok(())
    }

    /// Every attribute value set so far, in order: initial values are not logged, values set by
    /// the product and accepted writes are, also those the attribute had already. Whether a
    /// value is reported to subscribers shows in [`FakeEngine::data_version`].
    #[must_use]
    pub fn attribute_log(&self) -> Vec<AttributeValue> {
        self.shared.lock().attribute_log.clone()
    }

    /// Every event the product emitted so far, in order.
    #[must_use]
    pub fn event_log(&self) -> Vec<EmittedEvent> {
        self.shared.lock().event_log.clone()
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn require_running(&self) -> Result<(), Error> {
        if self.running {
            Ok(())
        } else {
            Err(Error::NotRunning)
        }
    }

    fn aggregator(&self) -> Option<EndpointId> {
        self.role.map(|NodeRole::Bridge { aggregator }| aggregator)
    }

    fn push_event(&mut self, event: Event) {
        self.events.push_back(event);
        if let Some(waker) = self.event_waker.take() {
            waker.wake();
        }
    }

    fn commissioning_state(&self) -> CommissioningState {
        CommissioningState {
            commissioned: self.commissioned,
            window: self.window,
        }
    }

    /// What the node does about Bluetooth, running or not.
    fn bluetooth_advertising(&self) -> BluetoothAdvertising {
        if !self.advertise {
            BluetoothAdvertising::Off
        } else if !self.running || self.window.is_none() {
            BluetoothAdvertising::Idle
        } else if self.host_has_network() {
            BluetoothAdvertising::NotNeeded
        } else if let Some(fault) = self.adapter_fault {
            BluetoothAdvertising::Unavailable(fault)
        } else {
            BluetoothAdvertising::Advertising
        }
    }

    /// Whether the host has a network, by cable or by Wi-Fi.
    fn host_has_network(&self) -> bool {
        self.wifi
            .as_ref()
            .map_or(self.host_network, FakeHost::has_network)
    }

    /// What the node says about the Wi-Fi of its host.
    fn host_wifi(&self) -> HostWifiState {
        let Some(host) = &self.wifi else {
            return HostWifiState::OFF;
        };
        let joined = host.joined();
        let own = host.own();
        let on = |permanent: bool| {
            own.iter()
                .any(|(ssid, kept)| *kept == permanent && Some(ssid) == joined.as_ref())
        };
        let setup = if on(true) {
            HostWifiSetup::Joined
        } else if on(false) {
            HostWifiSetup::Trial
        } else if host.has_network() {
            HostWifiSetup::NotNeeded
        } else {
            HostWifiSetup::Offered
        };
        HostWifiState {
            setup,
            fault: self.wifi_fault,
        }
    }

    fn push_commissioning_changed(&mut self) {
        let state = self.commissioning_state();
        self.push_event(Event::CommissioningChanged(state));
    }

    fn issue(&mut self, kind: PendingKind) -> Correlation {
        let correlation = Correlation::new(self.next_correlation);
        self.next_correlation += 1;
        self.pending.insert(
            correlation,
            Pending {
                kind,
                response: None,
                waker: None,
            },
        );
        correlation
    }

    fn poll_response(
        &mut self,
        correlation: Correlation,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Response, Error>> {
        let Some(pending) = self.pending.get_mut(&correlation) else {
            // Taken by `stop` or answered and collected already.
            return Poll::Ready(Err(Error::NotRunning));
        };
        if pending.response.is_some() {
            let pending = self.pending.remove(&correlation);
            let response = pending.and_then(|p| p.response);
            Poll::Ready(response.unwrap_or(Err(Error::NotRunning)))
        } else {
            pending.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    /// The status the engine answers a command path with, or `None` when the path reaches
    /// the product.
    fn check_command_path(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        command: CommandId,
    ) -> Option<Status> {
        if self.held_back {
            return Some(Status::Busy);
        }
        let Some(endpoint) = self.endpoints.get(&endpoint) else {
            return Some(Status::UnsupportedEndpoint);
        };
        let Some(cluster) = endpoint.description.cluster(cluster) else {
            return Some(Status::UnsupportedCluster);
        };
        if !cluster.accepts_command(command) {
            return Some(Status::UnsupportedCommand);
        }
        None
    }

    /// The status the engine answers a write path with, or `None` when the path reaches the
    /// product.
    fn check_attribute_path(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Status> {
        if self.held_back {
            return Some(Status::Busy);
        }
        let Some(endpoint) = self.endpoints.get(&endpoint) else {
            return Some(Status::UnsupportedEndpoint);
        };
        let Some(cluster) = endpoint.description.cluster(cluster) else {
            return Some(Status::UnsupportedCluster);
        };
        if attribute.is_global() {
            return Some(Status::UnsupportedWrite);
        }
        if !cluster.has_attribute(attribute) {
            return Some(Status::UnsupportedAttribute);
        }
        None
    }

    fn validate_description(&self, description: &EndpointDescription) -> Result<(), Error> {
        let id = description.id;
        let invalid = |reason: String| Error::InvalidDescription {
            endpoint: id,
            reason,
        };
        if id == ROOT_ENDPOINT {
            return Err(invalid(String::from(
                "endpoint 0 is the root endpoint and belongs to the engine",
            )));
        }
        if self.endpoints.contains_key(&id) || self.aggregator() == Some(id) {
            return Err(Error::DuplicateEndpoint(id));
        }
        if description.device_types.is_empty() {
            return Err(invalid(String::from("no device type")));
        }
        if let Some(problem) = description.tag_problem() {
            return Err(invalid(problem));
        }
        if let Some(problem) = description.groups_problem() {
            return Err(invalid(problem));
        }
        if description.groups && self.capabilities.groups.is_none() {
            return Err(Error::Unsupported {
                operation: "groups",
            });
        }
        for (i, cluster) in description.clusters.iter().enumerate() {
            if description.clusters[..i].iter().any(|c| c.id == cluster.id) {
                return Err(invalid(format!("cluster {} is listed twice", cluster.id)));
            }
            for (j, attribute) in cluster.attributes.iter().enumerate() {
                if attribute.is_global() {
                    return Err(invalid(format!(
                        "global attribute {attribute} of cluster {} is derived by the engine and must not be listed",
                        cluster.id
                    )));
                }
                if cluster.attributes[..j].contains(attribute) {
                    return Err(invalid(format!(
                        "attribute {attribute} of cluster {} is listed twice",
                        cluster.id
                    )));
                }
            }
            if let Some(problem) = cluster.manage_write_problem() {
                return Err(invalid(problem));
            }
        }
        if let Some(parent) = description.parent
            && self.aggregator() != Some(parent)
            && !self.endpoints.contains_key(&parent)
        {
            return Err(Error::UnknownEndpoint(parent));
        }
        for (i, (cluster, attribute, _)) in description.initial_values.iter().enumerate() {
            let listed = description
                .cluster(*cluster)
                .is_some_and(|c| c.has_attribute(*attribute));
            if !listed {
                return Err(invalid(format!(
                    "initial value for attribute {attribute} of cluster {cluster}, which is not listed"
                )));
            }
            if description.initial_values[..i]
                .iter()
                .any(|(c, a, _)| c == cluster && a == attribute)
            {
                return Err(invalid(format!(
                    "attribute {attribute} of cluster {cluster} has two initial values"
                )));
            }
        }
        for cluster in &description.clusters {
            for attribute in &cluster.attributes {
                let present = description
                    .initial_values
                    .iter()
                    .any(|(c, a, _)| *c == cluster.id && a == attribute);
                if !present {
                    return Err(invalid(format!(
                        "attribute {attribute} of cluster {} has no initial value",
                        cluster.id
                    )));
                }
            }
        }
        if let Some(max) = self.capabilities.max_endpoints
            && self.endpoints.len() >= max
        {
            return Err(Error::CapacityExceeded { what: "endpoints" });
        }
        Ok(())
    }

    fn add_endpoint(&mut self, description: EndpointDescription) -> Result<(), Error> {
        self.require_running()?;
        self.validate_description(&description)?;
        let values = description
            .initial_values
            .iter()
            .map(|(c, a, v)| ((*c, *a), v.clone()))
            .collect();
        self.endpoints.insert(
            description.id,
            Endpoint {
                description,
                values,
                data_versions: BTreeMap::new(),
            },
        );
        Ok(())
    }

    fn remove_endpoint(&mut self, endpoint: EndpointId) -> Result<(), Error> {
        self.require_running()?;
        if !self.endpoints.contains_key(&endpoint) {
            return Err(Error::UnknownEndpoint(endpoint));
        }
        let mut doomed = vec![endpoint];
        loop {
            let more: Vec<EndpointId> = self
                .endpoints
                .values()
                .filter(|e| {
                    e.description
                        .parent
                        .is_some_and(|parent| doomed.contains(&parent))
                        && !doomed.contains(&e.description.id)
                })
                .map(|e| e.description.id)
                .collect();
            if more.is_empty() {
                break;
            }
            doomed.extend(more);
        }
        for id in doomed {
            self.endpoints.remove(&id);
        }
        Ok(())
    }

    fn check_settable(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Result<(), Error> {
        let Some(e) = self.endpoints.get(&endpoint) else {
            return Err(Error::UnknownEndpoint(endpoint));
        };
        let listed = e
            .description
            .cluster(cluster)
            .is_some_and(|c| c.has_attribute(attribute));
        if listed {
            Ok(())
        } else {
            Err(Error::UnknownAttribute {
                endpoint,
                cluster,
                attribute,
            })
        }
    }

    /// Stores a value and returns the one it replaces.
    fn store_value(&mut self, value: AttributeValue) -> Option<Value> {
        let replaced = self.endpoints.get_mut(&value.endpoint).and_then(|e| {
            e.values
                .insert((value.cluster, value.attribute), value.value.clone())
        });
        self.attribute_log.push(value);
        replaced
    }

    /// Reports an attribute to the subscribers, of whom the data version is all there is.
    fn report(&mut self, endpoint: EndpointId, cluster: ClusterId) {
        if let Some(e) = self.endpoints.get_mut(&endpoint) {
            *e.data_versions.entry(cluster).or_default() += 1;
        }
    }

    /// Stores values the paths of which were checked and reports those that changed.
    fn store_values(&mut self, values: Vec<AttributeValue>) {
        // What a path had before the batch, which may name it more than once.
        let mut before = BTreeMap::new();
        for value in values {
            let path = (value.endpoint, value.cluster, value.attribute);
            let replaced = self.store_value(value);
            before.entry(path).or_insert(replaced);
        }
        for ((endpoint, cluster, attribute), before) in before {
            let now = self
                .endpoints
                .get(&endpoint)
                .and_then(|e| e.values.get(&(cluster, attribute)));
            let same = match (&before, now) {
                (Some(before), Some(now)) => before.is_same_as(now),
                _ => false,
            };
            if !same {
                self.report(endpoint, cluster);
            }
        }
    }

    fn set_attributes(&mut self, values: Vec<AttributeValue>) -> Result<(), Error> {
        self.require_running()?;
        for v in &values {
            self.check_settable(v.endpoint, v.cluster, v.attribute)?;
        }
        self.store_values(values);
        Ok(())
    }

    fn check_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
    ) -> Result<(), Error> {
        let Some(e) = self.endpoints.get(&endpoint) else {
            return Err(Error::UnknownEndpoint(endpoint));
        };
        let listed = e
            .description
            .cluster(cluster)
            .is_some_and(|c| c.has_event(event));
        if listed {
            Ok(())
        } else {
            Err(Error::UnknownEvent {
                endpoint,
                cluster,
                event,
            })
        }
    }

    fn emit_event(&mut self, emitted: EmittedEvent) -> Result<(), Error> {
        self.require_running()?;
        self.check_event(emitted.endpoint, emitted.cluster, emitted.event)?;
        self.event_log.push(emitted);
        Ok(())
    }

    fn set_reachable(&mut self, endpoint: EndpointId, reachable: bool) -> Result<(), Error> {
        self.require_running()?;
        self.check_settable(endpoint, bridged_device::CLUSTER, bridged_device::REACHABLE)?;
        self.check_event(
            endpoint,
            bridged_device::CLUSTER,
            bridged_device::REACHABLE_CHANGED,
        )?;
        self.store_values(vec![AttributeValue {
            endpoint,
            cluster: bridged_device::CLUSTER,
            attribute: bridged_device::REACHABLE,
            value: Value::Bool(reachable),
        }]);
        self.event_log.push(EmittedEvent {
            endpoint,
            cluster: bridged_device::CLUSTER,
            event: bridged_device::REACHABLE_CHANGED,
            payload: Value::Struct(vec![(
                bridged_device::REACHABLE_NEW_VALUE_TAG,
                Value::Bool(reachable),
            )]),
        });
        Ok(())
    }

    fn respond(&mut self, correlation: Correlation, response: Response) -> Result<(), Error> {
        self.require_running()?;
        let Some(pending) = self.pending.get_mut(&correlation) else {
            return Err(Error::UnknownCorrelation(correlation));
        };
        if pending.response.is_some() {
            return Err(Error::UnknownCorrelation(correlation));
        }
        if matches!(pending.kind, PendingKind::GroupCommand) {
            // Nobody waits for it.
            self.pending.remove(&correlation);
            return Ok(());
        }
        let waker = pending.waker.take();
        let accepted_write = match &pending.kind {
            PendingKind::Write {
                endpoint,
                cluster,
                attribute,
                value,
            } if response.status.is_success() => Some(AttributeValue {
                endpoint: *endpoint,
                cluster: *cluster,
                attribute: *attribute,
                value: value.clone(),
            }),
            PendingKind::Write { .. } | PendingKind::Command | PendingKind::GroupCommand => None,
        };
        pending.response = Some(Ok(response));
        if let Some(value) = accepted_write {
            // An accepted write is reported whatever the value was.
            self.report(value.endpoint, value.cluster);
            self.store_value(value);
        }
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    fn open_window(&mut self, window: Window) -> Result<(), Error> {
        self.require_running()?;
        if matches!(window, Window::Enhanced) && !self.capabilities.enhanced_window {
            return Err(Error::Unsupported {
                operation: "enhanced commissioning window",
            });
        }
        self.window = Some(window);
        self.push_commissioning_changed();
        Ok(())
    }

    fn close_window(&mut self) -> Result<(), Error> {
        self.require_running()?;
        if self.window.take().is_some() {
            self.push_commissioning_changed();
        }
        Ok(())
    }

    fn remove_fabric(&mut self, fabric: FabricIndex) -> Result<(), Error> {
        self.require_running()?;
        if self.fabrics.remove(&fabric).is_none() {
            return Err(Error::UnknownFabric(fabric));
        }
        self.push_event(Event::FabricRemoved(fabric));
        if self
            .updates
            .as_mut()
            .is_some_and(|updates| updates.fabric_removed(fabric))
        {
            self.push_event(Event::UpdateProvidersChanged);
        }
        if self.fabrics.is_empty() {
            // The fake's groups are those of its one client, which is gone with the last fabric.
            self.groups.clear();
        }
        if self.fabrics.is_empty() && self.commissioned {
            self.commissioned = false;
            self.push_commissioning_changed();
        }
        Ok(())
    }

    fn pairing_info(&self) -> Result<PairingInfo, Error> {
        self.require_running()?;
        let identity = self.identity.as_ref().ok_or(Error::NotRunning)?;
        let passcode = match self.window {
            Some(Window::Enhanced) => String::from("TEMPORARY"),
            Some(Window::Basic) | None => identity
                .setup
                .passcode()
                .ok_or(Error::PairingCodeUnknown)?
                .expose()
                .to_string(),
        };
        let discriminator = identity.discriminator;
        let bluetooth = if self.advertise && !self.host_has_network() {
            FAKE_BLUETOOTH_MARK
        } else {
            ""
        };
        Ok(PairingInfo {
            qr_text: Secret::new(format!("MT:FAKE-{discriminator}-{passcode}{bluetooth}")),
            manual_code: Secret::new(format!("FAKE-{passcode}")),
            discriminator,
        })
    }

    fn factory_reset(&mut self) -> Result<(), Error> {
        self.require_running()?;
        let indexes: Vec<FabricIndex> = self.fabrics.keys().copied().collect();
        for index in indexes {
            self.fabrics.remove(&index);
            self.push_event(Event::FabricRemoved(index));
        }
        self.groups.clear();
        if let Some(updates) = &mut self.updates {
            updates.reset();
        }
        self.commissioned = false;
        self.window = None;
        self.push_commissioning_changed();
        Ok(())
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Result<Event, Error>> {
        if let Some(event) = self.events.pop_front() {
            return Poll::Ready(Ok(event));
        }
        if !self.running {
            return Poll::Ready(Err(Error::NotRunning));
        }
        self.event_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn stop(&mut self) -> Result<(), Error> {
        self.require_running()?;
        self.running = false;
        self.window = None;
        for pending in self.pending.values_mut() {
            pending.response = Some(Err(Error::NotRunning));
            if let Some(waker) = pending.waker.take() {
                waker.wake();
            }
        }
        self.push_event(Event::Stopped(StopReason::Requested));
        Ok(())
    }

    fn start(
        &mut self,
        identity: NodeIdentity,
        network: &NetworkConfig,
        role: NodeRole,
    ) -> Result<(), Error> {
        if self.running {
            return Err(Error::AlreadyRunning);
        }
        if identity.discriminator > MAX_DISCRIMINATOR {
            return Err(Error::InvalidIdentity {
                reason: format!(
                    "discriminator {} exceeds the 12-bit maximum {MAX_DISCRIMINATOR}",
                    identity.discriminator
                ),
            });
        }
        if let Err(reason) = identity.setup.check() {
            return Err(Error::InvalidIdentity {
                reason: String::from(reason),
            });
        }
        if !network.ipv4 && !network.ipv6 {
            return Err(Error::InvalidIdentity {
                reason: String::from("neither IPv4 nor IPv6 is enabled"),
            });
        }
        if let Some(host) = &self.wifi {
            // A trial nobody committed is taken back by the node that starts.
            let _ = block_on_within(host.backend().revert(), Duration::from_secs(30));
        }
        self.wifi_fault = None;
        if let Some(updates) = &mut self.updates {
            updates.started();
        }
        self.running = true;
        self.identity = Some(identity);
        self.role = Some(role);
        self.endpoints.clear();
        self.events.clear();
        self.event_waker = None;
        self.pending.clear();
        self.commissioned = !self.fabrics.is_empty();
        self.held_back = self.commissioned;
        self.window = if self.commissioned {
            None
        } else {
            Some(Window::Basic)
        };
        Ok(())
    }
}

impl Engine for FakeEngine {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        _attestation: Attestation,
        role: NodeRole,
        _storage: Arc<dyn Storage>,
    ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>> {
        Box::pin(async move {
            let takes_updates = {
                let mut state = self.shared.lock();
                state.start(identity, &network, role)?;
                state.updates.is_some()
            };
            let running: Box<dyn Running> = Box::new(FakeRunning {
                shared: Arc::clone(&self.shared),
                self_update: takes_updates.then(|| self_update::FakeSelfUpdate {
                    shared: Arc::clone(&self.shared),
                }),
            });
            Ok(running)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.shared.lock().capabilities
    }
}

/// The running handle of a [`FakeEngine`].
#[derive(Debug)]
struct FakeRunning {
    shared: Arc<Shared>,
    /// The side that takes updates, on a node that does.
    self_update: Option<self_update::FakeSelfUpdate>,
}

impl Running for FakeRunning {
    fn add_endpoint(&self, description: EndpointDescription) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().add_endpoint(description) })
    }

    fn remove_endpoint(&self, endpoint: EndpointId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().remove_endpoint(endpoint) })
    }

    fn endpoints_ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let mut state = self.shared.lock();
            state.require_running()?;
            state.held_back = false;
            Ok(())
        })
    }

    fn set_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.lock().set_attributes(vec![AttributeValue {
                endpoint,
                cluster,
                attribute,
                value,
            }])
        })
    }

    fn set_attributes(&self, values: Vec<AttributeValue>) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().set_attributes(values) })
    }

    fn emit_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.shared.lock().emit_event(EmittedEvent {
                endpoint,
                cluster,
                event,
                payload,
            })
        })
    }

    fn set_reachable(
        &self,
        endpoint: EndpointId,
        reachable: bool,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().set_reachable(endpoint, reachable) })
    }

    fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().respond(correlation, response) })
    }

    fn commissioning_state(&self) -> BoxFuture<'_, Result<CommissioningState, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require_running()?;
            Ok(state.commissioning_state())
        })
    }

    fn open_commissioning_window(
        &self,
        window: Window,
        _timeout: Duration,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().open_window(window) })
    }

    fn close_commissioning_window(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().close_window() })
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require_running()?;
            Ok(state.fabrics.values().cloned().collect())
        })
    }

    fn remove_fabric(&self, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().remove_fabric(fabric) })
    }

    fn pairing_info(&self) -> BoxFuture<'_, Result<PairingInfo, Error>> {
        Box::pin(async move { self.shared.lock().pairing_info() })
    }

    fn factory_reset(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().factory_reset() })
    }

    fn bluetooth_advertising(&self) -> BoxFuture<'_, Result<BluetoothAdvertising, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require_running()?;
            Ok(state.bluetooth_advertising())
        })
    }

    fn host_wifi(&self) -> BoxFuture<'_, Result<HostWifiState, Error>> {
        Box::pin(async move {
            let state = self.shared.lock();
            state.require_running()?;
            Ok(state.host_wifi())
        })
    }

    fn self_update(&self) -> Option<&dyn crate::self_update::SelfUpdate> {
        self.self_update
            .as_ref()
            .map(|side| side as &dyn crate::self_update::SelfUpdate)
    }

    fn capabilities(&self) -> Capabilities {
        self.shared.lock().capabilities
    }

    fn next_event(&self) -> BoxFuture<'_, Result<Event, Error>> {
        Box::pin(core::future::poll_fn(move |cx| {
            self.shared.lock().poll_event(cx)
        }))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.shared.lock().stop() })
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::task::{Poll, Waker};
    use std::thread;

    use super::{block_on, block_on_unbounded};

    /// A future that is ready once another thread has woken it.
    fn woken_by_another_thread() -> impl Future<Output = u8> {
        let done = Arc::new(AtomicBool::new(false));
        let (wakers, waker) = mpsc::channel::<Waker>();
        let other = Arc::clone(&done);
        thread::spawn(move || {
            if let Ok(waker) = waker.recv() {
                other.store(true, Ordering::SeqCst);
                waker.wake();
            }
        });
        poll_fn(move |context| {
            if done.load(Ordering::SeqCst) {
                return Poll::Ready(7);
            }
            let _ = wakers.send(context.waker().clone());
            Poll::Pending
        })
    }

    #[test]
    fn block_on_gives_the_output_once_the_future_is_woken() {
        assert_eq!(block_on(woken_by_another_thread()), 7);
        assert_eq!(block_on_unbounded(woken_by_another_thread()), 7);
    }

    #[test]
    #[should_panic(expected = "did not answer within")]
    fn block_on_ends_a_future_that_hangs_with_a_message() {
        block_on(core::future::pending::<()>());
    }
}
