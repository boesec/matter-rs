//! Firmware updates for the devices of the controller: the node as an OTA provider for one
//! device and one version at a time.
//!
//! A device fetches an update itself. What the controller does is tell it that this node has
//! one, and then be the provider the device asks: the OTA Software Update Provider cluster
//! on the root endpoint answers its questions, and the image goes to it over BDX. Both are
//! rs-matter's; what is here decides what they answer.
//!
//! - [`Updates`] is the one update in progress, on the engine thread. The cluster
//!   ([`Registry`]) and the transfer ([`Transfers`]) look into it and note what the device
//!   did; nothing is offered and nothing is sent unless it says so, to the one node it names.
//! - [`run`] is the task of an update: it checks the image, lets the device in, tells it,
//!   and follows what the cluster and the transfer note until the update has ended. It is
//!   the only one that reports to the product.
//! - A [`Ticket`] is the update for as long as its task lives: when it is dropped, however
//!   that comes about, nothing is offered any more, a transfer in progress is broken off and
//!   the device has no access to the provider any longer.
//!
//! The cluster is listed on the root endpoint while the controller is started, and only
//! then: a node without a controller is no provider. No device type is added for it; the
//! devices are told where to ask, they do not look for a provider.
//!
//! What a device needs on this node is the right to invoke the cluster. It gets it as an
//! entry in the access control list of the controller's fabric, for its node id and that one
//! cluster, for the time of its update. The entry lives in memory: should something else
//! store the fabric meanwhile and the process end before the update does, the entry that
//! comes back with the fabric is removed when the controller starts.
//!
//! An update ends when the device is seen to run the new version, and a device may say so
//! itself only later, once it is sure that the new version stays. So that it can, a device
//! that was updated and has not said so yet keeps its entry a while longer ([`Late`]): until
//! it has, and for [`NOTICE_GRACE`] at most. Nothing is offered or sent to it on the
//! strength of that. One device at most is waited for like this, and [`watch`] ends it.
//!
//! Timers: the task of an update sleeps on a timer of its own while it waits for the
//! device, and [`watch`] on another while a device may still say that it is updated,
//! each one entry of the timer queue (see [`super::MAX_TIMERS`]). What it asks the device
//! meanwhile runs in a slot like every other request.

use std::cell::{Cell, RefCell};
use std::num::NonZeroU8;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use embassy_time::{Instant, Timer};
use matter_rs_engine::update::MAX_READ_LEN;
use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, AttributeReport, ClusterId, CommandId,
    CommandPath, ControllerEvent, DeviceFirmware, DigestAlgorithm, EndpointId, Error, ImageDigest,
    ImageFault, ImageHeader, ImageSource, InvokeResult, NodeId, PeerStatus, ProductId,
    ROOT_ENDPOINT, RequestorState, Status, UpdateEnd, UpdateRequest, UpdateStep, Value, VendorId,
};
use rs_matter::Matter;
use rs_matter::acl::{AclEntry, AuthMode, Target};
use rs_matter::bdx::{Bdx, BdxHandler, BdxResponder, BdxStatus};
use rs_matter::crypto::{Crypto, CryptoSensitive, Digest};
use rs_matter::dm::clusters::ota_prov::{
    ClusterAsyncHandler, OtaApplyOutcome, OtaImageMeta, OtaImagesRegistry, OtaProviderHandler,
    OtaQueryOutcome, OtaRequestorId,
};
use rs_matter::dm::{Cluster, Privilege};
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::respond::ExchangeHandler;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::session::SessionMode;
use rs_matter::utils::futures::{Either, select, select3};

use super::interact::Link;
use super::signal::{Notice, Signal};

/// The OTA Software Update Provider cluster as this node serves it on its root endpoint.
pub(crate) const CLUSTER: Cluster<'static> =
    <OtaProviderHandler<'static, Registry> as ClusterAsyncHandler>::CLUSTER;
const OTA_PROVIDER: u32 = CLUSTER.id;
const OTA_REQUESTOR: ClusterId = ClusterId::new(0x002A);
const ANNOUNCE_OTA_PROVIDER: CommandId = CommandId::new(0x00);
const UPDATE_POSSIBLE: AttributeId = AttributeId::new(0x0001);
const UPDATE_STATE: AttributeId = AttributeId::new(0x0002);
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const VENDOR_ID: AttributeId = AttributeId::new(0x0002);
const PRODUCT_ID: AttributeId = AttributeId::new(0x0004);
const SOFTWARE_VERSION: AttributeId = AttributeId::new(0x0009);
const GENERAL_DIAGNOSTICS: ClusterId = ClusterId::new(0x0033);
const REBOOT_COUNT: AttributeId = AttributeId::new(0x0001);

/// `AnnouncementReason` of `AnnounceOTAProvider`: an update is available. A device that is
/// told so asks soon; told nothing in particular it may take a day.
const UPDATE_AVAILABLE: u8 = 1;

/// How long the token of an update is: the most the cluster allows.
const TOKEN_LEN: usize = 32;

/// How long the version text of an offer may be (`SoftwareVersionString`).
const MAX_VERSION_TEXT: usize = 64;

/// How often a device that was told to apply an image is asked what it runs, while it has
/// not said so itself.
const APPLY_POLL: Duration = Duration::from_secs(5);

/// How long a device that runs the version of its update may still say so itself. A device
/// that watches its new version for a minute or two first, and comes back when it did not
/// reach this node at once, is well within it.
pub(crate) const NOTICE_GRACE: Duration = Duration::from_secs(10 * 60);

/// After how many pieces of an image that is checked the task lets the thread do other
/// things: about a megabyte.
const PIECES_PER_TURN: u32 = 256;

/// How the transfer of the image stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Transfer {
    NotBegun,
    Running,
    Done,
    /// The device ended it, or stopped answering.
    Broken,
    /// The image could not be read any more.
    SourceFailed(String),
}

/// What the provider offers, and what the device did with it so far.
struct Offer {
    fabric: NonZeroU8,
    vendor_id: u16,
    product_id: u16,
    version: u32,
    version_text: String,
    /// The name the image is fetched under, drawn for this update.
    designator: String,
    token: [u8; TOKEN_LEN],
    image: Arc<dyn ImageSource>,
    size: u64,
    /// Whether the device asked and was offered the image.
    asked: bool,
    transfer: Transfer,
    /// How many bytes of the file the device has been sent.
    sent: u64,
    /// The version the device says it runs after it applied the image.
    applied: Option<u32>,
    /// When the device last did something with the offer.
    last: Instant,
}

/// The update in progress.
struct Slot {
    id: u64,
    node: NodeId,
    /// Raised when the product cancels the update.
    cancel: Rc<Signal>,
    /// Raised when the controller's fabric is gone.
    interrupt: Rc<Signal>,
    /// Raised to end the transfer in progress.
    stop_transfer: Rc<Signal>,
    /// Whether the device was told to apply the image: the update cannot be taken back.
    applying: Rc<Cell<bool>>,
    /// Whether the controller forgot the node meanwhile.
    forgotten: bool,
    offer: Option<Offer>,
}

/// A device that was updated and has not said so itself yet.
struct Late {
    fabric: NonZeroU8,
    node: NodeId,
    token: [u8; TOKEN_LEN],
    /// Until when it may.
    until: Instant,
}

