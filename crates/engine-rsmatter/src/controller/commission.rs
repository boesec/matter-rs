//! Commissioning a device into the controller's fabric, and taking it out again.
//!
//! The flow is rs-matter's commissioner, taken in its two halves so that the controller can
//! find the device itself, read what it says about itself and report every step:
//!
//! 1. the device is found by the discriminator of its pairing code (unless its address is
//!    given),
//! 2. a passcode session is established with it; when it refuses the passcode, the search
//!    goes on, because several devices may have the same discriminator,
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
use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;

use embassy_time::{Duration, Timer};

use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttributeId, AttributePath,
    ClusterId, CommandId, CommandPath, CommissionedNode, CommissioningStep, ConcreteAttributePath,
    ControllerEvent, Discriminator, EndpointId, Error, InvokeResult, NodeId, PairingTarget,
    ProductId, Secret, Value, VendorId,
};
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::Crypto;
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionHooks, CommissionOptions, CommissionStep, Commissioner};
use rs_matter::pairing::qr::QrPayload;
use rs_matter::sc::ExchangeInitiator;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::Address;
use rs_matter::utils::futures::{Either, select};

use super::attestation::{self, DeviceIds, TrustRoots};
use super::interact::Link;
use super::signal::Signal;
use super::state::Controller;

/// How long the device keeps what a commissioning installed without the commissioning being
/// completed.
pub(crate) const FAIL_SAFE_SECS: u16 = 60;

/// How long a cancel waits for the exchanges on the passcode session to end before it
/// abandons them, and with them the session.
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(5);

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
        Error::CommissioningFailed {
            node: self.node,
            step: self.step(),
            reason: reason.into(),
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
    progress: &Progress<'_>,
) -> Result<(), RsError> {
    progress.reach(CommissioningStep::ArmingFailSafe);
    attestation::arm_fail_safe(link.matter, link.crypto, session, FAIL_SAFE_SECS).await?;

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

/// Commissions the device `pairing` names as `node`.
pub(crate) async fn commission<C: Crypto>(
    link: Link<'_, C>,
    pairing: Pairing,
    node: NodeId,
    policy: &AttestationPolicy,
    cancel: &Signal,
) -> Result<CommissionedNode, Error> {
    let controller = link.controller;
    let index = controller.fabric_index()?;
    let progress = Progress {
        controller,
        node,
        policy,
        roots: controller.trust_roots()?,
        cancel,
        over_pase: Cell::new(false),
        last: Cell::new(None),
        findings: RefCell::new(Vec::new()),
    };

    let mut search = None;
    let mut addresses = match pairing.place {
        Place::At(address) => vec![address],
        Place::Announced(discriminator) => {
            progress.reach(CommissioningStep::Discovering);
            let search = search.insert(link.search(discriminator));
            let found = progress.unless_cancelled(search.next()).await?;
            if found.is_empty() {
                return Err(progress.failed(
                    "no commissionable device with the discriminator of the pairing code was found",
                ));
            }
            found
        }
    };

    progress.reach(CommissioningStep::EstablishingPase);
    let mut session = Err(progress.failed("the device has no address"));
    'devices: while !addresses.is_empty() {
        for address in addresses {
            let established = progress
                .unless_cancelled(Exchange::establish_pase(
                    link.matter,
                    link.crypto,
                    Address::Udp(address),
                    *pairing.passcode.expose(),
                ))
                .await?;
            match established {
                Ok(id) => {
                    session = Ok(id);
                    break 'devices;
                }
                Err(error) => {
                    log::debug!(
                        "no passcode session with the device at {address}: {:?}",
                        error.code()
                    );
                    session = Err(progress.failed(reason(&error)));
                }
            }
        }
        // None of them is the device of the pairing code: another one may have the same
        // discriminator, and is looked for in what is left of the time.
        addresses = match &mut search {
            Some(search) => progress.unless_cancelled(search.next()).await?,
            None => Vec::new(),
        };
    }
    drop(search);
    let session = session?;

    // The certificates of one device are signed with a copy of the signing key that lives as
    // long as this commissioning.
    let (signing_key, rcac, icac) = controller.signing_material()?;
    let mut noc_buffer = vec![0_u8; CERT_BUFFER_LEN];
    let mut cert_buffer = vec![0_u8; CERT_BUFFER_LEN];
    let mut generator =
        NocGenerator::create(signing_key.reference(), &rcac, &icac, &mut noc_buffer)
            .map_err(|error| progress.failed(reason(&error)))?;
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
        .unless_abandoned(attest(link, session, device, &progress))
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
        fail_safe_secs: FAIL_SAFE_SECS,
        // rs-matter verifies nothing itself: it goes on for every device or for none. The
        // attestation of this device was checked and accepted above.
        allow_test_attestation: true,
    };
    progress.over_pase.set(true);
    let phase1 = commissioner
        .commission_over_pase(session, &options, node.raw(), VALID_FOREVER, &progress)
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

    // What the device answers while it is looked for is no announcement of its own.
    let _looking = controller.looking_for(node);
    commissioner
        .complete_via_case(&phase1, &progress)
        .await
        .map_err(|error| progress.error(&error))?;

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
    let index = reports
        .iter()
        .find(|report| report.path == path)
        .and_then(|report| report.value())
        .and_then(|value| match value {
            Value::U8(index) => Some(*index),
            _ => None,
        })
        .ok_or_else(|| {
            Error::Engine(format!(
                "node {node} did not say which of its fabrics is the controller's"
            ))
        })?;
    let result = link
        .invoke(
            node,
            CommandPath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, REMOVE_FABRIC),
            &Value::Struct(vec![(0, Value::U8(index))]),
            None,
        )
        .await;
    match result {
        // NOCResponse: field 0 is the status, 0 for success.
        Ok(InvokeResult::Response { fields, .. }) => {
            let status = match &fields {
                Value::Struct(fields) => fields
                    .iter()
                    .find(|(tag, _)| *tag == 0)
                    .map(|(_, value)| value.clone()),
                _ => None,
            };
            match status {
                Some(Value::U8(0)) => Ok(()),
                other => Err(Error::Engine(format!(
                    "node {node} did not remove the fabric: {other:?}"
                ))),
            }
        }
        Ok(InvokeResult::Status(status)) => Err(Error::InteractionRefused { node, status }),
        // The node drops the session it was asked on with the fabric: an answer that did not
        // arrive any more after the request was acknowledged is no failure to remove it.
        Err(Error::NodeUnreachable(_)) => {
            log::debug!("node {node} did not answer the removal of the fabric");
            Err(Error::NodeUnreachable(node))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{Discriminator, Error, PairingTarget, Secret};

    use super::{Pairing, Place};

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
