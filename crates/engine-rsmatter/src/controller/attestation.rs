//! Device attestation: asking a device for the proof of what it is, and checking that proof.
//!
//! A commissioner must not hand a device the fabric's credentials before it knows that the
//! device is what it claims to be. The device proves it with a certificate chain and a
//! signature (Matter Core Specification, "Device Attestation"):
//!
//! - the **device attestation certificate** (DAC) holds the device's attestation key and
//!   names its vendor and product,
//! - the **product attestation intermediate** (PAI) of the vendor signed the DAC,
//! - a **product attestation authority** (PAA) signed the PAI. The PAAs are the trust roots:
//!   the controller is given them ([`TrustRoots`]), the device does not send one,
//! - the **attestation elements** carry the device's certification declaration and the nonce
//!   the controller chose, and are signed with the DAC's key together with the attestation
//!   challenge of the passcode session, so that the signature cannot be replayed on another
//!   session.
//!
//! [`request`] asks the device for the two certificates and the signed elements on the
//! passcode session. [`verify`] checks them and names everything that is wrong as
//! [`AttestationFinding`]s; it never decides. The policy of the commissioning decides which
//! findings are acceptable.
//!
//! # What is checked
//!
//! The rules follow "Device Attestation Procedure" and "Attestation Information Validation"
//! of the specification, as the reference SDK implements them in
//! <https://github.com/project-chip/connectedhomeip/blob/master/src/credentials/attestation_verifier/DefaultDeviceAttestationVerifier.cpp>:
//!
//! | Check | Finding |
//! |---|---|
//! | The responses and the attestation elements can be read | `malformed-attestation` |
//! | DAC and PAI are X.509 certificates that meet the requirements for their kind | `invalid-certificate-chain` |
//! | The DAC's basic constraints carry no path length | `invalid-certificate-chain` |
//! | The PAI signed the DAC, the PAA signed the PAI | `invalid-certificate-chain` |
//! | The PAA that signed the PAI is a trusted root | `unknown-root` |
//! | The DAC is valid now; PAI and PAA were valid when the DAC was issued | `certificate-expired` |
//! | Vendor and product ids agree along the chain | `certificate-id-mismatch` |
//! | The elements echo the controller's nonce | `nonce-mismatch` |
//! | The DAC's key signed the elements and the session's challenge | `invalid-attestation-signature` |
//! | The certification declaration is signed by a key of the CSA, over a SHA-256 digest | `unknown-declaration-signer`, `test-declaration-signer`, `invalid-declaration-signature` |
//! | The declaration covers the vendor and product ids of the device and of its certificates | `declaration-id-mismatch` |
//! | A list of authorized roots in the declaration, even an empty one, names the chain's root | `declaration-id-mismatch` |
//!
//! The validity of the chain is judged as the reference SDK does: the device's own
//! certificate against the clock, its issuers against the day the device's certificate was
//! issued, so that a device made while its intermediate was valid stays commissionable.
//! Revocation is not checked.
//!
//! The parsers of the certificates and of the certification declaration, the keys the CSA
//! signs declarations with and the signature primitives are rs-matter's. This module adds the
//! exchange, the chain, the signature over the elements and the mapping to findings.
//!
//! # Where the check differs from rs-matter's parsers
//!
//! The verdicts follow the reference SDK's commissioner, proven against all of its commissioner
//! test vectors (`credentials/development/commissioner_dut` of connectedhomeip). Where
//! rs-matter's parsers judge a case differently, this module adjusts around them, never inside
//! them:
//!
//! - rs-matter refuses a certificate with a critical extended key usage extension, and one
//!   whose vendor and product ids are only in the fallback encoding of its common name
//!   (`Mvid:FFF1 Mpid:8000`, Matter Core Specification, "Encoding of Vendor ID and Product ID
//!   in subject and issuer fields"). The reference SDK accepts both. The parsers are therefore
//!   given a copy of the certificate without that extension and with the fallback ids written
//!   as Matter attributes ([`readable`]); the signature is always checked over the bytes the
//!   device sent.
//! - rs-matter accepts a DAC whose basic constraints carry a path length, ignores the digest
//!   algorithms of the signed declaration, and does not tell an empty list of authorized roots
//!   from a missing one. Each has a check of its own here.
//!
//! # Trust roots
//!
//! The engine ships no root certificates. Every root comes from the product through
//! [`AttestationTrust::additional_roots`]; [`AttestationTrust::built_in_roots`] selects
//! nothing here.
//!
//! # The clock
//!
//! A board without a battery-backed clock starts in 1970 and would find every certificate
//! not yet valid. The time used is therefore never earlier than the time this crate was
//! built ([`time_for_validity`]), the "last known good time" of the reference SDK.
//!
//! # Secrets
//!
//! The attestation challenge is key material of the session. It is used to verify the
//! signature and appears in no finding, log line or error; [`Evidence`] has no `Debug`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use matter_rs_engine::{AttestationFinding, AttestationFindingKind, AttestationTrust};
use rand::Rng as _;
use rs_matter::Matter;
use rs_matter::attest::cd::{
    CertificationElements, CertificationType, CmsSignedData, DeviceInfoForAttestation,
};
use rs_matter::attest::cd_keys::{is_test_cd_key, lookup_cd_signing_key};
use rs_matter::cert::der_utils::ecdsa_der_to_raw;
use rs_matter::cert::x509::cert::{DacCert, PaaCert, PaiCert};
use rs_matter::crypto::{
    CanonPkcPublicKeyRef, CanonPkcSignatureRef, Crypto, PublicKey, test_only_crypto,
};
use rs_matter::dm::clusters::decl::general_commissioning::{
    CommissioningErrorEnum, GeneralCommissioningClient,
};
use rs_matter::dm::clusters::decl::operational_credentials::{
    CertificateChainTypeEnum, OperationalCredentialsClient,
};
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::tlv::{FromTLV, OctetStr, TLVElement};
use rs_matter::transport::exchange::Exchange;

/// The length of the nonce of an attestation request.
pub(crate) const NONCE_LEN: usize = 32;

/// The length of the attestation challenge of a session.
pub(crate) const CHALLENGE_LEN: usize = 16;

/// The length of the identifier of a key: the SHA-1 hash of the public key.
pub const KEY_ID_LEN: usize = 20;

/// The length of a raw P-256 signature, `r` followed by `s`.
const SIGNATURE_LEN: usize = 64;

