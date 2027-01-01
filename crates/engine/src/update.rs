//! Firmware updates for the devices of a controller: what the product hands the engine, what
//! the engine checks, and how an update ends.
//!
//! A Matter device does not get an update pushed. It asks a node it was told about, the
//! provider, whether there is something newer, downloads the image from it and asks once more
//! before it applies it. The controller's node is that provider, for one device and one
//! version at a time and only while the product asked for it:
//! [`ControllerRunning::update`](crate::ControllerRunning::update) offers one image to one
//! node, tells the node about it, serves the download and follows the device until it runs
//! the new version or the update has ended in another way. Every end has a name
//! ([`UpdateEnd`]).
//!
//! # The image
//!
//! The image is a Matter OTA software image file: a fixed prefix, a header in TLV and the
//! payload (Matter Core Specification, section 11.21, "Over-the-Air Software Update File
//! Format"). The engine never holds it in memory. The product hands over an [`ImageSource`],
//! which knows the size of the file and reads a piece of it at an offset; the engine asks for
//! one piece at a time, of at most [`MAX_READ_LEN`] bytes, and keeps none of them. It reads
//! the file twice: once from its beginning to its end for the checks, and once more as the
//! device fetches it; a source that cannot be read any more by then ends the update as
//! [`UpdateEnd::SourceFailed`]. A source over a file is [`FileImage`], one over bytes in
//! memory is a `Vec<u8>`.
//!
//! [`ImageHeader`] is the header of such a file, read by this crate: a product that keeps
//! images in a folder finds out with it what each file is for, without an engine. Everything
//! it reads is external input: a field it does not know is skipped, and bytes that are no
//! header are an [`ImageFault`], never a panic.
//!
//! # Who checks what
//!
//! Nothing is offered to a device before these checks have passed. Each has one owner, so
//! that none is left out and none depends on the other side having done it:
//!
//! | Check | Owner | Named as |
//! |---|---|---|
//! | The file starts with the prefix and a header that can be read | engine | [`ImageFault::Malformed`] |
//! | The size the prefix states is the size of the source | engine | [`ImageFault::SizeMismatch`] |
//! | The vendor id and the product id of the header are those the device reports | engine | [`ImageFault::WrongVendor`], [`ImageFault::WrongProduct`] |
//! | The version of the header is the version the product asked for | engine | [`ImageFault::WrongVersion`] |
//! | That version is newer than the one the device runs | engine | [`ImageFault::NotNewer`] |
//! | The version the device runs is within the range the header gives | engine | [`ImageFault::NotApplicable`] |
//! | The payload has the digest the header states | engine | [`ImageFault::DigestMismatch`], [`ImageFault::DigestUnsupported`] |
//! | The whole file has the digest the product expects, when it expects one ([`UpdateRequest::file_digest`]) | engine | [`ImageFault::FileDigestMismatch`], [`ImageFault::DigestUnsupported`] |
//! | Where the file comes from, the size and the digest its origin states for it, whether its origin still calls the version valid | product | |
//! | Whether the owner asked for this node and this version | product | |
//!
//! The engine compares with what the device itself reports at that moment (its Basic
//! Information cluster), not with what the product remembers of it. What only the origin of
//! a file knows stays with the product, with one exception: the digest an origin states for
//! the whole file is handed to the engine in the request, because the engine reads the whole
//! file anyway and has the hash function. A product whose file has no such digest (a file
//! from a folder) leaves it out; the digest of the header is checked all the same.
//!
//! [`ImageHeader::check`] is the part of this that needs no engine: a product uses it to say
//! in advance whether an image is for a device.
//!
//! # What an engine that gives updates guarantees
//!
//! - **One node, one version, on request.** The provider offers an image only to the node
//!   and for the version of an update in progress. Any other node that asks, the same node
//!   asking after the update has ended, and every question while no update is in progress
//!   are answered "not available". The image is downloaded under a name drawn for this one
//!   update, which only that node is told.
//! - **Access for an update ends with it.** The device needs access to the provider on the
//!   controller's node. The engine grants it to that one node for that one cluster when the
//!   update begins and takes it back when the update ends, however it ends. Nothing is
//!   written on the device for an update but the announcement, which is a command: lists
//!   other administrators keep on the device (its default providers) are not touched.
//! - **Steps in order, an end with a name.** The progress is reported as
//!   [`ControllerEvent::UpdateStep`](crate::ControllerEvent::UpdateStep) events in ascending
//!   order of [`UpdateStep`], each at most once, and
//!   [`ControllerEvent::UpdateProgress`](crate::ControllerEvent::UpdateProgress) while the
//!   image is transferred. The call resolves with the [`UpdateEnd`]; the events of an update
//!   are queued before it does.
//! - **One update at a time.** A second one is [`Error::UpdateInProgress`] and changes
//!   nothing.
//! - **Cancelling works until the device was told to apply.**
//!   [`ControllerRunning::cancel_update`](crate::ControllerRunning::cancel_update) ends the
//!   update with [`UpdateEnd::Cancelled`]: the device is offered nothing any more, a transfer
//!   in progress is broken off, and a device that asks whether it may apply is told to
//!   discard the image. Once the device was told to apply, the update cannot be taken back
//!   ([`Error::UpdateNotCancellable`]).
//! - **An update does not outlive the controller.** The engine keeps nothing of an update
//!   in the storage. An update in progress when the controller stops, or when its fabric is
//!   lost, ends as [`UpdateEnd::Interrupted`]; after a restart of the process nothing is
//!   offered until the product asks again, and a device that had begun is answered "not
//!   available". A product that has to know after a restart that an update was in progress
//!   notes that itself before it begins.
//! - **Memory does not grow with the image.** See "The image" above.
//! - **Other nodes are not held up.** An update takes one of the node's answers at a time
//!   and none of the controller's requests; subscriptions and requests of other nodes go on.
//!
//! [`Error::UpdateInProgress`]: crate::Error::UpdateInProgress
//! [`Error::UpdateNotCancellable`]: crate::Error::UpdateNotCancellable

use alloc::boxed::Box;
use alloc::string::String;
#[cfg(feature = "controller")]
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
#[cfg(feature = "controller")]
use core::time::Duration;

#[cfg(feature = "controller")]
use crate::controller::PeerStatus;
use crate::engine::BoxFuture;
use crate::id::{ProductId, VendorId};

/// The most bytes an engine asks an [`ImageSource`] for in one read.
pub const MAX_READ_LEN: usize = 4096;

/// The length of the prefix of an image file: the file identifier, the total size and the
/// size of the header.
pub const IMAGE_PREFIX_LEN: usize = 16;

/// The longest header [`ImageHeader`] reads, without the prefix. The fields the
/// specification defines need less than 512 bytes; the rest is room for fields it adds.
pub const MAX_IMAGE_HEADER_LEN: usize = 4096;

/// The identifier every image file starts with.
const FILE_IDENTIFIER: u32 = 0x1BEE_F11E;

/// The longest version string of a header.
const MAX_VERSION_STRING_LEN: usize = 64;

/// The longest release notes address of a header.
const MAX_RELEASE_NOTES_LEN: usize = 256;

/// The longest digest of a header.
const MAX_DIGEST_LEN: usize = 64;

/// How deep the containers of a field this crate skips may be nested.
const MAX_SKIP_DEPTH: usize = 8;

/// An image a device is offered, read in pieces.
///
/// The engine calls [`read_at`](ImageSource::read_at) from its own executor, one call at a
/// time, and awaits each before the next: the future must not need a particular runtime.
/// The content must not change while an update uses the source; a source whose content
/// changes is refused by its digest or breaks the transfer off.
pub trait ImageSource: Send + Sync {
    /// The size of the whole file in bytes.
    fn size(&self) -> u64;

