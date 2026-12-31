//! Fixed answers: the container and a signature byte for byte, so that the format cannot
//! change unnoticed, and the behaviour of `p256` against a published test vector.
//!
//! The fixed public key, key id, signature and digests below were not taken from this crate:
//! they were computed once with an independent implementation of the curve and of RFC 6979
//! written for that purpose, and this crate has to arrive at the same bytes.

mod support;

use matter_rs_update_image::sign::seal;
use matter_rs_update_image::{
    Architecture, Fault, KeyId, MAGIC, Manifest, SIGNING_DOMAIN, Trust, TrustedKey, sha256,
    verify_image, verify_payload,
};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use support::{PACKAGE, TEST_KEY_1, key, ota};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let text: String = text.split_whitespace().collect();
    (0..text.len() / 2)
        .map(|at| u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).expect("hexadecimal"))
        .collect()
}

/// The manifest of the fixed image, as the text that is signed.
const MANIFEST: &str = "format=1\n\
product=matter-rs\n\
package=matter-rs\n\
version=1.2.3\n\
software_version=1002004\n\
arch=amd64\n\
rollback_floor=1001001\n\
package_size=32\n\
package_sha256=PACKAGE_DIGEST\n\
built=2027-01-05T10:00:00Z\n";

/// SHA-256 of [`PACKAGE`].
const PACKAGE_DIGEST: &str = "a53844934e325c159641a2c9fb366513504f51806233a45413c55370e6e940c8";

/// The public key of the first test key, uncompressed.
const TEST_PUBLIC_1: &str = "0433722147e2b1ac751bcda5630b9799c3323a5d85dfe902183bce4640e52ae12503d7566a889ae6b64bcebd5e74c61458ce9cd27a640e4fc7df67cbacfb5eebf4";

/// Its id: the first 8 bytes of SHA-256 over those 65 bytes.
const TEST_KEY_ID_1: &str = "363b91cc982452b8";

/// The signature of the first test key over the domain text and [`MANIFEST`].
const SIGNATURE: &str = "eec4a454f6dcab4841ebb3abab0d554148750344b79e3f2c518a4e3e2f7405c925a206d93a7129bace0beca0157ecce2940dae7c8b37d3faffb0223f6df707bf";

/// SHA-256 of the whole payload.
const PAYLOAD_DIGEST: &str = "2bbed00bdebe1f39f79d734f884373b9617161a7ae32cd39e914091299e91d0b";

fn fixed_manifest() -> Manifest {
    Manifest {
        version: "1.2.3".into(),
        software_version: 1_002_004,
        arch: Architecture::Amd64,
        rollback_floor: 1_001_001,
        package_size: 32,
        package_sha256: unhex(PACKAGE_DIGEST).try_into().expect("32 bytes"),
        built: "2027-01-05T10:00:00Z".into(),
    }
}

#[test]
fn the_manifest_is_written_as_this_text() {
    let text = MANIFEST.replace("PACKAGE_DIGEST", PACKAGE_DIGEST);
    assert_eq!(hex(&sha256(&[PACKAGE])), PACKAGE_DIGEST);
    assert_eq!(
        String::from_utf8(fixed_manifest().to_bytes().expect("a manifest")).expect("text"),
        text
    );
    assert_eq!(Manifest::parse(text.as_bytes()), Ok(fixed_manifest()));
}

#[test]
fn the_container_is_these_bytes() {
    let manifest = MANIFEST.replace("PACKAGE_DIGEST", PACKAGE_DIGEST);
    // Put together by hand from the description of the format, not by the code under test.
    let mut expected = Vec::new();
    expected.extend_from_slice(b"MRSUPD\0\x01");
    expected.extend_from_slice(&u16::try_from(manifest.len()).expect("short").to_le_bytes());
    expected.extend_from_slice(manifest.as_bytes());
    expected.push(1);
    expected.extend_from_slice(&unhex(TEST_KEY_ID_1));
    expected.extend_from_slice(&unhex(SIGNATURE));
    expected.extend_from_slice(PACKAGE);

    let signer = key(TEST_KEY_1);
    let mut built = seal(&fixed_manifest(), &[&signer]).expect("an envelope");
    built.extend_from_slice(PACKAGE);
    assert_eq!(hex(&built), hex(&expected));
    assert_eq!(hex(&sha256(&[&built])), PAYLOAD_DIGEST);
    assert_eq!(MAGIC, *b"MRSUPD\0\x01");
    assert_eq!(SIGNING_DOMAIN, b"matter-rs self-update manifest v1\0");

    // The key and its id are fixed too.
    assert_eq!(signer.public().to_hex(), TEST_PUBLIC_1);
    assert_eq!(signer.public().id().to_string(), TEST_KEY_ID_1);
    let id: [u8; 8] = sha256(&[&unhex(TEST_PUBLIC_1)])[..8]
        .try_into()
        .expect("8 bytes");
    assert_eq!(KeyId::new(id).to_string(), TEST_KEY_ID_1);

    // And the bytes written down here are accepted, as a payload and inside an image file.
    let keys = [TrustedKey::from_hex(TEST_PUBLIC_1).expect("a public key")];
    let trust = Trust::new(&keys, &[]);
    let verified =
        verify_payload(&mut &*expected, expected.len() as u64, &trust).expect("accepted");
    assert_eq!(verified.manifest, fixed_manifest());
    assert_eq!(verified.signed_by, vec![keys[0].id()]);
    assert_eq!(
        &expected[usize::try_from(verified.package_offset).expect("small")..],
        PACKAGE
    );
    let file = ota(&[0x15, 0x18], &expected);
    let in_file = verify_image(&mut &*file, file.len() as u64, &trust).expect("accepted");
    assert_eq!(in_file.package_offset, verified.package_offset + 18);
}

