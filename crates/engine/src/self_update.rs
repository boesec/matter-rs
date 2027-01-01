//! A node that takes updates of its own software over Matter: what the engine does for it and
//! what stays with the product.
//!
//! A Matter node does not get an update pushed. An administrator tells it which node of its
//! fabric provides updates, for good (the default provider of that fabric) or for once (an
//! announcement); the node asks that provider whether there is something newer, fetches the
//! image from it, asks once more before it applies it, and tells the provider afterwards that
//! it runs the new version. The engine holds these conversations and serves the cluster
//! administrators look at (OTA Software Update Requestor, on the root endpoint). It decides
//! nothing: when a provider is asked, whether an offer is taken, what is done with the image
//! and when the node restarts are the product's business, and the product is what makes the
//! calls of [`SelfUpdate`].
//!
//! # What an engine that updates its node guarantees
//!
//! - **Off unless asked for.** A node whose engine was not told to take updates is in every
//!   respect the node it was before engines knew of them: its root endpoint lists neither the
//!   cluster nor the device type, a client that asks for the cluster is told that there is
//!   none, nothing of it is kept in the storage, and [`Running::self_update`] is `None`. How
//!   an engine is told is the engine's own (a setting of the engine, like its radio). A node
//!   that was told is an OTA Requestor beside what it is anyway, and its clients are told
//!   that the node changed when that differs from its last start.
//! - **Providers belong to their fabric.** Every fabric has at most one default provider,
//!   which its administrators write; [`SelfUpdate::providers`] lists them. They are kept
//!   across restarts and go with their fabric. [`Event::UpdateProvidersChanged`] says that
//!   the list is another one. A provider that announces itself is an event
//!   ([`Event::UpdateProviderAnnounced`]) and kept nowhere.
//! - **One conversation at a time.** The calls of [`SelfUpdate`] are taken in the order they
//!   are made and one after the other. A call whose future is dropped is abandoned: nothing
//!   more is asked or fetched for it. The calls are answered once the node answers its
//!   clients ([`Running::endpoints_ready`]).
//! - **An answer has a name, and so has none.** What a provider says is a
//!   [`ProviderAnswer`] or an [`ApplyAnswer`]; an answer that is none (no access, a status,
//!   an offer without what an offer needs) is [`ProviderAnswer::Refused`]. A provider that
//!   cannot be reached is [`Error::ProviderUnreachable`], one of a fabric the node is not
//!   on [`Error::UnknownFabric`].
//! - **The image is checked as it arrives.** [`SelfUpdate::fetch`] hands the image to the
//!   product's [`ImageSink`] piece by piece and keeps none of it. Before the first piece is
//!   handed over, the start of the file has been read as a Matter OTA image and checked
//!   against the node and the offer; when the last piece has been handed over, the digest of
//!   the payload has been compared with the one its header states ([`ImageCheck`] lists the
//!   checks). An image that fails is a [`FetchEnd::Refused`] with the reason; what the sink
//!   was given until then is the product's to throw away. These checks say that the file is
//!   the image the provider announced for this node. They say nothing about who made it: the
//!   product checks the signature of what it installs.
//! - **The node says what the product says.** The state the cluster shows to administrators
//!   is the one the product reported last ([`SelfUpdate::report_state`]), `Idle` after a
//!   start; the engine adds only the progress of a transfer while the state is
//!   `Downloading`. Every change of the state is an event for the node's subscribers, and a
//!   node that starts with another software version than at its last start says so by
//!   itself.
//! - **Nothing of an update outlives the node.** The engine keeps the default providers and
//!   the version the node ran last, nothing else. A product that has to know after a restart
//!   what it was doing (the provider, the token and the version of an update it handed over
//!   to be installed) keeps that itself ([`AppliedUpdate`]).
//!
//! [`Running::self_update`]: crate::Running::self_update
//! [`Running::endpoints_ready`]: crate::Running::endpoints_ready
//! [`Event::UpdateProvidersChanged`]: crate::Event::UpdateProvidersChanged
//! [`Event::UpdateProviderAnnounced`]: crate::Event::UpdateProviderAnnounced
//! [`Error::ProviderUnreachable`]: crate::Error::ProviderUnreachable
//! [`Error::UnknownFabric`]: crate::Error::UnknownFabric

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use crate::engine::BoxFuture;
use crate::error::Error;
use crate::id::{EndpointId, FabricIndex, NodeId};
use crate::update::{
    DeviceFirmware, DigestAlgorithm, IMAGE_PREFIX_LEN, ImageFault, ImageHeader, RequestorState,
};

