//! The node on the air: advertising over Bluetooth while a commissioning window is open.
//!
//! The node is on the network, and a commissioner finds it there. With a [`Beacon`] the
//! node is also found over Bluetooth LE: while a commissioning window is open it advertises
//! the Matter service with the discriminator of that window, a commissioner in radio range
//! connects, and the two set up the passcode session over rs-matter's implementation of the
//! Bluetooth Transport Protocol (BTP) in the peripheral role. Everything after that is the
//! commissioner's choice of transport; the node answers on whichever a message came in.
//!
//! **The window and the network of the host decide.** A node whose host has a network is
//! found there, and is not advertised: the engine thread tells this job with the window
//! whether the host has one. A commissioner that is connected when the host gets its
//! network, because it just gave the host that network, is served until it lets go; only
//! then the node leaves the air.
//!
//! After every poll of the node's jobs the engine thread looks at
//! the commissioning window ([`Advertiser::observe`]) and tells this job when it changed:
//! opened, closed, or replaced by one with another discriminator, whoever did it. The job
//! advertises exactly while a window is open and the host has no network, with that
//! window's discriminator, and takes
//! everything off the air when it closes: by a call, by its timeout, because a
//! commissioning completed or because too many passcodes were wrong. When the node stops,
//! the job is dropped and what it had on the air goes with it.
//!
//! **Bluetooth is never needed.** A beacon that cannot advertise is named in the state the
//! product reads, logged once for every reason, and asked again after a pause
//! ([`RETRY_PAUSE`]) for as long as the window is open. Nothing else of the node waits for
//! it or learns of it.
//!
//! **One commissioner at a time, and none that does nothing.** BTP as rs-matter implements
//! it holds one session. The first commissioner that writes or subscribes is the one being
//! served, and what another one writes meanwhile is dropped. A commissioner is let go of
//! when it has no transport session half a minute after it turned up ([`HANDSHAKE_TIME`]),
//! when its transport session stops acknowledging (rs-matter's 30 seconds), and when it has
//! no Matter session a minute after it subscribed ([`SESSION_TIME`]). The passcode is
//! guarded by rs-matter's own count of failed attempts, which belongs to the window and
//! not to the transport: wrong passcodes over Bluetooth and over the network add up, and
//! the window they close is the one this job follows.
//!
//! **Nothing else waits for Bluetooth.** As on the controller's side
//! (`controller::bluetooth`), a message for the commissioner is queued here and handed to
//! BTP by this job, so that the node's transport is done with it at once.
//!
//! **An attempt ends with its link.** When the link of a commissioner is over, however it
//! ended, rs-matter is told (`Matter::link_lost`): its sessions are removed. A passcode
//! handshake it was in ends there and then and counts as a failed attempt, and a fail-safe it
//! armed expires, so that the next commissioner is not refused until the time of the first has
//! run out. A commissioner that has installed its
//! certificate may have closed Bluetooth on purpose, to go on over the network: while the host
//! has a network or is joining one, its fail-safe stays and runs its time. When the host does
//! not get onto that network, the fail-safe ends with the failure.
//!
//! **A link the system ends is named.** The Bluetooth service of Linux reads the services of
//! whoever connects, and that ends the connection of an iPhone or iPad within about a second.
//! Nothing this process may do keeps it from that, so the job says what happened and where the
//! remedy is described, when three things come together: the link of a commissioner ended
//! within [`BRIEF_LINK`] after it subscribed, no fabric was added by then, and the radio says
//! that the battery level of the commissioner was read. A commissioner that ends its first
//! link itself and comes back, as Google Home does after about eight seconds, or a link lost
//! to a weak signal is not that.
//!
//! **Addresses.** rs-matter tells sessions apart by the address of their peer. A
//! commissioner gets a made-up one, new for every time one turns up, so that a session left
//! over from an earlier link is never taken for the new one. They are locally administered
//! addresses beginning with `06`, where those the controller's side makes up begin with
//! `02`: the two can never be the same.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;

