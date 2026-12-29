//! Bluetooth beside UDP on the one node: the engine side of the radio seam.
//!
//! The node has one transport, and with this module it has two ways out of it: datagrams to
//! IP addresses go to the UDP socket as before, and messages to a Bluetooth address go to
//! rs-matter's implementation of the Bluetooth Transport Protocol (BTP), whose segments the
//! [`Radio`] carries to the device ([`crate::ble`]).
//!
//! **One device at a time.** BTP as rs-matter implements it holds one session, and so does a
//! radio between scanning and connecting. Whoever uses the radio holds the one slot of
//! [`Bluetooth::acquire`]; a second commissioning over Bluetooth waits for it.
//!
//! **Nothing else waits for Bluetooth.** rs-matter sends one message at a time, to whichever
//! peer, and its BTP takes a message only once the one before is on its way, which over a
//! radio takes as long as the device needs to confirm every segment. A message for the device
//! is therefore put into a queue here and handed to BTP by the task of the commissioning
//! ([`Bluetooth::pump`]): the transport is done with it at once, and a lamp on the network
//! that reports a value in that moment is answered as quickly as ever. Messages for a
//! Bluetooth address nobody is connected to are dropped, as a datagram to nowhere is.
//!
//! **Addresses.** rs-matter tells sessions apart by the address of their peer. The address a
//! link gets here is made up, a new one for every link: a radio need not have one to give (a
//! proxy has its own names for devices), and a session that is left over from an earlier
//! link to the same device can then never be taken for the new one.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use embassy_time::{Duration, Instant, Timer};

use matter_rs_engine::{
    BluetoothFault, BluetoothState, Commissionable, CommissionableFilter, Discriminator, Error,
    Medium, ProductId, VendorId, Window,
};
use rs_matter::error::Error as RsError;
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::{Address, BtAddr, NetworkSend};
use rs_matter::utils::futures::{Coalesce as _, Either, select, select4};

use super::gate::{Gate, Permit};
use super::signal::{Notice, Signal};
use crate::ble::{Advertisement, Radio, RadioError, RadioLink, RadioScan};

/// How long a commissioning looks for its device over Bluetooth. A device advertises several
/// times a second for the first half minute after it was switched on and about once a second
/// from then on (Matter Core Specification, "Advertising Interval"), and a radio that shares
/// its antenna with Wi-Fi hears only some of that.
const SCAN_TIME: Duration = Duration::from_secs(30);

/// How long after the first connect to a device a link that dropped is connected again. On a
/// weak link one in a few connections holds for the first seconds, in which nothing is lost
/// yet: the device waits for the next one. A device that is out of reach is given up after
/// that, as one that cannot be connected to is.
const LINK_TIME: Duration = Duration::from_secs(60);

/// How long a commissioning tries over Bluetooth.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BluetoothTimes {
    /// How long it looks for its device.
    pub(crate) scan: Duration,
    /// How long after the first connect a link that dropped before the passcode session
    /// stood is connected again.
    pub(crate) link: Duration,
}

impl Default for BluetoothTimes {
    fn default() -> Self {
        Self {
            scan: SCAN_TIME,
            link: LINK_TIME,
        }
    }
}

/// How many messages wait for the device at most. The commissioner asks one thing at a time
/// and BTP is reliable, so more than a request and an acknowledgement at once is a fault; what
/// does not fit is dropped like a datagram on a full socket.
const OUTBOX_LIMIT: usize = 8;

/// The largest segment a radio is given: the largest packet of the attribute protocol that
/// BTP uses.
const SEGMENT_BUFFER: usize = 512;

/// The Bluetooth side of the node. It exists with the node, with a radio or without.
pub(crate) struct Bluetooth {
    radio: Option<Arc<dyn Radio>>,
    btp: Btp,
    /// The messages rs-matter sent to the connected device that BTP has not taken yet.
    outbox: RefCell<VecDeque<Vec<u8>>>,
    queued: Notice,
    /// The address of the device that is connected.
    peer: Cell<Option<BtAddr>>,
    /// The one slot for whoever scans or is connected.
    slot: Gate,
    links: Cell<u32>,
    times: BluetoothTimes,
}

