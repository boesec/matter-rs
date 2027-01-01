//! Firmware updates for the devices of the controller: finding them, and installing one when
//! it is asked for.
//!
//! # Where updates come from
//!
//! - **The ledger** (`controller.updates.check`, on by default). Vendors may enter their
//!   software versions in the Distributed Compliance Ledger, and an update file for each.
//!   The ledger is asked for the products of the controller's nodes when the service starts
//!   and then once per `controller.updates.refresh`; a product that appears in between is
//!   asked for within a minute. A request names a vendor id, a product id and a version and
//!   nothing of the installation. **No file is downloaded by a check**: only when an update
//!   is installed.
//! - **The folder** (`controller.updates.dir`): update files the operator keeps. It is only
//!   read, needs no internet, and is looked at once a minute and with every request, so a
//!   new file is found without a restart.
//!
//! Which version is found for a node is decided by `matter_rs_controller::updates`: every
//! newer version that applies is looked at, the folder wins for the same version, and a
//! product nobody says anything about is never "up to date".
//!
//! **What cannot be read costs itself and nothing else.** A ledger that could not be asked
//! changes nothing of what was known from it before, and the other ledgers are used as
//! always; a record that could not be read leaves the other versions as they are. The state
//! names what failed (`checked.error`), and the product is asked for again after
//! [`RETRY_AFTER`]. Until everything was read, nothing newer being known is not "up to date":
//! a version whose record is missing or unreadable is shown as listed without a file, and a
//! ledger that never answered leaves the state `unknown`.
//!
//! # Installing
//!
//! [`Updates::install`] is the one entry point, for the command line, the management API
//! and whatever else starts an update. It takes **one node and one version**, and refuses
//! unless that version is the one found for that node right now. Nothing is ever installed
//! without such a request.
//!
//! **One update at a time.** A request while another update is in progress is refused
//! ([`ErrorCode::UpdateInProgress`]) and not queued: a queued update would be installed
//! later than it was asked for, possibly after the finding it was asked for has changed.
//!
//! The steps of an update:
//!
//! 1. *In progress* is written to the storage, before anything else happens.
//! 2. The image is copied into the service's own folder ([`cache`]): from the operator's
//!    folder, or downloaded from the address the ledger names, over HTTPS, up to the size
//!    the ledger states and not a byte more. The copy must have exactly the size its origin
//!    said. The step is `copying` or `downloading`.
//! 3. The engine is handed the copy and, for a file of the ledger, the digest the ledger
//!    states for it. The engine checks the whole file (header, sizes, both digests, vendor,
//!    product, version, range) against what the device reports before the device hears of
//!    anything, then announces, serves and follows the update; its steps and its progress
//!    are shown as they come.
//! 4. However it ends, the copy is deleted, the result is kept as the node's last result
//!    and *in progress* is taken out of the storage.
//!
//! # The adapters
//!
//! What is known of a node's firmware is shown to the adapters as well
//! ([`Updates::run_shown`]), as the types of their contract have it: what the state of a
//! node says, without the operator's file names and settings. An installation an adapter asks
//! for ([`Updates::install_and_wait`]) goes through the same entry as every other one, and is
//! answered when the update has ended.
//!
//! [`Updates::cancel`] ends an update: a download at once, an update the engine runs until
//! the device was told to apply the image.
//!
//! # A restart in between
//!
//! An update does not outlive the service. When the service starts and the storage says
//! that an update was in progress, that update is kept as the node's last result with the
//! end `interrupted`; what the device runs now is what the state shows as installed, read
//! from the device as always. The copy the update left behind is removed. The update can be
//! asked for again.
//!
//! # The state of a node
//!
//! One JSON object per node, which every interface reads ([`Updates::status`]):
//!
//! | Member | Meaning |
//! |---|---|
//! | `node`, `label`, `state` | The node, as the list of nodes shows it |
//! | `vendor_id`, `product_id` | What the device reports; `null` until it has |
//! | `installed` | `version` and `version_string` the device reports; each `null` until it has |
//! | `updatable` | Whether the device takes updates over Matter (it has the OTA Software Update Requestor cluster); `null` until its structure is known |
//! | `availability` | `available`, `up-to-date`, `no-information`, `newer-without-file`, `not-supported` (the device takes no updates over Matter) or `unknown` |
//! | `found` | The update that can be installed: `version`, `version_string`, `source` (`ledger` or `folder`), `ledger` or `file`, `size`, `release_notes`; `null` when there is none |
//! | `newer` | With `newer-without-file`: the `version` the ledger lists and the `reason` it cannot be installed |
//! | `checked` | When the ledger was last asked for the product (`time`) and, when some of that failed, what and why (`error`: the ledger, the version where it is one, the reason); `null` when it never was |
//! | `known_since` | Since when what the ledger said about the product is known; with two ledgers the older of the two |
//! | `update` | The update in progress: `version`, `source`, `step`, `started`, `cancellable`, and where they apply `download` and `transfer` (`done` and `size` in bytes) and `waiting` (the device says it is still at it); `null` when there is none |
//! | `last` | How the last update of the node ended: `version`, `source`, `from_version`, `started`, `ended`, `end`, `message`, and where they apply `fault` and `runs`; `null` when there was none |
//!
//! `end` is one of the engine's names (`updated`, `image-refused`, `no-requestor`,
//! `not-possible`, `device-busy`, `device-refused`, `no-answer`, `transfer-broken`,
//! `source-failed`, `not-applied`, `cancelled`, `interrupted`) or one of this module's:
//! `download-failed`, `file-refused` (the copy is not what its origin said) and
//! `not-started` (the engine could not begin).
//!
//! # Secrets
//!
//! There are none: versions, addresses of update files and file names are not secret. An
//! address with credentials in it is not fetched from and not shown.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use matter_rs_adapter_api::controlled::{
    ControlledHub, EndedUpdate, FirmwareUpdate, FirmwareVersion, FoundUpdate, RunningUpdate,
    SetError, UpdateAvailability, UpdateSource,
};
use matter_rs_controller::NodeView;
use matter_rs_controller::updates::{
    Availability, Ledger as Known, Listed, Source, Stored, applies, choose,
};
use matter_rs_engine::{
    AttributeId, ClusterId, ConcreteAttributePath, ControllerEvent, ControllerRunning,
    DigestAlgorithm, EndpointId, Error as EngineError, FileImage, ImageDigest, ImageHeader, NodeId,
    Storage, UpdateEnd, UpdateRequest, UpdateStep, Value as Matter,
};
use matter_rs_paa::Ledger;
use matter_rs_paa::software::{SoftwareLedger, SoftwareVersion, check_image_url, web_address};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};
use tracing::{info, warn};

use super::{ControllerService, actor, unix_seconds};
use crate::control::protocol::{ErrorCode, Failure};

mod cache;
mod folder;

pub(crate) use cache::CACHE_DIR;

/// The storage key of the updates: the one in progress and the last result of every node.
pub(crate) const UPDATES_KEY: &str = "service/controller-updates";

/// How often the folder is looked at and the nodes are looked through for a product the
/// ledgers were not asked for yet, in a running service.
const TICK: Duration = Duration::from_secs(60);

/// After a question to the ledger that failed, in whole or in part, the next one comes this
/// soon (or after the period, if that is shorter).
const RETRY_AFTER: Duration = matter_rs_paa::RETRY_AFTER;

/// How long a request waits for the ledger before it answers that it took too long.
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// The most versions of one product whose records are fetched: the newest ones.
const MAX_RECORDS: usize = 24;

/// How long requests for records that fail may take in all before a ledger is not asked for
/// the remaining ones of a product: a ledger that stopped answering would otherwise hold
/// every other product up for minutes.
const MAX_FAILING: Duration = Duration::from_secs(30);