    /// Reads up to `buffer.len()` bytes of the file at `offset` into `buffer` and returns
    /// how many it read. `0` only at or beyond the end of the file.
    fn read_at<'a>(
        &'a self,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>>;
}

/// Why an [`ImageSource`] could not be read; a text for the log and the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReadError(pub String);

impl fmt::Display for ImageReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for ImageReadError {}

fn read_from(bytes: &[u8], offset: u64, buffer: &mut [u8]) -> usize {
    let Some(rest) = usize::try_from(offset)
        .ok()
        .and_then(|offset| bytes.get(offset..))
    else {
        return 0;
    };
    let count = rest.len().min(buffer.len());
    buffer[..count].copy_from_slice(&rest[..count]);
    count
}

/// An image in memory, for tests and small images.
impl ImageSource for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read_at<'a>(
        &'a self,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
        let count = read_from(self, offset, buffer);
        Box::pin(async move { Ok(count) })
    }
}

#[cfg(feature = "std")]
pub use self::file::FileImage;

#[cfg(feature = "std")]
mod file {
    use std::fs::File;
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::path::Path;
    use std::string::ToString as _;
    use std::sync::{Mutex, PoisonError};

    use super::{Box, BoxFuture, ImageReadError, ImageSource};

    /// An image in a file. The file is opened once and read at the offsets the engine asks
    /// for; nothing of it is kept in memory.
    ///
    /// A read is a plain read of the file and is done when the future is polled, on the
    /// thread of the engine: a few kilobytes of a local file. A product whose images are
    /// somewhere slow writes a source of its own.
    #[derive(Debug)]
    pub struct FileImage {
        file: Mutex<File>,
        size: u64,
    }

    impl FileImage {
        /// Opens the file at `path`.
        ///
        /// # Errors
        ///
        /// What the system answered when the file could not be opened or has no size.
        pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
            let file = File::open(path)?;
            let size = file.metadata()?.len();
            Ok(Self {
                file: Mutex::new(file),
                size,
            })
        }
    }

    impl ImageSource for FileImage {
        fn size(&self) -> u64 {
            self.size
        }

        fn read_at<'a>(
            &'a self,
            offset: u64,
            buffer: &'a mut [u8],
        ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
            Box::pin(async move {
                let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
                file.seek(SeekFrom::Start(offset))
                    .and_then(|_| file.read(buffer))
                    .map_err(|error| ImageReadError(error.kind().to_string()))
            })
        }
    }
}

/// A hash function an engine checks an image with, by its id in IANA's registry of named
/// information hash algorithms, which is what the header of an image and the ledger of the
/// Connectivity Standards Alliance name it by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DigestAlgorithm {
    /// SHA-256, id 1: what images carry in practice.
    Sha256,
}

impl DigestAlgorithm {
    /// The algorithm with this id, when it is one the facade knows.
    #[must_use]
    pub const fn from_iana(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Sha256),
            _ => None,
        }
    }

    /// The id of the algorithm in IANA's registry.
    #[must_use]
    pub const fn iana(self) -> u8 {
        match self {
            Self::Sha256 => 1,
        }
    }

    /// The length of a digest of this algorithm in bytes.
    #[must_use]
    pub const fn digest_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
        }
    }
}

/// A digest with its algorithm: what the product expects of a whole image file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDigest {
    /// The id of the hash function in IANA's registry ([`DigestAlgorithm::iana`]). Kept as
    /// the number, so that an algorithm no engine has is named in the refusal instead of
    /// being unrepresentable.
    pub algorithm: u8,
    /// The digest.
    pub value: Vec<u8>,
}

impl ImageDigest {
    /// A SHA-256 digest.
    #[must_use]
    pub fn sha256(value: Vec<u8>) -> Self {
        Self {
            algorithm: DigestAlgorithm::Sha256.iana(),
            value,
        }
    }
}

/// What a device runs, as its Basic Information cluster reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceFirmware {
    /// The vendor id of the device.
    pub vendor_id: VendorId,
    /// The product id of the device.
    pub product_id: ProductId,
    /// The software version the device runs, the number that is compared.
    pub software_version: u32,
}

/// Why an image is not offered to a device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageFault {
    /// The source could not be read.
    Unreadable {
        /// What the source said.
        reason: String,
    },
    /// The bytes are no image file, or its header cannot be read.
    Malformed {
        /// What is wrong.
        reason: &'static str,
    },
    /// The file is not as long as its prefix says: it is cut off or something follows it.
    SizeMismatch {
        /// The size the prefix states.
        stated: u64,
        /// The size of the source.
        actual: u64,
    },
    /// The image is for another vendor.
    WrongVendor {
        /// The vendor id of the header.
        image: VendorId,
        /// The vendor id of the device.
        device: VendorId,
    },
    /// The image is for another product.
    WrongProduct {
        /// The product id of the header.
        image: ProductId,
        /// The product id of the device.
        device: ProductId,
    },
    /// The image is not the version that was asked for.
    WrongVersion {
        /// The version of the header.
        image: u32,
        /// The version the product asked for.
        requested: u32,
    },
    /// The image is not newer than what the device runs.
    NotNewer {
        /// The version of the header.
        image: u32,
        /// The version the device runs.
        device: u32,
    },
    /// The image cannot be applied on top of the version the device runs.
    NotApplicable {
        /// The version the device runs.
        device: u32,
        /// The lowest version the image applies to, when the header names one.
        min: Option<u32>,
        /// The highest version the image applies to, when the header names one.
        max: Option<u32>,
    },
    /// A digest is of a kind the engine cannot compute, or has not the length of its kind.
    DigestUnsupported {
        /// The id of the hash function in IANA's registry.
        algorithm: u8,
    },
    /// The payload does not have the digest the header states.
    DigestMismatch,
    /// The file does not have the digest the product expects.
    FileDigestMismatch,
}

impl ImageFault {
    /// A short, stable name of the fault, for interfaces and logs.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Unreadable { .. } => "unreadable",
            Self::Malformed { .. } => "malformed",
            Self::SizeMismatch { .. } => "size-mismatch",
            Self::WrongVendor { .. } => "wrong-vendor",
            Self::WrongProduct { .. } => "wrong-product",
            Self::WrongVersion { .. } => "wrong-version",
            Self::NotNewer { .. } => "not-newer",
            Self::NotApplicable { .. } => "not-applicable",
            Self::DigestUnsupported { .. } => "digest-unsupported",
            Self::DigestMismatch => "digest-mismatch",
            Self::FileDigestMismatch => "file-digest-mismatch",
        }
    }
}

impl fmt::Display for ImageFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { reason } => write!(f, "the image cannot be read: {reason}"),
            Self::Malformed { reason } => write!(f, "this is no update image: {reason}"),
            Self::SizeMismatch { stated, actual } => write!(
                f,
                "the image states a size of {stated} bytes and has {actual}"
            ),
            Self::WrongVendor { image, device } => {
                write!(
                    f,
                    "the image is for vendor {image}, the device is of {device}"
                )
            }
            Self::WrongProduct { image, device } => {
                write!(
                    f,
                    "the image is for product {image}, the device is {device}"
                )
            }
            Self::WrongVersion { image, requested } => write!(
                f,
                "the image is version {image}, version {requested} was asked for"
            ),
            Self::NotNewer { image, device } => write!(
                f,
                "the image is version {image}, the device runs version {device}"
            ),
            Self::NotApplicable { device, min, max } => {
                write!(f, "the image cannot be applied on version {device}")?;
                match (min, max) {
                    (Some(min), Some(max)) => write!(f, ": it needs {min} to {max}"),
                    (Some(min), None) => write!(f, ": it needs {min} or later"),
                    (None, Some(max)) => write!(f, ": it needs {max} or earlier"),
                    (None, None) => Ok(()),
                }
            }
            Self::DigestUnsupported { algorithm } => write!(
                f,
                "the digest is of a kind that cannot be checked (hash algorithm {algorithm})"
            ),
            Self::DigestMismatch => {
                f.write_str("the content of the image does not have the digest its header states")
            }
            Self::FileDigestMismatch => {
                f.write_str("the image file does not have the digest that was expected of it")
            }
        }
    }
}