impl Bluetooth {
    pub(crate) fn new(radio: Option<Arc<dyn Radio>>, times: BluetoothTimes) -> Self {
        Self {
            radio,
            btp: Btp::new(),
            outbox: RefCell::new(VecDeque::new()),
            queued: Notice::new(),
            peer: Cell::new(None),
            slot: Gate::new(1),
            links: Cell::new(0),
            times,
        }
    }

    /// The receiving side for the node's transport.
    pub(crate) fn btp(&self) -> &Btp {
        &self.btp
    }

    /// The radio, when it can be used right now.
    pub(crate) async fn ready(&self) -> Result<Arc<dyn Radio>, BluetoothFault> {
        let Some(radio) = &self.radio else {
            return Err(BluetoothFault::NotSupported);
        };
        match radio.probe().await {
            Ok(()) => Ok(Arc::clone(radio)),
            Err(RadioError::Unavailable(fault)) => Err(fault),
            // A lent radio that went away before it was used is no radio.
            Err(RadioError::RadioLost) => Err(BluetoothFault::NoRemoteRadio),
            Err(error) => {
                log::warn!("the Bluetooth radio cannot be used: {error}");
                Err(BluetoothFault::Failed)
            }
        }
    }

    /// Whether the controller can use Bluetooth right now.
    pub(crate) async fn state(&self) -> BluetoothState {
        match self.ready().await {
            Ok(_) => BluetoothState::Ready,
            Err(fault) => BluetoothState::Unavailable(fault),
        }
    }