use embassy_time::{Duration, Instant, Timer};
use matter_rs_engine::{BluetoothAdvertising, BluetoothFault};
use rs_matter::Matter;
use rs_matter::error::Error as RsError;
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::{Address, BtAddr, NetworkSend};
use rs_matter::utils::futures::{Either, Either4, select, select4};
use rs_matter::utils::sync::blocking::raw::NoopRawMutex;

/// Wakes a job of the engine thread, which is the only thread that uses it.
type Notification = rs_matter::utils::sync::Notification<NoopRawMutex>;

use crate::ble::{Advertisement, Announced, Beacon, CentralEvent, RadioError};

/// How long the job waits before it asks a beacon again that could not advertise.
pub(crate) const RETRY_PAUSE: Duration = Duration::from_secs(10);

/// How long a commissioner has to set up the transport session after it turned up.
const HANDSHAKE_TIME: Duration = Duration::from_secs(30);

/// How long a commissioner has to set up a Matter session after it subscribed.
const SESSION_TIME: Duration = Duration::from_secs(60);

/// How soon after a commissioner subscribed its link has ended when the Bluetooth service of
/// the system ended it: seen after about one second. Google Home ends its first link itself
/// after about eight, and comes back.
const BRIEF_LINK: Duration = Duration::from_secs(5);

/// How long the radio has to say what it knows about a commissioner that is gone.
const ANSWER_TIME: Duration = Duration::from_secs(2);

/// How often the job looks whether the commissioner still does something.
const IDLE_CHECK: Duration = Duration::from_secs(1);

/// How many messages wait for the commissioner at most; what does not fit is dropped like
/// a datagram on a full socket.
const OUTBOX_LIMIT: usize = 8;

/// The largest segment a radio is given: the largest packet of the attribute protocol that
/// BTP uses.
const SEGMENT_BUFFER: usize = 512;

/// The times of the job, which a test shortens.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience {
    pub(crate) retry: Duration,
    pub(crate) handshake: Duration,
    pub(crate) session: Duration,
    pub(crate) check: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            retry: RETRY_PAUSE,
            handshake: HANDSHAKE_TIME,
            session: SESSION_TIME,
            check: IDLE_CHECK,
        }
    }
}

/// The commissioner that is being served.
#[derive(Clone)]
struct Link {
    /// The radio's name for it.
    central: String,
    /// The address rs-matter knows it by.
    address: BtAddr,
    mtu: Option<u16>,
    /// When it turned up.
    since: Instant,
    /// When it subscribed to the indications, if it has.
    subscribed: Option<Instant>,
    /// How many fabrics the node had when it turned up.
    fabrics: usize,
}

/// Why the node is no longer served on the air as it was.
enum Ended {
    /// The window closed, another one is open now, or the host has a network.
    Window,
    /// The radio failed.
    Radio(RadioError),
}

/// The advertising side of the node. It exists with the node, with a beacon or without.
pub(crate) struct Advertiser {
    beacon: Option<Arc<dyn Beacon>>,
    vendor_id: u16,
    product_id: u16,
    btp: Btp,
    /// The messages rs-matter sent to the commissioner that BTP has not taken yet.
    outbox: RefCell<VecDeque<Vec<u8>>>,
    queued: Notification,
    /// The address of the commissioner that is being served.
    peer: Cell<Option<BtAddr>>,
    links: Cell<u32>,
    /// What the open window makes the node advertise; `None` while no window is open.
    window: Cell<Option<Advertisement>>,
    /// Whether the host has a network, so that the node is found there.
    online: Cell<bool>,
    changed: Notification,
    state: Cell<BluetoothAdvertising>,
    /// Set when the node stops: no window is followed any more.
    shut: Cell<bool>,
    patience: Patience,
}

