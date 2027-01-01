//! What the helper needs from the machine it runs on, as a trait: the steps of an update
//! ([`machine`](crate::machine)) are written against it, so that they can be run against a
//! machine that loses power wherever a test wants it to.

use std::io::{self, Read, Write};
use std::time::Duration;

use matter_rs_update_image::{Architecture, Fault};

use crate::alive::Alive;
use crate::journal::Phase;

/// Why an offer is not installed: a fixed name, and more about it for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The fixed name of the reason, as it appears in the status file.
    pub name: &'static str,
    /// More about it.
    pub detail: String,
}

impl Refusal {
    /// A refusal named `name`.
    #[must_use]
    pub fn new(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            detail: detail.into(),
        }
    }
}

impl From<Fault> for Refusal {
    fn from(fault: Fault) -> Self {
        Self {
            name: fault.name(),
            detail: fault.to_string(),
        }
    }
}

/// Why this installation takes no updates at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ineligible {
    /// systemd does not run the machine (an OCI container, for example).
    NoSystemd,
    /// The program does not come from our package, or the package is not properly installed.
    NotFromPackage,
    /// The helper was built without a release key.
    NoReleaseKey,
    /// The installed version is no release.
    DevelopmentBuild,
    /// The unit of the service does not run the packaged program.
    ChangedUnit,
    /// There are no images for the architecture of the machine.
    Architecture,
}

impl Ineligible {
    /// The fixed text of the reason.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoSystemd => "no systemd",
            Self::NotFromPackage => "not installed from the package",
            Self::NoReleaseKey => "this build has no release key",
            Self::DevelopmentBuild => "development build",
            Self::ChangedUnit => "the unit does not run the packaged program",
            Self::Architecture => "no images for this architecture",
        }
    }
}

/// The installed package, on a machine that takes updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    /// The version of the package, as the package manager has it.
    pub version: String,
    /// The architecture of the package manager.
    pub arch: Architecture,
}

/// What the package manager says about our package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageState {
    /// Installed and configured, in this version.
    Installed(String),
    /// Anything else: half installed, unpacked but not configured, removed, unknown.
    Unfinished,
}

/// What the package itself says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageFields {
    /// Its field `Package`.
    pub package: String,
    /// Its field `Version`.
    pub version: String,
    /// Its field `Architecture`.
    pub architecture: String,
}

/// Which package is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// The package cut out of the verified image.
    Update,
    /// The package built from the installed files before the update.
    WayBack,
}

/// How a run of the package manager ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The package is installed and configured.
    Done,
    /// Another program holds the lock of the package manager; nothing was changed.
    Busy,
    /// The package manager failed; the text is what it said.
    Failed(String),
}

/// The state of the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Service {
    /// Whether its unit is active.
    pub active: bool,
    /// The process id of its main process; 0 when it has none.
    pub main_pid: u32,
}

/// Where the package cut out of an image is written to. It gets its final name only by
/// [`keep`](Self::keep); dropped without it, what was written is removed.
pub trait PackageSink: Write {
    /// Makes what was written the package that [`System::install`] installs.
    ///
    /// # Errors
    ///
    /// When the file cannot be made durable or named.
    fn keep(self: Box<Self>) -> io::Result<()>;
}

/// The machine the helper works on.
///
/// The methods that change something are the steps of an update; a power loss can fall
/// between any two of them, and within the two that install.
pub trait System {
    /// Whether this installation takes updates, and what is installed.
    ///
    /// # Errors
    ///
    /// The reason why not.
    fn installation(&mut self) -> Result<Installation, Ineligible>;

    /// What the package manager says about our package right now.
    fn package_state(&mut self) -> PackageState;

    /// Copies the offer of the service into the helper's own directory. `Ok(None)` when
    /// there is no offer, otherwise the length of the copy.
    ///
    /// # Errors
    ///
    /// When what is offered is not a plain file of an acceptable size, or cannot be copied.
    fn stage_offer(&mut self) -> Result<Option<u64>, Refusal>;

