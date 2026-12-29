//! Commissioning a device into the controller's fabric, and taking it out again.
//!
//! The flow is rs-matter's commissioner, taken in its two halves so that the controller can
//! find the device itself, read what it says about itself and report every step:
//!
//! 1. the device is found by the discriminator of its pairing code (unless its address is
//!    given),
//! 2. a passcode session is established with it; when it refuses the passcode, the search
//!    goes on, because several devices may have the same discriminator, and when it is busy,
//!    it is asked again,
//! 3. its vendor and product ids are read,
//! 4. the fail-safe is armed, the device is asked for its attestation, and the attestation
//!    is checked ([`attestation`]),
//! 5. rs-matter asks for the certificate signing request, signs the operational certificate
//!    and installs it with the fabric's root,
//! 6. rs-matter finds the device under its operational identity and completes the
//!    commissioning over a certificate session.
//!
//! **Attestation.** The check is the controller's own and runs before rs-matter's
//! commissioner is given the device: rs-matter does not verify attestation, it either lets
//! every device through or none. What the check finds is reported, and the policy of the
//! commissioning decides. Only a device whose findings the policy accepts, or that has none,
//! is handed to rs-matter's commissioner, which is then told to go on: its switch means no
//! more than that the attestation was decided before. A device the policy refuses gets
//! nothing of the fabric.
//!
//! **A device's attempts.** A device closes its commissioning window after 20 failed attempts
//! at its passcode, whoever makes them. One that refuses the passcode is therefore not asked at
//! its other addresses, neither those known already nor those that show up later; only an
//! address that does not answer is followed by the next one. A device that says it is busy, as
//! while another controller establishes a session with it, counts no attempt, so it is asked
//! again and again for a while ([`BusyRetry`]). Meanwhile other devices with the discriminator
//! are looked for and tried.
//!
//! **Rolling back.** A commissioning that is cancelled, refused or fails before the device is
//! looked for under its new identity disarms the device's fail-safe, so the device is
//! commissionable again at once.
//!
//! A cancel does not interrupt an exchange on the passcode session. rs-matter closes a session
//! when an exchange on it is dropped while its request is still unacknowledged, and the
//! fail-safe can only be disarmed over that session: a device of the reference SDK that loses
//! the session instead rolls back, but does not announce itself again (seen with its
//! all-clusters-app). So while the device is being set up over the passcode session a cancel
//! waits for the steps in progress to end, for [`CANCEL_GRACE`] at most, and then disarms the
//! fail-safe; only a device that does not answer within the grace is abandoned to its
//! fail-safe. A failure after that point (the device was not found, or did not complete)
//! leaves the fail-safe to expire, as the reference commissioner does: the device takes up to
//! [`FAIL_SAFE_SECS`] seconds to become commissionable again.
//!
//! The pairing code and the passcode never leave this module except into rs-matter's
//! handshake: no log line and no error names them.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;

use embassy_time::{Duration, Instant, Timer};

use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttributeId, AttributePath,
    ClusterId, CommandId, CommandPath, CommissionedNode, CommissioningOptions, CommissioningStep,
    ConcreteAttributePath, ControllerEvent, Discriminator, EndpointId, Error, FabricIndex,
    InvokeResult, NodeId, PairingTarget, ProductId, SearchOver, Secret, Value, VendorId,
};
#[cfg(feature = "ble-transport")]
use rs_matter::Matter;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::Crypto;
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionHooks, CommissionOptions, CommissionStep, Commissioner};
use rs_matter::pairing::qr::QrPayload;
use rs_matter::sc::ExchangeInitiator;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::Address;
#[cfg(feature = "ble-transport")]
use rs_matter::transport::network::BtAddr;
use rs_matter::utils::futures::{Either, select};

use super::admin;
use super::attestation::{self, DeviceIds, TrustRoots};
#[cfg(feature = "ble-transport")]
use super::bluetooth::Hunt;
use super::discovery::{Device, Search};
use super::interact::Link;
#[cfg(feature = "ble-transport")]
use super::network_setup::{self, DeviceNetworks, FailSafePlan, Handover, Joined};
use super::signal::Signal;
use super::state::Controller;
#[cfg(feature = "ble-transport")]
use crate::ble::{Radio, RadioError, RadioLink};

/// How long the device keeps what a commissioning installed without the commissioning being
/// completed.
pub(crate) const FAIL_SAFE_SECS: u16 = 60;

/// How long a cancel waits for the exchanges on the passcode session to end before it
/// abandons them, and with them the session.
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// How a commissioning comes back to a device that is busy with another controller.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BusyRetry {
    /// How long after a device said that it is busy it is asked again.
    pub(crate) interval: Duration,
    /// How long after the first such answer the last attempt is made.
    pub(crate) limit: Duration,
}

impl Default for BusyRetry {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(5),
            limit: Duration::from_secs(60),
        }
    }
}

/// The scratch space for one certificate.
const CERT_BUFFER_LEN: usize = 1024;

/// The prefix of the text of a QR code.
const QR_PREFIX: &str = "MT:";

const ROOT_ENDPOINT: EndpointId = EndpointId::new(0);
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const VENDOR_ID: AttributeId = AttributeId::new(0x0002);
const PRODUCT_ID: AttributeId = AttributeId::new(0x0004);
const OPERATIONAL_CREDENTIALS: ClusterId = ClusterId::new(0x003E);
const CURRENT_FABRIC_INDEX: AttributeId = AttributeId::new(0x0005);
const REMOVE_FABRIC: CommandId = CommandId::new(0x0A);

/// Where the device to commission is, and its passcode.
pub(crate) struct Pairing {
    place: Place,
    passcode: Secret<u32>,
}

enum Place {
    /// Somewhere on the network, announcing this discriminator.
    Announced(Discriminator),
    At(SocketAddr),
}

impl Pairing {
    /// Whether the device is named by its address: such a device is on the network.
    pub(crate) fn is_address(&self) -> bool {
        matches!(self.place, Place::At(_))
    }