impl Advertiser {
    pub(crate) fn new(
        beacon: Option<Arc<dyn Beacon>>,
        no_beacon: Option<BluetoothFault>,
        vendor_id: u16,
        product_id: u16,
        patience: Patience,
    ) -> Self {
        let state = match (&beacon, no_beacon) {
            (Some(_), _) => BluetoothAdvertising::Idle,
            // Nothing to advertise with, and somebody asked for it: said for good.
            (None, Some(why)) => BluetoothAdvertising::Unavailable(why),
            (None, None) => BluetoothAdvertising::Off,
        };
        Self {
            beacon,
            vendor_id,
            product_id,
            btp: Btp::new(),
            outbox: RefCell::new(VecDeque::new()),
            queued: Notification::new(),
            peer: Cell::new(None),
            links: Cell::new(0),
            window: Cell::new(None),
            online: Cell::new(false),
            changed: Notification::new(),
            state: Cell::new(state),
            shut: Cell::new(false),
            patience,
        }
    }

    /// The receiving side for the node's transport.
    pub(crate) fn btp(&self) -> &Btp {
        &self.btp
    }

    /// Whether the node advertises at all: whether its pairing data name Bluetooth.
    pub(crate) fn is_on(&self) -> bool {
        self.beacon.is_some()
    }

    /// What the node does about advertising right now.
    pub(crate) fn state(&self) -> BluetoothAdvertising {
        self.state.get()
    }