const fn malformed(reason: &'static str) -> ImageFault {
    ImageFault::Malformed { reason }
}

/// The header of a Matter OTA software image file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageHeader {
    /// The vendor the image is for; 0 for any.
    pub vendor_id: VendorId,
    /// The product the image is for; 0 for any.
    pub product_id: ProductId,
    /// The software version of the image, the number that is compared.
    pub software_version: u32,
    /// The software version as it is shown.
    pub software_version_string: String,
    /// The length of the payload in bytes.
    pub payload_size: u64,
    /// The lowest software version the image can be applied on top of.
    pub min_applicable_version: Option<u32>,
    /// The highest software version the image can be applied on top of.
    pub max_applicable_version: Option<u32>,
    /// Where the release notes are.
    pub release_notes_url: Option<String>,
    /// The hash function of [`digest`](Self::digest), by its id in IANA's registry.
    pub digest_algorithm: u8,
    /// The digest of the payload.
    pub digest: Vec<u8>,
    /// Where the payload begins in the file.
    pub payload_offset: u64,
    /// The size of the whole file as the prefix states it.
    pub total_size: u64,
}

impl ImageHeader {
    /// How many bytes from the start of a file hold its prefix and its header, read from the
    /// prefix, of which `start` must hold at least [`IMAGE_PREFIX_LEN`] bytes.
    ///
    /// # Errors
    ///
    /// [`ImageFault::Malformed`] when the bytes do not start as an image file does or state
    /// a header longer than [`MAX_IMAGE_HEADER_LEN`].
    pub fn len_from_prefix(start: &[u8]) -> Result<usize, ImageFault> {
        let prefix = start
            .get(..IMAGE_PREFIX_LEN)
            .ok_or(malformed("shorter than the prefix of an image"))?;
        if le_u32(&prefix[..4]) != FILE_IDENTIFIER {
            return Err(malformed("the file identifier is not that of an image"));
        }
        let header = usize::try_from(le_u32(&prefix[12..16])).unwrap_or(usize::MAX);
        if header > MAX_IMAGE_HEADER_LEN {
            return Err(malformed("the header is longer than any header may be"));
        }
        Ok(IMAGE_PREFIX_LEN + header)
    }

    /// Reads the header from the start of an image file: `start` holds the prefix and the
    /// header ([`len_from_prefix`](Self::len_from_prefix)); what follows them is ignored.
    ///
    /// The fields the specification requires must be there and within its bounds; a field
    /// this crate does not know is skipped.
    ///
    /// # Errors
    ///
    /// [`ImageFault::Malformed`] with what is wrong.
    pub fn parse(start: &[u8]) -> Result<Self, ImageFault> {
        let len = Self::len_from_prefix(start)?;
        let total_size = le_u64(&start[4..12]);
        let header = start
            .get(IMAGE_PREFIX_LEN..len)
            .ok_or(malformed("cut off within the header"))?;
        let fields = Fields::read(header)?;
        let payload_offset = len as u64;
        if payload_offset.checked_add(fields.payload_size) != Some(total_size) {
            return Err(malformed(
                "prefix, header and payload do not add up to the stated size",
            ));
        }
        Ok(Self {
            vendor_id: VendorId::new(fields.vendor_id),
            product_id: ProductId::new(fields.product_id),
            software_version: fields.software_version,
            software_version_string: fields.software_version_string,
            payload_size: fields.payload_size,
            min_applicable_version: fields.min_applicable_version,
            max_applicable_version: fields.max_applicable_version,
            release_notes_url: fields.release_notes_url,
            digest_algorithm: fields.digest_algorithm,
            digest: fields.digest,
            payload_offset,
            total_size,
        })
    }

    /// Reads the header of the image behind `source` and checks that the source is as long
    /// as the header says.
    ///
    /// # Errors
    ///
    /// [`ImageFault::Unreadable`] when the source fails, [`ImageFault::Malformed`] for
    /// bytes that are no image, [`ImageFault::SizeMismatch`] for a source of another size.
    pub async fn read(source: &dyn ImageSource) -> Result<Self, ImageFault> {
        let mut prefix = [0_u8; IMAGE_PREFIX_LEN];
        read_exact_at(source, 0, &mut prefix).await?;
        let len = Self::len_from_prefix(&prefix)?;
        let mut start = alloc::vec![0_u8; len];
        start[..IMAGE_PREFIX_LEN].copy_from_slice(&prefix);
        read_exact_at(
            source,
            IMAGE_PREFIX_LEN as u64,
            &mut start[IMAGE_PREFIX_LEN..],
        )
        .await?;
        let header = Self::parse(&start)?;
        header.check_size(source.size())?;
        Ok(header)
    }

    /// Checks that a file of `actual` bytes is as long as the header says.
    ///
    /// # Errors
    ///
    /// [`ImageFault::SizeMismatch`].
    pub fn check_size(&self, actual: u64) -> Result<(), ImageFault> {
        if self.total_size == actual {
            Ok(())
        } else {
            Err(ImageFault::SizeMismatch {
                stated: self.total_size,
                actual,
            })
        }
    }

    /// Checks that the image is for `device` and can be applied on what it runs: the vendor,
    /// the product, a newer version, and the range of versions the image applies to. A
    /// vendor id or product id of 0 in the header is an image for any.
    ///
    /// # Errors
    ///
    /// The first of [`ImageFault::WrongVendor`], [`ImageFault::WrongProduct`],
    /// [`ImageFault::NotNewer`] and [`ImageFault::NotApplicable`] that applies.
    pub fn applies_to(&self, device: &DeviceFirmware) -> Result<(), ImageFault> {
        if self.vendor_id.raw() != 0 && self.vendor_id != device.vendor_id {
            return Err(ImageFault::WrongVendor {
                image: self.vendor_id,
                device: device.vendor_id,
            });
        }
        if self.product_id.raw() != 0 && self.product_id != device.product_id {
            return Err(ImageFault::WrongProduct {
                image: self.product_id,
                device: device.product_id,
            });
        }
        if self.software_version <= device.software_version {
            return Err(ImageFault::NotNewer {
                image: self.software_version,
                device: device.software_version,
            });
        }
        let runs = device.software_version;
        if self.min_applicable_version.is_some_and(|min| runs < min)
            || self.max_applicable_version.is_some_and(|max| runs > max)
        {
            return Err(ImageFault::NotApplicable {
                device: runs,
                min: self.min_applicable_version,
                max: self.max_applicable_version,
            });
        }
        Ok(())
    }

    /// Checks that the image is version `requested` and for `device`
    /// ([`applies_to`](Self::applies_to)).
    ///
    /// # Errors
    ///
    /// [`ImageFault::WrongVersion`] for an image of another version than the one asked for,
    /// otherwise as [`applies_to`](Self::applies_to). The vendor and the product come first.
    pub fn check(&self, device: &DeviceFirmware, requested: u32) -> Result<(), ImageFault> {
        let fits = self.applies_to(device);
        if let Err(ImageFault::WrongVendor { .. } | ImageFault::WrongProduct { .. }) = fits {
            return fits;
        }
        if self.software_version != requested {
            return Err(ImageFault::WrongVersion {
                image: self.software_version,
                requested,
            });
        }
        fits
    }

