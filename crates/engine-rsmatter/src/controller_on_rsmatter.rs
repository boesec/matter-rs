//! The controller contract on rs-matter, in process: the engine-agnostic controller suite of
//! the facade run against a real controller, plus what only this engine can show.
//!
//! The devices are real Matter nodes too: every light is a node of this engine on a thread of
//! its own, with one on/off light endpoint behind its aggregator and a small product loop that
//! answers the commands. Controller and lights meet over the loopback of the test interface:
//! they find each other over DNS-SD on the shared mDNS port and talk over their own ephemeral
//! Matter ports. Nothing is simulated.

use std::cell::RefCell;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(feature = "groups")]
use matter_rs_engine::contract::controller::join_group_over_the_wire;
#[cfg(feature = "ble-transport")]
use matter_rs_engine::contract::controller::{BluetoothLight, BluetoothUnderTest, LightNetwork};
use matter_rs_engine::contract::controller::{
    ControllerFixture, ControllerUnderTest, DeviceUnderControl, NodeUnderController, OtherAdmin,
    UpdatableLight, UpdateBehaviour, UpdatesUnderTest,
};
use matter_rs_engine::contract::{block_on_within, clean_up_within, drop_within};
use matter_rs_engine::testing::{block_on, block_on_unbounded};
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttributeId, ClusterDescription,
    ClusterId, CommandId, CommandPath, CommissionableFilter, CommissioningState, CommissioningStep,
    ConcreteAttributePath, ControllerEngine, ControllerEvent, ControllerRunning, DeviceFirmware,
    DeviceType, DeviceTypeId, EndpointDescription, EndpointId, Engine, Error, Event, FabricIndex,
    MemoryStorage, NetworkConfig, NodeId, NodeIdentity, NodeRole, PairingTarget, ProductId,
    Response, Running, Secret, Status, StopReason, Storage, Value, VendorId, Window,
};
#[cfg(feature = "ble-transport")]
use matter_rs_engine::{NetworkCredentials, NetworkKind};

use crate::contract_on_rsmatter::{capture, install_fabric, line_with_a_secret};

use crate::addresses::Interfaces;
#[cfg(feature = "ble-transport")]
use crate::controller::bluetooth::BluetoothTimes;
use crate::engine::RsMatterEngine;
use crate::pairing::pairing_info_for;

pub(crate) const AGGREGATOR: EndpointId = EndpointId::new(1);
pub(crate) const LIGHT: EndpointId = EndpointId::new(2);
pub(crate) const ON_OFF: ClusterId = ClusterId::new(0x0006);
pub(crate) const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);
const TOGGLE: CommandId = CommandId::new(0x02);

/// The passcode of every test node; the test vector of the Matter specification.
pub(crate) const PASSCODE: u32 = 20_202_021;

/// A passcode that is not the one of [`identity_with`].
const WRONG_PASSCODE: u32 = 31_415_926;

/// How long starting or stopping a node may take.
const NODE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the same may take while a failed test is cleaned up: short, because an engine that
/// did not answer the test is likely to be slow here too, and nothing depends on it any more.
const CLEAN_UP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the fixtures wait for a node that stops.
fn stop_timeout() -> Duration {
    if thread::panicking() {
        CLEAN_UP_TIMEOUT
    } else {
        NODE_TIMEOUT
    }
}

/// An engine of a fixture. Dropping an engine waits until its node has stopped; while a test is
/// failing that wait is bounded, so that an engine that hangs does not hold up the others.
pub(crate) struct FixtureEngine(Option<RsMatterEngine>);

impl FixtureEngine {
    fn new(engine: RsMatterEngine) -> Self {
        Self(Some(engine))
    }
}

impl std::ops::Deref for FixtureEngine {
    type Target = RsMatterEngine;

    fn deref(&self) -> &RsMatterEngine {
        self.0.as_ref().expect("taken only when it is dropped")
    }
}

impl Drop for FixtureEngine {
    fn drop(&mut self) {
        drop_within(self.0.take(), CLEAN_UP_TIMEOUT);
    }
}

/// How many subscriptions the controller under test holds: few, so that the capacity case
/// stays within what one light grants one subscriber.
const SUBSCRIPTIONS: usize = 3;

/// The variable with the discriminators, separated by commas, a parent reserved for the
/// process it starts.
pub(crate) const HANDED_DISCRIMINATORS: &str = "MATTER_RS_TEST_DISCRIMINATORS";

/// A discriminator no other node of this test run has. The tests of this crate run several
/// commissionable nodes at once on one network; a device is found by its discriminator.
pub(crate) fn unique_discriminator() -> u16 {
    // A process a test starts for itself takes those its parent reserved for it: where its
    // own numbers would begin, the parent's other tests may well be.
    static HANDED: OnceLock<Mutex<Vec<u16>>> = OnceLock::new();
    let handed = HANDED.get_or_init(|| {
        let handed = std::env::var(HANDED_DISCRIMINATORS).unwrap_or_default();
        Mutex::new(
            handed
                .split(',')
                .filter_map(|number| number.parse().ok())
                .collect(),
        )
    });
    if let Some(discriminator) = lock(handed).pop() {
        return discriminator;
    }
    static NEXT: OnceLock<AtomicU16> = OnceLock::new();
    let next = NEXT.get_or_init(|| {
        // Processes that run at the same time start at different places.
        AtomicU16::new(u16::try_from(std::process::id() % 0x0E00).unwrap_or(0))
    });
    loop {
        let candidate = next.fetch_add(1, Ordering::Relaxed) % 0x0E00;
        // 3840 (0xF00) and above are left to the nodes with the well-known discriminator,
        // 0xE00 and above to the one light that is found by a manual pairing code.
        if candidate != 0 {
            return candidate;
        }
    }
}

pub(crate) fn identity(name: &str) -> NodeIdentity {
    identity_with(name, unique_discriminator())
}

fn identity_with(name: &str, discriminator: u16) -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: name.into(),
        node_label: name.into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: format!("{name}-{}-{discriminator}", std::process::id()),
        setup: Secret::new(PASSCODE).into(),
        discriminator,
    }
}