/// The update of the controller that is in progress, if one is: what the provider cluster
/// and the transfer answer from.
pub(crate) struct Updates {
    slot: RefCell<Option<Slot>>,
    /// The device of the last update, while it may still say that it is applied.
    late: RefCell<Option<Late>>,
    /// How long it may.
    grace: Duration,
    /// Given whenever `late` is another one.
    late_changed: Notice,
    /// Given whenever the device did something with the offer.
    moved: Notice,
    begun: Cell<u64>,
}

/// A transfer that begins: the update it belongs to, the image, its size and what ends it.
type BegunTransfer = (u64, Arc<dyn ImageSource>, u64, Rc<Signal>);

/// What the task of an update holds of it.
pub(crate) struct Begun {
    id: u64,
    cancel: Rc<Signal>,
    interrupt: Rc<Signal>,
    /// Whether the device was told to apply the image. Shared with the slot, so that the
    /// task reads it while it looks at the offer.
    applying: Rc<Cell<bool>>,
    /// Whether the update ended with the device running its version.
    updated: Cell<bool>,
}

impl Updates {
    pub(crate) fn new() -> Self {
        Self::with_grace(NOTICE_GRACE)
    }

    /// As [`new`](Self::new), for devices that may say for `grace` that they are updated.
    pub(crate) fn with_grace(grace: Duration) -> Self {
        Self {
            slot: RefCell::new(None),
            late: RefCell::new(None),
            grace,
            late_changed: Notice::new(),
            moved: Notice::new(),
            begun: Cell::new(0),
        }
    }

    /// Begins the update of `node`, when none is in progress.
    pub(crate) fn begin(&self, node: NodeId) -> Result<Begun, Error> {
        let mut slot = self.slot.borrow_mut();
        if let Some(slot) = &*slot {
            return Err(Error::UpdateInProgress(slot.node));
        }
        let id = self.begun.get() + 1;
        self.begun.set(id);
        let begun = Begun {
            id,
            cancel: Rc::new(Signal::new()),
            interrupt: Rc::new(Signal::new()),
            applying: Rc::new(Cell::new(false)),
            updated: Cell::new(false),
        };
        *slot = Some(Slot {
            id,
            node,
            cancel: Rc::clone(&begun.cancel),
            interrupt: Rc::clone(&begun.interrupt),
            stop_transfer: Rc::new(Signal::new()),
            applying: Rc::clone(&begun.applying),
            forgotten: false,
            offer: None,
        });
        Ok(begun)
    }

    /// Cancels the update of `node`.
    pub(crate) fn cancel(&self, node: NodeId) -> Result<(), Error> {
        match &*self.slot.borrow() {
            Some(slot)
                if slot.node == node && !slot.cancel.is_raised() && !slot.interrupt.is_raised() =>
            {
                if slot.applying.get() {
                    return Err(Error::UpdateNotCancellable(node));
                }
                slot.cancel.raise();
                slot.stop_transfer.raise();
                Ok(())
            }
            _ => Err(Error::NoUpdate(node)),
        }
    }

    /// The controller's fabric is gone: the update in progress ends, and nobody is waited
    /// for.
    pub(crate) fn interrupt(&self) {
        self.stop_waiting();
        if let Some(slot) = &*self.slot.borrow() {
            slot.interrupt.raise();
            slot.stop_transfer.raise();
        }
    }

    /// Takes the update `begun` out: nothing is offered and nothing is sent any more. A
    /// device that runs the version of the update may still say so for a while, unless it
    /// has already.
    fn end(&self, begun: &Begun) {
        let mut slot = self.slot.borrow_mut();
        if slot.as_ref().is_some_and(|slot| slot.id == begun.id)
            && let Some(slot) = slot.take()
        {
            slot.stop_transfer.raise();
            if let Some(offer) = slot.offer
                && begun.updated.get()
                && !slot.forgotten
                && offer.applied.is_none()
            {
                *self.late.borrow_mut() = Some(Late {
                    fabric: offer.fabric,
                    node: slot.node,
                    token: offer.token,
                    until: after(Instant::now(), self.grace),
                });
                self.late_changed.notify();
            }
        }
    }

    /// Nobody is waited for any more.
    pub(crate) fn stop_waiting(&self) {
        *self.late.borrow_mut() = None;
        self.late_changed.notify();
    }

    /// `node` is not the controller's any more: it is not waited for, now or at the end of
    /// an update of it.
    pub(crate) fn forget(&self, node: NodeId) {
        if let Some(slot) = self.slot.borrow_mut().as_mut()
            && slot.node == node
        {
            slot.forgotten = true;
        }
        if self.late_node() == Some(node) {
            self.stop_waiting();
        }
    }

    /// The device that may still say that it is updated.
    fn late_node(&self) -> Option<NodeId> {
        self.late.borrow().as_ref().map(|late| late.node)
    }

    /// Until when a device may still say that it is updated, when there is one. One whose
    /// time is over at `now` is not waited for any more.
    fn late_until(&self, now: Instant) -> Option<Instant> {
        let mut late = self.late.borrow_mut();
        late.take_if(|late| late.until <= now);
        late.as_ref().map(|late| late.until)
    }

    /// Whether `node` has business with the provider cluster: the device of the update that
    /// is offered, and the one that may still say that it is updated.
    fn lets_in(&self, node: u64) -> bool {
        self.late_node().is_some_and(|late| late.raw() == node)
            || self
                .slot
                .borrow()
                .as_ref()
                .is_some_and(|slot| slot.node.raw() == node && slot.offer.is_some())
    }

    /// Looks at the update `id`, or changes it; `None` when it is not the one in progress.
    fn with<T>(&self, id: u64, look: impl FnOnce(&mut Slot) -> T) -> Option<T> {
        self.slot
            .borrow_mut()
            .as_mut()
            .filter(|slot| slot.id == id)
            .map(look)
    }

    /// The offer for `requestor`, when the update in progress is its own and it may still
    /// be given something. Once the device was told to apply, only `late` questions find it.
    fn offer_of(
        slot: &mut Option<Slot>,
        fabric: NonZeroU8,
        node: u64,
        late: bool,
    ) -> Option<&mut Slot> {
        slot.as_mut().filter(|slot| {
            slot.node.raw() == node
                && !slot.interrupt.is_raised()
                && (late || !slot.applying.get())
                && slot
                    .offer
                    .as_ref()
                    .is_some_and(|offer| offer.fabric == fabric)
        })
    }