    /// The prefix and the header as they stand in a file, for an image somebody builds.
    /// [`payload_offset`](Self::payload_offset) and [`total_size`](Self::total_size) are
    /// not taken from `self` but follow from the encoding and the payload size.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut header = Vec::new();
        header.push(0x15);
        put_unsigned(&mut header, 0, u64::from(self.vendor_id.raw()));
        put_unsigned(&mut header, 1, u64::from(self.product_id.raw()));
        put_unsigned(&mut header, 2, u64::from(self.software_version));
        put_bytes(
            &mut header,
            3,
            0x0C,
            self.software_version_string.as_bytes(),
        );
        put_unsigned(&mut header, 4, self.payload_size);
        if let Some(min) = self.min_applicable_version {
            put_unsigned(&mut header, 5, u64::from(min));
        }
        if let Some(max) = self.max_applicable_version {
            put_unsigned(&mut header, 6, u64::from(max));
        }
        if let Some(url) = &self.release_notes_url {
            put_bytes(&mut header, 7, 0x0C, url.as_bytes());
        }
        put_unsigned(&mut header, 8, u64::from(self.digest_algorithm));
        put_bytes(&mut header, 9, 0x10, &self.digest);
        header.push(0x18);

        let payload_offset = (IMAGE_PREFIX_LEN + header.len()) as u64;
        let total = payload_offset.saturating_add(self.payload_size);
        let mut bytes = Vec::with_capacity(IMAGE_PREFIX_LEN + header.len());
        bytes.extend_from_slice(&FILE_IDENTIFIER.to_le_bytes());
        bytes.extend_from_slice(&total.to_le_bytes());
        bytes.extend_from_slice(
            &u32::try_from(header.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        bytes.extend_from_slice(&header);
        bytes
    }
}

/// Fills `buffer` from `source` at `offset`.
async fn read_exact_at(
    source: &dyn ImageSource,
    offset: u64,
    buffer: &mut [u8],
) -> Result<(), ImageFault> {
    let mut filled = 0;
    while filled < buffer.len() {
        let end = buffer.len().min(filled + MAX_READ_LEN);
        let count = source
            .read_at(
                offset.saturating_add(filled as u64),
                &mut buffer[filled..end],
            )
            .await
            .map_err(|error| ImageFault::Unreadable { reason: error.0 })?;
        if count == 0 {
            return Err(malformed("cut off within the header"));
        }
        // A source that says it read more than it was given room for is not believed.
        filled = filled.saturating_add(count).min(end);
    }
    Ok(())
}

fn le_u32(bytes: &[u8]) -> u32 {
    let mut raw = [0_u8; 4];
    raw.copy_from_slice(&bytes[..4]);
    u32::from_le_bytes(raw)
}

fn le_u64(bytes: &[u8]) -> u64 {
    let mut raw = [0_u8; 8];
    raw.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(raw)
}

/// Writes an unsigned integer with a context tag, in the shortest width that holds it.
fn put_unsigned(out: &mut Vec<u8>, tag: u8, value: u64) {
    let bytes = value.to_le_bytes();
    let (kind, width) = match value {
        0..=0xFF => (0x04, 1),
        0x100..=0xFFFF => (0x05, 2),
        0x1_0000..=0xFFFF_FFFF => (0x06, 4),
        _ => (0x07, 8),
    };
    out.push(0x20 | kind);
    out.push(tag);
    out.extend_from_slice(&bytes[..width]);
}

/// Writes a string of the kind `kind` (UTF-8 or octets, with a length of one octet) with a
/// context tag, in the width its length needs.
fn put_bytes(out: &mut Vec<u8>, tag: u8, kind: u8, value: &[u8]) {
    if let Ok(len) = u8::try_from(value.len()) {
        out.push(0x20 | kind);
        out.push(tag);
        out.push(len);
    } else {
        out.push(0x20 | (kind + 1));
        out.push(tag);
        out.extend_from_slice(&u16::try_from(value.len()).unwrap_or(u16::MAX).to_le_bytes());
    }
    out.extend_from_slice(value);
}

/// The fields of a header.
struct Fields {
    vendor_id: u16,
    product_id: u16,
    software_version: u32,
    software_version_string: String,
    payload_size: u64,
    min_applicable_version: Option<u32>,
    max_applicable_version: Option<u32>,
    release_notes_url: Option<String>,
    digest_algorithm: u8,
    digest: Vec<u8>,
}

/// One element of the header's structure.
enum Element<'a> {
    Unsigned(u64),
    Utf8(&'a [u8]),
    Octets(&'a [u8]),
    /// Anything else, skipped as a whole.
    Other,
}

/// A cursor over TLV.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], ImageFault> {
        let (head, rest) = self
            .bytes
            .split_at_checked(count)
            .ok_or(malformed("a field of the header is cut off"))?;
        self.bytes = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, ImageFault> {
        Ok(self.take(1)?[0])
    }

    /// An integer of `width` octets, least significant first.
    fn integer(&mut self, width: usize) -> Result<u64, ImageFault> {
        let mut raw = [0_u8; 8];
        raw[..width].copy_from_slice(self.take(width)?);
        Ok(u64::from_le_bytes(raw))
    }

    /// The tag of an element with this control octet: the number of a context tag, `None`
    /// for every other kind of tag, which is read past.
    fn tag(&mut self, control: u8) -> Result<Option<u8>, ImageFault> {
        match control >> 5 {
            0 => Ok(None),
            1 => self.byte().map(Some),
            kind => {
                // Common profile, implicit profile and fully qualified tags.
                let width = [0, 0, 2, 4, 2, 4, 6, 8][usize::from(kind)];
                self.take(width)?;
                Ok(None)
            }
        }
    }

    /// The value of an element of this type; a container is read to its end.
    fn value(&mut self, kind: u8, depth: usize) -> Result<Element<'a>, ImageFault> {
        match kind {
            // Signed integers, of which the header has none.
            0x00..=0x03 => {
                self.take(1_usize << kind)?;
                Ok(Element::Other)
            }
            0x04..=0x07 => self
                .integer(1_usize << (kind - 0x04))
                .map(Element::Unsigned),
            // Booleans and null have no value octets.
            0x08 | 0x09 | 0x14 => Ok(Element::Other),
            0x0A => self.take(4).map(|_| Element::Other),
            0x0B => self.take(8).map(|_| Element::Other),
            0x0C..=0x13 => {
                let len = self.integer(1_usize << ((kind - 0x0C) % 4))?;
                let len = usize::try_from(len)
                    .map_err(|_| malformed("a field of the header is cut off"))?;
                let bytes = self.take(len)?;
                Ok(if kind < 0x10 {
                    Element::Utf8(bytes)
                } else {
                    Element::Octets(bytes)
                })
            }
            0x15..=0x17 => {
                if depth >= MAX_SKIP_DEPTH {
                    return Err(malformed("the header is nested too deeply"));
                }
                loop {
                    let control = self.byte()?;
                    if control == 0x18 {
                        return Ok(Element::Other);
                    }
                    self.tag(control)?;
                    self.value(control & 0x1F, depth + 1)?;
                }
            }
            _ => Err(malformed("the header has an element of no known type")),
        }
    }
}