/// An ephemeral Matter port on the interface the environment names, or the engine's choice.
pub(crate) fn network() -> NetworkConfig {
    NetworkConfig {
        interface: std::env::var("MATTER_RS_TEST_INTERFACE")
            .ok()
            .filter(|name| !name.is_empty()),
        port: 0,
        ..NetworkConfig::default()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn light_endpoint(id: EndpointId, on: bool) -> EndpointDescription {
    EndpointDescription {
        id,
        device_types: vec![DeviceType {
            id: DeviceTypeId::new(0x0100),
            revision: 3,
        }],
        clusters: vec![ClusterDescription {
            id: ON_OFF,
            revision: 6,
            feature_map: 0,
            attributes: vec![ON_OFF_ATTRIBUTE],
            accepted_commands: vec![OFF, ON, TOGGLE],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        }],
        parent: Some(AGGREGATOR),
        initial_values: vec![(ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(on))],
        tags: vec![],
        groups: false,
    }
}

/// What a light is made of, shared with its product loop.
struct LightState {
    engine: FixtureEngine,
    identity: NodeIdentity,
    attestation: Attestation,
    storage: Arc<dyn Storage>,
    on: AtomicBool,
    /// The software version the light runs: that of its identity until an update is applied.
    software_version: AtomicU32,
    node: Mutex<Option<Arc<dyn Running>>>,
    /// The Matter port the light starts on: 0 for one the system picks.
    port: AtomicU16,
    /// Whether the light comes back on the port of its first start, as a service with a
    /// configured port does. Without it every start has a port of its own.
    keeps_port: bool,
    /// Whether the light's endpoint can be made a member of groups.
    in_groups: bool,
    /// The port the messages for groups are carried to, see [`GroupRelay`].
    #[cfg(feature = "groups")]
    relayed: Mutex<Option<u16>>,
}

impl LightState {
    /// The product loop of the light: answers commands until the node stops, refuses writes to
    /// the light and accepts those to an endpoint a test added.
    fn serve(&self, node: &dyn Running) {
        loop {
            match block_on_unbounded(node.next_event()) {
                Ok(Event::CommandInvoked {
                    correlation,
                    endpoint,
                    cluster,
                    command,
                    ..
                }) => {
                    let target = (endpoint == LIGHT && cluster == ON_OFF)
                        .then(|| match command {
                            OFF => Some(false),
                            ON => Some(true),
                            TOGGLE => Some(!self.on.load(Ordering::SeqCst)),
                            _ => None,
                        })
                        .flatten();
                    let response = match target {
                        Some(on) => {
                            self.on.store(on, Ordering::SeqCst);
                            let _ = block_on(node.set_attribute(
                                LIGHT,
                                ON_OFF,
                                ON_OFF_ATTRIBUTE,
                                Value::Bool(on),
                            ));
                            Response::success()
                        }
                        None => Response::status(Status::UnsupportedCommand),
                    };
                    let _ = block_on(node.respond(correlation, response));
                }
                Ok(Event::WriteRequested {
                    correlation,
                    endpoint,
                    ..
                }) => {
                    let status = if endpoint == LIGHT {
                        Status::UnsupportedWrite
                    } else {
                        Status::Success
                    };
                    let _ = block_on(node.respond(correlation, Response::status(status)));
                }
                Ok(Event::Stopped(_)) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }
}

/// A light: a node of this engine with one on/off light endpoint.
pub(crate) struct Light {
    state: Arc<LightState>,
    product: Mutex<Option<JoinHandle<()>>>,
}

impl Light {
    /// A light that is on the network, commissionable and on no fabric.
    pub(crate) fn new() -> Self {
        Self::with(identity("light"))
    }

    /// A light whose manual pairing code names no other node of this test run: a manual
    /// code carries only the upper four bits of the discriminator, and this light has those
    /// to itself. Only one such light exists at a time.
    fn found_by_manual_code() -> Self {
        let low = u16::try_from(std::process::id() % 0x100).unwrap_or(0);
        Self::with(identity_with("light", 0x0E00 + low))
    }

    fn with(identity: NodeIdentity) -> Self {
        Self::built(identity, Arc::new(MemoryStorage::new()), false)
    }

    /// A light on `storage` that keeps its Matter port over its restarts.
    pub(crate) fn on_one_port(storage: Arc<dyn Storage>) -> Self {
        Self::built(identity("light"), storage, true)
    }

    /// A light whose endpoint has the Groups cluster, so that it can be made a member of
    /// groups.
    #[cfg(feature = "groups")]
    pub(crate) fn in_groups() -> Self {
        Self::assembled(
            RsMatterEngine::new(),
            identity("light"),
            Attestation::Test,
            Arc::new(MemoryStorage::new()),
            false,
            true,
        )
    }

    /// A light that takes its addresses from `interfaces`.
    pub(crate) fn on_interfaces(interfaces: Interfaces) -> Self {
        Self::built_on(
            RsMatterEngine::new().with_interfaces(interfaces),
            identity("light"),
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    /// A light on a host with the clock `clock`.
    pub(crate) fn on_clock(clock: crate::clock::ReadClock) -> Self {
        Self::built_on(
            RsMatterEngine::new().with_host_clock(clock),
            identity("light"),
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    /// A light whose sockets never run empty while `floods` last.
    pub(crate) fn flooded(floods: crate::flood::Floods) -> Self {
        Self::built_on(
            RsMatterEngine::new().with_floods(floods),
            identity("light"),
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    /// A light that advertises over Bluetooth through `beacon` while its commissioning
    /// window is open.
    #[cfg(feature = "ble-advertise")]
    pub(crate) fn on_air(
        beacon: Arc<dyn crate::ble::Beacon>,
        patience: crate::advertise::Patience,
    ) -> Self {
        Self::built_on(
            RsMatterEngine::new()
                .with_beacon(beacon)
                .with_advertising_patience(patience)
                .with_host_network(crate::advertise_on_rsmatter::without_a_network()),
            identity("light"),
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    /// A light that takes firmware updates and does with them what `script` says.
    pub(crate) fn taking_updates(script: Arc<crate::controller::update_device::Script>) -> Self {
        Self::built_on(
            RsMatterEngine::new().with_requestor(script),
            identity("light"),
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    /// What the light says it is and runs.
    pub(crate) fn firmware(&self) -> DeviceFirmware {
        DeviceFirmware {
            vendor_id: self.state.identity.vendor_id,
            product_id: self.state.identity.product_id,
            software_version: self.state.software_version.load(Ordering::SeqCst),
        }
    }

    /// Starts the stopped light again as a device does that applied an image: with the
    /// software version `version`.
    pub(crate) fn start_with_version(&self, version: u32) {
        self.state.software_version.store(version, Ordering::SeqCst);
        self.start();
    }

    /// What the light is to a commissioner.
    #[cfg(feature = "ble-advertise")]
    pub(crate) fn identity(&self) -> &NodeIdentity {
        &self.state.identity
    }

    /// The running node of the light.
    #[cfg(feature = "ble-advertise")]
    pub(crate) fn running(&self) -> Arc<dyn Running> {
        lock(&self.state.node).clone().expect("the light runs")
    }

    fn built(identity: NodeIdentity, storage: Arc<dyn Storage>, keeps_port: bool) -> Self {
        Self::built_on(RsMatterEngine::new(), identity, storage, keeps_port)
    }

    fn built_on(
        engine: RsMatterEngine,
        identity: NodeIdentity,
        storage: Arc<dyn Storage>,
        keeps_port: bool,
    ) -> Self {
        Self::built_with(engine, identity, Attestation::Test, storage, keeps_port)
    }

    /// A light with an identity and attestation credentials of its own.
    pub(crate) fn attesting(identity: NodeIdentity, attestation: Attestation) -> Self {
        Self::built_with(
            RsMatterEngine::new(),
            identity,
            attestation,
            Arc::new(MemoryStorage::new()),
            false,
        )
    }

    fn built_with(
        engine: RsMatterEngine,
        identity: NodeIdentity,
        attestation: Attestation,
        storage: Arc<dyn Storage>,
        keeps_port: bool,
    ) -> Self {
        Self::assembled(engine, identity, attestation, storage, keeps_port, false)
    }

    fn assembled(
        engine: RsMatterEngine,
        identity: NodeIdentity,
        attestation: Attestation,
        storage: Arc<dyn Storage>,
        keeps_port: bool,
        in_groups: bool,
    ) -> Self {
        let light = Self {
            state: Arc::new(LightState {
                engine: FixtureEngine::new(engine),
                software_version: AtomicU32::new(identity.software_version),
                identity,
                attestation,
                storage,
                on: AtomicBool::new(false),
                node: Mutex::new(None),
                port: AtomicU16::new(0),
                keeps_port,
                in_groups,
                #[cfg(feature = "groups")]
                relayed: Mutex::new(None),
            }),
            product: Mutex::new(None),
        };
        light.start();
        light
    }

    /// Starts the light, which was stopped.
    pub(crate) fn start_again(&self) {
        self.start();
    }

    /// Starts the light, which was stopped; `add_others` adds its other endpoints before the
    /// product says that the endpoints are there.
    pub(crate) fn start_adding(&self, add_others: impl FnOnce(&dyn Running)) {
        self.try_start_adding(add_others).expect("the light starts");
    }

    /// Starts the light and gives the error of a start that fails.
    pub(crate) fn try_start_again(&self) -> Result<(), Error> {
        self.try_start()
    }

    fn start(&self) {
        self.try_start().expect("the light starts");
    }

    fn try_start(&self) -> Result<(), Error> {
        self.try_start_adding(|_| {})
    }

    fn try_start_adding(&self, add_others: impl FnOnce(&dyn Running)) -> Result<(), Error> {
        let state = &self.state;
        let software_version = state.software_version.load(Ordering::SeqCst);
        let node = block_on_within(
            state.engine.start(
                NodeIdentity {
                    software_version,
                    software_version_string: format!("0.0.{}", software_version - 1),
                    ..state.identity.clone()
                },
                NetworkConfig {
                    port: state.port.load(Ordering::SeqCst),
                    ..network()
                },
                state.attestation.clone(),
                NodeRole::Bridge {
                    aggregator: AGGREGATOR,
                },
                Arc::clone(&state.storage),
            ),
            NODE_TIMEOUT,
        )?;
        if state.keeps_port {
            let port = state
                .engine
                .local_port()
                .expect("a running light has a port");
            state.port.store(port, Ordering::SeqCst);
        }
        let node: Arc<dyn Running> = Arc::from(node);
        block_on(node.add_endpoint(EndpointDescription {
            groups: state.in_groups,
            ..light_endpoint(LIGHT, state.on.load(Ordering::SeqCst))
        }))
        .expect("the light endpoint is added");
        add_others(&*node);
        match block_on(node.endpoints_ready()) {
            // A test may have stopped the node while it added endpoints.
            Ok(()) | Err(Error::NotRunning) => {}
            Err(error) => return Err(error),
        }
        *lock(&state.node) = Some(Arc::clone(&node));
        let state = Arc::clone(state);
        let product = thread::Builder::new()
            .name(String::from("light"))
            .spawn(move || state.serve(&*node))
            .expect("the light's product thread starts");
        *lock(&self.product) = Some(product);
        Ok(())
    }

    /// Stops the light as a service stops on `SIGTERM`.
    pub(crate) fn stop_cleanly(&self) {
        self.stop();
    }

    /// Ends the light as a killed process ends: it tells nobody.
    pub(crate) fn kill(&self) {
        self.state.engine.halt();
        lock(&self.state.node).take();
        if let Some(product) = lock(&self.product).take() {
            let _ = product.join();
        }
    }

    /// The Matter port of the running light.
    pub(crate) fn port(&self) -> u16 {
        self.state
            .engine
            .local_port()
            .expect("a running light has a port")
    }

    /// The running node of the light.
    pub(crate) fn node(&self) -> Arc<dyn Running> {
        lock(&self.state.node).clone().expect("the light runs")
    }

    fn stop(&self) {
        if let Some(node) = lock(&self.state.node).take()
            && clean_up_within(node.stop(), stop_timeout()).is_none()
        {
            // The product thread waits for the stop event of a node that does not stop. It
            // is left behind and keeps the engine.
            return;
        }
        if let Some(product) = lock(&self.product).take() {
            let _ = product.join();
        }
    }

    /// The light's commissioning state: whether it is on a fabric, and whether its window is
    /// open.
    pub(crate) fn commissioning_state(&self) -> matter_rs_engine::CommissioningState {
        let node = lock(&self.state.node).clone().expect("the light runs");
        block_on_within(node.commissioning_state(), NODE_TIMEOUT).expect("the light answers")
    }

    /// The text of the light's QR code.
    pub(crate) fn qr_text(&self) -> Secret<String> {
        pairing_info_for(&self.state.identity)
            .expect("the light has a pairing code")
            .qr_text
    }
}

impl Drop for Light {
    fn drop(&mut self) {
        #[cfg(feature = "groups")]
        if let Some(port) = lock(&self.state.relayed).take() {
            GroupRelay::get().forget(port);
        }
        self.stop();
    }
}

/// Carries the messages for groups to the lights of this process.
///
/// A message for a group goes to a multicast address and always to port 5540. The lights of
/// the tests are many nodes on one host, each on a port of its own, so none of them listens
/// there, and no two sockets of them could. The relay is the one listener of the process on
/// port 5540: it joins the addresses of the groups the lights are made members of, on every
/// interface, and passes every datagram it receives on to the Matter port of every light
/// that was made a member of a group, unchanged. So what a controller sends is a real
/// multicast on the interface it chose, and what a light gets is that datagram; whether it
/// is meant for the light, the light has to find out itself, as on a network. What the
/// relay leaves out is the membership of the light's own socket, which the module
/// `multicast` has a test for.
#[cfg(feature = "groups")]
pub(crate) struct GroupRelay {
    socket: std::net::UdpSocket,
    /// The Matter ports of the lights that are members of a group.
    lights: Mutex<Vec<u16>>,
    /// The addresses that are joined.
    joined: Mutex<Vec<std::net::Ipv6Addr>>,
}

#[cfg(feature = "groups")]
impl GroupRelay {
    /// The relay of this process; it starts with the first light that joins a group.
    pub(crate) fn get() -> &'static Self {
        static RELAY: OnceLock<&'static GroupRelay> = OnceLock::new();
        RELAY.get_or_init(|| {
            let any = std::net::SocketAddrV6::new(
                std::net::Ipv6Addr::UNSPECIFIED,
                matter_rs_engine::MATTER_PORT,
                0,
                0,
            );
            let socket = std::net::UdpSocket::bind(any)
                .expect("port 5540 is free for the relay of the messages for groups");
            let relay: &'static GroupRelay = Box::leak(Box::new(GroupRelay {
                socket,
                lights: Mutex::new(Vec::new()),
                joined: Mutex::new(Vec::new()),
            }));
            thread::Builder::new()
                .name(String::from("group-relay"))
                .spawn(move || relay.run())
                .expect("the relay's thread starts");
            relay
        })
    }

    fn run(&self) {
        let mut buffer = [0_u8; 1600];
        loop {
            let Ok((length, _)) = self.socket.recv_from(&mut buffer) else {
                continue;
            };
            let lights = lock(&self.lights).clone();
            for port in lights {
                let light = std::net::SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, port, 0, 0);
                // A light that is gone gets nothing, like a device that is switched off.
                let _ = self.socket.send_to(&buffer[..length], light);
            }
        }
    }

    /// The multicast address of `group` in the fabric `fabric_id`, as the Matter
    /// specification makes it: `FF35:0040:FD`, the fabric id, `00`, the group id.
    pub(crate) fn address(fabric_id: u64, group: u16) -> std::net::Ipv6Addr {
        let mut octets = [0_u8; 16];
        octets[..5].copy_from_slice(&[0xFF, 0x35, 0x00, 0x40, 0xFD]);
        octets[5..13].copy_from_slice(&fabric_id.to_be_bytes());
        octets[14..].copy_from_slice(&group.to_be_bytes());
        std::net::Ipv6Addr::from(octets)
    }

    /// Carries what is sent to `group` of the fabric `fabric_id` to the light on `port`, and
    /// with it what is sent to every other group a light of this process is in.
    fn carry(&self, fabric_id: u64, group: u16, port: u16) {
        let address = Self::address(fabric_id, group);
        {
            let mut joined = lock(&self.joined);
            if !joined.contains(&address) {
                let interfaces =
                    crate::network::system_interfaces().expect("the interfaces are listed");
                let mut on_any = false;
                for interface in interfaces {
                    if !interface.loopback && !interface.ipv6.is_empty() {
                        on_any |= self
                            .socket
                            .join_multicast_v6(&address, interface.index)
                            .is_ok();
                    }
                }
                assert!(on_any, "no interface takes the group address {address}");
                joined.push(address);
            }
        }
        let mut lights = lock(&self.lights);
        if !lights.contains(&port) {
            lights.push(port);
        }
    }

    fn forget(&self, port: u16) {
        lock(&self.lights).retain(|light| *light != port);
    }
}

impl DeviceUnderControl for Light {
    fn pairing_target(&self) -> PairingTarget {
        PairingTarget::Code(self.qr_text())
    }

    fn discriminator(&self) -> u16 {
        self.state.identity.discriminator
    }

    fn attestation_findings(&self) -> Vec<AttestationFindingKind> {
        // The lights attest with rs-matter's test credentials, whose chain ends at the test
        // root of the Matter SDKs; the fixture trusts no root.
        vec![AttestationFindingKind::UnknownRoot]
    }

    fn endpoint(&self) -> EndpointId {
        LIGHT
    }

    fn on_off(&self) -> bool {
        self.state.on.load(Ordering::SeqCst)
    }

    fn set_on_off(&self, on: bool) {
        self.state.on.store(on, Ordering::SeqCst);
        if let Some(node) = lock(&self.state.node).clone() {
            block_on(node.set_attribute(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(on)))
                .expect("the light takes the value");
        }
    }

    fn disconnect(&self) {
        self.stop();
    }

    fn reconnect(&self) {
        self.start();
    }

    fn restart(&self) {
        self.stop();
        self.start();
    }

    #[cfg(feature = "groups")]
    fn join_group(
        &self,
        eut: &dyn ControllerUnderTest,
        controller: &dyn ControllerRunning,
        node: NodeId,
        group: matter_rs_engine::GroupId,
        key: &matter_rs_engine::GroupKey,
    ) {
        join_group_over_the_wire(eut.timeout(), controller, node, LIGHT, group, key);
        let fabric = block_on_within(controller.fabric(), NODE_TIMEOUT)
            .expect("the controller has a fabric")
            .fabric_id;
        let port = self.port();
        GroupRelay::get().carry(fabric, group.raw(), port);
        *lock(&self.state.relayed) = Some(port);
    }
}

/// The node the controller lives on.
pub(crate) struct ControllerNode {
    node: Box<dyn Running>,
    /// How the node is found and commissioned while its window is open.
    identity: NodeIdentity,
    /// The fabric id of the controller that lives on the node.
    controller_fabric: u64,
    /// The administrator that commissioned the node to take the controller's fabric off it.
    admin: RefCell<Option<SecondAdmin>>,
}

impl ControllerNode {
    /// The running node.
    pub(crate) fn running(&self) -> &dyn Running {
        &*self.node
    }

    /// The administrator of another fabric of the node; it commissions the node the first
    /// time it is asked for, through the window a node nobody commissioned has open.
    pub(crate) fn with_other_admin<R>(&self, act: impl FnOnce(&SecondAdmin) -> R) -> R {
        let mut admin = self.admin.borrow_mut();
        let admin = admin.get_or_insert_with(|| {
            let admin = SecondAdmin::new();
            let code = pairing_info_for(&self.identity)
                .expect("the node has a pairing code")
                .qr_text;
            admin
                .join(PairingTarget::Code(code))
                .expect("another administrator commissions the controller's node");
            admin
        });
        act(admin)
    }
}

impl NodeUnderController for ControllerNode {
    fn stop(&self) {
        // Stopping a node that stopped already is no failure of the fixture.
        let _ = block_on_within(self.node.stop(), NODE_TIMEOUT);
    }

    fn lose_controller_fabric(&self) {
        let fabric = self.controller_fabric;
        self.with_other_admin(|admin| admin.remove_fabric(fabric));
    }
}

/// One engine with the means to start its node, and lights on its network.
pub(crate) struct Fixture {
    pub(crate) engine: FixtureEngine,
    identity: NodeIdentity,
    /// What is in range of the engine's radio.
    #[cfg(feature = "ble-transport")]
    pub(crate) air: Arc<crate::ble_fake::Air>,
}

/// How long the controller of a fixture looks for a device over Bluetooth: long enough for
/// a lamp that is there, and short for a test that waits for one that is not. How long it
/// connects to one again is what the product has.
#[cfg(feature = "ble-transport")]
const BLUETOOTH_TIMES: BluetoothTimes = BluetoothTimes {
    scan: embassy_time::Duration::from_secs(3),
    link: embassy_time::Duration::from_secs(60),
};

impl Fixture {
    pub(crate) fn new() -> Self {
        Self::with(RsMatterEngine::new().with_controller_subscriptions(SUBSCRIPTIONS))
    }

    /// A fixture around `engine`, which gets a radio of its own where the engine has
    /// Bluetooth.
    fn with(engine: RsMatterEngine) -> Self {
        Self::named(engine, "controller")
    }

    /// As [`Fixture::with`], for a node called `name`.
    pub(crate) fn named(engine: RsMatterEngine, name: &str) -> Self {
        #[cfg(feature = "ble-transport")]
        let air = crate::ble_fake::Air::new();
        #[cfg(feature = "ble-transport")]
        let engine = engine
            .with_radio(crate::ble_fake::FakeRadio::new(Arc::clone(&air)))
            .with_bluetooth_times(BLUETOOTH_TIMES);
        Self {
            engine: FixtureEngine::new(engine),
            identity: identity(name),
            #[cfg(feature = "ble-transport")]
            air,
        }
    }

    /// A fixture whose engine has `radio` and not the fake one; nothing is in the range of
    /// its `air`, which is only the world a device joins.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    pub(crate) fn on_radio(radio: Arc<dyn crate::ble::Radio>) -> Self {
        let engine = RsMatterEngine::new()
            .with_controller_subscriptions(SUBSCRIPTIONS)
            .with_radio(radio);
        Self {
            engine: FixtureEngine::new(engine),
            identity: identity("controller"),
            air: crate::ble_fake::Air::new(),
        }
    }

    /// A fixture around `engine` as it is, with the radio and the beacon it was given.
    #[cfg(all(feature = "ble", feature = "ble-advertise", target_os = "linux"))]
    pub(crate) fn around(engine: RsMatterEngine) -> Self {
        Self {
            engine: FixtureEngine::new(engine.with_controller_subscriptions(SUBSCRIPTIONS)),
            identity: identity("controller"),
            air: crate::ble_fake::Air::new(),
        }
    }

    /// A fixture whose controller holds up to `subscriptions` subscriptions.
    pub(crate) fn holding(subscriptions: usize) -> Self {
        Self::with(RsMatterEngine::new().with_controller_subscriptions(subscriptions))
    }

    /// A fixture whose controller lets a device it updated say so for `grace`.
    pub(crate) fn waiting_for_notices(grace: Duration) -> Self {
        Self::with(
            RsMatterEngine::new()
                .with_controller_subscriptions(SUBSCRIPTIONS)
                .with_notice_grace(grace),
        )
    }

    /// A fixture whose controller comes back to a busy device as `retry` says.
    pub(crate) fn coming_back(retry: crate::controller::commission::BusyRetry) -> Self {
        Self::with(RsMatterEngine::new().with_busy_retry(retry))
    }

    /// A fixture whose controller connects over Bluetooth for `time` to a device whose link
    /// keeps dropping.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn connecting_for(time: embassy_time::Duration) -> Self {
        let mut fixture = Self::new();
        let engine = fixture.engine.0.take().expect("an engine");
        fixture.engine = FixtureEngine::new(engine.with_bluetooth_times(BluetoothTimes {
            link: time,
            ..BLUETOOTH_TIMES
        }));
        fixture
    }

    /// A fixture whose node takes its addresses from `interfaces`.
    pub(crate) fn on_interfaces(interfaces: Interfaces) -> Self {
        Self::with(RsMatterEngine::new().with_interfaces(interfaces))
    }

    /// Starts the engine's node as [`Fixture::start`] does, with the means to have another
    /// administrator remove the controller's fabric from it.
    pub(crate) fn node(&self, storage: Arc<dyn Storage>) -> ControllerNode {
        ControllerNode {
            node: self.start(storage),
            identity: self.identity.clone(),
            controller_fabric: ControllerFixture::identity(self).fabric_id,
            admin: RefCell::new(None),
        }
    }

    /// Starts the engine's node as a bridge without endpoints.
    pub(crate) fn start(&self, storage: Arc<dyn Storage>) -> Box<dyn Running> {
        block_on_within(
            self.engine.start(
                self.identity.clone(),
                network(),
                Attestation::Test,
                NodeRole::Bridge {
                    aggregator: AGGREGATOR,
                },
                storage,
            ),
            NODE_TIMEOUT,
        )
        .expect("the controller's node starts")
    }
}

impl ControllerFixture for Fixture {
    fn engine(&self) -> &dyn ControllerEngine {
        self.engine
            .controller()
            .expect("the engine has a controller")
    }

    fn start_node(&self, storage: Arc<dyn Storage>) -> Box<dyn NodeUnderController> {
        Box::new(self.node(storage))
    }

    fn light(&self) -> Box<dyn DeviceUnderControl> {
        Box::new(Light::new())
    }

    #[cfg(feature = "groups")]
    fn group_light(&self) -> Box<dyn DeviceUnderControl> {
        Box::new(Light::in_groups())
    }

    /// Multicasts are sent, and port 5540 is taken for the relay, only in the network of
    /// its own that `scripts/own-network.sh` gives a test binary: on the network of a host
    /// the port may be in use, and nothing of a test belongs on a network others are on.
    #[cfg(feature = "groups")]
    fn carries_group_messages(&self) -> bool {
        const TEST_NETWORK: std::net::Ipv6Addr =
            std::net::Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 1);
        crate::network::system_interfaces().is_ok_and(|interfaces| {
            interfaces
                .iter()
                .any(|interface| interface.ipv6.contains(&TEST_NETWORK))
        })
    }

    fn other_admin(&self) -> Box<dyn OtherAdmin> {
        Box::new(SecondAdmin::new())
    }

    #[cfg(feature = "ble-transport")]
    fn bluetooth(&self) -> Option<Box<dyn BluetoothUnderTest + '_>> {
        Some(Box::new(FakeBluetooth { air: &self.air }))
    }

    fn updates(&self) -> Option<Box<dyn UpdatesUnderTest + '_>> {
        Some(Box::new(UpdatingLights))
    }
}

/// The lights of a fixture that take firmware updates.
struct UpdatingLights;

impl UpdatesUnderTest for UpdatingLights {
    fn light(&self, behaviour: UpdateBehaviour) -> Box<dyn UpdatableLight> {
        Box::new(UpdatingLight::new(behaviour))
    }
}

/// A light that takes firmware updates with rs-matter's OTA requestor, and its firmware: the
/// part of a device that restarts it once an image is applied.
pub(crate) struct UpdatingLight {
    light: Arc<Light>,
    script: Arc<crate::controller::update_device::Script>,
    gone: Arc<AtomicBool>,
    firmware: Option<JoinHandle<()>>,
}

impl UpdatingLight {
    pub(crate) fn new(behaviour: UpdateBehaviour) -> Self {
        use crate::controller::update_device::{Restart, Script};

        let script = Script::new(behaviour);
        let light = Arc::new(Light::taking_updates(Arc::clone(&script)));
        let gone = Arc::new(AtomicBool::new(false));
        let firmware = {
            let (light, script, gone) =
                (Arc::clone(&light), Arc::clone(&script), Arc::clone(&gone));
            thread::Builder::new()
                .name(String::from("firmware"))
                .spawn(move || {
                    while !gone.load(Ordering::SeqCst) {
                        let Some(restart) = script.next_restart(Duration::from_millis(50)) else {
                            continue;
                        };
                        light.stop_cleanly();
                        match restart {
                            Restart::With(version) => light.start_with_version(version),
                            Restart::Same => light.start_again(),
                            Restart::Never => {}
                        }
                    }
                })
                .expect("the light's firmware thread starts")
        };
        Self {
            light,
            script,
            gone,
            firmware: Some(firmware),
        }
    }

    /// The light itself.
    pub(crate) fn light(&self) -> &Light {
        &self.light
    }

    /// How many bytes of an image the light fetched in all.
    pub(crate) fn fetched(&self) -> u64 {
        self.script.fetched()
    }

    /// Makes the light say that it is updated only when it is let
    /// ([`say_updated`](Self::say_updated)), as a device does that watches its new version
    /// first.
    pub(crate) fn hold_notice(&self) {
        self.script.hold_notice();
    }

    /// Lets the light say that it is updated, once; whether the controller's node took it.
    pub(crate) fn say_updated(&self) -> bool {
        self.script.say_updated(NODE_TIMEOUT)
    }

    /// The light asks the controller's node for an update: what it is told.
    pub(crate) fn question(&self) -> crate::controller::update_device::Answer {
        self.script.question(NODE_TIMEOUT)
    }
}

impl Drop for UpdatingLight {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::SeqCst);
        if let Some(firmware) = self.firmware.take() {
            let _ = firmware.join();
        }
    }
}

impl UpdatableLight for UpdatingLight {
    fn device(&self) -> &dyn DeviceUnderControl {
        &*self.light
    }

    fn firmware(&self) -> DeviceFirmware {
        self.light.firmware()
    }

    fn asks_for_update(&self) -> Option<u32> {
        self.script.ask(NODE_TIMEOUT)
    }
}

/// The Bluetooth of a fixture: the fake radio of its engine and the lamps in its range.
#[cfg(feature = "ble-transport")]
struct FakeBluetooth<'a> {
    air: &'a Arc<crate::ble_fake::Air>,
}

#[cfg(feature = "ble-transport")]
impl BluetoothUnderTest for FakeBluetooth<'_> {
    fn light(&self, network: LightNetwork) -> Box<dyn BluetoothLight> {
        Box::new(crate::ble_fake::BluetoothLamp::new(
            self.air,
            crate::ble_fake::LampKind {
                network,
                drops_link: false,
                slow: false,
            },
        ))
    }

    fn slow_light(&self, network: LightNetwork) -> Box<dyn BluetoothLight> {
        Box::new(crate::ble_fake::BluetoothLamp::new(
            self.air,
            crate::ble_fake::LampKind {
                network,
                drops_link: false,
                slow: true,
            },
        ))
    }

    fn network(&self, kind: NetworkKind) -> NetworkCredentials {
        self.air.credentials(kind)
    }

    fn refused_network(&self, kind: NetworkKind) -> NetworkCredentials {
        self.air.wrong_credentials(kind)
    }

    fn unplug(&self) {
        self.air.unplug();
    }

    fn plug(&self) {
        self.air.plug();
    }

    fn is_idle(&self) -> bool {
        self.air.is_idle()
    }
}

