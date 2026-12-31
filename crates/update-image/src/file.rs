//! An image as a file: where the payload is, and the whole check from the first byte.

use std::io::{self, Read};

use sha2::{Digest, Sha256};

use crate::envelope::{Envelope, PackageCheck};
use crate::fault::Fault;
use crate::keys::{KeyId, Trust};
use crate::manifest::Manifest;

/// The length of the prefix of a Matter OTA image file: the file identifier, the size of the
/// file and the size of the header.
pub const OTA_PREFIX_LEN: usize = 16;

/// The identifier every Matter OTA image file starts with.
const OTA_FILE_IDENTIFIER: u32 = 0x1BEE_F11E;

/// The longest header of an image file this crate skips. The fields the specification
/// defines need less than 512 bytes.
const MAX_OTA_HEADER_LEN: u32 = 4096;

/// How much of a package is read at a time.
const PIECE: usize = 64 * 1024;

/// An image that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// What the image is.
    pub manifest: Manifest,
    /// The trusted keys whose signatures verified; never empty.
    pub signed_by: Vec<KeyId>,
    /// Where the package begins, counted from the first byte that was read: of the file for
    /// [`verify_image`], of the payload for [`verify_payload`]. It is
    /// [`Manifest::package_size`] bytes long and ends where the input ends.
    pub package_offset: u64,
}

/// Where the payload of a Matter OTA image file begins and how long the file says it is,
/// from the first [`OTA_PREFIX_LEN`] bytes of the file. The header between prefix and
/// payload is not read: it is not signed, and nothing in it is trusted here.
///
/// # Errors
///
/// [`Fault::NotAnImage`].
pub fn ota_payload_offset(start: &[u8]) -> Result<(u64, u64), Fault> {
    let not_an_image = |reason| Fault::NotAnImage { reason };
    let prefix: &[u8; OTA_PREFIX_LEN] = start
        .get(..OTA_PREFIX_LEN)
        .and_then(|prefix| prefix.try_into().ok())
        .ok_or(not_an_image("shorter than the prefix of an image"))?;
    let [
        i0,
        i1,
        i2,
        i3,
        t0,
        t1,
        t2,
        t3,
        t4,
        t5,
        t6,
        t7,
        h0,
        h1,
        h2,
        h3,
    ] = *prefix;
    if u32::from_le_bytes([i0, i1, i2, i3]) != OTA_FILE_IDENTIFIER {
        return Err(not_an_image("the file identifier is not that of an image"));
    }
    let total = u64::from_le_bytes([t0, t1, t2, t3, t4, t5, t6, t7]);
    let header = u32::from_le_bytes([h0, h1, h2, h3]);
    if header > MAX_OTA_HEADER_LEN {
        return Err(not_an_image("the header is longer than any header may be"));
    }
    let offset = OTA_PREFIX_LEN as u64 + u64::from(header);
    if offset > total {
        return Err(not_an_image("the header does not fit into the stated size"));
    }
    Ok((offset, total))
}

/// Checks a Matter OTA image file of `len` bytes, read from its first byte to its end:
/// that it is such a file of that length, and its payload as [`verify_payload`] does.
///
/// # Errors
///
/// Every [`Fault`] but those of [`Manifest::applies_to`].
pub fn verify_image<R: Read>(
    reader: &mut R,
    len: u64,
    trust: &Trust<'_>,
) -> Result<Verified, Fault> {
    let mut prefix = [0_u8; OTA_PREFIX_LEN];
    reader.read_exact(&mut prefix).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Fault::NotAnImage {
                reason: "shorter than the prefix of an image",
            }
        } else {
            Fault::from(error)
        }
    })?;
    let (offset, total) = ota_payload_offset(&prefix)?;
    if total != len {
        return Err(Fault::SizeMismatch {
            stated: total,
            actual: len,
        });
    }
    // At most `MAX_OTA_HEADER_LEN` bytes.
    let header_len = usize::try_from(offset).unwrap_or(usize::MAX) - OTA_PREFIX_LEN;
    let mut header = vec![0_u8; header_len];
    reader.read_exact(&mut header).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Fault::NotAnImage {
                reason: "ends within its header",
            }
        } else {
            Fault::from(error)
        }
    })?;
    let mut verified = verify_payload(reader, total - offset, trust)?;
    verified.package_offset += offset;
    Ok(verified)
}

/// Checks a payload of `len` bytes, read from its first byte to its end: framing,
/// signatures, manifest, then size and digest of the package, which is read in pieces and
/// not kept. No byte of the package is read before the signatures held.
///
/// # Errors
///
/// Every [`Fault`] but those of [`Manifest::applies_to`] and [`Fault::NotAnImage`].
pub fn verify_payload<R: Read>(
    reader: &mut R,
    len: u64,
    trust: &Trust<'_>,
) -> Result<Verified, Fault> {
    let envelope = Envelope::read(reader)?;
    let (manifest, signed_by) = envelope.verify(trust)?;
    let package_offset = envelope.len() as u64;
    let room = len.saturating_sub(package_offset);
    if len < package_offset || room != manifest.package_size {
        return Err(Fault::SizeMismatch {
            stated: manifest.package_size,
            actual: room,
        });
    }
    let mut check = PackageCheck::new();
    let mut piece = vec![0_u8; PIECE];
    loop {
        let read = match reader.read(&mut piece) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Fault::from(error)),
        };
        check.update(&piece[..read]);
        if check.seen() > manifest.package_size {
            return Err(Fault::SizeMismatch {
                stated: manifest.package_size,
                actual: check.seen(),
            });
        }
    }
    check.finish(&manifest)?;
    Ok(Verified {
        manifest,
        signed_by,
        package_offset,
    })
}

/// The SHA-256 digest over `parts`, one after the other. For the digest a Matter OTA header
/// states of its payload, and for the digest of a package.
#[must_use]
pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}
