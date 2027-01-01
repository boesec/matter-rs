//! Updates of the service itself over Matter: when a provider is asked, whose confirmation
//! counts, what is done with an image, and how the service learns what became of it.
//!
//! The engine holds the conversations with a provider and serves the cluster the
//! administrators look at (`matter_rs_engine::SelfUpdate`); the update helper of the package
//! (`matter-rs-update`, root) checks the signature of an image and installs it. This module
//! is what is between the two. **It never changes the program**: all it can do is put a
//! file where the helper looks, and the helper trusts nothing the service says.
//!
//! # Two switches
//!
//! The node is an OTA requestor only when the `[self_update]` section is enabled **and** the
//! helper says in its status file that it is switched on and can install here
//! ([`decide`]). Otherwise the service runs as it always did, says why in its log and to
//! whoever asks ([`Off`]), and nothing of this module but that answer exists at run time.
//!
//! # One update at a time
//!
//! 1. **Ask.** A provider that announces itself is asked at once; the default providers the
//!    ecosystems wrote are asked a short while after the start and then once a day
//!    (`self_update.check`), and when `matter-rs self-update check` says so. A provider that
//!    is busy is asked again when it said, a minute or two later at the earliest. A round
//!    ends at the first offer; the providers it did not get to keep their time and are
//!    asked first in the next round, which comes right after the offer has ended, or at
//!    the next daily check while the offer waits for its confirmation.
//! 2. **Consent.** With `confirm = "administrator"` the provider is told that the node
//!    cannot ask anybody, so it offers only what its own user agreed to, and the offer is
//!    the confirmation. With `confirm = "local"` the provider is told that the node asks
//!    itself, and an offer is only shown ([`Stage::WaitingForConsent`]) unless a window is
//!    open (`allow`, some minutes) or exactly this version was asked for (`install`). An
//!    `install` asks the provider again: when it offers another version by then, nothing is
//!    installed and the new offer is the one that is shown.
//! 3. **Download** into `offer.part` ([`files`]); the engine checks the image against the
//!    offer as it arrives.
//! 4. **Check** ([`image`]): signature as far as this build can judge it, version,
//!    architecture, way back, package digest.
//! 5. **Ask to apply.** The provider says: now, later (asked again, for a day at most), or
//!    not at all (the image is thrown away).
//! 6. **Hand over.** What the service must know after its restart is written down
//!    (`pending.json`), then the image gets the name the helper waits for. From here on the
//!    helper decides; the service watches the helper's status.
//! 7. **After the restart** the new version writes its sign of life (`alive`, with the nonce
//!    of the helper's status), and once the helper has committed the update it tells the
//!    provider that it runs the new version. When the helper went back, refused or gave up,
//!    the node says so to its administrators (`RollingBack`, then `Idle` with a failure) and
//!    the reason is shown.
//!
//! `cancel` ends whatever is going on, in every state, and closes the window. Only an image
//! the helper has taken cannot be taken back; the answer says so.
//!
//! # Fabric indexes are used again
//!
//! A provider is named by the index of its fabric on this node, and an index is given to
//! the next fabric once its fabric is removed. Whatever outlives the moment it was learned
//! in, the offer that waits for a confirmation and the record of an update that was handed
//! over, therefore keeps what identifies the fabric ([`files::FabricIdentity`]) and is
//! dropped when the index stands for another fabric by the time it is used. An attempt
//! notes who offered when the offer comes, and compares it before every later question to
//! the provider and before the hand-over. No token of one ecosystem is ever sent to another.
//!
//! # Together with the updates of devices
//!
//! In controller mode the same node gives its devices their updates. The two never overlap
//! where it would hurt ([`crate::update_turn`]): an image is handed over only when no
//! device is being updated, and no device update begins from then until the outcome is
//! known.
//!
//! # Secrets
//!
//! The update token of an offer is one here: it is kept in `pending.json` (for the user of
//! the service alone) and in memory, and it is in no log line, no answer and no `Debug`
//! output. Offers are never formatted as a whole.

pub(crate) mod files;
pub(crate) mod helper;
pub(crate) mod image;
pub(crate) mod outward;

#[cfg(unix)]
pub(crate) mod cli;
#[cfg(unix)]
pub(crate) mod request;
pub(crate) mod wire;
// On Linux only, like the update helper the service works with.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::{EndedServiceUpdate, ServiceUpdateHub, SoftwareVersion};
use matter_rs_config::{SelfUpdateConfig, UpdateConfirmation};
use matter_rs_engine::{
    AppliedUpdate, ApplyAnswer, BoxFuture, Error, Event, FabricInfo, FetchEnd, ProviderAnswer,
    RequestorState, Secret, SelfUpdate, StateReason, UpdateOffer, UpdateProvider,
};
use matter_rs_update_image::{Architecture, Trust};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use self::files::{FabricIdentity, Pending, Spool};
use self::helper::HelperStatus;
use self::outward::{Counted, Download, Outward};
pub(crate) use self::wire::{Refusal, RefusalKind, Request};
use crate::update_turn::Turn;

/// The running node, as far as an update of the service needs it.
pub(crate) trait Node: Send + Sync + 'static {
    /// The node as one that takes updates.
    fn side(&self) -> &dyn SelfUpdate;
    /// The next event about providers ([`Event::UpdateProviderAnnounced`],
    /// [`Event::UpdateProvidersChanged`]); an error once the node has stopped.
    fn next_signal(&self) -> BoxFuture<'_, Result<Event, Error>>;
    /// The fabrics the node is on.
    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>>;
}

/// The times of an update.
#[derive(Debug, Clone)]
pub(crate) struct Times {
    /// How long after the start, or after it was written, a default provider is first asked.
    pub(crate) first_check: Duration,
    /// How often a default provider is asked.
    pub(crate) check_every: Duration,
    /// How soon a provider that could not be reached is asked again.
    pub(crate) unreachable_retry: Duration,
    /// The shortest wait before a provider that was busy is asked again.
    pub(crate) busy_retry: Duration,
    /// The shortest wait before a provider that said "not yet" is asked again whether the
    /// image may be applied, and the wait after a question it did not answer.
    pub(crate) apply_retry: Duration,
    /// How long a provider may say "not yet" before the image is thrown away.
    pub(crate) apply_patience: Duration,
    /// How long the helper has to take an image that was handed over.
    pub(crate) helper_patience: Duration,
    /// How often the helper's status is read while an image is with the helper.
    pub(crate) helper_poll: Duration,
    /// How often the hand-over looks whether the update of a device has ended.
    pub(crate) turn_poll: Duration,
    /// How long after a message the provider did not take it is sent again.
    pub(crate) notify_retry: Duration,
    /// How long `allow` opens the window for when it is not said.
    pub(crate) allow: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            first_check: Duration::from_secs(2 * 60),
            check_every: Duration::from_secs(24 * 60 * 60),
            unreachable_retry: Duration::from_secs(60 * 60),
            busy_retry: Duration::from_secs(120),
            apply_retry: Duration::from_secs(120),
            apply_patience: Duration::from_secs(24 * 60 * 60),
            helper_patience: Duration::from_secs(10 * 60),
            helper_poll: Duration::from_secs(2),
            turn_poll: Duration::from_secs(30),
            notify_retry: Duration::from_secs(60),
            allow: Duration::from_secs(15 * 60),
        }
    }
}

/// The longest window `allow` opens, in minutes: a day.
pub(crate) const MAX_ALLOW_MINUTES: u32 = 24 * 60;

/// How many questions about applying an image may go unanswered before it is thrown away.
const APPLY_MISSES: u32 = 3;

/// How often the provider is told that the new version runs before that is given up.
const NOTIFY_ATTEMPTS: u32 = 3;

/// What an update of the service is carried out with.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// Whose confirmation an installation needs.
    pub(crate) confirm: UpdateConfirmation,
    /// Whether the default providers are asked once a day.
    pub(crate) check: bool,
    /// The largest image that is downloaded, in bytes.
    pub(crate) max_image_size: u64,
    /// The software version that runs, the number.
    pub(crate) running: u32,
    /// The version that runs, as the package and the helper name it.
    pub(crate) version_text: String,
    /// The architecture of this build.
    pub(crate) arch: Architecture,
    /// The keys this build trusts: the release keys. Only tests have others.
    pub(crate) trust: Trust<'static>,
    /// The files of the update.
    pub(crate) spool: Spool,
    /// The status file of the helper.
    pub(crate) helper_status: PathBuf,
    /// The times.
    pub(crate) times: Times,
    /// What the adapters see of the updates.
    pub(crate) hub: Option<Arc<ServiceUpdateHub>>,
}

