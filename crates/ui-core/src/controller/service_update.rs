//! The updates of the service itself: whether it takes any, what it is offered, the update
//! in progress and how the last one ended.
//!
//! - [`ServiceUpdate`] is what the service says.
//! - [`OwnUpdates`] is what the card of the status page knows of it, with the question the
//!   user is asked before anything can be installed.
//!
//! An update restarts the service. While it does not answer, what it said last stays on the
//! page beside a sentence about the restart, and the page goes on asking; the first answer
//! after it puts everything right, and says which version runs then.

use serde_json::Value;

use super::update::Version;
use super::{Ecosystems, Read, member, words};
use crate::api::{Failure, Request};
use crate::text::Tone;

/// For how many minutes an offered update can be allowed.
pub const ALLOW_MINUTES: [u64; 5] = [5, 15, 60, 240, 1440];

/// The choice that is made when the page is opened: what the service takes without one.
pub const DEFAULT_ALLOW_MINUTES: u64 = 15;

/// `GET /self-update`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceUpdate {
    /// Whether the node takes updates of matter-rs.
    pub enabled: Option<bool>,
    /// The fixed name of why not.
    pub reason: Option<String>,
    /// The same in words.
    pub message: Option<String>,
    /// Whose confirmation counts: `administrator` or `local`.
    pub confirm: Option<String>,
    /// Whether the providers are asked once a day.
    pub check: Option<bool>,
    /// What runs.
    pub installed: Option<Version>,
    /// The state by its fixed name.
    pub state: Option<String>,
    /// The version of the update in progress.
    pub target: Option<Version>,
    /// How many bytes of its file are here, of how many.
    pub download: Option<(u64, u64)>,
    /// The fabrics of the providers the ecosystems named; `None` when the service does not say.
    pub providers: Option<Vec<Provider>>,
    /// The offer that waits for a confirmation here.
    pub offer: Option<ServiceOffer>,
    /// Until when an offer is installed without one, in seconds since the Unix epoch.
    pub allowed_until: Option<u64>,
    /// How the last attempt ended.
    pub last: Option<ServiceUpdateEnd>,
    /// Why the state of the update helper cannot be told.
    pub helper_problem: Option<String>,
}

impl Read for ServiceUpdate {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            enabled: member(json, "enabled"),
            reason: member(json, "reason"),
            message: member(json, "message"),
            confirm: member(json, "confirm"),
            check: member(json, "check"),
            installed: member(json, "installed"),
            state: member(json, "state"),
            target: member(json, "target"),
            download: json
                .get("download")
                .and_then(|amount| Some((member(amount, "done")?, member(amount, "size")?))),
            providers: member(json, "providers"),
            offer: member(json, "offer"),
            allowed_until: member(json, "allowed_until"),
            last: member(json, "last"),
            helper_problem: member(json, "helper_error"),
        })
    }
}

impl ServiceUpdate {
    /// Whether an update is under way: something is fetched, looked at or installed.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state.as_deref().is_some_and(|state| {
            !matches!(
                state,
                "idle" | "querying" | "delayed-on-query" | "waiting-for-consent"
            )
        })
    }

    /// Whether the service is likely to restart by itself now.
    fn is_restarting(&self) -> bool {
        matches!(self.state.as_deref(), Some("applying" | "rolling-back"))
    }

    /// Whether an update is confirmed here and not in the ecosystem that offers it.
    #[must_use]
    pub fn is_confirmed_here(&self) -> bool {
        self.confirm.as_deref() == Some("local")
    }

    /// Whether there is something `cancel` ends. An update the helper goes back from is over
    /// already.
    #[must_use]
    pub fn is_cancellable(&self) -> bool {
        self.allowed_until.is_some()
            || self
                .state
                .as_deref()
                .is_some_and(|state| !matches!(state, "idle" | "rolling-back"))
    }

    /// How much of the download is here, in whole percent.
    #[must_use]
    pub fn percent(&self) -> Option<u64> {
        let (done, size) = self.download.filter(|(_, size)| *size > 0)?;
        Some(done.min(size).saturating_mul(100) / size)
    }

    /// The fabrics the page names, in order and each once: of the offer and the providers.
    #[must_use]
    pub fn fabrics(&self) -> Vec<u64> {
        let mut fabrics: Vec<u64> = self
            .providers
            .iter()
            .flatten()
            .chain(
                self.offer
                    .iter()
                    .filter_map(|offer| offer.provider.as_ref()),
            )
            .filter_map(|provider| provider.fabric_index)
            .collect();
        fabrics.sort_unstable();
        fabrics.dedup();
        fabrics
    }
}