    /// Answers `QueryImage`.
    fn query<'b>(
        &self,
        requestor: OtaRequestorId,
        vendor_id: u16,
        product_id: u16,
        current_version: u32,
        buf: &'b mut [u8],
    ) -> OtaQueryOutcome<'b> {
        let mut slot = self.slot.borrow_mut();
        let Some(slot) = Self::offer_of(&mut slot, requestor.fab_idx, requestor.node_id, false)
        else {
            return OtaQueryOutcome::NotAvailable;
        };
        if slot.cancel.is_raised() {
            return OtaQueryOutcome::NotAvailable;
        }
        let Some(offer) = slot.offer.as_mut() else {
            return OtaQueryOutcome::NotAvailable;
        };
        if offer.vendor_id != vendor_id
            || offer.product_id != product_id
            || current_version >= offer.version
        {
            log::debug!(
                "the device that is updated asked as product {vendor_id:#06x}/{product_id:#06x} \
                 with version {current_version}: nothing for it"
            );
            return OtaQueryOutcome::NotAvailable;
        }
        let text = offer.version_text.len();
        let name = text + offer.designator.len();
        let end = name + TOKEN_LEN;
        if buf.len() < end {
            return OtaQueryOutcome::NotAvailable;
        }
        buf[..text].copy_from_slice(offer.version_text.as_bytes());
        buf[text..name].copy_from_slice(offer.designator.as_bytes());
        buf[name..end].copy_from_slice(&offer.token);
        let buf: &'b [u8] = buf;
        let (Ok(version_str), Ok(file_designator)) = (
            core::str::from_utf8(&buf[..text]),
            core::str::from_utf8(&buf[text..name]),
        ) else {
            return OtaQueryOutcome::NotAvailable;
        };
        offer.asked = true;
        offer.last = Instant::now();
        let version = offer.version;
        self.moved.notify();
        OtaQueryOutcome::Available(OtaImageMeta {
            version,
            version_str,
            file_designator,
            update_token: &buf[name..end],
            user_consent_needed: false,
        })
    }

    /// Answers `ApplyUpdateRequest`.
    fn apply(&self, requestor: OtaRequestorId, token: &[u8], new_version: u32) -> OtaApplyOutcome {
        let mut slot = self.slot.borrow_mut();
        let Some(slot) = Self::offer_of(&mut slot, requestor.fab_idx, requestor.node_id, true)
        else {
            return OtaApplyOutcome::Discontinue;
        };
        let cancelled = slot.cancel.is_raised();
        let Some(offer) = slot.offer.as_mut() else {
            return OtaApplyOutcome::Discontinue;
        };
        if cancelled || offer.token != token || offer.version != new_version {
            return OtaApplyOutcome::Discontinue;
        }
        offer.last = Instant::now();
        slot.applying.set(true);
        self.moved.notify();
        OtaApplyOutcome::Proceed { delay_secs: 0 }
    }

    /// Takes `NotifyUpdateApplied`.
    fn applied(&self, requestor: OtaRequestorId, token: &[u8], software_version: u32) {
        let said = self.late.borrow_mut().take_if(|late| {
            late.fabric == requestor.fab_idx
                && late.node.raw() == requestor.node_id
                && late.token == token
        });
        if let Some(late) = said {
            log::debug!(
                "node {} says that its update is applied: version {software_version}",
                late.node
            );
            self.late_changed.notify();
            return;
        }
        let mut slot = self.slot.borrow_mut();
        let Some(slot) = Self::offer_of(&mut slot, requestor.fab_idx, requestor.node_id, true)
        else {
            return;
        };
        if let Some(offer) = slot.offer.as_mut().filter(|offer| offer.token == token) {
            offer.applied = Some(software_version);
            offer.last = Instant::now();
            self.moved.notify();
        }
    }

    /// Whether `peer` may fetch the file named `designator` now.
    fn serves(&self, peer: Option<(NonZeroU8, u64)>, designator: &[u8]) -> bool {
        let Some((fabric, node)) = peer else {
            return false;
        };
        let mut slot = self.slot.borrow_mut();
        Self::offer_of(&mut slot, fabric, node, false).is_some_and(|slot| {
            !slot.cancel.is_raised()
                && slot.offer.as_ref().is_some_and(|offer| {
                    offer.asked
                        && offer.transfer != Transfer::Running
                        && offer.designator.as_bytes() == designator
                })
        })
    }

    /// Begins the transfer to `peer`: the update it belongs to, the image and what ends it.
    fn begin_transfer(
        &self,
        peer: Option<(NonZeroU8, u64)>,
        designator: &[u8],
    ) -> Option<BegunTransfer> {
        if !self.serves(peer, designator) {
            return None;
        }
        let mut slot = self.slot.borrow_mut();
        let slot = slot.as_mut()?;
        let stop = Rc::clone(&slot.stop_transfer);
        let offer = slot.offer.as_mut()?;
        offer.transfer = Transfer::Running;
        offer.last = Instant::now();
        self.moved.notify();
        Some((slot.id, Arc::clone(&offer.image), offer.size, stop))
    }

    /// Notes what became of the transfer of the update `id`.
    fn note_transfer(&self, id: u64, sent: Option<u64>, transfer: Option<Transfer>) {
        let noted = self.with(id, |slot| {
            if let Some(offer) = slot.offer.as_mut() {
                if let Some(sent) = sent {
                    offer.sent = sent;
                }
                if let Some(transfer) = transfer {
                    offer.transfer = transfer;
                }
                offer.last = Instant::now();
            }
        });
        if noted.is_some() {
            self.moved.notify();
        }
    }
}

/// The answers of the OTA Software Update Provider cluster: what the update in progress
/// says, and "not available" for everybody else.
pub(crate) struct Registry(pub(crate) Rc<Updates>);

impl OtaImagesRegistry for Registry {
    async fn query<'b>(
        &self,
        requestor: OtaRequestorId,
        vendor_id: u16,
        product_id: u16,
        current_version: u32,
        _requestor_can_consent: bool,
        buf: &'b mut [u8],
    ) -> OtaQueryOutcome<'b> {
        self.0
            .query(requestor, vendor_id, product_id, current_version, buf)
    }

    async fn apply(
        &self,
        requestor: OtaRequestorId,
        update_token: &[u8],
        new_version: u32,
    ) -> OtaApplyOutcome {
        self.0.apply(requestor, update_token, new_version)
    }

    async fn applied(&self, requestor: OtaRequestorId, update_token: &[u8], software_version: u32) {
        self.0.applied(requestor, update_token, software_version);
    }
}

/// Whether the provider cluster is asked: the root endpoint, that cluster.
pub(crate) fn serves(endpoint: u16, cluster: u32) -> bool {
    endpoint == ROOT_ENDPOINT.raw() && cluster == OTA_PROVIDER
}

/// The node's answer to a BDX transfer somebody opens: the image of the update in progress
/// for the device that is updated, and a refusal for everybody and everything else.
pub(crate) struct Transfers<'a> {
    pub(crate) matter: &'a Matter<'a>,
    pub(crate) updates: Rc<Updates>,
}

impl ExchangeHandler for Transfers<'_> {
    async fn handle(&self, exchange: Exchange<'_>) -> Result<(), RsError> {
        let session = exchange.id().session_id();
        // Who asks: a node of a fabric, over a session of its own.
        let peer = self.matter.with_state(|state| {
            let session = state.sessions.get(session)?;
            match (session.get_session_mode(), session.get_peer_node_id()) {
                (SessionMode::Case { fab_idx, .. }, Some(node)) => Some((*fab_idx, node)),
                _ => None,
            }
        });
        Bdx::new(Download {
            updates: &self.updates,
            peer,
        })
        .handle(exchange)
        .await
    }
}

/// One transfer somebody asks for.
struct Download<'a> {
    updates: &'a Updates,
    peer: Option<(NonZeroU8, u64)>,
}

/// Why a transfer did not get to its end.
enum Failed {
    /// The device ended it, or the message did not get through.
    Peer(RsError),
    /// The image could not be read.
    Source(String),
}