fn narrow<T: TryFrom<u64>>(value: u64) -> Result<T, ImageFault> {
    T::try_from(value).map_err(|_| malformed("a number of the header is out of its range"))
}

fn text(bytes: &[u8], max: usize) -> Result<String, ImageFault> {
    if bytes.is_empty() || bytes.len() > max {
        return Err(malformed(
            "a text of the header has not the length it may have",
        ));
    }
    core::str::from_utf8(bytes)
        .map(String::from)
        .map_err(|_| malformed("a text of the header is not UTF-8"))
}

impl Fields {
    fn read(header: &[u8]) -> Result<Self, ImageFault> {
        let mut reader = Reader { bytes: header };
        if reader.byte()? != 0x15 {
            return Err(malformed("the header is no structure"));
        }
        let mut vendor_id = None;
        let mut product_id = None;
        let mut software_version = None;
        let mut software_version_string = None;
        let mut payload_size = None;
        let mut min_applicable_version = None;
        let mut max_applicable_version = None;
        let mut release_notes_url = None;
        let mut digest_algorithm = None;
        let mut digest = None;
        loop {
            let control = reader.byte()?;
            if control == 0x18 {
                break;
            }
            let tag = reader.tag(control)?;
            let element = reader.value(control & 0x1F, 0)?;
            let wrong = malformed("a field of the header is of the wrong type");
            match (tag, element) {
                (Some(0), Element::Unsigned(value)) => vendor_id = Some(narrow(value)?),
                (Some(1), Element::Unsigned(value)) => product_id = Some(narrow(value)?),
                (Some(2), Element::Unsigned(value)) => software_version = Some(narrow(value)?),
                (Some(3), Element::Utf8(bytes)) => {
                    software_version_string = Some(text(bytes, MAX_VERSION_STRING_LEN)?);
                }
                (Some(4), Element::Unsigned(value)) => payload_size = Some(value),
                (Some(5), Element::Unsigned(value)) => {
                    min_applicable_version = Some(narrow(value)?);
                }
                (Some(6), Element::Unsigned(value)) => {
                    max_applicable_version = Some(narrow(value)?);
                }
                (Some(7), Element::Utf8(bytes)) => {
                    release_notes_url = Some(text(bytes, MAX_RELEASE_NOTES_LEN)?);
                }
                (Some(8), Element::Unsigned(value)) => digest_algorithm = Some(narrow(value)?),
                (Some(9), Element::Octets(bytes)) => {
                    if bytes.len() > MAX_DIGEST_LEN {
                        return Err(malformed("the digest of the header is too long"));
                    }
                    digest = Some(bytes.to_vec());
                }
                (Some(0..=9), _) => return Err(wrong),
                // A field the specification added later, or one of a vendor.
                _ => {}
            }
        }
        let missing = malformed("the header lacks a field it must have");
        Ok(Self {
            vendor_id: vendor_id.ok_or(missing.clone())?,
            product_id: product_id.ok_or(missing.clone())?,
            software_version: software_version.ok_or(missing.clone())?,
            software_version_string: software_version_string.ok_or(missing.clone())?,
            payload_size: payload_size.ok_or(missing.clone())?,
            min_applicable_version,
            max_applicable_version,
            release_notes_url,
            digest_algorithm: digest_algorithm.ok_or(missing.clone())?,
            digest: digest.ok_or(missing)?,
        })
    }
}

#[cfg(feature = "controller")]
/// How long the engine waits for a device during an update.
///
/// A device takes its time: it asks the provider when it sees fit after an announcement, may
/// ask its user first, and restarts to apply. Every wait has a limit, after which the update
/// ends as [`UpdateEnd::NoAnswer`] with the step it was in. When a limit is reached and the
/// device, asked for the state of its update, says that it is still at it, the engine waits
/// once more, [`extensions`](Self::extensions) times at most, and says so
/// ([`ControllerEvent::UpdateDelayed`](crate::ControllerEvent::UpdateDelayed)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateTiming {
    /// How long the device has to ask for the update after it was told about it. The
    /// specification lets a device wait up to ten minutes before it asks.
    pub query: Duration,
    /// How long the device may be silent while it is to fetch the image: before it begins
    /// the download, between two blocks, and before it asks whether it may apply.
    pub transfer: Duration,
    /// How long the device has to be back with the new version after it was told to apply.
    pub apply: Duration,
    /// How often a wait is prolonged for a device that says it is still at it.
    pub extensions: u8,
}

#[cfg(feature = "controller")]
impl Default for UpdateTiming {
    /// 15 minutes for the question, 5 minutes of silence while the image is fetched, 30
    /// minutes to apply, 2 extensions.
    fn default() -> Self {
        Self {
            query: Duration::from_secs(15 * 60),
            transfer: Duration::from_secs(5 * 60),
            apply: Duration::from_secs(30 * 60),
            extensions: 2,
        }
    }
}

#[cfg(feature = "controller")]
/// One update of one node: the image and the version it must be.
#[derive(Clone)]
pub struct UpdateRequest {
    /// The software version the node is to run afterwards. An image of another version is
    /// refused ([`ImageFault::WrongVersion`]).
    pub version: u32,
    /// The image file.
    pub image: Arc<dyn ImageSource>,
    /// The digest of the whole file, when the origin of the file states one: the engine
    /// refuses a file with another one ([`ImageFault::FileDigestMismatch`]).
    pub file_digest: Option<ImageDigest>,
    /// How long the engine waits for the device.
    pub timing: UpdateTiming,
}

#[cfg(feature = "controller")]
impl UpdateRequest {
    /// An update to `version` with `image`, without a digest for the file and with the
    /// default timing.
    #[must_use]
    pub fn new(version: u32, image: Arc<dyn ImageSource>) -> Self {
        Self {
            version,
            image,
            file_digest: None,
            timing: UpdateTiming::default(),
        }
    }
}

#[cfg(feature = "controller")]
impl fmt::Debug for UpdateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateRequest")
            .field("version", &self.version)
            .field("image_size", &self.image.size())
            .field("file_digest", &self.file_digest)
            .field("timing", &self.timing)
            .finish()
    }
}

#[cfg(feature = "controller")]
/// The steps of an update, in the order they are taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum UpdateStep {
    /// The engine reads what the device runs and checks the image against it.
    Checking,
    /// The device is told that the controller's node has an update for it.
    Announcing,
    /// The device was told; it has not asked for the update yet.
    WaitingForQuery,
    /// The device asked and was offered the image; it has not begun to fetch it.
    Offered,
    /// The device fetches the image.
    Transferring,
    /// The device has the image; it has not asked whether it may apply it.
    Transferred,
    /// The device was told to apply the image. From here on the update cannot be cancelled.
    Applying,
}

#[cfg(feature = "controller")]
impl UpdateStep {
    /// Every step, in order.
    pub const ALL: [Self; 7] = [
        Self::Checking,
        Self::Announcing,
        Self::WaitingForQuery,
        Self::Offered,
        Self::Transferring,
        Self::Transferred,
        Self::Applying,
    ];

    /// A short, stable name of the step, for interfaces and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Announcing => "announcing",
            Self::WaitingForQuery => "waiting-for-query",
            Self::Offered => "offered",
            Self::Transferring => "transferring",
            Self::Transferred => "transferred",
            Self::Applying => "applying",
        }
    }

    /// The step with this name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.name() == name)
    }
}

