//! Update images for tests: files as a vendor would publish them, built here.
//!
//! [`TestImage`] builds a small image file in memory, right or wrong in the way a test asks
//! for. [`PatternImage`] is a source of any size that holds nothing: its payload is computed
//! where it is read, so a test can show that a large image is not kept in memory, and it
//! counts how it was read. [`SharedSink`] is where a test has a node put the image it
//! fetches.

use std::string::String;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use sha2::{Digest as _, Sha256};

use crate::engine::BoxFuture;
use crate::id::{ProductId, VendorId};
use crate::self_update::{ImageSink, ImageWriteError};
use crate::update::{DigestAlgorithm, ImageHeader, ImageReadError, ImageSource};

/// The SHA-256 digest of `bytes`: what the fake engine and the test images compute digests
/// with. Product code has its digests from the engine.
#[must_use]
pub fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

/// A running SHA-256, for content that comes in pieces.
#[derive(Default)]
pub(crate) struct RunningSha256(Sha256);

impl RunningSha256 {
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.0.finalize().to_vec()
    }
}

/// An image file for a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestImage {
    /// The vendor the image is for.
    pub vendor_id: VendorId,
    /// The product the image is for.
    pub product_id: ProductId,
    /// The software version of the image.
    pub version: u32,
    /// The lowest version the image applies to.
    pub min_applicable_version: Option<u32>,
    /// The highest version the image applies to.
    pub max_applicable_version: Option<u32>,
    /// The payload.
    pub payload: Vec<u8>,
}

impl TestImage {
    /// An image of `version` for a product, with a payload of 5000 bytes: more than one
    /// block of a transfer.
    #[must_use]
    pub fn new(vendor_id: VendorId, product_id: ProductId, version: u32) -> Self {
        Self {
            vendor_id,
            product_id,
            version,
            min_applicable_version: None,
            max_applicable_version: None,
            payload: (0..5000_u32).map(pattern).collect(),
        }
    }

    /// The same image with `payload`.
    #[must_use]
    pub fn with_payload(mut self, payload: Vec<u8>) -> Self {
        self.payload = payload;
        self
    }

    /// The same image, to be applied on the versions from `min` to `max` only.
    #[must_use]
    pub fn applicable_to(mut self, min: Option<u32>, max: Option<u32>) -> Self {
        self.min_applicable_version = min;
        self.max_applicable_version = max;
        self
    }

    /// The header of the image, with the digest of its payload.
    #[must_use]
    pub fn header(&self) -> ImageHeader {
        ImageHeader {
            vendor_id: self.vendor_id,
            product_id: self.product_id,
            software_version: self.version,
            software_version_string: format!("{}.0", self.version),
            payload_size: self.payload.len() as u64,
            min_applicable_version: self.min_applicable_version,
            max_applicable_version: self.max_applicable_version,
            release_notes_url: None,
            digest_algorithm: DigestAlgorithm::Sha256.iana(),
            digest: sha256(&self.payload),
            payload_offset: 0,
            total_size: 0,
        }
    }

    /// The image file.
    #[must_use]
    pub fn build(&self) -> Vec<u8> {
        let mut file = self.header().to_bytes();
        file.extend_from_slice(&self.payload);
        file
    }

    /// The image file with one bit of its payload flipped after the digest was computed: a
    /// file that was damaged on its way.
    ///
    /// # Panics
    ///
    /// When the image has no payload.
    #[must_use]
    pub fn build_damaged(&self) -> Vec<u8> {
        let mut file = self.build();
        let last = file.last_mut().expect("an image with a payload");
        *last ^= 1;
        file
    }

    /// The image file with a header that names `algorithm` for a digest of `len` bytes.
    #[must_use]
    pub fn build_with_digest_of(&self, algorithm: u8, len: usize) -> Vec<u8> {
        let mut header = self.header();
        header.digest_algorithm = algorithm;
        header.digest = vec![0xA5; len];
        let mut file = header.to_bytes();
        file.extend_from_slice(&self.payload);
        file
    }
}

/// The byte at `index` of a pattern that does not repeat within a block.
#[allow(clippy::cast_possible_truncation)]
const fn pattern(index: u32) -> u8 {
    (index.wrapping_mul(31) ^ (index >> 8) ^ (index >> 16)) as u8
}

/// An image of any size that holds no payload: every byte of it is computed where it is
/// read. It counts the reads, so a test can show how an engine read it.
#[derive(Debug)]
pub struct PatternImage {
    start: Vec<u8>,
    size: u64,
    reads: AtomicU64,
    longest_read: AtomicUsize,
    highest_offset: AtomicU64,
}

impl PatternImage {
    /// An image of `version` for a product with a payload of `payload_size` bytes. The
    /// payload is computed once here, piece by piece, for its digest.
    #[must_use]
    pub fn new(
        vendor_id: VendorId,
        product_id: ProductId,
        version: u32,
        payload_size: u64,
    ) -> Self {
        let mut hash = RunningSha256::default();
        let mut piece = [0_u8; 4096];
        let mut done = 0_u64;
        while done < payload_size {
            let count = usize::try_from(payload_size - done)
                .unwrap_or(usize::MAX)
                .min(piece.len());
            fill(&mut piece[..count], done);
            hash.update(&piece[..count]);
            done += count as u64;
        }
        let header = ImageHeader {
            vendor_id,
            product_id,
            software_version: version,
            software_version_string: format!("{version}.0"),
            payload_size,
            min_applicable_version: None,
            max_applicable_version: None,
            release_notes_url: None,
            digest_algorithm: DigestAlgorithm::Sha256.iana(),
            digest: hash.finish(),
            payload_offset: 0,
            total_size: 0,
        };
        let start = header.to_bytes();
        let size = start.len() as u64 + payload_size;
        Self {
            start,
            size,
            reads: AtomicU64::new(0),
            longest_read: AtomicUsize::new(0),
            highest_offset: AtomicU64::new(0),
        }
    }

