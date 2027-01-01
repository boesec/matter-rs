//! The public keys an image is checked against.

use std::fmt;

use sha2::{Digest, Sha256};

/// The length of a key id.
pub const KEY_ID_LEN: usize = 8;

/// The length of a public key: an uncompressed SEC1 point, `0x04`, x and y.
pub const PUBLIC_KEY_LEN: usize = 65;

/// The public keys of official releases: an image signed by any one of them is accepted. How
/// a key is changed is in `doc/self-update.md`; while this is empty, no image is accepted by
/// a program that trusts these.
pub const RELEASE_KEYS: &[TrustedKey] = &[
    // The signing key, 8157f779f6ff3b92: the release workflow signs every release with it.
    TrustedKey::from_sec1([
        0x04, 0x94, 0xbc, 0xa8, 0xa8, 0x85, 0xb6, 0x0b, 0xe4, 0x19, 0x34, 0xa4, 0xef, 0x8e, 0x21,
        0x12, 0x66, 0xb0, 0x70, 0xcd, 0x26, 0x39, 0xa8, 0x90, 0xc8, 0x1d, 0xfa, 0x5f, 0xfa, 0x2b,
        0xf7, 0x93, 0x30, 0x23, 0x5f, 0x45, 0xe5, 0xfa, 0xff, 0x82, 0x4f, 0x35, 0x2c, 0x1b, 0x88,
        0x1a, 0x9c, 0xa0, 0xb6, 0xc7, 0x52, 0x5d, 0x85, 0x24, 0xff, 0x3f, 0xed, 0x8f, 0xbd, 0x4d,
        0xc7, 0xa4, 0x76, 0xbb, 0x8b,
    ]),
    // The recovery key, 46782013c0a547bf: kept offline, for the day the signing key is lost.
    TrustedKey::from_sec1([
        0x04, 0xad, 0x20, 0x51, 0xdd, 0xad, 0xe8, 0x5c, 0x53, 0x9b, 0x10, 0x36, 0xa8, 0x23, 0x77,
        0x95, 0xcc, 0xd6, 0x6c, 0xf3, 0xee, 0x9d, 0xcc, 0x2e, 0xcd, 0x8b, 0x9c, 0x04, 0xef, 0x7a,
        0xe5, 0xee, 0x73, 0xbd, 0x9a, 0xfb, 0xd5, 0x73, 0xa4, 0xe0, 0xb8, 0x85, 0xe4, 0xac, 0x5e,
        0x26, 0xcf, 0x5b, 0x26, 0xc2, 0xc5, 0xfc, 0xdf, 0x1e, 0xf8, 0xf4, 0xe0, 0xb4, 0xa9, 0x52,
        0xdf, 0xc7, 0x47, 0x53, 0x90,
    ]),
];

/// Keys that were release keys once and must not be accepted any more, by their ids. A key
/// listed here is refused even when it is also in [`RELEASE_KEYS`].
pub const REVOKED_KEYS: &[KeyId] = &[];

/// Names a public key: the first 8 bytes of SHA-256 over its 65 bytes. It only helps to find
/// the key a signature is by; trust comes from the key, never from the id.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId([u8; KEY_ID_LEN]);

impl KeyId {
    /// A key id from its bytes.
    #[must_use]
    pub const fn new(bytes: [u8; KEY_ID_LEN]) -> Self {
        Self(bytes)
    }

    /// The bytes of the id.
    #[must_use]
    pub const fn bytes(&self) -> &[u8; KEY_ID_LEN] {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({self})")
    }
}

/// A public key images may be signed with: an uncompressed SEC1 point on P-256.
///
/// The bytes are not checked when the value is made, so that a key can be a constant; bytes
/// that are no point on the curve verify nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TrustedKey([u8; PUBLIC_KEY_LEN]);

impl TrustedKey {
    /// A key from its uncompressed SEC1 encoding.
    #[must_use]
    pub const fn from_sec1(bytes: [u8; PUBLIC_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// A key from the 130 hexadecimal digits of its uncompressed SEC1 encoding; `None` for
    /// anything else.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        let mut bytes = [0_u8; PUBLIC_KEY_LEN];
        decode_hex(text, &mut bytes)?;
        Some(Self(bytes))
    }

    /// A key from its compressed SEC1 encoding (33 bytes); `None` when that is no point on
    /// the curve.
    #[must_use]
    pub fn from_compressed(bytes: &[u8; 33]) -> Option<Self> {
        let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(bytes).ok()?;
        let point = key.to_sec1_point(false);
        let bytes: [u8; PUBLIC_KEY_LEN] = point.as_bytes().try_into().ok()?;
        Some(Self(bytes))
    }

    /// The uncompressed SEC1 encoding.
    #[must_use]
    pub const fn sec1(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.0
    }

    /// The encoding as 130 hexadecimal digits.
    #[must_use]
    pub fn to_hex(&self) -> String {
        encode_hex(&self.0)
    }

    /// The id of the key.
    #[must_use]
    pub fn id(&self) -> KeyId {
        let digest = Sha256::digest(self.0);
        let mut id = [0_u8; KEY_ID_LEN];
        id.copy_from_slice(&digest[..KEY_ID_LEN]);
        KeyId(id)
    }

    /// Whether the bytes are a point on the curve, which is what a usable key is.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        p256::ecdsa::VerifyingKey::from_sec1_bytes(&self.0).is_ok()
    }
}

impl fmt::Debug for TrustedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TrustedKey({})", self.id())
    }
}

