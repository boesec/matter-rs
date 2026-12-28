//! The attestation check against named vectors.

use std::path::Path;

use matter_rs_engine::{AttestationFindingKind as Kind, AttestationTrust, Value};
use rs_matter::crypto::{
    CanonPkcSecretKeyRef, CanonPkcSignature, Crypto, SigningSecretKey, test_only_crypto,
};

use super::{
    CHALLENGE_LEN, DeviceIds, Evidence, Findings, NONCE_LEN, TrustRoots, build_time, check_chain,
    digest_is_sha256, paa_key_id, read_elements, time_for_validity, verify,
};
use crate::attestation_vectors::{Vector, unhex, vectors};
use crate::certificate::{MatterIds, Outer, fallback_ids, id_after, limits_path_length, readable};
use crate::tlv::encode;

/// A day on which every certificate of the vectors that is meant to be valid is valid:
/// 2026-01-01.
const NOW: u64 = 1_767_225_600;

const NONCE: [u8; NONCE_LEN] = [0x5A; NONCE_LEN];
const CHALLENGE: [u8; CHALLENGE_LEN] = [0xC3; CHALLENGE_LEN];

impl Vector {
    /// The attestation elements a device with this vector sends for `nonce`.
    fn elements(&self, nonce: &[u8]) -> Vec<u8> {
        encode(&Value::Struct(vec![
            (1, Value::Octets(self.declaration.clone())),
            (2, Value::Octets(nonce.to_vec())),
            (3, Value::U32(0)),
        ]))
    }

    /// What a device with this vector answers on a session with [`CHALLENGE`].
    fn evidence(&self) -> Evidence {
        let elements = self.elements(&NONCE);
        let signature = sign(&self.dac_key, &elements, &CHALLENGE);
        Evidence {
            dac: self.dac.clone(),
            pai: self.pai.clone(),
            elements,
            signature,
            nonce: NONCE,
            challenge: CHALLENGE,
        }
    }

    fn device(&self) -> DeviceIds {
        DeviceIds {
            vendor: Some(0xFFF1),
            product: Some(self.product),
        }
    }
}

/// The signature of a device with the attestation key `key` over `elements` and `challenge`.
fn sign(key: &[u8], elements: &[u8], challenge: &[u8]) -> Vec<u8> {
    let crypto = test_only_crypto();
    let key = crypto
        .secret_key(CanonPkcSecretKeyRef::try_new(key).expect("a private key"))
        .expect("a private key");
    let mut signed = elements.to_vec();
    signed.extend_from_slice(challenge);
    let mut signature = CanonPkcSignature::new();
    key.sign(&signed, &mut signature).expect("a signature");
    signature.access().to_vec()
}

fn paa(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/interop/paa")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn roots(certificates: &[Vec<u8>]) -> TrustRoots {
    TrustRoots::new(&AttestationTrust {
        built_in_roots: false,
        additional_roots: certificates.to_vec(),
    })
}

/// The test root every vector chains to.
fn test_roots() -> TrustRoots {
    roots(&[
        paa("Chip-Test-PAA-FFF1-Cert.der"),
        paa("Chip-Test-PAA-NoVID-Cert.der"),
    ])
}

fn kinds_of(evidence: &Evidence, device: DeviceIds, roots: &TrustRoots, now: u64) -> Vec<Kind> {
    let mut kinds: Vec<Kind> = verify(&test_only_crypto(), evidence, device, roots, now)
        .into_iter()
        .map(|finding| {
            assert!(
                !finding.detail.is_empty(),
                "{:?} has no detail",
                finding.kind
            );
            finding.kind
        })
        .collect();
    kinds.sort();
    kinds.dedup();
    kinds
}

fn check(name: &str) -> Vec<Kind> {
    let vector = Vector::load(name);
    kinds_of(&vector.evidence(), vector.device(), &test_roots(), NOW)
}

/// The one finding every vector has: the SDK signs its test declarations with its test key.
const TEST_SIGNER: Kind = Kind::TestDeclarationSigner;