impl Settings {
    /// The settings of the configuration, for a service with this state directory and this
    /// architecture.
    pub(crate) fn configured(
        config: &SelfUpdateConfig,
        state_dir: &std::path::Path,
        arch: Architecture,
    ) -> Self {
        Self {
            confirm: config.confirm,
            check: config.check,
            max_image_size: config.max_image_size,
            running: crate::identity::SOFTWARE_VERSION,
            version_text: package_version(),
            arch,
            trust: Trust::release(),
            spool: Spool::in_state_dir(state_dir),
            helper_status: helper::status_path(),
            times: Times::default(),
            hub: None,
        }
    }
}

/// The version of this program as its package spells it: what the update helper compares
/// the sign of life and its own records with.
fn package_version() -> String {
    matter_rs_update_image::package_version_of(env!("CARGO_PKG_VERSION"))
}

/// Why the node takes no updates of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Off {
    /// The `[self_update]` section does not switch it on.
    NotConfigured,
    /// There is no status file of the helper: it is not installed, or never ran.
    NoHelper,
    /// The status file of the helper cannot be read.
    HelperUnreadable(String),
    /// The helper is not switched on.
    HelperNotEnabled,
    /// The helper cannot install here.
    HelperNotReady(Option<String>),
    /// There are no packages for the system of this build: another system than Linux, or
    /// an architecture nothing is released for.
    NoPackages,
    /// The node that runs does not take updates, whatever was asked of its engine.
    NoRequestor,
    /// The helper takes offers from another directory than the one this service puts them
    /// into: the service runs with another state directory than the package's. With the
    /// directory the helper named, when it named one.
    OtherStateDir(Option<String>),
}

impl Off {
    /// The fixed name of the reason, for interfaces.
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::NotConfigured => "not-configured",
            Self::NoHelper => "helper-not-installed",
            Self::HelperUnreadable(_) => "helper-status-unreadable",
            Self::HelperNotEnabled => "helper-not-enabled",
            Self::HelperNotReady(_) => "helper-not-ready",
            Self::NoPackages => "no-packages",
            Self::NoRequestor => "no-requestor",
            Self::OtherStateDir(_) => "other-state-directory",
        }
    }

    /// The reason in a sentence, for people.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NotConfigured => String::from(
                "updates of matter-rs itself are not switched on (`[self_update] enabled`)",
            ),
            Self::NoHelper => String::from(
                "the update helper is not installed or never ran: it has written no status",
            ),
            Self::HelperUnreadable(why) => {
                format!("the status of the update helper cannot be read: {why}")
            }
            Self::HelperNotEnabled => String::from(
                "the update helper is not switched on: `sudo matter-rs-update enable` does \
                 that, and the service takes updates from its next start on",
            ),
            Self::HelperNotReady(Some(why)) => {
                format!("the update helper cannot install an update here: {why}")
            }
            Self::HelperNotReady(None) => {
                String::from("the update helper cannot install an update here")
            }
            Self::NoPackages => String::from("there are no packages of matter-rs for this system"),
            Self::NoRequestor => String::from("the node that runs takes no updates"),
            Self::OtherStateDir(Some(watched)) => format!(
                "the update helper takes images from {watched} only, and this service keeps \
                 its state elsewhere (`state.dir`): it would hand its images to nobody"
            ),
            Self::OtherStateDir(None) => String::from(
                "the update helper does not say where it takes images from, so this service \
                 cannot tell whether its state directory is the one",
            ),
        }
    }
}

/// Whether the node is to take updates of the service: what the configuration says, and
/// what the helper says in its status file.
///
/// # Errors
///
/// Why not.
pub(crate) fn decide(
    config: &SelfUpdateConfig,
    status: &helper::Read,
    spool: &std::path::Path,
) -> Result<(), Off> {
    if !config.enabled {
        return Err(Off::NotConfigured);
    }
    if image::this_architecture().is_none() {
        return Err(Off::NoPackages);
    }
    let status = match status {
        helper::Read::Missing => return Err(Off::NoHelper),
        helper::Read::Unreadable(why) => return Err(Off::HelperUnreadable(why.clone())),
        helper::Read::Status(status) => status,
    };
    if !status.enabled {
        return Err(Off::HelperNotEnabled);
    }
    if !status.ready {
        return Err(Off::HelperNotReady(status.not_ready.clone()));
    }
    // The helper takes images from one fixed directory, which no configuration of the
    // service changes. Compared by their parts: a trailing separator makes no difference,
    // a link does.
    if status.offers.as_deref().map(std::path::Path::new) != Some(spool) {
        return Err(Off::OtherStateDir(status.offers.clone()));
    }
    Ok(())
}

/// What the service found out about updates of itself before its node starts.
#[derive(Debug)]
pub(crate) struct Plan {
    /// Whether the node is to take updates, or why not.
    decision: Result<(), Off>,
    /// What the helper said.
    status: Option<HelperStatus>,
}

impl Plan {
    /// Reads the helper's status and decides; why the node takes no updates although the
    /// configuration asks for them is said in the log, once.
    pub(crate) fn at_start(config: &SelfUpdateConfig, state_dir: &std::path::Path) -> Self {
        let read = helper::read(&helper::status_path());
        let decision = decide(config, &read, &Spool::in_state_dir(state_dir).path(""));
        match &decision {
            Ok(()) => info!("self-update: the node takes updates of matter-rs over Matter"),
            Err(Off::NotConfigured) => {}
            Err(off) => warn!(
                reason = off.name(),
                "self-update: the node takes no updates of matter-rs: {}",
                off.message()
            ),
        }
        Self {
            decision,
            status: read.status(),
        }
    }

    /// Whether the engine is to make its node one that takes updates.
    pub(crate) const fn takes_updates(&self) -> bool {
        self.decision.is_ok()
    }

    /// Begins on the node that runs now: the sign of life of a version on trial is written,
    /// and the updates start when the node takes them. `node` is the running node as one
    /// that takes updates, when it is one.
    pub(crate) fn begin(
        self,
        config: &SelfUpdateConfig,
        state_dir: &std::path::Path,
        node: Option<Arc<dyn Node>>,
        turn: Turn,
        hub: Option<Arc<ServiceUpdateHub>>,
    ) -> SelfUpdates {
        // Whatever else is the case: a helper that watches this version is answered. It
        // goes back to the version before otherwise.
        if config.enabled
            && let Some(status) = &self.status
        {
            answer_trial(&Spool::in_state_dir(state_dir), status, &package_version());
        }
        let off = match (self.decision, node, image::this_architecture()) {
            (Ok(()), Some(node), Some(arch)) => {
                return SelfUpdates::start(
                    node,
                    Settings {
                        hub,
                        ..Settings::configured(config, state_dir, arch)
                    },
                    turn,
                );
            }
            (Err(off), _, _) => off,
            (Ok(()), None, _) => Off::NoRequestor,
            (Ok(()), Some(_), None) => Off::NoPackages,
        };
        if let Some(hub) = hub {
            hub.set(outward::off(&off, config));
        }
        SelfUpdates::off(off, config)
    }
}

/// Writes the sign of life when the helper is installing, or watching, exactly the version
/// that runs: the answer to the attempt with the nonce of the helper's status. Whether it
/// was written.
pub(crate) fn answer_trial(spool: &Spool, status: &HelperStatus, version_text: &str) -> bool {
    let Some(nonce) = status
        .nonce
        .as_deref()
        .filter(|_| status.installs(version_text))
    else {
        return false;
    };
    match spool.write_alive(nonce, version_text) {
        Ok(()) => true,
        Err(error) => {
            warn!(
                %error,
                "self-update: the sign of life for the update helper cannot be written; the \
                 helper will go back to the version before"
            );
            false
        }
    }
}

/// The request an interface names by an operation and the members of a JSON object: the
/// management API's way of asking.
///
/// # Errors
///
/// [`RefusalKind::Invalid`] for what is no request.
#[cfg(feature = "mgmt-api")]
pub(crate) fn request_from(
    op: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<Request, Refusal> {
    let invalid = |message: &str| Refusal::new(RefusalKind::Invalid, message);
    match op {
        "status" => Ok(Request::Status),
        "check" => Ok(Request::Check),
        "cancel" => Ok(Request::Cancel),
        "allow" => match arguments.get("minutes") {
            None | Some(Value::Null) => Ok(Request::Allow { minutes: None }),
            Some(minutes) => minutes
                .as_u64()
                .and_then(|minutes| u32::try_from(minutes).ok())
                .map(|minutes| Request::Allow {
                    minutes: Some(minutes),
                })
                .ok_or_else(|| invalid("`minutes` must be a whole number of minutes")),
        },
        "install" => arguments
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.is_empty() && version.len() <= 64)
            .map(|version| Request::Install {
                version: version.to_owned(),
            })
            .ok_or_else(|| invalid("`version` must be the version of the offer")),
        _ => Err(invalid("no such operation")),
    }
}