/// The most failures of one question that are named; the others are counted.
const MAX_NAMED_PROBLEMS: usize = 3;

/// The end of an update that was installed.
const UPDATED: &str = "updated";

/// How often a cancellation is repeated while the engine has not begun the update.
const CANCEL_TRIES: usize = 20;

/// How long a cancellation waits between two tries, and for the end of the update.
const CANCEL_RETRY: Duration = Duration::from_millis(250);

const ROOT: EndpointId = EndpointId::new(0);
/// The Basic Information cluster of the root endpoint.
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const VENDOR_ID: AttributeId = AttributeId::new(0x0002);
const PRODUCT_ID: AttributeId = AttributeId::new(0x0004);
const SOFTWARE_VERSION: AttributeId = AttributeId::new(0x0009);
const SOFTWARE_VERSION_STRING: AttributeId = AttributeId::new(0x000A);
/// The OTA Software Update Requestor cluster: a device that serves it takes updates.
const OTA_REQUESTOR: ClusterId = ClusterId::new(0x002A);

/// Where updates are looked for, and the limits.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// Whether the ledgers are asked.
    pub(crate) check: bool,
    /// How often the ledgers are asked again.
    pub(crate) refresh: Duration,
    /// The ledgers that are asked, in order. Empty without `check`.
    pub(crate) ledgers: Vec<Ledger>,
    /// The operator's folder of update files.
    pub(crate) dir: Option<PathBuf>,
    /// The largest update file that is offered, in bytes.
    pub(crate) max_image_size: u64,
    /// The most bytes the service's own folder of copies holds.
    pub(crate) max_cache_size: u64,
    /// The service's own folder of copies.
    pub(crate) cache_dir: PathBuf,
    /// How often the folder is looked at and the nodes are looked through for a product
    /// the ledgers were not asked for yet.
    pub(crate) tick: Duration,
    /// How soon a question to the ledger that failed, in whole or in part, is repeated (or
    /// after `refresh`, if that is shorter).
    pub(crate) retry: Duration,
    /// The turn shared with the update of the service itself: no update of a device begins
    /// while the service is being replaced.
    pub(crate) turn: crate::update_turn::Turn,
}

impl Settings {
    /// The settings of the configuration, for a service with this state directory.
    pub(crate) fn configured(config: &matter_rs_config::UpdatesConfig, state_dir: &Path) -> Self {
        let ledgers = match (&config.ledger_url, config.check) {
            (_, false) => Vec::new(),
            (Some(url), true) => vec![Ledger::at("configured", url)],
            (None, true) => matter_rs_paa::Settings::ledgers(true, config.testnet),
        };
        Self {
            check: config.check,
            refresh: config.refresh,
            ledgers,
            dir: config.dir.clone(),
            max_image_size: config.max_image_size,
            max_cache_size: config.max_cache_size,
            cache_dir: state_dir.join(CACHE_DIR),
            tick: TICK,
            retry: RETRY_AFTER,
            turn: crate::update_turn::Turn::default(),
        }
    }

    /// No ledger and no folder: nothing is found, and nothing leaves the machine.
    #[cfg(test)]
    pub(crate) fn off() -> Self {
        Self {
            check: false,
            refresh: Duration::from_secs(24 * 60 * 60),
            ledgers: Vec::new(),
            dir: None,
            max_image_size: 256_000_000,
            max_cache_size: 512_000_000,
            cache_dir: std::env::temp_dir().join(format!(
                "matter-rs-tests-{}-{CACHE_DIR}",
                std::process::id()
            )),
            tick: TICK,
            retry: RETRY_AFTER,
            turn: crate::update_turn::Turn::default(),
        }
    }
}

/// What the registry knows of a node that an update is decided by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NodeFacts {
    node: u64,
    label: Option<String>,
    state: &'static str,
    vendor_id: Option<u16>,
    product_id: Option<u16>,
    version: Option<u32>,
    version_string: Option<String>,
    /// Whether the device has the OTA Software Update Requestor cluster, on any endpoint;
    /// `None` while its structure is not known.
    requestor: Option<bool>,
}

fn unsigned(value: Option<&Matter>) -> Option<u64> {
    match value? {
        Matter::U8(v) => Some(u64::from(*v)),
        Matter::U16(v) => Some(u64::from(*v)),
        Matter::U32(v) => Some(u64::from(*v)),
        Matter::U64(v) => Some(*v),
        _ => None,
    }
}

/// The facts of a node, as the registry has them now.
pub(super) fn facts(view: &NodeView<'_>) -> NodeFacts {
    let basic = |attribute| {
        view.attribute(&ConcreteAttributePath::new(
            ROOT,
            BASIC_INFORMATION,
            attribute,
        ))
        .map(|attribute| attribute.value)
    };
    let structure = view.structure();
    NodeFacts {
        node: view.id().raw(),
        label: view.label().map(str::to_owned),
        state: view.state().name(),
        vendor_id: unsigned(basic(VENDOR_ID)).and_then(|id| u16::try_from(id).ok()),
        product_id: unsigned(basic(PRODUCT_ID)).and_then(|id| u16::try_from(id).ok()),
        version: unsigned(basic(SOFTWARE_VERSION)).and_then(|v| u32::try_from(v).ok()),
        version_string: match basic(SOFTWARE_VERSION_STRING) {
            Some(Matter::Utf8(text)) if !text.is_empty() => Some(text.clone()),
            _ => None,
        },
        // On whichever endpoint: the specification puts the requestor on the root endpoint,
        // and devices built with matter.js have it on an endpoint of its own.
        requestor: (!structure.is_empty()).then(|| {
            structure
                .endpoints
                .values()
                .any(|endpoint| endpoint.clusters.contains_key(&OTA_REQUESTOR))
        }),
    }
}

/// Whether a report about this attribute may change the product or the version of a node.
pub(super) fn names_firmware(path: &ConcreteAttributePath) -> bool {
    path.endpoint == ROOT && path.cluster == BASIC_INFORMATION
}

impl NodeFacts {
    fn product(&self) -> Option<(u16, u16)> {
        self.vendor_id.zip(self.product_id)
    }
}

/// One version of a product as a ledger has it, with what was made of it.
#[derive(Debug, Clone)]
struct Record {
    /// The ledger that lists it.
    ledger: Ledger,
    /// What the ledger says about it; `None` when it lists the version and its record is
    /// missing or could not be read.
    software: Option<SoftwareVersion>,
    listed: Listed,
}

impl Record {
    fn read(ledger: &Ledger, software: SoftwareVersion, max_size: u64) -> Self {
        Self {
            listed: Listed {
                version: software.version,
                valid: software.valid == Some(true),
                min_applicable: software.min_applicable,
                max_applicable: software.max_applicable,
                unusable: usable(&software, ledger, max_size).err(),
            },
            ledger: ledger.clone(),
            software: Some(software),
        }
    }

    /// A version the ledger lists and says nothing more about. It counts as valid: nobody
    /// withdrew it, and leaving it out would show the device as up to date.
    fn without_details(ledger: &Ledger, version: u32, reason: &str) -> Self {
        Self {
            ledger: ledger.clone(),
            software: None,
            listed: Listed {
                version,
                valid: true,
                min_applicable: None,
                max_applicable: None,
                unusable: Some(reason.to_owned()),
            },
        }
    }
}

/// What one ledger said about a product.
#[derive(Debug, Clone)]
enum Knowledge {
    /// It has no entry for it.
    NoEntry,
    /// The records of the versions newer than `above`.
    Versions { above: u32, records: Vec<Record> },
}

