//! Building and signing an image, and making a key pair. For the release tooling and for
//! tests; a program that installs updates is built without this module.
//!
//! A private key lives in a [`SecretKey`]: it is never shown by `Debug`, its bytes are wiped
//! when it is dropped (by `p256`, which holds them), and the text form
//! ([`SecretKey::to_hex`]) is handed out in a buffer that wipes itself. Copies the compiler
//! or the allocator made on the way cannot be reached without unsafe code and are not wiped.

use std::fmt;

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use zeroize::Zeroize;
/// A buffer that is wiped when it is dropped; what the text of a private key is kept in.
pub use zeroize::Zeroizing;

use crate::envelope::{Envelope, SignatureEntry, signed_message};
use crate::fault::Fault;
use crate::keys::{PUBLIC_KEY_LEN, TrustedKey, decode_hex, encode_hex};
use crate::manifest::Manifest;
use crate::{MAX_SIGNATURES, SIGNATURE_LEN};

/// Why there is no key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// The text is not 64 hexadecimal digits, or they are no private key of the curve.
    NotAKey,
    /// The operating system gave no random bytes.
    NoRandomness,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAKey => "not a private key: 64 hexadecimal digits are expected",
            Self::NoRandomness => "the operating system gave no random bytes",
        })
    }
}

impl std::error::Error for KeyError {}

/// A private key that signs images.
pub struct SecretKey(SigningKey);

impl SecretKey {
    /// A new key from the random source of the operating system.
    ///
    /// # Errors
    ///
    /// [`KeyError::NoRandomness`].
    pub fn generate() -> Result<Self, KeyError> {
        // 32 random bytes are a private key unless they are 0 or not below the group order,
        // which happens once in 2^32 tries; then the next 32 are taken.
        for _ in 0..8 {
            let mut bytes = Zeroizing::new([0_u8; 32]);
            getrandom::fill(bytes.as_mut_slice()).map_err(|_| KeyError::NoRandomness)?;
            if let Ok(key) = SigningKey::from_slice(bytes.as_slice()) {
                return Ok(Self(key));
            }
        }
        Err(KeyError::NoRandomness)
    }

    /// The key from its 64 hexadecimal digits, the private scalar big endian.
    ///
    /// # Errors
    ///
    /// [`KeyError::NotAKey`].
    pub fn from_hex(text: &str) -> Result<Self, KeyError> {
        let mut bytes = Zeroizing::new([0_u8; 32]);
        decode_hex(text, bytes.as_mut_slice()).ok_or(KeyError::NotAKey)?;
        SigningKey::from_slice(bytes.as_slice())
            .map(Self)
            .map_err(|_| KeyError::NotAKey)
    }

    /// The key as 64 hexadecimal digits, in a buffer that wipes itself when dropped.
    #[must_use]
    pub fn to_hex(&self) -> Zeroizing<String> {
        let mut bytes = self.0.to_bytes();
        let text = Zeroizing::new(encode_hex(bytes.as_slice()));
        bytes.as_mut_slice().zeroize();
        text
    }

    /// The public key that verifies what this key signs.
    #[must_use]
    pub fn public(&self) -> TrustedKey {
        let point = self.0.verifying_key().to_sec1_point(false);
        let mut bytes = [0_u8; PUBLIC_KEY_LEN];
        // An uncompressed point of P-256 is 65 bytes; anything else would be no key, and
        // the zeroes left here verify nothing.
        if point.as_bytes().len() == PUBLIC_KEY_LEN {
            bytes.copy_from_slice(point.as_bytes());
        }
        TrustedKey::from_sec1(bytes)
    }

    /// Signs a manifest: deterministic (RFC 6979), and with `s` in the lower half of the
    /// group order, the one encoding a verifier accepts.
    fn sign(&self, manifest: &[u8]) -> [u8; SIGNATURE_LEN] {
        let signature: Signature = self.0.sign(&signed_message(manifest));
        let signature = signature.normalize_s();
        let mut bytes = [0_u8; SIGNATURE_LEN];
        bytes.copy_from_slice(signature.to_bytes().as_slice());
        bytes
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKey(of {})", self.public().id())
    }
}

/// The envelope of an image: `manifest`, signed with each of `keys`. The payload is these
/// bytes followed by the package the manifest describes.
///
/// # Errors
///
/// [`Fault::BadManifest`] for a manifest that cannot be written, [`Fault::Malformed`] for no
/// key, more than four, or the same key twice.
pub fn seal(manifest: &Manifest, keys: &[&SecretKey]) -> Result<Vec<u8>, Fault> {
    let bytes = manifest.to_bytes()?;
    if keys.is_empty() {
        return Err(Fault::Malformed {
            reason: "no signature",
        });
    }
    if keys.len() > MAX_SIGNATURES {
        return Err(Fault::Malformed {
            reason: "more signatures than an image may have",
        });
    }
    let mut signatures: Vec<SignatureEntry> = Vec::with_capacity(keys.len());
    for key in keys {
        let id = key.public().id();
        if signatures.iter().any(|entry| entry.key == id) {
            return Err(Fault::Malformed {
                reason: "two signatures name the same key",
            });
        }
        signatures.push(SignatureEntry {
            key: id,
            signature: key.sign(&bytes),
        });
    }
    Ok(Envelope::from_parts(bytes, signatures).to_bytes())
}

/// The manifest of `package` for a release.
#[must_use]
pub fn describe(
    package: &[u8],
    version: &str,
    software_version: u32,
    arch: crate::Architecture,
    rollback_floor: u32,
    built: &str,
) -> Manifest {
    Manifest {
        version: version.to_owned(),
        software_version,
        arch,
        rollback_floor,
        package_size: package.len() as u64,
        package_sha256: crate::sha256(&[package]),
        built: built.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyError, SecretKey};

    /// A key for these tests only: its digits are public.
    const TEST_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000a1";

    #[test]
    fn a_key_never_shows_itself() {
        let key = SecretKey::from_hex(TEST_KEY).expect("a key");
        let shown = format!("{key:?} {key:#?}");
        assert!(!shown.contains("a1"), "{shown}");
        assert!(!shown.contains(TEST_KEY));
        assert!(shown.starts_with("SecretKey(of "), "{shown}");
        assert_eq!(key.to_hex().as_str(), TEST_KEY);
    }

    #[test]
    fn what_is_no_key_is_refused() {
        let order = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";
        let zero = "0".repeat(64);
        for wrong in [
            "",
            "a1",
            zero.as_str(),
            order,
            &format!("{TEST_KEY}\n"),
            &"g".repeat(64),
        ] {
            assert_eq!(
                SecretKey::from_hex(wrong).map(|_| ()),
                Err(KeyError::NotAKey),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn a_new_key_is_another_one_each_time_and_survives_its_text() {
        let one = SecretKey::generate().expect("a key");
        let two = SecretKey::generate().expect("a key");
        assert_ne!(one.public(), two.public());
        assert!(one.public().is_valid());
        let again = SecretKey::from_hex(&one.to_hex()).expect("the same key");
        assert_eq!(again.public(), one.public());
    }
}