    /// Waits for the radio: for the turn of the one who scans or connects next.
    pub(crate) async fn acquire(&self) -> Permit<'_> {
        self.slot.acquire().await
    }

    /// An address for a new link. The first byte marks it as made up here (a locally
    /// administered address); the rest counts the links of this node.
    fn next_address(&self) -> BtAddr {
        let link = self.links.get().wrapping_add(1);
        self.links.set(link);
        let [a, b, c, d] = link.to_be_bytes();
        BtAddr([0x02, 0x00, a, b, c, d])
    }

    /// Carries the messages between rs-matter and the device at the other end of `link`
    /// until the link ends, and says how it ended. `established` is raised when the
    /// handshake of the transport protocol is through.
    ///
    /// The order follows what devices of the reference SDK expect: the handshake request is
    /// written first and the indications are subscribed to after it, because such a device
    /// sends its answer when it is subscribed to
    /// (<https://github.com/project-chip/connectedhomeip/blob/master/src/ble/BLEEndPoint.cpp>).
    pub(crate) async fn pump(
        &self,
        link: &dyn RadioLink,
        address: BtAddr,
        established: &Signal,
    ) -> LinkEnd {
        match self.pump_link(link, address, established).await {
            Ok(()) => LinkEnd {
                why: String::from("the Bluetooth connection to the device timed out"),
                dropped: false,
            },
            Err(PumpError::Radio(error)) => LinkEnd {
                why: error.to_string(),
                dropped: error.may_pass(),
            },
            Err(PumpError::Protocol(error)) => LinkEnd {
                why: format!("the Bluetooth transport failed: {:?}", error.code()),
                dropped: false,
            },
        }
    }

    /// When a device that is connected to now is given up, should its link keep dropping.
    pub(crate) fn link_deadline(&self) -> Instant {
        Instant::now() + self.times.link
    }

    async fn pump_link(
        &self,
        link: &dyn RadioLink,
        address: BtAddr,
        established: &Signal,
    ) -> Result<(), PumpError> {
        let btp = &self.btp;
        let mtu = link.mtu();
        btp.reset();
        btp.set_initiator(true);
        self.outbox.borrow_mut().clear();
        self.peer.set(Some(address));

        let mut buffer = [0_u8; SEGMENT_BUFFER];
        let len = btp.process_outgoing(mtu, &mut buffer)?;
        if len == 0 {
            return Err(PumpError::Radio(RadioError::Failed(String::from(
                "no handshake to begin with",
            ))));
        }
        link.begin(buffer[..len].to_vec()).await?;

        let incoming = async {
            loop {
                let data = link.indication().await?;
                // A radio may report the empty value a characteristic has before the device
                // indicated anything.
                if data.is_empty() {
                    continue;
                }
                btp.process_incoming(mtu, address, &data)?;
                if btp.is_session_established(address) {
                    established.raise();
                }
            }
        };
        let outgoing = async {
            let mut buffer = [0_u8; SEGMENT_BUFFER];
            loop {
                loop {
                    let len = btp.process_outgoing(mtu, &mut buffer)?;
                    if len == 0 {
                        break;
                    }
                    link.write(buffer[..len].to_vec()).await?;
                }
                btp.wait_outgoing().await;
            }
        };
        let feeding = async {
            loop {
                let next = self.outbox.borrow().front().cloned();
                match next {
                    Some(message) => {
                        btp.send(&message, address).await?;
                        self.outbox.borrow_mut().pop_front();
                    }
                    None => self.queued.wait().await,
                }
            }
        };
        let idle = async {
            btp.wait_timeout().await;
            Ok(())
        };
        select4(incoming, outgoing, feeding, idle).coalesce().await
    }

    /// Forgets the link `address`: what was queued for it is dropped and the transport
    /// protocol begins anew with the next link.
    pub(crate) fn close(&self, address: BtAddr) {
        if self.peer.get() == Some(address) {
            self.peer.set(None);
            self.outbox.borrow_mut().clear();
            self.btp.reset();
        }
    }

    /// The commissionable devices that advertise over Bluetooth within `window` and fit
    /// `filter`.
    pub(crate) async fn discover(
        &self,
        filter: CommissionableFilter,
        window: std::time::Duration,
    ) -> Result<Vec<Commissionable>, Error> {
        let radio = self.ready().await.map_err(Error::BluetoothUnavailable)?;
        let end = Instant::now()
            + Duration::from_millis(u64::try_from(window.as_millis()).unwrap_or(u64::MAX));
        let _radio_is_ours = self.acquire().await;
        let mut scan = radio.scan().await.map_err(|error| radio_error(&error))?;
        let mut found = BTreeMap::new();
        loop {
            match select(scan.next(), Timer::at(end)).await {
                Either::First(Ok(sighting)) => {
                    let Some(seen) = Advertisement::parse(&sighting.service_data) else {
                        continue;
                    };
                    let device = commissionable(sighting.peripheral, seen);
                    if filter.fits(&device) {
                        found.insert(device.instance_name.clone(), device);
                    }
                }
                Either::First(Err(error)) => {
                    log::warn!("the Bluetooth scan ended early: {error}");
                    break;
                }
                Either::Second(()) => break,
            }
        }
        if let Err(error) = scan.stop().await {
            log::debug!("the Bluetooth scan was not stopped cleanly: {error}");
        }
        Ok(found.into_values().collect())
    }
}

/// A device seen over Bluetooth as the facade lists it.
fn commissionable(peripheral: String, seen: Advertisement) -> Commissionable {
    Commissionable {
        instance_name: peripheral,
        addresses: Vec::new(),
        discriminator: seen.discriminator,
        // Zero says that the device does not tell.
        vendor_id: (seen.vendor_id != 0).then(|| VendorId::new(seen.vendor_id)),
        product_id: (seen.product_id != 0).then(|| ProductId::new(seen.product_id)),
        device_type: None,
        device_name: None,
        window: Window::Basic,
        medium: Medium::Bluetooth,
    }
}

/// The facade's error for a radio that failed outside a commissioning.
pub(crate) fn radio_error(error: &RadioError) -> Error {
    match error {
        RadioError::Unavailable(fault) => Error::BluetoothUnavailable(*fault),
        other => Error::Engine(other.to_string()),
    }
}