/// Another administrator: a second node of this engine with a controller and a fabric of its
/// own, on the same network as the fixture's. Nothing is simulated here either.
pub(crate) struct SecondAdmin {
    /// Kept for as long as its node runs: an engine that is dropped stops its node.
    _engine: Fixture,
    node: Box<dyn Running>,
    controller: Box<dyn ControllerRunning>,
}

impl SecondAdmin {
    const VENDOR: VendorId = VendorId::new(0xFFF2);
    const FABRIC: u64 = 0x0B;
    /// The node id it gives the device it joins.
    pub(crate) const NODE: NodeId = NodeId::new(0x21);
    /// How long one of its requests may take; a device that dropped its fabric is only known
    /// to be gone after the retransmissions and one more attempt to reach it.
    pub(crate) const TIMEOUT: Duration = Duration::from_secs(120);

    pub(crate) fn new() -> Self {
        Self::with(Fixture::named(RsMatterEngine::new(), "other-admin"))
    }

    fn with(fixture: Fixture) -> Self {
        let node = fixture.start(Arc::new(MemoryStorage::new()));
        let controller = block_on_within(
            ControllerFixture::engine(&fixture).start_controller(
                matter_rs_engine::ControllerIdentity {
                    fabric_id: Self::FABRIC,
                    node_id: NodeId::new(0x0002_B669),
                    vendor_id: Self::VENDOR,
                    fabric_label: String::from("other"),
                },
                fixture.trust(),
            ),
            NODE_TIMEOUT,
        )
        .expect("the other administrator's controller starts");
        Self {
            _engine: fixture,
            node,
            controller,
        }
    }
}

