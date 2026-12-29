//! The firmware updates of the nodes: what a device runs, what was found for it, the update in
//! progress and how the last one ended.
//!
//! - [`NodeUpdate`] is what the service says about one node, [`NodeUpdates`] about all.
//! - [`Firmware`] is what the page of a node knows of it, with the version the user is asked
//!   about before it is installed: the one that was shown then, whatever is found by the time
//!   the user answers. The service refuses it if it is no longer the one found.
//!
//! The versions, the addresses and the messages come from devices, a ledger and files: they
//! are shown as text ([`words`]), and an address becomes a link only when
//! [`words::web_link`] says that it is one.

use serde_json::Value;

use super::{Read, list, member, words};
use crate::api::{Failure, Request};
use crate::text::Tone;

/// `GET /controller/updates`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeUpdates {
    /// The nodes with what is known of their firmware.
    pub nodes: Vec<NodeUpdate>,
    /// Whether the ledger is asked at all.
    pub ledger: Option<bool>,
    /// Whether there is a folder of update files.
    pub folder: Option<bool>,
}

impl Read for NodeUpdates {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            nodes: list(json, "nodes"),
            ledger: json
                .get("ledger")
                .and_then(|ledger| member(ledger, "check")),
            folder: json.get("folder").map(Value::is_object),
        })
    }
}

impl NodeUpdates {
    /// Whether the service says that it looks for updates nowhere.
    #[must_use]
    pub fn is_nowhere(&self) -> bool {
        self.ledger == Some(false) && self.folder == Some(false)
    }

    /// What is known of the firmware of `node`.
    #[must_use]
    pub fn of(&self, node: u64) -> Option<&NodeUpdate> {
        self.nodes.iter().find(|entry| entry.node == Some(node))
    }
}

/// `GET /controller/nodes/{node}/update`: the firmware of one node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeUpdate {
    /// The node id on the controller's fabric.
    pub node: Option<u64>,
    /// The controller's own name for it.
    pub label: Option<String>,
    /// What the device runs.
    pub installed: Option<Version>,
    /// `available`, `up-to-date`, `no-information`, `newer-without-file`, `not-supported`,
    /// `unknown` or a word a later service adds.
    pub availability: Option<String>,
    /// The update that can be installed.
    pub found: Option<FoundUpdate>,
    /// A newer version that cannot be installed.
    pub newer: Option<NewerVersion>,
    /// When the ledger was last asked, in seconds since the Unix epoch.
    pub checked: Option<u64>,
    /// What of that failed.
    pub problem: Option<String>,
    /// The update in progress.
    pub running: Option<RunningUpdate>,
    /// How the last one ended.
    pub last: Option<EndedUpdate>,
}

impl Read for NodeUpdate {
    fn read(json: &Value) -> Option<Self> {
        let checked = json.get("checked");
        json.is_object().then(|| Self {
            node: member(json, "node"),
            label: member(json, "label"),
            installed: member(json, "installed"),
            availability: member(json, "availability"),
            found: member(json, "found"),
            newer: member(json, "newer"),
            checked: checked.and_then(|checked| member(checked, "time")),
            problem: checked.and_then(|checked| member(checked, "error")),
            running: member(json, "update"),
            last: member(json, "last"),
        })
    }
}

/// A version of a firmware.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Version {
    /// The number versions are compared by; the one a request names.
    pub number: Option<u64>,
    /// What the vendor calls it.
    pub text: Option<String>,
}

impl Read for Version {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            number: member(json, "version"),
            text: member(json, "version_string"),
        })
    }
}

/// An update that can be installed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundUpdate {
    /// Its version.
    pub version: Version,
    /// `ledger` or `folder`.
    pub source: Option<String>,
    /// The name of the ledger, or of the file in the folder.
    pub origin: Option<String>,
    /// The size of its file in bytes.
    pub size: Option<u64>,
    /// Where its release notes are: whatever the vendor wrote.
    pub release_notes: Option<String>,
}

impl Read for FoundUpdate {
    fn read(json: &Value) -> Option<Self> {
        Some(Self {
            version: Version::read(json)?,
            source: member(json, "source"),
            origin: member(json, "ledger").or_else(|| member(json, "file")),
            size: member(json, "size"),
            release_notes: member(json, "release_notes"),
        })
    }
}

/// A newer version that cannot be installed from here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewerVersion {
    /// Its number.
    pub version: Option<u64>,
    /// Why not.
    pub reason: Option<String>,
}

impl Read for NewerVersion {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            version: member(json, "version"),
            reason: member(json, "reason"),
        })
    }
}