/// Who gives updates to the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provider {
    /// The number of its fabric on this node.
    pub fabric_index: Option<u64>,
}

impl Read for Provider {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            fabric_index: member(json, "fabric_index"),
        })
    }
}

/// An offer that waits for its confirmation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceOffer {
    /// Its version.
    pub version: Version,
    /// Who offers it.
    pub provider: Option<Provider>,
    /// When the offer came, in seconds since the Unix epoch.
    pub seen: Option<u64>,
}

impl Read for ServiceOffer {
    fn read(json: &Value) -> Option<Self> {
        Some(Self {
            version: Version::read(json)?,
            provider: member(json, "provider"),
            seen: member(json, "seen"),
        })
    }
}

/// How an update of the service ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceUpdateEnd {
    /// `installed`, `rolled back`, `refused`, `failed`, `discarded`, `not confirmed`,
    /// `cancelled` or a word a later service adds.
    pub result: Option<String>,
    /// The fixed name of the reason.
    pub reason: Option<String>,
    /// More about it.
    pub detail: Option<String>,
    /// The version that was to be installed.
    pub version: Version,
    /// When, in seconds since the Unix epoch.
    pub at: Option<u64>,
}

impl Read for ServiceUpdateEnd {
    fn read(json: &Value) -> Option<Self> {
        Some(Self {
            version: Version::read(json)?,
            result: member(json, "result"),
            reason: member(json, "reason"),
            detail: member(json, "detail"),
            at: member(json, "at"),
        })
    }
}

/// What the user is asked before something can be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnQuestion {
    /// Install this offer, over the version that runs.
    Install {
        /// What runs.
        installed: Option<Version>,
        /// The offer as it was shown.
        offer: ServiceOffer,
    },
    /// Install whatever is offered within so many minutes.
    Allow {
        /// How many.
        minutes: u64,
    },
}

/// What is asked of the service, for the words about its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnAction {
    /// Ask the providers now.
    Check,
    /// Let an offer be installed for a while.
    Allow,
    /// Install the offer.
    Install,
    /// End what is under way.
    Cancel,
}

/// What an action answered. Each has members of its own, and all of them may be missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnAnswer {
    /// How many providers are asked.
    pub asking: Option<u64>,
    /// Until when an offer is installed without a further confirmation.
    pub allowed_until: Option<u64>,
    /// Whether something was ended.
    pub cancelled: bool,
    /// Whether the window for an installation was closed.
    pub window_closed: Option<bool>,
}

impl Read for OwnAnswer {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            asking: member(json, "asking"),
            allowed_until: member(json, "allowed_until"),
            cancelled: json.get("cancelled").is_some_and(Value::is_string),
            window_closed: member(json, "window_closed"),
        })
    }
}

/// What is known of the updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnState {
    /// What the service said last.
    Known(Box<ServiceUpdate>),
    /// This build has no updates of itself.
    NotBuilt,
    /// Why nothing is known.
    Failed(Failure),
}

/// The updates of the service as the card shows them.
///
/// Like the questions of [`Firmware`](super::Firmware), each question has a number, and an
/// answer that is older than what the page has learned since is dropped.
#[derive(Debug, Clone, Default)]
pub struct OwnUpdates {
    asked: u64,
    known: u64,
    state: Option<OwnState>,
    silent: bool,
    before: Option<Version>,
    confirming: Option<OwnQuestion>,
    notice: Option<(String, Tone)>,
}

/// Whether the service cannot be asked at the moment: it did not answer, it is stopping, or
/// what stands before it says that there is nobody behind it.
fn is_away(failure: &Failure) -> bool {
    failure.is_unanswered() || matches!(failure.status, 502..=504)
}