/// A node that provides updates, as the node that takes them names it: by the fabric both
/// are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UpdateProvider {
    /// The fabric of the node the provider is on, by its index on this node.
    pub fabric: FabricIndex,
    /// The node id of the provider in that fabric.
    pub node: NodeId,
    /// The endpoint of the provider that answers.
    pub endpoint: EndpointId,
}

impl fmt::Display for UpdateProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "node {} of fabric {} (endpoint {})",
            self.node, self.fabric, self.endpoint
        )
    }
}

/// What a provider has for the node.
///
/// The token and the address of the image are the provider's: the product hands the offer
/// back as it got it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    /// Who offers.
    pub provider: UpdateProvider,
    /// The software version offered, the number that is compared.
    pub version: u32,
    /// The software version as it is shown, when the provider said it.
    pub version_text: Option<String>,
    /// Whether the provider leaves it to the node to ask its user. A provider does so only
    /// when it was asked by a node that said it can.
    pub consent_needed: bool,
    /// What the provider knows this update by, in every later question about it.
    pub token: Vec<u8>,
    /// Where the provider says the image is.
    pub image: String,
}

/// What a provider answered when it was asked for an update.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderAnswer {
    /// It has a newer version.
    Offered(UpdateOffer),
    /// It cannot say right now and wants to be asked again.
    Busy {
        /// How long it wants the node to wait at least; zero when it did not say.
        delay: Duration,
    },
    /// It has nothing for the node.
    Nothing,
    /// It gave no answer that is one: the node may not ask it, it answered with a status,
    /// or its offer lacks what an offer needs.
    Refused,
}

/// What a provider answered when it was asked whether the image may be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApplyAnswer {
    /// Apply it.
    Proceed {
        /// How long the node is to wait before it does.
        delay: Duration,
    },
    /// Not yet: ask again.
    Wait {
        /// How long the node is to wait before it asks again.
        delay: Duration,
    },
    /// Do not apply it: the image is to be thrown away.
    Discard,
}

/// How fetching an image ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FetchEnd {
    /// The whole image was handed to the sink and passed every check. The header is that
    /// of the file.
    Fetched(alloc::boxed::Box<ImageHeader>),
    /// The file is not the image that was offered to this node. The reasons that come from
    /// the start of the file end the transfer before the sink was given anything.
    Refused(ImageFault),
    /// The file is, or says it is, larger than the product allows.
    TooLarge {
        /// The size the product allows, in bytes.
        limit: u64,
    },
    /// The transfer ended before the image was complete: the provider went silent or broke
    /// it off, it could not be reached, or its fabric was removed.
    Interrupted {
        /// How many bytes of the file had arrived.
        fetched: u64,
    },
    /// The sink did not take a piece.
    SinkFailed {
        /// What the sink said.
        reason: String,
    },
}

impl FetchEnd {
    /// A short, stable name of the end, for interfaces and logs.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Fetched(_) => "fetched",
            Self::Refused(_) => "refused",
            Self::TooLarge { .. } => "too-large",
            Self::Interrupted { .. } => "interrupted",
            Self::SinkFailed { .. } => "sink-failed",
        }
    }
}

/// Why the state of an update changed, as the node tells its subscribers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StateReason {
    /// The step before went well.
    Success,
    /// The step before failed.
    Failure,
    /// The provider did not answer in time.
    TimedOut,
    /// The provider asked the node to wait.
    DelayedByProvider,
}

