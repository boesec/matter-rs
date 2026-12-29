//! A radio without a radio, and lights in its range: what the Bluetooth tests of this crate
//! commission.
//!
//! **The radio** ([`FakeRadio`]) implements the seam the engine has for every radio. It sees
//! the lights of its [`Air`] that advertise, connects to one and carries the bytes written to
//! C1 and indicated on C2 between the engine and the light, in memory. It counts the scans
//! and links that exist, so a test can tell that nothing was left behind.
//!
//! **The lights** ([`BluetoothLamp`]) are real Matter nodes: rs-matter with its Bluetooth
//! transport in the peripheral role, a Network Commissioning cluster for Wi-Fi, Thread or
//! Ethernet on the root endpoint and an on/off light on endpoint 1, each on a thread of its
//! own. Its "network" is the loopback the other tests use: a light answers on its UDP port
//! from the start, but it announces itself over DNS-SD only once it has joined, which it
//! does when it is told to connect to the network of its [`Air`] with the right credentials.
//! Nothing of the protocol is simulated: the handshake of the transport, the passcode
//! session, the attestation, the fabric and the network commands all run for real.
//!
//! A light that [drops its link to join](LampKind::drops_link) plays a device with one radio
//! for Bluetooth and its network: it is gone from Bluetooth the moment it is told to connect
//! and says nothing.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::net::UdpSocket;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};

use async_io::Async;
use embassy_time::{Duration, Timer};
use matter_rs_engine::contract::controller::{BluetoothLight, LightNetwork};
use matter_rs_engine::{
    Attestation, AttestationFindingKind, BluetoothFault, EndpointId, MemoryStorage,
    NetworkCredentials, NetworkKind, NodeIdentity, PairingTarget, Storage,
};
use rs_matter::Matter;
use rs_matter::crypto::{Crypto, default_crypto};
use rs_matter::dm::clusters::app::on_off::test::TestOnOffDeviceLogic;
use rs_matter::dm::clusters::app::on_off::{self, OnOffHooks as _};
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::clusters::net_comm::{
    NetCtl, NetCtlError, NetworkScanInfo, NetworkType, WirelessCreds,
};
use rs_matter::dm::clusters::thread_diag::ThreadDiag;
use rs_matter::dm::clusters::wifi_diag::{WifiDiag, WirelessDiag};
use rs_matter::dm::devices::DEV_TYPE_ON_OFF_LIGHT;
use rs_matter::dm::endpoints::{
    EthSysHandlerBuilder, ThreadSysHandlerBuilder, WifiSysHandlerBuilder,
};
use rs_matter::dm::networks::wireless::{
    NetCtlState, NetCtlWithStatusImpl, ThreadNetworks, WifiNetworks,
};
use rs_matter::dm::networks::{NetChangeNotif, SysNetifs};
use rs_matter::dm::{Async as AsyncHandler, DataModel, Dataver, Endpoint, Node};
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::pase::{MAX_COMM_WINDOW_TIMEOUT_SECS, SessionEstTimeout};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::ExchangeId;
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::mdns::builtin::{BuiltinMdns, Host};
use rs_matter::transport::network::{Address, BtAddr, ChainedNetwork};
use rs_matter::utils::futures::{Coalesce as _, select, select3, select4};
use rs_matter::{clusters, devices, root_endpoint};

use crate::addresses::Interfaces;
use crate::attestation::NodeAttestation;
use crate::ble::{Radio, RadioError, RadioFuture, RadioLink, RadioScan, Sighting};
use crate::controller_on_rsmatter::{identity, network};
use crate::matter::new_matter;
use crate::node::{THREAD_STACK_SIZE, block_on};
use crate::pairing::{self, pairing_info_for};
use crate::receive::SocketReceive;
use crate::store::{FacadeKvStore, KeyIndex};

/// The endpoint of a lamp that carries the On/Off cluster.
pub(crate) const LAMP_ENDPOINT: EndpointId = EndpointId::new(1);

/// The size of an attribute protocol packet on the fake link: the largest the transport
/// protocol uses.
const MTU: u16 = 247;

/// The address a lamp knows the engine by.
const CENTRAL: BtAddr = BtAddr([0x02, 0xCE, 0x00, 0x00, 0x00, 0x01]);

/// How often the fake looks whether something changed that nobody wakes it for.
const TICK: Duration = Duration::from_millis(10);

/// How many networks a lamp can hold.
const MAX_NETWORKS: usize = 3;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The bytes on their way in one direction of a link.
#[derive(Default)]
struct Pipe {
    state: Mutex<PipeState>,
}

#[derive(Default)]
struct PipeState {
    queue: VecDeque<Vec<u8>>,
    closed: bool,
    /// The link the pipe is open for.
    link: u32,
    waiter: Option<Waker>,
}