impl Knowledge {
    /// Whether it says something about a device that runs `version`.
    fn covers(&self, version: Option<u32>) -> bool {
        match self {
            Self::NoEntry => true,
            Self::Versions { above, .. } => version.is_some_and(|version| version >= *above),
        }
    }

    fn records(&self) -> &[Record] {
        match self {
            Self::NoEntry => &[],
            Self::Versions { records, .. } => records,
        }
    }
}

/// What a question to the ledgers brought.
#[derive(Debug, Default)]
struct Answers {
    /// What each ledger that answered said, by its name.
    known: Vec<(String, Knowledge)>,
    /// What could not be asked or read: the ledger, the version where it is one, the reason.
    problems: Vec<String>,
}

impl Answers {
    /// The problems in one line; `None` when there was none.
    fn error(&self) -> Option<String> {
        if self.problems.is_empty() {
            return None;
        }
        let mut text = self
            .problems
            .iter()
            .take(MAX_NAMED_PROBLEMS)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ");
        let more = self.problems.len().saturating_sub(MAX_NAMED_PROBLEMS);
        if more > 0 {
            text.push_str(&format!("; and {more} more"));
        }
        Some(text)
    }
}

/// A product of one or more nodes.
#[derive(Debug, Default)]
struct Product {
    /// What each ledger said when it last answered, and when that was, by its name.
    knowledge: BTreeMap<String, (Knowledge, SystemTime)>,
    /// When the ledgers were last asked.
    asked: Option<SystemTime>,
    /// What of the last question failed.
    error: Option<String>,
    /// When a question that failed, in whole or in part, is repeated.
    retry_at: Option<tokio::time::Instant>,
}

impl Product {
    /// Whether the product is asked for between two periods: what failed when its time has
    /// come, and at once what was never asked, or not for a version as low as `lowest`.
    fn due(&self, lowest: u32, now: tokio::time::Instant) -> bool {
        match self.retry_at {
            Some(at) => now >= at,
            None => {
                self.knowledge.is_empty()
                    || self.knowledge.values().any(|(knowledge, _)| {
                        matches!(knowledge, Knowledge::Versions { above, .. } if lowest < *above)
                    })
            }
        }
    }

    /// Since when everything that is known is known.
    fn known_since(&self) -> Option<SystemTime> {
        self.knowledge.values().map(|(_, since)| *since).min()
    }

    /// The record of `version` that ledger `name` had the last time, with its details.
    fn earlier(&self, name: &str, version: u32) -> Option<&Record> {
        self.knowledge
            .get(name)?
            .0
            .records()
            .iter()
            .find(|record| record.listed.version == version && record.software.is_some())
    }
}

/// What stops an update that is being prepared.
#[derive(Debug, Default)]
struct Cancel {
    requested: AtomicBool,
    notify: Notify,
}

/// Where the update in progress is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The image is copied into the service's folder.
    Staging,
    /// The engine has it; the step it reported last.
    Engine(Option<UpdateStep>),
}

/// The update in progress.
#[derive(Debug)]
struct Current {
    node: u64,
    version: u32,
    source: Source,
    from_version: Option<u32>,
    started: SystemTime,
    phase: Phase,
    /// How much of the image is in the service's folder, of how much.
    download: Option<(u64, u64)>,
    /// How much of the image the device was sent, of how much.
    transfer: Option<(u64, u64)>,
    /// What the device said when it did not go on in time.
    waiting: Option<&'static str>,
    cancel: Arc<Cancel>,
}

impl Current {
    fn step(&self) -> &'static str {
        match (self.phase, self.source) {
            (Phase::Staging, Source::Ledger) => "downloading",
            (Phase::Staging, Source::Folder) => "copying",
            (Phase::Engine(None), _) => "starting",
            (Phase::Engine(Some(step)), _) => step.name(),
        }
    }

    /// How much of the step is done, in whole percent, for the steps that can tell.
    fn percent(&self) -> Option<u8> {
        let (done, size) = match self.phase {
            Phase::Staging => self.download,
            Phase::Engine(Some(UpdateStep::Transferring)) => self.transfer,
            Phase::Engine(_) => None,
        }?;
        let percent = u128::from(done.min(size)) * 100 / u128::from(size.max(1));
        u8::try_from(percent).ok()
    }

    fn to_json(&self) -> Value {
        let amount = |amount: Option<(u64, u64)>| {
            amount.map(|(done, size)| json!({ "done": done, "size": size }))
        };
        json!({
            "version": self.version,
            "source": self.source.name(),
            "step": self.step(),
            "started": unix_seconds(self.started),
            "cancellable": self.phase != Phase::Engine(Some(UpdateStep::Applying)),
            "download": amount(self.download),
            "transfer": amount(self.transfer),
            "waiting": self.waiting,
        })
    }
}

/// How an update ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    version: u32,
    source: Source,
    from_version: Option<u32>,
    started: u64,
    ended: u64,
    /// The stable name of the end.
    end: String,
    /// The end in words.
    message: String,
    /// The name of the fault of an image that was refused.
    fault: Option<String>,
    /// The version the device said it runs when the update ended, where it said.
    runs: Option<u32>,
}

fn source_from(name: &str) -> Option<Source> {
    [Source::Ledger, Source::Folder]
        .into_iter()
        .find(|source| source.name() == name)
}

impl Outcome {
    fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "source": self.source.name(),
            "from_version": self.from_version,
            "started": self.started,
            "ended": self.ended,
            "end": self.end,
            "message": self.message,
            "fault": self.fault,
            "runs": self.runs,
        })
    }

    /// Reads a stored outcome; `None` for one that lacks what every outcome has.
    fn from_json(value: &Value) -> Option<Self> {
        let version = |key: &str| value[key].as_u64().and_then(|v| u32::try_from(v).ok());
        Some(Self {
            version: version("version")?,
            source: source_from(value["source"].as_str()?)?,
            from_version: version("from_version"),
            started: value["started"].as_u64()?,
            ended: value["ended"].as_u64()?,
            end: value["end"].as_str()?.to_owned(),
            message: value["message"].as_str().unwrap_or_default().to_owned(),
            fault: value["fault"].as_str().map(str::to_owned),
            runs: version("runs"),
        })
    }
}

/// What the product side ends an update with by itself.
struct Ended {
    end: &'static str,
    message: String,
    fault: Option<&'static str>,
    runs: Option<u32>,
}

impl Ended {
    fn own(end: &'static str, message: impl Into<String>) -> Self {
        Self {
            end,
            message: message.into(),
            fault: None,
            runs: None,
        }
    }

    fn engine(end: &UpdateEnd) -> Self {
        Self {
            end: end.name(),
            message: end.to_string(),
            fault: match end {
                UpdateEnd::ImageRefused(fault) => Some(fault.name()),
                _ => None,
            },
            runs: match end {
                UpdateEnd::Updated { version } | UpdateEnd::NotApplied { version } => {
                    Some(*version)
                }
                _ => None,
            },
        }
    }
}

/// The update that can be installed on a node, with what installing it needs.
#[derive(Debug, Clone)]
struct Found {
    version: u32,
    version_string: Option<String>,
    release_notes: Option<String>,
    size: u64,
    origin: Origin,
}

#[derive(Debug, Clone)]
enum Origin {
    /// A file of the ledger: where it is, and the digest the ledger states for it.
    Ledger {
        ledger: Ledger,
        url: String,
        digest: ImageDigest,
    },
    /// A file of the operator's folder.
    Folder {
        name: String,
        path: PathBuf,
        header: ImageHeader,
    },
}

impl Found {
    const fn source(&self) -> Source {
        match self.origin {
            Origin::Ledger { .. } => Source::Ledger,
            Origin::Folder { .. } => Source::Folder,
        }
    }