#[cfg(feature = "controller")]
impl fmt::Display for UpdateStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a device says about an update of its own: the `UpdateState` attribute of its OTA
/// Software Update Requestor cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestorState {
    /// The device does not know.
    Unknown,
    /// The device is not updating.
    Idle,
    /// The device asks a provider.
    Querying,
    /// The device waits before it asks a provider again.
    DelayedOnQuery,
    /// The device fetches an image.
    Downloading,
    /// The device applies an image.
    Applying,
    /// The device waits before it applies an image.
    DelayedOnApply,
    /// The device goes back to the version it ran.
    RollingBack,
    /// The device waits for its user to agree.
    DelayedOnUserConsent,
    /// A value this crate does not know.
    Other(u8),
}

impl RequestorState {
    /// The state with this value of the attribute.
    #[must_use]
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Unknown,
            1 => Self::Idle,
            2 => Self::Querying,
            3 => Self::DelayedOnQuery,
            4 => Self::Downloading,
            5 => Self::Applying,
            6 => Self::DelayedOnApply,
            7 => Self::RollingBack,
            8 => Self::DelayedOnUserConsent,
            other => Self::Other(other),
        }
    }

    /// Whether the device is in the middle of an update.
    #[must_use]
    pub const fn is_at_work(self) -> bool {
        !matches!(self, Self::Unknown | Self::Idle | Self::Other(_))
    }

    /// A short, stable name of the state, for interfaces and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Idle => "idle",
            Self::Querying => "querying",
            Self::DelayedOnQuery => "delayed-on-query",
            Self::Downloading => "downloading",
            Self::Applying => "applying",
            Self::DelayedOnApply => "delayed-on-apply",
            Self::RollingBack => "rolling-back",
            Self::DelayedOnUserConsent => "delayed-on-user-consent",
            Self::Other(_) => "other",
        }
    }
}

impl fmt::Display for RequestorState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(feature = "controller")]
/// How an update ended.
///
/// Only [`Updated`](Self::Updated) is a success. After every other end the same update can be
/// asked for again; whether that is sensible follows from the end.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateEnd {
    /// The device runs the version that was asked for: it said so itself, or it was asked.
    Updated {
        /// The software version the device runs.
        version: u32,
    },
    /// The image did not pass the checks; the device was not told about anything.
    ImageRefused(ImageFault),
    /// The device has no OTA Software Update Requestor cluster: it takes no updates over
    /// Matter.
    NoRequestor,
    /// The device says it cannot be updated at the moment (its `UpdatePossible` is false),
    /// for example because its battery is low.
    NotPossible,
    /// The device is in the middle of an update of its own, or answered the announcement
    /// with "busy".
    DeviceBusy {
        /// What the device said about its update.
        state: RequestorState,
    },
    /// The device refused the announcement.
    DeviceRefused {
        /// The status it answered with.
        status: PeerStatus,
    },
    /// The device did not go on in time: it was not reached, did not ask, did not fetch the
    /// image, did not ask whether it may apply, or did not come back.
    NoAnswer {
        /// The step the update was in.
        step: UpdateStep,
    },
    /// The transfer of the image broke off: the device stopped fetching, or ended the
    /// transfer itself.
    TransferBroken {
        /// How many bytes of the file the device had been sent.
        sent: u64,
        /// The size of the file.
        size: u64,
    },
    /// The image could not be read any more while it was transferred.
    SourceFailed {
        /// How many bytes of the file the device had been sent.
        sent: u64,
        /// What the source said.
        reason: String,
    },
    /// The device was told to apply the image and is back, or still there, with another
    /// version than the one asked for: it did not apply the image, or went back.
    NotApplied {
        /// The software version the device runs.
        version: u32,
    },
    /// The product cancelled the update.
    Cancelled,
    /// The controller stopped or lost its fabric while the update was in progress.
    Interrupted,
}

#[cfg(feature = "controller")]
impl UpdateEnd {
    /// Whether the device runs the version that was asked for.
    #[must_use]
    pub const fn is_updated(&self) -> bool {
        matches!(self, Self::Updated { .. })
    }

    /// A short, stable name of the end, for interfaces and logs.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Updated { .. } => "updated",
            Self::ImageRefused(_) => "image-refused",
            Self::NoRequestor => "no-requestor",
            Self::NotPossible => "not-possible",
            Self::DeviceBusy { .. } => "device-busy",
            Self::DeviceRefused { .. } => "device-refused",
            Self::NoAnswer { .. } => "no-answer",
            Self::TransferBroken { .. } => "transfer-broken",
            Self::SourceFailed { .. } => "source-failed",
            Self::NotApplied { .. } => "not-applied",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[cfg(feature = "controller")]
impl fmt::Display for UpdateEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Updated { version } => write!(f, "the device runs version {version}"),
            Self::ImageRefused(fault) => write!(f, "nothing was offered: {fault}"),
            Self::NoRequestor => f.write_str("the device takes no updates over Matter"),
            Self::NotPossible => f.write_str("the device says it cannot be updated right now"),
            Self::DeviceBusy { state } => {
                write!(f, "the device is busy with an update of its own ({state})")
            }
            Self::DeviceRefused { status } => {
                write!(f, "the device refused the announcement: {status}")
            }
            Self::NoAnswer { step } => {
                write!(f, "the device did not go on in time while {step}")
            }
            Self::TransferBroken { sent, size } => {
                write!(f, "the transfer broke off after {sent} of {size} bytes")
            }
            Self::SourceFailed { sent, reason } => write!(
                f,
                "the image could not be read any more after {sent} bytes: {reason}"
            ),
            Self::NotApplied { version } => write!(
                f,
                "the device did not apply the image: it runs version {version}"
            ),
            Self::Cancelled => f.write_str("the update was cancelled"),
            Self::Interrupted => f.write_str("the controller stopped during the update"),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::{
        DeviceFirmware, DigestAlgorithm, IMAGE_PREFIX_LEN, ImageFault, ImageHeader, ImageSource,
        RequestorState, UpdateEnd, UpdateStep,
    };
    use crate::id::{ProductId, VendorId};

    /// The prefix and header `ota_image_tool.py` of the Matter SDK writes for
    /// `create -v 0xFFF1 -p 0x8000 -vn 2 -vs "2.0" -da sha256` over a payload of 33 bytes:
    /// the reference vector the SDK's own readers are tested with.
    const MINIMAL: &[u8] = &[
        0x1e, 0xf1, 0xee, 0x1b, 0x6d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x00,
        0x00, 0x15, 0x25, 0x00, 0xf1, 0xff, 0x25, 0x01, 0x00, 0x80, 0x24, 0x02, 0x02, 0x2c, 0x03,
        0x03, 0x32, 0x2e, 0x30, 0x24, 0x04, 0x21, 0x24, 0x08, 0x01, 0x30, 0x09, 0x20, 0xc1, 0x21,
        0x9a, 0x04, 0x0e, 0xa3, 0x65, 0x31, 0x53, 0xb6, 0x21, 0xca, 0xda, 0x63, 0x58, 0xdf, 0xb4,
        0x9a, 0x8c, 0xbd, 0xb8, 0x07, 0xe4, 0xd7, 0x62, 0xd2, 0x26, 0x2c, 0x6e, 0xe8, 0x07, 0x91,
        0x18,
    ];