impl Pipe {
    /// Puts `data` into the pipe if it is open for `link`: what a link before it still had
    /// to say is not heard on this one.
    fn push(&self, link: u32, data: Vec<u8>) {
        let mut state = lock(&self.state);
        if !state.closed && state.link == link {
            state.queue.push_back(data);
        }
        let waiter = state.waiter.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    /// The next bytes and the link they came over, or `None` once the pipe is closed.
    /// Nothing is lost when the future is dropped.
    async fn pop(&self) -> Option<(u32, Vec<u8>)> {
        poll_fn(|cx| {
            let mut state = lock(&self.state);
            if state.closed {
                return Poll::Ready(None);
            }
            match state.queue.pop_front() {
                Some(data) => Poll::Ready(Some((state.link, data))),
                None => {
                    state.waiter = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.queue.clear();
        let waiter = state.waiter.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn open(&self, link: u32) {
        let mut state = lock(&self.state);
        state.link = link;
        state.closed = false;
        state.queue.clear();
    }
}

/// The Bluetooth side of a lamp, shared by the radio and the lamp's thread.
struct Antenna {
    name: String,
    service_data: Vec<u8>,
    /// Whether the lamp advertises: it runs and is on no fabric.
    advertising: AtomicBool,
    connected: AtomicBool,
    subscribed: AtomicBool,
    /// Counts the links, so the lamp begins anew with each.
    link: AtomicU32,
    /// What the engine wrote to C1.
    written: Pipe,
    /// What the lamp indicates on C2.
    indicated: Pipe,
}

impl Antenna {
    /// Begins a link and returns its number.
    fn connect(&self) -> u32 {
        let link = self.link.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        self.written.open(link);
        self.indicated.open(link);
        self.subscribed.store(false, Ordering::SeqCst);
        self.connected.store(true, Ordering::SeqCst);
        link
    }

    /// Ends the link from either side.
    fn disconnect(&self) {
        self.connected.store(false, Ordering::SeqCst);
        self.subscribed.store(false, Ordering::SeqCst);
        self.written.close();
        self.indicated.close();
    }
}

/// The networks of a test world, and everything in radio range of its radio.
pub(crate) struct Air {
    plugged: AtomicBool,
    /// How many more things the radio does before it goes away; negative for a radio that
    /// stays.
    remaining: AtomicI64,
    scans: AtomicUsize,
    links: AtomicUsize,
    /// How many links there ever were.
    connects: AtomicUsize,
    /// What the next links carry before they drop, in writes, and what all further ones
    /// do; a link that is not named here holds.
    drops: Mutex<(VecDeque<usize>, Option<usize>)>,
    antennas: Mutex<Vec<Arc<Antenna>>>,
    /// The nodes of this crate in range that advertise themselves.
    #[cfg(feature = "ble-advertise")]
    beacons: Mutex<Vec<Arc<crate::beacon_fake::FakeBeacon>>>,
    wifi: (Vec<u8>, Vec<u8>),
    dataset: Vec<u8>,
}

impl Air {
    pub(crate) fn new() -> Arc<Self> {
        // A dataset as a border router hands it out, shortened to what a device insists on
        // and a name: channel, PAN id, extended PAN id, network name and network key.
        let mut dataset = vec![0x00, 0x03, 0x00, 0x00, 0x0f];
        dataset.extend([0x01, 0x02, 0x27, 0x18]);
        dataset.extend([0x02, 0x08, 0x4d, 0x52, 0x53, 0x2d, 0x74, 0x65, 0x73, 0x74]);
        dataset.extend([0x03, 0x05, b'w', b'o', b'r', b'l', b'd']);
        dataset.extend([0x05, 0x10]);
        dataset.extend(*b"thread-key-31415");
        Arc::new(Self {
            plugged: AtomicBool::new(true),
            remaining: AtomicI64::new(-1),
            scans: AtomicUsize::new(0),
            links: AtomicUsize::new(0),
            connects: AtomicUsize::new(0),
            drops: Mutex::default(),
            antennas: Mutex::new(Vec::new()),
            #[cfg(feature = "ble-advertise")]
            beacons: Mutex::new(Vec::new()),
            wifi: (
                b"world-of-the-test".to_vec(),
                b"wifi-password-2718".to_vec(),
            ),
            dataset,
        })
    }

    /// The credentials a lamp of this world joins its network with.
    pub(crate) fn credentials(&self, kind: NetworkKind) -> NetworkCredentials {
        match kind {
            NetworkKind::Thread => NetworkCredentials::thread(self.dataset.clone()),
            _ => NetworkCredentials::wifi(
                String::from_utf8_lossy(&self.wifi.0),
                String::from_utf8_lossy(&self.wifi.1),
            ),
        }
    }

    /// Credentials a lamp of this world takes and cannot connect with.
    pub(crate) fn wrong_credentials(&self, kind: NetworkKind) -> NetworkCredentials {
        match kind {
            NetworkKind::Thread => {
                let mut dataset = self.dataset.clone();
                if let Some(last) = dataset.last_mut() {
                    *last ^= 0xFF;
                }
                NetworkCredentials::thread(dataset)
            }
            _ => NetworkCredentials::wifi(
                String::from_utf8_lossy(&self.wifi.0),
                "not-the-password-1618",
            ),
        }
    }

    /// Puts a node that advertises through `beacon` into the range of the radio.
    #[cfg(feature = "ble-advertise")]
    pub(crate) fn hear(&self, beacon: Arc<crate::beacon_fake::FakeBeacon>) {
        lock(&self.beacons).push(beacon);
    }

    pub(crate) fn unplug(&self) {
        self.plugged.store(false, Ordering::SeqCst);
    }

    pub(crate) fn plug(&self) {
        self.plugged.store(true, Ordering::SeqCst);
    }

    /// Lets the radio do `operations` more things and then go away, as a radio on another
    /// machine does when the connection to that machine ends: everything it is asked from
    /// then on fails with [`RadioError::RadioLost`].
    pub(crate) fn lose_after(&self, operations: u32) {
        self.remaining
            .store(i64::from(operations), Ordering::SeqCst);
    }

    /// The next link drops after `writes` writes, as on a weak signal; those after it hold.
    pub(crate) fn drop_next_link_after(&self, writes: usize) {
        *lock(&self.drops) = (VecDeque::from([writes]), None);
    }

    /// Every link drops after `writes` writes.
    pub(crate) fn drop_every_link_after(&self, writes: usize) {
        *lock(&self.drops) = (VecDeque::new(), Some(writes));
    }

    /// How many links there were so far.
    pub(crate) fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    /// The radio is back and stays.
    pub(crate) fn come_back(&self) {
        self.remaining.store(-1, Ordering::SeqCst);
    }

    /// Whether the radio has gone away.
    pub(crate) fn is_gone(&self) -> bool {
        self.remaining.load(Ordering::SeqCst) == 0
    }

    /// Counts one thing the radio is asked to do, and says whether the radio is still there
    /// to do it.
    fn there(&self) -> Result<(), RadioError> {
        let gone = self
            .remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                (left > 0).then(|| left - 1)
            })
            .is_err_and(|left| left == 0);
        if gone {
            Err(RadioError::RadioLost)
        } else {
            Ok(())
        }
    }

    /// Whether no scan and no link exists.
    /// The name and the password of the Wi-Fi network, and the Thread dataset: what no log
    /// line may show.
    pub(crate) fn secrets(&self) -> [Vec<u8>; 3] {
        [
            self.wifi.0.clone(),
            self.wifi.1.clone(),
            self.dataset.clone(),
        ]
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.scans.load(Ordering::SeqCst) == 0 && self.links.load(Ordering::SeqCst) == 0
    }

    /// Whether the radio can be asked for one more thing, which this counts.
    fn adapter(&self) -> Result<(), RadioError> {
        self.plugged()?;
        self.there()
    }

    /// Whether the radio is there, without asking anything of it: for what waits on it.
    fn plugged(&self) -> Result<(), RadioError> {
        if !self.plugged.load(Ordering::SeqCst) {
            Err(RadioError::Unavailable(BluetoothFault::NoAdapter))
        } else if self.remaining.load(Ordering::SeqCst) == 0 {
            Err(RadioError::RadioLost)
        } else {
            Ok(())
        }
    }

    fn fits(&self, creds: &WirelessCreds<'_>) -> bool {
        match creds {
            WirelessCreds::Wifi { ssid, pass } => *ssid == self.wifi.0 && *pass == self.wifi.1,
            WirelessCreds::Thread { dataset_tlv } => *dataset_tlv == self.dataset,
        }
    }
}

/// The radio of a test world.
pub(crate) struct FakeRadio {
    air: Arc<Air>,
}

impl FakeRadio {
    pub(crate) fn new(air: Arc<Air>) -> Arc<Self> {
        Arc::new(Self { air })
    }
}

impl Radio for FakeRadio {
    fn probe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async { self.air.adapter() })
    }

    fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>> {
        Box::pin(async {
            self.air.adapter()?;
            self.air.scans.fetch_add(1, Ordering::SeqCst);
            let scan: Box<dyn RadioScan> = Box::new(FakeScan {
                air: Arc::clone(&self.air),
                reported: Vec::new(),
                scanning: true,
            });
            Ok(scan)
        })
    }

    fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>> {
        let peripheral = peripheral.to_owned();
        Box::pin(async move {
            self.air.adapter()?;
            assert_eq!(
                self.air.scans.load(Ordering::SeqCst),
                0,
                "the engine connects while it scans"
            );
            #[cfg(feature = "ble-advertise")]
            {
                let link = lock(&self.air.beacons)
                    .iter()
                    .find_map(|beacon| beacon.link(&peripheral));
                if let Some(link) = link {
                    return Ok(link);
                }
            }
            let antenna = lock(&self.air.antennas)
                .iter()
                .find(|antenna| antenna.name == peripheral)
                .cloned()
                .ok_or_else(|| RadioError::NotConnected(String::from("unknown device")))?;
            if !antenna.advertising.load(Ordering::SeqCst)
                || antenna.connected.load(Ordering::SeqCst)
            {
                return Err(RadioError::NotConnected(String::from(
                    "the device does not advertise",
                )));
            }
            let number = antenna.connect();
            assert_eq!(
                self.air.links.fetch_add(1, Ordering::SeqCst),
                0,
                "the engine holds two links at once"
            );
            self.air.connects.fetch_add(1, Ordering::SeqCst);
            let carries = {
                let mut drops = lock(&self.air.drops);
                let next = drops.0.pop_front();
                next.or(drops.1)
            };
            let link: Box<dyn RadioLink> = Box::new(FakeLink {
                air: Arc::clone(&self.air),
                antenna,
                number,
                carries: Mutex::new(carries),
                open: AtomicBool::new(true),
            });
            Ok(link)
        })
    }
}

struct FakeScan {
    air: Arc<Air>,
    reported: Vec<String>,
    scanning: bool,
}

impl FakeScan {
    fn end(&mut self) {
        if std::mem::take(&mut self.scanning) {
            self.air.scans.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl RadioScan for FakeScan {
    fn next(&mut self) -> RadioFuture<'_, Sighting> {
        Box::pin(async {
            self.air.adapter()?;
            loop {
                self.air.plugged()?;
                let seen = lock(&self.air.antennas)
                    .iter()
                    .find(|antenna| {
                        antenna.advertising.load(Ordering::SeqCst)
                            && !antenna.connected.load(Ordering::SeqCst)
                            && !self.reported.contains(&antenna.name)
                    })
                    .cloned();
                if let Some(antenna) = seen {
                    self.reported.push(antenna.name.clone());
                    return Ok(Sighting {
                        peripheral: antenna.name.clone(),
                        service_data: antenna.service_data.clone(),
                    });
                }
                #[cfg(feature = "ble-advertise")]
                {
                    let seen = lock(&self.air.beacons)
                        .iter()
                        .filter_map(|beacon| beacon.sighting())
                        .find(|sighting| !self.reported.contains(&sighting.peripheral));
                    if let Some(sighting) = seen {
                        self.reported.push(sighting.peripheral.clone());
                        return Ok(sighting);
                    }
                }
                Timer::after(TICK).await;
            }
        })
    }

    fn stop(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.end();
            Ok(())
        })
    }
}

impl Drop for FakeScan {
    fn drop(&mut self) {
        self.end();
    }
}

struct FakeLink {
    air: Arc<Air>,
    antenna: Arc<Antenna>,
    /// The number of this link at the lamp.
    number: u32,
    /// How many more writes it carries before it drops; `None` when it holds.
    carries: Mutex<Option<usize>>,
    open: AtomicBool,
}

impl FakeLink {
    fn end(&self) {
        if self.open.swap(false, Ordering::SeqCst) {
            self.antenna.disconnect();
            self.air.links.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn alive(&self) -> Result<(), RadioError> {
        if self.antenna.connected.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(RadioError::Disconnected)
        }
    }
}

impl RadioLink for FakeLink {
    fn mtu(&self) -> Option<u16> {
        Some(MTU)
    }

    fn write(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            self.air.there()?;
            self.alive()?;
            if let Some(left) = lock(&self.carries).as_mut() {
                if *left == 0 {
                    self.antenna.disconnect();
                    // What BlueZ says of a write whose link is gone.
                    return Err(RadioError::Failed(String::from(
                        "Operation failed with ATT error: 0x0e",
                    )));
                }
                *left -= 1;
            }
            self.antenna.written.push(self.number, data);
            Ok(())
        })
    }

    fn subscribe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async {
            self.air.there()?;
            self.alive()?;
            self.antenna.subscribed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn indication(&self) -> RadioFuture<'_, Vec<u8>> {
        Box::pin(async {
            self.air.there()?;
            self.antenna
                .indicated
                .pop()
                .await
                .map(|(_, data)| data)
                .ok_or(RadioError::Disconnected)
        })
    }

    fn disconnect(self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.end();
            Ok(())
        })
    }
}