impl SecondAdmin {
    /// Its controller, for what the suite's hand on it does not cover.
    pub(crate) fn controller(&self) -> &dyn ControllerRunning {
        &*self.controller
    }

    /// Removes the fabric with the id `fabric_id` from the device it joined, as any
    /// administrator of a device may remove any fabric of it but, with this command, its own.
    pub(crate) fn remove_fabric(&self, fabric_id: u64) {
        let fabrics = block_on_within(self.controller.fabrics(Self::NODE), Self::TIMEOUT)
            .expect("the other administrator lists the fabrics of the device");
        let fabric = fabrics
            .iter()
            .find(|fabric| !fabric.ours && fabric.fabric_id == Some(fabric_id))
            .unwrap_or_else(|| panic!("the device has no fabric {fabric_id:#x}: {fabrics:?}"));
        block_on_within(
            self.controller.remove_fabric(Self::NODE, fabric.index),
            Self::TIMEOUT,
        )
        .expect("the other administrator removes the fabric");
    }
}

impl Drop for SecondAdmin {
    fn drop(&mut self) {
        let _ = clean_up_within(self.controller.stop(), stop_timeout());
        let _ = clean_up_within(self.node.stop(), stop_timeout());
    }
}

impl OtherAdmin for SecondAdmin {
    fn vendor_id(&self) -> VendorId {
        Self::VENDOR
    }