/// The length of an uncompressed P-256 point.
const PUBLIC_KEY_LEN: usize = 65;

/// The endpoint the commissioning clusters live on.
const ROOT_ENDPOINT: u16 = 0;

/// The context tags of the attestation elements.
const ELEMENTS_DECLARATION: u8 = 1;
const ELEMENTS_NONCE: u8 = 2;

/// The context tag of the list of authorized roots in the content of a certification
/// declaration.
const DECLARATION_AUTHORIZED_ROOTS: u8 = 11;

/// The time this crate was built, in seconds since the Unix epoch; the build script sets it.
const BUILD_TIME: &str = env!("MATTER_RS_BUILD_TIME");

/// The trusted root certificates of a controller, by the identifier of their key.
#[derive(Default)]
pub(crate) struct TrustRoots {
    roots: Vec<Root>,
}

struct Root {
    key_id: [u8; KEY_ID_LEN],
    der: Vec<u8>,
}

impl TrustRoots {
    /// The roots of `trust`. A certificate that is no self-signed product attestation
    /// authority is left out with a warning; so is one whose key is in the set already.
    pub(crate) fn new(trust: &AttestationTrust) -> Self {
        let mut roots: Vec<Root> = Vec::new();
        for (index, der) in trust.additional_roots.iter().enumerate() {
            match paa_key_id(der) {
                Ok(key_id) if roots.iter().any(|root| root.key_id == key_id) => {
                    log::debug!(
                        "trusted root {index} has the key {} of an earlier one, left out",
                        hex(&key_id)
                    );
                }
                Ok(key_id) => roots.push(Root {
                    key_id,
                    der: der.clone(),
                }),
                Err(error) => log::warn!("trusted root {index} is left out: {error}"),
            }
        }
        if roots.is_empty() {
            log::warn!(
                "the controller has no trusted attestation root: every device will have the \
                 finding unknown-root"
            );
        } else {
            log::info!("the controller trusts {} attestation roots", roots.len());
        }
        Self { roots }
    }

    fn find(&self, key_id: &[u8]) -> Option<&Root> {
        self.roots.iter().find(|root| root.key_id == key_id)
    }

    /// How many roots are trusted.
    pub(crate) fn len(&self) -> usize {
        self.roots.len()
    }
}

thread_local! {
    /// The roots the controller on this engine thread trusts.
    ///
    /// An engine thread runs one node and one controller, and every commissioning of that
    /// controller runs on it, so the thread is exactly the scope of the trust.
    static TRUST: RefCell<Rc<TrustRoots>> = RefCell::new(Rc::new(TrustRoots::default()));
}

/// Sets what the controller on this engine thread trusts, when the controller is started.
pub(crate) fn set_trust(trust: &AttestationTrust) {
    let roots = Rc::new(TrustRoots::new(trust));
    TRUST.with(|slot| *slot.borrow_mut() = roots);
}

/// What the controller on this engine thread trusts.
pub(crate) fn trust() -> Rc<TrustRoots> {
    TRUST.with(|slot| Rc::clone(&slot.borrow()))
}

/// Why a certificate is no product attestation authority certificate a controller can trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no trust root: {reason}")]
pub struct NotATrustRoot {
    reason: &'static str,
}

/// The identifier of the key of a product attestation authority certificate.
///
/// The certificate is given as DER-encoded X.509. It is accepted when it meets the
/// requirements of the Matter specification for such a certificate (a certificate authority
/// whose issuer is its subject, with a subject key identifier of 20 bytes and no product id)
/// and its signature verifies with its own key. This is the check a product applies to a
/// root certificate before it trusts it, for example one fetched from the Distributed
/// Compliance Ledger.
///
/// # Errors
///
/// [`NotATrustRoot`] with the reason when the certificate is anything else.
pub fn paa_key_id(der: &[u8]) -> Result<[u8; KEY_ID_LEN], NotATrustRoot> {
    let refuse = |reason: &'static str| NotATrustRoot { reason };
    let certificate = PaaCert::new(der)
        .map_err(|_| refuse("it is no X.509 certificate of a product attestation authority"))?;
    let key_id: [u8; KEY_ID_LEN] = certificate
        .subject_key_id()
        .ok()
        .and_then(|key_id| key_id.try_into().ok())
        .ok_or_else(|| refuse("it has no subject key identifier of 20 bytes"))?;
    let outer = Outer::split(der).ok_or_else(|| refuse("its signature cannot be read"))?;
    let key = certificate
        .public_key()
        .map_err(|_| refuse("it has no public key"))?;
    // Verifying needs neither randomness nor a private key of this node.
    if !signed_by(&test_only_crypto(), key, outer.signed, &outer.signature) {
        return Err(refuse("it is not signed with its own key"));
    }
    Ok(key_id)
}

/// What a device answered to the attestation requests of one commissioning.
pub(crate) struct Evidence {
    /// The device attestation certificate, as the device sent it.
    pub(crate) dac: Vec<u8>,
    /// The product attestation intermediate certificate, as the device sent it.
    pub(crate) pai: Vec<u8>,
    /// The attestation elements, as the device sent them.
    pub(crate) elements: Vec<u8>,
    /// The signature over the elements and the challenge, as the device sent it.
    pub(crate) signature: Vec<u8>,
    /// The nonce the controller sent.
    pub(crate) nonce: [u8; NONCE_LEN],
    /// The attestation challenge of the session the device was asked on.
    pub(crate) challenge: [u8; CHALLENGE_LEN],
}

/// What the device says it is in its Basic Information cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceIds {
    pub(crate) vendor: Option<u16>,
    pub(crate) product: Option<u16>,
}

/// The time certificates are checked against: `system`, but never earlier than the time this
/// crate was built. Both are seconds since the Unix epoch.
pub(crate) fn time_for_validity(system: u64) -> u64 {
    system.max(build_time())
}

/// The time this crate was built, in seconds since the Unix epoch.
pub(crate) fn build_time() -> u64 {
    // The build script writes digits only; a build without it would not compile.
    BUILD_TIME.parse().unwrap_or(0)
}

/// The time certificates are checked against now.
pub(crate) fn now() -> u64 {
    let system = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    time_for_validity(system)
}