impl Drop for FakeLink {
    fn drop(&mut self) {
        self.end();
    }
}

/// What kind of lamp to build.
#[derive(Clone, Copy)]
pub(crate) struct LampKind {
    pub(crate) network: LightNetwork,
    /// Whether the lamp has one radio for Bluetooth and its network: it drops the link when
    /// it is told to join, without an answer.
    pub(crate) drops_link: bool,
    /// Whether the lamp takes its time with every indication, so that each step of its
    /// commissioning lasts long enough to be cancelled in.
    pub(crate) slow: bool,
}

/// How long a slow lamp waits before each indication.
const SLOW_INDICATION: Duration = Duration::from_millis(10);

/// What the lamp's thread and the test share.
struct LampShared {
    antenna: Arc<Antenna>,
    air: Arc<Air>,
    stop: AtomicBool,
    /// How many fabrics the lamp holds, pending ones included.
    fabrics: AtomicUsize,
    /// Whether the lamp is on its network.
    joined: AtomicBool,
    /// Whether the lamp is to be busy with another controller.
    busy: AtomicBool,
    /// Whether it is.
    is_busy: AtomicBool,
    kind: LampKind,
    /// Where the lamp's Bluetooth is when it is not the fake radio.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    bluez: Option<OnBluez>,
}

