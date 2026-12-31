//! The part of a payload before the package: the manifest and its signatures.

use std::io::{self, Read};

use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::fault::Fault;
use crate::keys::{KEY_ID_LEN, KeyId, Trust, TrustedKey};
use crate::manifest::Manifest;
use crate::{MAGIC, MAX_MANIFEST_LEN, MAX_SIGNATURES, SIGNATURE_LEN, SIGNING_DOMAIN};

/// The longest envelope: magic, length, the longest manifest, the count and four signatures.
pub const MAX_ENVELOPE_LEN: usize =
    MAGIC.len() + 2 + MAX_MANIFEST_LEN + 1 + MAX_SIGNATURES * (KEY_ID_LEN + SIGNATURE_LEN);

/// One signature of an image and the id of the key it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureEntry {
    /// The key the signature is said to be by.
    pub key: KeyId,
    /// `r` and `s`, 32 bytes each, big endian.
    pub signature: [u8; SIGNATURE_LEN],
}

/// The manifest of an image as raw bytes, and its signatures. Nothing in it is checked
/// until [`verify`](Self::verify) has passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    manifest: Vec<u8>,
    signatures: Vec<SignatureEntry>,
}

impl Envelope {
    /// Reads an envelope from the start of a payload and leaves the reader at the first byte
    /// of the package.
    ///
    /// # Errors
    ///
    /// [`Fault::BadMagic`] for a payload that is not ours, [`Fault::Malformed`] for one that
    /// ends too early, has impossible lengths or names a key twice, [`Fault::Unreadable`]
    /// when the reader fails.
    pub fn read<R: Read>(reader: &mut R) -> Result<Self, Fault> {
        let mut magic = [0_u8; MAGIC.len()];
        fill(reader, &mut magic, "ends within the magic")?;
        if magic != MAGIC {
            return Err(Fault::BadMagic);
        }
        let mut len = [0_u8; 2];
        fill(reader, &mut len, "ends within the length of the manifest")?;
        let len = usize::from(u16::from_le_bytes(len));
        if len > MAX_MANIFEST_LEN {
            return Err(malformed("the manifest is longer than any may be"));
        }
        let mut manifest = vec![0_u8; len];
        fill(reader, &mut manifest, "ends within the manifest")?;
        let mut count = [0_u8; 1];
        fill(reader, &mut count, "ends before the signatures")?;
        let count = usize::from(count[0]);
        if count == 0 {
            return Err(malformed("no signature"));
        }
        if count > MAX_SIGNATURES {
            return Err(malformed("more signatures than an image may have"));
        }
        let mut signatures: Vec<SignatureEntry> = Vec::with_capacity(count);
        for _ in 0..count {
            let mut key = [0_u8; KEY_ID_LEN];
            fill(reader, &mut key, "ends within the signatures")?;
            let key = KeyId::new(key);
            let mut signature = [0_u8; SIGNATURE_LEN];
            fill(reader, &mut signature, "ends within the signatures")?;
            if signatures.iter().any(|entry| entry.key == key) {
                return Err(malformed("two signatures name the same key"));
            }
            signatures.push(SignatureEntry { key, signature });
        }
        Ok(Self {
            manifest,
            signatures,
        })
    }

    /// An envelope from a manifest and its signatures, for an image somebody builds.
    #[cfg(feature = "sign")]
    pub(crate) const fn from_parts(manifest: Vec<u8>, signatures: Vec<SignatureEntry>) -> Self {
        Self {
            manifest,
            signatures,
        }
    }