    /// The same with every optional field: `-vn 0x10203 -vs "1.2.3-rc1" -mi 1 -ma 0x10202
    /// -rn "https://example.com/notes"`.
    const FULL: &[u8] = &[
        0x1e, 0xf1, 0xee, 0x1b, 0x9b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6a, 0x00, 0x00,
        0x00, 0x15, 0x25, 0x00, 0xf1, 0xff, 0x25, 0x01, 0x00, 0x80, 0x26, 0x02, 0x03, 0x02, 0x01,
        0x00, 0x2c, 0x03, 0x09, 0x31, 0x2e, 0x32, 0x2e, 0x33, 0x2d, 0x72, 0x63, 0x31, 0x24, 0x04,
        0x21, 0x24, 0x05, 0x01, 0x26, 0x06, 0x02, 0x02, 0x01, 0x00, 0x2c, 0x07, 0x19, 0x68, 0x74,
        0x74, 0x70, 0x73, 0x3a, 0x2f, 0x2f, 0x65, 0x78, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x2e, 0x63,
        0x6f, 0x6d, 0x2f, 0x6e, 0x6f, 0x74, 0x65, 0x73, 0x24, 0x08, 0x01, 0x30, 0x09, 0x20, 0xc1,
        0x21, 0x9a, 0x04, 0x0e, 0xa3, 0x65, 0x31, 0x53, 0xb6, 0x21, 0xca, 0xda, 0x63, 0x58, 0xdf,
        0xb4, 0x9a, 0x8c, 0xbd, 0xb8, 0x07, 0xe4, 0xd7, 0x62, 0xd2, 0x26, 0x2c, 0x6e, 0xe8, 0x07,
        0x91, 0x18,
    ];