    fn fabric_id(&self) -> u64 {
        Self::FABRIC
    }

    fn join(&self, target: PairingTarget) -> Result<(), String> {
        block_on_within(
            self.controller.commission(
                target,
                Self::NODE,
                AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
            ),
            Self::TIMEOUT,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn open_window(&self) -> PairingTarget {
        let window = block_on_within(
            self.controller
                .open_commissioning_window(Self::NODE, matter_rs_engine::MIN_WINDOW_TIMEOUT),
            Self::TIMEOUT,
        )
        .expect("the other administrator opens a window");
        // The QR text carries the whole discriminator, which names the device among the
        // commissionable nodes of the test run.
        PairingTarget::Code(window.qr_text)
    }

    fn set_fabric_label(&self, label: &str) -> bool {
        block_on_within(
            self.controller
                .update_fabric_label(Self::NODE, String::from(label)),
            Self::TIMEOUT,
        )
        .is_ok()
    }

    fn set_on_off(&self, endpoint: EndpointId, on: bool) -> bool {
        let command = if on { ON } else { OFF };
        block_on_within(
            self.controller.invoke(
                Self::NODE,
                CommandPath::new(endpoint, ON_OFF, command),
                Value::Null,
                None,
            ),
            Self::TIMEOUT,
        )
        .is_ok_and(|result| result.is_success())
    }
}

/// The rs-matter engine as the controller suite sees it.
struct RsMatterController;

impl ControllerUnderTest for RsMatterController {
    fn fixture(&self) -> Box<dyn ControllerFixture> {
        // Kept for the failure message of a case that does not end.
        capture();
        Box::new(Fixture::new())
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }

    fn case_limit(&self) -> Duration {
        Duration::from_secs(300)
    }

    fn diagnostics(&self) -> String {
        format!(
            "the latest log lines of the process:\n{}",
            capture().recent()
        )
    }
}

matter_rs_engine::controller_contract_tests!(RsMatterController);

/// A started node with its controller.
pub(crate) fn started(
    fixture: &Fixture,
    storage: Arc<dyn Storage>,
) -> (Box<dyn Running>, Box<dyn ControllerRunning>) {
    let node = fixture.start(storage);
    let controller = block_on_within(
        ControllerFixture::engine(fixture).start_controller(fixture.identity(), fixture.trust()),
        NODE_TIMEOUT,
    )
    .expect("the controller starts");
    (node, controller)
}

pub(crate) fn stop(node: &dyn Running) {
    block_on_within(node.stop(), NODE_TIMEOUT).expect("the node stops");
}

/// Whether the node has an event for the product right now.
fn has_event(node: &dyn Running) -> bool {
    let mut event = node.next_event();
    let mut context = Context::from_waker(Waker::noop());
    event.as_mut().poll(&mut context).is_ready()
}

const UNCOMMISSIONED: CommissioningState = CommissioningState {
    commissioned: false,
    window: Some(Window::Basic),
};

/// A test that fails while its engines have stopped answering fails with its own reason, and the
/// other tests go on: neither its light nor its other administrator nor its node panics a second
/// time or waits for ever.
#[test]
fn a_failed_test_with_engines_that_hang_ends_with_its_reason() {
    // Read by the engines every few milliseconds, on the thread of their nodes.
    let hanging = Arc::new(Mutex::new(()));
    let interfaces = || {
        let hanging = Arc::clone(&hanging);
        let real = Interfaces::default().source;
        Interfaces {
            source: Arc::new(move || {
                drop(lock(&hanging));
                real()
            }),
            interval: Duration::from_millis(5),
            ..Interfaces::default()
        }
    };
    let held = Mutex::new(None);
    let started = std::time::Instant::now();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let fixture = Fixture::on_interfaces(interfaces());
        let node = fixture.start(Arc::new(MemoryStorage::new()));
        let _admin = SecondAdmin::with(Fixture::on_interfaces(interfaces()));
        let _light = Light::on_interfaces(interfaces());
        *lock(&held) = Some(lock(&hanging));
        block_on_within(node.next_event(), Duration::from_millis(500))
            .expect("an engine that hangs reports nothing");
    }))
    .expect_err("the engine does not answer");
    assert_eq!(
        panic.downcast_ref::<String>().map(String::as_str),
        Some("the engine did not answer within 500ms")
    );
    // The light, both of the other administrator, its engine and the fixture's.
    assert!(started.elapsed() >= CLEAN_UP_TIMEOUT * 5, "they did hang");
    // The engines that were left behind end now.
    drop(held);
}