/// The Bluetooth of a lamp that is a peripheral of a `BlueZ`: rs-matter's own GATT
/// peripheral, on the adapter `adapter` of the service on the bus at `bus`.
#[cfg(all(feature = "ble", target_os = "linux"))]
#[derive(Clone)]
pub(crate) struct OnBluez {
    pub(crate) bus: String,
    pub(crate) adapter: String,
}

/// A lamp in radio range.
pub(crate) struct BluetoothLamp {
    identity: NodeIdentity,
    shared: Arc<LampShared>,
    thread: Option<JoinHandle<()>>,
}

impl BluetoothLamp {
    /// Builds a lamp and puts it into the range of the radio of `air`.
    pub(crate) fn new(air: &Arc<Air>, kind: LampKind) -> Self {
        Self::build(
            air,
            kind,
            #[cfg(all(feature = "ble", target_os = "linux"))]
            None,
        )
    }

    /// Builds a lamp whose Bluetooth is a peripheral of a `BlueZ` instead of the fake
    /// radio. Its network is still the world of `air`.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    pub(crate) fn on_bluez(air: &Arc<Air>, kind: LampKind, bluez: OnBluez) -> Self {
        Self::build(air, kind, Some(bluez))
    }

    fn build(
        air: &Arc<Air>,
        kind: LampKind,
        #[cfg(all(feature = "ble", target_os = "linux"))] bluez: Option<OnBluez>,
    ) -> Self {
        let identity = identity("bluetooth-lamp");
        let [low, high] = identity.discriminator.to_le_bytes();
        let [vendor_low, vendor_high] = identity.vendor_id.raw().to_le_bytes();
        let [product_low, product_high] = identity.product_id.raw().to_le_bytes();
        let antenna = Arc::new(Antenna {
            name: format!("lamp-{}", identity.discriminator),
            service_data: vec![
                0x00,
                low,
                high,
                vendor_low,
                vendor_high,
                product_low,
                product_high,
                0x00,
            ],
            advertising: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            subscribed: AtomicBool::new(false),
            link: AtomicU32::new(0),
            written: Pipe::default(),
            indicated: Pipe::default(),
        });
        #[cfg(all(feature = "ble", target_os = "linux"))]
        let in_range = bluez.is_none();
        #[cfg(not(all(feature = "ble", target_os = "linux")))]
        let in_range = true;
        if in_range {
            lock(&air.antennas).push(Arc::clone(&antenna));
        }
        let shared = Arc::new(LampShared {
            antenna,
            air: Arc::clone(air),
            stop: AtomicBool::new(false),
            fabrics: AtomicUsize::new(0),
            // A cable is plugged in from the start.
            joined: AtomicBool::new(kind.network == LightNetwork::Cable),
            busy: AtomicBool::new(false),
            is_busy: AtomicBool::new(false),
            kind,
            #[cfg(all(feature = "ble", target_os = "linux"))]
            bluez,
        });
        let thread_shared = Arc::clone(&shared);
        let thread_identity = identity.clone();
        let thread = thread::Builder::new()
            .name(String::from("bluetooth-lamp"))
            .stack_size(THREAD_STACK_SIZE)
            .spawn(move || {
                if let Err(error) = serve(&thread_identity, &thread_shared) {
                    panic!("the Bluetooth lamp failed: {error}");
                }
            })
            .expect("the lamp's thread starts");
        // Advertising is the lamp's sign that it runs.
        let started = std::time::Instant::now();
        while !shared.antenna.advertising.load(Ordering::SeqCst) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20) && !thread.is_finished(),
                "the Bluetooth lamp does not start"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }
        Self {
            identity,
            shared,
            thread: Some(thread),
        }
    }

    /// Has the lamp be busy with another controller, or free again; it is when this returns.
    pub(crate) fn set_busy(&self, busy: bool) {
        self.shared.busy.store(busy, Ordering::SeqCst);
        let asked = std::time::Instant::now();
        while self.shared.is_busy.load(Ordering::SeqCst) != busy {
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(20),
                "the Bluetooth lamp does not run"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Whether the lamp is on its network.
    pub(crate) fn joined(&self) -> bool {
        self.shared.joined.load(Ordering::SeqCst)
    }

    /// Whether the lamp advertises over Bluetooth.
    pub(crate) fn advertises(&self) -> bool {
        self.shared.antenna.advertising.load(Ordering::SeqCst)
    }

    pub(crate) fn discriminator(&self) -> u16 {
        self.identity.discriminator
    }

    /// The name the radio knows the lamp by.
    pub(crate) fn peripheral(&self) -> &str {
        &self.shared.antenna.name
    }

    /// The text of the lamp's QR code.
    pub(crate) fn qr_text(&self) -> String {
        pairing_info_for(&self.identity)
            .expect("the lamp has a pairing code")
            .qr_text
            .expose()
            .clone()
    }
}

impl Drop for BluetoothLamp {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared
            .antenna
            .advertising
            .store(false, Ordering::SeqCst);
        lock(&self.shared.air.antennas)
            .retain(|antenna| !Arc::ptr_eq(antenna, &self.shared.antenna));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl BluetoothLight for BluetoothLamp {
    fn pairing_target(&self) -> PairingTarget {
        PairingTarget::Code(
            pairing_info_for(&self.identity)
                .expect("the lamp has a pairing code")
                .qr_text,
        )
    }

    fn attestation_findings(&self) -> Vec<AttestationFindingKind> {
        // As the lights on the network: rs-matter's test credentials, and a fixture that
        // trusts no root.
        vec![AttestationFindingKind::UnknownRoot]
    }

    fn endpoint(&self) -> EndpointId {
        LAMP_ENDPOINT
    }

    fn holds_fabric_material(&self) -> bool {
        self.shared.fabrics.load(Ordering::SeqCst) > 0
    }
}

/// The network of a lamp: it connects when the credentials are those of its world.
struct LampNetwork<'a> {
    kind: NetworkType,
    shared: &'a LampShared,
}

impl NetCtl for LampNetwork<'_> {
    fn net_type(&self) -> NetworkType {
        self.kind
    }

    fn connect_max_time_seconds(&self) -> u8 {
        5
    }

    async fn scan<F>(&self, _network: Option<&[u8]>, _f: F) -> Result<(), NetCtlError>
    where
        F: FnMut(&NetworkScanInfo) -> Result<(), RsError>,
    {
        Err(NetCtlError::Other(ErrorCode::InvalidAction.into()))
    }

    async fn connect(&self, creds: &WirelessCreds<'_>) -> Result<(), NetCtlError> {
        if self.shared.kind.drops_link {
            // One radio: Bluetooth is gone before the network is there.
            self.shared.antenna.disconnect();
        }
        if self.shared.air.fits(creds) {
            self.shared.joined.store(true, Ordering::SeqCst);
            Ok(())
        } else {
            Err(NetCtlError::AuthFailure)
        }
    }
}