/// An update the node applied, as the product kept it: what the provider is told once the
/// node runs the new version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedUpdate {
    /// The provider the update came from.
    pub provider: UpdateProvider,
    /// The token of the offer.
    pub token: Vec<u8>,
    /// The software version the node runs now.
    pub version: u32,
}

/// A sink did not take a piece of an image; the text says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageWriteError(pub String);

impl fmt::Display for ImageWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for ImageWriteError {}

/// Where the image a node fetches goes: the product's, usually a file.
///
/// The engine calls [`write`](ImageSink::write) from its own executor with one piece after
/// the other, in the order of the file, and awaits each before the next: the future must
/// not need a particular runtime. The pieces together are the whole file, prefix and header
/// included. The engine never tells a sink that the file is complete; the product learns
/// that from the [`FetchEnd`].
pub trait ImageSink: Send {
    /// Takes the next piece of the file.
    fn write<'a>(&'a mut self, piece: &'a [u8]) -> BoxFuture<'a, Result<(), ImageWriteError>>;
}

impl ImageSink for Vec<u8> {
    fn write<'a>(&'a mut self, piece: &'a [u8]) -> BoxFuture<'a, Result<(), ImageWriteError>> {
        self.extend_from_slice(piece);
        alloc::boxed::Box::pin(core::future::ready(Ok(())))
    }
}

/// The side of a running node that takes updates of its own software. The guarantees are
/// in the [module documentation](self).
///
/// Every method fails with [`Error::NotRunning`] after the node stopped.
pub trait SelfUpdate: Send + Sync {
    /// The default providers of the node's fabrics, at most one for each fabric, in the
    /// order of the fabric indexes.
    fn providers(&self) -> BoxFuture<'_, Result<Vec<UpdateProvider>, Error>>;

    /// Asks `provider` whether it has a software version newer than the one the node runs.
    /// `can_consent` tells the provider that the node can ask its user itself; a provider
    /// told `false` offers only what its own user agreed to.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownFabric`] when the node is not on the fabric of the provider,
    /// [`Error::ProviderUnreachable`] when the provider cannot be reached.
    fn ask_provider(
        &self,
        provider: UpdateProvider,
        can_consent: bool,
    ) -> BoxFuture<'_, Result<ProviderAnswer, Error>>;

    /// Fetches the image of `offer` into `sink`, checking it on the way, and refuses a file
    /// of more than `max_size` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownFabric`] when the node is not on the fabric of the provider any
    /// more. Everything else is a [`FetchEnd`].
    fn fetch(
        &self,
        offer: UpdateOffer,
        sink: alloc::boxed::Box<dyn ImageSink>,
        max_size: u64,
    ) -> BoxFuture<'_, Result<FetchEnd, Error>>;

    /// Asks the provider of `offer` whether the image may be applied now.
    ///
    /// # Errors
    ///
    /// As [`ask_provider`](SelfUpdate::ask_provider).
    fn ask_to_apply(&self, offer: UpdateOffer) -> BoxFuture<'_, Result<ApplyAnswer, Error>>;