    /// Reads a pairing target: the text of a QR code, a manual pairing code, or an address
    /// with a passcode.
    pub(crate) fn parse(target: &PairingTarget) -> Result<Self, Error> {
        match target {
            PairingTarget::Address { address, passcode } => Ok(Self {
                place: Place::At(*address),
                passcode: Secret::new(*passcode.expose()),
            }),
            PairingTarget::Code(code) => {
                let code = code.expose().trim();
                if code.starts_with(QR_PREFIX) {
                    let mut buffer = vec![0_u8; code.len().max(64)];
                    let payload = QrPayload::parse(code, &mut buffer)
                        .map_err(|_| Error::InvalidPairingCode)?;
                    Ok(Self {
                        place: Place::Announced(Discriminator::Long(payload.discriminator())),
                        passcode: Secret::new(payload.passcode()),
                    })
                } else {
                    let payload = QrPayload::parse_pairing_code(code)
                        .map_err(|_| Error::InvalidPairingCode)?;
                    Ok(Self {
                        place: Place::Announced(Discriminator::Short(
                            payload.short_discriminator(),
                        )),
                        passcode: Secret::new(payload.passcode()),
                    })
                }
            }
        }
    }
}

/// The steps a commissioning has reported, and what its attestation step decided.
struct Progress<'a> {
    controller: &'a Controller,
    node: NodeId,
    policy: &'a AttestationPolicy,
    /// What the controller trusts.
    roots: Rc<TrustRoots>,
    cancel: &'a Signal,
    /// Whether the device is being set up over the passcode session, where a cancel waits.
    over_pase: Cell<bool>,
    last: Cell<Option<CommissioningStep>>,
    findings: RefCell<Vec<AttestationFinding>>,
    /// Until when a busy device is asked again, once one was met.
    busy_until: Cell<Option<Instant>>,
}

impl Progress<'_> {
    /// Reports `step` unless it or a later one was reported already.
    fn reach(&self, step: CommissioningStep) {
        if self.last.get().is_none_or(|last| last < step) {
            self.last.set(Some(step));
            self.controller.emit(ControllerEvent::CommissioningStep {
                node: self.node,
                step,
            });
        }
    }

    /// The step a failure is reported for.
    fn step(&self) -> CommissioningStep {
        self.last.get().unwrap_or(CommissioningStep::Discovering)
    }

    /// The kinds of findings the policy does not accept.
    fn rejected(&self) -> Vec<AttestationFindingKind> {
        self.policy.rejected(&self.findings.borrow())
    }

    fn failed(&self, reason: impl Into<String>) -> Error {
        self.failed_at(self.step(), reason)
    }

    fn failed_at(&self, step: CommissioningStep, reason: impl Into<String>) -> Error {
        Error::CommissioningFailed {
            node: self.node,
            step,
            reason: reason.into(),
        }
    }

    /// When a device that has just said that it is busy is asked again; `None` when the time
    /// for that is over.
    fn next_try(&self) -> Option<Instant> {
        let retry = self.controller.busy_retry();
        let now = Instant::now();
        let until = self.busy_until.get().unwrap_or(now + retry.limit);
        self.busy_until.set(Some(until));
        let next = now + retry.interval;
        if next > until {
            return None;
        }
        self.reach(CommissioningStep::WaitingForDevice);
        Some(next)
    }

    /// The facade's error for a radio that failed this commissioning.
    #[cfg(feature = "ble-transport")]
    fn radio_failed(&self, error: &crate::ble::RadioError) -> Error {
        match error {
            crate::ble::RadioError::Unavailable(fault) => Error::BluetoothUnavailable(*fault),
            other => self.failed(other.to_string()),
        }
    }

    /// The facade's error for an error of rs-matter's commissioner.
    fn error(&self, error: &RsError) -> Error {
        let rejected = self.rejected();
        if !rejected.is_empty() {
            return Error::AttestationRejected {
                node: self.node,
                findings: rejected,
            };
        }
        if error.code() == ErrorCode::Cancelled || self.cancel.is_raised() {
            return Error::CommissioningCancelled(self.node);
        }
        self.failed(reason(error))
    }

    /// Runs `future` unless the commissioning is cancelled first.
    async fn unless_cancelled<T>(&self, future: impl Future<Output = T>) -> Result<T, Error> {
        match select(future, self.cancel.wait()).await {
            Either::First(value) => Ok(value),
            Either::Second(()) => Err(Error::CommissioningCancelled(self.node)),
        }
    }
}

impl Progress<'_> {
    /// Resolves when the commissioning is cancelled and the exchanges in progress had
    /// [`CANCEL_GRACE`] to end.
    async fn cancelled_past_grace(&self) {
        self.cancel.wait().await;
        Timer::after(CANCEL_GRACE).await;
    }

    /// Runs `future` to its end, unless the commissioning is cancelled and `future` does
    /// not end within the grace.
    async fn unless_abandoned<T>(&self, future: impl Future<Output = T>) -> Result<T, Error> {
        match select(future, self.cancelled_past_grace()).await {
            Either::First(value) => Ok(value),
            Either::Second(()) => Err(Error::CommissioningCancelled(self.node)),
        }
    }
}

impl CommissionHooks for Progress<'_> {
    fn step(&self, step: CommissionStep) {
        match step {
            // The attestation was requested, checked and decided before rs-matter's
            // commissioner was started, and the fail-safe it arms again was reported then.
            CommissionStep::Pase
            | CommissionStep::Cleanup
            | CommissionStep::ArmFailSafe
            | CommissionStep::DeviceAttestation => {}
            CommissionStep::CsrRequest => self.reach(CommissioningStep::RequestingCsr),
            CommissionStep::AddTrustedRootCertificate | CommissionStep::AddNoc => {
                self.reach(CommissioningStep::InstallingCredentials);
            }
            CommissionStep::FindOperational => self.reach(CommissioningStep::FindingOperational),
            CommissionStep::CommissioningComplete => self.reach(CommissioningStep::Completing),
        }
    }

    async fn cancelled(&self) {
        if self.over_pase.get() {
            self.cancelled_past_grace().await;
        } else {
            self.cancel.wait().await;
        }
    }
}

/// What went wrong, in words that carry no secret: rs-matter's error code.
fn reason(error: &RsError) -> String {
    if error.is_peer_unresponsive() {
        String::from("the device did not answer")
    } else {
        format!("rs-matter: {:?}", error.code())
    }
}

fn unsigned(value: Option<Value>) -> Option<u16> {
    match value? {
        Value::U8(value) => Some(u16::from(value)),
        Value::U16(value) => Some(value),
        Value::U32(value) => u16::try_from(value).ok(),
        Value::U64(value) => u16::try_from(value).ok(),
        _ => None,
    }
}