/// A fresh controller creates its fabric once: the same fabric is there after a restart of
/// the node and for another engine on the same state directory, the root key is written once,
/// and everything the controller keeps is readable by the owner only.
#[cfg(unix)]
#[test]
fn the_fabric_is_created_once_and_its_keys_are_private() {
    use std::os::unix::fs::PermissionsExt as _;

    use matter_rs_engine::DirectoryStorage;

    let directory = std::env::temp_dir().join(format!(
        "matter-rs-engine-rsmatter-{}-controller-state",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    let storage: Arc<dyn Storage> = Arc::new(DirectoryStorage::open(&directory).unwrap());
    let controller_files = || -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with("engine%2Fcontroller%2F").then(|| {
                    let mode = entry.metadata().unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o600, "{name}: mode {mode:o}");
                    (name, std::fs::read(entry.path()).unwrap())
                })
            })
            .collect();
        files.sort();
        files
    };

    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let created = block_on(controller.fabric()).unwrap();
    assert_eq!(created.fabric_id, fixture.identity().fabric_id);
    assert_eq!(created.node_id, fixture.identity().node_id);
    stop(&*node);
    let files = controller_files();
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "engine%2Fcontroller%2Fca%2Fintermediate-key",
            "engine%2Fcontroller%2Fca%2Fipk",
            "engine%2Fcontroller%2Fca%2Froot-key",
            "engine%2Fcontroller%2Ffabric",
        ]
    );
    let mode = std::fs::metadata(&directory).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "directory mode {mode:o}");

    // The same engine once more, and another engine as after a restart of the process.
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    assert_eq!(block_on(controller.fabric()).unwrap(), created);
    stop(&*node);
    let other = Fixture::new();
    let (node, controller) = started(&other, Arc::clone(&storage));
    assert_eq!(block_on(controller.fabric()).unwrap(), created);
    stop(&*node);
    assert_eq!(
        controller_files(),
        files,
        "nothing was created a second time"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// What the product sees of the node's commissioning is what others did to the node: the
/// controller's fabric is no fabric of that view, started or not, before and after a restart.
#[test]
fn the_node_view_ignores_the_controller_fabric() {
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let node = fixture.start(Arc::clone(&storage));
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        UNCOMMISSIONED
    );
    assert_eq!(node.capabilities().max_fabrics, Some(15));

    let controller = block_on(
        ControllerFixture::engine(&fixture).start_controller(fixture.identity(), fixture.trust()),
    )
    .expect("the controller starts");
    // The request after the start is answered after the start was reported, if it was.
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        UNCOMMISSIONED
    );
    assert_eq!(block_on(node.fabrics()).unwrap(), Vec::new());
    assert!(!has_event(&*node), "the node reported the controller");
    for index in 1..=u8::MAX {
        let index = FabricIndex::new(index);
        assert_eq!(
            block_on(node.remove_fabric(index)),
            Err(Error::UnknownFabric(index))
        );
    }
    block_on(controller.fabric()).expect("the controller's fabric is still there");
    stop(&*node);

    // The node knows its controller's fabric from its storage, before any controller starts:
    // it is uncommissioned and opens its window.
    let node = fixture.start(Arc::clone(&storage));
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        UNCOMMISSIONED
    );
    assert_eq!(block_on(node.fabrics()).unwrap(), Vec::new());
    assert!(!has_event(&*node));
    stop(&*node);
}

/// A node somebody else commissioned shows that fabric alone, and when the product removes
/// it the node is uncommissioned and opens its window again, although the controller's fabric
/// is still in the fabric table.
#[test]
fn the_last_other_fabric_reopens_the_window() {
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let index = FabricIndex::new(install_fabric(&storage, 0x1234, 0x5678));
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let commissioned = CommissioningState {
        commissioned: true,
        window: None,
    };
    assert_eq!(block_on(node.commissioning_state()).unwrap(), commissioned);
    let fabrics = block_on(node.fabrics()).unwrap();
    assert_eq!(fabrics.len(), 1);
    assert_eq!(fabrics[0].index, index);
    assert!(!has_event(&*node));

    block_on(node.remove_fabric(index)).unwrap();
    assert_eq!(
        block_on_within(node.next_event(), NODE_TIMEOUT),
        Ok(Event::FabricRemoved(index))
    );
    assert_eq!(
        block_on_within(node.next_event(), NODE_TIMEOUT),
        Ok(Event::CommissioningChanged(UNCOMMISSIONED))
    );
    assert_eq!(block_on(node.fabrics()).unwrap(), Vec::new());
    block_on(controller.fabric()).expect("the controller's fabric is still there");
    stop(&*node);
}

/// A factory reset removes everything the engine keeps, the controller included: the running
/// controller ends with a stop event, its fabric and its certificate authority are gone from
/// the storage, and a controller started afterwards is a new fabric.
#[test]
fn a_factory_reset_ends_the_controller_and_removes_its_fabric() {
    let fixture = Fixture::new();
    let memory = Arc::new(MemoryStorage::new());
    let storage: Arc<dyn Storage> = memory.clone();
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let fabric = block_on(controller.fabric()).unwrap();
    assert!(
        memory
            .keys()
            .iter()
            .any(|key| key.starts_with("engine/controller/")),
        "the controller keeps its fabric in the storage"
    );

    block_on_within(node.factory_reset(), NODE_TIMEOUT).unwrap();
    assert_eq!(
        block_on_within(controller.next_event(), NODE_TIMEOUT),
        Ok(ControllerEvent::Stopped(StopReason::Requested))
    );
    assert_eq!(block_on(controller.fabric()), Err(Error::NotRunning));
    assert_eq!(memory.keys(), Vec::<String>::new());
    assert_eq!(block_on(node.fabrics()).unwrap(), Vec::new());
    assert!(!block_on(node.commissioning_state()).unwrap().commissioned);

    let controller = block_on_within(
        ControllerFixture::engine(&fixture).start_controller(fixture.identity(), fixture.trust()),
        NODE_TIMEOUT,
    )
    .expect("a controller starts after the reset");
    let fresh = block_on(controller.fabric()).unwrap();
    assert_eq!(fresh.fabric_id, fabric.fabric_id);
    assert_ne!(
        fresh.root_public_key, fabric.root_public_key,
        "the certificate authority is a new one"
    );
    stop(&*node);
}

/// A node with an open commissioning window hears its own announcement. The controller on it
/// does not take the node for a device: it is in no discovery, while a light is.
#[test]
fn the_controller_does_not_discover_its_own_node() {
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    assert_eq!(
        block_on(node.commissioning_state()).unwrap(),
        UNCOMMISSIONED
    );
    let light = Light::new();
    let found = block_on_within(
        controller.discover(CommissionableFilter::default(), Duration::from_secs(3)),
        COMMISSION_TIMEOUT,
    )
    .unwrap();
    let discriminators: Vec<u16> = found.iter().map(|device| device.discriminator).collect();
    assert!(
        discriminators.contains(&light.discriminator()),
        "the light is found: {discriminators:?}"
    );
    assert!(
        !discriminators.contains(&fixture.identity.discriminator),
        "the node found itself: {discriminators:?}"
    );
    stop(&*node);
}