impl Download<'_> {
    /// Sends the image from `start` on, block by block as the device asks for them.
    async fn send(
        &self,
        id: u64,
        responder: rs_matter::bdx::BdxDownloadResponder<'_>,
        image: &dyn ImageSource,
        size: u64,
        start: u64,
    ) -> Result<(), Failed> {
        let block = responder
            .max_block_size()
            .map_err(Failed::Peer)?
            .clamp(1, MAX_READ_LEN);
        let mut buffer = vec![0_u8; block];
        let mut writer = responder
            .reply(&mut buffer, Some(size - start))
            .await
            .map_err(Failed::Peer)?;
        let mut offset = start;
        loop {
            let wanted = usize::try_from(size - offset)
                .unwrap_or(usize::MAX)
                .min(writer.max_block_size());
            if wanted == 0 {
                break;
            }
            let mut filled = 0;
            while filled < wanted {
                let piece = &mut writer.block_buf()[filled..wanted];
                match image.read_at(offset + filled as u64, piece).await {
                    Ok(0) => {
                        return Err(Failed::Source(String::from(
                            "the image ended before its size",
                        )));
                    }
                    Ok(count) => filled += count.min(wanted - filled),
                    Err(error) => return Err(Failed::Source(error.0)),
                }
            }
            writer.commit(filled).await.map_err(Failed::Peer)?;
            offset += filled as u64;
            self.updates.note_transfer(id, Some(offset), None);
        }
        writer.finish().await.map_err(Failed::Peer)
    }
}

impl BdxHandler for Download<'_> {
    async fn handles(&self, responder: &BdxResponder<'_>) -> bool {
        matches!(responder, BdxResponder::Download(_))
            && self.updates.serves(self.peer, responder.fd())
    }

    async fn handle(&self, responder: BdxResponder<'_>) -> Result<(), RsError> {
        let responder = match responder {
            BdxResponder::Download(responder) => responder,
            other => return other.reject(BdxStatus::FileDesignatorUnknown).await,
        };
        let start = responder.start_offset();
        let Some((id, image, size, stop)) = self.updates.begin_transfer(self.peer, responder.fd())
        else {
            return responder.reject(BdxStatus::FileDesignatorUnknown).await;
        };
        if start > size {
            self.updates
                .note_transfer(id, None, Some(Transfer::NotBegun));
            return responder.reject(BdxStatus::StartOffsetNotSupported).await;
        }
        self.updates.note_transfer(id, Some(start), None);
        let sending = self.send(id, responder, &*image, size, start);
        let (transfer, result) = match select(stop.wait(), sending).await {
            // The update ended or was told to end the transfer: the device is sent nothing
            // more and finds out by the silence.
            Either::First(()) => (Transfer::Broken, Err(ErrorCode::Invalid.into())),
            Either::Second(Ok(())) => (Transfer::Done, Ok(())),
            Either::Second(Err(Failed::Peer(error))) => {
                log::debug!("the transfer of an update broke off: {:?}", error.code());
                (Transfer::Broken, Err(error))
            }
            Either::Second(Err(Failed::Source(reason))) => (
                Transfer::SourceFailed(reason),
                Err(ErrorCode::Invalid.into()),
            ),
        };
        self.updates.note_transfer(id, None, Some(transfer));
        result
    }
}

/// Takes every entry out of the access control list of `fabric` that lets a node invoke
/// the provider cluster and nothing else: what an update left behind, or what came back
/// with a fabric that was stored during one.
pub(crate) fn revoke(matter: &Matter<'_>, fabric: NonZeroU8) {
    revoke_unless(matter, fabric, |_| false);
}

/// As [`revoke`], except for the nodes `updates` has business with.
pub(crate) fn sweep(matter: &Matter<'_>, fabric: NonZeroU8, updates: &Updates) {
    revoke_unless(matter, fabric, |node| updates.lets_in(node));
}

fn revoke_unless(matter: &Matter<'_>, fabric: NonZeroU8, stays: impl Fn(u64) -> bool) {
    let over = |entry: &AclEntry| {
        let stays = entry
            .subjects()
            .into_option()
            .is_some_and(|nodes| !nodes.is_empty() && nodes.iter().all(|node| stays(*node)));
        is_grant(entry) && !stays
    };
    matter.with_state(|state| {
        let Ok(fabric) = state.fabrics.fabric_mut(fabric) else {
            return;
        };
        loop {
            let found = fabric.acl_iter().position(over);
            let Some(index) = found else {
                break;
            };
            if fabric.acl_remove(index).is_err() {
                break;
            }
        }
    });
}

/// Whether `entry` is one an update made.
fn is_grant(entry: &AclEntry) -> bool {
    let provider_only = entry.targets().into_option().is_some_and(|targets| {
        !targets.is_empty()
            && targets.iter().all(|target| {
                target.cluster == Some(OTA_PROVIDER) && target.endpoint == Some(ROOT_ENDPOINT.raw())
            })
    });
    entry.privilege() == Privilege::OPERATE && entry.auth_mode() == AuthMode::Case && provider_only
}

/// Lets `node` invoke the provider cluster.
fn grant(matter: &Matter<'_>, fabric: NonZeroU8, node: NodeId) -> Result<(), Error> {
    let full = || Error::CapacityExceeded {
        what: "access control entries of the controller's fabric",
    };
    let mut entry = AclEntry::new(None, Privilege::OPERATE, AuthMode::Case);
    entry.add_subject(node.raw()).map_err(|_| full())?;
    entry
        .add_target(Target::new(
            Some(ROOT_ENDPOINT.raw()),
            Some(OTA_PROVIDER),
            None,
        ))
        .map_err(|_| full())?;
    matter.with_state(|state| {
        state
            .fabrics
            .fabric_mut(fabric)
            .map_err(|_| Error::FabricMissing)?
            .acl_add(entry)
            .map(|_| ())
            .map_err(|_| full())
    })
}

/// The update for as long as its task lives.
pub(crate) struct Ticket<'t, C> {
    link: Link<'t, C>,
    begun: Begun,
    node: NodeId,
}

impl<'t, C> Ticket<'t, C> {
    pub(crate) fn new(link: Link<'t, C>, begun: Begun, node: NodeId) -> Self {
        Self { link, begun, node }
    }
}

impl<C> Drop for Ticket<'_, C> {
    fn drop(&mut self) {
        let controller = self.link.controller;
        controller.updates.end(&self.begun);
        if let Some(fabric) = controller.hidden_fabric() {
            sweep(self.link.matter, fabric, &controller.updates);
        }
    }
}

/// Takes the access of a device that may still say that it is updated away again, when it
/// has said so and when its time is over; never completes.
pub(crate) async fn watch<C>(link: Link<'_, C>) {
    let updates = &link.controller.updates;
    loop {
        let until = updates.late_until(Instant::now());
        if let Some(fabric) = link.controller.hidden_fabric() {
            sweep(link.matter, fabric, updates);
        }
        match until {
            Some(until) if until < Instant::MAX => {
                select(Timer::at(until), updates.late_changed.wait()).await;
            }
            _ => updates.late_changed.wait().await,
        }
    }
}

/// What the engine found when it looked at the device.
struct Device {
    requestor: EndpointId,
    firmware: DeviceFirmware,
    possible: bool,
    state: RequestorState,
    /// How often the device had started, when it says so.
    reboots: Option<u64>,
}

fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::U8(value) => Some(u64::from(*value)),
        Value::U16(value) => Some(u64::from(*value)),
        Value::U32(value) => Some(u64::from(*value)),
        Value::U64(value) => Some(*value),
        _ => None,
    }
}

/// The value the device reported for an attribute of a cluster, and the endpoint it is on.
fn reported(
    reports: &[AttributeReport],
    cluster: ClusterId,
    attribute: AttributeId,
) -> Option<(EndpointId, &Value)> {
    reports.iter().find_map(|report| {
        let path = report.path;
        match &report.outcome {
            AttributeOutcome::Value { value, .. }
                if path.cluster == cluster && path.attribute == attribute =>
            {
                Some((path.endpoint, value))
            }
            _ => None,
        }
    })
}