/// The names of finding kinds, for a log line.
fn kinds(kinds: &[AttestationFindingKind]) -> String {
    kinds
        .iter()
        .map(|kind| kind.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Arms the fail-safe of the device, asks it for its attestation and checks the attestation
/// against what the controller trusts. What the check found is reported and kept in
/// `progress`; whether it is acceptable is not decided here.
async fn attest<C: Crypto>(
    link: Link<'_, C>,
    session: u32,
    device: DeviceIds,
    fail_safe_secs: u16,
    progress: &Progress<'_>,
) -> Result<(), RsError> {
    progress.reach(CommissioningStep::ArmingFailSafe);
    attestation::arm_fail_safe(link.matter, link.crypto, session, fail_safe_secs).await?;

    progress.reach(CommissioningStep::RequestingAttestation);
    let evidence = attestation::request(link.matter, link.crypto, session).await?;

    progress.reach(CommissioningStep::VerifyingAttestation);
    let findings = attestation::verify(
        link.crypto,
        &evidence,
        device,
        &progress.roots,
        attestation::now(),
    );
    for finding in &findings {
        let node = progress.node;
        if progress.policy.accepts(finding.kind) {
            log::warn!(
                "node {node}: attestation finding {} accepted by the policy: {}",
                finding.kind,
                finding.detail
            );
        } else {
            log::warn!(
                "node {node}: attestation finding {}: {}",
                finding.kind,
                finding.detail
            );
        }
    }
    if !findings.is_empty() {
        progress
            .controller
            .emit(ControllerEvent::AttestationFindings {
                node: progress.node,
                findings: findings.clone(),
            });
    }
    *progress.findings.borrow_mut() = findings;
    Ok(())
}

/// What the rest of a commissioning knows about the Bluetooth link it runs over.
#[cfg(feature = "ble-transport")]
struct OverRadio<'a> {
    /// Raised when the link is gone.
    lost: &'a Signal,
    /// Whether the commissioning cannot go on without the link. It can from the moment the
    /// device is told to join its network: a device with one radio drops the link then.
    needed: &'a Cell<bool>,
    /// The networks on offer.
    options: &'a CommissioningOptions,
}

/// The Bluetooth link of a commissioning, if it runs over one.
#[cfg(feature = "ble-transport")]
type Radioed<'a> = Option<&'a OverRadio<'a>>;
#[cfg(not(feature = "ble-transport"))]
type Radioed<'a> = std::marker::PhantomData<&'a ()>;

/// For a device that is set up over the network.
fn on_network<'a>() -> Radioed<'a> {
    Radioed::default()
}

/// A device to try.
enum Candidate {
    /// On the network.
    Network(Vec<Device>),
    /// Over Bluetooth, under this name of the radio.
    #[cfg(feature = "ble-transport")]
    Bluetooth(String),
    /// The time to look is over.
    Nothing,
}

/// Where a commissioning looks for its device: on the network, over Bluetooth, or both at
/// the same time.
struct Sources<'a, C> {
    search: Option<Search<'a, C>>,
    #[cfg(feature = "ble-transport")]
    hunt: Option<Hunt<'a>>,
    /// Whether Bluetooth is the only place to look.
    #[cfg(feature = "ble-transport")]
    bluetooth_only: bool,
    /// Whether Bluetooth was looked at.
    over_bluetooth: bool,
}