/// Two devices may have the same discriminator: it has 12 bits, and for a commissioning window
/// it is drawn at random. The one that is found first refuses the passcode of the other one.
/// The commissioning goes on to the device the pairing code belongs to, also when that one
/// only appears after the refusal, and leaves the first one as it was.
#[test]
fn a_device_is_commissioned_behind_another_one_with_its_discriminator() {
    const NODE: NodeId = NodeId::new(0x26);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let namesake = Light::new();
    let identity = NodeIdentity {
        unique_id: format!("behind-a-namesake-{}", std::process::id()),
        setup: Secret::new(WRONG_PASSCODE).into(),
        ..identity_with("light", namesake.discriminator())
    };
    let target = PairingTarget::Code(
        pairing_info_for(&identity)
            .expect("the light has a pairing code")
            .qr_text,
    );

    let light = thread::scope(|scope| {
        let commissioning = scope.spawn(|| {
            block_on_within(
                controller.commission(target, NODE, accepting()),
                COMMISSION_TIMEOUT,
            )
        });
        // The light comes when the controller has found its namesake and turned to it, so
        // that the namesake is always the first one.
        loop {
            let event = block_on_within(controller.next_event(), COMMISSION_TIMEOUT)
                .expect("the commissioning reports its steps");
            if matches!(
                event,
                ControllerEvent::CommissioningStep {
                    step: CommissioningStep::EstablishingPase,
                    ..
                }
            ) {
                break;
            }
        }
        let light = Light::with(identity);
        commissioning
            .join()
            .expect("the commissioning ends")
            .expect("the light is commissioned");
        light
    });

    assert!(light.commissioning_state().commissioned);
    assert_eq!(namesake.commissioning_state(), UNCOMMISSIONED);
    stop(&*node);
}

pub(crate) fn accepting() -> AttestationPolicy {
    AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot])
}

/// How long a commissioning or a request to a device may take.
pub(crate) const COMMISSION_TIMEOUT: Duration = Duration::from_secs(120);

/// The default policy refuses a device whose root the controller does not trust: the
/// refusal names `unknown-root`, the finding is reported before, and the device is
/// commissionable again at once, without waiting for a fail-safe to expire.
#[test]
fn the_strict_policy_refuses_and_leaves_the_device_commissionable() {
    const NODE: NodeId = NodeId::new(0x22);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();

    let refused = block_on_within(
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
        COMMISSION_TIMEOUT,
    );
    assert_eq!(
        refused,
        Err(Error::AttestationRejected {
            node: NODE,
            findings: vec![AttestationFindingKind::UnknownRoot],
        })
    );
    // Every event of the refused commissioning is queued when its answer is there.
    let mut events = Vec::new();
    while let Some(event) = pending_event(&*controller) {
        events.push(event);
    }
    assert!(
        events.iter().any(|event| matches!(event,
            ControllerEvent::AttestationFindings { node, findings }
                if *node == NODE
                    && findings.len() == 1
                    && findings[0].kind == AttestationFindingKind::UnknownRoot)),
        "the finding is reported: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(event,
            ControllerEvent::CommissioningStep { step, .. }
                if *step > CommissioningStep::VerifyingAttestation)),
        "nothing was installed on the device: {events:?}"
    );
    assert_eq!(light.commissioning_state(), UNCOMMISSIONED);

    // No fail-safe is left to expire: the very next attempt gets through.
    let commissioned = block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissionable at once");
    assert_eq!(commissioned.node, NODE);
    assert_eq!(commissioned.vendor_id, Some(VendorId::new(0xFFF1)));
    assert_eq!(commissioned.product_id, Some(ProductId::new(0x8001)));
    assert_eq!(
        commissioned
            .findings
            .iter()
            .map(|finding| finding.kind)
            .collect::<Vec<_>>(),
        [AttestationFindingKind::UnknownRoot]
    );
    assert!(light.commissioning_state().commissioned);
    stop(&*node);
}

/// The event the controller has for the product right now, if it has one.
fn pending_event(controller: &dyn ControllerRunning) -> Option<ControllerEvent> {
    let mut event = controller.next_event();
    let mut context = Context::from_waker(Waker::noop());
    match event.as_mut().poll(&mut context) {
        Poll::Ready(Ok(event)) => Some(event),
        _ => None,
    }
}

/// Set in the process that runs one test of the log.
const ALONE: &str = "MATTER_RS_LOG_CASE";

/// Runs `case`, the test called `name` (with its module), in a process of its own.
///
/// The logger is one per process: beside other tests the capture would hold their lines too,
/// and `drawn` their windows, so that what a test searches would depend on which tests run.
pub(crate) fn alone(name: &str, case: fn()) {
    if std::env::var_os(ALONE).is_some() {
        case();
        return;
    }
    // More than any of these cases has nodes.
    let discriminators: Vec<String> = (0..8).map(|_| unique_discriminator().to_string()).collect();
    let output = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", name, "--nocapture"])
        .env(ALONE, "1")
        .env(HANDED_DISCRIMINATORS, discriminators.join(","))
        .output()
        .expect("the test binary runs");
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && out.contains("1 passed"),
        "{out}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Every rendering of `bytes` a log line could carry them in.
pub(crate) fn renderings(bytes: &[u8]) -> Vec<String> {
    let hex = |separator: &str, prefix: &str, upper: bool| {
        bytes
            .iter()
            .map(|byte| {
                if upper {
                    format!("{prefix}{byte:02X}")
                } else {
                    format!("{prefix}{byte:02x}")
                }
            })
            .collect::<Vec<_>>()
            .join(separator)
    };
    let decimal = bytes
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    vec![
        hex("", "", false),
        hex("", "", true),
        hex(" ", "", false),
        hex(" ", "", true),
        hex(":", "", false),
        hex(", ", "", false),
        hex(", ", "0x", false),
        hex(", ", "0x", true),
        decimal,
    ]
}

/// The search of the tests below finds a secret in every rendering, logged at every level.
#[test]
fn a_planted_secret_is_found_in_every_rendering_at_every_level() {
    alone(
        "controller_on_rsmatter::a_planted_secret_is_found_in_every_rendering_at_every_level",
        planted_secrets_are_found,
    );
}

fn planted_secrets_are_found() {
    const BYTES: [u8; 4] = [0x0A, 0xB1, 0x2C, 0xD3];
    let capture = capture();
    let _recording = capture.record();
    let renderings = renderings(&BYTES);
    assert_eq!(
        renderings,
        [
            "0ab12cd3",
            "0AB12CD3",
            "0a b1 2c d3",
            "0A B1 2C D3",
            "0a:b1:2c:d3",
            "0a, b1, 2c, d3",
            "0x0a, 0xb1, 0x2c, 0xd3",
            "0x0A, 0xB1, 0x2C, 0xD3",
            "10, 177, 44, 211",
        ]
    );
    for level in log::Level::iter() {
        for (number, rendering) in renderings.iter().enumerate() {
            let before = capture.lines().len();
            log::log!(level, "planted {number}: <{rendering}>");
            let lines = capture.lines();
            let planted = format!("{level} planted {number}: <{rendering}>");
            // Alone in the list of secrets, and as one of all of them.
            for secrets in [std::slice::from_ref(rendering), &renderings[..]] {
                assert_eq!(
                    line_with_a_secret(&lines[before..], secrets),
                    Some(planted.as_str())
                );
            }
        }
    }
    let absent = [String::from("not in any line")];
    assert_eq!(line_with_a_secret(&capture.lines(), &absent), None);
}

/// No log line of the controller's paths carries a pairing code, a passcode or a private
/// key: a commissioning by QR text, one that fails on a wrong passcode, a pairing code that is
/// none, a commissioning by manual code, reads, a command and a restart, with every log level
/// captured. The errors of the failed attempts carry none either.
///
/// The same holds for the fabric's identity protection key, which travels to the device in the
/// `AddNOC` command: the pinned rs-matter hides the fields of commands and the content of
/// messages at `debug` and `trace` too.
#[test]
fn controller_logs_contain_no_secret() {
    alone(
        "controller_on_rsmatter::controller_logs_contain_no_secret",
        controller_logs_case,
    );
}

fn controller_logs_case() {
    const NODE: NodeId = NodeId::new(0x23);
    const OTHER: NodeId = NodeId::new(0x24);
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    let storage = Arc::new(MemoryStorage::new());
    let shared: Arc<dyn Storage> = storage.clone();
    let (node, controller) = started(&fixture, Arc::clone(&shared));
    let light = Light::new();
    let qr = light.qr_text();
    let manual = pairing_info_for(&light.state.identity).unwrap().manual_code;

    block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");
    let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
    block_on_within(controller.read(NODE, vec![path.into()]), COMMISSION_TIMEOUT).unwrap();
    block_on_within(
        controller.invoke(
            NODE,
            CommandPath::new(LIGHT, ON_OFF, TOGGLE),
            Value::Null,
            None,
        ),
        COMMISSION_TIMEOUT,
    )
    .unwrap();

    // A second light at a known address with a passcode that is not its own, and a code
    // that is no pairing code at all.
    let other = Light::found_by_manual_code();
    let other_manual = pairing_info_for(&other.state.identity).unwrap().manual_code;
    let wrong = block_on_within(
        controller.commission(
            PairingTarget::Address {
                address: std::net::SocketAddr::from((
                    std::net::Ipv6Addr::LOCALHOST,
                    other.state.engine.local_port().expect("the light runs"),
                )),
                passcode: Secret::new(WRONG_PASSCODE),
            },
            OTHER,
            accepting(),
        ),
        COMMISSION_TIMEOUT,
    );
    let wrong = wrong.expect_err("a wrong passcode commissions nothing");
    let garbage = "MT:NOT-A-PAIRING-CODE-31415926";
    let invalid = block_on_within(
        controller.commission(
            PairingTarget::Code(Secret::new(String::from(garbage))),
            OTHER,
            accepting(),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect_err("no pairing code");
    block_on_within(
        controller.commission(
            PairingTarget::Code(other_manual.clone()),
            OTHER,
            accepting(),
        ),
        COMMISSION_TIMEOUT,
    )
    .expect("the other light is commissioned by its manual code");

    stop(&*node);
    let (node, controller) = started(&fixture, Arc::clone(&shared));
    block_on_within(controller.read(NODE, vec![path.into()]), COMMISSION_TIMEOUT)
        .expect("the light answers the restarted controller");
    stop(&*node);

    let key = |name: &str| {
        shared
            .load(name)
            .unwrap()
            .unwrap_or_else(|| panic!("{name} is stored"))
    };
    let private_keys = [
        key(crate::controller::fabric::ROOT_KEY),
        key(crate::controller::fabric::INTERMEDIATE_KEY),
    ];
    let ipk = key(crate::controller::fabric::IPK_KEY);
    let codes = [
        PASSCODE.to_string(),
        WRONG_PASSCODE.to_string(),
        qr.expose().clone(),
        manual.expose().clone(),
        other_manual.expose().clone(),
        String::from(garbage),
        String::from("MT:"),
    ];
    for text in [
        format!("{wrong} {wrong:?}"),
        format!("{invalid} {invalid:?}"),
    ] {
        for code in &codes {
            assert!(!text.contains(code.as_str()), "secret in an error: {text}");
        }
    }

    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.contains("controller started")),
        "the controller logged nothing; the capture is not installed"
    );
    assert!(
        lines.iter().any(|line| line.contains("commissioned")),
        "the commissioning logged nothing"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("DEBUG") && line.contains("AddNOC")),
        "the command with the identity protection key is not in the log"
    );
    assert_eq!(
        line_with_a_secret(&lines, &codes),
        None,
        "pairing secret in log"
    );
    let keys: Vec<String> = private_keys
        .iter()
        .flat_map(|key| renderings(key))
        .collect();
    assert_eq!(
        line_with_a_secret(&lines, &keys),
        None,
        "private key in log"
    );
    assert_eq!(
        line_with_a_secret(&lines, &renderings(&ipk)),
        None,
        "identity protection key in log"
    );
}