impl OwnUpdates {
    /// The number of a new question for the state.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<ServiceUpdate, Failure>) {
        if number <= self.known {
            return;
        }
        self.known = number;
        self.silent = false;
        match answer {
            Ok(state) => {
                if let Some(OwnState::Known(old)) = &self.state {
                    let number = |state: &ServiceUpdate| state.installed.as_ref()?.number;
                    if let (Some(was), Some(is)) = (number(old), number(&state))
                        && was != is
                    {
                        // The words of a request to the version before mean nothing now.
                        self.before = old.installed.clone();
                        self.confirming = None;
                        self.notice = None;
                    }
                }
                self.state = Some(OwnState::Known(Box::new(state)));
            }
            Err(failure) if is_away(&failure) && self.service().is_some() => self.silent = true,
            Err(failure) if failure.status == 404 && failure.code == "not_found" => {
                self.confirming = None;
                self.state = Some(OwnState::NotBuilt);
            }
            Err(failure) => self.state = Some(OwnState::Failed(failure)),
        }
    }

    /// Forgets everything, as when the token is taken away.
    pub fn forget(&mut self) {
        let asked = self.asked;
        *self = Self {
            asked,
            known: asked,
            ..Self::default()
        };
    }

    /// What is known; `None` while it is asked for.
    #[must_use]
    pub const fn state(&self) -> Option<&OwnState> {
        self.state.as_ref()
    }

    fn service(&self) -> Option<&ServiceUpdate> {
        match &self.state {
            Some(OwnState::Known(service)) => Some(service),
            _ => None,
        }
    }

    /// What is said while the service does not answer; `None` while it does.
    #[must_use]
    pub fn silence(&self) -> Option<&'static str> {
        let service = self.service().filter(|_| self.silent)?;
        Some(if service.is_restarting() {
            words::OWN_RESTARTING
        } else {
            words::OWN_SILENT
        })
    }

    /// The version that ran when the page was opened, once another one runs.
    #[must_use]
    pub const fn before(&self) -> Option<&Version> {
        self.before.as_ref()
    }

    /// Whether something is going on that is followed more closely.
    #[must_use]
    pub fn is_following(&self) -> bool {
        self.service().is_some_and(|service| {
            service.is_running() || service.state.as_deref() == Some("querying")
        })
    }

    /// Asks the user about the offer that is shown now.
    pub fn confirm_install(&mut self) {
        self.notice = None;
        self.confirming = self.service().and_then(|service| {
            Some(OwnQuestion::Install {
                installed: service.installed.clone(),
                offer: service.offer.clone()?,
            })
        });
    }

    /// Asks the user whether whatever is offered may be installed for `minutes`.
    pub fn confirm_allow(&mut self, minutes: u64) {
        self.notice = None;
        self.confirming = Some(OwnQuestion::Allow { minutes });
    }

    /// The user installs nothing.
    pub fn keep(&mut self) {
        self.confirming = None;
    }

    /// What the user is asked about.
    #[must_use]
    pub const fn confirming(&self) -> Option<&OwnQuestion> {
        self.confirming.as_ref()
    }

    /// The user confirmed: the request for what was asked about, which is then no longer
    /// asked about. `None` for an offer without a number that could be named.
    pub fn confirmed(&mut self) -> Option<(OwnAction, Request)> {
        Some(match self.confirming.take()? {
            OwnQuestion::Install { offer, .. } => (
                OwnAction::Install,
                Request::install_own_update(offer.version.number?),
            ),
            OwnQuestion::Allow { minutes } => {
                (OwnAction::Allow, Request::allow_own_update(minutes))
            }
        })
    }

    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to `action`. The state is asked for again after it; answers to
    /// earlier questions are not taken any more.
    pub fn acted(&mut self, action: OwnAction, answer: &Result<OwnAnswer, Failure>) {
        self.known = self.asked;
        self.notice = Some(match answer {
            Ok(answer) => (words::own_answer(action, answer), Tone::Good),
            Err(failure) => (words::own_refusal(action, failure), Tone::Bad),
        });
    }

    /// What came of the last request.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

/// The ecosystem behind a fabric of this node, as the page names it: by the vendor and the
/// label where the list of the ecosystems is there, and by the number of the fabric always.
#[must_use]
pub fn fabric_name(fabric_index: Option<u64>, ecosystems: Option<&Ecosystems>) -> String {
    let number = words::number(fabric_index);
    let known = ecosystems
        .and_then(|ecosystems| ecosystems.fabrics.as_ref())
        .filter(|_| fabric_index.is_some())
        .and_then(|fabrics| {
            fabrics
                .iter()
                .find(|fabric| fabric.fabric_index == fabric_index)
        });
    match known {
        Some(ecosystem) => format!(
            "{}, label {} (fabric {number})",
            ecosystem.vendor(),
            ecosystem.label()
        ),
        None => format!("fabric {number}"),
    }
}

#[cfg(test)]
mod tests;