#[test]
fn the_signature_is_over_the_domain_text_and_the_manifest() {
    let manifest = MANIFEST.replace("PACKAGE_DIGEST", PACKAGE_DIGEST);
    let public = VerifyingKey::from_sec1_bytes(&unhex(TEST_PUBLIC_1)).expect("a public key");
    let signature = Signature::from_slice(&unhex(SIGNATURE)).expect("a signature");
    let mut message = b"matter-rs self-update manifest v1\0".to_vec();
    message.extend_from_slice(manifest.as_bytes());
    assert!(public.verify(&message, &signature).is_ok());
    assert!(
        public.verify(manifest.as_bytes(), &signature).is_err(),
        "without the domain text it is another message"
    );
    assert_eq!(
        signature.normalize_s(),
        signature,
        "the signer writes the lower s"
    );
}

/// RFC 6979, appendix A.2.5: ECDSA over NIST P-256 with SHA-256, message "sample"
/// (<https://www.rfc-editor.org/rfc/rfc6979#appendix-A.2.5>).
mod rfc6979 {
    pub const PRIVATE: &str = "C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721";
    pub const PUBLIC_X: &str = "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6";
    pub const PUBLIC_Y: &str = "7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299";
    pub const MESSAGE: &[u8] = b"sample";
    pub const R: &str = "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716";
    pub const S: &str = "F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8";
}

#[test]
fn p256_signs_and_verifies_the_published_vector() {
    let private = SigningKey::from_slice(&unhex(rfc6979::PRIVATE)).expect("a private key");
    let mut point = vec![4];
    point.extend_from_slice(&unhex(rfc6979::PUBLIC_X));
    point.extend_from_slice(&unhex(rfc6979::PUBLIC_Y));
    let public = VerifyingKey::from_sec1_bytes(&point).expect("a public key");
    assert_eq!(
        private.verifying_key(),
        &public,
        "the public key follows from the private"
    );

    // Signing is deterministic and gives exactly the signature of the RFC.
    let expected = format!("{}{}", rfc6979::R, rfc6979::S).to_lowercase();
    let signature: Signature = private.sign(rfc6979::MESSAGE);
    assert_eq!(hex(&signature.to_bytes()), expected);
    assert!(public.verify(rfc6979::MESSAGE, &signature).is_ok());
    assert!(public.verify(b"Sample", &signature).is_err());

    // The `s` of this vector is in the upper half of the group order. `p256` signs and
    // accepts it as it is, and accepts the lower one as well: both encodings verify, which
    // is why this crate settles on one of them.
    let lower = signature.normalize_s();
    assert_ne!(lower, signature, "the vector has the higher s");
    assert!(public.verify(rfc6979::MESSAGE, &lower).is_ok());
    assert_eq!(
        hex(&lower.to_bytes())[..64],
        expected[..64],
        "r is the same"
    );
}

#[test]
fn the_higher_s_is_refused_although_it_verifies() {
    let signer = key(TEST_KEY_1);
    let keys = [signer.public()];
    let trust = Trust::new(&keys, &[]);
    let manifest = fixed_manifest();
    let mut image = seal(&manifest, &[&signer]).expect("an envelope");
    image.extend_from_slice(PACKAGE);
    assert!(verify_payload(&mut &*image, image.len() as u64, &trust).is_ok());

    // The same signature in its other encoding: (r, n - s).
    let at = 8 + 2 + manifest.to_bytes().expect("a manifest").len() + 1 + 8;
    let lower = Signature::from_slice(&image[at..at + 64]).expect("a signature");
    let (r, s) = lower.split_scalars();
    let higher = Signature::from_scalars(r.to_bytes(), (-*s).to_bytes()).expect("a signature");
    assert_ne!(higher, lower);
    assert_eq!(higher.normalize_s(), lower);

    // `p256` takes it for valid.
    let public = VerifyingKey::from_sec1_bytes(keys[0].sec1()).expect("a public key");
    let mut message = SIGNING_DOMAIN.to_vec();
    message.extend_from_slice(&manifest.to_bytes().expect("a manifest"));
    assert!(public.verify(&message, &higher).is_ok());

    // This crate does not.
    image[at..at + 64].copy_from_slice(&higher.to_bytes());
    assert_eq!(
        verify_payload(&mut &*image, image.len() as u64, &trust),
        Err(Fault::HighS { id: keys[0].id() })
    );
}
