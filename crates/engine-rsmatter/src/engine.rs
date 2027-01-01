//! The facade's [`Engine`] and [`Running`] on rs-matter: the product-side handles.
//!
//! [`RsMatterEngine::start`] spawns the engine thread and waits until the node is on the
//! network; the [`Running`] handle it returns turns every call into a request for that thread
//! and completes when the thread has applied it. All futures are `Send` and hold nothing but a
//! reference to the shared queues.

use std::future::{poll_fn, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use matter_rs_engine::{
    Attestation, AttributeId, AttributeValue, BluetoothAdvertising, BoxFuture, Capabilities,
    ClusterId, CommissioningState, Correlation, EndpointDescription, EndpointId, Engine, Error,
    Event, EventId, FabricIndex, FabricInfo, NetworkConfig, NodeIdentity, NodeRole, PairingInfo,
    Response, Running, Storage, Value, Window,
};
#[cfg(feature = "controller")]
use matter_rs_engine::{
    AttestationTrust, ControllerCapabilities, ControllerEngine, ControllerIdentity,
    ControllerRunning,
};
use rs_matter::fabric::MAX_FABRICS;
use rs_matter::im::subscriptions::DEFAULT_MAX_SUBSCRIPTIONS;

use crate::addresses::Interfaces;
use crate::attestation::check_attestation;
use crate::channel::{Reply, Request, Shared};
use crate::clock::{ReadClock, system_clock};
#[cfg(feature = "controller")]
use crate::controller::{Command, ControllerHandle, ControllerOptions, ControllerShared};
use crate::node::{self, NodeConfig};
use crate::pairing;

/// The limits of the node's groups, which are those of rs-matter's group table: both numbers
/// come from Cargo features of rs-matter that the feature `groups` of this crate selects.
/// `None` in a build without the feature.
#[cfg(feature = "groups")]
const GROUP_LIMITS: Option<matter_rs_engine::GroupLimits> = Some(matter_rs_engine::GroupLimits {
    groups_per_fabric: Some(rs_matter::fabric::MAX_GROUPS_PER_FABRIC),
    endpoints_per_group: Some(rs_matter::fabric::GROUP_ENDPOINTS_PER_FABRIC),
});
#[cfg(not(feature = "groups"))]
const GROUP_LIMITS: Option<matter_rs_engine::GroupLimits> = None;

/// The default time the product has to answer a command or a write before the engine answers
/// `Failure` to the client.
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The default number of endpoints the product may add.
pub const DEFAULT_ENDPOINT_CAPACITY: usize = 64;

/// How many fabrics other commissioners can commission the node into: with the controller
/// built in, one place of the fabric table is the controller's own fabric.
#[cfg(feature = "controller")]
const OTHER_FABRICS: usize = MAX_FABRICS - 1;
#[cfg(not(feature = "controller"))]
const OTHER_FABRICS: usize = MAX_FABRICS;

/// The engine facade on rs-matter.
///
/// One engine runs one node at a time on a dedicated thread. The engine is `Send + Sync` and
/// is usually held as a `Box<dyn Engine>` by the service binary.
pub struct RsMatterEngine {
    response_timeout: Duration,
    endpoint_capacity: usize,
    interfaces: Interfaces,
    host_clock: ReadClock,
    #[cfg(test)]
    floods: Option<crate::flood::Floods>,
    #[cfg(all(test, feature = "controller"))]
    requestor: Option<Arc<crate::controller::update_device::Script>>,
    #[cfg(feature = "controller")]
    controller_subscriptions: usize,
    #[cfg(feature = "controller")]
    busy_retry: crate::controller::commission::BusyRetry,
    /// How long a device the controller updated may still say that it is.
    #[cfg(feature = "controller")]
    notice_grace: std::time::Duration,
    #[cfg(feature = "ble-transport")]
    radio: Option<Arc<dyn crate::ble::Radio>>,
    #[cfg(feature = "ble-transport")]
    bluetooth_times: crate::controller::bluetooth::BluetoothTimes,
    #[cfg(feature = "ble-advertise")]
    beacon: Option<Arc<dyn crate::ble::Beacon>>,
    #[cfg(feature = "ble-advertise")]
    no_beacon: Option<matter_rs_engine::BluetoothFault>,
    #[cfg(feature = "ble-advertise")]
    patience: crate::advertise::Patience,
    #[cfg(feature = "host-wifi")]
    host_wifi: Option<Arc<dyn matter_rs_engine::HostWifi>>,
    #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
    host_network: Option<crate::hostnet::Judge>,
    #[cfg(feature = "self-update")]
    takes_updates: bool,
    #[cfg(feature = "self-update")]
    update_patience: crate::self_update::Patience,
    inner: Mutex<Inner>,
}

struct Inner {
    shared: Option<Arc<Shared>>,
    thread: Option<JoinHandle<()>>,
    /// The UDP port the last node bound and announces.
    port: Option<u16>,
}

impl Default for RsMatterEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RsMatterEngine {
    /// An engine with the default response timeout and endpoint capacity.
    #[must_use]
    pub fn new() -> Self {
        Self {
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
            endpoint_capacity: DEFAULT_ENDPOINT_CAPACITY,
            interfaces: Interfaces::default(),
            host_clock: system_clock(),
            #[cfg(test)]
            floods: None,
            #[cfg(all(test, feature = "controller"))]
            requestor: None,
            #[cfg(feature = "controller")]
            controller_subscriptions: crate::controller::DEFAULT_CONTROLLER_SUBSCRIPTIONS,
            #[cfg(feature = "controller")]
            busy_retry: crate::controller::commission::BusyRetry::default(),
            #[cfg(feature = "controller")]
            notice_grace: crate::controller::update::NOTICE_GRACE,
            #[cfg(feature = "ble-transport")]
            radio: None,
            #[cfg(feature = "ble-transport")]
            bluetooth_times: crate::controller::bluetooth::BluetoothTimes::default(),
            #[cfg(feature = "ble-advertise")]
            beacon: None,
            #[cfg(feature = "ble-advertise")]
            no_beacon: None,
            #[cfg(feature = "ble-advertise")]
            patience: crate::advertise::Patience::default(),
            #[cfg(feature = "host-wifi")]
            host_wifi: None,
            #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
            host_network: None,
            #[cfg(feature = "self-update")]
            takes_updates: false,
            #[cfg(feature = "self-update")]
            update_patience: crate::self_update::Patience::default(),
            inner: Mutex::new(Inner {
                shared: None,
                thread: None,
                port: None,
            }),
        }
    }

    /// Sets how long the product may take to answer a command or a write; after that the
    /// client gets `Failure` and a late response is [`Error::UnknownCorrelation`].
    #[must_use]
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// Sets how many endpoints the product may add.
    #[must_use]
    pub fn with_endpoint_capacity(mut self, capacity: usize) -> Self {
        self.endpoint_capacity = capacity;
        self
    }

    /// Sets how many subscriptions the controller holds at once.
    #[cfg(feature = "controller")]
    #[must_use]
    pub fn with_controller_subscriptions(mut self, subscriptions: usize) -> Self {
        self.controller_subscriptions = subscriptions;
        self
    }

    /// Gives the controller its Bluetooth radio: devices that are not on the network yet are
    /// then found and commissioned over it. Without one the controller has no Bluetooth and
    /// says so. See [`crate::ble`].
    #[cfg(feature = "ble-transport")]
    #[must_use]
    pub fn with_radio(mut self, radio: Arc<dyn crate::ble::Radio>) -> Self {
        self.radio = Some(radio);
        self
    }

    /// Makes the node advertise over Bluetooth while a commissioning window is open, and
    /// only then, through `beacon`: a commissioner in radio range finds the node there as
    /// well as on the network and may set up its passcode session over Bluetooth. The text
    /// of the node's QR code then names Bluetooth beside the network. Without a beacon the
    /// node is what it is without the feature. See [`crate::ble`] and
    /// [`Running::bluetooth_advertising`].
    #[cfg(feature = "ble-advertise")]
    #[must_use]
    pub fn with_beacon(mut self, beacon: Arc<dyn crate::ble::Beacon>) -> Self {
        self.beacon = Some(beacon);
        self.no_beacon = None;
        self
    }

    /// Says why the node does not advertise over Bluetooth although its product was asked
    /// to make it: there is nothing to advertise with, for the reason `why`, such as
    /// [`BluetoothFault::RemoteRadio`](matter_rs_engine::BluetoothFault) for a machine whose
    /// only radio is lent by another one, or
    /// [`BluetoothFault::NotSupported`](matter_rs_engine::BluetoothFault) for a platform
    /// without a beacon. The node is what it is without a beacon, pairing codes included,
    /// and [`Running::bluetooth_advertising`] reports `Unavailable` with that reason instead
    /// of `Off`, so that whoever switched advertising on reads why nothing is advertised.
    #[cfg(feature = "ble-advertise")]
    #[must_use]
    pub fn without_beacon(mut self, why: matter_rs_engine::BluetoothFault) -> Self {
        self.beacon = None;
        self.no_beacon = Some(why);
        self
    }

    /// Makes the node set up the Wi-Fi of its host through `backend`: while the host has no
    /// network, the node describes itself as a node on Wi-Fi without a network and starts
    /// even when there is no interface to announce itself on, and a commissioner that
    /// reaches it over Bluetooth can scan, hand it a network and have the host join. While
    /// the host has a network that no commissioner gave it, and without a backend, the
    /// node is the node on Ethernet it always was. See
    /// [`HostWifi`](matter_rs_engine::HostWifi) and [`Running::host_wifi`].
    #[cfg(feature = "host-wifi")]
    #[must_use]
    pub fn with_host_wifi(mut self, backend: Arc<dyn matter_rs_engine::HostWifi>) -> Self {
        self.host_wifi = Some(backend);
        self
    }

    /// Makes the node one that takes updates of its own software: its root endpoint gets
    /// the OTA Software Update Requestor cluster and the device type of a requestor, and
    /// [`Running::self_update`] is what the product asks providers, fetches images and
    /// reports its state through. The engine installs nothing and asks nobody by itself.
    ///
    /// A node that is not told so is what it always was: it lists neither, stores nothing
    /// of it and runs none of it. One that was told so at its last start and is not at this
    /// one forgets the default providers its fabrics gave it.
    #[cfg(feature = "self-update")]
    #[must_use]
    pub fn taking_updates(mut self) -> Self {
        self.takes_updates = true;
        self
    }

    /// The running node as one that takes updates; `None` when no node runs or the node
    /// was not told to take updates. For a product whose role owns the node: see
    /// [`OwnUpdates`](crate::OwnUpdates).
    #[cfg(feature = "self-update")]
    #[must_use]
    pub fn own_updates(&self) -> Option<crate::OwnUpdates> {
        if !self.takes_updates {
            return None;
        }
        let shared = self.lock().shared.clone()?;
        shared.is_running().then(|| crate::OwnUpdates::new(shared))
    }

    /// Sets how long the node waits for a provider. For in-process tests.
    #[cfg(all(test, feature = "self-update", feature = "controller"))]
    #[must_use]
    pub(crate) fn with_update_patience(mut self, patience: crate::self_update::Patience) -> Self {
        self.update_patience = patience;
        self
    }

    /// Lets `judge` say whether the host has a network, in place of its interfaces. For
    /// in-process tests, whose host is on a network that they need.
    #[cfg(all(test, feature = "ble-advertise"))]
    pub(crate) fn with_host_network(mut self, judge: crate::hostnet::Judge) -> Self {
        self.host_network = Some(judge);
        self
    }

    /// Sets the times of the advertising job. For in-process tests, where a radio that is
    /// gone should not be waited for for ten seconds.
    #[cfg(all(test, feature = "ble-advertise"))]
    pub(crate) fn with_advertising_patience(
        mut self,
        patience: crate::advertise::Patience,
    ) -> Self {
        self.patience = patience;
        self
    }

    /// Sets how long a commissioning looks for its device over Bluetooth, and how long it
    /// connects to it again. For in-process tests, where a device that is not there should
    /// not take half a minute.
    #[cfg(all(test, feature = "ble-transport"))]
    pub(crate) fn with_bluetooth_times(
        mut self,
        times: crate::controller::bluetooth::BluetoothTimes,
    ) -> Self {
        self.bluetooth_times = times;
        self
    }

    /// Sets how long a device the controller updated may still say that it is. For
    /// in-process tests, which cannot wait for ten minutes.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn with_notice_grace(mut self, grace: std::time::Duration) -> Self {
        self.notice_grace = grace;
        self
    }

    /// Sets how often and for how long a commissioning comes back to a device that is busy.
    /// For in-process tests, where a device that stays busy should not take a minute.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn with_busy_retry(
        mut self,
        retry: crate::controller::commission::BusyRetry,
    ) -> Self {
        self.busy_retry = retry;
        self
    }

    /// Replaces the list of interfaces the node takes its addresses from. For in-process
    /// tests, which cannot change a real interface.
    #[cfg(test)]
    pub(crate) fn with_interfaces(mut self, interfaces: Interfaces) -> Self {
        self.interfaces = interfaces;
        self
    }

    /// Replaces the clock of the host, which the node takes its time from. For in-process
    /// tests, which move a clock of their own.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn with_host_clock(mut self, clock: ReadClock) -> Self {
        self.host_clock = clock;
        self
    }

    /// Makes the node a device that takes firmware updates, with what `script` says it does
    /// with one. For the in-process tests of the controller's updates.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn with_requestor(
        mut self,
        script: Arc<crate::controller::update_device::Script>,
    ) -> Self {
        self.requestor = Some(script);
        self
    }

    /// Lets the test keep the node's sockets from running empty.
    #[cfg(test)]
    pub(crate) fn with_floods(mut self, floods: crate::flood::Floods) -> Self {
        self.floods = Some(floods);
        self
    }

    /// The value a client would read for an attribute of the running node, from the engine
    /// thread's table; `None` when there is none or no node runs. For in-process tests.
    #[cfg(test)]
    pub(crate) fn read_attribute(
        &self,
        endpoint: matter_rs_engine::EndpointId,
        cluster: matter_rs_engine::ClusterId,
        attribute: matter_rs_engine::AttributeId,
    ) -> Option<matter_rs_engine::Value> {
        let shared = self.lock().shared.clone()?;
        let (reply, future) = Reply::new();
        shared
            .enqueue(Request::Read {
                endpoint,
                cluster,
                attribute,
                reply,
            })
            .ok()?;
        matter_rs_engine::testing::block_on(future)
            .and_then(Result::ok)
            .flatten()
    }

    /// The data version of a cluster of the running node, from the engine thread's table;
    /// `None` when there is none or no node runs. For in-process tests.
    #[cfg(test)]
    pub(crate) fn data_version(
        &self,
        endpoint: matter_rs_engine::EndpointId,
        cluster: matter_rs_engine::ClusterId,
    ) -> Option<u32> {
        let shared = self.lock().shared.clone()?;
        let (reply, future) = Reply::new();
        shared
            .enqueue(Request::DataVersion {
                endpoint,
                cluster,
                reply,
            })
            .ok()?;
        matter_rs_engine::testing::block_on(future)
            .and_then(Result::ok)
            .flatten()
    }

    /// Ends the running node the way a killed process ends: no shut-down event, no word to
    /// any peer. For the in-process tests of a restart after a crash.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn halt(&self) {
        let Some(shared) = self.lock().shared.clone() else {
            return;
        };
        let (reply, done) = Reply::new();
        if shared.enqueue(Request::Halt(reply)).is_ok() {
            let _ = matter_rs_engine::testing::block_on(done);
        }
    }

    /// The UDP port the running node listens on and announces over DNS-SD: the configured
    /// port, or the one the system assigned when the configuration asked for port 0. `None`
    /// when no node runs.
    #[must_use]
    pub fn local_port(&self) -> Option<u16> {
        let inner = self.lock();
        inner
            .shared
            .as_ref()
            .filter(|shared| shared.is_running())
            .and(inner.port)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_endpoints: Some(self.endpoint_capacity),
            max_fabrics: Some(OTHER_FABRICS),
            max_subscriptions: Some(DEFAULT_MAX_SUBSCRIPTIONS),
            enhanced_window: false,
            groups: GROUP_LIMITS,
        }
    }
}