impl NetChangeNotif for LampNetwork<'_> {
    async fn wait_changed(&self) {
        std::future::pending::<()>().await;
    }
}

impl WirelessDiag for LampNetwork<'_> {
    fn connected(&self) -> Result<bool, RsError> {
        Ok(self.shared.joined.load(Ordering::SeqCst))
    }
}

impl WifiDiag for LampNetwork<'_> {}

impl ThreadDiag for LampNetwork<'_> {}

const ON_OFF_ENDPOINT: Endpoint<'static> = Endpoint::new(
    1,
    devices!(DEV_TYPE_ON_OFF_LIGHT),
    clusters!(desc::DescHandler::CLUSTER, TestOnOffDeviceLogic::CLUSTER),
);

const WIFI_NODE: Node<'static> = Node {
    endpoints: &[root_endpoint!(wifi), ON_OFF_ENDPOINT],
};

const THREAD_NODE: Node<'static> = Node {
    endpoints: &[root_endpoint!(thread), ON_OFF_ENDPOINT],
};

const CABLE_NODE: Node<'static> = Node {
    endpoints: &[root_endpoint!(eth), ON_OFF_ENDPOINT],
};

/// The body of a lamp's thread: builds the node for its kind of network and runs it until
/// the lamp is dropped.
fn serve(identity: &NodeIdentity, shared: &LampShared) -> Result<(), String> {
    let text = |error: RsError| format!("rs-matter: {:?}", error.code());
    let attestation = NodeAttestation::from_facade(Attestation::Test).map_err(|e| e.to_string())?;
    let basic_info = BasicInfoConfig {
        vendor_name: &identity.vendor_name,
        vid: identity.vendor_id.raw(),
        product_name: &identity.product_name,
        pid: identity.product_id.raw(),
        sw_ver: identity.software_version,
        sw_ver_str: &identity.software_version_string,
        unique_id: &identity.unique_id,
        device_name: &identity.product_name,
        ..BasicInfoConfig::new()
    };
    let socket = crate::network::bind_matter_socket(&network()).map_err(|e| e.to_string())?;
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    let matter = new_matter(
        &basic_info,
        pairing::commissioning_data(identity).map_err(|e| e.to_string())?,
        attestation.as_dyn(),
        port,
    );
    let matter: &Matter<'_> = &matter;
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).map_err(|e| e.to_string())?);
    let kv = matter.kv(FacadeKvStore::new(storage, index));
    matter.startup(&kv).map_err(text)?;
    let crypto = default_crypto(rand::rng(), attestation.private_key());
    let mut rand = crypto.rand().map_err(|e| text(e.into()))?;

    let on_off = on_off::OnOffHandler::new_standalone(
        Dataver::new_rand(&mut rand),
        1,
        rs_matter::persist::VENDOR_KEYS_START + 0x10,
        TestOnOffDeviceLogic::new(false),
    );
    let descriptor = AsyncHandler(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt());
    let light =
        |endpoint: u16, cluster: u32| endpoint == 1 && cluster == TestOnOffDeviceLogic::CLUSTER.id;
    let described =
        |endpoint: u16, cluster: u32| endpoint == 1 && cluster == desc::DescHandler::CLUSTER.id;
    let state = NetCtlState::new_with_mutex();

    match shared.kind.network {
        LightNetwork::Wifi => {
            let mut networks = WifiNetworks::<MAX_NETWORKS>::new();
            let control = NetCtlWithStatusImpl::new(
                &state,
                LampNetwork {
                    kind: NetworkType::Wifi,
                    shared,
                },
            );
            let root = WifiSysHandlerBuilder::new(&mut networks, &control, &control)
                .netif_diag(&SysNetifs)
                .build(matter, rand);
            let handler = root
                .chain(described, descriptor)
                .chain(light, AsyncHandler(on_off::HandlerAdaptor(&on_off)));
            run(
                matter,
                &crypto,
                &kv,
                (WIFI_NODE, handler),
                socket,
                shared,
                identity,
            )
        }
        LightNetwork::Thread => {
            let mut networks = ThreadNetworks::<MAX_NETWORKS>::new();
            let control = NetCtlWithStatusImpl::new(
                &state,
                LampNetwork {
                    kind: NetworkType::Thread,
                    shared,
                },
            );
            let root = ThreadSysHandlerBuilder::new(&mut networks, &control, &control)
                .netif_diag(&SysNetifs)
                .build(matter, rand);
            let handler = root
                .chain(described, descriptor)
                .chain(light, AsyncHandler(on_off::HandlerAdaptor(&on_off)));
            run(
                matter,
                &crypto,
                &kv,
                (THREAD_NODE, handler),
                socket,
                shared,
                identity,
            )
        }
        LightNetwork::Cable => {
            let root = EthSysHandlerBuilder::new()
                .netif_diag(&SysNetifs)
                .build(matter, rand);
            let handler = root
                .chain(described, descriptor)
                .chain(light, AsyncHandler(on_off::HandlerAdaptor(&on_off)));
            run(
                matter,
                &crypto,
                &kv,
                (CABLE_NODE, handler),
                socket,
                shared,
                identity,
            )
        }
    }
    .map_err(text)
}