impl<'a, C: Crypto> Sources<'a, C> {
    /// Begins to look where `over` says. A radio that cannot be used ends a commissioning
    /// that looks over Bluetooth only; one that looks on the network too goes on there.
    async fn open(
        link: Link<'a, C>,
        pairing: &Pairing,
        over: SearchOver,
        progress: &Progress<'_>,
    ) -> Result<Self, Error> {
        let Place::Announced(discriminator) = pairing.place else {
            return Ok(Self {
                search: None,
                #[cfg(feature = "ble-transport")]
                hunt: None,
                #[cfg(feature = "ble-transport")]
                bluetooth_only: false,
                over_bluetooth: false,
            });
        };
        progress.reach(CommissioningStep::Discovering);
        #[cfg(feature = "ble-transport")]
        let hunt = if over.bluetooth() {
            match progress.unless_cancelled(link.bluetooth.ready()).await? {
                Ok(radio) => {
                    // The radio serves one commissioning at a time: this one waits its turn.
                    let permit = progress.unless_cancelled(link.bluetooth.acquire()).await?;
                    Some(Hunt::new(link.bluetooth, radio, permit, discriminator))
                }
                Err(fault) if !over.network() => return Err(Error::BluetoothUnavailable(fault)),
                Err(fault) => {
                    log::info!(
                        "node {}: looked for on the network only, Bluetooth is not available: {fault}",
                        progress.node
                    );
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(feature = "ble-transport"))]
        if !over.network() {
            return Err(Error::BluetoothUnavailable(
                matter_rs_engine::BluetoothFault::NotSupported,
            ));
        }
        Ok(Self {
            search: over.network().then(|| link.search(discriminator)),
            #[cfg(feature = "ble-transport")]
            over_bluetooth: hunt.is_some(),
            #[cfg(not(feature = "ble-transport"))]
            over_bluetooth: false,
            #[cfg(feature = "ble-transport")]
            hunt,
            #[cfg(feature = "ble-transport")]
            bluetooth_only: !over.network(),
        })
    }

    /// The next device to try, from wherever it shows up first. The future may be dropped
    /// and the call repeated.
    #[cfg(feature = "ble-transport")]
    async fn next(&mut self, progress: &Progress<'_>) -> Result<Candidate, Error> {
        loop {
            let found = match (self.search.as_mut(), self.hunt.as_mut()) {
                (None, None) => return Ok(Candidate::Nothing),
                (Some(search), None) => Either::First(search.next().await),
                (None, Some(hunt)) => Either::Second(hunt.next().await),
                (Some(search), Some(hunt)) => select(search.next(), hunt.next()).await,
            };
            match found {
                Either::First(devices) if devices.is_empty() => self.search = None,
                Either::First(devices) => return Ok(Candidate::Network(devices)),
                Either::Second(Ok(Some(peripheral))) => {
                    return Ok(Candidate::Bluetooth(peripheral));
                }
                Either::Second(Ok(None)) => self.hunt = None,
                Either::Second(Err(error)) => {
                    self.close_radio().await;
                    if self.bluetooth_only {
                        return Err(progress.radio_failed(&error));
                    }
                    log::warn!(
                        "node {}: looked for on the network only from here on: {error}",
                        progress.node
                    );
                }
            }
        }
    }

    /// The next device to try. The future may be dropped and the call repeated.
    #[cfg(not(feature = "ble-transport"))]
    async fn next(&mut self, _progress: &Progress<'_>) -> Result<Candidate, Error> {
        let found = match self.search.as_mut() {
            Some(search) => search.next().await,
            None => Vec::new(),
        };
        if found.is_empty() {
            self.search = None;
            Ok(Candidate::Nothing)
        } else {
            Ok(Candidate::Network(found))
        }
    }

    /// Notes that `device` refused the passcode and need not be found again.
    fn refused(&mut self, device: &Device) {
        if let Some(search) = self.search.as_mut() {
            search.refused(device);
        }
    }

    /// Stops the scan and gives the radio back.
    #[cfg(feature = "ble-transport")]
    async fn close_radio(&mut self) {
        if let Some(mut hunt) = self.hunt.take() {
            hunt.stop().await;
        }
    }

    /// Ends looking everywhere.
    async fn close(&mut self) {
        self.search = None;
        #[cfg(feature = "ble-transport")]
        self.close_radio().await;
    }

    /// The error of a device that was found nowhere.
    fn not_found(&self, progress: &Progress<'_>) -> Error {
        if self.over_bluetooth {
            Error::DeviceNotFound(progress.node)
        } else {
            progress.failed(
                "no commissionable device with the discriminator of the pairing code was found",
            )
        }
    }
}

/// Commissions the device `pairing` names as `node`, looked for and given a network as
/// `options` say.
pub(crate) async fn commission<C: Crypto>(
    link: Link<'_, C>,
    pairing: Pairing,
    node: NodeId,
    policy: &AttestationPolicy,
    options: &CommissioningOptions,
    cancel: &Signal,
) -> Result<CommissionedNode, Error> {
    let controller = link.controller;
    controller.fabric_index()?;
    let progress = Progress {
        controller,
        node,
        policy,
        roots: controller.trust_roots()?,
        cancel,
        over_pase: Cell::new(false),
        last: Cell::new(None),
        findings: RefCell::new(Vec::new()),
        busy_until: Cell::new(None),
    };

    let mut sources = Sources::open(link, &pairing, options.search, &progress).await?;
    let result = find_and_set_up(link, &pairing, options, &mut sources, &progress).await;
    // However the commissioning ended, no scan is left behind.
    sources.close().await;
    result
}

/// What a device made of the request for a passcode session.
enum Answer {
    /// The session is there.
    Session(u32),
    /// The device is busy with another controller. That costs it no attempt.
    Busy,
    /// It has another passcode. That cost it one of its attempts.
    Refused,
    /// There is no session for another reason, mostly because nobody answered.
    Failed(Error),
}

/// Asks the device at `address` for a passcode session.
async fn ask<C: Crypto>(
    link: Link<'_, C>,
    pairing: &Pairing,
    address: Address,
    progress: &Progress<'_>,
) -> Result<Answer, Error> {
    let established = progress
        .unless_cancelled(Exchange::establish_pase(
            link.matter,
            link.crypto,
            address,
            *pairing.passcode.expose(),
        ))
        .await?;
    let error = match established {
        Ok(session) => return Ok(Answer::Session(session)),
        Err(error) => error,
    };
    log::debug!(
        "node {}: no passcode session with the device at {address}: {:?}",
        progress.node,
        error.code()
    );
    Ok(match error.code() {
        ErrorCode::Busy => Answer::Busy,
        ErrorCode::PasscodeMismatch => Answer::Refused,
        _ => {
            Answer::Failed(progress.failed_at(CommissioningStep::EstablishingPase, reason(&error)))
        }
    })
}

/// Asks `device` for a passcode session, at one address after the other until one answers. A
/// device that is busy is left with the address it said so at in the first place.
async fn ask_device<C: Crypto>(
    link: Link<'_, C>,
    pairing: &Pairing,
    device: &mut Device,
    progress: &Progress<'_>,
) -> Result<Answer, Error> {
    let mut answer = Answer::Failed(progress.failed("the device has no address"));
    for position in 0..device.addresses.len() {
        let address = Address::Udp(device.addresses[position]);
        answer = ask(link, pairing, address, progress).await?;
        match answer {
            Answer::Failed(_) => {}
            Answer::Busy => {
                device.addresses.rotate_left(position);
                break;
            }
            Answer::Session(_) | Answer::Refused => break,
        }
    }
    Ok(answer)
}

/// Why a device that was tried is not the one, from what says least about the device of the
/// pairing code to what says most.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    NoAnswer,
    Refused,
    Busy,
}

/// The failure a commissioning ends with when no device takes the passcode: the last one of
/// the greatest weight.
#[derive(Default)]
struct Failure(Option<(Weight, Error)>);

impl Failure {
    fn note(&mut self, weight: Weight, error: Error) {
        if self.0.as_ref().is_none_or(|(known, _)| *known <= weight) {
            self.0 = Some((weight, error));
        }
    }

    fn refused(&mut self, progress: &Progress<'_>) {
        self.note(
            Weight::Refused,
            progress.failed_at(
                CommissioningStep::EstablishingPase,
                "the device refused the passcode",
            ),
        );
    }

    fn busy(&mut self, progress: &Progress<'_>) {
        self.note(
            Weight::Busy,
            progress.failed_at(
                CommissioningStep::WaitingForDevice,
                "the device is still busy with another controller; try again when that one is \
                 done with it",
            ),
        );
    }
}