    fn header(version: u32) -> ImageHeader {
        ImageHeader {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8000),
            software_version: version,
            software_version_string: String::from("2.0"),
            payload_size: 33,
            min_applicable_version: None,
            max_applicable_version: None,
            release_notes_url: None,
            digest_algorithm: 1,
            digest: MINIMAL[43..75].to_vec(),
            payload_offset: 76,
            total_size: 109,
        }
    }

    /// The output of a future that is ready when it is polled, as those of a source in
    /// memory are.
    fn now<F: core::future::Future>(future: F) -> F::Output {
        let mut future = core::pin::pin!(future);
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        match future.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(output) => output,
            core::task::Poll::Pending => panic!("a source in memory is ready at once"),
        }
    }

    fn device(version: u32) -> DeviceFirmware {
        DeviceFirmware {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8000),
            software_version: version,
        }
    }

    fn reason(result: Result<ImageHeader, ImageFault>) -> &'static str {
        match result {
            Err(ImageFault::Malformed { reason }) => reason,
            other => panic!("expected a malformed image, got {other:?}"),
        }
    }

    #[test]
    fn the_reference_headers_of_the_sdk_are_read() {
        assert_eq!(ImageHeader::parse(MINIMAL), Ok(header(2)));
        let full = ImageHeader::parse(FULL).expect("the full header");
        assert_eq!(full.software_version, 0x0001_0203);
        assert_eq!(full.software_version_string, "1.2.3-rc1");
        assert_eq!(full.min_applicable_version, Some(1));
        assert_eq!(full.max_applicable_version, Some(0x0001_0202));
        assert_eq!(
            full.release_notes_url.as_deref(),
            Some("https://example.com/notes")
        );
        assert_eq!((full.payload_offset, full.total_size), (122, 155));
    }

    #[test]
    fn a_header_is_written_as_the_sdk_writes_it() {
        assert_eq!(header(2).to_bytes(), MINIMAL);
        let full = ImageHeader::parse(FULL).expect("the full header");
        assert_eq!(full.to_bytes(), FULL);
    }

    #[test]
    fn what_follows_the_header_is_not_looked_at() {
        let mut file = MINIMAL.to_vec();
        file.extend_from_slice(&[0xFF; 33]);
        assert_eq!(ImageHeader::parse(&file), Ok(header(2)));
    }

    #[test]
    fn bytes_that_are_no_image_are_named() {
        assert_eq!(
            reason(ImageHeader::parse(&[])),
            "shorter than the prefix of an image"
        );
        let mut other = MINIMAL.to_vec();
        other[0] = 0;
        assert_eq!(
            reason(ImageHeader::parse(&other)),
            "the file identifier is not that of an image"
        );
        assert_eq!(
            reason(ImageHeader::parse(&MINIMAL[..40])),
            "cut off within the header"
        );
        let mut long = MINIMAL.to_vec();
        long[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            reason(ImageHeader::parse(&long)),
            "the header is longer than any header may be"
        );
        let mut size = MINIMAL.to_vec();
        size[4] += 1;
        assert_eq!(
            reason(ImageHeader::parse(&size)),
            "prefix, header and payload do not add up to the stated size"
        );
    }

    /// A header with `fields` between the brackets of its structure, and a prefix that fits.
    fn with_fields(fields: &[u8], payload: u64) -> Vec<u8> {
        let mut header = vec![0x15];
        header.extend_from_slice(fields);
        header.push(0x18);
        let total = (IMAGE_PREFIX_LEN + header.len()) as u64 + payload;
        let mut bytes = MINIMAL[..4].to_vec();
        bytes.extend_from_slice(&total.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(header.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(&header);
        bytes
    }

    /// The fields of [`MINIMAL`].
    fn minimal_fields() -> Vec<u8> {
        MINIMAL[17..MINIMAL.len() - 1].to_vec()
    }

    #[test]
    fn fields_nobody_knows_are_skipped() {
        let mut fields = minimal_fields();
        // A context tag the specification does not define, a structure with a list in it,
        // a signed integer, a boolean, a float and a fully qualified tag.
        fields.extend_from_slice(&[0x24, 0x0A, 0x07]);
        fields.extend_from_slice(&[0x35, 0x0B, 0x37, 0x01, 0x24, 0x00, 0x01, 0x18, 0x18]);
        fields.extend_from_slice(&[0x21, 0x0C, 0xFF, 0xFF]);
        fields.extend_from_slice(&[0x29, 0x0D]);
        fields.extend_from_slice(&[0x2A, 0x0E, 0, 0, 0, 0]);
        fields.extend_from_slice(&[0xC4, 1, 2, 3, 4, 5, 6, 0x09]);
        assert_eq!(
            ImageHeader::parse(&with_fields(&fields, 33)).map(|header| header.software_version),
            Ok(2)
        );
    }

    #[test]
    fn a_header_without_a_field_it_must_have_is_refused() {
        // Without the digest, the last field.
        let fields = minimal_fields();
        let cut = &fields[..fields.len() - 35];
        assert_eq!(
            reason(ImageHeader::parse(&with_fields(cut, 33))),
            "the header lacks a field it must have"
        );
    }

    #[test]
    fn fields_of_the_wrong_type_or_out_of_range_are_refused() {
        // The vendor id as a string.
        let mut fields = vec![0x2C, 0x00, 0x01, b'x'];
        fields.extend_from_slice(&minimal_fields()[4..]);
        assert_eq!(
            reason(ImageHeader::parse(&with_fields(&fields, 33))),
            "a field of the header is of the wrong type"
        );
        // The vendor id as a number of four octets that does not fit two.
        let mut fields = vec![0x26, 0x00, 0, 0, 1, 0];
        fields.extend_from_slice(&minimal_fields()[4..]);
        assert_eq!(
            reason(ImageHeader::parse(&with_fields(&fields, 33))),
            "a number of the header is out of its range"
        );
        // An empty version string.
        let mut empty = header(2);
        empty.software_version_string = String::new();
        assert_eq!(
            reason(ImageHeader::parse(&empty.to_bytes())),
            "a text of the header has not the length it may have"
        );
        // A structure that never ends, nested deeper than anything is followed.
        let nested = [0x35_u8, 0x0A].repeat(20);
        let mut fields = minimal_fields();
        fields.extend_from_slice(&nested);
        assert_eq!(
            reason(ImageHeader::parse(&with_fields(&fields, 33))),
            "the header is nested too deeply"
        );
    }

    #[test]
    fn an_image_is_checked_against_the_device_and_the_version_asked_for() {
        let image = header(5);
        assert_eq!(image.check(&device(4), 5), Ok(()));
        assert_eq!(
            image.check(&device(4), 6),
            Err(ImageFault::WrongVersion {
                image: 5,
                requested: 6
            })
        );
        assert_eq!(
            image.check(&device(5), 5),
            Err(ImageFault::NotNewer {
                image: 5,
                device: 5
            })
        );
        let other_vendor = DeviceFirmware {
            vendor_id: VendorId::new(0xFFF2),
            ..device(4)
        };
        assert_eq!(
            // The vendor comes before the version, whatever was asked for.
            image.check(&other_vendor, 6),
            Err(ImageFault::WrongVendor {
                image: VendorId::new(0xFFF1),
                device: VendorId::new(0xFFF2)
            })
        );
        let other_product = DeviceFirmware {
            product_id: ProductId::new(0x8001),
            ..device(4)
        };
        assert_eq!(
            image.check(&other_product, 5),
            Err(ImageFault::WrongProduct {
                image: ProductId::new(0x8000),
                device: ProductId::new(0x8001)
            })
        );
        let ranged = ImageHeader {
            min_applicable_version: Some(3),
            max_applicable_version: Some(4),
            ..header(5)
        };
        assert_eq!(ranged.check(&device(3), 5), Ok(()));
        assert_eq!(ranged.check(&device(4), 5), Ok(()));
        assert_eq!(
            ranged.check(&device(2), 5),
            Err(ImageFault::NotApplicable {
                device: 2,
                min: Some(3),
                max: Some(4)
            })
        );
    }

    #[test]
    fn an_image_for_any_vendor_and_product_fits_every_device() {
        let any = ImageHeader {
            vendor_id: VendorId::new(0),
            product_id: ProductId::new(0),
            ..header(5)
        };
        let other = DeviceFirmware {
            vendor_id: VendorId::new(0x1234),
            product_id: ProductId::new(7),
            software_version: 1,
        };
        assert_eq!(any.applies_to(&other), Ok(()));
    }

    #[test]
    fn the_size_of_the_file_must_be_the_stated_one() {
        let image = header(2);
        assert_eq!(image.check_size(109), Ok(()));
        assert_eq!(
            image.check_size(108),
            Err(ImageFault::SizeMismatch {
                stated: 109,
                actual: 108
            })
        );
    }

    #[test]
    fn a_header_is_read_from_a_source_in_pieces() {
        let mut file = MINIMAL.to_vec();
        file.extend_from_slice(&[7; 33]);
        let read = now(ImageHeader::read(&file));
        assert_eq!(read, Ok(header(2)));
        // A file that is cut off within its payload is not as long as it says.
        file.pop();
        assert_eq!(
            now(ImageHeader::read(&file)),
            Err(ImageFault::SizeMismatch {
                stated: 109,
                actual: 108
            })
        );
        assert_eq!(
            reason(now(ImageHeader::read(&MINIMAL[..30].to_vec()))),
            "cut off within the header"
        );
    }

    #[test]
    fn a_source_in_memory_reads_what_is_there() {
        let bytes: Vec<u8> = (0..10).collect();
        let mut buffer = [0_u8; 4];
        let read = |offset, buffer: &mut [u8]| now(bytes.read_at(offset, buffer)).expect("memory");
        assert_eq!(bytes.size(), 10);
        assert_eq!(read(8, &mut buffer), 2);
        assert_eq!(buffer[..2], [8, 9]);
        assert_eq!(read(10, &mut buffer), 0);
        assert_eq!(read(u64::MAX, &mut buffer), 0);
    }

    #[test]
    fn names_are_stable_and_unique() {
        let steps: Vec<&str> = UpdateStep::ALL.iter().map(|step| step.name()).collect();
        assert_eq!(
            steps,
            [
                "checking",
                "announcing",
                "waiting-for-query",
                "offered",
                "transferring",
                "transferred",
                "applying"
            ]
        );
        for step in UpdateStep::ALL {
            assert_eq!(UpdateStep::from_name(step.name()), Some(step));
            assert_eq!(step.to_string(), step.name());
        }
        assert!(UpdateStep::ALL.is_sorted());
        assert_eq!(UpdateStep::from_name("nothing"), None);
        assert_eq!(UpdateEnd::Updated { version: 2 }.name(), "updated");
        assert!(UpdateEnd::Updated { version: 2 }.is_updated());
        assert!(!UpdateEnd::Cancelled.is_updated());
        assert_eq!(
            UpdateEnd::ImageRefused(ImageFault::DigestMismatch).to_string(),
            "nothing was offered: the content of the image does not have the digest its header \
             states"
        );
        assert_eq!(ImageFault::DigestMismatch.name(), "digest-mismatch");
    }

    #[test]
    fn the_state_of_a_device_is_read_from_its_number() {
        assert_eq!(RequestorState::from_raw(1), RequestorState::Idle);
        assert_eq!(
            RequestorState::from_raw(8),
            RequestorState::DelayedOnUserConsent
        );
        assert_eq!(RequestorState::from_raw(99), RequestorState::Other(99));
        assert!(RequestorState::Downloading.is_at_work());
        assert!(RequestorState::DelayedOnUserConsent.is_at_work());
        assert!(!RequestorState::Idle.is_at_work());
        assert!(!RequestorState::Unknown.is_at_work());
        assert!(!RequestorState::Other(99).is_at_work());
    }

    #[test]
    fn the_hash_function_is_known_by_its_number() {
        assert_eq!(DigestAlgorithm::from_iana(1), Some(DigestAlgorithm::Sha256));
        assert_eq!(DigestAlgorithm::from_iana(8), None);
        assert_eq!(DigestAlgorithm::Sha256.iana(), 1);
        assert_eq!(DigestAlgorithm::Sha256.digest_len(), 32);
    }

    proptest! {
        /// Whatever the bytes are, reading them as a header ends with a header or a fault.
        #[test]
        fn any_bytes_are_a_header_or_a_fault(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = ImageHeader::parse(&bytes);
        }

        /// The same behind the prefix of an image, so that the fields are reached.
        #[test]
        fn any_fields_are_a_header_or_a_fault(fields in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = ImageHeader::parse(&with_fields(&fields, 0));
        }

        /// A header that is written is read back as it was.
        #[test]
        fn a_written_header_is_read_back(
            vendor in any::<u16>(),
            product in any::<u16>(),
            version in any::<u32>(),
            text in "[a-zA-Z0-9.+-]{1,64}",
            payload in any::<u32>(),
            min in proptest::option::of(any::<u32>()),
            max in proptest::option::of(any::<u32>()),
            notes in proptest::option::of("[a-z:/.]{1,256}"),
            digest in proptest::collection::vec(any::<u8>(), 0..=64),
        ) {
            let written = ImageHeader {
                vendor_id: VendorId::new(vendor),
                product_id: ProductId::new(product),
                software_version: version,
                software_version_string: text,
                payload_size: u64::from(payload),
                min_applicable_version: min,
                max_applicable_version: max,
                release_notes_url: notes,
                digest_algorithm: 1,
                digest,
                payload_offset: 0,
                total_size: 0,
            };
            let bytes = written.to_bytes();
            let read = ImageHeader::parse(&bytes).expect("a written header");
            prop_assert_eq!(read.payload_offset, bytes.len() as u64);
            prop_assert_eq!(read.total_size, bytes.len() as u64 + u64::from(payload));
            prop_assert_eq!(
                ImageHeader { payload_offset: 0, total_size: 0, ..read },
                written
            );
        }
    }
}