/// The keys a verification trusts, and those it refuses although they are among them.
#[derive(Debug, Clone, Copy)]
pub struct Trust<'a> {
    keys: &'a [TrustedKey],
    revoked: &'a [KeyId],
}

impl<'a> Trust<'a> {
    /// Trusts `keys`, except those whose id is in `revoked`.
    #[must_use]
    pub const fn new(keys: &'a [TrustedKey], revoked: &'a [KeyId]) -> Self {
        Self { keys, revoked }
    }

    /// The keys of official releases: [`RELEASE_KEYS`] without [`REVOKED_KEYS`].
    #[must_use]
    pub const fn release() -> Trust<'static> {
        Trust::new(RELEASE_KEYS, REVOKED_KEYS)
    }

    /// Whether no key is trusted at all, so that nothing can be accepted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.iter().all(|key| self.is_revoked(key.id()))
    }

    /// The trusted keys, revoked ones included.
    #[must_use]
    pub const fn keys(&self) -> &'a [TrustedKey] {
        self.keys
    }

    /// Whether the key with this id is revoked.
    #[must_use]
    pub fn is_revoked(&self, id: KeyId) -> bool {
        self.revoked.contains(&id)
    }

    /// The trusted key with this id, revoked or not.
    pub(crate) fn find(&self, id: KeyId) -> Option<&'a TrustedKey> {
        self.keys.iter().find(|key| key.id() == id)
    }
}

/// Writes bytes as lower-case hexadecimal digits.
pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0F)]));
    }
    text
}

/// Reads exactly `out.len() * 2` hexadecimal digits into `out`.
pub(crate) fn decode_hex(text: &str, out: &mut [u8]) -> Option<()> {
    let digits = text.as_bytes();
    if digits.len() != out.len() * 2 {
        return None;
    }
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in out.iter_mut().zip(pairs) {
        *byte = (hex_digit(*high)? << 4) | hex_digit(*low)?;
    }
    Some(())
}

const fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyId, RELEASE_KEYS, REVOKED_KEYS, Trust, TrustedKey, decode_hex, encode_hex};

    #[test]
    fn hex_round_trips_and_refuses_everything_else() {
        let bytes = [0x00, 0x0F, 0xA5, 0xFF];
        assert_eq!(encode_hex(&bytes), "000fa5ff");
        let mut out = [0_u8; 4];
        assert_eq!(decode_hex("000FA5ff", &mut out), Some(()));
        assert_eq!(out, bytes);
        for wrong in [
            "",
            "000fa5",
            "000fa5ff00",
            "000fa5fg",
            "000fa5f ",
            "000fa5\u{e4}",
        ] {
            assert_eq!(decode_hex(wrong, &mut out), None, "{wrong:?}");
        }
    }

    #[test]
    fn the_release_keys_are_usable_and_named_once() {
        let mut ids: Vec<KeyId> = Vec::new();
        for key in RELEASE_KEYS {
            assert!(key.is_valid(), "{key:?} is no point on the curve");
            assert!(!ids.contains(&key.id()), "{key:?} is listed twice");
            ids.push(key.id());
        }
        let mut revoked = REVOKED_KEYS.to_vec();
        revoked.sort();
        revoked.dedup();
        assert_eq!(
            revoked.len(),
            REVOKED_KEYS.len(),
            "a revoked key is listed twice"
        );
    }

    /// Whoever changes the list changes whom every installation trusts: not by accident.
    #[test]
    fn releases_trust_the_signing_key_and_the_recovery_key_and_nobody_else() {
        let ids: Vec<String> = RELEASE_KEYS
            .iter()
            .map(|key| key.id().to_string())
            .collect();
        assert_eq!(ids, ["8157f779f6ff3b92", "46782013c0a547bf"]);
        assert!(REVOKED_KEYS.is_empty());
        assert!(!Trust::release().is_empty());
    }

    #[test]
    fn a_key_that_is_no_point_is_not_valid() {
        assert!(!TrustedKey::from_sec1([4; 65]).is_valid());
        assert!(TrustedKey::from_hex("04").is_none());
    }

    #[test]
    fn a_compressed_key_is_the_same_key() {
        // The base point of the curve.
        let x = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
        let y = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
        let full = TrustedKey::from_hex(&format!("04{x}{y}")).expect("a key");
        assert!(full.is_valid());
        let mut compressed = [3_u8; 33];
        decode_hex(x, &mut compressed[1..]).expect("hexadecimal");
        assert_eq!(TrustedKey::from_compressed(&compressed), Some(full));
        assert_eq!(full.to_hex(), format!("04{x}{y}"));
        assert!(TrustedKey::from_compressed(&[2; 33]).is_none_or(|key| key.is_valid()));
        assert_eq!(TrustedKey::from_compressed(&[0; 33]), None);
    }

    #[test]
    fn trust_without_keys_or_with_revoked_keys_only_is_empty() {
        let key = TrustedKey::from_sec1([4; 65]);
        let revoked = [key.id()];
        assert!(Trust::new(&[], &[]).is_empty());
        assert!(Trust::new(&[key], &revoked).is_empty());
        assert!(!Trust::new(&[key], &[]).is_empty());
    }

    #[test]
    fn an_id_is_shown_as_sixteen_digits() {
        let id = KeyId::new([0, 1, 2, 3, 0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(id.to_string(), "00010203aabbccdd");
        assert_eq!(format!("{id:?}"), "KeyId(00010203aabbccdd)");
    }
}