    /// Whether `address` is the commissioner that is being served.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn serves(&self, address: BtAddr) -> bool {
        self.peer.get() == Some(address)
    }

    /// Takes note of the commissioning window and of the network of the host:
    /// `discriminator` is that of the window that is open, `None` when none is, and
    /// `online` says whether the host has a network. Called whenever the node's state may
    /// have changed.
    pub(crate) fn observe(&self, discriminator: Option<u16>, online: bool) {
        if self.beacon.is_none() || self.shut.get() {
            return;
        }
        let window = discriminator.map(|discriminator| Advertisement {
            discriminator,
            vendor_id: self.vendor_id,
            product_id: self.product_id,
        });
        let window_changed = self.window.replace(window) != window;
        let network_changed = self.online.replace(online) != online;
        if window_changed || network_changed {
            // Said at once, not when the job gets to it: a product that asks right after
            // it closed the window, or after the host got its network, is told that
            // nothing is advertised.
            if window.is_none() {
                self.state.set(BluetoothAdvertising::Idle);
            } else if online && self.peer.get().is_none() {
                self.state.set(BluetoothAdvertising::NotNeeded);
            }
            self.changed.notify();
        }
    }

    /// Whether the node is to be on the air with `advertised`: that window is open, and
    /// the host has no network or a commissioner is being served.
    fn wanted(&self, advertised: Advertisement) -> bool {
        self.window.get() == Some(advertised) && (!self.online.get() || self.peer.get().is_some())
    }

    /// Takes the node off the air for good, because it stops. The job takes back what it
    /// advertised while the node says goodbye on the network; what is left when the job is
    /// dropped, the radio takes back itself.
    pub(crate) fn shut(&self) {
        self.observe(None, self.online.get());
        self.shut.set(true);
    }

    fn set_state(&self, state: BluetoothAdvertising) {
        // A window that closed meanwhile, or a network the host got meanwhile, has the
        // last word until the job gets to it.
        let unwanted =
            self.window.get().is_none() || (self.online.get() && self.peer.get().is_none());
        if !unwanted || state == BluetoothAdvertising::Idle {
            self.state.set(state);
        }
    }

    /// An address for a commissioner that turned up. The first byte marks it as made up
    /// here (a locally administered address); the rest counts the links of this node.
    fn next_address(&self) -> BtAddr {
        let link = self.links.get().wrapping_add(1);
        self.links.set(link);
        let [a, b, c, d] = link.to_be_bytes();
        BtAddr([0x06, 0x00, a, b, c, d])
    }

    /// Forgets the commissioner that was served: what was queued for it is dropped and the
    /// transport protocol begins anew with the next one. The node learns that its link is
    /// gone, and ends an attempt that cannot go on without it.
    fn forget_peer(&self, matter: &Matter<'_>) {
        if let Some(address) = self.peer.take() {
            matter.link_lost(address, self.online.get());
        }
        self.outbox.borrow_mut().clear();
        self.btp.reset();
        self.btp.set_initiator(false);
    }

    /// Advertises while a commissioning window is open, and serves the commissioner that
    /// connects. Never returns: the job ends when it is dropped with the node.
    pub(crate) async fn run(&self, matter: &Matter<'_>) -> Result<(), RsError> {
        let Some(beacon) = &self.beacon else {
            return core::future::pending().await;
        };
        // The fault that was logged last, so that each is logged once and not with every
        // attempt.
        let mut logged = None;
        loop {
            let Some(advertised) = self.window.get() else {
                self.state.set(BluetoothAdvertising::Idle);
                self.changed.wait().await;
                continue;
            };
            if self.online.get() {
                // The node is found on the network of its host.
                self.state.set(BluetoothAdvertising::NotNeeded);
                self.changed.wait().await;
                continue;
            }
            // A window that closes while the radio is asked ends the asking: the future is
            // dropped, and a radio leaves nothing behind then.
            let announced =
                match select(beacon.advertise(advertised), self.wait_change(advertised)).await {
                    Either::First(announced) => announced,
                    Either::Second(()) => continue,
                };
            let failed = match announced {
                Ok(announced) => {
                    if logged.take().is_some() {
                        log::info!("the Bluetooth adapter is back");
                    }
                    log::info!(
                        "advertising the commissioning window over Bluetooth, discriminator {}",
                        advertised.discriminator
                    );
                    self.set_state(BluetoothAdvertising::Advertising);
                    let ended = self.serve(&*announced, advertised, matter).await;
                    self.forget_peer(matter);
                    if let Err(error) = announced.stop().await {
                        log::debug!("the advertisement was not taken back cleanly: {error}");
                    }
                    match ended {
                        Ended::Window => {
                            log::info!("no longer advertising over Bluetooth");
                            continue;
                        }
                        Ended::Radio(error) => error,
                    }
                }
                Err(error) => error,
            };
            let fault = fault_of(&failed);
            if logged.replace(fault) != Some(fault) {
                log::warn!(
                    "the node cannot advertise over Bluetooth ({failed}); pairing over the \
                     network goes on, and Bluetooth is tried again while the window is open"
                );
            }
            self.set_state(BluetoothAdvertising::Unavailable(fault));
            // Never again at once: a radio that is gone is asked after a pause, or when
            // the window changes.
            select(Timer::after(self.patience.retry), self.changed.wait()).await;
        }
    }

    /// Returns once the node is no longer to be on the air with `advertised`.
    async fn wait_change(&self, advertised: Advertisement) {
        while self.wanted(advertised) {
            self.changed.wait().await;
        }
    }

    /// Carries the messages between rs-matter and the commissioner that connects, one
    /// commissioner after the other, until the window changes or the radio fails.
    async fn serve(
        &self,
        announced: &dyn Announced,
        advertised: Advertisement,
        matter: &Matter<'_>,
    ) -> Ended {
        let btp = &self.btp;
        self.forget_peer(matter);
        let link: RefCell<Option<Link>> = RefCell::new(None);
        // Raised when the commissioner subscribed or went away.
        let turned = Notification::new();
        let lost = |link: &RefCell<Option<Link>>| {
            let ended = link.borrow_mut().take();
            if ended.is_some() {
                self.forget_peer(matter);
                self.set_state(BluetoothAdvertising::Advertising);
                turned.notify();
                // Without a commissioner the network of the host has its word again.
                self.changed.notify();
            }
            ended
        };

        let incoming = async {
            loop {
                let event = match announced.next().await {
                    Ok(event) => event,
                    Err(error) => return Ended::Radio(error),
                };
                match event {
                    CentralEvent::Written { central, mtu, data } => {
                        let Some(known) = self.admit(&link, &central, mtu, matter) else {
                            continue;
                        };
                        // A packet that breaks the protocol closes the transport session
                        // with the commissioner; there is nothing to do about it here.
                        if !data.is_empty()
                            && let Err(error) =
                                btp.process_incoming(known.mtu, known.address, &data)
                        {
                            log::debug!("a Bluetooth packet was not taken: {:?}", error.code());
                        }
                    }
                    CentralEvent::Subscribed { central, mtu } => {
                        if self.admit(&link, &central, mtu, matter).is_none() {
                            continue;
                        }
                        if let Some(link) = link.borrow_mut().as_mut() {
                            link.subscribed.get_or_insert_with(Instant::now);
                        }
                        log::info!("a commissioner is connected over Bluetooth");
                        self.set_state(BluetoothAdvertising::Connected);
                        turned.notify();
                    }
                    CentralEvent::Unsubscribed { central } => {
                        // One that was let go of says so late, perhaps when the next one
                        // is served already: that one stays.
                        let served = link
                            .borrow()
                            .as_ref()
                            .is_some_and(|link| link.central == central);
                        if served {
                            log::info!("the commissioner on Bluetooth is gone");
                            if let Some(ended) = lost(&link) {
                                self.explain(&ended, announced, matter).await;
                            }
                        }
                    }
                }
            }
        };
        let outgoing = async {
            let mut buffer = [0_u8; SEGMENT_BUFFER];
            loop {
                let subscribed = link
                    .borrow()
                    .as_ref()
                    .filter(|link| link.subscribed.is_some())
                    .map(|link| link.mtu);
                let Some(mtu) = subscribed else {
                    turned.wait().await;
                    continue;
                };
                loop {
                    let len = match btp.process_outgoing(mtu, &mut buffer) {
                        Ok(len) => len,
                        Err(error) => {
                            log::debug!(
                                "the Bluetooth transport ended its session: {:?}",
                                error.code()
                            );
                            0
                        }
                    };
                    if len == 0 {
                        break;
                    }
                    match announced.indicate(buffer[..len].to_vec()).await {
                        Ok(()) => {}
                        Err(RadioError::Disconnected) => {
                            // Noticed here before the radio said so.
                            if let Some(ended) = lost(&link) {
                                self.explain(&ended, announced, matter).await;
                            }
                            break;
                        }
                        Err(error) => return Ended::Radio(error),
                    }
                }
                select(btp.wait_outgoing(), turned.wait()).await;
            }
        };
        let feeding = async {
            loop {
                let next = self.outbox.borrow().front().cloned();
                match (next, self.peer.get()) {
                    (Some(message), Some(address)) => {
                        // A message that BTP does not take in time is dropped there, and
                        // here as well: the next one does not wait for it.
                        let _ = btp.send(&message, address).await;
                        self.outbox.borrow_mut().pop_front();
                    }
                    (Some(_), None) => self.outbox.borrow_mut().clear(),
                    (None, _) => self.queued.wait().await,
                }
            }
        };
        let watching = async {
            loop {
                match select(Timer::after(self.patience.check), self.changed.wait()).await {
                    Either::Second(()) => {
                        if !self.wanted(advertised) {
                            return Ended::Window;
                        }
                    }
                    Either::First(()) => {
                        let served = link.borrow().clone();
                        if let Some(served) = served
                            && let Some(reason) = self.idle(&served, matter)
                        {
                            log::info!("letting go of the commissioner on Bluetooth: {reason}");
                            if let Err(error) = announced.release(&served.central).await {
                                log::debug!("the commissioner was not let go of: {error}");
                            }
                            lost(&link);
                        }
                    }
                }
            }
        };
        match select4(incoming, outgoing, feeding, watching).await {
            Either4::First(ended) | Either4::Second(ended) | Either4::Fourth(ended) => ended,
            Either4::Third(never) => never,
        }
    }

    /// The commissioner `central` as the one being served: the first that turns up is, and
    /// another one meanwhile is not (`None`).
    fn admit(
        &self,
        link: &RefCell<Option<Link>>,
        central: &str,
        mtu: Option<u16>,
        matter: &Matter<'_>,
    ) -> Option<Link> {
        let mut link = link.borrow_mut();
        match link.as_mut() {
            Some(known) if known.central == central => {
                if mtu.is_some() {
                    known.mtu = mtu;
                }
            }
            Some(_) => {
                log::debug!("a second commissioner on Bluetooth is not served");
                return None;
            }
            None => {
                let address = self.next_address();
                self.peer.set(Some(address));
                *link = Some(Link {
                    central: central.to_owned(),
                    address,
                    mtu,
                    since: Instant::now(),
                    subscribed: None,
                    fabrics: fabrics(matter),
                });
            }
        }
        link.clone()
    }

    /// Says why the link `ended` is over, where the Bluetooth service of the system is the
    /// likely cause; see the top of this module.
    async fn explain(&self, ended: &Link, announced: &dyn Announced, matter: &Matter<'_>) {
        let Some(lasted) = ended.subscribed.map(|subscribed| subscribed.elapsed()) else {
            return;
        };
        if lasted >= BRIEF_LINK || fabrics(matter) != ended.fabrics {
            return;
        }
        let read = select(
            announced.read_battery_of(&ended.central),
            Timer::after(ANSWER_TIME),
        );
        if matches!(read.await, Either::First(Ok(true))) {
            log::warn!(
                "the Bluetooth connection to a commissioner ended after {}.{} s, before the \
                 pairing was complete. If it is an iPhone or iPad, the Bluetooth service of \
                 this machine (BlueZ) is the reason and it ends every time: BlueZ reads the \
                 battery level, the phone refuses. The remedy, once and as root on this \
                 machine: `matter-rs bluetooth setup`, see \"An iPhone or iPad\" in \
                 doc/pairing-over-bluetooth.md",
                lasted.as_millis() / 1000,
                lasted.as_millis() % 1000 / 100,
            );
        }
    }

    /// Why the commissioner `link` is let go of, if it is.
    fn idle(&self, link: &Link, matter: &Matter<'_>) -> Option<&'static str> {
        let now = Instant::now();
        if !self.btp.is_session_established(link.address) {
            return (now >= link.since + self.patience.handshake)
                .then_some("it set up no transport session");
        }
        if self.btp.timeout() {
            return Some("its transport session timed out");
        }
        let subscribed = link.subscribed?;
        if now < subscribed + self.patience.session {
            return None;
        }
        let peer = Address::Btp(link.address);
        let talks = matter.with_state(|state| {
            state
                .sessions
                .iter()
                .any(|session| session.get_peer_addr() == peer && !session.is_expired())
        });
        (!talks).then_some("it set up no Matter session")
    }
}

/// How many fabrics the node has.
fn fabrics(matter: &Matter<'_>) -> usize {
    matter.with_state(|state| state.fabrics.iter().count())
}

/// The fault the facade names for a radio that could not advertise.
fn fault_of(error: &RadioError) -> BluetoothFault {
    match error {
        RadioError::Unavailable(fault) => *fault,
        _ => BluetoothFault::Failed,
    }
}

impl NetworkSend for &Advertiser {
    async fn send_to(&mut self, data: &[u8], addr: Address) -> Result<(), RsError> {
        if addr.btp().is_none() || addr.btp() != self.peer.get() {
            // The commissioner is gone, and with it everyone who could take the message.
            return Ok(());
        }
        let mut outbox = self.outbox.borrow_mut();
        if outbox.len() < OUTBOX_LIMIT {
            outbox.push_back(data.to_vec());
            drop(outbox);
            self.queued.notify();
        } else {
            log::warn!(
                "a message for the commissioner on Bluetooth is dropped: too many are waiting"
            );
        }
        Ok(())
    }
}