fn number(reports: &[AttributeReport], cluster: ClusterId, attribute: AttributeId) -> Option<u64> {
    reported(reports, cluster, attribute).and_then(|(_, value)| unsigned(value))
}

fn requestor_state(reports: &[AttributeReport]) -> RequestorState {
    number(reports, OTA_REQUESTOR, UPDATE_STATE)
        .and_then(|raw| u8::try_from(raw).ok())
        .map_or(RequestorState::Unknown, RequestorState::from_raw)
}

fn to_embassy(duration: Duration) -> embassy_time::Duration {
    embassy_time::Duration::from_millis(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

/// `at` plus `duration`, or the end of time.
fn after(at: Instant, duration: Duration) -> Instant {
    at.checked_add(to_embassy(duration)).unwrap_or(Instant::MAX)
}

fn is_sha256(algorithm: u8, len: usize) -> Result<(), ImageFault> {
    if DigestAlgorithm::from_iana(algorithm) == Some(DigestAlgorithm::Sha256)
        && len == DigestAlgorithm::Sha256.digest_len()
    {
        Ok(())
    } else {
        Err(ImageFault::DigestUnsupported { algorithm })
    }
}

/// Lets the other jobs of the thread have their turn once.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return std::task::Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
    .await;
}

/// One update while its task runs.
struct Run<'a, 't, C> {
    link: Link<'t, C>,
    ticket: &'a Ticket<'t, C>,
    request: &'a UpdateRequest,
    /// How often a wait may still be prolonged.
    extensions: Cell<u8>,
    /// The hundredths of the image that were reported as sent.
    hundredths: Cell<u64>,
    /// Whether the end of the transfer was reported.
    whole: Cell<bool>,
}

/// Carries out the update `ticket` stands for and says how it ended.
///
/// # Errors
///
/// [`Error::CapacityExceeded`] when the access control list of the controller's fabric has
/// no room for the device.
pub(crate) async fn run<C: Crypto>(
    ticket: &Ticket<'_, C>,
    request: &UpdateRequest,
) -> Result<UpdateEnd, Error> {
    let run = Run {
        link: ticket.link,
        ticket,
        request,
        extensions: Cell::new(request.timing.extensions),
        hundredths: Cell::new(0),
        whole: Cell::new(false),
    };
    let end = match run.steps().await? {
        Ok(end) | Err(end) => end,
    };
    ticket
        .begun
        .updated
        .set(matches!(end, UpdateEnd::Updated { .. }));
    log::info!("the update of node {} ended: {end}", ticket.node);
    Ok(end)
}

impl<C: Crypto> Run<'_, '_, C> {
    fn updates(&self) -> &Updates {
        &self.link.controller.updates
    }

    fn node(&self) -> NodeId {
        self.ticket.node
    }

    fn emit(&self, event: ControllerEvent) {
        self.link.controller.emit(event);
    }

    fn begin(&self, step: UpdateStep) {
        self.emit(ControllerEvent::UpdateStep {
            node: self.node(),
            step,
        });
    }

    /// How the update has ended from outside, when it has. An update the device was told to
    /// apply cannot be cancelled any more.
    fn ended(&self) -> Option<UpdateEnd> {
        let begun = &self.ticket.begun;
        if begun.interrupt.is_raised() {
            return Some(UpdateEnd::Interrupted);
        }
        (begun.cancel.is_raised() && !begun.applying.get()).then_some(UpdateEnd::Cancelled)
    }

    fn alive(&self) -> Result<(), UpdateEnd> {
        self.ended().map_or(Ok(()), Err)
    }

    /// Looks at the offer; an update that is not there any more was interrupted.
    fn offer<T>(&self, look: impl FnOnce(&Offer) -> T) -> Result<T, UpdateEnd> {
        self.updates()
            .with(self.ticket.begun.id, |slot| slot.offer.as_ref().map(look))
            .flatten()
            .ok_or(UpdateEnd::Interrupted)
    }

    /// Resolves when the update is ended from outside.
    async fn given_up(&self) {
        let begun = &self.ticket.begun;
        select(begun.cancel.wait(), begun.interrupt.wait()).await;
    }

    /// Reads `attributes` of the device, in its turn and in a slot like any other request.
    async fn read(&self, attributes: &[AttributePath]) -> Result<Vec<AttributeReport>, Error> {
        self.link
            .controller
            .in_turn(self.node(), self.link.read(self.node(), attributes))
            .await
    }

    /// What the device says about an update of its own; `None` when it does not answer.
    async fn asked_state(&self, requestor: EndpointId) -> Option<RequestorState> {
        let path = AttributePath::new(requestor, OTA_REQUESTOR, UPDATE_STATE);
        let reports = self.read(&[path]).await.ok()?;
        Some(requestor_state(&reports))
    }

    /// What the engine finds when it looks at the device before anything else.
    async fn look(&self) -> Result<Device, UpdateEnd> {
        let of_requestor = |attribute| AttributePath {
            endpoint: None,
            cluster: Some(OTA_REQUESTOR),
            attribute: Some(attribute),
        };
        let of_root = |cluster, attribute| AttributePath::new(ROOT_ENDPOINT, cluster, attribute);
        let unreached = UpdateEnd::NoAnswer {
            step: UpdateStep::Checking,
        };
        let reports = match self
            .read(&[
                of_root(BASIC_INFORMATION, VENDOR_ID),
                of_root(BASIC_INFORMATION, PRODUCT_ID),
                of_root(BASIC_INFORMATION, SOFTWARE_VERSION),
                of_root(GENERAL_DIAGNOSTICS, REBOOT_COUNT),
                of_requestor(UPDATE_POSSIBLE),
                of_requestor(UPDATE_STATE),
            ])
            .await
        {
            Ok(reports) => reports,
            Err(Error::FabricMissing | Error::NotRunning) => return Err(UpdateEnd::Interrupted),
            Err(error) => {
                log::debug!("node {} was not read for its update: {error}", self.node());
                return Err(unreached);
            }
        };
        let requestor = reports
            .iter()
            .find(|report| {
                report.path.cluster == OTA_REQUESTOR
                    && matches!(report.outcome, AttributeOutcome::Value { .. })
            })
            .map(|report| report.path.endpoint);
        let Some(requestor) = requestor else {
            return Err(UpdateEnd::NoRequestor);
        };
        let basic = |attribute| number(&reports, BASIC_INFORMATION, attribute);
        let firmware = (|| {
            Some(DeviceFirmware {
                vendor_id: VendorId::new(u16::try_from(basic(VENDOR_ID)?).ok()?),
                product_id: ProductId::new(u16::try_from(basic(PRODUCT_ID)?).ok()?),
                software_version: u32::try_from(basic(SOFTWARE_VERSION)?).ok()?,
            })
        })();
        let Some(firmware) = firmware else {
            log::debug!(
                "node {} does not say what it is and runs: no update for it",
                self.node()
            );
            return Err(unreached);
        };
        let possible = !matches!(
            reported(&reports, OTA_REQUESTOR, UPDATE_POSSIBLE),
            Some((_, Value::Bool(false)))
        );
        Ok(Device {
            requestor,
            firmware,
            possible,
            state: requestor_state(&reports),
            reboots: number(&reports, GENERAL_DIAGNOSTICS, REBOOT_COUNT),
        })
    }

    /// Every check of the image the engine owes: the header and the size, the device and
    /// the version, the kinds of the digests, the digests. Returns the header.
    async fn check_image(&self, device: &DeviceFirmware) -> Result<ImageHeader, UpdateEnd> {
        let refused = UpdateEnd::ImageRefused;
        let image = &*self.request.image;
        let header = ImageHeader::read(image).await.map_err(refused)?;
        header
            .check(device, self.request.version)
            .map_err(refused)?;
        is_sha256(header.digest_algorithm, header.digest.len()).map_err(refused)?;
        if let Some(ImageDigest { algorithm, value }) = &self.request.file_digest {
            is_sha256(*algorithm, value.len()).map_err(refused)?;
        }

        let crypto = self.link.crypto;
        let hash_failed = |_| {
            refused(ImageFault::Unreadable {
                reason: String::from("the engine could not compute a digest"),
            })
        };
        let mut payload = crypto.hash().map_err(hash_failed)?;
        let mut file = crypto.hash().map_err(hash_failed)?;
        let mut piece = vec![0_u8; MAX_READ_LEN];
        let size = image.size();
        let mut offset = 0_u64;
        let mut pieces = 0_u32;
        while offset < size {
            let wanted = usize::try_from(size - offset)
                .unwrap_or(usize::MAX)
                .min(piece.len());
            let count = image
                .read_at(offset, &mut piece[..wanted])
                .await
                .map_err(|error| refused(ImageFault::Unreadable { reason: error.0 }))?
                .min(wanted);
            if count == 0 {
                return Err(refused(ImageFault::SizeMismatch {
                    stated: size,
                    actual: offset,
                }));
            }
            let read = &piece[..count];
            file.update(read).map_err(hash_failed)?;
            // The part of this piece that is payload.
            let skip = usize::try_from(header.payload_offset.saturating_sub(offset))
                .unwrap_or(usize::MAX)
                .min(count);
            payload.update(&read[skip..]).map_err(hash_failed)?;
            offset += count as u64;
            pieces += 1;
            if pieces.is_multiple_of(PIECES_PER_TURN) {
                // A large image must not keep the node from answering anybody.
                yield_now().await;
                self.alive()?;
            }
        }
        let mut digest = CryptoSensitive::<32>::new();
        payload.finish(&mut digest).map_err(hash_failed)?;
        if digest.access()[..] != header.digest[..] {
            return Err(refused(ImageFault::DigestMismatch));
        }
        if let Some(expected) = &self.request.file_digest {
            let mut digest = CryptoSensitive::<32>::new();
            file.finish(&mut digest).map_err(hash_failed)?;
            if digest.access()[..] != expected.value[..] {
                return Err(refused(ImageFault::FileDigestMismatch));
            }
        }
        Ok(header)
    }

    /// Makes the offer: from now on the provider answers the device.
    fn make_offer(
        &self,
        fabric: NonZeroU8,
        device: &DeviceFirmware,
        header: &ImageHeader,
    ) -> Result<(), Error> {
        let engine = |_| Error::Engine(String::from("no random numbers for an update"));
        let mut token = [0_u8; TOKEN_LEN];
        let mut name = [0_u8; 16];
        {
            use rand::Rng as _;
            let mut rand = self.link.crypto.rand().map_err(engine)?;
            rand.fill_bytes(&mut token);
            rand.fill_bytes(&mut name);
        }
        let designator: String = name.iter().map(|byte| format!("{byte:02x}")).collect();
        let text = &header.software_version_string;
        let version_text = if text.is_empty() || text.len() > MAX_VERSION_TEXT {
            self.request.version.to_string()
        } else {
            text.clone()
        };
        let offer = Offer {
            fabric,
            vendor_id: device.vendor_id.raw(),
            product_id: device.product_id.raw(),
            version: self.request.version,
            version_text,
            designator,
            token,
            image: Arc::clone(&self.request.image),
            size: self.request.image.size(),
            asked: false,
            transfer: Transfer::NotBegun,
            sent: 0,
            applied: None,
            last: Instant::now(),
        };
        self.updates()
            .with(self.ticket.begun.id, |slot| slot.offer = Some(offer))
            .ok_or(Error::NotRunning)
    }

    /// Tells the device that this node has an update for it.
    async fn announce(&self, device: &Device) -> Result<(), UpdateEnd> {
        let unanswered = UpdateEnd::NoAnswer {
            step: UpdateStep::Announcing,
        };
        let Some(own) = self.link.controller.fabric_info() else {
            return Err(UpdateEnd::Interrupted);
        };
        let fields = Value::Struct(vec![
            (0, Value::U64(own.node_id.raw())),
            (1, Value::U16(own.vendor_id.raw())),
            (2, Value::U8(UPDATE_AVAILABLE)),
            (4, Value::U16(ROOT_ENDPOINT.raw())),
        ]);
        let command = CommandPath::new(device.requestor, OTA_REQUESTOR, ANNOUNCE_OTA_PROVIDER);
        let node = self.node();
        let invoked = self
            .link
            .controller
            .in_turn(node, self.link.invoke(node, command, &fields, None))
            .await;
        let refused = |status: PeerStatus| {
            if status.status() == Some(Status::Busy) {
                UpdateEnd::DeviceBusy {
                    state: device.state,
                }
            } else {
                UpdateEnd::DeviceRefused { status }
            }
        };
        match invoked {
            Ok(InvokeResult::Status(status)) if !status.is_success() => Err(refused(status)),
            Ok(_) => Ok(()),
            Err(Error::InteractionRefused { status, .. }) => Err(refused(status)),
            Err(Error::FabricMissing | Error::NotRunning) => Err(UpdateEnd::Interrupted),
            Err(error) => {
                log::debug!("node {node} was not told about its update: {error}");
                Err(unanswered)
            }
        }
    }

    /// Reports how much of the image the device has been sent, when another hundredth is
    /// through, and once at its end.
    fn report_progress(&self) {
        let Ok((sent, size)) = self.offer(|offer| (offer.sent, offer.size)) else {
            return;
        };
        let hundredths = sent.saturating_mul(100) / size.max(1);
        let whole = sent >= size;
        if sent == 0 || (hundredths <= self.hundredths.get() && !(whole && !self.whole.get())) {
            return;
        }
        self.hundredths.set(hundredths);
        self.whole.set(whole);
        self.emit(ControllerEvent::UpdateProgress {
            node: self.node(),
            sent: sent.min(size),
            size,
        });
    }

    /// Waits until `done` finds in the offer what the update waits for. The device has
    /// `limit` for it, counted from the moment `since` names. When that is over and the
    /// device, asked for its state, says that it is still at it, it gets as long once more,
    /// while extensions are left; otherwise the update ends as no answer in `step`.
    async fn wait<T>(
        &self,
        step: UpdateStep,
        requestor: EndpointId,
        limit: Duration,
        since: impl Fn(&Offer) -> Instant,
        done: impl Fn(&Offer) -> Option<T>,
    ) -> Result<T, UpdateEnd> {
        let mut granted = limit;
        loop {
            self.alive()?;
            if step == UpdateStep::Transferring {
                self.report_progress();
            }
            let (found, deadline) =
                self.offer(|offer| (done(offer), after(since(offer), granted)))?;
            if let Some(found) = found {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                let at_work = self
                    .asked_state(requestor)
                    .await
                    .filter(|state| state.is_at_work() && self.extensions.get() > 0);
                // What the device did while it was asked counts.
                if let Some(found) = self.offer(|offer| done(offer))? {
                    return Ok(found);
                }
                let Some(state) = at_work else {
                    return Err(UpdateEnd::NoAnswer { step });
                };
                self.extensions.set(self.extensions.get() - 1);
                self.emit(ControllerEvent::UpdateDelayed {
                    node: self.node(),
                    step,
                    state,
                });
                granted = granted.saturating_add(limit);
                continue;
            }
            select3(
                self.updates().moved.wait(),
                self.given_up(),
                Timer::at(deadline),
            )
            .await;
        }
    }

    /// Follows the device from the moment it was told to apply the image until it runs the
    /// version asked for, says or shows that it does not, or its time is over.
    async fn applied(&self, device: &Device) -> Result<UpdateEnd, UpdateEnd> {
        let version = self.request.version;
        let limit = self.request.timing.apply;
        let mut deadline = after(Instant::now(), limit);
        let paths = [
            AttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, SOFTWARE_VERSION),
            AttributePath::new(ROOT_ENDPOINT, GENERAL_DIAGNOSTICS, REBOOT_COUNT),
            AttributePath::new(device.requestor, OTA_REQUESTOR, UPDATE_STATE),
        ];
        let said = |run: &Self| {
            run.offer(|offer| offer.applied).map(|applied| {
                applied.map(|running| {
                    if running == version {
                        UpdateEnd::Updated { version }
                    } else {
                        UpdateEnd::NotApplied { version: running }
                    }
                })
            })
        };
        loop {
            self.alive()?;
            if let Some(end) = said(self)? {
                return Ok(end);
            }
            // What the device runs now, and what it says about its update, when it answers.
            let mut seen = None;
            match self.read(&paths).await {
                Ok(reports) => {
                    let running = number(&reports, BASIC_INFORMATION, SOFTWARE_VERSION)
                        .and_then(|running| u32::try_from(running).ok());
                    let reboots = number(&reports, GENERAL_DIAGNOSTICS, REBOOT_COUNT);
                    if running == Some(version) {
                        return Ok(UpdateEnd::Updated { version });
                    }
                    if let (Some(running), Some(now), Some(before)) =
                        (running, reboots, device.reboots)
                        && now != before
                    {
                        // It started again and runs something else.
                        return Ok(UpdateEnd::NotApplied { version: running });
                    }
                    seen = running.map(|running| (running, requestor_state(&reports)));
                }
                Err(Error::FabricMissing | Error::NotRunning) => {
                    return Err(UpdateEnd::Interrupted);
                }
                // A device that restarts does not answer.
                Err(_) => {}
            }
            self.alive()?;
            if let Some(end) = said(self)? {
                return Ok(end);
            }
            let now = Instant::now();
            if now >= deadline {
                match seen {
                    Some((_, state)) if state.is_at_work() && self.extensions.get() > 0 => {
                        self.extensions.set(self.extensions.get() - 1);
                        self.emit(ControllerEvent::UpdateDelayed {
                            node: self.node(),
                            step: UpdateStep::Applying,
                            state,
                        });
                        deadline = after(now, limit);
                    }
                    Some((running, _)) => {
                        return Ok(UpdateEnd::NotApplied { version: running });
                    }
                    None => {
                        return Err(UpdateEnd::NoAnswer {
                            step: UpdateStep::Applying,
                        });
                    }
                }
            }
            let next = after(now, APPLY_POLL).min(deadline);
            select3(
                self.updates().moved.wait(),
                self.given_up(),
                Timer::at(next),
            )
            .await;
        }
    }

    async fn steps(&self) -> Result<Result<UpdateEnd, UpdateEnd>, Error> {
        let timing = self.request.timing;
        let device = match self.look().await {
            Ok(device) => device,
            Err(end) => return Ok(Err(end)),
        };
        let header = match self.check_image(&device.firmware).await {
            Ok(header) => header,
            Err(end) => return Ok(Err(end)),
        };
        if !device.possible {
            return Ok(Err(UpdateEnd::NotPossible));
        }
        if device.state.is_at_work() {
            return Ok(Err(UpdateEnd::DeviceBusy {
                state: device.state,
            }));
        }
        if let Some(end) = self.ended() {
            return Ok(Err(end));
        }

        let Ok(fabric) = self.link.controller.fabric_index() else {
            return Ok(Err(UpdateEnd::Interrupted));
        };
        // The device that is updated again has its entry from now on for this update.
        if self.updates().late_node() == Some(self.node()) {
            self.updates().stop_waiting();
            sweep(self.link.matter, fabric, self.updates());
        }
        grant(self.link.matter, fabric, self.node())?;
        self.make_offer(fabric, &device.firmware, &header)?;
        Ok(self.follow(&device, timing).await)
    }

    /// The part of an update the device takes part in.
    async fn follow(
        &self,
        device: &Device,
        timing: matter_rs_engine::UpdateTiming,
    ) -> Result<UpdateEnd, UpdateEnd> {
        let requestor = device.requestor;
        self.begin(UpdateStep::Announcing);
        self.announce(device).await?;

        self.begin(UpdateStep::WaitingForQuery);
        let announced = Instant::now();
        self.wait(
            UpdateStep::WaitingForQuery,
            requestor,
            timing.query,
            |_| announced,
            |offer| offer.asked.then_some(()),
        )
        .await?;

        self.begin(UpdateStep::Offered);
        let applying = |run: &Self| run.ticket.begun.applying.get();
        self.wait(
            UpdateStep::Offered,
            requestor,
            timing.transfer,
            |offer| offer.last,
            |offer| (offer.transfer != Transfer::NotBegun || applying(self)).then_some(()),
        )
        .await?;

        self.begin(UpdateStep::Transferring);
        let transferred = self
            .wait(
                UpdateStep::Transferring,
                requestor,
                timing.transfer,
                |offer| offer.last,
                |offer| match &offer.transfer {
                    Transfer::Running => None,
                    // A device that asks to apply without a transfer has the image.
                    Transfer::NotBegun => applying(self).then_some(Transfer::Done),
                    other => Some(other.clone()),
                },
            )
            .await;
        let (sent, size) = self.offer(|offer| (offer.sent, offer.size))?;
        match transferred {
            Ok(Transfer::Done) => self.report_progress(),
            Ok(Transfer::SourceFailed(reason)) => {
                return Err(UpdateEnd::SourceFailed { sent, reason });
            }
            Ok(_) | Err(UpdateEnd::NoAnswer { .. }) => {
                // A transfer that began and went silent is a broken transfer.
                let _ = self
                    .updates()
                    .with(self.ticket.begun.id, |slot| slot.stop_transfer.raise());
                return Err(UpdateEnd::TransferBroken { sent, size });
            }
            Err(end) => return Err(end),
        }

        self.begin(UpdateStep::Transferred);
        self.wait(
            UpdateStep::Transferred,
            requestor,
            timing.transfer,
            |offer| offer.last,
            |_| applying(self).then_some(()),
        )
        .await?;

        self.begin(UpdateStep::Applying);
        self.applied(device).await
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU8;
    use std::sync::Arc;

    use embassy_time::Instant;
    use matter_rs_engine::{Error, NodeId};
    use rs_matter::dm::clusters::ota_prov::{OtaApplyOutcome, OtaQueryOutcome, OtaRequestorId};

    use super::{Offer, TOKEN_LEN, Transfer, Updates};

    const FABRIC: NonZeroU8 = NonZeroU8::MIN;
    const NODE: NodeId = NodeId::new(0x11);
    const TOKEN: [u8; TOKEN_LEN] = [7; TOKEN_LEN];

    fn requestor(node: u64) -> OtaRequestorId {
        OtaRequestorId {
            fab_idx: FABRIC,
            node_id: node,
        }
    }

    /// An update of `NODE` to version 5 with an offer made.
    fn offering() -> (Updates, super::Begun) {
        let updates = Updates::new();
        let begun = updates.begin(NODE).expect("no update is in progress");
        let image: Arc<Vec<u8>> = Arc::new(vec![1, 2, 3]);
        updates.with(begun.id, |slot| {
            slot.offer = Some(Offer {
                fabric: FABRIC,
                vendor_id: 0xFFF1,
                product_id: 0x8000,
                version: 5,
                version_text: String::from("5.0"),
                designator: String::from("00112233445566778899aabbccddeeff"),
                token: TOKEN,
                image,
                size: 3,
                asked: false,
                transfer: Transfer::NotBegun,
                sent: 0,
                applied: None,
                last: Instant::now(),
            });
        });
        (updates, begun)
    }

    fn is_offered(updates: &Updates, node: u64, vendor: u16, product: u16, running: u32) -> bool {
        let mut buf = [0_u8; 192];
        match updates.query(requestor(node), vendor, product, running, &mut buf) {
            OtaQueryOutcome::Available(image) => {
                assert_eq!(image.version, 5);
                assert_eq!(image.version_str, "5.0");
                assert_eq!(image.file_designator, "00112233445566778899aabbccddeeff");
                assert_eq!(image.update_token, TOKEN);
                assert!(!image.user_consent_needed);
                true
            }
            OtaQueryOutcome::NotAvailable => false,
            OtaQueryOutcome::Busy { .. } => panic!("the provider is never busy"),
        }
    }

    #[test]
    fn nothing_is_offered_without_an_update_or_before_the_checks() {
        let updates = Updates::new();
        assert!(!is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        let begun = updates.begin(NODE).expect("no update is in progress");
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1),
            "an update whose image is still checked offers nothing"
        );
        updates.end(&begun);
        assert!(!is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
    }

    #[test]
    fn only_the_node_and_the_product_of_the_update_are_offered_its_version() {
        let (updates, begun) = offering();
        assert!(
            !is_offered(&updates, 0x12, 0xFFF1, 0x8000, 1),
            "another node"
        );
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF2, 0x8000, 1),
            "another vendor"
        );
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF1, 0x8001, 1),
            "another product"
        );
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 5),
            "a device that runs the version already"
        );
        let other_fabric = OtaRequestorId {
            fab_idx: NonZeroU8::new(2).expect("two is not zero"),
            node_id: NODE.raw(),
        };
        let mut buf = [0_u8; 192];
        assert_eq!(
            updates.query(other_fabric, 0xFFF1, 0x8000, 1, &mut buf),
            OtaQueryOutcome::NotAvailable,
            "the same node id on another fabric"
        );
        assert!(!begun.applying.get());

        assert!(is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        let asked = updates.with(begun.id, |slot| {
            slot.offer.as_ref().map(|offer| offer.asked)
        });
        assert_eq!(asked, Some(Some(true)));
        // A buffer the answer does not fit in is no reason to panic.
        let mut small = [0_u8; 16];
        assert_eq!(
            updates.query(requestor(NODE.raw()), 0xFFF1, 0x8000, 1, &mut small),
            OtaQueryOutcome::NotAvailable
        );

        updates.end(&begun);
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1),
            "after the update has ended"
        );
    }

    #[test]
    fn the_image_goes_to_the_device_that_asked_under_the_name_it_was_given() {
        let (updates, begun) = offering();
        let name = b"00112233445566778899aabbccddeeff";
        let device = Some((FABRIC, NODE.raw()));
        assert!(
            !updates.serves(device, name),
            "a device that did not ask is sent nothing"
        );
        assert!(is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        assert!(updates.serves(device, name));
        assert!(!updates.serves(Some((FABRIC, 0x12)), name), "another node");
        assert!(!updates.serves(None, name), "a peer that is no node");
        assert!(!updates.serves(device, b"another-name"));

        let (id, _, size, _) = updates
            .begin_transfer(device, name)
            .expect("the transfer begins");
        assert_eq!((id, size), (begun.id, 3));
        assert!(
            !updates.serves(device, name),
            "one transfer at a time: a second is refused"
        );
        updates.note_transfer(id, Some(3), Some(Transfer::Done));
        let noted = updates.with(id, |slot| {
            slot.offer
                .as_ref()
                .map(|offer| (offer.sent, offer.transfer.clone()))
        });
        assert_eq!(noted, Some(Some((3, Transfer::Done))));
    }

    #[test]
    fn an_update_is_cancelled_until_the_device_is_told_to_apply() {
        let (updates, begun) = offering();
        assert_eq!(
            updates.cancel(NodeId::new(0x12)),
            Err(Error::NoUpdate(NodeId::new(0x12)))
        );
        assert_eq!(
            updates.begin(NodeId::new(0x12)).err(),
            Some(Error::UpdateInProgress(NODE))
        );
        assert_eq!(
            updates.apply(requestor(NODE.raw()), &[0; TOKEN_LEN], 5),
            OtaApplyOutcome::Discontinue,
            "another token"
        );
        assert_eq!(
            updates.apply(requestor(NODE.raw()), &TOKEN, 6),
            OtaApplyOutcome::Discontinue,
            "another version"
        );
        assert_eq!(
            updates.apply(requestor(0x12), &TOKEN, 5),
            OtaApplyOutcome::Discontinue,
            "another node"
        );
        assert_eq!(
            updates.apply(requestor(NODE.raw()), &TOKEN, 5),
            OtaApplyOutcome::Proceed { delay_secs: 0 }
        );
        assert_eq!(updates.cancel(NODE), Err(Error::UpdateNotCancellable(NODE)));
        assert!(!begun.cancel.is_raised());
        assert!(
            !is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1),
            "a device that applies is offered nothing more"
        );
        updates.applied(requestor(0x12), &TOKEN, 5);
        updates.applied(requestor(NODE.raw()), &TOKEN, 5);
        let applied = updates.with(begun.id, |slot| {
            slot.offer.as_ref().and_then(|offer| offer.applied)
        });
        assert_eq!(applied, Some(Some(5)));
    }

    #[test]
    fn a_cancelled_update_offers_nothing_and_tells_the_device_to_discard() {
        let (updates, begun) = offering();
        assert!(is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        assert_eq!(updates.cancel(NODE), Ok(()));
        assert!(begun.cancel.is_raised());
        assert_eq!(updates.cancel(NODE), Err(Error::NoUpdate(NODE)), "twice");
        assert!(!is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        assert!(!updates.serves(
            Some((FABRIC, NODE.raw())),
            b"00112233445566778899aabbccddeeff"
        ));
        assert_eq!(
            updates.apply(requestor(NODE.raw()), &TOKEN, 5),
            OtaApplyOutcome::Discontinue
        );
    }

    #[test]
    fn a_lost_fabric_interrupts_the_update() {
        let (updates, begun) = offering();
        updates.interrupt();
        assert!(begun.interrupt.is_raised());
        assert!(!is_offered(&updates, NODE.raw(), 0xFFF1, 0x8000, 1));
        assert_eq!(updates.cancel(NODE), Err(Error::NoUpdate(NODE)));
    }
}