    fn to_json(&self) -> Value {
        let (ledger, file) = match &self.origin {
            Origin::Ledger { ledger, .. } => (Some(ledger.name()), None),
            Origin::Folder { name, .. } => (None, Some(name.as_str())),
        };
        json!({
            "version": self.version,
            "version_string": self.version_string,
            "source": self.source().name(),
            "ledger": ledger,
            "file": file,
            "size": self.size,
            "release_notes": self.release_notes,
        })
    }
}

/// What is installed, as the task that does it is handed it.
struct Plan {
    node: u64,
    found: Found,
    cancel: Arc<Cancel>,
    /// Told how the update ended, for whoever waits for it.
    done: oneshot::Sender<Outcome>,
}

#[derive(Default)]
struct State {
    products: BTreeMap<(u16, u16), Product>,
    folder: folder::Scan,
    current: Option<Current>,
    last: BTreeMap<u64, Outcome>,
    /// When the ledgers were last asked for anything, and why that failed when it did.
    last_check: Option<(SystemTime, Option<String>)>,
}

/// The firmware updates of the controller's devices.
pub(crate) struct Updates {
    settings: Settings,
    ledger: SoftwareLedger,
    cache: cache::Cache,
    storage: Arc<dyn Storage>,
    controller: Arc<dyn ControllerRunning>,
    state: Mutex<State>,
    /// One question to the ledgers at a time.
    asking: tokio::sync::Mutex<()>,
    /// Told whenever something changed that the adapters are shown.
    changed: Notify,
}

/// The source as the contract of the adapters has it.
const fn source_shown(source: Source) -> UpdateSource {
    match source {
        Source::Ledger => UpdateSource::Ledger,
        Source::Folder => UpdateSource::Folder,
    }
}

/// Why the file of a version of the ledger cannot be used, or what installing it needs.
fn usable(
    software: &SoftwareVersion,
    ledger: &Ledger,
    max_size: u64,
) -> Result<(String, u64, ImageDigest), String> {
    let Some(url) = &software.ota_url else {
        return Err(String::from("the vendor entered no update file for it"));
    };
    check_image_url(url, ledger.is_plain_loopback())?;
    let Some(size) = software.ota_file_size else {
        return Err(String::from(
            "the ledger does not state the size of its file",
        ));
    };
    if size > max_size {
        return Err(format!(
            "its file is {size} bytes, more than the limit of {max_size} bytes \
             (`controller.updates.max_image_size`)"
        ));
    }
    let (Some(digest), Some(kind)) = (&software.ota_checksum, software.ota_checksum_type) else {
        return Err(String::from(
            "the ledger does not state the digest of its file",
        ));
    };
    let Some(algorithm) = DigestAlgorithm::from_iana(kind) else {
        return Err(format!(
            "the digest of its file is of a kind ({kind}) that cannot be checked"
        ));
    };
    if digest.len() != algorithm.digest_len() {
        return Err(String::from(
            "the digest of its file has not the length of its kind",
        ));
    }
    Ok((
        url.clone(),
        size,
        ImageDigest {
            algorithm: kind,
            value: digest.clone(),
        },
    ))
}

fn unknown_node(node: u64) -> Failure {
    actor::unknown_node(node)
}