/// Vectors with the findings they must have, besides [`TEST_SIGNER`] where the declaration
/// is readable and signed by the test key. [`every_vector_has_the_sdks_verdict`] covers the
/// verdict of all of them.
const CASES: &[(&str, &[Kind])] = &[
    // Devices a commissioner must accept.
    ("struct_dac_cert_version_v3", &[TEST_SIGNER]),
    ("struct_pai_cert_version_v3", &[TEST_SIGNER]),
    ("struct_cd_format_version_1", &[TEST_SIGNER]),
    ("struct_cd_dac_origin_vid_pid_present_match", &[TEST_SIGNER]),
    ("struct_cd_authorized_paa_list_count1_valid", &[TEST_SIGNER]),
    ("struct_cd_provisional_cd", &[TEST_SIGNER]),
    // The Matter attributes win over what the common name says.
    ("struct_dac_vidpid_fallback_encoding_15", &[TEST_SIGNER]),
    // The ids in the fallback encoding of the common name.
    ("struct_dac_vidpid_fallback_encoding_01", &[TEST_SIGNER]),
    ("struct_pai_vidpid_fallback_encoding_01", &[TEST_SIGNER]),
    // An extended key usage is ignored.
    ("struct_dac_ext_extended_key_usage_present", &[TEST_SIGNER]),
    ("struct_pai_ext_extended_key_usage_present", &[TEST_SIGNER]),
    // A device of the other test root of the SDK.
    ("struct_cd_origin_pid_vid_correct", &[TEST_SIGNER]),
    // The root of the chain is in no trust store, and its intermediate is younger than the
    // device's certificate.
    (
        "invalid_paa",
        &[Kind::UnknownRoot, Kind::CertificateExpired, TEST_SIGNER],
    ),
    // Validity.
    (
        "struct_dac_valid_in_past",
        &[Kind::CertificateExpired, TEST_SIGNER],
    ),
    (
        "struct_dac_valid_in_future",
        &[Kind::CertificateExpired, TEST_SIGNER],
    ),
    (
        "struct_pai_valid_in_past",
        &[Kind::CertificateExpired, TEST_SIGNER],
    ),
    // Vendor ids that contradict each other along the chain.
    (
        "struct_dac_subject_vid_mismatch",
        &[Kind::CertificateIdMismatch, TEST_SIGNER],
    ),
    (
        "struct_pai_subject_vid_mismatch",
        &[Kind::CertificateIdMismatch, TEST_SIGNER],
    ),
    // Certificates that break a requirement of their kind.
    (
        "struct_dac_ext_key_usage_dig_sig_wrong",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    (
        "struct_pai_ext_basic_ca_wrong",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    (
        "struct_dac_sig_curve_secp256k1",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    (
        "struct_dac_ext_akid_missing",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    (
        "struct_dac_ext_basic_pathlen0",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    (
        "struct_dac_vidpid_fallback_encoding_06",
        &[Kind::InvalidCertificateChain, TEST_SIGNER],
    ),
    // A certificate that is no certificate.
    (
        "struct_dac_fuzzed_akid_malformed",
        &[Kind::MalformedAttestation, TEST_SIGNER],
    ),
    // Declarations that do not cover the device.
    (
        "struct_cd_vid_mismatch",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    (
        "struct_cd_pid_array_count01_mismatch",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    (
        "struct_cd_dac_origin_vid_pid_present_vid_mismatch",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    (
        "struct_cd_authorized_paa_list_count3_invalid",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    (
        "struct_cd_authorized_paa_list_count0",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    (
        "struct_dac_subject_pid_mismatch",
        &[TEST_SIGNER, Kind::DeclarationIdMismatch],
    ),
    // Declarations and their signers.
    (
        "struct_cd_signer_info_skid_invalid",
        &[Kind::UnknownDeclarationSigner],
    ),
    (
        "struct_cd_cms_signature",
        &[TEST_SIGNER, Kind::InvalidDeclarationSignature],
    ),
    (
        "struct_cd_official_cd",
        &[TEST_SIGNER, Kind::InvalidDeclarationSignature],
    ),
    (
        "struct_cd_cms_digest_algo_sha1",
        &[Kind::InvalidDeclarationSignature],
    ),
    ("struct_cd_cms_v2", &[Kind::MalformedAttestation]),
    (
        "struct_cd_format_version_2",
        &[Kind::MalformedAttestation, TEST_SIGNER],
    ),
];

/// The vectors the reference SDK's commissioner accepts although their files say a device
/// must be refused: the files describe what a device must do, and a commissioner must ignore
/// these fields or cannot check them without the Distributed Compliance Ledger. The list and
/// its reasons are the SDK's own, in `RunCommissionerDUTVectorsTest` of
/// <https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/credentials/tests/TestCommissionerDUTVectors.cpp>.
const COMMISSIONER_ACCEPTS: &[&str] = &[
    // Needs the ledger.
    "struct_cd_device_type_id_mismatch",
    "struct_cd_cert_id_mismatch",
    // Commissioners ignore these fields of the declaration.
    "struct_cd_security_info_wrong",
    "struct_cd_security_level_wrong",
    "struct_cd_version_number_wrong",
];

/// The names of all vector files.
fn vector_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(vectors())
        .expect("the vectors")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .into_string()
                .expect("a name")
        })
        .filter_map(|name| name.strip_suffix(".json").map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// Every commissioner vector of the reference SDK gets the SDK's verdict: a device the SDK's
/// commissioner accepts has no finding but the test signer of its declaration, any other has
/// at least one more. The trust store is the SDK's test store, its two test roots.
#[test]
fn every_vector_has_the_sdks_verdict() {
    let names = vector_names();
    assert_eq!(names.len(), 159, "all commissioner vectors of the SDK");
    for name in COMMISSIONER_ACCEPTS {
        assert!(names.iter().any(|known| known == name), "{name}");
    }
    let mut differing = Vec::new();
    for name in &names {
        let sdk_accepts =
            Vector::load(name).success || COMMISSIONER_ACCEPTS.contains(&name.as_str());
        let kinds = check(name);
        let accepted = kinds.iter().all(|kind| *kind == TEST_SIGNER);
        if accepted != sdk_accepts {
            differing.push(format!(
                "{name}: the SDK accepts {sdk_accepts}, found {kinds:?}"
            ));
        }
    }
    assert!(differing.is_empty(), "{differing:#?}");
}

#[test]
fn every_vector_has_exactly_its_findings() {
    for (name, expected) in CASES {
        let mut expected = expected.to_vec();
        expected.sort();
        assert_eq!(check(name), expected, "{name}");
    }
}

/// What a device with rs-matter's test credentials answers: the example credentials of the
/// Matter SDKs for the test vendor `0xFFF1`, product `0x8001`. Their chain ends at the test
/// root, and their certification declaration is the SDKs' example declaration, which a key
/// of the Connectivity Standards Alliance signed for the test vendor's products.
fn example_device() -> (Evidence, DeviceIds) {
    use rs_matter::dm::clusters::dev_att::DeviceAttestation;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_PID, TEST_VID};

    let elements = encode(&Value::Struct(vec![
        (1, Value::Octets(TEST_DEV_ATT.cert_declaration().to_vec())),
        (2, Value::Octets(NONCE.to_vec())),
        (3, Value::U32(0)),
    ]));
    let signature = sign(TEST_DEV_ATT.dac_priv_key().access(), &elements, &CHALLENGE);
    let evidence = Evidence {
        dac: TEST_DEV_ATT.dac().to_vec(),
        pai: TEST_DEV_ATT.pai().to_vec(),
        elements,
        signature,
        nonce: NONCE,
        challenge: CHALLENGE,
    };
    let device = DeviceIds {
        vendor: Some(TEST_VID),
        product: Some(TEST_PID),
    };
    (evidence, device)
}

/// A valid test device has no finding at all when its root is trusted.
#[test]
fn valid_test_chain_has_no_findings() {
    let (evidence, device) = example_device();
    let findings = verify(&test_only_crypto(), &evidence, device, &test_roots(), NOW);
    assert!(findings.is_empty(), "{findings:?}");

    // The chain of a vector of the SDK on its own: no finding either.
    let vector = Vector::load("struct_dac_cert_version_v3");
    let mut findings = Findings::default();
    let chain = check_chain(
        &test_only_crypto(),
        &vector.dac,
        &vector.pai,
        &test_roots(),
        NOW,
        &mut findings,
    )
    .expect("a chain");
    assert!(findings.0.is_empty(), "{:?}", findings.0);
    assert_eq!(chain.dac_vendor, 0xFFF1);
    assert_eq!(chain.dac_product, 0x8000);
    assert_eq!(chain.pai_vendor, 0xFFF1);
    assert_eq!(
        chain.root,
        Some(paa_key_id(&paa("Chip-Test-PAA-FFF1-Cert.der")).expect("a root"))
    );
}

/// The declarations of the vectors are signed by the test key of the SDKs, and that is the
/// one finding of an otherwise valid vector.
#[test]
fn test_key_declaration_is_found() {
    let findings = {
        let vector = Vector::load("struct_dac_cert_version_v3");
        verify(
            &test_only_crypto(),
            &vector.evidence(),
            vector.device(),
            &test_roots(),
            NOW,
        )
    };
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].kind, TEST_SIGNER);
}

#[test]
fn wrong_paa_is_an_unknown_root() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    // Another root of the SDK, and no root at all.
    for roots in [roots(&[paa("Chip-Test-PAA-NoVID-Cert.der")]), roots(&[])] {
        let findings = verify(
            &test_only_crypto(),
            &vector.evidence(),
            vector.device(),
            &roots,
            NOW,
        );
        let kinds: Vec<Kind> = findings.iter().map(|finding| finding.kind).collect();
        assert_eq!(kinds, [Kind::UnknownRoot, TEST_SIGNER]);
        let (evidence, device) = example_device();
        assert_eq!(
            kinds_of(&evidence, device, &roots, NOW),
            [Kind::UnknownRoot]
        );
        // The operator is told which key to look for.
        assert!(
            findings[0]
                .detail
                .contains("6afd22771f511fecbf1641976710dcdc31a1717e"),
            "{}",
            findings[0].detail
        );
    }
}

#[test]
fn expired_dac_is_named_by_the_clock() {
    let vector = Vector::load("struct_dac_valid_in_past");
    let findings = verify(
        &test_only_crypto(),
        &vector.evidence(),
        vector.device(),
        &test_roots(),
        NOW,
    );
    assert_eq!(findings[0].kind, Kind::CertificateExpired);
    assert!(
        findings[0].detail.contains("has expired"),
        "{}",
        findings[0].detail
    );

    // A valid certificate is not valid before it was issued: 2000-01-01.
    let valid = Vector::load("struct_dac_cert_version_v3");
    let findings = verify(
        &test_only_crypto(),
        &valid.evidence(),
        valid.device(),
        &test_roots(),
        946_684_800,
    );
    assert_eq!(findings[0].kind, Kind::CertificateExpired);
    assert!(
        findings[0].detail.contains("not valid yet"),
        "{}",
        findings[0].detail
    );
}

#[test]
fn bad_attestation_signature_is_found() {
    let vector = Vector::load("struct_dac_cert_version_v3");

    let mut flipped = vector.evidence();
    flipped.signature[10] ^= 0x01;
    // Signed for another session: the challenge differs.
    let mut replayed = vector.evidence();
    replayed.challenge = [0x11; CHALLENGE_LEN];
    // Signed with the key of another device.
    let mut foreign = vector.evidence();
    foreign.signature = sign(
        &Vector::load("struct_pai_cert_version_v3").dac_key,
        &foreign.elements,
        &CHALLENGE,
    );
    // Elements changed after they were signed.
    let mut changed = vector.evidence();
    let last = changed.elements.len() - 2;
    changed.elements[last] ^= 0x01;

    for evidence in [flipped, replayed, foreign, changed] {
        assert_eq!(
            kinds_of(&evidence, vector.device(), &test_roots(), NOW),
            [Kind::InvalidAttestationSignature, TEST_SIGNER]
        );
    }
}

#[test]
fn wrong_nonce_is_found() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    // The device signed an attestation for another nonce, correctly.
    let mut evidence = vector.evidence();
    evidence.elements = vector.elements(&[0x77; NONCE_LEN]);
    evidence.signature = sign(&vector.dac_key, &evidence.elements, &CHALLENGE);
    assert_eq!(
        kinds_of(&evidence, vector.device(), &test_roots(), NOW),
        [Kind::NonceMismatch, TEST_SIGNER]
    );
}

#[test]
fn garbage_in_each_response_is_malformed() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    let garbage = [0xDE, 0xAD, 0xBE, 0xEF];

    let mut dac = vector.evidence();
    dac.dac = garbage.to_vec();
    assert_eq!(
        kinds_of(&dac, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation, TEST_SIGNER]
    );

    let mut truncated = vector.evidence();
    truncated.dac.truncate(100);
    assert_eq!(
        kinds_of(&truncated, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation, TEST_SIGNER]
    );

    let mut empty = vector.evidence();
    empty.dac.clear();
    assert_eq!(
        kinds_of(&empty, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation, TEST_SIGNER]
    );

    let mut pai = vector.evidence();
    pai.pai = garbage.to_vec();
    assert_eq!(
        kinds_of(&pai, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation, TEST_SIGNER]
    );

    // Elements that are no TLV structure: nothing in them can be read, and the signature
    // does not cover them.
    let mut elements = vector.evidence();
    elements.elements = garbage.to_vec();
    assert_eq!(
        kinds_of(&elements, vector.device(), &test_roots(), NOW),
        [
            Kind::InvalidAttestationSignature,
            Kind::MalformedAttestation
        ]
    );

    // Elements without a declaration, signed correctly.
    let mut partial = vector.evidence();
    partial.elements = encode(&Value::Struct(vec![(2, Value::Octets(NONCE.to_vec()))]));
    partial.signature = sign(&vector.dac_key, &partial.elements, &CHALLENGE);
    assert_eq!(
        kinds_of(&partial, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation]
    );

    // A declaration that is no signed message, in elements signed correctly.
    let mut declaration = vector.evidence();
    declaration.elements = encode(&Value::Struct(vec![
        (1, Value::Octets(garbage.to_vec())),
        (2, Value::Octets(NONCE.to_vec())),
        (3, Value::U32(0)),
    ]));
    declaration.signature = sign(&vector.dac_key, &declaration.elements, &CHALLENGE);
    assert_eq!(
        kinds_of(&declaration, vector.device(), &test_roots(), NOW),
        [Kind::MalformedAttestation]
    );

    for length in [0, 63, 65, 72] {
        let mut signature = vector.evidence();
        signature.signature = vec![0x42; length];
        assert_eq!(
            kinds_of(&signature, vector.device(), &test_roots(), NOW),
            [Kind::MalformedAttestation, TEST_SIGNER],
            "a signature of {length} bytes"
        );
    }
}

#[test]
fn declaration_is_compared_with_what_the_device_reports() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    for device in [
        // Another vendor, another product, and a device that reports neither.
        DeviceIds {
            vendor: Some(0xFFF2),
            product: Some(vector.product),
        },
        DeviceIds {
            vendor: Some(0xFFF1),
            product: Some(0x1234),
        },
        DeviceIds {
            vendor: None,
            product: None,
        },
    ] {
        assert_eq!(
            kinds_of(&vector.evidence(), device, &test_roots(), NOW),
            [TEST_SIGNER, Kind::DeclarationIdMismatch],
            "{device:?}"
        );
    }
}

#[test]
fn a_dac_of_another_intermediate_breaks_the_chain() {
    // Two valid devices of the same vendor under different intermediates.
    let device = Vector::load("struct_dac_cert_version_v3");
    let other = Vector::load("struct_pai_cert_version_v3");
    assert_ne!(device.pai, other.pai);
    let mut evidence = device.evidence();
    evidence.pai = other.pai;
    assert_eq!(
        kinds_of(&evidence, device.device(), &test_roots(), NOW),
        [Kind::InvalidCertificateChain, TEST_SIGNER]
    );
}

#[test]
fn a_changed_certificate_does_not_verify() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    // One bit of the serial number: the certificate still parses, its signature is wrong.
    let mut evidence = vector.evidence();
    evidence.dac[15] ^= 0x01;
    assert_eq!(
        kinds_of(&evidence, vector.device(), &test_roots(), NOW),
        [Kind::InvalidCertificateChain, TEST_SIGNER]
    );
    let mut evidence = vector.evidence();
    evidence.pai[15] ^= 0x01;
    assert_eq!(
        kinds_of(&evidence, vector.device(), &test_roots(), NOW),
        [Kind::InvalidCertificateChain, TEST_SIGNER]
    );
}

#[test]
fn findings_carry_no_secret() {
    let vector = Vector::load("invalid_paa");
    let evidence = vector.evidence();
    let findings = verify(
        &test_only_crypto(),
        &evidence,
        vector.device(),
        &roots(&[]),
        NOW,
    );
    assert!(!findings.is_empty());
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    for finding in &findings {
        let text = format!("{finding:?}").to_lowercase();
        for secret in [
            hex(&evidence.challenge),
            hex(&vector.dac_key),
            hex(&evidence.nonce),
        ] {
            assert!(!text.contains(&secret), "{text}");
        }
    }
}

#[test]
fn clock_is_never_before_the_build() {
    let built = build_time();
    // The crate was built after this module was written (2026-12-01) and not in the future.
    assert!(built > 1_796_083_200, "{built}");
    assert_eq!(time_for_validity(0), built);
    assert_eq!(time_for_validity(built - 1), built);
    assert_eq!(time_for_validity(built), built);
    assert_eq!(time_for_validity(built + 1), built + 1);

    // A board whose clock starts in 1970 still accepts a valid device.
    let vector = Vector::load("struct_dac_cert_version_v3");
    assert_eq!(
        kinds_of(
            &vector.evidence(),
            vector.device(),
            &test_roots(),
            time_for_validity(0)
        ),
        [TEST_SIGNER]
    );
}

#[test]
fn trust_roots_are_self_signed_authorities() {
    let fff1 = paa("Chip-Test-PAA-FFF1-Cert.der");
    let novid = paa("Chip-Test-PAA-NoVID-Cert.der");
    assert_eq!(
        paa_key_id(&fff1).expect("a root").to_vec(),
        unhex("6afd22771f511fecbf1641976710dcdc31a1717e")
    );
    assert_eq!(
        paa_key_id(&novid).expect("a root").to_vec(),
        unhex("785ce705b86b8f4e6fc793aa60cb43ea696882d5")
    );

    let vector = Vector::load("struct_dac_cert_version_v3");
    // An intermediate, a device certificate, nothing, garbage.
    for der in [
        &vector.pai[..],
        &vector.dac[..],
        &[][..],
        &[0x30, 0x03, 0x02, 0x01, 0x00][..],
    ] {
        let error = paa_key_id(der).expect_err("no root");
        assert!(error.to_string().starts_with("no trust root: "), "{error}");
    }
    // A root whose content was changed is not signed with its own key any more.
    let mut changed = fff1.clone();
    changed[15] ^= 0x01;
    assert_eq!(
        paa_key_id(&changed).expect_err("no root").to_string(),
        "no trust root: it is not signed with its own key"
    );

    // The set keeps each root once and leaves out what is none.
    let set = roots(&[fff1.clone(), vector.pai.clone(), novid, fff1, changed]);
    assert_eq!(set.len(), 2);
}

#[test]
fn readers_take_any_bytes() {
    let vector = Vector::load("struct_dac_cert_version_v3");
    // Every prefix of a certificate and of the elements, and each with one byte changed.
    for source in [&vector.dac, &vector.elements(&NONCE)] {
        for end in 0..source.len() {
            let _ = Outer::split(&source[..end]);
            let _ = read_elements(&source[..end]);
            let mut changed = source.clone();
            changed[end] = changed[end].wrapping_add(0x80);
            let _ = Outer::split(&changed);
            let _ = read_elements(&changed);
            let mut evidence = vector.evidence();
            evidence.dac = changed.clone();
            evidence.elements = changed;
            let _ = verify(
                &test_only_crypto(),
                &evidence,
                vector.device(),
                &test_roots(),
                NOW,
            );
        }
    }
    assert!(Outer::split(&vector.dac).is_some());
    assert!(read_elements(&vector.elements(&NONCE)).is_some());
}

/// The details of the findings of a vector, after its evidence was changed by `change`.
fn details(name: &str, change: impl FnOnce(&mut Evidence)) -> Vec<String> {
    let vector = Vector::load(name);
    let mut evidence = vector.evidence();
    change(&mut evidence);
    verify(
        &test_only_crypto(),
        &evidence,
        vector.device(),
        &test_roots(),
        NOW,
    )
    .into_iter()
    .map(|finding| finding.detail)
    .collect()
}

/// A declaration with a list of authorized roots that is there but empty authorizes no root,
/// unlike no list at all.
#[test]
fn empty_list_of_authorized_roots_is_refused() {
    assert_eq!(
        check("struct_cd_authorized_paa_list_count0"),
        [TEST_SIGNER, Kind::DeclarationIdMismatch]
    );
    let found = details("struct_cd_authorized_paa_list_count0", |_| {});
    assert!(
        found
            .iter()
            .any(|detail| detail.contains("empty list of authorized roots")),
        "{found:?}"
    );
    // A list that names the root, and no list at all, are fine.
    assert_eq!(
        check("struct_cd_authorized_paa_list_count1_valid"),
        [TEST_SIGNER]
    );
    assert_eq!(check("struct_dac_cert_version_v3"), [TEST_SIGNER]);
}

/// A declaration names its roots, and the chain ends at none this controller trusts: the
/// unknown root is the one finding, because there is no root to compare the list with.
#[test]
fn list_of_authorized_roots_is_not_compared_with_an_unknown_root() {
    let vector = Vector::load("struct_cd_authorized_paa_list_count1_valid");
    let mut kinds: Vec<Kind> = verify(
        &test_only_crypto(),
        &vector.evidence(),
        vector.device(),
        &TrustRoots::default(),
        NOW,
    )
    .into_iter()
    .map(|finding| finding.kind)
    .collect();
    kinds.sort();
    assert_eq!(kinds, [Kind::UnknownRoot, TEST_SIGNER]);
}

/// A declaration whose signed data names SHA-1 as its digest algorithm is refused with a
/// finding that says so, not as one that cannot be read.
#[test]
fn declaration_signed_over_sha1_is_refused() {
    assert_eq!(
        check("struct_cd_cms_digest_algo_sha1"),
        [Kind::InvalidDeclarationSignature]
    );
    let found = details("struct_cd_cms_digest_algo_sha1", |_| {});
    assert!(
        found.iter().any(|detail| detail.contains("SHA-256")),
        "{found:?}"
    );
    assert_eq!(
        digest_is_sha256(&Vector::load("struct_cd_cms_digest_algo_sha1").declaration),
        Some(false)
    );
    assert_eq!(
        digest_is_sha256(&Vector::load("struct_dac_cert_version_v3").declaration),
        Some(true)
    );
    for garbage in [&[][..], &[0x30, 0x00][..], &[0xDE, 0xAD, 0xBE, 0xEF][..]] {
        assert_eq!(digest_is_sha256(garbage), None);
    }
}

/// The basic constraints of a device's certificate must not limit a path length, whether
/// they say it is no authority explicitly or by default.
#[test]
fn dac_with_a_path_length_is_refused() {
    for name in [
        "struct_dac_ext_basic_ca_missing",
        "struct_dac_ext_basic_pathlen0",
        "struct_dac_ext_basic_pathlen1",
        "struct_dac_ext_basic_pathlen2",
        "struct_dac_ext_basic_pathlen_presence_wrong",
    ] {
        assert_eq!(
            check(name),
            [Kind::InvalidCertificateChain, TEST_SIGNER],
            "{name}"
        );
        assert!(limits_path_length(&Vector::load(name).dac), "{name}");
        let found = details(name, |_| {});
        assert!(
            found.iter().any(|detail| detail.contains("path length")),
            "{name}: {found:?}"
        );
    }
    // An intermediate must have one, and a valid device's certificate has none.
    assert_eq!(check("struct_pai_ext_basic_pathlen0"), [TEST_SIGNER]);
    let valid = Vector::load("struct_dac_cert_version_v3");
    assert!(!limits_path_length(&valid.dac));
    assert!(limits_path_length(&valid.pai));
    assert!(!limits_path_length(&[0x30, 0x00]));
}

/// Vendor and product ids written only into the common name, in the fallback encoding the
/// specification allows, are read as the reference SDK reads them.
#[test]
fn vid_pid_fallback_encoding_is_accepted() {
    for kind in ["dac", "pai"] {
        for case in ["01", "02", "03", "04", "05", "11", "18"] {
            let name = format!("struct_{kind}_vidpid_fallback_encoding_{case}");
            assert_eq!(check(&name), [TEST_SIGNER], "{name}");
        }
        // Prefixes without a valid id, ids in lowercase, a product id but no vendor id in
        // the Matter attributes: refused, as by the SDK.
        for case in [
            "06", "07", "08", "09", "10", "12", "13", "14", "16", "17", "19",
        ] {
            let name = format!("struct_{kind}_vidpid_fallback_encoding_{case}");
            assert!(!Vector::load(&name).success, "{name}");
            assert!(check(&name).len() > 1, "{name}");
        }
    }

    // The ids end up in the chain.
    for (name, dac_product, pai_product) in [
        (
            "struct_dac_vidpid_fallback_encoding_01",
            0x00B1,
            Some(0x00B1),
        ),
        (
            "struct_pai_vidpid_fallback_encoding_01",
            0x00B1,
            Some(0x00B1),
        ),
        (
            "struct_dac_vidpid_fallback_encoding_18",
            0x0001,
            Some(0x0001),
        ),
    ] {
        let vector = Vector::load(name);
        let mut findings = Findings::default();
        let chain = check_chain(
            &test_only_crypto(),
            &vector.dac,
            &vector.pai,
            &test_roots(),
            NOW,
            &mut findings,
        )
        .expect("a chain");
        assert!(findings.0.is_empty(), "{name}: {:?}", findings.0);
        assert_eq!(chain.dac_vendor, 0xFFF1, "{name}");
        assert_eq!(chain.pai_vendor, 0xFFF1, "{name}");
        assert_eq!(chain.dac_product, dac_product, "{name}");
        assert_eq!(chain.pai_product, pai_product, "{name}");
    }

    // The rules of the fallback, one by one.
    assert_eq!(id_after(b"x Mvid:FFF1 y", b"Mvid:"), Ok(Some(0xFFF1)));
    assert_eq!(id_after(b"Mvid:FFF1Mpid:00B1", b"Mpid:"), Ok(Some(0x00B1)));
    assert_eq!(id_after(b"Mvid:fff1", b"Mvid:"), Err(()));
    assert_eq!(id_after(b"Mvid:FF1", b"Mvid:"), Err(()));
    assert_eq!(id_after(b"Mvid:", b"Mvid:"), Err(()));
    // The first valid one counts, an invalid one before it does not matter.
    assert_eq!(id_after(b"Mvid:XYZ Mvid:FFF2", b"Mvid:"), Ok(Some(0xFFF2)));
    assert_eq!(id_after(b"MVID:FFF1", b"Mvid:"), Ok(None));
    assert_eq!(id_after(b"", b"Mvid:"), Ok(None));
    let subject = |name: &str| {
        let vector = Vector::load(name);
        Outer::split(&vector.dac)
            .expect("a certificate")
            .subject
            .to_vec()
    };
    assert_eq!(
        fallback_ids(&subject("struct_dac_vidpid_fallback_encoding_03")),
        Ok(Some(MatterIds {
            vendor: Some(0xFFF1),
            product: Some(0x00B1)
        }))
    );
    assert_eq!(
        fallback_ids(&subject("struct_dac_vidpid_fallback_encoding_07")),
        Err(())
    );
    assert_eq!(
        fallback_ids(&subject("struct_dac_cert_version_v3")),
        Ok(None)
    );
}

/// A certificate whose common name has a malformed fallback encoding is refused even when its
/// Matter attributes carry the ids, as by the reference SDK.
#[test]
fn malformed_fallback_beside_matter_attributes_is_refused() {
    let found = details("struct_dac_vidpid_fallback_encoding_15", |evidence| {
        let at = evidence
            .dac
            .windows(9)
            .position(|window| window == b"Mvid:FFF2")
            .expect("the fallback in the common name");
        evidence.dac[at + 6] = b'f';
    });
    assert!(
        found.iter().any(|detail| detail.contains("common name")),
        "{found:?}"
    );
}

/// An extended key usage extension, even a critical one, is ignored as
/// by the reference SDK; the signature still covers it.
#[test]
fn extended_key_usage_is_accepted() {
    for name in [
        "struct_dac_ext_extended_key_usage_present",
        "struct_pai_ext_extended_key_usage_present",
    ] {
        assert_eq!(check(name), [TEST_SIGNER], "{name}");
    }

    let dac = Vector::load("struct_dac_ext_extended_key_usage_present").dac;
    let copy = readable(&dac);
    assert!(copy.len() < dac.len());
    assert!(Outer::split(&copy).is_some());
    // A certificate without anything to change is used as it is.
    let valid = Vector::load("struct_dac_cert_version_v3").dac;
    assert!(matches!(readable(&valid), std::borrow::Cow::Borrowed(_)));

    // The extension is part of what the intermediate signed.
    let found = details("struct_dac_ext_extended_key_usage_present", |evidence| {
        let at = evidence
            .dac
            .windows(3)
            .position(|window| window == [0x55, 0x1D, 0x25])
            .expect("the extension");
        // The last byte of its value.
        evidence.dac[at + 3 + 3 + 23] ^= 0x01;
    });
    assert!(
        found
            .iter()
            .any(|detail| detail.contains("not signed by the intermediate")),
        "{found:?}"
    );
}

/// A device may send a number of an answer in a wider encoding than it needs.
mod wide_answers {
    use rs_matter::dm::clusters::decl::general_commissioning::{
        ArmFailSafeResponse, CommissioningErrorEnum,
    };
    use rs_matter::dm::clusters::decl::operational_credentials::{
        NOCResponse, NodeOperationalCertStatusEnum,
    };
    use rs_matter::tlv::{FromTLV, TLVElement};

    /// The control octets of an unsigned integer with a context tag, by width.
    const UNSIGNED: [(u8, usize); 4] = [(0x24, 1), (0x25, 2), (0x26, 4), (0x27, 8)];

    /// An anonymous structure with the given fields, each as tag, encoding and number.
    fn structure(fields: &[(u8, (u8, usize), u64)]) -> Vec<u8> {
        let mut bytes = vec![0x15];
        for &(tag, (control, width), number) in fields {
            bytes.extend([control, tag]);
            bytes.extend(&number.to_le_bytes()[..width]);
        }
        bytes.push(0x18);
        bytes
    }

    #[test]
    fn the_answer_to_arm_fail_safe_is_read_in_any_width() {
        for width in UNSIGNED {
            let bytes = structure(&[(0, width, 0)]);
            let answer = ArmFailSafeResponse::from_tlv(&TLVElement::new(&bytes)).unwrap();
            assert_eq!(answer.error_code().unwrap(), CommissioningErrorEnum::OK);
        }
    }

    #[test]
    fn the_answer_to_add_noc_is_read_in_any_width() {
        for width in UNSIGNED {
            let bytes = structure(&[(0, width, 0), (1, width, 2)]);
            let answer = NOCResponse::from_tlv(&TLVElement::new(&bytes)).unwrap();
            assert_eq!(
                answer.status_code().unwrap(),
                NodeOperationalCertStatusEnum::OK
            );
            assert_eq!(answer.fabric_index().unwrap(), Some(2));
        }
    }

    #[test]
    fn a_number_that_does_not_fit_stays_an_error() {
        let bytes = structure(&[(0, UNSIGNED[1], 256), (1, UNSIGNED[1], 256)]);
        let answer = NOCResponse::from_tlv(&TLVElement::new(&bytes)).unwrap();
        assert!(answer.status_code().is_err());
        assert!(answer.fabric_index().is_err());
        // A signed integer is no unsigned one.
        let bytes = structure(&[(0, (0x20, 1), 0)]);
        let answer = ArmFailSafeResponse::from_tlv(&TLVElement::new(&bytes)).unwrap();
        assert!(answer.error_code().is_err());
    }
}