/// Where an update is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Nothing is going on.
    Idle,
    /// A provider is being asked.
    Querying,
    /// A provider was busy and is asked again later.
    DelayedOnQuery,
    /// An offer waits for a confirmation here.
    WaitingForConsent,
    /// The image is being downloaded.
    Downloading,
    /// The image is being checked.
    Checking,
    /// The provider said "not yet" when it was asked whether the image may be applied.
    DelayedOnApply,
    /// The image is about to be handed over, or with the helper.
    Applying,
    /// The helper went back to the version before.
    RollingBack,
}

impl Stage {
    /// The name of the stage in answers.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Querying => "querying",
            Self::DelayedOnQuery => "delayed-on-query",
            Self::WaitingForConsent => "waiting-for-consent",
            Self::Downloading => "downloading",
            Self::Checking => "checking",
            Self::DelayedOnApply => "delayed-on-apply",
            Self::Applying => "applying",
            Self::RollingBack => "rolling-back",
        }
    }

    /// The state the node shows to its administrators.
    const fn matter(self) -> RequestorState {
        match self {
            Self::Idle => RequestorState::Idle,
            Self::Querying => RequestorState::Querying,
            Self::DelayedOnQuery => RequestorState::DelayedOnQuery,
            Self::WaitingForConsent => RequestorState::DelayedOnUserConsent,
            Self::Downloading | Self::Checking => RequestorState::Downloading,
            Self::DelayedOnApply => RequestorState::DelayedOnApply,
            Self::Applying => RequestorState::Applying,
            Self::RollingBack => RequestorState::RollingBack,
        }
    }

    /// Whether nothing of an update is in the works in this stage.
    const fn is_resting(self) -> bool {
        matches!(
            self,
            Self::Idle | Self::Querying | Self::DelayedOnQuery | Self::WaitingForConsent
        )
    }
}

/// How an attempt ended, as it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// `installed`, `rolled back`, `refused`, `failed`, `discarded`, `not confirmed`,
    /// `cancelled`, or what the helper said.
    pub(crate) result: String,
    /// The fixed name of the reason.
    pub(crate) reason: Option<String>,
    /// More about it, for a person.
    pub(crate) detail: Option<String>,
    /// The software version it was about.
    pub(crate) version: Option<u32>,
    /// That version as text.
    pub(crate) version_text: Option<String>,
    /// When, in seconds since 1970.
    pub(crate) at: u64,
}

impl Outcome {
    fn of(offer: &UpdateOffer, result: &str, reason: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self {
            result: String::from(result),
            reason: Some(String::from(reason)),
            detail: (!detail.is_empty()).then_some(detail),
            version: Some(offer.version),
            version_text: offer.version_text.clone(),
            at: unix_seconds(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "result": self.result,
            "reason": self.reason,
            "detail": self.detail,
            "version": self.version,
            "version_string": self.version_text,
            "at": self.at,
        })
    }
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn provider_json(provider: UpdateProvider) -> Value {
    json!({
        "fabric_index": provider.fabric.raw(),
        "node": provider.node.raw(),
        "endpoint": provider.endpoint.raw(),
    })
}

/// An offer that waits for a confirmation here.
#[derive(Clone)]
struct Seen {
    offer: UpdateOffer,
    /// The fabric of the provider as it was when the offer came.
    fabric: Option<FabricIdentity>,
    /// When it came, in seconds since 1970.
    at: u64,
}

impl Seen {
    /// The offer for the interfaces: without its token and without the address of the image.
    fn to_json(&self) -> Value {
        json!({
            "version": self.offer.version,
            "version_string": self.offer.version_text,
            "provider": provider_json(self.offer.provider),
            "seen": self.at,
        })
    }

    fn is_version(&self, version: &str) -> bool {
        self.offer.version_text.as_deref() == Some(version)
            || version.parse::<u32>() == Ok(self.offer.version)
    }
}

/// What a provider did when it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// It answered.
    Answered,
    /// It was busy and wants to be asked again after this time.
    Busy(Duration),
    /// It could not be reached.
    Unreachable,
}

/// How a round of questions ended.
enum RoundEnd {
    /// Nobody offered anything.
    Nothing,
    /// An offer that waits for a confirmation.
    NeedsConsent(Seen),
    /// The version that was confirmed is not the one that is offered now.
    Changed(Seen, Outcome),
    /// The attempt ended, and not with a hand-over.
    Ended(Outcome),
    /// The image is with the helper.
    HandedOver(Pending),
}

/// How a job ended.
enum JobEnd {
    /// A round of questions, with what each provider did.
    Round(Vec<(UpdateProvider, Asked)>, RoundEnd),
    /// The helper is done with the image, or never took it.
    Watched(Outcome),
    /// The node stopped.
    Stopped,
}

/// The node stopped while it was asked.
struct Stopped;

type Job = Pin<Box<dyn Future<Output = JobEnd> + Send>>;

/// What is shown of an update, shared between the one that runs it and whoever asks.
#[derive(Debug)]
struct Shown {
    stage: Stage,
    /// The version an update installs, while one is in the works.
    target: Option<(u32, Option<String>)>,
    /// Until when an offer is installed without being asked for: the time, and the same
    /// in seconds since 1970 for the interfaces.
    allowed_until: Option<(Instant, u64)>,
    /// The offer that waits for a confirmation here, and how the last attempt ended, as the
    /// adapters see them.
    offered: Option<SoftwareVersion>,
    last: Option<EndedServiceUpdate>,
    /// How much of the image is here.
    download: Option<Download>,
}

/// What every job of an update works with.
struct Context {
    node: Arc<dyn Node>,
    settings: Settings,
    turn: Turn,
    shown: Arc<Mutex<Shown>>,
}