/// Arms the fail-safe of the device on the passcode session `session` for `seconds`.
pub(crate) async fn arm_fail_safe<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    session: u32,
    seconds: u16,
) -> Result<(), RsError> {
    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, session)?;
    let handle = exchange
        .general_commissioning()
        .arm_fail_safe(ROOT_ENDPOINT, |request| {
            request.expiry_length_seconds(seconds)?.breadcrumb(0)?.end()
        })
        .await?;
    let code = handle.response()?.error_code()?;
    handle.complete().await?;
    if code == CommissioningErrorEnum::OK {
        Ok(())
    } else {
        Err(ErrorCode::Failure.into())
    }
}

async fn certificate<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    session: u32,
    kind: CertificateChainTypeEnum,
) -> Result<Vec<u8>, RsError> {
    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, session)?;
    let handle = exchange
        .operational_credentials()
        .certificate_chain_request(ROOT_ENDPOINT, |request| {
            request.certificate_type(kind)?.end()
        })
        .await?;
    let certificate = handle.response()?.certificate()?.0.to_vec();
    handle.complete().await?;
    Ok(certificate)
}

/// Asks the device on the passcode session `session` for its attestation certificates and
/// for its attestation, signed over a fresh nonce.
pub(crate) async fn request<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    session: u32,
) -> Result<Evidence, RsError> {
    let mut nonce = [0_u8; NONCE_LEN];
    crypto.rand()?.fill_bytes(&mut nonce);

    let dac = certificate(
        matter,
        crypto,
        session,
        CertificateChainTypeEnum::DACCertificate,
    )
    .await?;
    let pai = certificate(
        matter,
        crypto,
        session,
        CertificateChainTypeEnum::PAICertificate,
    )
    .await?;

    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, session)?;
    let handle = exchange
        .operational_credentials()
        .attestation_request(ROOT_ENDPOINT, |request| {
            request.attestation_nonce(OctetStr::new(&nonce))?.end()
        })
        .await?;
    let (elements, signature) = {
        let response = handle.response()?;
        (
            response.attestation_elements()?.0.to_vec(),
            response.attestation_signature()?.0.to_vec(),
        )
    };
    handle.complete().await?;

    // The challenge both sides derived when the session was established.
    let challenge = matter
        .with_state(|state| {
            state
                .sessions
                .get(session)
                .and_then(|session| session.get_att_challenge().map(|key| *key.access()))
        })
        .ok_or(ErrorCode::NoSession)?;

    Ok(Evidence {
        dac,
        pai,
        elements,
        signature,
        nonce,
        challenge,
    })
}

/// The findings of a check, in the order they were made.
#[derive(Default)]
struct Findings(Vec<AttestationFinding>);

impl Findings {
    fn add(&mut self, kind: AttestationFindingKind, detail: impl Into<String>) {
        self.0.push(AttestationFinding {
            kind,
            detail: detail.into(),
        });
    }
}

/// Checks what a device answered and returns everything that is wrong with it; nothing for
/// a device that proved what it is. `now` is the time certificates are checked against
/// ([`now`]).
pub(crate) fn verify<C: Crypto>(
    crypto: &C,
    evidence: &Evidence,
    device: DeviceIds,
    roots: &TrustRoots,
    now: u64,
) -> Vec<AttestationFinding> {
    let mut findings = Findings::default();
    let chain = check_chain(
        crypto,
        &evidence.dac,
        &evidence.pai,
        roots,
        now,
        &mut findings,
    );
    let declaration = check_attestation(crypto, evidence, &mut findings);
    if let Some(declaration) = declaration {
        check_declaration(crypto, declaration, device, chain.as_ref(), &mut findings);
    }
    findings.0
}

/// What the certificate chain says about the device, for the check of the declaration.
struct Chain {
    dac_vendor: u16,
    dac_product: u16,
    pai_vendor: u16,
    /// The product id of the intermediate, when it is bound to one product.
    pai_product: Option<u16>,
    /// The key of the trusted root the chain ends at, when it ends at one.
    root: Option<[u8; KEY_ID_LEN]>,
}

/// Checks the certificate chain from the device's certificate up to a trusted root.
fn check_chain<C: Crypto>(
    crypto: &C,
    dac_der: &[u8],
    pai_der: &[u8],
    roots: &TrustRoots,
    now: u64,
    findings: &mut Findings,
) -> Option<Chain> {
    let dac_readable = readable(dac_der);
    let pai_readable = readable(pai_der);
    let dac = parse(
        dac_der,
        &dac_readable,
        "device attestation certificate",
        findings,
        DacCert::new,
    );
    let pai = parse(
        pai_der,
        &pai_readable,
        "product attestation intermediate certificate",
        findings,
        PaiCert::new,
    );
    let (Some((dac, dac_outer)), Some((pai, pai_outer))) = (dac, pai) else {
        return None;
    };
    // Requirements of the kind that rs-matter's parser does not enforce.
    if limits_path_length(dac_der) {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            "the basic constraints of the device attestation certificate limit a path length, \
             which only a certificate authority may",
        );
    }
    for (der, what) in [
        (dac_der, "device attestation certificate"),
        (pai_der, "intermediate certificate"),
    ] {
        if Outer::split(der).is_some_and(|outer| fallback_ids(outer.subject).is_err()) {
            findings.add(
                AttestationFindingKind::InvalidCertificateChain,
                format!(
                    "the common name of the {what} names a vendor or product id that is not \
                     four uppercase hexadecimal digits"
                ),
            );
        }
    }
    // A certificate that parsed has every field its kind requires.
    let (
        Ok(dac_vendor),
        Ok(dac_product),
        Ok(pai_vendor),
        Ok(dac_authority),
        Ok(pai_key_id),
        Ok(pai_authority),
        Ok(pai_key),
        Ok(dac_not_before),
    ) = (
        dac.vendor_id(),
        dac.product_id(),
        pai.vendor_id(),
        dac.authority_key_id(),
        pai.subject_key_id(),
        pai.authority_key_id(),
        pai.public_key(),
        dac.not_before_unix(),
    )
    else {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            "a certificate of the device lacks a field its kind requires",
        );
        return None;
    };
    let pai_product = pai.product_id().ok();

    // The intermediate issued the device's certificate.
    if dac_authority != pai_key_id {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            format!(
                "the device attestation certificate names the issuer key {}, the intermediate \
                 the device sent has the key {}",
                hex(dac_authority),
                hex(pai_key_id)
            ),
        );
    } else if !signed_by(crypto, pai_key, dac_outer.signed, &dac_outer.signature) {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            "the device attestation certificate is not signed by the intermediate the device \
             sent",
        );
    }

    // The ids along the chain.
    if dac_vendor != pai_vendor {
        findings.add(
            AttestationFindingKind::CertificateIdMismatch,
            format!(
                "the device attestation certificate is for vendor {dac_vendor:#06x}, its \
                 intermediate for vendor {pai_vendor:#06x}"
            ),
        );
    }
    if let Some(pai_product) = pai_product.filter(|product| *product != dac_product) {
        findings.add(
            AttestationFindingKind::CertificateIdMismatch,
            format!(
                "the device attestation certificate is for product {dac_product:#06x}, its \
                 intermediate for product {pai_product:#06x}"
            ),
        );
    }

    // The device's certificate against the clock.
    match dac.is_valid_at(now) {
        Ok(true) => {}
        Ok(false) if now < dac_not_before => findings.add(
            AttestationFindingKind::CertificateExpired,
            "the device attestation certificate is not valid yet",
        ),
        Ok(false) => findings.add(
            AttestationFindingKind::CertificateExpired,
            "the device attestation certificate has expired",
        ),
        Err(_) => findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            "the validity of the device attestation certificate cannot be read",
        ),
    }
    // Its issuers against the day it was issued.
    check_validity_of_issuer(
        pai.is_valid_at(dac_not_before),
        "the intermediate certificate",
        findings,
    );

    // The root.
    let root = match roots.find(pai_authority) {
        None => {
            findings.add(
                AttestationFindingKind::UnknownRoot,
                format!(
                    "the intermediate certificate of vendor {pai_vendor:#06x} was issued by the \
                     key {}, which is none of the {} trusted roots",
                    hex(pai_authority),
                    roots.len()
                ),
            );
            None
        }
        Some(root) => {
            check_root(
                crypto,
                root,
                pai_vendor,
                pai_outer,
                dac_not_before,
                findings,
            );
            Some(root.key_id)
        }
    };

    Some(Chain {
        dac_vendor,
        dac_product,
        pai_vendor,
        pai_product,
        root,
    })
}