/// The update of a node that is in progress.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunningUpdate {
    /// The number of its version.
    pub version: Option<u64>,
    /// `ledger` or `folder`.
    pub source: Option<String>,
    /// What happens right now.
    pub step: Option<String>,
    /// Whether it can still be cancelled.
    pub cancellable: Option<bool>,
    /// What the device said when it did not go on in time.
    pub waiting: Option<String>,
    /// How many bytes of the file are here, of how many.
    pub download: Option<(u64, u64)>,
    /// How many bytes the device was sent, of how many.
    pub transfer: Option<(u64, u64)>,
}

impl Read for RunningUpdate {
    fn read(json: &Value) -> Option<Self> {
        let amount = |key: &str| {
            let amount = json.get(key)?;
            Some((member(amount, "done")?, member(amount, "size")?))
        };
        json.is_object().then(|| Self {
            version: member(json, "version"),
            source: member(json, "source"),
            step: member(json, "step"),
            cancellable: member(json, "cancellable"),
            waiting: member(json, "waiting"),
            download: amount("download"),
            transfer: amount("transfer"),
        })
    }
}

impl RunningUpdate {
    /// How many bytes of the present step are done, of how many; `None` for a step that does
    /// not say.
    #[must_use]
    pub fn progress(&self) -> Option<(u64, u64)> {
        match self.step.as_deref() {
            Some("downloading") => self.download,
            Some("transferring") => self.transfer,
            _ => None,
        }
        .filter(|(_, size)| *size > 0)
    }

    /// The same in whole percent.
    #[must_use]
    pub fn percent(&self) -> Option<u64> {
        let (done, size) = self.progress()?;
        Some(done.min(size).saturating_mul(100) / size)
    }
}

/// How an update ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndedUpdate {
    /// The number of the version that was to be installed.
    pub version: Option<u64>,
    /// When it ended, in seconds since the Unix epoch.
    pub ended: Option<u64>,
    /// How: `updated` or the name of a failure.
    pub end: Option<String>,
    /// The same in words.
    pub message: Option<String>,
}

impl Read for EndedUpdate {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            version: member(json, "version"),
            ended: member(json, "ended"),
            end: member(json, "end"),
            message: member(json, "message"),
        })
    }
}

/// What the user is asked about before an update is installed: the node as it was shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Offer {
    /// The controller's own name for the node.
    pub label: Option<String>,
    /// What the device runs.
    pub installed: Option<Version>,
    /// The version that is installed.
    pub version: Version,
}

/// The firmware of one node as its page shows it.
///
/// Like the questions of [`Board`](super::Board), each question has a number, and an answer
/// that is older than what the page has learned since is dropped.
#[derive(Debug, Clone, Default)]
pub struct Firmware {
    asked: u64,
    known: u64,
    state: Option<Result<NodeUpdate, Failure>>,
    confirming: Option<Offer>,
    notice: Option<(String, Tone)>,
}

impl Firmware {
    /// The number of a new question for the state.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<NodeUpdate, Failure>) {
        if number > self.known {
            self.known = number;
            self.state = Some(answer);
        }
    }

    /// What is known of the node, or why nothing is; `None` while it is asked for.
    #[must_use]
    pub const fn state(&self) -> Option<&Result<NodeUpdate, Failure>> {
        self.state.as_ref()
    }

    fn node(&self) -> Option<&NodeUpdate> {
        self.state.as_ref()?.as_ref().ok()
    }

    /// Whether an update is in progress, which is followed more closely.
    #[must_use]
    pub fn is_following(&self) -> bool {
        self.node().is_some_and(|node| node.running.is_some())
    }

    /// Asks the user about the update that is shown now.
    pub fn confirm(&mut self) {
        self.notice = None;
        self.confirming = self.node().and_then(|node| {
            Some(Offer {
                label: node.label.clone(),
                installed: node.installed.clone(),
                version: node.found.as_ref()?.version.clone(),
            })
        });
    }

    /// The user installs nothing.
    pub fn keep(&mut self) {
        self.confirming = None;
    }

    /// What the user is asked about.
    #[must_use]
    pub const fn confirming(&self) -> Option<&Offer> {
        self.confirming.as_ref()
    }

    /// The user confirmed: the request for the version that was asked about, which is then no
    /// longer asked about. `None` when it has no number that could be named.
    pub fn confirmed(&mut self, node: u64) -> Option<Request> {
        let version = self.confirming.take()?.version.number?;
        Some(Request::install_update(node, version))
    }

    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to an installation, a cancellation or a look for updates. A success
    /// is the node as it is now, and `done` is said of it; a refusal leaves what is shown.
    pub fn acted(&mut self, answer: Result<NodeUpdate, Failure>, done: Option<&str>) {
        self.known = self.asked;
        match answer {
            Ok(node) => {
                self.state = Some(Ok(node));
                self.notice = done.map(|done| (done.to_owned(), Tone::Good));
            }
            Err(failure) => self.notice = Some((words::failure(&failure), Tone::Bad)),
        }
    }

    /// What came of the last request.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

#[cfg(test)]
mod tests;