    /// The envelope as it stands in a payload.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.len());
        bytes.extend_from_slice(&MAGIC);
        // An envelope that was read or built has a manifest of at most `MAX_MANIFEST_LEN`.
        let len = u16::try_from(self.manifest.len()).unwrap_or(u16::MAX);
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&self.manifest);
        bytes.push(u8::try_from(self.signatures.len()).unwrap_or(u8::MAX));
        for entry in &self.signatures {
            bytes.extend_from_slice(entry.key.bytes());
            bytes.extend_from_slice(&entry.signature);
        }
        bytes
    }

    /// The length of the envelope in a payload, which is where the package begins.
    #[must_use]
    pub const fn len(&self) -> usize {
        MAGIC.len()
            + 2
            + self.manifest.len()
            + 1
            + self.signatures.len() * (KEY_ID_LEN + SIGNATURE_LEN)
    }

    /// Never: an envelope has at least its magic.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// The manifest as the bytes that are signed. Unchecked.
    #[must_use]
    pub fn manifest_bytes(&self) -> &[u8] {
        &self.manifest
    }

    /// The signatures. Unchecked.
    #[must_use]
    pub fn signatures(&self) -> &[SignatureEntry] {
        &self.signatures
    }

    /// Checks the signatures against `trust` and, only when they hold, reads the manifest.
    /// Returns the manifest and the keys whose signatures verified.
    ///
    /// At least one signature must be by a trusted key that is not revoked. Every signature
    /// that names such a key must verify: an image with one good and one broken signature of
    /// trusted keys is refused. Signatures of keys that are not trusted here are ignored, and
    /// so are those of revoked keys, which never count.
    ///
    /// # Errors
    ///
    /// [`Fault::BadSignature`], [`Fault::HighS`], [`Fault::RevokedKey`] when only revoked
    /// keys signed, [`Fault::UnknownKey`] when no key is known, and what
    /// [`Manifest::parse`] refuses.
    pub fn verify(&self, trust: &Trust<'_>) -> Result<(Manifest, Vec<KeyId>), Fault> {
        let mut signed_by = Vec::new();
        let mut revoked = None;
        for entry in &self.signatures {
            let Some(key) = trust.find(entry.key) else {
                continue;
            };
            if trust.is_revoked(entry.key) {
                revoked.get_or_insert(entry.key);
                continue;
            }
            check_signature(key, &self.manifest, &entry.signature)?;
            signed_by.push(entry.key);
        }
        if signed_by.is_empty() {
            return Err(match revoked {
                Some(id) => Fault::RevokedKey { id },
                None => Fault::UnknownKey {
                    ids: self.signatures.iter().map(|entry| entry.key).collect(),
                },
            });
        }
        let manifest = Manifest::parse(&self.manifest)?;
        Ok((manifest, signed_by))
    }
}

/// The bytes a signature is over: the domain text, then the manifest.
pub(crate) fn signed_message(manifest: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNING_DOMAIN.len() + manifest.len());
    message.extend_from_slice(SIGNING_DOMAIN);
    message.extend_from_slice(manifest);
    message
}

/// Checks one signature of `key` over a manifest.
fn check_signature(
    key: &TrustedKey,
    manifest: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), Fault> {
    let id = key.id();
    let bad = Fault::BadSignature { id };
    // Bytes that are no point on the curve are no key: nothing verifies against them.
    let Ok(verifying) = VerifyingKey::from_sec1_bytes(key.sec1()) else {
        return Err(bad);
    };
    // Refuses an `r` or `s` that is 0 or not below the group order.
    let Ok(signature) = Signature::from_slice(signature) else {
        return Err(bad);
    };
    if verifying
        .verify(&signed_message(manifest), &signature)
        .is_err()
    {
        return Err(bad);
    }
    // `p256` accepts `s` and `n - s` alike. Only the lower one counts here, so that a valid
    // image has exactly one valid encoding; see the crate documentation.
    if signature.normalize_s() != signature {
        return Err(Fault::HighS { id });
    }
    Ok(())
}

/// Hashes a package as it is read and counts its bytes, to compare both with a manifest.
#[derive(Debug, Clone, Default)]
pub struct PackageCheck {
    hasher: Sha256,
    seen: u64,
}

impl PackageCheck {
    /// A check that has seen nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next bytes of the package.
    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.seen = self.seen.saturating_add(bytes.len() as u64);
    }

    /// How many bytes were taken.
    #[must_use]
    pub const fn seen(&self) -> u64 {
        self.seen
    }

    /// Whether the bytes taken are the package `manifest` describes.
    ///
    /// # Errors
    ///
    /// [`Fault::SizeMismatch`] or [`Fault::DigestMismatch`].
    pub fn finish(self, manifest: &Manifest) -> Result<(), Fault> {
        if self.seen != manifest.package_size {
            return Err(Fault::SizeMismatch {
                stated: manifest.package_size,
                actual: self.seen,
            });
        }
        let digest: [u8; 32] = self.hasher.finalize().into();
        if digest == manifest.package_sha256 {
            Ok(())
        } else {
            Err(Fault::DigestMismatch)
        }
    }
}

const fn malformed(reason: &'static str) -> Fault {
    Fault::Malformed { reason }
}

/// Fills `buffer` from `reader`; an end before that is a malformed container.
fn fill<R: Read>(reader: &mut R, buffer: &mut [u8], cut: &'static str) -> Result<(), Fault> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            malformed(cut)
        } else {
            Fault::from(error)
        }
    })
}