/// Tries the devices `sources` come up with until one of them takes the passcode, and sets
/// that one up.
async fn find_and_set_up<C: Crypto>(
    link: Link<'_, C>,
    pairing: &Pairing,
    options: &CommissioningOptions,
    sources: &mut Sources<'_, C>,
    progress: &Progress<'_>,
) -> Result<CommissionedNode, Error> {
    #[cfg(not(feature = "ble-transport"))]
    let _ = options;
    let mut devices = VecDeque::new();
    if let Place::At(address) = pairing.place {
        devices.push_back(Device {
            instance: None,
            addresses: vec![address],
        });
    }
    // The devices that are busy, each with when it is asked again.
    let mut busy: Vec<(Instant, Device)> = Vec::new();
    let mut failure = Failure::default();
    loop {
        if let Some(mut device) = devices.pop_front() {
            progress.reach(CommissioningStep::EstablishingPase);
            match ask_device(link, pairing, &mut device, progress).await? {
                Answer::Session(session) => {
                    // It is on the network: the radio is free for the next one.
                    sources.close().await;
                    return set_up(link, session, progress, on_network()).await;
                }
                Answer::Busy => match progress.next_try() {
                    Some(next) => busy.push((next, device)),
                    None => failure.busy(progress),
                },
                Answer::Refused => {
                    sources.refused(&device);
                    // Nor under another name it may have announced itself with.
                    let another = |other: &Device| {
                        let mut addresses = other.addresses.iter();
                        !addresses.any(|address| device.addresses.contains(address))
                    };
                    devices.retain(another);
                    busy.retain(|(_, waiting)| another(waiting));
                    failure.refused(progress);
                }
                Answer::Failed(error) => failure.note(Weight::NoAnswer, error),
            }
            continue;
        }
        // None of them is the device of the pairing code, or it is busy: another one may have
        // the same discriminator, and is looked for in what is left of the time.
        let due = busy.iter().map(|(next, _)| *next).min();
        let found = match due {
            None => progress.unless_cancelled(sources.next(progress)).await??,
            Some(due) => {
                let found = select(sources.next(progress), Timer::at(due));
                match progress.unless_cancelled(found).await? {
                    Either::First(found) => found?,
                    Either::Second(()) => Candidate::Nothing,
                }
            }
        };
        match found {
            Candidate::Network(found) => {
                for device in found {
                    // A further address of a device that is busy is one more to ask it at.
                    match busy
                        .iter_mut()
                        .find(|(_, waiting)| waiting.instance == device.instance)
                    {
                        Some((_, waiting)) => waiting.addresses.extend(device.addresses),
                        None => devices.push_back(device),
                    }
                }
            }
            #[cfg(feature = "ble-transport")]
            Candidate::Bluetooth(peripheral) => {
                match over_bluetooth(link, pairing, options, sources, &peripheral, progress).await {
                    Attempt::Done(result) => return result,
                    Attempt::Busy => failure.busy(progress),
                    Attempt::Refused => failure.refused(progress),
                    Attempt::NotThisDevice(error) => failure.note(Weight::NoAnswer, error),
                }
            }
            Candidate::Nothing => {
                let Some(due) = due else { break };
                progress.unless_cancelled(Timer::at(due)).await?;
                let now = Instant::now();
                devices.extend(
                    busy.extract_if(.., |(next, _)| *next <= now)
                        .map(|(_, device)| device),
                );
            }
        }
    }
    Err(failure
        .0
        .map_or_else(|| sources.not_found(progress), |(_, error)| error))
}

/// How the attempt to commission a device over Bluetooth ended.
#[cfg(feature = "ble-transport")]
enum Attempt {
    /// It was the device of the pairing code, and this is the result of the commissioning.
    Done(Result<CommissionedNode, Error>),
    /// It has another passcode: another one may be the device.
    Refused,
    /// It was busy with another controller for as long as it was asked.
    Busy,
    /// It could not be connected to or gave no passcode session: another one may be the
    /// device.
    NotThisDevice(Error),
}

/// Ends every session with the peer at `address`: the link they ran over is gone.
#[cfg(feature = "ble-transport")]
fn expire_sessions(matter: &Matter<'_>, address: Address) {
    matter.with_state(|state| {
        state
            .sessions
            .expire_where(|session| session.get_peer_addr() == address && !session.is_expired());
    });
}

/// How long is waited before a device is connected to again: `BlueZ` needs a moment to clear
/// away the link that dropped, and answers a connect before that with an error.
#[cfg(feature = "ble-transport")]
const RECONNECT_PAUSE: Duration = Duration::from_millis(500);

/// How what was done over one link ended.
#[cfg(feature = "ble-transport")]
enum Linked {
    /// With this result.
    Ended(Attempt),
    /// The link dropped, for this reason, before the passcode session stood. Nothing was
    /// begun with the device that a new link does not begin again.
    Dropped(String),
}

/// Connects to the device the radio knows as `peripheral` and commissions it over that link.
/// The link is gone when this returns, however it ends.
///
/// A link that drops before the passcode session stands is connected again, for a while: at
/// the edge of the range many a connection lasts a second or two only, and the next one
/// holds. Once the session stands a drop ends the attempt, because the session goes with the
/// link.
#[cfg(feature = "ble-transport")]
async fn over_bluetooth<C: Crypto>(
    link: Link<'_, C>,
    pairing: &Pairing,
    options: &CommissioningOptions,
    sources: &mut Sources<'_, C>,
    peripheral: &str,
    progress: &Progress<'_>,
) -> Attempt {
    let node = progress.node;
    let bluetooth = link.bluetooth;
    let Some(hunt) = sources.hunt.as_mut() else {
        return Attempt::NotThisDevice(progress.failed("the radio was given back"));
    };
    // A radio does not connect while it scans.
    hunt.stop().await;
    let radio = hunt.radio();

    progress.reach(CommissioningStep::ConnectingBluetooth);
    log::debug!("node {node}: connecting to a device seen over Bluetooth");
    let until = bluetooth.link_deadline();
    // A connect that is cancelled is dropped, and the radio lets go of the device.
    let mut radio_link = match progress.unless_cancelled(radio.connect(peripheral)).await {
        Ok(Ok(radio_link)) => radio_link,
        Ok(Err(error)) => {
            log::debug!("node {node}: no Bluetooth link to a device: {error}");
            return Attempt::NotThisDevice(progress.radio_failed(&error));
        }
        Err(cancelled) => return Attempt::Done(Err(cancelled)),
    };
    loop {
        let address = hunt.link_address();
        let why = match over_link(link, pairing, options, radio_link, address, progress).await {
            Linked::Ended(attempt) => return attempt,
            Linked::Dropped(why) => why,
        };
        log::debug!("node {node}: the link dropped before the passcode session, connecting again");
        let again = connect_again(&*radio, peripheral, until);
        radio_link = match progress.unless_cancelled(again).await {
            Ok(Ok(Some(radio_link))) => radio_link,
            Ok(Ok(None)) => return Attempt::NotThisDevice(progress.failed(why)),
            Ok(Err(error)) => return Attempt::NotThisDevice(progress.radio_failed(&error)),
            Err(cancelled) => return Attempt::Done(Err(cancelled)),
        };
    }
}

/// Connects to a device again whose link dropped; `None` when that did not succeed by
/// `until`. An error is one that no further try would change.
#[cfg(feature = "ble-transport")]
async fn connect_again(
    radio: &dyn Radio,
    peripheral: &str,
    until: Instant,
) -> Result<Option<Box<dyn RadioLink>>, RadioError> {
    loop {
        Timer::after(RECONNECT_PAUSE).await;
        if Instant::now() >= until {
            return Ok(None);
        }
        match select(radio.connect(peripheral), Timer::at(until)).await {
            Either::First(Ok(link)) => return Ok(Some(link)),
            Either::First(Err(error)) if error.may_pass() => {
                log::debug!("no Bluetooth link to the device yet: {error}");
            }
            Either::First(Err(error)) => return Err(error),
            Either::Second(()) => return Ok(None),
        }
    }
}