/// Checks the intermediate against the trusted root that names its issuer key.
fn check_root<C: Crypto>(
    crypto: &C,
    root: &Root,
    pai_vendor: u16,
    pai_outer: Outer<'_>,
    dac_not_before: u64,
    findings: &mut Findings,
) {
    // A root was parsed when it was taken into the set.
    let Ok(paa) = PaaCert::new(&root.der) else {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            "the trusted root cannot be read",
        );
        return;
    };
    let signed = paa
        .public_key()
        .is_ok_and(|key| signed_by(crypto, key, pai_outer.signed, &pai_outer.signature));
    if !signed {
        findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            format!(
                "the intermediate certificate is not signed by the trusted root {}",
                hex(&root.key_id)
            ),
        );
    }
    // A root may be bound to one vendor.
    if let Ok(paa_vendor) = paa.vendor_id()
        && paa_vendor != pai_vendor
    {
        findings.add(
            AttestationFindingKind::CertificateIdMismatch,
            format!(
                "the intermediate certificate is for vendor {pai_vendor:#06x}, its root for \
                 vendor {paa_vendor:#06x}"
            ),
        );
    }
    check_validity_of_issuer(
        paa.is_valid_at(dac_not_before),
        "the trusted root",
        findings,
    );
}

fn check_validity_of_issuer<E>(valid: Result<bool, E>, what: &str, findings: &mut Findings) {
    match valid {
        Ok(true) => {}
        Ok(false) => findings.add(
            AttestationFindingKind::CertificateExpired,
            format!("{what} was not valid when the device attestation certificate was issued"),
        ),
        Err(_) => findings.add(
            AttestationFindingKind::InvalidCertificateChain,
            format!("the validity of {what} cannot be read"),
        ),
    }
}

/// Reads one certificate of the device with rs-matter's parser for its kind, which also
/// enforces the requirements of the kind. The parser reads `readable`, the certificate as
/// [`readable`] gives it; the parts its signature is about come from `der`, the bytes the
/// device sent. A certificate the parser refuses is looked at once more only to name the
/// finding.
fn parse<'a, 'b, T>(
    der: &'a [u8],
    readable: &'b [u8],
    what: &str,
    findings: &mut Findings,
    parser: impl FnOnce(&'b [u8]) -> Result<T, rs_matter::cert::CertError>,
) -> Option<(T, Outer<'a>)> {
    let Some(outer) = Outer::split(der) else {
        findings.add(
            AttestationFindingKind::MalformedAttestation,
            format!("the {what} is no X.509 certificate"),
        );
        return None;
    };
    match parser(readable) {
        Ok(certificate) => Some((certificate, outer)),
        Err(_) => {
            let names = Outer::split(readable).unwrap_or(outer);
            let issuer = MatterIds::of(names.issuer);
            let subject = MatterIds::of(names.subject);
            if issuer.contradicts(subject) {
                findings.add(
                    AttestationFindingKind::CertificateIdMismatch,
                    format!(
                        "the {what} is for {subject}, its issuer is named as being for {issuer}"
                    ),
                );
            } else {
                findings.add(
                    AttestationFindingKind::InvalidCertificateChain,
                    format!("the {what} does not meet the requirements for its kind"),
                );
            }
            None
        }
    }
}

/// Checks the attestation elements and their signature. Returns the certification
/// declaration the elements carry, when they can be read.
fn check_attestation<'a, C: Crypto>(
    crypto: &C,
    evidence: &'a Evidence,
    findings: &mut Findings,
) -> Option<&'a [u8]> {
    let elements = read_elements(&evidence.elements);
    match &elements {
        None => findings.add(
            AttestationFindingKind::MalformedAttestation,
            "the attestation elements cannot be read",
        ),
        Some(elements) if elements.nonce != evidence.nonce => findings.add(
            AttestationFindingKind::NonceMismatch,
            "the attestation elements do not carry the nonce of this commissioning",
        ),
        Some(_) => {}
    }

    // The signature is checked whatever the elements say: it covers their bytes.
    let dac = readable(&evidence.dac);
    let key = Outer::split(&evidence.dac).and_then(|_| {
        DacCert::new(&dac)
            .ok()
            .and_then(|dac| dac.public_key().ok())
    });
    match (
        <&[u8; SIGNATURE_LEN]>::try_from(&evidence.signature[..]),
        key,
    ) {
        (Err(_), _) => findings.add(
            AttestationFindingKind::MalformedAttestation,
            format!(
                "the attestation signature has {} bytes, not {SIGNATURE_LEN}",
                evidence.signature.len()
            ),
        ),
        // Without the device's key there is nothing to verify with; the certificate has its
        // own finding.
        (Ok(_), None) => {}
        (Ok(signature), Some(key)) => {
            let mut signed = Vec::with_capacity(evidence.elements.len() + evidence.challenge.len());
            signed.extend_from_slice(&evidence.elements);
            signed.extend_from_slice(&evidence.challenge);
            if !signed_by(crypto, key, &signed, signature) {
                findings.add(
                    AttestationFindingKind::InvalidAttestationSignature,
                    "the attestation is not signed with the key of the device attestation \
                     certificate for this session",
                );
            }
        }
    }

    elements.map(|elements| elements.declaration)
}