impl Drop for RsMatterEngine {
    /// Stops a node that still runs and waits for the engine thread, so that its sockets are
    /// released with the engine.
    fn drop(&mut self) {
        let mut inner = self.lock();
        if let Some(shared) = inner.shared.take()
            && shared.is_running()
        {
            let (reply, _) = Reply::new();
            let _ = shared.enqueue(Request::Stop(reply));
        }
        if let Some(thread) = inner.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Engine for RsMatterEngine {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: NodeRole,
        storage: Arc<dyn Storage>,
    ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>> {
        Box::pin(async move {
            pairing::validate_identity(&identity)?;
            check_attestation(identity.vendor_id, identity.product_id, &attestation)?;
            if !network.ipv4 && !network.ipv6 {
                return Err(Error::InvalidIdentity {
                    reason: String::from("neither IPv4 nor IPv6 is enabled"),
                });
            }
            let (shared, started) = {
                let mut inner = self.lock();
                if let Some(shared) = &inner.shared
                    && shared.is_running()
                {
                    return Err(Error::AlreadyRunning);
                }
                if let Some(thread) = inner.thread.take() {
                    let _ = thread.join();
                }
                let shared = Arc::new(Shared::new());
                let (started, started_future) = Reply::new();
                let config = NodeConfig {
                    identity,
                    network,
                    attestation,
                    role,
                    storage,
                    response_timeout: self.response_timeout,
                    endpoint_capacity: self.endpoint_capacity,
                    interfaces: self.interfaces.clone(),
                    host_clock: Arc::clone(&self.host_clock),
                    #[cfg(test)]
                    floods: self.floods.clone(),
                    #[cfg(all(test, feature = "controller"))]
                    requestor: self.requestor.clone(),
                    #[cfg(feature = "controller")]
                    busy_retry: self.busy_retry,
                    #[cfg(feature = "controller")]
                    notice_grace: self.notice_grace,
                    #[cfg(feature = "ble-transport")]
                    radio: self.radio.clone(),
                    #[cfg(feature = "ble-transport")]
                    bluetooth_times: self.bluetooth_times,
                    #[cfg(feature = "ble-advertise")]
                    beacon: self.beacon.clone(),
                    #[cfg(feature = "ble-advertise")]
                    no_beacon: self.no_beacon,
                    #[cfg(feature = "ble-advertise")]
                    patience: self.patience,
                    #[cfg(feature = "host-wifi")]
                    host_wifi: self.host_wifi.clone(),
                    #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
                    host_network: self.host_network.clone(),
                    #[cfg(feature = "self-update")]
                    takes_updates: self.takes_updates,
                    #[cfg(feature = "self-update")]
                    update_patience: self.update_patience,
                };
                let thread_shared = Arc::clone(&shared);
                let thread = thread::Builder::new()
                    .name(String::from("matter-rs-engine"))
                    .stack_size(node::THREAD_STACK_SIZE)
                    .spawn(move || node::run_thread(config, thread_shared, started))
                    .map_err(|error| {
                        Error::Engine(format!("cannot spawn the engine thread: {error}"))
                    })?;
                inner.shared = Some(Arc::clone(&shared));
                inner.thread = Some(thread);
                inner.port = None;
                (shared, started_future)
            };
            match started.await {
                Some(Ok(port)) => {
                    self.lock().port = Some(port);
                    let running: Box<dyn Running> = Box::new(RunningNode {
                        #[cfg(feature = "self-update")]
                        self_update: self.takes_updates.then(|| crate::self_update::Handle {
                            shared: Arc::clone(&shared),
                        }),
                        shared,
                        capabilities: self.capabilities(),
                    });
                    Ok(running)
                }
                Some(Err(error)) => Err(error),
                None => Err(Error::Engine(String::from(
                    "the engine thread ended before the node started",
                ))),
            }
        })
    }

    fn capabilities(&self) -> Capabilities {
        Self::capabilities(self)
    }

    #[cfg(feature = "controller")]
    fn controller(&self) -> Option<&dyn ControllerEngine> {
        Some(self)
    }
}

#[cfg(feature = "controller")]
impl RsMatterEngine {
    fn controller_options(&self) -> ControllerOptions {
        ControllerOptions {
            max_subscriptions: self.controller_subscriptions,
        }
    }
}

#[cfg(feature = "controller")]
impl RsMatterEngine {
    /// Replaces what the running controller trusts when it attests devices: the roots a
    /// product fetched or read anew while the controller runs. A commissioning that is
    /// verifying an attestation at that moment finishes with the roots it started with; every
    /// later one is checked against `trust`. Subscriptions and sessions are not touched.
    ///
    /// This is a method of the rs-matter engine and not of the facade: the facade fixes the
    /// trust when the controller starts, and the service, which names this engine anyway,
    /// refreshes its roots daily.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node or no controller runs.
    pub fn set_attestation_trust(
        &self,
        trust: AttestationTrust,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let node = self
                .lock()
                .shared
                .clone()
                .filter(|shared| shared.is_running())
                .ok_or(Error::NotRunning)?;
            let (reply, done) = Reply::new();
            node.enqueue(Request::Controller(Command::SetTrust(trust, reply)))?;
            done.await.unwrap_or(Err(Error::NotRunning))
        })
    }
}