/// Commissions the device at the other end of `radio_link`, whose messages are those of
/// `address`. The link is gone when this returns.
#[cfg(feature = "ble-transport")]
async fn over_link<C: Crypto>(
    link: Link<'_, C>,
    pairing: &Pairing,
    options: &CommissioningOptions,
    radio_link: Box<dyn RadioLink>,
    address: BtAddr,
    progress: &Progress<'_>,
) -> Linked {
    let node = progress.node;
    let bluetooth = link.bluetooth;
    let lost = Signal::new();
    let established = Signal::new();
    let needed = Cell::new(true);
    let session_stands = Cell::new(false);
    let pump = async {
        let end = bluetooth.pump(&*radio_link, address, &established).await;
        log::debug!("node {node}: {}", end.why);
        // Nothing reaches the device any more: what is asked of it from here on fails at
        // once instead of waiting for an answer that cannot come.
        bluetooth.close(address);
        expire_sessions(link.matter, Address::Btp(address));
        lost.raise();
        if !needed.get() {
            std::future::pending::<()>().await;
        }
        end
    };
    let work = async {
        // The handshake of the transport is part of connecting.
        if let Err(cancelled) = progress.unless_cancelled(established.wait()).await {
            return Attempt::Done(Err(cancelled));
        }
        log::debug!("node {node}: the Bluetooth transport to the device is up");
        progress.reach(CommissioningStep::EstablishingPase);
        // The link is kept while the device is busy.
        let session = loop {
            match ask(link, pairing, Address::Btp(address), progress).await {
                Ok(Answer::Session(session)) => break session,
                Ok(Answer::Busy) => {
                    let Some(next) = progress.next_try() else {
                        return Attempt::Busy;
                    };
                    if let Err(cancelled) = progress.unless_cancelled(Timer::at(next)).await {
                        return Attempt::Done(Err(cancelled));
                    }
                }
                Ok(Answer::Refused) => return Attempt::Refused,
                Ok(Answer::Failed(error)) => return Attempt::NotThisDevice(error),
                Err(cancelled) => return Attempt::Done(Err(cancelled)),
            }
        };
        session_stands.set(true);
        let over = OverRadio {
            lost: &lost,
            needed: &needed,
            options,
        };
        Attempt::Done(set_up(link, session, progress, Some(&over)).await)
    };
    let linked = match select(pump, work).await {
        Either::First(end) if end.dropped && !session_stands.get() => Linked::Dropped(end.why),
        Either::First(end) => Linked::Ended(Attempt::Done(Err(progress.failed(end.why)))),
        Either::Second(attempt) => Linked::Ended(attempt),
    };

    bluetooth.close(address);
    expire_sessions(link.matter, Address::Btp(address));
    if let Err(error) = radio_link.disconnect().await {
        log::debug!("node {node}: the Bluetooth link was not closed cleanly: {error}");
    }
    linked
}