/// The fields of the attestation elements the check uses.
pub(crate) struct Elements<'a> {
    pub(crate) declaration: &'a [u8],
    pub(crate) nonce: &'a [u8],
}

/// Reads the attestation elements: a structure with the certification declaration, the
/// nonce, a timestamp and optional further fields, which are not looked at.
pub(crate) fn read_elements(elements: &[u8]) -> Option<Elements<'_>> {
    let root = TLVElement::new(elements).structure().ok()?;
    let declaration = OctetStr::from_tlv(&root.ctx(ELEMENTS_DECLARATION).ok()?).ok()?;
    let nonce = OctetStr::from_tlv(&root.ctx(ELEMENTS_NONCE).ok()?).ok()?;
    Some(Elements {
        declaration: declaration.0,
        nonce: nonce.0,
    })
}

/// Checks the certification declaration: who signed it, and whether it covers the device.
fn check_declaration<C: Crypto>(
    crypto: &C,
    declaration: &[u8],
    device: DeviceIds,
    chain: Option<&Chain>,
    findings: &mut Findings,
) {
    let Ok(signed) = CmsSignedData::parse(declaration) else {
        findings.add(
            AttestationFindingKind::MalformedAttestation,
            "the certification declaration cannot be read",
        );
        return;
    };
    if !digest_is_sha256(declaration) {
        findings.add(
            AttestationFindingKind::InvalidDeclarationSignature,
            "the certification declaration is signed over another digest than SHA-256 alone",
        );
    }

    match lookup_cd_signing_key(signed.signer_key_id) {
        None => findings.add(
            AttestationFindingKind::UnknownDeclarationSigner,
            format!(
                "the certification declaration is signed by the key {}, which is no key of \
                 the Connectivity Standards Alliance",
                hex(signed.signer_key_id)
            ),
        ),
        Some(key) => {
            if is_test_cd_key(signed.signer_key_id) {
                findings.add(
                    AttestationFindingKind::TestDeclarationSigner,
                    "the certification declaration is signed by the test key of the Matter \
                     SDKs: the device is not certified",
                );
            }
            if !signed_by(crypto, key, signed.cd_content, &signed.signature_raw) {
                findings.add(
                    AttestationFindingKind::InvalidDeclarationSignature,
                    "the signature of the certification declaration does not verify",
                );
            }
        }
    }

    let Ok(content) = CertificationElements::decode(signed.cd_content) else {
        findings.add(
            AttestationFindingKind::MalformedAttestation,
            "the content of the certification declaration cannot be read",
        );
        return;
    };
    // A list of authorized roots that is there but empty authorizes no root at all; rs-matter
    // reads it as no list.
    if content.authorized_paa_list_count == 0 && lists_authorized_roots(signed.cd_content) {
        findings.add(
            AttestationFindingKind::DeclarationIdMismatch,
            "the certification declaration has an empty list of authorized roots, so it \
             authorizes the root of no device",
        );
    }
    // The test key certifies nothing: a declaration it signed cannot be an official one.
    if is_test_cd_key(signed.signer_key_id)
        && content.certification_type == CertificationType::Official
    {
        findings.add(
            AttestationFindingKind::InvalidDeclarationSignature,
            "the certification declaration claims an official certification and is signed \
             by the test key of the Matter SDKs",
        );
    }
    // Without the chain the ids of the certificates are unknown, and the chain has findings
    // of its own.
    let Some(chain) = chain else {
        return;
    };
    let (Some(vendor), Some(product)) = (device.vendor, device.product) else {
        findings.add(
            AttestationFindingKind::DeclarationIdMismatch,
            "the device did not report its vendor and product id, so its certification \
             declaration cannot be compared with them",
        );
        return;
    };
    let info = DeviceInfoForAttestation {
        vendor_id: vendor,
        product_id: product,
        dac_vendor_id: chain.dac_vendor,
        dac_product_id: chain.dac_product,
        pai_vendor_id: chain.pai_vendor,
        pai_product_id: chain.pai_product.unwrap_or(0),
        paa_skid: chain.root.unwrap_or([0; KEY_ID_LEN]),
    };
    // The list of authorized roots can only be compared when the root is known.
    let mut content = content;
    if chain.root.is_none() {
        content.authorized_paa_list_count = 0;
    }
    if content.validate(&info).is_err() {
        findings.add(
            AttestationFindingKind::DeclarationIdMismatch,
            format!(
                "the certification declaration (vendor {:#06x}) does not cover the device \
                 (vendor {vendor:#06x}, product {product:#06x}) with its certificates (vendor \
                 {:#06x}, product {:#06x})",
                content.vendor_id, info.dac_vendor_id, info.dac_product_id
            ),
        );
    }
}

/// Whether the content of a certification declaration has a list of authorized roots, empty
/// or not.
fn lists_authorized_roots(content: &[u8]) -> bool {
    TLVElement::new(content)
        .structure()
        .is_ok_and(|root| root.ctx(DECLARATION_AUTHORIZED_ROOTS).is_ok())
}