impl Updates {
    /// The updates of a controller, with what the storage says about earlier ones. An
    /// update the storage says was in progress has ended with the service that ran it: it
    /// becomes the last result of its node, as interrupted. What it left in the service's
    /// folder of copies is removed.
    pub(crate) fn load(
        settings: Settings,
        storage: Arc<dyn Storage>,
        controller: Arc<dyn ControllerRunning>,
    ) -> Arc<Self> {
        let cache = cache::Cache::new(settings.cache_dir.clone(), settings.max_cache_size);
        let updates = Self {
            ledger: SoftwareLedger::new(settings.ledgers.clone()),
            cache,
            settings,
            storage,
            controller,
            state: Mutex::default(),
            asking: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
        };
        updates.restore();
        // Only what is there is removed: a service that never installed anything makes no
        // folder.
        if let Err(error) = updates.cache.clear() {
            warn!(%error, "what an earlier update left in the folder for update files cannot be removed");
        }
        Arc::new(updates)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the stored updates. What cannot be read is left out, with a warning.
    fn restore(&self) {
        let stored = match self.storage.load(UPDATES_KEY) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "the results of earlier firmware updates cannot be read");
                return;
            }
        };
        let Ok(Value::Object(record)) = serde_json::from_slice::<Value>(&stored) else {
            warn!(
                "the stored results of earlier firmware updates are not readable and are left out"
            );
            return;
        };
        let mut state = self.state();
        if let Some(Value::Object(last)) = record.get("last") {
            for (node, outcome) in last {
                if let (Ok(node), Some(outcome)) =
                    (node.parse::<u64>(), Outcome::from_json(outcome))
                {
                    state.last.insert(node, outcome);
                }
            }
        }
        let interrupted = record.get("in_progress").and_then(|update| {
            let node = update["node"].as_u64()?;
            let version = u32::try_from(update["version"].as_u64()?).ok()?;
            let source = source_from(update["source"].as_str()?)?;
            Some((node, version, source, update))
        });
        let Some((node, version, source, update)) = interrupted else {
            return;
        };
        let now = unix_seconds(SystemTime::now());
        warn!(
            node,
            version,
            "a firmware update was in progress when the service stopped; it is kept as interrupted \
             and can be asked for again"
        );
        state.last.insert(
            node,
            Outcome {
                version,
                source,
                from_version: update["from_version"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok()),
                started: update["started"].as_u64().unwrap_or(now),
                ended: now,
                end: String::from(UpdateEnd::Interrupted.name()),
                message: String::from(
                    "the service stopped while the update was in progress; what the device runs \
                     now is shown as installed",
                ),
                fault: None,
                runs: None,
            },
        );
        if let Err(error) = self.store(&state) {
            warn!(%error, "the interrupted firmware update cannot be written down");
        }
    }

    /// Writes the update in progress and the last results.
    fn store(&self, state: &State) -> Result<(), matter_rs_engine::StorageError> {
        let last: Map<String, Value> = state
            .last
            .iter()
            .map(|(node, outcome)| (node.to_string(), outcome.to_json()))
            .collect();
        let record = json!({
            "v": 1,
            "in_progress": state.current.as_ref().map(|current| json!({
                "node": current.node,
                "version": current.version,
                "source": current.source.name(),
                "from_version": current.from_version,
                "started": unix_seconds(current.started),
            })),
            "last": last,
        });
        self.storage
            .store(UPDATES_KEY, record.to_string().as_bytes())
    }

    /// Looks at the operator's folder.
    async fn read_folder(&self) {
        let Some(dir) = self.settings.dir.clone() else {
            return;
        };
        let previous = self.state().folder.clone();
        let max_size = self.settings.max_image_size;
        let scanned = tokio::task::spawn_blocking(move || {
            let scan = folder::scan(&dir, &previous, max_size);
            (scan, previous)
        })
        .await;
        let Ok((scan, previous)) = scanned else {
            return;
        };
        for (file, problem) in &scan.problems {
            if !previous.problems.iter().any(|(known, _)| known == file) {
                warn!(file, problem, "an update file of the folder is left out");
            }
        }
        if scan.error.is_some() && scan.error != previous.error {
            warn!(
                error = scan.error.as_deref(),
                "the folder of update files cannot be read"
            );
        }
        if scan != previous {
            self.state().folder = scan;
            self.changed();
        }
    }

    /// What the ledgers have for a product, newer than `above`. What cannot be asked or
    /// read is named in the answer and costs nothing else.
    async fn ask_product(&self, vid: u16, pid: u16, above: u32) -> Answers {
        let mut answers = Answers::default();
        // The versions an earlier ledger has a record of: the later ones need not say it again.
        let mut described: BTreeSet<u32> = BTreeSet::new();
        for ledger in self.ledger.ledgers() {
            let versions = match self.ledger.versions(ledger, vid, pid).await {
                Ok(Some(versions)) => versions,
                Ok(None) => {
                    answers
                        .known
                        .push((ledger.name().to_owned(), Knowledge::NoEntry));
                    continue;
                }
                Err(error) => {
                    answers
                        .problems
                        .push(format!("ledger {}: {error}", ledger.name()));
                    continue;
                }
            };
            let newer = versions
                .iter()
                .rev()
                .filter(|version| **version > above)
                .take(MAX_RECORDS);
            let mut records = Vec::new();
            let mut failing = Duration::ZERO;
            for &version in newer {
                if described.contains(&version) {
                    continue;
                }
                if failing >= MAX_FAILING {
                    records.push(self.unread(ledger, (vid, pid), version));
                    continue;
                }
                let begun = tokio::time::Instant::now();
                records.push(match self.ledger.version(ledger, vid, pid, version).await {
                    Ok(Some(software)) => {
                        described.insert(version);
                        Record::read(ledger, software, self.settings.max_image_size)
                    }
                    Ok(None) => Record::without_details(
                        ledger,
                        version,
                        "the ledger lists it and has no details about it",
                    ),
                    Err(error) => {
                        failing += begun.elapsed();
                        answers.problems.push(format!(
                            "ledger {}: version {version}: {error}",
                            ledger.name()
                        ));
                        self.unread(ledger, (vid, pid), version)
                    }
                });
            }
            answers.known.push((
                ledger.name().to_owned(),
                Knowledge::Versions { above, records },
            ));
        }
        answers
    }

    /// The record of a version that could not be read: what the ledger said about it
    /// earlier, or that it lists the version.
    fn unread(&self, ledger: &Ledger, product: (u16, u16), version: u32) -> Record {
        self.state()
            .products
            .get(&product)
            .and_then(|known| known.earlier(ledger.name(), version))
            .cloned()
            .unwrap_or_else(|| {
                Record::without_details(
                    ledger,
                    version,
                    "the ledger lists it, and what it says about it could not be read",
                )
            })
    }

    /// The lowest version a node of each product runs: what the ledgers are asked above.
    fn products_of(facts: &[NodeFacts]) -> BTreeMap<(u16, u16), u32> {
        let mut products: BTreeMap<(u16, u16), u32> = BTreeMap::new();
        for fact in facts {
            if let Some(product) = fact.product() {
                let version = fact.version.unwrap_or(0);
                products
                    .entry(product)
                    .and_modify(|lowest| *lowest = (*lowest).min(version))
                    .or_insert(version);
            }
        }
        products
    }

    /// Asks the ledgers for these products, one after the other. What could not be asked
    /// keeps what was known of it, and is asked again after the retry time.
    async fn ask_ledgers(&self, products: &BTreeMap<(u16, u16), u32>) {
        let _one_at_a_time = self.asking.lock().await;
        let mut first_error = None;
        for (&(vid, pid), &above) in products {
            let answers = self.ask_product(vid, pid, above).await;
            let now = SystemTime::now();
            let error = answers.error();
            let mut state = self.state();
            let product = state.products.entry((vid, pid)).or_default();
            product.asked = Some(now);
            for (ledger, knowledge) in answers.known {
                product.knowledge.insert(ledger, (knowledge, now));
            }
            product.retry_at = error.is_some().then(|| {
                tokio::time::Instant::now() + self.settings.refresh.min(self.settings.retry)
            });
            if let Some(error) = &error {
                // Once for a failure that repeats itself.
                if product.error.as_ref() != Some(error) {
                    warn!(
                        vendor_id = vid,
                        product_id = pid,
                        %error,
                        "not everything the ledger has about a product's software versions could \
                         be read; what was known before stays, and it is asked again"
                    );
                }
                first_error.get_or_insert_with(|| error.clone());
            }
            product.error = error;
            drop(state);
            // One product after the other: a ledger that is slow for the next one does not
            // hold this one back.
            self.changed();
        }
        self.state().last_check = Some((SystemTime::now(), first_error));
        self.changed();
    }

    /// Keeps the findings current for as long as it runs: the folder is looked at once a
    /// minute, the ledgers are asked now and once per period, for a product they were not
    /// asked for yet within a minute, and for one of which something could not be read once
    /// the retry time has passed.
    pub(crate) async fn run(self: Arc<Self>, service: ControllerService) {
        let mut due = tokio::time::Instant::now();
        loop {
            self.read_folder().await;
            if self.settings.check
                && let Ok(facts) = service.firmware().await
            {
                let now = tokio::time::Instant::now();
                let mut products = Self::products_of(&facts);
                let all = now >= due;
                if !all {
                    let state = self.state();
                    products.retain(|product, lowest| {
                        state
                            .products
                            .get(product)
                            .is_none_or(|known| known.due(*lowest, now))
                    });
                }
                if !products.is_empty() {
                    self.ask_ledgers(&products).await;
                    if all {
                        due = now + self.settings.refresh;
                    }
                }
            }
            tokio::time::sleep(self.settings.tick).await;
        }
    }

    /// What there is for a node, and the update that can be installed.
    fn found(&self, fact: &NodeFacts, state: &State) -> (Availability, Option<Found>) {
        let Some((vid, pid)) = fact.product() else {
            return (Availability::Unknown, None);
        };
        let known = state.products.get(&(vid, pid));
        // Of each ledger what it says about a device that runs this version: one that never
        // answered, or was asked above a higher version only, says nothing.
        let said: Vec<Option<&Knowledge>> = self
            .ledger
            .ledgers()
            .iter()
            .map(|ledger| {
                known
                    .and_then(|product| product.knowledge.get(ledger.name()))
                    .map(|(knowledge, _)| knowledge)
                    .filter(|knowledge| knowledge.covers(fact.version))
            })
            .collect();
        let records: Vec<&Record> = said
            .iter()
            .flatten()
            .flat_map(|knowledge| knowledge.records())
            .collect();
        let listed: Vec<Listed> = records.iter().map(|record| record.listed.clone()).collect();
        let ledger = if !self.settings.check {
            Known::Off
        } else if said
            .iter()
            .flatten()
            .any(|knowledge| matches!(knowledge, Knowledge::Versions { .. }))
        {
            Known::Versions(&listed)
        } else if said.iter().all(Option::is_some) && !said.is_empty() {
            Known::NoEntry
        } else {
            Known::NotAsked
        };
        let images: Vec<&folder::FolderImage> = state
            .folder
            .images
            .iter()
            .filter(|image| {
                let (image_vid, image_pid) =
                    (image.header.vendor_id.raw(), image.header.product_id.raw());
                (image_vid == 0 || image_vid == vid) && (image_pid == 0 || image_pid == pid)
            })
            .collect();
        let stored: Vec<Stored> = images
            .iter()
            .map(|image| Stored {
                version: image.header.software_version,
                min_applicable: image.header.min_applicable_version,
                max_applicable: image.header.max_applicable_version,
            })
            .collect();
        let availability = match choose(fact.version, ledger, &stored) {
            // Nothing newer is known, and a ledger that was not heard may know something.
            Availability::UpToDate if said.iter().any(Option::is_none) => Availability::Unknown,
            decided => decided,
        };
        let found = match &availability {
            Availability::Available {
                version,
                source: Source::Folder,
            } => images
                .iter()
                .find(|image| image.header.software_version == *version)
                .map(|image| Found {
                    version: *version,
                    version_string: Some(image.header.software_version_string.clone())
                        .filter(|text| !text.is_empty()),
                    release_notes: image.header.release_notes_url.clone().and_then(web_address),
                    size: image.size,
                    origin: Origin::Folder {
                        name: image.name.clone(),
                        path: image.path.clone(),
                        header: image.header.clone(),
                    },
                }),
            Availability::Available {
                version,
                source: Source::Ledger,
            } => records
                .iter()
                .filter(|record| record.listed.version == *version)
                .find_map(|record| {
                    // Two ledgers may list the version: the one with a usable file.
                    let software = record.software.as_ref().filter(|_| {
                        record.listed.valid
                            && record.listed.unusable.is_none()
                            && fact.version.is_some_and(|installed| {
                                applies(
                                    installed,
                                    record.listed.min_applicable,
                                    record.listed.max_applicable,
                                )
                            })
                    })?;
                    let (url, size, digest) =
                        usable(software, &record.ledger, self.settings.max_image_size).ok()?;
                    Some(Found {
                        version: *version,
                        version_string: software.version_string.clone(),
                        release_notes: software.release_notes_url.clone(),
                        size,
                        origin: Origin::Ledger {
                            ledger: record.ledger.clone(),
                            url,
                            digest,
                        },
                    })
                }),
            _ => None,
        };
        (availability, found)
    }

    /// The state of a node.
    fn node_json(&self, fact: &NodeFacts, state: &State) -> Value {
        let (availability, found) = self.found(fact, state);
        // A device without the requestor cluster takes nothing, whatever there is.
        let supported = fact.requestor != Some(false);
        let found = found.filter(|_| supported);
        let product = fact
            .product()
            .and_then(|product| state.products.get(&product));
        json!({
            "node": fact.node,
            "label": fact.label,
            "state": fact.state,
            "vendor_id": fact.vendor_id,
            "product_id": fact.product_id,
            "installed": {
                "version": fact.version,
                "version_string": fact.version_string,
            },
            "updatable": fact.requestor,
            "availability": if supported { availability.name() } else { "not-supported" },
            "found": found.as_ref().map(Found::to_json),
            "newer": match &availability {
                Availability::NewerWithoutFile { version, reason } => {
                    Some(json!({ "version": version, "reason": reason }))
                }
                _ => None,
            },
            "checked": product.and_then(|product| product.asked).map(|time| json!({
                "time": unix_seconds(time),
                "error": product.and_then(|product| product.error.clone()),
            })),
            "known_since": product
                .and_then(Product::known_since)
                .map(unix_seconds),
            "update": state
                .current
                .as_ref()
                .filter(|current| current.node == fact.node)
                .map(Current::to_json),
            "last": state.last.get(&fact.node).map(Outcome::to_json),
        })
    }

    /// Says that something changed that the adapters are shown.
    pub(super) fn changed(&self) {
        self.changed.notify_one();
    }

    /// The firmware of a node as the adapters see it; `None` for a device that takes no
    /// updates, or of which that is not known yet.
    fn shown(&self, fact: &NodeFacts, state: &State) -> Option<FirmwareUpdate> {
        fact.requestor.filter(|takes| *takes)?;
        let (availability, found) = self.found(fact, state);
        let availability = match (availability, found) {
            (_, Some(found)) => UpdateAvailability::Available(FoundUpdate {
                source: source_shown(found.source()),
                version: FirmwareVersion {
                    number: found.version,
                    text: found.version_string,
                },
                size: found.size,
                release_notes: found.release_notes,
            }),
            (Availability::UpToDate, None) => UpdateAvailability::UpToDate,
            (Availability::NoInformation, None) => UpdateAvailability::NoInformation,
            (Availability::NewerWithoutFile { version, reason }, None) => {
                UpdateAvailability::NewerWithoutFile { version, reason }
            }
            // An update without what installing it needs is not offered.
            (Availability::Unknown | Availability::Available { .. }, None) => {
                UpdateAvailability::Unknown
            }
        };
        Some(FirmwareUpdate {
            installed: fact.version.map(|number| FirmwareVersion {
                number,
                text: fact.version_string.clone(),
            }),
            availability,
            error: fact
                .product()
                .and_then(|product| state.products.get(&product))
                .and_then(|product| product.error.clone()),
            running: state
                .current
                .as_ref()
                .filter(|current| current.node == fact.node)
                .map(|current| RunningUpdate {
                    version: current.version,
                    source: source_shown(current.source),
                    step: current.step(),
                    percent: current.percent(),
                    started: unix_seconds(current.started),
                }),
            last: state.last.get(&fact.node).map(|last| EndedUpdate {
                version: last.version,
                source: source_shown(last.source),
                from_version: last.from_version,
                started: last.started,
                ended: last.ended,
                end: last.end.clone(),
                message: last.message.clone(),
            }),
        })
    }

    /// Shows the adapters what is known of the firmware of these nodes.
    pub(super) fn show(&self, hub: &ControlledHub, facts: &[NodeFacts]) {
        let shown: Vec<_> = {
            let state = self.state();
            facts
                .iter()
                .map(|fact| (NodeId::new(fact.node), self.shown(fact, &state)))
                .collect()
        };
        for (node, update) in shown {
            hub.update(node, update);
        }
    }

    /// Shows the adapters every change for as long as the controller runs.
    pub(crate) async fn run_shown(
        self: Arc<Self>,
        service: ControllerService,
        hub: Arc<ControlledHub>,
    ) {
        loop {
            self.changed.notified().await;
            match service.firmware().await {
                Ok(facts) => self.show(&hub, &facts),
                // A controller that is busy is asked again; one that ended answers no more.
                Err(failure) if failure.code == ErrorCode::Timeout => self.changed(),
                Err(_) => return,
            }
        }
    }

    /// Everything: every node, the update in progress, the ledgers, the folder, the limits.
    fn overview(&self, facts: &[NodeFacts]) -> Value {
        let state = self.state();
        let nodes: Vec<Value> = facts
            .iter()
            .map(|fact| self.node_json(fact, &state))
            .collect();
        json!({
            "nodes": nodes,
            "in_progress": state.current.as_ref().map(|current| current.node),
            "ledger": {
                "check": self.settings.check,
                "ledgers": self
                    .settings
                    .ledgers
                    .iter()
                    .map(Ledger::name)
                    .collect::<Vec<_>>(),
                "refresh_s": self.settings.refresh.as_secs(),
                "last_check": state.last_check.as_ref().map(|(time, error)| json!({
                    "time": unix_seconds(*time),
                    "error": error,
                })),
            },
            "folder": self.settings.dir.as_ref().map(|dir| json!({
                "path": dir.display().to_string(),
                "images": state.folder.images.len(),
                "problems": state
                    .folder
                    .problems
                    .iter()
                    .map(|(file, problem)| json!({ "file": file, "problem": problem }))
                    .collect::<Vec<_>>(),
                "error": state.folder.error,
            })),
            "limits": {
                "max_image_size": self.settings.max_image_size,
                "max_cache_size": self.settings.max_cache_size,
            },
        })
    }

    /// The updates of every node, with the folder as it is now.
    pub(crate) async fn list(&self, service: &ControllerService) -> Result<Value, Failure> {
        let facts = service.firmware().await?;
        self.read_folder().await;
        Ok(self.overview(&facts))
    }

    /// The update of one node, with the folder as it is now.
    pub(crate) async fn status(
        &self,
        service: &ControllerService,
        node: u64,
    ) -> Result<Value, Failure> {
        let facts = service.firmware().await?;
        let fact = facts
            .iter()
            .find(|fact| fact.node == node)
            .ok_or_else(|| unknown_node(node))?;
        self.read_folder().await;
        Ok(self.node_json(fact, &self.state()))
    }

    /// Asks the ledgers and reads the folder now: for one node, or for every node. The
    /// answer is that node, or everything. A ledger that cannot be asked is no failure of
    /// the request: the answer says so, with what was known before.
    pub(crate) async fn check(
        &self,
        service: &ControllerService,
        node: Option<u64>,
    ) -> Result<Value, Failure> {
        let facts = service.firmware().await?;
        let asked_for: Vec<NodeFacts> = match node {
            None => facts.clone(),
            Some(node) => vec![
                facts
                    .iter()
                    .find(|fact| fact.node == node)
                    .cloned()
                    .ok_or_else(|| unknown_node(node))?,
            ],
        };
        self.read_folder().await;
        if self.settings.check {
            let products = Self::products_of(&asked_for);
            if tokio::time::timeout(CHECK_TIMEOUT, self.ask_ledgers(&products))
                .await
                .is_err()
            {
                return Err(Failure::new(
                    ErrorCode::Timeout,
                    format!(
                        "the ledger did not answer within {} seconds; what was learned until \
                         then is kept",
                        CHECK_TIMEOUT.as_secs()
                    ),
                ));
            }
        }
        Ok(match asked_for.as_slice() {
            [fact] if node.is_some() => self.node_json(fact, &self.state()),
            _ => self.overview(&facts),
        })
    }

    /// Installs `version` on `node`: the one entry point for every interface. Answers at
    /// once with the node as its update begins; the update goes on in a task of its own.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::UnknownNode`]; [`ErrorCode::UpdateInProgress`] while another update is in
    /// progress; [`ErrorCode::UpdateNotFound`] unless `version` is the update found for the
    /// node now; [`ErrorCode::Storage`] when it cannot be written down that the update is in
    /// progress, in which case nothing was begun.
    pub(crate) async fn install(
        self: &Arc<Self>,
        service: &ControllerService,
        node: u64,
        version: u32,
    ) -> Result<Value, Failure> {
        self.begin(service, node, version)
            .await
            .map(|(answer, _)| answer)
    }

    /// Installs as [`install`](Self::install) does, for an adapter: the answer comes when
    /// the update has ended, and only an update that was installed is a success.
    pub(super) async fn install_and_wait(
        self: Arc<Self>,
        service: ControllerService,
        node: NodeId,
        version: u32,
    ) -> Result<(), SetError> {
        let begun = self.begin(&service, node.raw(), version).await;
        // Nothing of the controller is held while the update runs.
        drop((self, service));
        let (_, done) = begun.map_err(|failure| match failure.code {
            ErrorCode::UnknownNode => SetError::UnknownDevice,
            _ => SetError::Failed(failure.message),
        })?;
        match done.await {
            Ok(outcome) if outcome.end == UPDATED => Ok(()),
            Ok(outcome) => Err(SetError::Failed(format!(
                "the update ended as {}: {}",
                outcome.end, outcome.message
            ))),
            Err(_) => Err(SetError::NotRunning),
        }
    }

    /// Begins an installation: the answer for whoever asked, and where its end is told.
    async fn begin(
        self: &Arc<Self>,
        service: &ControllerService,
        node: u64,
        version: u32,
    ) -> Result<(Value, oneshot::Receiver<Outcome>), Failure> {
        let facts = service.firmware().await?;
        let fact = facts
            .iter()
            .find(|fact| fact.node == node)
            .ok_or_else(|| unknown_node(node))?;
        self.read_folder().await;
        let (done, ended) = oneshot::channel();
        let (plan, answer) = {
            let mut state = self.state();
            if let Some(current) = &state.current {
                return Err(Failure::new(
                    ErrorCode::UpdateInProgress,
                    format!(
                        "an update of node {} to version {} is in progress; there is one at a \
                         time, and none is queued",
                        current.node, current.version
                    ),
                )
                .with("node", json!(current.node))
                .with("version", json!(current.version)));
            }
            let (availability, found) = self.found(fact, &state);
            if fact.requestor == Some(false) {
                return Err(Failure::new(
                    ErrorCode::UpdateNotFound,
                    format!("node {node} takes no updates over Matter"),
                )
                .with("node", json!(node))
                .with("availability", json!("not-supported")));
            }
            let Some(found) = found.filter(|found| found.version == version) else {
                let message = match &availability {
                    Availability::Available { version: is, .. } => format!(
                        "version {version} is not the update found for node {node}: that is \
                         version {is}"
                    ),
                    other => format!(
                        "no update is found for node {node} ({}); nothing is installed",
                        other.name()
                    ),
                };
                return Err(Failure::new(ErrorCode::UpdateNotFound, message)
                    .with("node", json!(node))
                    .with("availability", json!(availability.name())));
            };
            // Not while the service is being replaced: its restart would cut the transfer.
            if !self.settings.turn.device_begins() {
                return Err(Failure::new(
                    ErrorCode::UpdateInProgress,
                    "the service is installing an update of itself and will restart; no \
                     update of a device begins until that has ended",
                ));
            }
            let cancel = Arc::new(Cancel::default());
            state.current = Some(Current {
                node,
                version,
                source: found.source(),
                from_version: fact.version,
                started: SystemTime::now(),
                phase: Phase::Staging,
                download: None,
                transfer: None,
                waiting: None,
                cancel: Arc::clone(&cancel),
            });
            // Written down before anything is touched, so that a service that stops in
            // between knows after its restart.
            if let Err(error) = self.store(&state) {
                state.current = None;
                self.settings.turn.device_ended();
                return Err(Failure::new(
                    ErrorCode::Storage,
                    format!(
                        "the update was not begun: it cannot be written down that it is in \
                         progress: {error}"
                    ),
                ));
            }
            info!(
                node,
                version,
                source = found.source().name(),
                "firmware update begins"
            );
            (
                Plan {
                    node,
                    found,
                    cancel,
                    done,
                },
                self.node_json(fact, &state),
            )
        };
        self.changed();
        tokio::spawn(Arc::clone(self).carry_out(plan));
        Ok((answer, ended))
    }

    /// Changes the update in progress, when it is the one of `node`.
    fn update_current(&self, node: u64, change: impl FnOnce(&mut Current)) {
        if let Some(current) = self
            .state()
            .current
            .as_mut()
            .filter(|current| current.node == node)
        {
            let before = (current.step(), current.percent());
            change(current);
            // The adapters are shown the step and whole percents, not every block.
            if before != (current.step(), current.percent()) {
                self.changed();
            }
        }
    }

    /// Copies the image into the service's folder: the path of the complete copy, or how
    /// the update ends instead.
    async fn stage(&self, plan: &Plan) -> Result<PathBuf, Ended> {
        let size = plan.found.size;
        let node = plan.node;
        match &plan.found.origin {
            Origin::Folder { path, header, .. } => {
                let (cache, source) = (self.cache.clone(), path.clone());
                let copied = tokio::task::spawn_blocking(move || {
                    let mut partial = cache.begin(size)?;
                    partial.copy_from(&source)?;
                    partial.finish()
                })
                .await
                .map_err(|error| Ended::own("file-refused", error.to_string()))?
                .map_err(|error| {
                    Ended::own(
                        "file-refused",
                        format!("the file of the folder could not be copied: {error}"),
                    )
                })?;
                // The copy is what was looked at: the owner may have replaced the file.
                let image = FileImage::open(&copied).map_err(|error| {
                    Ended::own("file-refused", format!("the copy cannot be read: {error}"))
                })?;
                match ImageHeader::read(&image).await {
                    Ok(read) if read == *header => Ok(copied),
                    Ok(_) => Err(Ended::own(
                        "file-refused",
                        "the file of the folder changed since it was looked at; check for \
                         updates again",
                    )),
                    Err(fault) => Err(Ended {
                        end: "file-refused",
                        message: format!("the copy is no image: {fault}"),
                        fault: Some(fault.name()),
                        runs: None,
                    }),
                }
            }
            Origin::Ledger { ledger, url, .. } => {
                let cache = self.cache.clone();
                let mut partial = tokio::task::spawn_blocking(move || cache.begin(size))
                    .await
                    .map_err(|error| Ended::own("download-failed", error.to_string()))?
                    .map_err(|error| Ended::own("download-failed", error.to_string()))?;
                self.update_current(node, |current| current.download = Some((0, size)));
                let mut done = 0_u64;
                let mut sink = |piece: &[u8]| {
                    partial.write(piece)?;
                    done += piece.len() as u64;
                    self.update_current(node, |current| current.download = Some((done, size)));
                    Ok(())
                };
                let fetched = tokio::select! {
                    fetched = self.ledger.download(ledger, url, size, &mut sink) => fetched,
                    () = plan.cancel.notify.notified() => {
                        return Err(Ended::own(
                            UpdateEnd::Cancelled.name(),
                            "the update was cancelled while its file was downloaded",
                        ));
                    }
                };
                fetched.map_err(|error| {
                    Ended::own(
                        "download-failed",
                        format!("the file could not be downloaded: {error}"),
                    )
                })?;
                partial.finish().map_err(|error| {
                    Ended::own(
                        "file-refused",
                        format!("the downloaded file is not what the ledger states: {error}"),
                    )
                })
            }
        }
    }

    /// Carries an update out and writes down how it ended.
    async fn carry_out(self: Arc<Self>, plan: Plan) {
        let ended = self.attempt(&plan).await;
        let cache = self.cache.clone();
        match tokio::task::spawn_blocking(move || cache.clear()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                warn!(%error, "the copy of the update file cannot be removed");
            }
            Err(error) => warn!(%error, "the copy of the update file cannot be removed"),
        }
        let mut state = self.state();
        // However it ended: the service may be replaced again.
        self.settings.turn.device_ended();
        let Some(current) = state.current.take() else {
            return;
        };
        info!(
            node = plan.node,
            version = plan.found.version,
            end = ended.end,
            "firmware update ended: {}",
            ended.message
        );
        let outcome = Outcome {
            version: current.version,
            source: current.source,
            from_version: current.from_version,
            started: unix_seconds(current.started),
            ended: unix_seconds(SystemTime::now()),
            end: String::from(ended.end),
            message: ended.message,
            fault: ended.fault.map(String::from),
            runs: ended.runs,
        };
        state.last.insert(plan.node, outcome.clone());
        if let Err(error) = self.store(&state) {
            warn!(%error, "the result of the firmware update cannot be written down");
        }
        drop(state);
        self.changed();
        // Nobody waits for it when it was asked for over the command line or the API.
        let _ = plan.done.send(outcome);
    }

    async fn attempt(&self, plan: &Plan) -> Ended {
        let cancelled = || {
            Ended::own(
                UpdateEnd::Cancelled.name(),
                "the update was cancelled before the device was told about it",
            )
        };
        let copy = match self.stage(plan).await {
            Ok(copy) => copy,
            Err(ended) => return ended,
        };
        let image = match FileImage::open(&copy) {
            Ok(image) => image,
            Err(error) => {
                return Ended::own("file-refused", format!("the copy cannot be read: {error}"));
            }
        };
        // From here on a cancellation goes to the engine; one that came before ends here.
        self.update_current(plan.node, |current| current.phase = Phase::Engine(None));
        if plan.cancel.requested.load(Ordering::SeqCst) {
            return cancelled();
        }
        let mut request = UpdateRequest::new(plan.found.version, Arc::new(image));
        if let Origin::Ledger { digest, .. } = &plan.found.origin {
            request.file_digest = Some(digest.clone());
        }
        match self
            .controller
            .update(NodeId::new(plan.node), request)
            .await
        {
            Ok(end) => Ended::engine(&end),
            Err(error) => Ended::own("not-started", actor::engine_failure(&error).message),
        }
    }

    /// Cancels the update of `node` and answers with the node afterwards.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::NoUpdate`] when no update of the node is in progress,
    /// [`ErrorCode::UpdateNotCancellable`] once the device was told to apply the image.
    pub(crate) async fn cancel(
        &self,
        service: &ControllerService,
        node: u64,
    ) -> Result<Value, Failure> {
        let in_engine = {
            let state = self.state();
            let Some(current) = state.current.as_ref().filter(|c| c.node == node) else {
                return Err(Failure::new(
                    ErrorCode::NoUpdate,
                    format!("no update of node {node} is in progress"),
                )
                .with("node", json!(node)));
            };
            // Under the lock the phase is read under: the task that carries the update out
            // sees the request before it hands the image to the engine, or the engine is
            // told.
            current.cancel.requested.store(true, Ordering::SeqCst);
            current.cancel.notify.notify_one();
            current.phase != Phase::Staging
        };
        let is_current = || {
            self.state()
                .current
                .as_ref()
                .is_some_and(|current| current.node == node)
        };
        if in_engine {
            for _ in 0..CANCEL_TRIES {
                match self.controller.cancel_update(NodeId::new(node)).await {
                    Ok(()) => break,
                    // The engine has not begun it yet, or it has just ended.
                    Err(EngineError::NoUpdate(_)) => {
                        if !is_current() {
                            break;
                        }
                        tokio::time::sleep(CANCEL_RETRY).await;
                    }
                    Err(EngineError::UpdateNotCancellable(_)) => {
                        return Err(Failure::new(
                            ErrorCode::UpdateNotCancellable,
                            format!(
                                "node {node} was told to apply its update already; that cannot \
                                 be taken back"
                            ),
                        )
                        .with("node", json!(node)));
                    }
                    Err(error) => return Err(actor::engine_failure(&error)),
                }
            }
        }
        // The answer shows the end, when it comes soon.
        for _ in 0..CANCEL_TRIES {
            if !is_current() {
                break;
            }
            tokio::time::sleep(CANCEL_RETRY).await;
        }
        self.status(service, node).await
    }

    /// Takes what the engine reports about the update in progress.
    pub(super) fn engine_event(&self, event: &ControllerEvent) {
        match event {
            ControllerEvent::UpdateStep { node, step } => {
                self.update_current(node.raw(), |current| {
                    current.phase = Phase::Engine(Some(*step));
                    current.waiting = None;
                });
            }
            ControllerEvent::UpdateProgress { node, sent, size } => {
                self.update_current(node.raw(), |current| {
                    current.transfer = Some((*sent, *size));
                });
            }
            ControllerEvent::UpdateDelayed { node, state, .. } => {
                self.update_current(node.raw(), |current| {
                    current.waiting = Some(state.name());
                });
            }
            _ => {}
        }
    }

    /// Forgets a node that was removed: its last result goes with it.
    pub(super) fn node_removed(&self, node: u64) {
        let mut state = self.state();
        if state.last.remove(&node).is_some()
            && let Err(error) = self.store(&state)
        {
            warn!(%error, "the result of a removed node's firmware update cannot be deleted");
        }
        if let Some(current) = state.current.as_ref().filter(|c| c.node == node) {
            // An update that is being prepared ends here; one the engine runs ends with
            // the node.
            current.cancel.requested.store(true, Ordering::SeqCst);
            current.cancel.notify.notify_one();
        }
    }
}