    /// Sets the state of the update the node shows to its administrators, with the reason
    /// of the change and the version the update installs, once it is known. A state the
    /// node is in already changes nothing.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidUpdateState`] for a state a node cannot report
    /// ([`RequestorState::Unknown`], [`RequestorState::Other`]).
    fn report_state(
        &self,
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// Tells the provider of an update that the node runs its version now. A provider that
    /// was reached and refused the message has nothing to be told: that is no error, and
    /// telling it again would change nothing.
    ///
    /// # Errors
    ///
    /// As [`ask_provider`](SelfUpdate::ask_provider), and
    /// [`Error::ProviderUnreachable`] as well for a provider that did not answer.
    fn notify_applied(&self, applied: AppliedUpdate) -> BoxFuture<'_, Result<(), Error>>;
}

/// The checks of an image that arrives in pieces: every engine runs a fetched image through
/// it, so that every engine refuses the same files.
///
/// | Check | When | Named as |
/// |---|---|---|
/// | The file starts with the prefix and a header that can be read | start | [`ImageFault::Malformed`] |
/// | The file is no longer than the product allows | start, and every piece | [`FetchEnd::TooLarge`] |
/// | The vendor id and the product id of the header are the node's | start | [`ImageFault::WrongVendor`], [`ImageFault::WrongProduct`] |
/// | The version of the header is the version that was offered | start | [`ImageFault::WrongVersion`] |
/// | That version is newer than the one the node runs | start | [`ImageFault::NotNewer`] |
/// | The version the node runs is within the range the header gives | start | [`ImageFault::NotApplicable`] |
/// | The digest of the header is one the engine can compute | start | [`ImageFault::DigestUnsupported`] |
/// | The file is as long as its prefix states | end | [`ImageFault::SizeMismatch`] |
/// | The payload has the digest the header states | end | [`ImageFault::DigestMismatch`] |
///
/// "Start" is before anything is released for the sink. The hash function is the engine's:
/// the engine hashes what [`take`](ImageCheck::take) marks as payload and hands the digest
/// to [`finish`](ImageCheck::finish).
///
/// Everything it is given is external input: bytes that are no image are a [`FetchEnd`],
/// never a panic.
#[derive(Debug)]
pub struct ImageCheck {
    node: DeviceFirmware,
    offered: u32,
    max_size: u64,
    /// The start of the file, until the header has been read.
    start: Vec<u8>,
    header: Option<ImageHeader>,
    /// How many bytes of the file have been taken.
    taken: u64,
}

/// What [`ImageCheck::take`] releases of the pieces it was given so far, in the order of the
/// file: first `start`, then `payload`. Both go to the sink; `payload` is what the engine
/// hashes.
#[derive(Debug, PartialEq, Eq)]
pub struct Released<'a> {
    /// The prefix and the header of the file, which were held back until the header was
    /// checked; empty except for the piece that completed them.
    pub start: Vec<u8>,
    /// The bytes of this piece that are payload.
    pub payload: &'a [u8],
}

impl ImageCheck {
    /// The checks for an image offered as version `offered` to the node `node`, of at most
    /// `max_size` bytes.
    #[must_use]
    pub const fn new(node: DeviceFirmware, offered: u32, max_size: u64) -> Self {
        Self {
            node,
            offered,
            max_size,
            start: Vec::new(),
            header: None,
            taken: 0,
        }
    }

    /// How many bytes of the file have been taken.
    #[must_use]
    pub const fn taken(&self) -> u64 {
        self.taken
    }

    /// The size of the whole file, once its header has been read.
    #[must_use]
    pub fn total_size(&self) -> Option<u64> {
        self.header.as_ref().map(|header| header.total_size)
    }