/// No log line carries what a commissioning window is opened with, at any level: neither of
/// its pairing codes, nor its passcode, nor the verifier of the passcode. That holds for the
/// lines of rs-matter as well, on both sides: the controller, which sends the command that
/// carries the verifier, and the light, a node of the same engine, which receives it. The
/// pinned rs-matter hides what commands and messages carry at every level; upstream prints
/// it at `debug` and `trace`, which is why the service keeps rs-matter above these levels
/// unless `log.engine_level` says otherwise. The window is opened,
/// refused a second time, closed, opened again and used by another administrator, whose
/// fabric is then listed and removed.
#[test]
fn window_logs_contain_no_secret() {
    alone(
        "controller_on_rsmatter::window_logs_contain_no_secret",
        window_logs_case,
    );
}

fn window_logs_case() {
    const NODE: NodeId = NodeId::new(0x25);
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    // The state on disk, as a service has it.
    let directory = std::env::temp_dir().join(format!(
        "matter-rs-window-secrets-{}-{}",
        std::process::id(),
        unique_discriminator()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    let storage: Arc<dyn Storage> =
        Arc::new(matter_rs_engine::DirectoryStorage::open(&directory).unwrap());
    let (node, controller) = started(&fixture, storage);
    let light = Light::new();
    block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");

    let open = || {
        block_on_within(
            controller.open_commissioning_window(NODE, matter_rs_engine::MIN_WINDOW_TIMEOUT),
            COMMISSION_TIMEOUT,
        )
    };
    let first = open().expect("the window is opened");
    let refused = open().expect_err("a second window is refused");
    block_on_within(
        controller.close_commissioning_window(NODE),
        COMMISSION_TIMEOUT,
    )
    .expect("the window is closed");
    let second = open().expect("the window is opened again");
    let other = SecondAdmin::new();
    other
        .join(PairingTarget::Code(second.qr_text.clone()))
        .expect("the other administrator joins");
    let fabrics = block_on_within(controller.fabrics(NODE), COMMISSION_TIMEOUT)
        .expect("the fabrics are listed");
    let theirs = fabrics
        .iter()
        .find(|fabric| !fabric.ours)
        .expect("the other fabric");
    block_on_within(
        controller.remove_fabric(NODE, theirs.index),
        COMMISSION_TIMEOUT,
    )
    .expect("the other fabric is removed");
    drop(other);
    stop(&*node);

    let mut codes = Vec::new();
    for window in [&first, &second] {
        let manual = window.manual_code.expose().clone();
        let qr = window.qr_text.expose().clone();
        // Also without its prefix, and the manual code as people write it.
        codes.push(qr.trim_start_matches("MT:").to_owned());
        codes.push(format!(
            "{}-{}-{}",
            &manual[..4],
            &manual[4..7],
            &manual[7..]
        ));
        codes.push(manual);
        codes.push(qr);
    }
    let shown = format!("{first:?} {second:?} {refused} {refused:?} {fabrics:?}");
    for code in &codes {
        assert!(!shown.contains(code.as_str()), "secret shown: {shown}");
    }

    let drawn = crate::controller::admin::drawn::all();
    // Those of this test and no others: the opened, the refused and the opened again.
    assert_eq!(drawn.len(), 3, "the windows of this test were drawn");

    // Nothing of a window is in the engine's state: the engine keeps none of it.
    let mut files = Vec::new();
    let mut pending = vec![directory.clone()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    assert!(!files.is_empty(), "the controller has state on disk");
    for file in &files {
        let content = std::fs::read(file).unwrap();
        let holds = |needle: &[u8]| content.windows(needle.len()).any(|part| part == needle);
        for code in &codes {
            assert!(
                !holds(code.as_bytes()),
                "pairing code in {}",
                file.display()
            );
        }
        for (passcode, verifier) in &drawn {
            assert!(!holds(verifier), "verifier in {}", file.display());
            assert!(
                !holds(&verifier[..32]) && !holds(&verifier[32..]),
                "a part of a verifier in {}",
                file.display()
            );
            if *passcode >= 1_000_000 {
                assert!(
                    !holds(passcode.to_string().as_bytes()),
                    "passcode in {}",
                    file.display()
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
    let lines = capture.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("commissioning window opened on node")),
        "the window logged nothing; the capture is not installed"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("DEBUG") || line.starts_with("TRACE")),
        "nothing was logged at debug"
    );
    assert_eq!(
        line_with_a_secret(&lines, &codes),
        None,
        "pairing code in log"
    );
    let passcodes: Vec<String> = drawn
        .iter()
        // A passcode of few digits is in any text by chance.
        .filter(|(passcode, _)| *passcode >= 1_000_000)
        .map(|(passcode, _)| passcode.to_string())
        .collect();
    assert_eq!(
        line_with_a_secret(&lines, &passcodes),
        None,
        "passcode in log"
    );
    let verifiers: Vec<String> = drawn
        .iter()
        .flat_map(|(_, verifier)| renderings(verifier))
        .collect();
    assert_eq!(
        line_with_a_secret(&lines, &verifiers),
        None,
        "verifier in log"
    );
}
