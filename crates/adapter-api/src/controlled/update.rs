//! The firmware of a controlled device: what it runs, which update was found for it, the one
//! in progress and how the last one ended.
//!
//! The host finds the updates, decides which one can be installed, and installs it. A
//! consumer shows what is here ([`ControlledState::update`](super::ControlledState::update),
//! [`ControlledChange::Update`](super::ControlledChange::Update)) and may ask for one
//! version on one device
//! ([`ControlledDevices::install_update`](super::ControlledDevices::install_update)): the
//! host installs it only when it is the version found for the device at that moment. There
//! is nothing here to say where a file is, to look for updates or to cancel one: that is
//! administration, and stays with the operator's interfaces.
//!
//! Every text here comes from a device, a ledger or a file: it is untrusted, and a consumer
//! writes it as its own format escapes text.

use alloc::string::String;

/// A version of a firmware.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirmwareVersion {
    /// The number versions are compared by.
    pub number: u32,
    /// What people call the version, when that is known.
    pub text: Option<String>,
}

/// Where the file of an update comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateSource {
    /// The ledger of the vendors.
    Ledger,
    /// The operator's own folder.
    Folder,
}

impl UpdateSource {
    /// The source as interfaces spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::Folder => "folder",
        }
    }
}

/// An update that can be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundUpdate {
    /// Its version.
    pub version: FirmwareVersion,
    /// Where its file comes from.
    pub source: UpdateSource,
    /// The size of its file in bytes.
    pub size: u64,
    /// Where its release notes are: an `http` or `https` address, checked by the host.
    pub release_notes: Option<String>,
}

/// What there is for a device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateAvailability {
    /// Not known: the device has not said what it runs, or not everybody who may know was
    /// heard.
    #[default]
    Unknown,
    /// Nobody says anything about the product. This is not "up to date".
    NoInformation,
    /// The ledger has the product and nothing newer.
    UpToDate,
    /// There is a newer version that cannot be installed from here.
    NewerWithoutFile {
        /// The number of the version.
        version: u32,
        /// Why it cannot be installed, in words.
        reason: String,
    },
    /// This update can be installed.
    Available(FoundUpdate),
}

impl UpdateAvailability {
    /// A short, stable name, for interfaces.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NoInformation => "no-information",
            Self::UpToDate => "up-to-date",
            Self::NewerWithoutFile { .. } => "newer-without-file",
            Self::Available(_) => "available",
        }
    }

    /// The update that can be installed.
    #[must_use]
    pub const fn found(&self) -> Option<&FoundUpdate> {
        match self {
            Self::Available(found) => Some(found),
            _ => None,
        }
    }
}

/// The update of a device that is in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningUpdate {
    /// The number of the version that is installed.
    pub version: u32,
    /// Where its file comes from.
    pub source: UpdateSource,
    /// What happens right now, as a stable word (`downloading`, `transferring`, ...).
    pub step: &'static str,
    /// How much of this step is done, in whole percent, for the steps that can tell.
    pub percent: Option<u8>,
    /// When the update began, in seconds since the Unix epoch.
    pub started: u64,
}

/// How the last update of a device ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedUpdate {
    /// The number of the version that was to be installed.
    pub version: u32,
    /// Where its file came from.
    pub source: UpdateSource,
    /// The version the device ran before, when it was known.
    pub from_version: Option<u32>,
    /// When the update began, in seconds since the Unix epoch.
    pub started: u64,
    /// When it ended, in seconds since the Unix epoch.
    pub ended: u64,
    /// How it ended, as a stable word; `updated` is success.
    pub end: String,
    /// The same in words.
    pub message: String,
}

/// The firmware of a controlled device that takes updates over Matter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirmwareUpdate {
    /// What the device runs; `None` until it said so.
    pub installed: Option<FirmwareVersion>,
    /// What there is for it.
    pub availability: UpdateAvailability,
    /// What of the last look for updates failed, in words.
    pub error: Option<String>,
    /// The update in progress.
    pub running: Option<RunningUpdate>,
    /// How the last one ended.
    pub last: Option<EndedUpdate>,
}