/// Sets up the device at the other end of the passcode session `session`: reads what it
/// is, attests it, installs the fabric's credentials, gives it its network when it was
/// found over Bluetooth and needs one, and completes the commissioning on the network.
#[allow(clippy::too_many_lines)]
async fn set_up<C: Crypto>(
    link: Link<'_, C>,
    session: u32,
    progress: &Progress<'_>,
    radio: Radioed<'_>,
) -> Result<CommissionedNode, Error> {
    #[cfg(not(feature = "ble-transport"))]
    let _ = radio;
    let controller = link.controller;
    let node = progress.node;
    let cancel = progress.cancel;
    let index = controller.fabric_index()?;

    // The certificates of one device are signed with a copy of the signing key that lives as
    // long as this commissioning.
    let (signing_key, rcac, icac) = controller.signing_material()?;
    let mut noc_buffer = vec![0_u8; CERT_BUFFER_LEN];
    let mut cert_buffer = vec![0_u8; CERT_BUFFER_LEN];
    let mut generator =
        NocGenerator::create(signing_key.reference(), &rcac, &icac, &mut noc_buffer)
            .map_err(|error| progress.failed(reason(&error)))?;
    #[cfg_attr(not(feature = "ble-transport"), allow(unused_mut))]
    let mut commissioner = Commissioner::new(
        link.matter,
        link.crypto,
        index,
        &mut generator,
        &mut cert_buffer,
    );

    progress.reach(CommissioningStep::ReadingDeviceInfo);
    let info = progress
        .unless_abandoned(async {
            let vendor = link
                .read_on_session(
                    session,
                    ConcreteAttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, VENDOR_ID),
                )
                .await?;
            let product = link
                .read_on_session(
                    session,
                    ConcreteAttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, PRODUCT_ID),
                )
                .await?;
            Ok::<_, RsError>((unsigned(vendor), unsigned(product)))
        })
        .await;
    let (vendor_id, product_id) = match info {
        Ok(Ok(ids)) => ids,
        Ok(Err(error)) => {
            commissioner.end_pase(session);
            return Err(progress.failed(reason(&error)));
        }
        Err(cancelled) => {
            commissioner.end_pase(session);
            return Err(cancelled);
        }
    };

    // A device found over Bluetooth says which network it joins, and is given the one on
    // offer for it. One that needs a network nobody offered is refused here, before its
    // fail-safe is armed and anything of the fabric is installed on it.
    #[cfg(feature = "ble-transport")]
    let handover = match radio {
        None => None,
        Some(over) => {
            let read = progress
                .unless_abandoned(link.read_paths_on_session(session, &network_setup::paths()))
                .await;
            let reports = match read {
                Ok(Ok(reports)) => reports,
                Ok(Err(error)) => {
                    commissioner.end_pase(session);
                    return Err(progress.failed(reason(&error)));
                }
                Err(cancelled) => {
                    commissioner.end_pase(session);
                    return Err(cancelled);
                }
            };
            let device = DeviceNetworks::from_reports(&reports);
            let chosen = match network_setup::choose_network(&device.interfaces, over.options) {
                Ok(chosen) => Ok(chosen),
                Err(kind) => {
                    log::warn!(
                        "node {node} is not commissioned: the device joins a {kind} network and \
                         was offered none"
                    );
                    Err(Error::NetworkCredentialsMissing { node, kind })
                }
            };
            // What the device is given must be something it can be given.
            let chosen = chosen.and_then(|chosen| match chosen {
                Some(chosen) => {
                    network_setup::add_network(chosen.credentials).map(|_| Some(chosen))
                }
                None => Ok(None),
            });
            match chosen {
                Ok(chosen) => chosen.map(|chosen| Handover {
                    node,
                    session,
                    chosen,
                    plan: FailSafePlan::new(&device, &chosen.interface),
                    lost: over.lost,
                }),
                Err(error) => {
                    // The device may have armed a fail-safe of its own for the passcode
                    // session: disarming gives it back at once.
                    let _ = commissioner.disarm_fail_safe(session).await;
                    commissioner.end_pase(session);
                    return Err(error);
                }
            }
        }
    };
    // A device that is given a network keeps what is installed on it for as long as the
    // joining may take on top, and is looked for on the network for as long.
    #[cfg(feature = "ble-transport")]
    let fail_safe_secs = match &handover {
        Some(handover) => {
            commissioner = commissioner.with_case_attempts(handover.plan.lookups);
            handover.plan.secs
        }
        None => FAIL_SAFE_SECS,
    };
    #[cfg(not(feature = "ble-transport"))]
    let fail_safe_secs = FAIL_SAFE_SECS;

    if cancel.is_raised() {
        // Cancelled while the device was read: the device has armed a fail-safe of its own
        // for the passcode session, or none; disarming gives it back in both cases.
        let _ = commissioner.disarm_fail_safe(session).await;
        commissioner.end_pase(session);
        return Err(Error::CommissioningCancelled(node));
    }

    // The attestation: asked for and checked here, decided by the policy.
    let device = DeviceIds {
        vendor: vendor_id,
        product: product_id,
    };
    let attested = progress
        .unless_abandoned(attest(link, session, device, fail_safe_secs, progress))
        .await;
    let rejected = match attested {
        Ok(Ok(())) => progress.rejected(),
        Ok(Err(error)) => {
            let _ = commissioner.disarm_fail_safe(session).await;
            commissioner.end_pase(session);
            return Err(progress.error(&error));
        }
        Err(cancelled) => {
            commissioner.end_pase(session);
            return Err(cancelled);
        }
    };
    if cancel.is_raised() {
        let _ = commissioner.disarm_fail_safe(session).await;
        commissioner.end_pase(session);
        return Err(Error::CommissioningCancelled(node));
    }
    if !rejected.is_empty() {
        log::warn!(
            "node {node} is not commissioned: the attestation policy does not accept {}",
            kinds(&rejected)
        );
        // The device gets nothing of the fabric and is told to roll back at once.
        let _ = commissioner.disarm_fail_safe(session).await;
        commissioner.end_pase(session);
        return Err(Error::AttestationRejected {
            node,
            findings: rejected,
        });
    }

    let options = CommissionOptions {
        fail_safe_secs,
        // rs-matter verifies nothing itself: it goes on for every device or for none. The
        // attestation of this device was checked and accepted above.
        allow_test_attestation: true,
    };
    progress.over_pase.set(true);
    let phase1 = commissioner
        .commission_over_pase(session, &options, node.raw(), VALID_FOREVER, progress)
        .await
        .map_err(|error| progress.error(&error))?;
    progress.over_pase.set(false);
    if cancel.is_raised() {
        // Cancelled while the device was set up: every exchange has ended, so the session
        // is intact and the device is told to roll back.
        let _ = commissioner.disarm_fail_safe(session).await;
        commissioner.end_pase(session);
        return Err(Error::CommissioningCancelled(node));
    }

    // The network, for a device that was found over Bluetooth and joins one.
    #[cfg(feature = "ble-transport")]
    let mut unconfirmed = None;
    #[cfg(feature = "ble-transport")]
    if let Some(handover) = &handover {
        progress.over_pase.set(true);
        let joined = progress
            .unless_abandoned(async {
                progress.reach(CommissioningStep::ConfiguringNetwork);
                let id = handover
                    .configure(link, |error| progress.failed(reason(error)))
                    .await?;
                progress.reach(CommissioningStep::JoiningNetwork);
                // A device with one radio for Bluetooth and its network drops the link now.
                if let Some(over) = radio {
                    over.needed.set(false);
                }
                handover.join(link, id).await
            })
            .await;
        progress.over_pase.set(false);
        match joined {
            Ok(Ok(Joined::Confirmed)) => {}
            Ok(Ok(Joined::Unconfirmed)) => unconfirmed = Some(handover.chosen.credentials.kind()),
            Ok(Err(error)) => {
                log::warn!("node {node} is not commissioned: {error}");
                let _ = commissioner.disarm_fail_safe(session).await;
                commissioner.end_pase(session);
                return Err(error);
            }
            Err(cancelled) => {
                commissioner.end_pase(session);
                return Err(cancelled);
            }
        }
        if cancel.is_raised() {
            let _ = commissioner.disarm_fail_safe(session).await;
            commissioner.end_pase(session);
            return Err(Error::CommissioningCancelled(node));
        }
    }
    // The rest happens on the network. The link is of use for one thing more, telling the
    // device to roll back, and its loss ends nothing.
    #[cfg(feature = "ble-transport")]
    if let Some(over) = radio {
        over.needed.set(false);
    }

    // What the device answers while it is looked for is no announcement of its own.
    let _looking = controller.looking_for(node);
    let completed = commissioner.complete_via_case(&phase1, progress).await;
    #[cfg(feature = "ble-transport")]
    if let (Err(error), Some(kind)) = (&completed, unconfirmed)
        && error.code() != ErrorCode::Cancelled
        && !cancel.is_raised()
        && progress.step() == CommissioningStep::FindingOperational
    {
        // It never said that it joined, and it is not there.
        log::warn!(
            "node {node} is not commissioned: the device was not found on the {kind} network it \
             was told to join ({:?})",
            error.code()
        );
        return Err(Error::NetworkRefused {
            node,
            kind,
            reason: String::from("the device was not found on the network it was told to join"),
        });
    }
    completed.map_err(|error| progress.error(&error))?;

    log::info!("node {node} commissioned");
    Ok(CommissionedNode {
        node,
        vendor_id: vendor_id.map(VendorId::new),
        product_id: product_id.map(ProductId::new),
        findings: progress.findings.take(),
    })
}