/// Whether the digest algorithms of a signed certification declaration are SHA-256 alone, as
/// the Matter specification requires ("Certification Declaration", CMS format): the
/// `digestAlgorithms` of its `SignedData`. `false` for anything that is not shaped like one.
fn digest_is_sha256(cms: &[u8]) -> bool {
    let algorithms = || -> Option<bool> {
        let mut input = cms;
        let info = expect(&mut input, TAG_SEQUENCE)?;
        let mut info = info.value;
        let _content_type = expect(&mut info, TAG_OBJECT_ID)?;
        let content = expect(&mut info, TAG_CONTEXT_0)?;
        let mut content = content.value;
        let signed_data = expect(&mut content, TAG_SEQUENCE)?;
        let mut signed_data = signed_data.value;
        let _version = expect(&mut signed_data, TAG_INTEGER)?;
        let algorithms = expect(&mut signed_data, TAG_SET)?;
        let mut algorithms = algorithms.value;
        let algorithm = expect(&mut algorithms, TAG_SEQUENCE)?;
        let mut algorithm = algorithm.value;
        let id = expect(&mut algorithm, TAG_OBJECT_ID)?;
        Some(algorithms.is_empty() && id.value == OID_SHA256)
    };
    algorithms().unwrap_or(false)
}

/// Whether `signature` is the signature of the key `key` over `signed`.
fn signed_by<C: Crypto>(
    crypto: &C,
    key: &[u8],
    signed: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> bool {
    let Ok(key) = <&[u8; PUBLIC_KEY_LEN]>::try_from(key) else {
        return false;
    };
    crypto
        .pub_key(CanonPkcPublicKeyRef::new(key))
        .and_then(|key| key.verify(signed, CanonPkcSignatureRef::new(signature)))
        .unwrap_or(false)
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

// The outer structure of an X.509 certificate. rs-matter's parser gives the fields of a
// certificate but neither the bytes its signature covers nor the signature, and it says
// nothing about why it refuses one. These few functions read exactly that much of the DER
// encoding (ITU-T X.690) and nothing else.

const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OBJECT_ID: u8 = 0x06;
const TAG_BOOLEAN: u8 = 0x01;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_UTF8_STRING: u8 = 0x0C;
const TAG_VERSION: u8 = 0xA0;
const TAG_CONTEXT_0: u8 = 0xA0;
const TAG_EXTENSIONS: u8 = 0xA3;

/// The object identifiers of the common name attribute, of the basic constraints and extended
/// key usage extensions, and of SHA-256, in their encoding.
const OID_COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];
const OID_BASIC_CONSTRAINTS: [u8; 3] = [0x55, 0x1D, 0x13];
const OID_EXTENDED_KEY_USAGE: [u8; 3] = [0x55, 0x1D, 0x25];
const OID_SHA256: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];

/// The object identifiers of the Matter vendor id and product id attributes of a name,
/// `1.3.6.1.4.1.37244.2.1` and `.2`, in their encoding.
const OID_VENDOR_ID: [u8; 10] = [0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0xA2, 0x7C, 0x02, 0x01];
const OID_PRODUCT_ID: [u8; 10] = [0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0xA2, 0x7C, 0x02, 0x02];

/// One element of a DER encoding.
struct Element<'a> {
    tag: u8,
    value: &'a [u8],
    /// The element with its tag and length.
    whole: &'a [u8],
}

/// Takes the first element off `input`; `None` when `input` does not start with one.
fn element<'a>(input: &mut &'a [u8]) -> Option<Element<'a>> {
    let all = *input;
    let (&tag, rest) = all.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = match first {
        0..=0x7F => (usize::from(first), rest),
        0x81 => {
            let (&length, rest) = rest.split_first()?;
            (usize::from(length), rest)
        }
        0x82 => {
            let (length, rest) = rest.split_first_chunk::<2>()?;
            (usize::from(u16::from_be_bytes(*length)), rest)
        }
        // Longer than a certificate of a device can be, or no definite length.
        _ => return None,
    };
    if rest.len() < length {
        return None;
    }
    let (value, rest) = rest.split_at(length);
    let whole = &all[..all.len() - rest.len()];
    *input = rest;
    Some(Element { tag, value, whole })
}

/// Takes the first element off `input` when it has the tag `tag`.
fn expect<'a>(input: &mut &'a [u8], tag: u8) -> Option<Element<'a>> {
    element(input).filter(|element| element.tag == tag)
}

/// The parts of a certificate that its signature is about.
#[derive(Clone, Copy)]
pub(crate) struct Outer<'a> {
    /// The bytes the signature covers: the `TBSCertificate` with its tag and length.
    pub(crate) signed: &'a [u8],
    /// The signature, as `r` followed by `s`.
    pub(crate) signature: [u8; SIGNATURE_LEN],
    /// The content of the issuer name.
    issuer: &'a [u8],
    /// The content of the subject name.
    subject: &'a [u8],
    /// The content of the `TBSCertificate`.
    tbs: &'a [u8],
}

impl<'a> Outer<'a> {
    /// Splits a DER-encoded certificate; `None` for anything that is not shaped like one.
    pub(crate) fn split(der: &'a [u8]) -> Option<Self> {
        let mut input = der;
        let certificate = expect(&mut input, TAG_SEQUENCE)?;
        if !input.is_empty() {
            return None;
        }
        let mut input = certificate.value;
        let signed = expect(&mut input, TAG_SEQUENCE)?;
        let _algorithm = expect(&mut input, TAG_SEQUENCE)?;
        let signature = expect(&mut input, TAG_BIT_STRING)?;
        if !input.is_empty() {
            return None;
        }
        // A bit string starts with the number of unused bits, none for a signature.
        let (&unused, signature) = signature.value.split_first()?;
        if unused != 0 {
            return None;
        }
        let signature = ecdsa_der_to_raw(signature).ok()?;

        let mut input = signed.value;
        if input.first() == Some(&TAG_VERSION) {
            element(&mut input)?;
        }
        let _serial = expect(&mut input, TAG_INTEGER)?;
        let _algorithm = expect(&mut input, TAG_SEQUENCE)?;
        let issuer = expect(&mut input, TAG_SEQUENCE)?;
        let _validity = expect(&mut input, TAG_SEQUENCE)?;
        let subject = expect(&mut input, TAG_SEQUENCE)?;
        Some(Self {
            signed: signed.whole,
            signature,
            issuer: issuer.value,
            subject: subject.value,
            tbs: signed.value,
        })
    }
}

/// The Matter vendor and product id attributes of a name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MatterIds {
    vendor: Option<u16>,
    product: Option<u16>,
}