#[cfg(feature = "controller")]
impl ControllerEngine for RsMatterEngine {
    fn start_controller(
        &self,
        identity: ControllerIdentity,
        trust: AttestationTrust,
    ) -> BoxFuture<'_, Result<Box<dyn ControllerRunning>, Error>> {
        Box::pin(async move {
            let node = self
                .lock()
                .shared
                .clone()
                .filter(|shared| shared.is_running())
                .ok_or(Error::NotRunning)?;
            let shared = Arc::new(ControllerShared::new());
            let options = self.controller_options();
            let (reply, started) = Reply::new();
            node.enqueue(Request::Controller(Command::Start {
                identity,
                trust,
                shared: Arc::clone(&shared),
                options,
                reply,
            }))?;
            started.await.unwrap_or(Err(Error::NotRunning))?;
            let running: Box<dyn ControllerRunning> =
                Box::new(ControllerHandle::new(node, shared, options.capabilities()));
            Ok(running)
        })
    }

    fn controller_capabilities(&self) -> ControllerCapabilities {
        self.controller_options().capabilities()
    }
}

/// The running handle: every method queues a request for the engine thread.
struct RunningNode {
    shared: Arc<Shared>,
    capabilities: Capabilities,
    /// The node as one that takes updates, when it was started as one.
    #[cfg(feature = "self-update")]
    self_update: Option<crate::self_update::Handle>,
}

