//! matter-rs-update-image: the signed update image of matter-rs.
//!
//! A release of matter-rs can be handed to an installation as a Matter OTA software image
//! (Matter Core Specification, section 11.21, "Over-the-Air Software Update File Format"):
//! a prefix, a header in TLV and a payload. A Matter provider reads the prefix and the header
//! and passes the payload on untouched, so what proves that an image is ours sits inside the
//! payload. This crate defines that payload, checks it, and, with the feature `sign`, builds
//! it. It installs nothing and decides nothing about when an update is taken.
//!
//! # The payload
//!
//! ```text
//! payload  = magic              8 bytes, "MRSUPD\0\x01"
//!          | manifest_len       u16, little endian, at most 4096
//!          | manifest           ASCII text, lines "key=value\n"
//!          | signature_count    u8, 1 to 4
//!          | signature_count x ( key_id: 8 bytes | signature: 64 bytes, r then s )
//!          | package            the package file, unchanged, to the end of the payload
//!
//! signed   = "matter-rs self-update manifest v1\0" | manifest
//! key_id   = the first 8 bytes of SHA-256 over the uncompressed SEC1 public key (65 bytes)
//! ```
//!
//! The signature is ECDSA over P-256 with SHA-256, made and checked by the crate `p256`; this
//! crate only frames. The signed bytes start with a text no other use of the key signs, so a
//! signature made for something else is never one for a manifest. The manifest states the
//! size and the SHA-256 digest of the package, so the signature covers the package too.
//!
//! The manifest ([`Manifest`]) names the product, the package, its version as text and as the
//! number Matter compares, the architecture, the lowest version an installation can go back
//! to after this update, and size and digest of the package.
//!
//! # What is checked, in this order
//!
//! 1. The framing: magic, lengths, the number of signatures, no key id twice.
//! 2. The signature, over the raw bytes of the manifest and before a single byte of the
//!    manifest is interpreted: at least one signature must be by a key the caller trusts
//!    ([`Trust`]) and has not revoked. A signature whose `s` is in the upper half of the
//!    group order is refused ([`Fault::HighS`]), see below.
//! 3. The manifest: every known key exactly once, a format this crate knows, our product.
//!    A key this crate does not know is skipped, unless its name starts with `critical.`:
//!    that is how a later format says "do not install this if you do not understand me".
//! 4. The package: as long as the manifest says, nothing after it, and with its digest.
//!
//! Whether an image is *for this installation* is a separate question with a separate
//! answer: [`Manifest::applies_to`] compares the architecture and the versions.
//!
//! [`verify_image`] does 1 to 4 for an image file read from its start, [`verify_payload`]
//! for a payload alone. Both read the package in pieces and keep none of it.
//!
//! # One encoding per signature
//!
//! For every valid ECDSA signature `(r, s)` the pair `(r, n - s)` is valid too. `p256`
//! accepts both. Here only the one with `s` in the lower half of the group order counts: the
//! signer writes that one ([`sign::SecretKey`]), and a verifier refuses the other. So nobody
//! without the key can make a second file with other bytes that passes for the same release.
//!
//! # Keys
//!
//! The keys an official build accepts are the constants [`RELEASE_KEYS`] and
//! [`REVOKED_KEYS`]. The verifying functions take the trusted keys as an argument, and
//! nothing in this crate reads a key from a file, the environment or the image itself; a
//! program that installs updates passes [`Trust::release`]. Tests pass keys of their own.
//! While [`RELEASE_KEYS`] is empty, no image is accepted.
//!
//! Everything read here is external input: no input makes this crate panic, and every
//! refusal is a [`Fault`] with a short, fixed name ([`Fault::name`]).

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod envelope;
mod fault;
mod file;
mod keys;
mod manifest;
#[cfg(feature = "sign")]
pub mod sign;
mod version;

pub use envelope::{Envelope, MAX_ENVELOPE_LEN, PackageCheck, SignatureEntry};
pub use fault::Fault;
pub use file::{
    OTA_PREFIX_LEN, Verified, ota_payload_offset, sha256, verify_image, verify_payload,
};
pub use keys::{KEY_ID_LEN, KeyId, PUBLIC_KEY_LEN, RELEASE_KEYS, REVOKED_KEYS, Trust, TrustedKey};
pub use manifest::{Architecture, FORMAT, Manifest, PACKAGE, PRODUCT, Target};
pub use version::{package_version_of, software_version_of};

/// The first bytes of a payload: a name and the version of the container.
pub const MAGIC: [u8; 8] = *b"MRSUPD\0\x01";

/// What is signed before the manifest: a text that nothing else signed with the key starts
/// with.
pub const SIGNING_DOMAIN: &[u8] = b"matter-rs self-update manifest v1\0";

/// The longest manifest, in bytes.
pub const MAX_MANIFEST_LEN: usize = 4096;

/// The most signatures an image carries.
pub const MAX_SIGNATURES: usize = 4;

/// The length of a signature: `r` and `s`, 32 bytes each, big endian.
pub const SIGNATURE_LEN: usize = 64;