impl MatterIds {
    /// The ids in the content of a name; an attribute that cannot be read counts as absent.
    fn of(mut name: &[u8]) -> Self {
        let mut ids = Self::default();
        while let Some(set) = expect(&mut name, TAG_SET) {
            let mut attributes = set.value;
            while let Some(attribute) = expect(&mut attributes, TAG_SEQUENCE) {
                let mut fields = attribute.value;
                let (Some(id), Some(value)) =
                    (expect(&mut fields, TAG_OBJECT_ID), element(&mut fields))
                else {
                    continue;
                };
                if id.value == OID_VENDOR_ID {
                    ids.vendor = hex_id(value.value);
                } else if id.value == OID_PRODUCT_ID {
                    ids.product = hex_id(value.value);
                }
            }
        }
        ids
    }

    /// Whether the ids of an issuer (`self`) and of the subject it issued for disagree: an
    /// id the issuer is bound to must be the subject's.
    fn contradicts(self, subject: Self) -> bool {
        let differs = |issuer: Option<u16>, subject: Option<u16>| {
            issuer.is_some_and(|issuer| subject.is_some_and(|subject| issuer != subject))
        };
        differs(self.vendor, subject.vendor) || differs(self.product, subject.product)
    }
}

impl std::fmt::Display for MatterIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.vendor {
            Some(vendor) => write!(f, "vendor {vendor:#06x}")?,
            None => f.write_str("no vendor")?,
        }
        if let Some(product) = self.product {
            write!(f, ", product {product:#06x}")?;
        }
        Ok(())
    }
}

/// An id as the attributes carry it: four hexadecimal digits.
fn hex_id(text: &[u8]) -> Option<u16> {
    if text.len() != 4 {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok()
}

/// The longest part of a common name the fallback encoding of the ids is looked for in, as
/// in the reference SDK.
const MAX_COMMON_NAME: usize = 64;

/// The prefixes of the fallback encoding of the ids in a common name.
const FALLBACK_VENDOR: &[u8] = b"Mvid:";
const FALLBACK_PRODUCT: &[u8] = b"Mpid:";

/// The ids a name carries in the fallback encoding of its common name: `Ok(None)` when it has
/// none, an error when a prefix is there but never followed by a valid id.
///
/// The fallback is the one the reference SDK reads: the first common name that yields an id,
/// cut to 64 bytes; in it the first `Mvid:` and `Mpid:` that are followed by four uppercase
/// hexadecimal digits. Where and in which order they stand does not matter.
fn fallback_ids(mut name: &[u8]) -> Result<Option<MatterIds>, ()> {
    while let Some(set) = expect(&mut name, TAG_SET) {
        let mut attributes = set.value;
        while let Some(attribute) = expect(&mut attributes, TAG_SEQUENCE) {
            let mut fields = attribute.value;
            let (Some(id), Some(value)) =
                (expect(&mut fields, TAG_OBJECT_ID), element(&mut fields))
            else {
                continue;
            };
            if id.value != OID_COMMON_NAME {
                continue;
            }
            let text = &value.value[..value.value.len().min(MAX_COMMON_NAME)];
            let ids = MatterIds {
                vendor: id_after(text, FALLBACK_VENDOR)?,
                product: id_after(text, FALLBACK_PRODUCT)?,
            };
            if ids != MatterIds::default() {
                return Ok(Some(ids));
            }
        }
    }
    Ok(None)
}

/// The first id that follows `prefix` in `text` as four uppercase hexadecimal digits; an
/// error when `prefix` is there but no such id follows it anywhere.
fn id_after(text: &[u8], prefix: &[u8]) -> Result<Option<u16>, ()> {
    let mut seen = false;
    for at in 0..text.len() {
        let Some(rest) = text[at..].strip_prefix(prefix) else {
            continue;
        };
        seen = true;
        if let Some(digits) = rest.get(..4)
            && digits
                .iter()
                .all(|digit| matches!(digit, b'0'..=b'9' | b'A'..=b'F'))
        {
            return Ok(hex_id(digits));
        }
    }
    if seen { Err(()) } else { Ok(None) }
}

/// Whether a name carries a Matter vendor or product id attribute, readable or not.
fn has_matter_ids(mut name: &[u8]) -> bool {
    while let Some(set) = expect(&mut name, TAG_SET) {
        let mut attributes = set.value;
        while let Some(attribute) = expect(&mut attributes, TAG_SEQUENCE) {
            let mut fields = attribute.value;
            if expect(&mut fields, TAG_OBJECT_ID)
                .is_some_and(|id| id.value == OID_VENDOR_ID || id.value == OID_PRODUCT_ID)
            {
                return true;
            }
        }
    }
    false
}

/// The content of a name with the ids of the fallback encoding added as Matter attributes;
/// `None` when the name has Matter attributes already or no valid fallback.
fn name_with_fallback_ids(name: &[u8]) -> Option<Vec<u8>> {
    if has_matter_ids(name) {
        return None;
    }
    let ids = fallback_ids(name).ok()??;
    let mut content = name.to_vec();
    for (oid, id) in [(OID_VENDOR_ID, ids.vendor), (OID_PRODUCT_ID, ids.product)] {
        let Some(id) = id else {
            continue;
        };
        let mut attribute = encode_der(TAG_OBJECT_ID, &oid)?;
        attribute.extend(encode_der(TAG_UTF8_STRING, format!("{id:04X}").as_bytes())?);
        let attribute = encode_der(TAG_SEQUENCE, &attribute)?;
        content.extend(encode_der(TAG_SET, &attribute)?);
    }
    Some(content)
}

/// One extension of a certificate.
struct Extension<'a> {
    id: &'a [u8],
    value: &'a [u8],
    /// The extension with its tag and length.
    whole: &'a [u8],
}

/// The extensions in the content of the `[3]` field of a `TBSCertificate`.
fn extensions(field: &[u8]) -> Option<Vec<Extension<'_>>> {
    let mut input = field;
    let list = expect(&mut input, TAG_SEQUENCE)?;
    if !input.is_empty() {
        return None;
    }
    let mut input = list.value;
    let mut found = Vec::new();
    while !input.is_empty() {
        let extension = expect(&mut input, TAG_SEQUENCE)?;
        let mut fields = extension.value;
        let id = expect(&mut fields, TAG_OBJECT_ID)?;
        if fields.first() == Some(&TAG_BOOLEAN) {
            element(&mut fields)?;
        }
        let value = expect(&mut fields, TAG_OCTET_STRING)?;
        found.push(Extension {
            id: id.value,
            value: value.value,
            whole: extension.whole,
        });
    }
    Some(found)
}