    /// How many times the image was read.
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// The most bytes one read asked for.
    #[must_use]
    pub fn longest_read(&self) -> usize {
        self.longest_read.load(Ordering::Relaxed)
    }

    /// The end of the read that reached furthest into the file.
    #[must_use]
    pub fn highest_offset(&self) -> u64 {
        self.highest_offset.load(Ordering::Relaxed)
    }
}

/// Fills `buffer` with the payload from its byte `offset` on.
#[allow(clippy::cast_possible_truncation)]
fn fill(buffer: &mut [u8], offset: u64) {
    for (index, byte) in buffer.iter_mut().enumerate() {
        *byte = pattern((offset + index as u64) as u32);
    }
}

impl ImageSource for PatternImage {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at<'a>(
        &'a self,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.longest_read.fetch_max(buffer.len(), Ordering::Relaxed);
        let count = usize::try_from(self.size.saturating_sub(offset))
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let header = self.start.len() as u64;
        for (index, byte) in buffer[..count].iter_mut().enumerate() {
            let at = offset + index as u64;
            *byte = match usize::try_from(at).ok().and_then(|at| self.start.get(at)) {
                Some(byte) => *byte,
                None => {
                    let mut one = [0_u8];
                    fill(&mut one, at - header);
                    one[0]
                }
            };
        }
        self.highest_offset
            .fetch_max(offset + count as u64, Ordering::Relaxed);
        Box::pin(async move { Ok(count) })
    }
}

#[cfg(test)]
mod tests {
    use super::{PatternImage, TestImage, sha256};
    use crate::id::{ProductId, VendorId};
    use crate::testing::block_on;
    use crate::update::{ImageHeader, ImageSource};

    const VENDOR: VendorId = VendorId::new(0xFFF1);
    const PRODUCT: ProductId = ProductId::new(0x8001);

    #[test]
    fn sha256_is_the_one_everybody_computes() {
        // The digest of the empty input, from the standard.
        assert_eq!(
            sha256(b"")[..4],
            [0xe3, 0xb0, 0xc4, 0x42],
            "SHA-256 of nothing"
        );
    }

    #[test]
    fn a_test_image_is_an_image_with_the_digest_of_its_payload() {
        let image = TestImage::new(VENDOR, PRODUCT, 2);
        let file = image.build();
        let header = block_on(ImageHeader::read(&file)).expect("a header");
        assert_eq!(header.software_version, 2);
        assert_eq!(header.payload_size, 5000);
        let payload = &file[usize::try_from(header.payload_offset).unwrap()..];
        assert_eq!(header.digest, sha256(payload));
        assert_ne!(image.build_damaged(), file);
    }

    #[test]
    fn a_pattern_image_reads_the_same_bytes_however_it_is_read() {
        let image = PatternImage::new(VENDOR, PRODUCT, 3, 10_000);
        let header = block_on(ImageHeader::read(&image)).expect("a header");
        let mut whole = vec![0_u8; usize::try_from(image.size()).unwrap()];
        let mut filled = 0;
        while filled < whole.len() {
            let end = whole.len().min(filled + 777);
            filled += block_on(image.read_at(filled as u64, &mut whole[filled..end])).unwrap();
        }
        assert_eq!(block_on(image.read_at(image.size(), &mut [0; 8])), Ok(0));
        let payload = &whole[usize::try_from(header.payload_offset).unwrap()..];
        assert_eq!(header.digest, sha256(payload));
        assert_eq!(image.longest_read(), 777);
        assert_eq!(image.highest_offset(), image.size());
        assert!(image.reads() > 10);
    }
}

/// A sink that keeps what it is given where a test can look at it, and fails on request.
#[derive(Debug, Clone, Default)]
pub struct SharedSink {
    inner: Arc<Mutex<SinkInner>>,
}

#[derive(Debug, Default)]
struct SinkInner {
    bytes: Vec<u8>,
    fails_after: Option<usize>,
}

impl SharedSink {
    /// An empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A sink that takes `bytes` bytes and fails on the piece that would bring more.
    #[must_use]
    pub fn failing_after(bytes: usize) -> Self {
        let sink = Self::default();
        sink.lock().fails_after = Some(bytes);
        sink
    }

    fn lock(&self) -> MutexGuard<'_, SinkInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the sink was given so far.
    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        self.lock().bytes.clone()
    }
}

impl ImageSink for SharedSink {
    fn write<'a>(&'a mut self, piece: &'a [u8]) -> BoxFuture<'a, Result<(), ImageWriteError>> {
        let mut inner = self.lock();
        let result = if inner
            .fails_after
            .is_some_and(|limit| inner.bytes.len() + piece.len() > limit)
        {
            Err(ImageWriteError(String::from(
                "no space left in the sink of the test",
            )))
        } else {
            inner.bytes.extend_from_slice(piece);
            Ok(())
        };
        Box::pin(core::future::ready(result))
    }
}