/// Runs the node of a lamp with `data_model` until the lamp is dropped: the transport over
/// Bluetooth and UDP at once, and the DNS-SD responder from the moment the lamp has joined
/// its network.
fn run<C, K, D>(
    matter: &Matter<'_>,
    crypto: &C,
    kv: K,
    data_model: D,
    socket: UdpSocket,
    shared: &LampShared,
    identity: &NodeIdentity,
) -> Result<(), RsError>
where
    C: Crypto,
    K: KvBlobStoreAccess + Copy,
    D: DataModel,
{
    let io = |_: std::io::Error| RsError::from(ErrorCode::StdIoError);
    let buffers = MatterBuffers::<8>::new();
    let im_state: InteractionModelState = InteractionModelState::new();
    let im = InteractionModel::new(matter, crypto, &buffers, data_model, kv, &im_state);
    block_on(im.startup())?;
    let responder = DefaultResponder::new(&im);
    im.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS)?;

    let net = network();
    let interface = Interfaces::default()
        .select(&net)
        .map_err(|_| RsError::from(ErrorCode::NoNetworkInterface))?;
    let (mdns_socket, ipv6_joined) =
        crate::network::bind_mdns_socket(&net, &interface).map_err(io)?;
    let socket: Async<UdpSocket> = crate::network::register(socket).map_err(io)?;
    let mdns_socket: Async<UdpSocket> = crate::network::register(mdns_socket).map_err(io)?;
    let hostname = crate::network::hostname(&identity.unique_id);
    let scope = ipv6_joined.then_some(interface.index);

    let antenna = &shared.antenna;
    let btp = Btp::new();
    let mut transport = pin!(matter.run(
        crypto,
        ChainedNetwork::new(Address::is_udp, &socket, &btp),
        ChainedNetwork::new(Address::is_udp, SocketReceive::new(&socket), &btp),
        &socket,
    ));
    let mdns_job = async {
        // Nobody finds the lamp on a network it has not joined.
        while !shared.joined.load(Ordering::SeqCst) {
            Timer::after(TICK).await;
        }
        let host = Host {
            hostname: &hostname,
            ip: interface.ipv4.unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
            ipv6: &interface.ipv6,
        };
        let mut mdns = BuiltinMdns::new();
        mdns.run(
            &mdns_socket,
            SocketReceive::new(&mdns_socket).on_interface(scope),
            &host,
            interface.ipv4,
            scope,
            matter,
            crypto,
        )
        .await
    };
    // What the engine writes to C1.
    // The link the lamp's side of the transport protocol is in.
    let serving = std::cell::Cell::new(0_u32);
    let written = async {
        loop {
            match antenna.written.pop().await {
                Some((current, data)) => {
                    if current != serving.get() {
                        // A new link begins with a new handshake, and what the link before
                        // left unfinished ended with it: a device gives up a session and a
                        // passcode handshake whose Bluetooth connection is gone, as the
                        // devices of the reference SDK do. Without that a commissioner that
                        // let go in the middle of the handshake would be told for the next
                        // half minute that the device is busy with another one.
                        serving.set(current);
                        btp.reset();
                        matter.with_state(|state| {
                            if !shared.is_busy.load(Ordering::SeqCst) {
                                state.pase.session_timeout = None;
                            }
                            state.sessions.expire_where(|session| {
                                session.get_peer_addr() == Address::Btp(CENTRAL)
                                    && !session.is_expired()
                            });
                        });
                    }
                    btp.process_incoming(Some(MTU), CENTRAL, &data)?;
                }
                None => Timer::after(TICK).await,
            }
        }
    };
    // What the lamp indicates on C2, once the engine has subscribed.
    let indicated = async {
        let mut buffer = [0_u8; 512];
        loop {
            if !antenna.subscribed.load(Ordering::SeqCst) {
                Timer::after(TICK).await;
                continue;
            }
            loop {
                let link = serving.get();
                let len = btp.process_outgoing(Some(MTU), &mut buffer)?;
                if len == 0 {
                    break;
                }
                if shared.kind.slow {
                    Timer::after(SLOW_INDICATION).await;
                }
                // For the link the segment was made in: a link that began meanwhile
                // does not hear it.
                antenna.indicated.push(link, buffer[..len].to_vec());
            }
            select(btp.wait_outgoing(), Timer::after(TICK)).await;
        }
    };
    // What the test sees of the lamp, and the end of it.
    let watch = async {
        loop {
            let fabrics = matter.with_state(|state| state.fabrics.iter().count());
            shared.fabrics.store(fabrics, Ordering::SeqCst);
            let busy = shared.busy.load(Ordering::SeqCst);
            if busy || shared.is_busy.load(Ordering::SeqCst) {
                // A handshake in an exchange nobody has, so that every other one is refused.
                let elsewhere = ExchangeId::new(0x0FFF_FFFF, 0);
                matter.with_state(|state| {
                    state.pase.session_timeout = busy.then(|| SessionEstTimeout::new(elsewhere));
                });
                shared.is_busy.store(busy, Ordering::SeqCst);
            }
            antenna.advertising.store(
                fabrics == 0 && !shared.stop.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            if shared.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            Timer::after(TICK).await;
        }
    };
    let radio = async {
        #[cfg(all(feature = "ble", target_os = "linux"))]
        if let Some(side) = &shared.bluez {
            use rs_matter::transport::network::btp::{AdvData, bluez};
            use rs_matter::utils::zbus;

            let bus = |_: zbus::Error| RsError::from(ErrorCode::BtpError);
            let connection = zbus::connection::Builder::address(side.bus.as_str())
                .build()
                .await
                .map_err(bus)?;
            let advertised = AdvData::new(
                &BasicInfoConfig {
                    vid: identity.vendor_id.raw(),
                    pid: identity.product_id.raw(),
                    ..BasicInfoConfig::new()
                },
                identity.discriminator,
            );
            let peripheral = bluez::run_peripheral(
                &connection,
                Some(side.adapter.as_str()),
                "MT",
                &advertised,
                &btp,
            );
            return select(peripheral, watch).coalesce().await;
        }
        select3(written, indicated, watch).coalesce().await
    };
    // More handlers than a device usually has: a commissioner that lets go in the middle of
    // a handshake leaves a handler waiting for its next message until the exchange times
    // out, and a test that does so several times in a row is not about a device that is
    // busy.
    let mut respond = pin!(responder.run::<8, 4>());
    let mut im_job = pin!(im.run());
    let jobs = select4(
        &mut transport,
        mdns_job,
        radio,
        select(&mut respond, &mut im_job).coalesce(),
    );
    block_on(jobs.coalesce())
}