/// The fields of a `TBSCertificate`, each with its tag and length, and which of them are the
/// issuer, the subject and the extensions.
struct TbsFields<'a> {
    fields: Vec<Element<'a>>,
    issuer: usize,
    subject: usize,
    extensions: Option<usize>,
}

impl<'a> TbsFields<'a> {
    fn split(mut tbs: &'a [u8]) -> Option<Self> {
        let mut fields = Vec::new();
        while !tbs.is_empty() {
            fields.push(element(&mut tbs)?);
        }
        let first = usize::from(fields.first()?.tag == TAG_VERSION);
        // Serial number, signature algorithm, issuer, validity, subject.
        let expected = [
            TAG_INTEGER,
            TAG_SEQUENCE,
            TAG_SEQUENCE,
            TAG_SEQUENCE,
            TAG_SEQUENCE,
        ];
        for (offset, tag) in expected.into_iter().enumerate() {
            if fields.get(first + offset)?.tag != tag {
                return None;
            }
        }
        let extensions = fields.iter().position(|field| field.tag == TAG_EXTENSIONS);
        Some(Self {
            fields,
            issuer: first + 2,
            subject: first + 4,
            extensions,
        })
    }
}

/// Whether the basic constraints of a certificate carry a path length.
fn limits_path_length(der: &[u8]) -> bool {
    let limits = || -> Option<bool> {
        let outer = Outer::split(der)?;
        let tbs = TbsFields::split(outer.tbs)?;
        let field = tbs.fields.get(tbs.extensions?)?;
        let constraints = extensions(field.value)?
            .into_iter()
            .find(|extension| extension.id == OID_BASIC_CONSTRAINTS)?;
        let mut input = constraints.value;
        let sequence = expect(&mut input, TAG_SEQUENCE)?;
        let mut fields = sequence.value;
        if fields.first() == Some(&TAG_BOOLEAN) {
            element(&mut fields)?;
        }
        Some(fields.first() == Some(&TAG_INTEGER))
    };
    limits().unwrap_or(false)
}

/// The certificate `der` as rs-matter's parsers can read it: without an extended key usage
/// extension, and with the ids of the fallback encoding of a common name as Matter attributes
/// of its issuer and subject. Both are what the reference SDK reads too. The signature of the
/// copy is the original one and no longer verifies over it: the signature is checked over
/// `der` alone.
///
/// `der` itself when there is nothing to change, or when it cannot be read.
fn readable(der: &[u8]) -> Cow<'_, [u8]> {
    rewrite(der).map_or(Cow::Borrowed(der), Cow::Owned)
}

fn rewrite(der: &[u8]) -> Option<Vec<u8>> {
    let mut input = der;
    let certificate = expect(&mut input, TAG_SEQUENCE)?;
    if !input.is_empty() {
        return None;
    }
    let mut parts = certificate.value;
    let tbs = expect(&mut parts, TAG_SEQUENCE)?;
    // The signature algorithm and the signature, unchanged.
    let signature = parts;
    let fields = TbsFields::split(tbs.value)?;

    let mut changed = false;
    let mut content = Vec::with_capacity(tbs.value.len() + 32);
    for (index, field) in fields.fields.iter().enumerate() {
        let replacement = if index == fields.issuer || index == fields.subject {
            name_with_fallback_ids(field.value).and_then(|name| encode_der(TAG_SEQUENCE, &name))
        } else if Some(index) == fields.extensions {
            without_extended_key_usage(field.value)
        } else {
            None
        };
        if let Some(replacement) = replacement {
            changed = true;
            content.extend(replacement);
        } else {
            content.extend_from_slice(field.whole);
        }
    }
    if !changed {
        return None;
    }
    let mut certificate = encode_der(TAG_SEQUENCE, &content)?;
    certificate.extend_from_slice(signature);
    encode_der(TAG_SEQUENCE, &certificate)
}

/// The `[3]` field of a `TBSCertificate` without its extended key usage extension; `None`
/// when it has none.
fn without_extended_key_usage(field: &[u8]) -> Option<Vec<u8>> {
    let all = extensions(field)?;
    if !all
        .iter()
        .any(|extension| extension.id == OID_EXTENDED_KEY_USAGE)
    {
        return None;
    }
    let kept: Vec<u8> = all
        .iter()
        .filter(|extension| extension.id != OID_EXTENDED_KEY_USAGE)
        .flat_map(|extension| extension.whole.iter().copied())
        .collect();
    encode_der(TAG_EXTENSIONS, &encode_der(TAG_SEQUENCE, &kept)?)
}

/// One DER element: `tag`, the length of `content` and `content`. `None` for content longer
/// than [`element`] reads.
fn encode_der(tag: u8, content: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(content.len()).ok()?;
    let mut encoded = Vec::with_capacity(content.len() + 4);
    encoded.push(tag);
    match u8::try_from(length) {
        Ok(short @ 0..=0x7F) => encoded.push(short),
        Ok(long) => encoded.extend([0x81, long]),
        Err(_) => {
            encoded.push(0x82);
            encoded.extend(length.to_be_bytes());
        }
    }
    encoded.extend_from_slice(content);
    Some(encoded)
}

/// What the fuzz target of this module runs: every reader of bytes a device sends, and the
/// whole check on top of them. It must not panic, whatever the bytes are.
#[doc(hidden)]
pub fn fuzz_attestation_response(dac: &[u8], pai: &[u8], elements: &[u8], signature: &[u8]) {
    let evidence = Evidence {
        dac: dac.to_vec(),
        pai: pai.to_vec(),
        elements: elements.to_vec(),
        signature: signature.to_vec(),
        nonce: [0; NONCE_LEN],
        challenge: [0; CHALLENGE_LEN],
    };
    let device = DeviceIds {
        vendor: Some(0xFFF1),
        product: Some(0x8000),
    };
    let mut trust = AttestationTrust::default();
    // A root made of the fuzzer's bytes reaches the readers of the trust roots too.
    trust.additional_roots.push(pai.to_vec());
    let roots = TrustRoots {
        roots: trust
            .additional_roots
            .iter()
            .filter_map(|der| {
                paa_key_id(der).ok().map(|key_id| Root {
                    key_id,
                    der: der.clone(),
                })
            })
            .collect(),
    };
    let _ = verify(&test_only_crypto(), &evidence, device, &roots, build_time());
}

#[cfg(test)]
#[path = "attestation_tests.rs"]
mod tests;