/// How a link ended.
pub(crate) struct LinkEnd {
    pub(crate) why: String,
    /// Whether the link dropped: the radio and the device are still there, and connecting
    /// again may do. A device that says nothing on a link that holds, or breaks the
    /// protocol, would do so on the next link too.
    pub(crate) dropped: bool,
}

enum PumpError {
    Radio(RadioError),
    Protocol(RsError),
}

impl From<RadioError> for PumpError {
    fn from(error: RadioError) -> Self {
        Self::Radio(error)
    }
}

impl From<RsError> for PumpError {
    fn from(error: RsError) -> Self {
        Self::Protocol(error)
    }
}

impl NetworkSend for &Bluetooth {
    async fn send_to(&mut self, data: &[u8], addr: Address) -> Result<(), RsError> {
        if addr.btp().is_none() || addr.btp() != self.peer.get() {
            // The link is gone, and with it everyone who could take the message.
            return Ok(());
        }
        let mut outbox = self.outbox.borrow_mut();
        if outbox.len() < OUTBOX_LIMIT {
            outbox.push_back(data.to_vec());
            drop(outbox);
            self.queued.notify();
        } else {
            log::warn!("a message for the device on Bluetooth is dropped: too many are waiting");
        }
        Ok(())
    }
}

/// The search of a commissioning for its device over Bluetooth: one scan after the other
/// until the time is over, each ended before a device it saw is connected to. It holds the
/// radio for as long as it exists.
pub(crate) struct Hunt<'a> {
    bluetooth: &'a Bluetooth,
    radio: Arc<dyn Radio>,
    discriminator: Discriminator,
    scan: Option<Box<dyn RadioScan>>,
    /// The devices given out so far.
    tried: Vec<String>,
    end: Instant,
    _radio_is_ours: Permit<'a>,
}

impl<'a> Hunt<'a> {
    /// Begins a search with `radio`, which was `permit`ted to this commissioning. Nothing
    /// is scanned before the first [`Hunt::next`].
    pub(crate) fn new(
        bluetooth: &'a Bluetooth,
        radio: Arc<dyn Radio>,
        permit: Permit<'a>,
        discriminator: Discriminator,
    ) -> Self {
        Self {
            bluetooth,
            radio,
            discriminator,
            scan: None,
            tried: Vec::new(),
            end: Instant::now() + bluetooth.times.scan,
            _radio_is_ours: permit,
        }
    }

    pub(crate) fn radio(&self) -> Arc<dyn Radio> {
        Arc::clone(&self.radio)
    }

    /// The next device with the discriminator of the pairing code that was not given out
    /// before; `None` when the time is over. The future may be dropped and the call
    /// repeated.
    pub(crate) async fn next(&mut self) -> Result<Option<String>, RadioError> {
        loop {
            if Instant::now() >= self.end {
                self.stop().await;
                return Ok(None);
            }
            if self.scan.is_none() {
                self.scan = Some(self.radio.scan().await?);
                log::debug!("scanning for a commissionable device over Bluetooth");
            }
            let Some(scan) = self.scan.as_mut() else {
                continue;
            };
            let sighting = match select(scan.next(), Timer::at(self.end)).await {
                Either::First(sighting) => sighting?,
                Either::Second(()) => continue,
            };
            let fits = Advertisement::parse(&sighting.service_data)
                .is_some_and(|seen| self.discriminator.fits(seen.discriminator));
            if fits && !self.tried.contains(&sighting.peripheral) {
                self.tried.push(sighting.peripheral.clone());
                return Ok(Some(sighting.peripheral));
            }
        }
    }

    /// Stops the scan in progress, if any.
    pub(crate) async fn stop(&mut self) {
        if let Some(scan) = self.scan.take()
            && let Err(error) = scan.stop().await
        {
            log::debug!("the Bluetooth scan was not stopped cleanly: {error}");
        }
    }

    /// A new address for a link to a device this search found.
    pub(crate) fn link_address(&self) -> BtAddr {
        self.bluetooth.next_address()
    }
}
