//! Reading the X.509 certificates of device attestation: what rs-matter's parsers do not give,
//! for the controller's check of a device and for the check of the node's own credentials.
//!
//! rs-matter's parser gives the fields of a certificate but neither the bytes its signature
//! covers nor the signature, and it says nothing about why it refuses one. These few functions
//! read exactly that much of the DER encoding (ITU-T X.690) and nothing else. [`readable`]
//! gives rs-matter's parsers a copy of a certificate they can read where the reference SDK
//! reads more than they do.

// A build without the controller checks its own credentials only and needs less of this.
#![cfg_attr(not(feature = "controller"), allow(dead_code))]

use std::borrow::Cow;
use std::fmt::Write as _;

use rs_matter::cert::der_utils::ecdsa_der_to_raw;
use rs_matter::crypto::{CanonPkcPublicKeyRef, CanonPkcSignatureRef, Crypto, PublicKey};

/// The length of a raw P-256 signature, `r` followed by `s`.
pub(crate) const SIGNATURE_LEN: usize = 64;

/// The length of an uncompressed P-256 point.
pub(crate) const PUBLIC_KEY_LEN: usize = 65;

/// Whether `signature` is the signature of the key `key` over `signed`.
pub(crate) fn signed_by<C: Crypto>(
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

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub(crate) const TAG_SEQUENCE: u8 = 0x30;
pub(crate) const TAG_SET: u8 = 0x31;
pub(crate) const TAG_INTEGER: u8 = 0x02;
pub(crate) const TAG_BIT_STRING: u8 = 0x03;
pub(crate) const TAG_OBJECT_ID: u8 = 0x06;
pub(crate) const TAG_BOOLEAN: u8 = 0x01;
pub(crate) const TAG_OCTET_STRING: u8 = 0x04;
pub(crate) const TAG_UTF8_STRING: u8 = 0x0C;
pub(crate) const TAG_VERSION: u8 = 0xA0;
pub(crate) const TAG_CONTEXT_0: u8 = 0xA0;
pub(crate) const TAG_EXTENSIONS: u8 = 0xA3;

/// The object identifiers of the common name attribute, of the basic constraints and extended
/// key usage extensions, and of SHA-256, in their encoding.
pub(crate) const OID_COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];
pub(crate) const OID_BASIC_CONSTRAINTS: [u8; 3] = [0x55, 0x1D, 0x13];
pub(crate) const OID_EXTENDED_KEY_USAGE: [u8; 3] = [0x55, 0x1D, 0x25];
pub(crate) const OID_SHA256: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];

/// The object identifiers of the Matter vendor id and product id attributes of a name,
/// `1.3.6.1.4.1.37244.2.1` and `.2`, in their encoding.
pub(crate) const OID_VENDOR_ID: [u8; 10] =
    [0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0xA2, 0x7C, 0x02, 0x01];
pub(crate) const OID_PRODUCT_ID: [u8; 10] =
    [0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0xA2, 0x7C, 0x02, 0x02];

/// One element of a DER encoding.
pub(crate) struct Element<'a> {
    pub(crate) tag: u8,
    pub(crate) value: &'a [u8],
    /// The element with its tag and length.
    pub(crate) whole: &'a [u8],
}

/// Takes the first element off `input`; `None` when `input` does not start with one.
pub(crate) fn element<'a>(input: &mut &'a [u8]) -> Option<Element<'a>> {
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
pub(crate) fn expect<'a>(input: &mut &'a [u8], tag: u8) -> Option<Element<'a>> {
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
    pub(crate) issuer: &'a [u8],
    /// The content of the subject name.
    pub(crate) subject: &'a [u8],
    /// The content of the `TBSCertificate`.
    pub(crate) tbs: &'a [u8],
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
pub(crate) struct MatterIds {
    pub(crate) vendor: Option<u16>,
    pub(crate) product: Option<u16>,
}

impl MatterIds {
    /// The ids in the content of a name; an attribute that cannot be read counts as absent.
    pub(crate) fn of(mut name: &[u8]) -> Self {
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
    pub(crate) fn contradicts(self, subject: Self) -> bool {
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
pub(crate) fn hex_id(text: &[u8]) -> Option<u16> {
    if text.len() != 4 {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok()
}

/// The longest part of a common name the fallback encoding of the ids is looked for in, as
/// in the reference SDK.
pub(crate) const MAX_COMMON_NAME: usize = 64;

/// The prefixes of the fallback encoding of the ids in a common name.
pub(crate) const FALLBACK_VENDOR: &[u8] = b"Mvid:";
pub(crate) const FALLBACK_PRODUCT: &[u8] = b"Mpid:";

/// The ids a name carries in the fallback encoding of its common name: `Ok(None)` when it has
/// none, an error when a prefix is there but never followed by a valid id.
///
/// The fallback is the one the reference SDK reads: the first common name that yields an id,
/// cut to 64 bytes; in it the first `Mvid:` and `Mpid:` that are followed by four uppercase
/// hexadecimal digits. Where and in which order they stand does not matter.
pub(crate) fn fallback_ids(mut name: &[u8]) -> Result<Option<MatterIds>, ()> {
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
pub(crate) fn id_after(text: &[u8], prefix: &[u8]) -> Result<Option<u16>, ()> {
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
pub(crate) fn has_matter_ids(mut name: &[u8]) -> bool {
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
pub(crate) fn name_with_fallback_ids(name: &[u8]) -> Option<Vec<u8>> {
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
pub(crate) struct Extension<'a> {
    id: &'a [u8],
    value: &'a [u8],
    /// The extension with its tag and length.
    whole: &'a [u8],
}

/// The extensions in the content of the `[3]` field of a `TBSCertificate`.
pub(crate) fn extensions(field: &[u8]) -> Option<Vec<Extension<'_>>> {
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
pub(crate) struct TbsFields<'a> {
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
pub(crate) fn limits_path_length(der: &[u8]) -> bool {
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
pub(crate) fn readable(der: &[u8]) -> Cow<'_, [u8]> {
    rewrite(der).map_or(Cow::Borrowed(der), Cow::Owned)
}

pub(crate) fn rewrite(der: &[u8]) -> Option<Vec<u8>> {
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
pub(crate) fn without_extended_key_usage(field: &[u8]) -> Option<Vec<u8>> {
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
pub(crate) fn encode_der(tag: u8, content: &[u8]) -> Option<Vec<u8>> {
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