impl RunningNode {
    fn request<T>(
        &self,
        make: impl FnOnce(Reply<Result<T, Error>>) -> Request,
    ) -> BoxFuture<'_, Result<T, Error>>
    where
        T: Send + 'static,
    {
        let (reply, future) = Reply::new();
        let queued = self.shared.enqueue(make(reply));
        Box::pin(async move {
            queued?;
            future.await.unwrap_or(Err(Error::NotRunning))
        })
    }
}

impl Running for RunningNode {
    fn add_endpoint(&self, description: EndpointDescription) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::AddEndpoint(description, reply))
    }

    fn remove_endpoint(&self, endpoint: EndpointId) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::RemoveEndpoint(endpoint, reply))
    }

    fn endpoints_ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.request(Request::EndpointsReady)
    }

    fn set_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.set_attributes(vec![AttributeValue {
            endpoint,
            cluster,
            attribute,
            value,
        }])
    }

    fn set_attributes(&self, values: Vec<AttributeValue>) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::SetAttributes(values, reply))
    }

    fn emit_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::EmitEvent {
            endpoint,
            cluster,
            event,
            payload,
            reply,
        })
    }

    fn set_reachable(
        &self,
        endpoint: EndpointId,
        reachable: bool,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::SetReachable(endpoint, reachable, reply))
    }

    fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(ready(self.shared.respond(correlation, response)))
    }

    fn commissioning_state(&self) -> BoxFuture<'_, Result<CommissioningState, Error>> {
        self.request(Request::CommissioningState)
    }

    fn open_commissioning_window(
        &self,
        window: Window,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::OpenWindow(window, timeout, reply))
    }

    fn close_commissioning_window(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.request(Request::CloseWindow)
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>> {
        self.request(Request::Fabrics)
    }

    fn remove_fabric(&self, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.request(|reply| Request::RemoveFabric(fabric, reply))
    }

    fn pairing_info(&self) -> BoxFuture<'_, Result<PairingInfo, Error>> {
        self.request(Request::PairingInfo)
    }

    fn bluetooth_advertising(&self) -> BoxFuture<'_, Result<BluetoothAdvertising, Error>> {
        self.request(Request::BluetoothAdvertising)
    }

    fn host_wifi(&self) -> BoxFuture<'_, Result<matter_rs_engine::HostWifiState, Error>> {
        self.request(Request::HostWifi)
    }

    fn factory_reset(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.request(Request::FactoryReset)
    }

    #[cfg(feature = "self-update")]
    fn self_update(&self) -> Option<&dyn matter_rs_engine::SelfUpdate> {
        self.self_update
            .as_ref()
            .map(|handle| handle as &dyn matter_rs_engine::SelfUpdate)
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn next_event(&self) -> BoxFuture<'_, Result<Event, Error>> {
        Box::pin(poll_fn(move |cx| self.shared.poll_event(cx)))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.request(Request::Stop)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, UdpSocket};
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::testing::block_on;
    use matter_rs_engine::{
        Attestation, EndpointId, Engine, MemoryStorage, NetworkConfig, NodeIdentity, NodeRole,
        ProductId, Secret, VendorId,
    };

    use super::{DEFAULT_ENDPOINT_CAPACITY, DEFAULT_RESPONSE_TIMEOUT, RsMatterEngine};

    #[test]
    fn capabilities_report_the_compile_time_limits() {
        let engine = RsMatterEngine::new();
        let capabilities = engine.capabilities();
        assert_eq!(capabilities.max_endpoints, Some(DEFAULT_ENDPOINT_CAPACITY));
        // One place of the 16 is the controller's when it is built in.
        let fabrics = if cfg!(feature = "controller") { 15 } else { 16 };
        assert_eq!(capabilities.max_fabrics, Some(fabrics));
        assert_eq!(capabilities.max_subscriptions, Some(48));
        assert!(!capabilities.enhanced_window);
        assert_eq!(engine.response_timeout, DEFAULT_RESPONSE_TIMEOUT);

        let engine = RsMatterEngine::new()
            .with_endpoint_capacity(3)
            .with_response_timeout(Duration::from_millis(10));
        assert_eq!(engine.capabilities().max_endpoints, Some(3));
        assert_eq!(engine.response_timeout, Duration::from_millis(10));
    }

    /// With port 0 the node binds a port the system assigns, announces that port (the start
    /// fails when an announced service names another one) and reports it; the port is free
    /// again once the node stopped.
    #[test]
    fn port_zero_binds_announces_and_reports_the_assigned_port() {
        let engine = RsMatterEngine::new();
        assert_eq!(engine.local_port(), None, "no node runs yet");
        let network = NetworkConfig {
            interface: std::env::var("MATTER_RS_TEST_INTERFACE")
                .ok()
                .filter(|name| !name.is_empty()),
            ipv4: true,
            ipv6: false,
            port: 0,
        };
        let identity = NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: "matter-rs".into(),
            product_name: "Port test".into(),
            node_label: "Port test".into(),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: "0.0.0".into(),
            unique_id: "port-zero-test".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3841,
        };
        let node = block_on(Engine::start(
            &engine,
            identity,
            network,
            Attestation::Test,
            NodeRole::Bridge {
                aggregator: EndpointId::new(1),
            },
            Arc::new(MemoryStorage::new()),
        ))
        .expect("the node starts on port 0");

        let port = engine
            .local_port()
            .expect("a running node reports its port");
        assert_ne!(port, 0);
        let taken = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port));
        assert!(
            taken.is_err(),
            "port {port} is reported but not bound by the node"
        );

        block_on(node.stop()).expect("the node stops");
        assert_eq!(engine.local_port(), None, "a stopped node has no port");
    }

    #[test]
    fn engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RsMatterEngine>();
    }
}
