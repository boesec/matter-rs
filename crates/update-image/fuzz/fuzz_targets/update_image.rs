//! Feeds arbitrary bytes to everything that reads an update image.
//!
//! Two keys are trusted in turn. Nobody has the private part of the first: its bytes are the
//! first point of the curve whose x coordinate is a SHA-256 digest of a sentence, so nothing
//! may ever be accepted under it. The private part of the second is written below, and the
//! target signs one image with it: under that key the only acceptable input is that image.

#![no_main]

use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{
    Architecture, Envelope, Manifest, Trust, TrustedKey, ota_payload_offset, sha256,
    verify_image, verify_payload,
};

/// A key for this target only: its digits are public.
const FUZZ_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000f5";

const PACKAGE: &[u8] = b"the one package the fuzz target signs";

/// A public key without a private one: the point with the first x coordinate, counting up
/// from a digest, that is on the curve.
static NOBODYS_KEY: LazyLock<TrustedKey> = LazyLock::new(|| {
    let mut x = sha256(&[b"matter-rs fuzzing: a public key nobody has the private key of"]);
    loop {
        // A compressed point; decompressing gives the 65 bytes, when x is on the curve.
        let mut compressed = [2_u8; 33];
        compressed[1..].copy_from_slice(&x);
        if let Some(key) = TrustedKey::from_compressed(&compressed) {
            return key;
        }
        x = sha256(&[&x]);
    }
});

/// The image the target signs, and the public key it is signed with.
static SIGNED: LazyLock<(Vec<u8>, TrustedKey, usize)> = LazyLock::new(|| {
    let key = SecretKey::from_hex(FUZZ_KEY).expect("a key");
    let manifest = describe(PACKAGE, "1.2.3", 1_002_004, Architecture::Amd64, 1, "fuzz");
    let mut image = seal(&manifest, &[&key]).expect("an envelope");
    let envelope = image.len();
    image.extend_from_slice(PACKAGE);
    (image, key.public(), envelope)
});

fuzz_target!(|data: &[u8]| {
    let nobody = [*NOBODYS_KEY];
    let (signed, public, envelope) = &*SIGNED;
    let somebody = [*public];
    let len = data.len() as u64;

    // The parsers on their own.
    let _ = Manifest::parse(data);
    let _ = ota_payload_offset(data);
    if let Ok(read) = Envelope::read(&mut &*data) {
        assert!(data.starts_with(&read.to_bytes()), "an envelope reads back as it was written");
    }

    // Nothing is accepted under a key nobody can sign with, nor without any key.
    for keys in [&nobody[..], &[]] {
        let trust = Trust::new(keys, &[]);
        assert!(verify_image(&mut &*data, len, &trust).is_err());
        assert!(verify_payload(&mut &*data, len, &trust).is_err());
    }

    // Under the key of the target, only the image of the target.
    let trust = Trust::new(&somebody, &[]);
    if verify_payload(&mut &*data, len, &trust).is_ok() {
        assert_eq!(data, &signed[..], "accepted something that was not signed");
    }

    // The same with a validly signed envelope before the input: the package is not signed
    // separately, so only the right package may follow.
    let spliced = [&signed[..*envelope], data].concat();
    if verify_payload(&mut &*spliced, spliced.len() as u64, &trust).is_ok() {
        assert_eq!(data, PACKAGE, "accepted another package under a signed manifest");
    }

    // And the input as the signature under the signed manifest.
    if data.len() >= 64 {
        let mut resigned = signed.clone();
        resigned[*envelope - 64..*envelope].copy_from_slice(&data[..64]);
        if verify_payload(&mut &*resigned, resigned.len() as u64, &trust).is_ok() {
            assert_eq!(resigned, *signed, "accepted another signature");
        }
    }
});
