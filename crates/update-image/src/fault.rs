//! Why an image is refused.

use std::fmt;
use std::io;

use crate::keys::KeyId;

/// Why an image is not accepted. Every refusal has one; none is a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The bytes could not be read.
    Unreadable {
        /// What the source said.
        kind: io::ErrorKind,
    },
    /// The file does not start as a Matter OTA image does.
    NotAnImage {
        /// What is wrong.
        reason: &'static str,
    },
    /// The payload is not our container.
    BadMagic,
    /// The container ends before it is complete, or its lengths are impossible.
    Malformed {
        /// What is wrong.
        reason: &'static str,
    },
    /// No signature is by a key that is trusted here. Carries the ids the image names.
    UnknownKey {
        /// The key ids of the signatures of the image.
        ids: Vec<KeyId>,
    },
    /// The only trusted keys that signed were revoked.
    RevokedKey {
        /// The revoked key.
        id: KeyId,
    },
    /// A signature names a trusted key and does not verify.
    BadSignature {
        /// The key the signature names.
        id: KeyId,
    },
    /// A signature names a trusted key and would verify, but its `s` is in the upper half of
    /// the group order: only the other encoding counts.
    HighS {
        /// The key the signature names.
        id: KeyId,
    },
    /// The manifest is signed but cannot be read.
    BadManifest {
        /// What is wrong.
        reason: &'static str,
    },
    /// The manifest has a format this version does not know.
    UnsupportedFormat,
    /// The manifest has a field marked critical that this version does not know.
    CriticalField,
    /// The image is signed by us but is for another product or package.
    WrongProduct,
    /// The package is not as long as the manifest says, or the sizes of the file do not add
    /// up.
    SizeMismatch {
        /// The size that was stated.
        stated: u64,
        /// The size that was found.
        actual: u64,
    },
    /// The package does not have the digest the manifest states.
    DigestMismatch,
    /// The image is for another architecture.
    WrongArchitecture,
    /// The image is not newer than what is installed.
    NotNewer {
        /// The software version of the image.
        image: u32,
        /// The software version that is installed.
        installed: u32,
    },
    /// What is installed is older than the lowest version this image can be replaced by
    /// again.
    NoWayBack {
        /// The lowest version the image names.
        floor: u32,
        /// The software version that is installed.
        installed: u32,
    },
}

impl Fault {
    /// A short, fixed name for logs and status files.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Unreadable { .. } => "unreadable",
            Self::NotAnImage { .. } => "not an image",
            Self::BadMagic => "not an update of ours",
            Self::Malformed { .. } => "malformed",
            Self::UnknownKey { .. } => "unknown key",
            Self::RevokedKey { .. } => "revoked key",
            Self::BadSignature { .. } => "bad signature",
            Self::HighS { .. } => "signature not in its one encoding",
            Self::BadManifest { .. } => "bad manifest",
            Self::UnsupportedFormat => "unsupported format",
            Self::CriticalField => "unknown critical field",
            Self::WrongProduct => "wrong product",
            Self::SizeMismatch { .. } => "size mismatch",
            Self::DigestMismatch => "digest mismatch",
            Self::WrongArchitecture => "wrong architecture",
            Self::NotNewer { .. } => "not newer",
            Self::NoWayBack { .. } => "no way back",
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self {
            Self::Unreadable { kind } => write!(f, ": {kind}"),
            Self::NotAnImage { reason }
            | Self::Malformed { reason }
            | Self::BadManifest { reason } => write!(f, ": {reason}"),
            Self::UnknownKey { ids } => {
                f.write_str(": signed with")?;
                for id in ids {
                    write!(f, " {id}")?;
                }
                Ok(())
            }
            Self::RevokedKey { id } | Self::BadSignature { id } | Self::HighS { id } => {
                write!(f, ": key {id}")
            }
            Self::SizeMismatch { stated, actual } => {
                write!(f, ": {stated} bytes stated, {actual} found")
            }
            Self::NotNewer { image, installed } => {
                write!(f, ": the image is {image}, installed is {installed}")
            }
            Self::NoWayBack { floor, installed } => write!(
                f,
                ": the image can be undone from {floor} on, installed is {installed}"
            ),
            Self::BadMagic
            | Self::UnsupportedFormat
            | Self::CriticalField
            | Self::WrongProduct
            | Self::DigestMismatch
            | Self::WrongArchitecture => Ok(()),
        }
    }
}

impl std::error::Error for Fault {}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        Self::Unreadable { kind: error.kind() }
    }
}