/// Takes the controller's fabric off `node`: the node forgets the controller and, when the
/// fabric was its last, is commissionable again.
pub(crate) async fn decommission<C: Crypto>(link: Link<'_, C>, node: NodeId) -> Result<(), Error> {
    let path =
        ConcreteAttributePath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, CURRENT_FABRIC_INDEX);
    let reports = link.read(node, &[AttributePath::from(path)]).await?;
    let reported = reports
        .iter()
        .find(|report| report.path == path)
        .and_then(|report| report.value());
    let index = removal_index(node, reported)?;
    let result = link
        .invoke(
            node,
            CommandPath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, REMOVE_FABRIC),
            &Value::Struct(vec![(0, Value::U8(index.raw()))]),
            None,
        )
        .await;
    match result {
        Ok(answer) => removal_outcome(node, answer),
        // The node drops the session it was asked on with the fabric: an answer that did not
        // arrive any more after the request was acknowledged is no failure to remove it.
        Err(Error::NodeUnreachable(_)) => {
            log::debug!("node {node} did not answer the removal of the fabric");
            Err(Error::NodeUnreachable(node))
        }
        Err(error) => Err(error),
    }
}

/// The index of the controller's fabric on `node`, from what the node reported as its
/// `CurrentFabricIndex`.
fn removal_index(node: NodeId, reported: Option<&Value>) -> Result<FabricIndex, Error> {
    reported.and_then(admin::fabric_index).ok_or_else(|| {
        Error::Engine(format!(
            "node {node} did not say which of its fabrics is the controller's"
        ))
    })
}

/// What the answer to `RemoveFabric` means.
fn removal_outcome(node: NodeId, answer: InvokeResult) -> Result<(), Error> {
    match answer {
        InvokeResult::Response { fields, .. } => match admin::noc_status(&fields) {
            Some(admin::NOC_OK) => Ok(()),
            Some(status) => Err(Error::Engine(format!(
                "node {node} did not remove the fabric: status {status}"
            ))),
            None => Err(Error::Engine(format!(
                "node {node} answered the removal without a status"
            ))),
        },
        InvokeResult::Status(status) => Err(Error::InteractionRefused { node, status }),
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{
        CommandId, Discriminator, Error, InvokeResult, NodeId, PairingTarget, PeerStatus, Secret,
        Value,
    };

    use super::{Pairing, Place, removal_index, removal_outcome};

    const NODE: NodeId = NodeId::new(7);

    /// `number` in every width that holds it.
    fn widths(number: u64) -> Vec<Value> {
        let mut widths = vec![Value::U64(number)];
        if let Ok(number) = u32::try_from(number) {
            widths.push(Value::U32(number));
        }
        if let Ok(number) = u16::try_from(number) {
            widths.push(Value::U16(number));
        }
        if let Ok(number) = u8::try_from(number) {
            widths.push(Value::U8(number));
        }
        widths
    }

    fn noc_response(fields: Value) -> InvokeResult {
        InvokeResult::Response {
            command: CommandId::new(8),
            fields,
        }
    }

    fn message(error: Error) -> String {
        match error {
            Error::Engine(message) => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_fabric_index_is_read_in_any_width() {
        for index in [1, 2, 254] {
            for value in widths(index) {
                let read = removal_index(NODE, Some(&value)).map(|read| u64::from(read.raw()));
                assert_eq!(read, Ok(index), "{value:?}");
            }
        }
    }

    #[test]
    fn a_fabric_index_no_device_can_have_is_refused() {
        let mut values: Vec<Value> = [0, 255, 256, 0x1_0001, u64::MAX]
            .into_iter()
            .flat_map(widths)
            .collect();
        values.extend([
            Value::I8(1),
            Value::Utf8(String::from("1")),
            Value::Bool(true),
            Value::Null,
        ]);
        for value in values.iter().map(Some).chain([None]) {
            let text = message(removal_index(NODE, value).map(|_| ()).expect_err("refused"));
            assert!(
                text.contains("did not say which of its fabrics"),
                "{value:?}: {text}"
            );
        }
    }

    #[test]
    fn success_is_read_in_any_width() {
        for status in widths(0) {
            let answer = noc_response(Value::Struct(vec![(0, status.clone())]));
            assert_eq!(removal_outcome(NODE, answer), Ok(()), "{status:?}");
        }
    }

    #[test]
    fn another_status_is_no_removal() {
        for number in [11, 256] {
            for status in widths(number) {
                let answer = noc_response(Value::Struct(vec![(0, status)]));
                let text = message(removal_outcome(NODE, answer).expect_err("not removed"));
                assert!(
                    text.ends_with(&format!("did not remove the fabric: status {number}")),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn an_answer_without_a_status_is_no_removal() {
        for fields in [
            Value::Struct(Vec::new()),
            Value::Struct(vec![(1, Value::U8(0))]),
            Value::Struct(vec![(0, Value::Utf8(String::from("0")))]),
            Value::Struct(vec![(0, Value::I8(0))]),
            Value::Struct(vec![(0, Value::Null)]),
            Value::U8(0),
        ] {
            let answer = noc_response(fields.clone());
            let text = message(removal_outcome(NODE, answer).expect_err("not removed"));
            assert!(text.ends_with("without a status"), "{fields:?}: {text}");
        }
    }

    #[test]
    fn a_status_in_place_of_a_response_is_a_refusal() {
        let status = PeerStatus::SUCCESS;
        assert_eq!(
            removal_outcome(NODE, InvokeResult::Status(status)),
            Err(Error::InteractionRefused { node: NODE, status })
        );
    }

    fn code(text: &str) -> PairingTarget {
        PairingTarget::Code(Secret::new(String::from(text)))
    }

    #[test]
    fn pairing_codes_give_discriminator_and_passcode() {
        // The well-known codes of the test devices: passcode 20202021, discriminator 3840.
        let manual = Pairing::parse(&code("3497-011-2332")).expect("manual code");
        assert!(matches!(
            manual.place,
            Place::Announced(Discriminator::Short(15))
        ));
        assert_eq!(*manual.passcode.expose(), 20_202_021);

        let qr = Pairing::parse(&code("MT:-24J042C00KA0648G00")).expect("QR text");
        assert!(matches!(
            qr.place,
            Place::Announced(Discriminator::Long(3840))
        ));
        assert_eq!(*qr.passcode.expose(), 20_202_021);
    }

    #[test]
    fn anything_else_is_no_pairing_code() {
        for text in [
            "",
            "MT:",
            "MT:!!!",
            "1234",
            "3497-011-2333",
            "hello",
            "MT:-24J042",
        ] {
            assert!(
                matches!(Pairing::parse(&code(text)), Err(Error::InvalidPairingCode)),
                "{text:?}"
            );
        }
    }
}
