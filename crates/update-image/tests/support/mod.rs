//! What the tests of the image share: keys whose private part is public, and images made
//! with them. None of these keys is in the list of release keys.

#![allow(dead_code, reason = "each test binary uses a part of this")]

use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{Architecture, Manifest, Trust, TrustedKey};

/// The private keys of the tests. Their digits are public: they sign nothing anyone trusts.
pub const TEST_KEY_1: &str = "00000000000000000000000000000000000000000000000000000000000000a1";
pub const TEST_KEY_2: &str = "00000000000000000000000000000000000000000000000000000000000000b2";

/// A package for tests. No program reads it.
pub const PACKAGE: &[u8] = b"not a package: bytes for a test\n";

pub fn key(digits: &str) -> SecretKey {
    SecretKey::from_hex(digits).expect("a test key")
}

pub fn manifest(package: &[u8]) -> Manifest {
    describe(
        package,
        "1.2.3",
        1_002_004,
        Architecture::Amd64,
        1_001_001,
        "2027-01-05T10:00:00Z",
    )
}

/// A payload: `manifest` signed with `keys`, then `package`.
pub fn payload(manifest: &Manifest, package: &[u8], keys: &[&SecretKey]) -> Vec<u8> {
    let mut bytes = seal(manifest, keys).expect("an envelope");
    bytes.extend_from_slice(package);
    bytes
}

/// The usual payload of the tests, signed with the first test key.
pub fn signed() -> Vec<u8> {
    payload(&manifest(PACKAGE), PACKAGE, &[&key(TEST_KEY_1)])
}

/// A Matter OTA image file around `payload`, with `header` as its (unread) header.
pub fn ota(header: &[u8], payload: &[u8]) -> Vec<u8> {
    let total = 16 + header.len() + payload.len();
    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(&0x1BEE_F11E_u32.to_le_bytes());
    file.extend_from_slice(&(total as u64).to_le_bytes());
    file.extend_from_slice(
        &u32::try_from(header.len())
            .expect("a short header")
            .to_le_bytes(),
    );
    file.extend_from_slice(header);
    file.extend_from_slice(payload);
    file
}

/// Trust in the first test key alone.
pub fn first_key() -> [TrustedKey; 1] {
    [key(TEST_KEY_1).public()]
}

pub fn verify(
    payload: &[u8],
    keys: &[TrustedKey],
) -> Result<matter_rs_update_image::Verified, matter_rs_update_image::Fault> {
    matter_rs_update_image::verify_payload(
        &mut &*payload,
        payload.len() as u64,
        &Trust::new(keys, &[]),
    )
}