impl Context {
    fn shown(&self) -> MutexGuard<'_, Shown> {
        outward::lock(&self.shown)
    }

    fn stage(&self) -> Stage {
        self.shown().stage
    }

    /// Whether the window is open in which an offer is installed without being asked for.
    fn window_open(&self) -> bool {
        self.shown()
            .allowed_until
            .is_some_and(|(until, _)| Instant::now() < until)
    }

    /// Changes the stage, and the state the node shows with it.
    async fn enter(&self, stage: Stage, reason: StateReason, target: Option<&UpdateOffer>) {
        {
            let mut shown = self.shown();
            shown.stage = stage;
            shown.target = target.map(|offer| (offer.version, offer.version_text.clone()));
            shown.download = None;
        }
        // What a stage at rest means for the offer and the last attempt is known only when
        // the job that enters it has ended: the actor shows it then.
        if !stage.is_resting() {
            self.outward().show();
        }
        if let Err(error) = self
            .node
            .side()
            .report_state(stage.matter(), reason, target.map(|offer| offer.version))
            .await
        {
            debug!(%error, state = stage.name(), "self-update: the state cannot be shown");
        }
    }

    /// What the adapters are shown.
    fn outward(&self) -> Outward {
        Outward {
            shown: Arc::clone(&self.shown),
            hub: self.settings.hub.clone(),
            confirm: self.settings.confirm,
            installed: SoftwareVersion {
                number: self.settings.running,
                text: Some(self.settings.version_text.clone()),
            },
        }
    }

    fn helper(&self) -> Option<HelperStatus> {
        helper::read(&self.settings.helper_status).status()
    }

    /// The identity of the fabric with the index of `provider`, as it is now.
    async fn fabric_of(&self, provider: UpdateProvider) -> Result<Option<FabricIdentity>, Stopped> {
        match self.node.fabrics().await {
            Ok(fabrics) => Ok(FabricIdentity::find(&fabrics, provider.fabric)),
            Err(Error::NotRunning) => Err(Stopped),
            Err(error) => {
                debug!(%error, "self-update: the fabrics of the node cannot be read");
                Ok(None)
            }
        }
    }

    /// Whether the fabric of the provider of `offer` is still `fabric`, the one that offered.
    async fn still_of(&self, offer: &UpdateOffer, fabric: FabricIdentity) -> Result<bool, Stopped> {
        Ok(self.fabric_of(offer.provider).await? == Some(fabric))
    }

    /// Ends an attempt whose provider's fabric is not the one that offered any more.
    async fn fabric_removed(&self, offer: &UpdateOffer) -> RoundEnd {
        self.give_up(
            offer,
            "discarded",
            "fabric removed",
            "the fabric of the provider was removed; its offer is not for the fabric that \
             has its place now",
        )
        .await
    }

    /// Ends an attempt that did not get to a hand-over: the image is thrown away and the
    /// node is idle again, for a reason.
    async fn give_up(
        &self,
        offer: &UpdateOffer,
        result: &str,
        reason: &str,
        detail: impl Into<String>,
    ) -> RoundEnd {
        self.settings.spool.discard_image();
        let outcome = Outcome::of(offer, result, reason, detail);
        info!(
            version = offer.version,
            provider = %offer.provider,
            result,
            reason,
            detail = outcome.detail.as_deref().unwrap_or(""),
            "self-update: nothing is installed"
        );
        self.enter(Stage::Idle, StateReason::Failure, None).await;
        RoundEnd::Ended(outcome)
    }

    /// Asks `providers` in turn until one offers something, and takes what is offered as
    /// far as it goes. `confirmed` is the version that was asked for here, if one was.
    async fn round(
        self: Arc<Self>,
        providers: Vec<UpdateProvider>,
        confirmed: Option<u32>,
    ) -> JobEnd {
        let can_consent = self.settings.confirm == UpdateConfirmation::Local;
        let mut asked = Vec::with_capacity(providers.len());
        for provider in providers {
            self.enter(Stage::Querying, StateReason::Success, None)
                .await;
            let answer = self.node.side().ask_provider(provider, can_consent).await;
            let offer = match answer {
                Err(Error::NotRunning) => return JobEnd::Stopped,
                Err(error) => {
                    info!(%provider, %error, "self-update: the provider gave no answer");
                    asked.push((provider, Asked::Unreachable));
                    continue;
                }
                Ok(ProviderAnswer::Busy { delay }) => {
                    debug!(%provider, ?delay, "self-update: the provider is busy");
                    asked.push((provider, Asked::Busy(delay)));
                    continue;
                }
                Ok(ProviderAnswer::Offered(offer)) => offer,
                Ok(ProviderAnswer::Refused) => {
                    info!(%provider, "self-update: the provider answered with a refusal");
                    asked.push((provider, Asked::Answered));
                    continue;
                }
                // Nothing newer, or an answer this version does not know.
                Ok(_) => {
                    debug!(%provider, "self-update: the provider has nothing newer");
                    asked.push((provider, Asked::Answered));
                    continue;
                }
            };
            asked.push((provider, Asked::Answered));
            return match self.take(offer, confirmed).await {
                Ok(end) => JobEnd::Round(asked, end),
                Err(Stopped) => JobEnd::Stopped,
            };
        }
        JobEnd::Round(asked, RoundEnd::Nothing)
    }

    /// Whether `offer` may be installed: the confirmation the configuration asks for.
    async fn consent(
        &self,
        offer: &UpdateOffer,
        fabric: FabricIdentity,
        confirmed: Option<u32>,
    ) -> Result<Option<RoundEnd>, Stopped> {
        match self.settings.confirm {
            UpdateConfirmation::Administrator => {
                // The provider was told that nobody can be asked here. One that leaves the
                // question to the node all the same has not asked its own user.
                if offer.consent_needed {
                    return Ok(Some(
                        self.give_up(
                            offer,
                            "not confirmed",
                            "not confirmed",
                            "the provider left the confirmation to this node, which asks nobody \
                             (`self_update.confirm = \"administrator\"`)",
                        )
                        .await,
                    ));
                }
                Ok(None)
            }
            UpdateConfirmation::Local => {
                let seen = || Seen {
                    offer: offer.clone(),
                    fabric: Some(fabric),
                    at: unix_seconds(),
                };
                match confirmed {
                    Some(version) if version == offer.version => Ok(None),
                    Some(version) => {
                        let outcome = Outcome {
                            version: Some(version),
                            version_text: None,
                            ..Outcome::of(
                                offer,
                                "refused",
                                "offer changed",
                                format!(
                                    "the provider offers version {} now; nothing was installed",
                                    offer.version
                                ),
                            )
                        };
                        info!(
                            confirmed = version,
                            offered = offer.version,
                            provider = %offer.provider,
                            reason = "offer changed",
                            "self-update: nothing is installed"
                        );
                        let seen = seen();
                        self.enter(Stage::WaitingForConsent, StateReason::Failure, Some(offer))
                            .await;
                        Ok(Some(RoundEnd::Changed(seen, outcome)))
                    }
                    None if self.window_open() => Ok(None),
                    None => {
                        info!(
                            version = offer.version,
                            provider = %offer.provider,
                            reason = "not confirmed",
                            "self-update: an update is offered and waits for its confirmation \
                             (`matter-rs self-update install`)"
                        );
                        let seen = seen();
                        self.enter(Stage::WaitingForConsent, StateReason::Success, Some(offer))
                            .await;
                        Ok(Some(RoundEnd::NeedsConsent(seen)))
                    }
                }
            }
        }
    }

    /// Takes an offer as far as it goes: confirmation, download, check, the question whether
    /// it may be applied, and the hand-over to the helper.
    async fn take(&self, offer: UpdateOffer, confirmed: Option<u32>) -> Result<RoundEnd, Stopped> {
        let (settings, spool) = (&self.settings, &self.settings.spool);
        // Who offers, taken now: the provider is named by the index of its fabric, and an
        // attempt can last a day, in which the index may come to stand for another fabric.
        // The token of the offer is for this fabric alone.
        let Some(fabric) = self.fabric_of(offer.provider).await? else {
            return Ok(self.fabric_removed(&offer).await);
        };
        if let Some(end) = self.consent(&offer, fabric, confirmed).await? {
            return Ok(end);
        }
        let helper = self.helper();
        if let (Some(text), Some(helper)) = (&offer.version_text, &helper)
            && helper.failed.contains(text)
        {
            return Ok(self
                .give_up(
                    &offer,
                    "refused",
                    "failed before",
                    format!(
                        "version {text} failed here before; `matter-rs-update forget-failed` \
                         lets it be tried again"
                    ),
                )
                .await);
        }

        info!(
            version = offer.version,
            provider = %offer.provider,
            "self-update: downloading the offered image"
        );
        self.enter(Stage::Downloading, StateReason::Success, Some(&offer))
            .await;
        if !self.still_of(&offer, fabric).await? {
            return Ok(self.fabric_removed(&offer).await);
        }
        let sink = match spool.begin_image() {
            Ok(sink) => sink,
            Err(error) => {
                return Ok(self
                    .give_up(&offer, "failed", "cannot write", error.to_string())
                    .await);
            }
        };
        let fetched = self
            .node
            .side()
            .fetch(
                offer.clone(),
                Box::new(Counted::new(sink, self.outward())),
                settings.max_image_size,
            )
            .await;
        let (reason, detail) = match fetched {
            Err(Error::NotRunning) => return Err(Stopped),
            Err(error) => ("transfer broken", error.to_string()),
            Ok(FetchEnd::Fetched(_)) => ("", String::new()),
            Ok(FetchEnd::Refused(fault)) => {
                return Ok(self
                    .give_up(&offer, "refused", fault.name(), fault.to_string())
                    .await);
            }
            Ok(FetchEnd::TooLarge { limit }) => {
                return Ok(self
                    .give_up(
                        &offer,
                        "refused",
                        "too large",
                        format!(
                            "the image is larger than {limit} bytes \
                             (`self_update.max_image_size`)"
                        ),
                    )
                    .await);
            }
            Ok(FetchEnd::Interrupted { fetched }) => (
                "transfer broken",
                format!("the transfer ended after {fetched} bytes"),
            ),
            Ok(FetchEnd::SinkFailed { reason }) => ("cannot write", reason),
            Ok(other) => ("transfer broken", String::from(other.name())),
        };
        if !reason.is_empty() {
            return Ok(self.give_up(&offer, "failed", reason, detail).await);
        }

        // The service's own look at the file, on a thread that may block.
        {
            let mut shown = self.shown();
            shown.stage = Stage::Checking;
            shown.download = None;
        }
        self.outward().show();
        let checked = {
            let part = spool.path(files::PART);
            let (offered, running, arch, trust) = (
                offer.version,
                settings.running,
                settings.arch,
                settings.trust,
            );
            let (helper_keys, failed) = helper.map_or_else(
                || (Vec::new(), Vec::new()),
                |helper| (helper.keys, helper.failed),
            );
            tokio::task::spawn_blocking(move || {
                image::check(
                    &part,
                    &image::Expected {
                        offered,
                        running,
                        arch,
                        trust,
                        helper_keys: &helper_keys,
                        failed: &failed,
                    },
                )
            })
            .await
        };
        let version_text = match checked {
            Ok(Ok(checked)) => checked.version_text,
            Ok(Err(refused)) => {
                return Ok(self
                    .give_up(&offer, "refused", refused.reason, refused.detail)
                    .await);
            }
            Err(error) => {
                return Ok(self
                    .give_up(&offer, "failed", "unreadable", error.to_string())
                    .await);
            }
        };

        if let Some(end) = self.ask_to_apply(&offer, fabric).await? {
            return Ok(end);
        }
        // Not while a device is being updated: the restart would cut its transfer.
        let mut said = false;
        while !self.turn.own_begins() {
            if !said {
                said = true;
                info!(
                    version = offer.version,
                    "self-update: waiting for the update of a device to end before the image \
                     is handed over"
                );
            }
            tokio::time::sleep(settings.times.turn_poll).await;
        }
        // The wait may have been long: the record names the fabric that offered, and only
        // while it is still there.
        if !self.still_of(&offer, fabric).await? {
            self.turn.own_ended();
            return Ok(self.fabric_removed(&offer).await);
        }
        // From here to the hand-over nothing waits: the turn is either given back or kept
        // with the record of the update.
        let pending = Pending {
            provider: offer.provider,
            fabric,
            token: Secret::new(offer.token.clone()),
            version: offer.version,
            version_text,
            handed_over: unix_seconds(),
        };
        let handed_over = spool
            .write_pending(&pending)
            .and_then(|()| spool.hand_over());
        if let Err(error) = handed_over {
            spool.forget_pending();
            self.turn.own_ended();
            return Ok(self
                .give_up(&offer, "failed", "cannot hand over", error.to_string())
                .await);
        }
        info!(
            version = offer.version,
            version_string = %pending.version_text,
            provider = %offer.provider,
            "self-update: the image is handed over to the update helper"
        );
        Ok(RoundEnd::HandedOver(pending))
    }

    /// Asks the provider whether the image may be applied, until it says yes or no. `None`
    /// when it may.
    async fn ask_to_apply(
        &self,
        offer: &UpdateOffer,
        fabric: FabricIdentity,
    ) -> Result<Option<RoundEnd>, Stopped> {
        let times = &self.settings.times;
        let began = Instant::now();
        let mut misses = 0;
        loop {
            // The question carries the token of the offer.
            if !self.still_of(offer, fabric).await? {
                return Ok(Some(self.fabric_removed(offer).await));
            }
            let wait = match self.node.side().ask_to_apply(offer.clone()).await {
                Err(Error::NotRunning) => return Err(Stopped),
                Ok(ApplyAnswer::Proceed { delay }) => {
                    self.enter(Stage::Applying, StateReason::Success, Some(offer))
                        .await;
                    tokio::time::sleep(delay.min(times.apply_patience)).await;
                    return Ok(None);
                }
                Ok(ApplyAnswer::Wait { delay }) => {
                    self.enter(
                        Stage::DelayedOnApply,
                        StateReason::DelayedByProvider,
                        Some(offer),
                    )
                    .await;
                    delay.max(times.apply_retry)
                }
                Ok(ApplyAnswer::Discard) => {
                    return Ok(Some(
                        self.give_up(
                            offer,
                            "discarded",
                            "discarded by the provider",
                            "the provider said that the image is not to be applied",
                        )
                        .await,
                    ));
                }
                // An answer this build does not know is no permission: asked again.
                Ok(_) => times.apply_retry,
                Err(Error::ProviderUnreachable(_)) => {
                    misses += 1;
                    if misses >= APPLY_MISSES {
                        return Ok(Some(
                            self.give_up(
                                offer,
                                "discarded",
                                "provider unreachable",
                                format!(
                                    "the provider did not say {APPLY_MISSES} times whether the \
                                     image may be applied"
                                ),
                            )
                            .await,
                        ));
                    }
                    times.apply_retry
                }
                Err(error) => {
                    return Ok(Some(
                        self.give_up(offer, "discarded", "fabric removed", error.to_string())
                            .await,
                    ));
                }
            };
            if began.elapsed() + wait > times.apply_patience {
                return Ok(Some(
                    self.give_up(
                        offer,
                        "discarded",
                        "provider kept waiting",
                        "the provider did not let the image be applied within a day",
                    )
                    .await,
                ));
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Watches the helper until it is done with the image that was handed over, or until
    /// it is clear that it never took it.
    async fn watch(self: Arc<Self>, pending: Pending) -> JobEnd {
        let (settings, spool) = (&self.settings, &self.settings.spool);
        // The time the helper has is counted from the hand-over, which may have been
        // before this service started.
        let waited = Duration::from_secs(unix_seconds().saturating_sub(pending.handed_over));
        let patience = Instant::now() + settings.times.helper_patience.saturating_sub(waited);
        let offer = UpdateOffer {
            provider: pending.provider,
            version: pending.version,
            version_text: Some(pending.version_text.clone()),
            consent_needed: false,
            token: Vec::new(),
            image: String::new(),
        };
        let mut taken = false;
        loop {
            if let Some(status) = self.helper() {
                answer_trial(spool, &status, &settings.version_text);
                if status.installs(&pending.version_text) {
                    if !taken {
                        taken = true;
                        self.enter(Stage::Applying, StateReason::Success, Some(&offer))
                            .await;
                    }
                } else if let Some(last) = status.ended(&pending.version_text, pending.handed_over)
                {
                    return match self.conclude(&pending, &offer, last).await {
                        Ok(outcome) => JobEnd::Watched(outcome),
                        Err(Stopped) => JobEnd::Stopped,
                    };
                }
            }
            if !taken && Instant::now() >= patience {
                let (reason, detail) = if spool.withdraw() {
                    (
                        "helper did not take the image",
                        "the update helper did not take the image in time; is it switched on \
                         (`matter-rs-update status`)?",
                    )
                } else {
                    (
                        "helper left no result",
                        "the image is gone and the update helper says nothing about it",
                    )
                };
                spool.forget_pending();
                self.turn.own_ended();
                let outcome = Outcome::of(&offer, "failed", reason, detail);
                warn!(
                    version = pending.version,
                    reason, "self-update: nothing was installed: {detail}"
                );
                self.enter(Stage::Idle, StateReason::Failure, None).await;
                return JobEnd::Watched(outcome);
            }
            tokio::time::sleep(settings.times.helper_poll).await;
        }
    }

    /// The helper is done: tells the provider when the new version runs, the administrators
    /// when it does not, and forgets the update.
    async fn conclude(
        &self,
        pending: &Pending,
        offer: &UpdateOffer,
        last: &helper::Last,
    ) -> Result<Outcome, Stopped> {
        let (settings, spool) = (&self.settings, &self.settings.spool);
        // The helper is done with it: nothing of it is to wait where the helper looks.
        let _ = spool.withdraw();
        let result = last.result.as_deref().unwrap_or("unknown");
        let installed = result == "installed" && settings.version_text == pending.version_text;
        let outcome = Outcome {
            result: String::from(result),
            reason: last.reason.clone(),
            detail: last.detail.clone(),
            version: Some(pending.version),
            version_text: Some(pending.version_text.clone()),
            at: last.at.unwrap_or_else(unix_seconds),
        };
        if installed {
            info!(
                version = pending.version,
                version_string = %pending.version_text,
                "self-update: the update is installed and this is it"
            );
            // The provider is told, if its fabric is still the one that offered.
            if self.fabric_of(pending.provider).await? == Some(pending.fabric) {
                for attempt in 1..=NOTIFY_ATTEMPTS {
                    let told = self
                        .node
                        .side()
                        .notify_applied(AppliedUpdate {
                            provider: pending.provider,
                            token: pending.token.expose().clone(),
                            version: pending.version,
                        })
                        .await;
                    match told {
                        Ok(()) => break,
                        Err(Error::NotRunning) => return Err(Stopped),
                        Err(Error::ProviderUnreachable(_)) if attempt < NOTIFY_ATTEMPTS => {
                            tokio::time::sleep(settings.times.notify_retry).await;
                        }
                        Err(error) => {
                            info!(
                                provider = %pending.provider,
                                %error,
                                "self-update: the provider was not told that the update is \
                                 applied"
                            );
                            break;
                        }
                    }
                }
            } else {
                info!(
                    provider = %pending.provider,
                    "self-update: the fabric of the provider is not the one that offered the \
                     update any more; nobody is told that it is applied"
                );
            }
            spool.forget_pending();
            self.turn.own_ended();
            self.enter(Stage::Idle, StateReason::Success, None).await;
        } else {
            warn!(
                version = pending.version,
                version_string = %pending.version_text,
                result,
                reason = last.reason.as_deref().unwrap_or(""),
                "self-update: the update was not installed"
            );
            if result == "rolled back" {
                self.enter(Stage::RollingBack, StateReason::Failure, Some(offer))
                    .await;
            }
            spool.forget_pending();
            self.turn.own_ended();
            self.enter(Stage::Idle, StateReason::Failure, None).await;
        }
        Ok(outcome)
    }
}

/// What kind of job is under way.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Running {
    /// A round of questions: the version that was asked for here, if one was, and the
    /// providers the round was to ask.
    Round {
        confirmed: Option<u32>,
        providers: Vec<UpdateProvider>,
    },
    /// The helper has, or is to take, this update.
    Watch(Box<Pending>),
}

/// When a provider is asked next, and whether it is one an ecosystem wrote.
#[derive(Debug, Clone, Copy)]
struct Due {
    at: Instant,
    /// The provider was busy: it is waited for, and the node says so.
    busy: bool,
    /// A round ended before it got to this provider. It is asked before the others, and
    /// not while the offer of that round is fresh.
    passed_over: bool,
}

impl Due {
    const fn at(at: Instant) -> Self {
        Self {
            at,
            busy: false,
            passed_over: false,
        }
    }
}

/// The one that runs the updates of the service.
struct Actor {
    context: Arc<Context>,
    job: Option<(Running, Job)>,
    /// The default providers, as they were when nothing was under way last.
    providers: Vec<UpdateProvider>,
    providers_stale: bool,
    due: BTreeMap<(u8, u64, u16), (UpdateProvider, Due)>,
    seen: Option<Seen>,
    /// Until when the providers a round passed over leave the offer that waits alone.
    fresh_until: Option<Instant>,
    last: Option<Outcome>,
}

fn key(provider: UpdateProvider) -> (u8, u64, u16) {
    (
        provider.fabric.raw(),
        provider.node.raw(),
        provider.endpoint.raw(),
    )
}

impl Actor {
    fn times(&self) -> &Times {
        &self.context.settings.times
    }

    fn is_default(&self, provider: UpdateProvider) -> bool {
        self.providers.contains(&provider)
    }

    fn start(&mut self, running: Running, job: Job) {
        self.job = Some((running, job));
    }

    fn start_round(&mut self, providers: Vec<UpdateProvider>, confirmed: Option<u32>) {
        // The times of the providers stay until each one was asked: a round ends at the
        // first offer, and whoever stood behind it must not be forgotten.
        let job = Arc::clone(&self.context).round(providers.clone(), confirmed);
        self.start(
            Running::Round {
                confirmed,
                providers,
            },
            Box::pin(job),
        );
    }

    fn start_watch(&mut self, pending: Pending) {
        let job = Arc::clone(&self.context).watch(pending.clone());
        self.start(Running::Watch(Box::new(pending)), Box::pin(job));
    }

    /// Reads the default providers again. Whether the node still runs.
    async fn refresh_providers(&mut self) -> bool {
        let providers = match self.context.node.side().providers().await {
            Ok(providers) => providers,
            Err(Error::NotRunning) => return false,
            Err(error) => {
                debug!(%error, "self-update: the providers cannot be read");
                return true;
            }
        };
        self.providers_stale = false;
        let now = Instant::now();
        // A provider that is new is asked soon; one that is gone is not asked any more.
        // One that announced itself and is no default stays until it was asked.
        let were = std::mem::take(&mut self.providers);
        self.due
            .retain(|_, (provider, _)| providers.contains(provider) || !were.contains(provider));
        if self.context.settings.check {
            let first_check = self.times().first_check;
            for provider in &providers {
                if !were.contains(provider) {
                    self.due
                        .entry(key(*provider))
                        .or_insert((*provider, Due::at(now + first_check)));
                }
            }
        }
        self.providers = providers;
        // An offer whose fabric is not the one it came from any more is no offer.
        if let Some(seen) = &self.seen {
            match self.context.fabric_of(seen.offer.provider).await {
                Err(Stopped) => return false,
                Ok(now) if now.is_some() && now == seen.fabric => {}
                Ok(_) => {
                    info!(
                        provider = %seen.offer.provider,
                        "self-update: the fabric of the provider that offered an update is \
                         gone, and its offer with it"
                    );
                    self.seen = None;
                }
            }
        }
        true
    }

    /// Takes up the update an earlier run of the service handed over, if there is one.
    /// Whether the node still runs.
    async fn resume(&mut self) -> bool {
        let spool = &self.context.settings.spool;
        let Some(pending) = spool.read_pending() else {
            // Whatever is at the name is no record any more.
            spool.forget_pending();
            return true;
        };
        match self.context.fabric_of(pending.provider).await {
            Err(Stopped) => return false,
            Ok(now) if now == Some(pending.fabric) => {}
            Ok(_) => {
                // The index may stand for another fabric by now: its token is not for it.
                info!(
                    provider = %pending.provider,
                    version = pending.version,
                    "self-update: the fabric of the provider of the last update is gone; the \
                     record of that update is dropped and nobody is told how it ended"
                );
                spool.forget_pending();
                return true;
            }
        }
        // Whether it takes the turn or not: the update of this service is what is going on.
        let _ = self.context.turn.own_begins();
        self.start_watch(pending);
        true
    }

    /// When something is to be done without anybody asking.
    fn next_timer(&self) -> Option<Instant> {
        let window = self.context.shown().allowed_until.map(|(until, _)| until);
        let due = if self.job.is_none() {
            self.due.values().map(|(_, due)| self.asked_at(due)).min()
        } else {
            None
        };
        [window, due].into_iter().flatten().min()
    }

    /// Closes a window whose time is over.
    fn close_expired_window(&self) {
        let mut shown = self.context.shown();
        if shown
            .allowed_until
            .is_some_and(|(until, _)| Instant::now() >= until)
        {
            shown.allowed_until = None;
            drop(shown);
            info!("self-update: the window for an installation has closed");
        }
    }

    /// When a provider is asked: at its time, and one that a round passed over not before
    /// the offer of that round has waited for a day. Without that it would be asked at
    /// once, and what it offers would take the place of the offer that was just shown.
    fn asked_at(&self, due: &Due) -> Instant {
        match self.fresh_until {
            Some(fresh_until) if due.passed_over && self.seen.is_some() => due.at.max(fresh_until),
            _ => due.at,
        }
    }

    /// Asks the providers whose time has come, when nothing is under way: first those a
    /// round passed over and last the one whose offer waits, so that a provider that always
    /// offers keeps nobody from its turn.
    fn ask_due(&mut self) {
        if self.job.is_some() {
            return;
        }
        let now = Instant::now();
        let mut due: Vec<(UpdateProvider, Due)> = self
            .due
            .values()
            .filter(|(_, due)| self.asked_at(due) <= now)
            .copied()
            .collect();
        // The one whose offer waits is asked last: it would offer again and end the round.
        let offers = self.seen.as_ref().map(|seen| seen.offer.provider);
        due.sort_by_key(|(provider, due)| (Some(*provider) == offers, !due.passed_over, due.at));
        let providers: Vec<UpdateProvider> =
            due.into_iter().map(|(provider, _)| provider).collect();
        if !providers.is_empty() {
            self.start_round(providers, None);
        }
    }

    /// A round was ended here before it said which of its providers it asked: none of
    /// them is asked again at once. The default providers are asked a day from now, and so
    /// is one that announced itself and may not have been asked yet.
    fn ask_tomorrow(&mut self, round: &[UpdateProvider]) {
        let at = Instant::now() + self.times().check_every;
        for provider in round {
            let waits = self.due.contains_key(&key(*provider));
            if (self.context.settings.check && self.is_default(*provider)) || waits {
                self.due.insert(key(*provider), (*provider, Due::at(at)));
            }
        }
    }

    /// Shows the stage nothing in the works leaves the node in.
    async fn settle(&mut self) {
        let stage = self.context.stage();
        if !stage.is_resting() || self.job.is_some() {
            return;
        }
        let (rests, reason, target) = if let Some(seen) = &self.seen {
            (
                Stage::WaitingForConsent,
                StateReason::Success,
                Some(&seen.offer),
            )
        } else if self.due.values().any(|(_, due)| due.busy) {
            (Stage::DelayedOnQuery, StateReason::DelayedByProvider, None)
        } else {
            (Stage::Idle, StateReason::Success, None)
        };
        if rests != stage {
            self.context.enter(rests, reason, target).await;
        }
    }

    fn record(&mut self, outcome: Outcome) {
        self.last = Some(outcome);
    }

    /// A job ended.
    fn job_ended(&mut self, running: &Running, end: JobEnd) {
        let now = Instant::now();
        match end {
            JobEnd::Stopped => {}
            JobEnd::Watched(outcome) => self.record(outcome),
            JobEnd::Round(asked, end) => {
                let times = self.times().clone();
                for (provider, answer) in &asked {
                    let due = match answer {
                        Asked::Busy(delay) => Some(Due {
                            busy: true,
                            ..Due::at(now + (*delay).max(times.busy_retry))
                        }),
                        _ if !(self.context.settings.check && self.is_default(*provider)) => None,
                        Asked::Answered => Some(Due::at(now + times.check_every)),
                        Asked::Unreachable => Some(Due::at(now + times.unreachable_retry)),
                    };
                    match due {
                        Some(due) => {
                            self.due.insert(key(*provider), (*provider, due));
                        }
                        None => {
                            self.due.remove(&key(*provider));
                        }
                    }
                }
                let (confirmed, round) = match running {
                    Running::Round {
                        confirmed,
                        providers,
                    } => (*confirmed, providers.as_slice()),
                    Running::Watch(_) => (None, &[][..]),
                };
                // The round ended at an offer before it got to these: they keep their
                // time, whatever becomes of the offer, and are the first to be asked.
                for provider in round {
                    if asked.iter().all(|(asked, _)| asked != provider)
                        && let Some((_, due)) = self.due.get_mut(&key(*provider))
                    {
                        due.passed_over = true;
                    }
                }
                match end {
                    RoundEnd::Nothing => self.nothing_offered(&asked, confirmed.is_some()),
                    RoundEnd::NeedsConsent(seen) => {
                        self.seen = Some(seen);
                        self.fresh_until = Some(now + times.check_every);
                    }
                    RoundEnd::Changed(seen, outcome) => {
                        self.seen = Some(seen);
                        self.fresh_until = Some(now + times.check_every);
                        self.record(outcome);
                    }
                    RoundEnd::Ended(outcome) => {
                        self.seen = None;
                        self.record(outcome);
                    }
                    RoundEnd::HandedOver(pending) => {
                        self.seen = None;
                        // The window is used up: one confirmation, one installation.
                        self.context.shown().allowed_until = None;
                        self.start_watch(pending);
                    }
                }
            }
        }
    }

    /// A round ended without an offer: what that means for the offer that waited, and
    /// for the one who confirmed it.
    fn nothing_offered(&mut self, asked: &[(UpdateProvider, Asked)], confirmed: bool) {
        let Some(seen) = &self.seen else {
            return;
        };
        let offer = seen.offer.clone();
        let answer = asked
            .iter()
            .find(|(provider, _)| *provider == offer.provider)
            .map(|(_, answer)| *answer);
        let (result, reason, detail) = match answer {
            None => return,
            Some(Asked::Answered) => {
                // The provider has nothing any more: its offer is none.
                self.seen = None;
                (
                    "refused",
                    "offer changed",
                    "the provider offers nothing any more; nothing was installed",
                )
            }
            Some(Asked::Busy(_)) => (
                "failed",
                "provider busy",
                "the provider is busy; nothing was installed, and the confirmation is not kept",
            ),
            Some(Asked::Unreachable) => (
                "failed",
                "provider unreachable",
                "the provider did not answer; nothing was installed",
            ),
        };
        if confirmed {
            self.record(Outcome::of(&offer, result, reason, detail));
        }
    }

    /// Shows the adapters what there is now.
    fn show(&self) {
        {
            let mut shown = self.context.shown();
            shown.offered = self.seen.as_ref().map(|seen| SoftwareVersion {
                number: seen.offer.version,
                text: seen.offer.version_text.clone(),
            });
            shown.last = self.last.as_ref().map(outward::ended);
        }
        self.context.outward().show();
    }

    fn off_local(&self, what: &str) -> Result<(), Refusal> {
        if self.context.settings.confirm == UpdateConfirmation::Local {
            return Ok(());
        }
        Err(Refusal::new(
            RefusalKind::NotLocal,
            format!(
                "`self_update.confirm` is \"administrator\": an update is confirmed where it \
                 is offered, in the ecosystem, and {what} here does nothing. Set it to \
                 \"local\" to confirm updates at this service"
            ),
        ))
    }

    fn in_progress(&self) -> Result<(), Refusal> {
        if self.job.is_none() {
            return Ok(());
        }
        Err(Refusal::new(
            RefusalKind::InProgress,
            format!(
                "an update is under way ({}); `matter-rs self-update cancel` ends it",
                self.context.stage().name()
            ),
        ))
    }

    fn status(&self) -> Value {
        let settings = &self.context.settings;
        let (stage, target, allowed_until, download) = {
            let shown = self.context.shown();
            (
                shown.stage,
                shown.target.clone(),
                shown.allowed_until.map(|(_, unix)| unix),
                shown.download,
            )
        };
        let (helper, helper_error) = match helper::read(&settings.helper_status) {
            helper::Read::Status(status) => (Some(status.to_json()), None),
            helper::Read::Missing => (None, Some(Off::NoHelper.message())),
            helper::Read::Unreadable(why) => (None, Some(Off::HelperUnreadable(why).message())),
        };
        json!({
            "enabled": true,
            "confirm": settings.confirm.name(),
            "check": settings.check,
            "installed": {
                "version": settings.running,
                "version_string": settings.version_text,
            },
            "state": stage.name(),
            "target": target.map(|(version, text)| json!({
                "version": version,
                "version_string": text,
            })),
            "download": download.map(Download::to_json),
            "providers": self.providers.iter().map(|provider| provider_json(*provider))
                .collect::<Vec<_>>(),
            "offer": self.seen.as_ref().map(Seen::to_json),
            "allowed_until": allowed_until,
            "last": self.last.as_ref().map(Outcome::to_json),
            "helper": helper,
            "helper_error": helper_error,
        })
    }

    async fn check(&mut self) -> Result<Value, Refusal> {
        self.in_progress()?;
        if self.providers_stale {
            self.refresh_providers().await;
        }
        if self.providers.is_empty() {
            return Err(Refusal::new(
                RefusalKind::NoProvider,
                "no ecosystem has named a provider of updates for this node; one that \
                 announces itself is asked at once",
            ));
        }
        let providers = self.providers.clone();
        let asked = providers.len();
        self.start_round(providers, None);
        Ok(json!({ "asking": asked }))
    }

    async fn allow(&mut self, minutes: Option<u32>) -> Result<Value, Refusal> {
        self.off_local("`allow`")?;
        let window = match minutes {
            None => self.times().allow,
            Some(minutes) if (1..=MAX_ALLOW_MINUTES).contains(&minutes) => {
                Duration::from_secs(u64::from(minutes) * 60)
            }
            Some(_) => {
                return Err(Refusal::new(
                    RefusalKind::Invalid,
                    format!("the window is open for 1 to {MAX_ALLOW_MINUTES} minutes"),
                ));
            }
        };
        let until = unix_seconds() + window.as_secs();
        self.context.shown().allowed_until = Some((Instant::now() + window, until));
        info!(
            minutes = window.as_secs() / 60,
            "self-update: an offered update is installed without a further confirmation for \
             a while"
        );
        // Whoever has an offer already, or may have one, is asked now.
        if self.job.is_none() {
            if self.providers_stale {
                self.refresh_providers().await;
            }
            let mut providers: Vec<UpdateProvider> =
                self.seen.iter().map(|seen| seen.offer.provider).collect();
            for provider in &self.providers {
                if !providers.contains(provider) {
                    providers.push(*provider);
                }
            }
            if !providers.is_empty() {
                self.start_round(providers, None);
            }
        }
        Ok(json!({ "allowed_until": until, "minutes": window.as_secs() / 60 }))
    }

    async fn install(&mut self, version: &str) -> Result<Value, Refusal> {
        self.off_local("`install`")?;
        self.in_progress()?;
        let unknown = || {
            Refusal::new(
                RefusalKind::UnknownOffer,
                "no update with this version is offered; `matter-rs self-update status` shows \
                 the offer, `check` asks the providers",
            )
        };
        let seen = self
            .seen
            .clone()
            .filter(|seen| seen.is_version(version))
            .ok_or_else(unknown)?;
        // The provider is named by the index of its fabric, and the index may stand for
        // another fabric by now.
        match self.context.fabric_of(seen.offer.provider).await {
            Ok(now) if now.is_some() && now == seen.fabric => {}
            Ok(_) => {
                self.seen = None;
                self.settle().await;
                return Err(Refusal::new(
                    RefusalKind::UnknownOffer,
                    "the fabric of the provider that offered this update is gone, and its \
                     offer with it",
                ));
            }
            Err(Stopped) => {
                return Err(Refusal::new(
                    RefusalKind::Unavailable,
                    "the node is stopping",
                ));
            }
        }
        info!(
            version = seen.offer.version,
            provider = %seen.offer.provider,
            "self-update: the offered update was confirmed here"
        );
        let answer = json!({ "installing": seen.to_json() });
        self.start_round(vec![seen.offer.provider], Some(seen.offer.version));
        Ok(answer)
    }

    async fn cancel(&mut self) -> Result<Value, Refusal> {
        let context = Arc::clone(&self.context);
        let spool = &context.settings.spool;
        let window = context.shown().allowed_until.take().is_some();
        let cancelled = match self.job.take() {
            Some((Running::Watch(pending), job)) => {
                let version_text = pending.version_text.clone();
                let too_late = || {
                    Refusal::new(
                        RefusalKind::TooLate,
                        format!(
                            "the update helper has the image of version {version_text} and installs \
                             it; `matter-rs-update status` shows how far it is"
                        ),
                    )
                };
                let installs = |context: &Context| {
                    context
                        .helper()
                        .is_some_and(|status| status.installs(&version_text))
                };
                if installs(&context) {
                    self.job = Some((Running::Watch(pending), job));
                    return Err(too_late());
                }
                drop(job);
                // Taken back, and looked at again: the helper may have been faster.
                let withdrawn = spool.withdraw();
                if !withdrawn || installs(&context) {
                    self.start_watch(*pending);
                    return Err(too_late());
                }
                spool.forget_pending();
                context.turn.own_ended();
                Some((
                    Stage::Applying,
                    Some(pending.version),
                    Some(pending.version_text),
                ))
            }
            Some((Running::Round { providers, .. }, job)) => {
                let stage = context.stage();
                let target = context.shown().target.clone();
                // Dropped: the engine asks and fetches nothing more for it.
                drop(job);
                spool.discard_image();
                self.ask_tomorrow(&providers);
                let (version, text) =
                    target.map_or((None, None), |(version, text)| (Some(version), text));
                Some((stage, version, text))
            }
            None => self.seen.take().map(|seen| {
                (
                    Stage::WaitingForConsent,
                    Some(seen.offer.version),
                    seen.offer.version_text,
                )
            }),
        };
        self.seen = None;
        let Some((stage, version, version_text)) = cancelled else {
            return Ok(json!({ "cancelled": null, "window_closed": window }));
        };
        info!(state = stage.name(), version, "self-update: cancelled here");
        if !matches!(stage, Stage::Querying) {
            self.record(Outcome {
                result: String::from("cancelled"),
                reason: Some(String::from("cancelled")),
                detail: None,
                version,
                version_text,
                at: unix_seconds(),
            });
        }
        context.enter(Stage::Idle, StateReason::Failure, None).await;
        Ok(json!({ "cancelled": stage.name(), "window_closed": window }))
    }

    async fn serve(&mut self, request: Request) -> Result<Value, Refusal> {
        match request {
            Request::Status => Ok(self.status()),
            Request::Check => self.check().await,
            Request::Allow { minutes } => self.allow(minutes).await,
            Request::Install { version } => self.install(&version).await,
            Request::Cancel => self.cancel().await,
        }
    }

    async fn run(mut self, mut commands: mpsc::Receiver<Call>) {
        let context = Arc::clone(&self.context);
        let spool = &context.settings.spool;
        if let Err(error) = spool.prepare() {
            warn!(
                %error,
                dir = %spool.path("").display(),
                "self-update: the directory for update images cannot be used; no update can \
                 be installed"
            );
        }
        spool.clear_leftovers();
        if !(self.refresh_providers().await && self.resume().await) {
            return;
        }
        loop {
            self.settle().await;
            self.ask_due();
            self.show();
            let timer = self.next_timer();
            tokio::select! {
                call = commands.recv() => {
                    let Some((request, reply)) = call else {
                        break;
                    };
                    let answer = self.serve(request).await;
                    let _ = reply.send(answer);
                }
                signal = context.node.next_signal() => match signal {
                    Err(_) => break,
                    Ok(Event::UpdateProviderAnnounced(provider)) => {
                        info!(%provider, "self-update: a provider announced itself");
                        self.due.insert(key(provider), (provider, Due::at(Instant::now())));
                    }
                    Ok(Event::UpdateProvidersChanged) => self.providers_stale = true,
                    Ok(_) => {}
                },
                end = async {
                    match &mut self.job {
                        Some((_, job)) => job.await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some((running, _)) = self.job.take() {
                        let stopped = matches!(end, JobEnd::Stopped);
                        self.job_ended(&running, end);
                        if stopped {
                            break;
                        }
                    }
                }
                () = async {
                    match timer {
                        Some(timer) => tokio::time::sleep_until(timer).await,
                        None => std::future::pending().await,
                    }
                } => self.close_expired_window(),
            }
            if self.job.is_none() && self.providers_stale && !self.refresh_providers().await {
                break;
            }
        }
        // What was being downloaded is of no use to the next run.
        if matches!(self.job.take(), Some((Running::Round { .. }, _))) {
            spool.discard_image();
        }
    }
}

type Call = (Request, oneshot::Sender<Result<Value, Refusal>>);

/// What a service that takes no updates shows of itself.
#[derive(Debug, Clone)]
struct About {
    confirm: UpdateConfirmation,
    helper_status: PathBuf,
}

enum Mode {
    Off(Off, About),
    On {
        commands: mpsc::Sender<Call>,
        task: Mutex<Option<JoinHandle<()>>>,
    },
}

/// The updates of the service itself, for everything that asks about them: the command
/// line, the management API, the adapters.
pub(crate) struct SelfUpdates {
    mode: Mode,
}

impl SelfUpdates {
    /// The updates of a service whose node takes none, and why.
    pub(crate) fn off(why: Off, config: &SelfUpdateConfig) -> Self {
        Self {
            mode: Mode::Off(
                why,
                About {
                    confirm: config.confirm,
                    helper_status: helper::status_path(),
                },
            ),
        }
    }

    /// Starts the updates of the service on its running node.
    pub(crate) fn start(node: Arc<dyn Node>, settings: Settings, turn: Turn) -> Self {
        let (commands, calls) = mpsc::channel(8);
        let actor = Actor {
            context: Arc::new(Context {
                node,
                settings,
                turn,
                shown: Arc::new(Mutex::new(Shown {
                    stage: Stage::Idle,
                    target: None,
                    allowed_until: None,
                    offered: None,
                    last: None,
                    download: None,
                })),
            }),
            job: None,
            providers: Vec::new(),
            providers_stale: false,
            due: BTreeMap::new(),
            seen: None,
            fresh_until: None,
            last: None,
        };
        Self {
            mode: Mode::On {
                commands,
                task: Mutex::new(Some(tokio::spawn(actor.run(calls)))),
            },
        }
    }

    /// Whether the node takes updates of the service.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) const fn is_on(&self) -> bool {
        matches!(self.mode, Mode::On { .. })
    }

    /// Puts a request to the updates of the service.
    ///
    /// # Errors
    ///
    /// The refusal; nothing was changed then.
    pub(crate) async fn call(&self, request: Request) -> Result<Value, Refusal> {
        match &self.mode {
            Mode::Off(why, about) => {
                if request != Request::Status {
                    return Err(Refusal::new(RefusalKind::Off, why.message()));
                }
                let (helper, helper_error) = match helper::read(&about.helper_status) {
                    helper::Read::Status(status) => (Some(status.to_json()), None),
                    helper::Read::Missing => (None, Some(Off::NoHelper.message())),
                    helper::Read::Unreadable(why) => {
                        (None, Some(Off::HelperUnreadable(why).message()))
                    }
                };
                Ok(json!({
                    "enabled": false,
                    "reason": why.name(),
                    "message": why.message(),
                    "confirm": about.confirm.name(),
                    "installed": {
                        "version": crate::identity::SOFTWARE_VERSION,
                        "version_string": env!("CARGO_PKG_VERSION"),
                    },
                    "helper": helper,
                    "helper_error": helper_error,
                }))
            }
            Mode::On { commands, .. } => {
                let unavailable = || {
                    Refusal::new(
                        RefusalKind::Unavailable,
                        "the service is stopping, or its node has stopped",
                    )
                };
                let (reply, answer) = oneshot::channel();
                commands
                    .send((request, reply))
                    .await
                    .map_err(|_| unavailable())?;
                answer.await.map_err(|_| unavailable())?
            }
        }
    }

    /// Stops the updates: what is being asked or downloaded is given up, an image that was
    /// handed over stays with the helper. The node is no longer referred to when this
    /// returns.
    pub(crate) async fn stop(&self) {
        let Mode::On { task, .. } = &self.mode else {
            return;
        };
        let task = task.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}