    /// Removes whatever has the name of an offer, so that the helper is not started for it
    /// again. Whether nothing has that name any more.
    fn remove_offer(&mut self) -> bool;

    /// Whether anything has the name of an offer, whatever it is.
    fn offer_lies(&mut self) -> bool;

    /// The copy of the offer, from its first byte, and its length.
    ///
    /// # Errors
    ///
    /// When the copy cannot be opened.
    fn staged(&mut self) -> io::Result<(Box<dyn Read>, u64)>;

    /// Where the package cut out of the copy goes.
    ///
    /// # Errors
    ///
    /// When the file cannot be created.
    fn package_sink(&mut self) -> io::Result<Box<dyn PackageSink>>;

    /// What the package kept by the sink says it is.
    ///
    /// # Errors
    ///
    /// When the package cannot be read as one; the text is for a person.
    fn package_fields(&mut self) -> Result<PackageFields, String>;

    /// Whether the package manager orders `candidate` after `installed`.
    fn is_newer(&mut self, candidate: &str, installed: &str) -> bool;

    /// The free space in bytes, the smaller one of the places an installation writes to.
    ///
    /// # Errors
    ///
    /// When it cannot be asked.
    fn free_space(&mut self) -> io::Result<u64>;

    /// Builds a package of the installed version from the installed files.
    ///
    /// # Errors
    ///
    /// When that is not possible; the text is for a person.
    fn build_way_back(&mut self) -> Result<(), String>;

    /// Lets the new program check the configuration in use, as the user of the service and
    /// never as root, without installing anything.
    ///
    /// # Errors
    ///
    /// When the new program refuses the configuration or cannot be run; the text is for a
    /// person.
    fn preflight(&mut self) -> Result<(), String>;

    /// Has the package manager install a package.
    fn install(&mut self, which: Which) -> InstallOutcome;

    /// Has the package manager finish an installation that was interrupted.
    fn configure(&mut self);

    /// Whether the helper that is installed now starts and trusts a key.
    fn new_helper_works(&mut self) -> bool;

    /// The state of the service.
    fn service(&mut self) -> Service;

    /// Starts the service if it does not run.
    fn start_service(&mut self);

    /// The sign of life the service wrote, if there is one that can be read.
    fn alive(&mut self) -> Option<Alive>;

    /// Removes a sign of life left from earlier.
    fn clear_alive(&mut self);

    /// The bytes of the journal; `Ok(None)` when there is none.
    ///
    /// # Errors
    ///
    /// When there is one that cannot be read.
    fn read_journal(&mut self) -> io::Result<Option<Vec<u8>>>;

    /// Replaces the journal, durably.
    ///
    /// # Errors
    ///
    /// When it cannot be written.
    fn write_journal(&mut self, bytes: &[u8]) -> io::Result<()>;

    /// Removes the journal, durably.
    fn remove_journal(&mut self);

    /// The bytes of the list of failed versions; empty when there is none.
    fn read_failed(&mut self) -> Vec<u8>;

    /// Replaces the list of failed versions, durably.
    fn write_failed(&mut self, bytes: &[u8]);

    /// Replaces the status file.
    fn write_status(&mut self, json: &str);

    /// Removes the copy of the offer, the package and the way back.
    fn clear_work(&mut self);

    /// Sixteen random bytes.
    ///
    /// # Errors
    ///
    /// When the machine gives none.
    fn nonce(&mut self) -> io::Result<[u8; 16]>;

    /// A clock that only goes forward, from any beginning.
    fn now(&mut self) -> Duration;

    /// The time of day, in seconds since 1970.
    fn wall(&mut self) -> u64;

    /// Waits.
    fn sleep(&mut self, duration: Duration);

    /// Called when the journal has just reached `phase`. Does nothing on a real machine.
    fn checkpoint(&mut self, phase: Phase);

    /// Writes a line to the log.
    fn log(&mut self, line: &str);
}