    /// Takes the next piece of the file and says what of it may go to the sink.
    ///
    /// # Errors
    ///
    /// The [`FetchEnd`] the transfer ends with: [`FetchEnd::Refused`] or
    /// [`FetchEnd::TooLarge`].
    pub fn take<'a>(&mut self, piece: &'a [u8]) -> Result<Released<'a>, FetchEnd> {
        let too_large = FetchEnd::TooLarge {
            limit: self.max_size,
        };
        let before = self.taken;
        self.taken = before.saturating_add(piece.len() as u64);
        if self.taken > self.max_size {
            return Err(too_large);
        }
        if let Some(header) = &self.header {
            if self.taken > header.total_size {
                return Err(FetchEnd::Refused(ImageFault::SizeMismatch {
                    stated: header.total_size,
                    actual: self.taken,
                }));
            }
            return Ok(Released {
                start: Vec::new(),
                payload: piece,
            });
        }
        // The start of the file is held back until the prefix says how long the header is
        // and the header is there.
        let mut used = 0;
        if self.start.len() < IMAGE_PREFIX_LEN {
            used = (IMAGE_PREFIX_LEN - self.start.len()).min(piece.len());
            self.start.extend_from_slice(&piece[..used]);
            if self.start.len() < IMAGE_PREFIX_LEN {
                return Ok(Released {
                    start: Vec::new(),
                    payload: &[],
                });
            }
        }
        let needed = ImageHeader::len_from_prefix(&self.start).map_err(FetchEnd::Refused)?;
        let more = (needed - self.start.len()).min(piece.len() - used);
        self.start.extend_from_slice(&piece[used..used + more]);
        used += more;
        if self.start.len() < needed {
            return Ok(Released {
                start: Vec::new(),
                payload: &[],
            });
        }
        let header = ImageHeader::parse(&self.start).map_err(FetchEnd::Refused)?;
        if header.total_size > self.max_size {
            return Err(too_large);
        }
        header
            .check(&self.node, self.offered)
            .map_err(FetchEnd::Refused)?;
        let sha256 = DigestAlgorithm::Sha256;
        if DigestAlgorithm::from_iana(header.digest_algorithm) != Some(sha256)
            || header.digest.len() != sha256.digest_len()
        {
            return Err(FetchEnd::Refused(ImageFault::DigestUnsupported {
                algorithm: header.digest_algorithm,
            }));
        }
        if self.taken > header.total_size {
            return Err(FetchEnd::Refused(ImageFault::SizeMismatch {
                stated: header.total_size,
                actual: self.taken,
            }));
        }
        self.header = Some(header);
        Ok(Released {
            start: core::mem::take(&mut self.start),
            payload: &piece[used..],
        })
    }

    /// Ends the checks when the transfer has ended, and says how the fetch ended:
    /// `payload_digest` is the SHA-256 digest of the payload bytes
    /// [`take`](ImageCheck::take) released.
    ///
    /// The end is [`FetchEnd::Fetched`], or [`FetchEnd::Refused`] for a file that ended
    /// before its header was complete ([`ImageFault::Malformed`]), is not as long as it
    /// states ([`ImageFault::SizeMismatch`]) or does not have the digest it states
    /// ([`ImageFault::DigestMismatch`]).
    #[must_use]
    pub fn finish(self, payload_digest: &[u8]) -> FetchEnd {
        let Some(header) = self.header else {
            return FetchEnd::Refused(ImageFault::Malformed {
                reason: "the file ends before its header does",
            });
        };
        if self.taken != header.total_size {
            return FetchEnd::Refused(ImageFault::SizeMismatch {
                stated: header.total_size,
                actual: self.taken,
            });
        }
        if payload_digest != header.digest.as_slice() {
            return FetchEnd::Refused(ImageFault::DigestMismatch);
        }
        FetchEnd::Fetched(alloc::boxed::Box::new(header))
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::{FetchEnd, ImageCheck};
    use crate::id::{ProductId, VendorId};
    use crate::testing::update::{TestImage, sha256};
    use crate::update::{DeviceFirmware, ImageFault, ImageHeader};

    const VENDOR: VendorId = VendorId::new(0xFFF1);
    const PRODUCT: ProductId = ProductId::new(0x8001);
    /// What the node of these tests runs.
    const RUNS: u32 = 5;
    const LIMIT: u64 = 1024 * 1024;

    fn node() -> DeviceFirmware {
        DeviceFirmware {
            vendor_id: VENDOR,
            product_id: PRODUCT,
            software_version: RUNS,
        }
    }

    fn image(version: u32) -> TestImage {
        TestImage::new(VENDOR, PRODUCT, version)
    }

    /// What a fetch of `file`, offered as `offered` and arriving in pieces of `piece` bytes,
    /// hands to the sink, and how it ends. The digest is computed over what was released
    /// as payload, as an engine does.
    fn fetch(file: &[u8], offered: u32, piece: usize, limit: u64) -> (Vec<u8>, FetchEnd) {
        let mut check = ImageCheck::new(node(), offered, limit);
        let mut sink = Vec::new();
        let mut payload = Vec::new();
        for piece in file.chunks(piece) {
            match check.take(piece) {
                Ok(released) => {
                    sink.extend_from_slice(&released.start);
                    sink.extend_from_slice(released.payload);
                    payload.extend_from_slice(released.payload);
                }
                Err(end) => return (sink, end),
            }
        }
        (sink, check.finish(&sha256(&payload)))
    }

    fn refused(end: &FetchEnd) -> &'static str {
        match end {
            FetchEnd::Refused(fault) => fault.name(),
            other => other.name(),
        }
    }

    /// An image that is what was offered reaches the sink whole and in order, whatever the
    /// size of the pieces it arrives in, and the end carries its header.
    #[test]
    fn an_image_that_fits_reaches_the_sink_whole() {
        let image = image(RUNS + 1);
        let file = image.build();
        for piece in [1, 7, 16, 17, 100, 1024, file.len()] {
            let (sink, end) = fetch(&file, RUNS + 1, piece, LIMIT);
            assert_eq!(sink, file, "in pieces of {piece}");
            let FetchEnd::Fetched(header) = end else {
                panic!("in pieces of {piece}: {end:?}");
            };
            assert_eq!(*header, ImageHeader::parse(&file).unwrap());
            assert_eq!(header.software_version, RUNS + 1);
        }
    }

    /// An image for another vendor or product, of another version than the one offered, not
    /// newer than what the node runs, not for the version it runs or with a digest the
    /// engine cannot compute is refused by its name before the sink is given a byte.
    #[test]
    fn an_image_that_does_not_fit_is_refused_before_the_sink_sees_it() {
        let other_vendor = TestImage::new(VendorId::new(0xFFF2), PRODUCT, RUNS + 1).build();
        let other_product = TestImage::new(VENDOR, ProductId::new(0x8002), RUNS + 1).build();
        let good = image(RUNS + 1);
        let cases: [(&str, Vec<u8>, u32); 8] = [
            ("wrong-vendor", other_vendor, RUNS + 1),
            ("wrong-product", other_product, RUNS + 1),
            ("wrong-version", image(RUNS + 2).build(), RUNS + 1),
            ("not-newer", image(RUNS).build(), RUNS),
            ("not-newer", image(RUNS - 1).build(), RUNS - 1),
            (
                "not-applicable",
                image(RUNS + 1).applicable_to(Some(RUNS + 1), None).build(),
                RUNS + 1,
            ),
            (
                "digest-unsupported",
                good.build_with_digest_of(2, 48),
                RUNS + 1,
            ),
            (
                "digest-unsupported",
                good.build_with_digest_of(1, 20),
                RUNS + 1,
            ),
        ];
        for (name, file, offered) in cases {
            for piece in [1, 13, file.len()] {
                let (sink, end) = fetch(&file, offered, piece, LIMIT);
                assert_eq!(refused(&end), name, "{end:?}");
                assert!(sink.is_empty(), "{name}: the sink was given {sink:?}");
            }
        }
    }

    /// Bytes that are no image are named as that: another file identifier, a header longer
    /// than any header, a header that cannot be read, a file that ends in its header.
    #[test]
    fn bytes_that_are_no_image_are_refused() {
        let good = image(RUNS + 1).build();
        let mut other_file = good.clone();
        other_file[0] ^= 0xFF;
        let mut long_header = good.clone();
        long_header[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut no_header = good.clone();
        no_header[16] = 0x00;
        for file in [&other_file, &long_header, &no_header, &good[..30].to_vec()] {
            for piece in [1, 16, file.len()] {
                let (sink, end) = fetch(file, RUNS + 1, piece, LIMIT);
                assert_eq!(refused(&end), "malformed", "{end:?}");
                assert!(sink.is_empty());
            }
        }
        let (sink, end) = fetch(&[], RUNS + 1, 1, LIMIT);
        assert_eq!(refused(&end), "malformed");
        assert!(sink.is_empty());
    }

    /// A file that says it is larger than the product allows is refused before the sink is
    /// given a byte; one that says nothing true about its size is stopped at the limit, at
    /// the size it states, or at its end.
    #[test]
    fn the_size_is_held_to_the_limit_and_to_what_the_file_states() {
        let image = image(RUNS + 1);
        let file = image.build();
        let size = file.len() as u64;

        let (sink, end) = fetch(&file, RUNS + 1, 64, size - 1);
        assert_eq!(end, FetchEnd::TooLarge { limit: size - 1 });
        assert!(sink.is_empty());
        let (sink, end) = fetch(&file, RUNS + 1, 64, size);
        assert!(matches!(end, FetchEnd::Fetched(_)), "{end:?}");
        assert_eq!(sink, file);

        // Longer than it states: nothing beyond the stated size reaches the sink.
        let mut longer = file.clone();
        longer.extend_from_slice(&[0; 100]);
        let (sink, end) = fetch(&longer, RUNS + 1, 64, LIMIT);
        assert_eq!(
            end,
            FetchEnd::Refused(ImageFault::SizeMismatch {
                stated: size,
                actual: (size / 64 + 1) * 64,
            })
        );
        assert!(sink.len() as u64 <= size);

        // Shorter than it states.
        let (_, end) = fetch(&file[..file.len() - 1], RUNS + 1, 64, LIMIT);
        assert_eq!(
            end,
            FetchEnd::Refused(ImageFault::SizeMismatch {
                stated: size,
                actual: size - 1,
            })
        );

        // A prefix that states less than the header and the payload it is followed by.
        let mut lying = file.clone();
        lying[4..12].copy_from_slice(&(size - 10).to_le_bytes());
        let (sink, end) = fetch(&lying, RUNS + 1, 64, LIMIT);
        assert_eq!(refused(&end), "malformed", "{end:?}");
        assert!(sink.is_empty());

        // No header ever, and more bytes than the limit.
        let (sink, end) = fetch(&[0x1E; 64], RUNS + 1, 8, 10);
        assert_eq!(end, FetchEnd::TooLarge { limit: 10 });
        assert!(sink.is_empty());
    }

    /// A payload that is not the one the header has the digest of is refused at the end.
    #[test]
    fn a_damaged_payload_is_refused_by_its_digest() {
        let file = image(RUNS + 1).build_damaged();
        let (sink, end) = fetch(&file, RUNS + 1, 512, LIMIT);
        assert_eq!(end, FetchEnd::Refused(ImageFault::DigestMismatch));
        // The sink has a file by then; the end is what says that it is worth nothing.
        assert_eq!(sink, file);
    }

    proptest! {
        /// Whatever arrives, in whatever pieces: the checks end with a name and never with
        /// a panic, the sink is never given more than the limit, and it is given nothing
        /// of a file whose start is no header that fits.
        #[test]
        fn any_bytes_in_any_pieces_end_with_a_name(
            bytes in proptest::collection::vec(any::<u8>(), 0..600),
            piece in 1_usize..80,
            keep_prefix in any::<bool>(),
            limit in 0_u64..700,
        ) {
            let mut file = bytes;
            if keep_prefix {
                // Most random bytes fail at the file identifier: let some get further.
                let good = image(RUNS + 1).build();
                let kept = good.len().min(file.len()).min(40);
                file[..kept].copy_from_slice(&good[..kept]);
            }
            let (sink, end) = fetch(&file, RUNS + 1, piece, limit);
            prop_assert!(sink.len() as u64 <= limit);
            prop_assert!(!matches!(end, FetchEnd::Fetched(_)));
            if !sink.is_empty() {
                prop_assert!(ImageHeader::parse(&sink).is_ok());
            }
        }

        /// A good image is fetched in pieces of any size.
        #[test]
        fn a_good_image_is_fetched_in_pieces_of_any_size(
            payload in proptest::collection::vec(any::<u8>(), 1..300),
            piece in 1_usize..400,
        ) {
            let file = image(RUNS + 1).with_payload(payload).build();
            let (sink, end) = fetch(&file, RUNS + 1, piece, LIMIT);
            prop_assert!(matches!(end, FetchEnd::Fetched(_)));
            prop_assert_eq!(sink, file);
        }
    }
}
