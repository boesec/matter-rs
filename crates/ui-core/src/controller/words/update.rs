//! Words for the firmware of a node and its updates.

use super::{UNKNOWN, full, node_name, number, or_unknown};
use crate::controller::{EndedUpdate, FoundUpdate, NodeUpdate, Offer, RunningUpdate, Version};
use crate::text::{Tone, utc, visible};

/// What is said when an installation was begun.
pub const UPDATE_BEGUN: &str = "The update has begun. It goes on when this page is left.";

/// What is said when the ledger was asked and the folder read.
pub const UPDATES_CHECKED: &str = "Looked for updates just now.";

/// What installing means, said in the question before it.
pub const UPDATE_WARNING: &str = "Going back to the old version is usually not possible. The \
    device restarts and does not answer for a while; do not switch it off meanwhile.";

/// What is said above the state of the firmware.
pub const UPDATE_HINT: &str = "Updates are looked for in the public ledger of the vendors and \
    in the folder of update files, as the configuration says. Nothing is installed by itself.";

/// What is said when no place to look for updates is configured.
pub const UPDATES_NOWHERE: &str = "No place to look for firmware updates is configured: \
    `controller.updates.check` is off and `controller.updates.dir` names no folder.";

/// A version as people read it: what the vendor calls it, and the number it is compared by.
#[must_use]
pub fn version(version: Option<&Version>) -> String {
    let Some(version) = version else {
        return UNKNOWN.to_owned();
    };
    let text = version.text.as_deref().filter(|text| !text.is_empty());
    match (text, version.number) {
        (Some(text), Some(number)) => format!("{} ({number})", visible(text)),
        (Some(text), None) => visible(text),
        (None, version) => number(version),
    }
}

/// What there is for a node in a few words, and the tone of them. That nobody has any
/// information is never said as if the device were up to date.
#[must_use]
pub fn firmware(node: &NodeUpdate) -> (String, Tone) {
    if let Some(running) = &node.running {
        let percent = running
            .percent()
            .map_or_else(String::new, |percent| format!(", {percent} %"));
        return (
            format!("updating to {}{percent}", number(running.version)),
            Tone::Warning,
        );
    }
    match node.availability.as_deref() {
        Some("available") => (
            format!(
                "update to {}",
                version(node.found.as_ref().map(|found| &found.version))
            ),
            Tone::Warning,
        ),
        Some("up-to-date") => (String::from("up to date"), Tone::Good),
        Some("no-information") => (String::from("no information"), Tone::Neutral),
        Some("newer-without-file") => (
            String::from("newer version, cannot be installed"),
            Tone::Warning,
        ),
        Some("not-supported") => (String::from("takes no updates"), Tone::Neutral),
        Some("unknown") => (String::from("not known yet"), Tone::Neutral),
        other => (or_unknown(other), Tone::Neutral),
    }
}

/// What that means, in a sentence; `None` where the words above say it all.
#[must_use]
pub fn firmware_explained(node: &NodeUpdate) -> Option<String> {
    Some(match node.availability.as_deref()? {
        "up-to-date" => String::from("The ledger lists this product and nothing newer for it."),
        "no-information" => String::from(
            "Nobody who was asked says anything about this product. Whether there is a newer \
             version is not known; the vendor may offer updates in its own app only.",
        ),
        "newer-without-file" => {
            let newer = node.newer.clone().unwrap_or_default();
            format!(
                "Version {} is newer and cannot be installed from here: {}",
                number(newer.version),
                full(&or_unknown(newer.reason.as_deref()))
            )
        }
        "not-supported" => {
            String::from("This device takes no updates over Matter. The vendor's app may have one.")
        }
        "unknown" => String::from(
            "The device has not said yet what it runs, or the ledger has not answered yet.",
        ),
        _ => return None,
    })
}

/// Where an update comes from.
#[must_use]
pub fn update_source(found: &FoundUpdate) -> String {
    let (what, of) = match found.source.as_deref() {
        Some("ledger") => ("the ledger", "ledger"),
        Some("folder") => ("the folder of update files", "file"),
        other => return or_unknown(other),
    };
    match found.origin.as_deref().filter(|origin| !origin.is_empty()) {
        Some(origin) => format!("{what} ({of} “{}”)", visible(origin)),
        None => what.to_owned(),
    }
}

/// A number of bytes as people read it.
#[must_use]
pub fn size(bytes: Option<u64>) -> String {
    match bytes {
        None => UNKNOWN.to_owned(),
        Some(bytes @ ..1_000) => format!("{bytes} bytes"),
        Some(bytes @ ..1_000_000) => format!("{}.{} kB", bytes / 1_000, bytes % 1_000 / 100),
        Some(bytes) => format!("{}.{} MB", bytes / 1_000_000, bytes % 1_000_000 / 100_000),
    }
}

/// A step of an update in words.
fn update_step(name: &str) -> &str {
    match name {
        "copying" => "Copying the file from the folder",
        "downloading" => "Downloading the file",
        "starting" => "Starting",
        "checking" => "Checking the file",
        "announcing" => "Telling the device about the update",
        "waiting-for-query" => "Waiting for the device to ask for the update",
        "offered" => "The device was offered the update",
        "transferring" => "Sending the file to the device",
        "transferred" => "The device has the file and checks it",
        "applying" => "The device installs the update and restarts",
        other => other,
    }
}

/// Where the update in progress is, in a sentence.
#[must_use]
pub fn update_progress(running: &RunningUpdate) -> String {
    let step = visible(update_step(running.step.as_deref().unwrap_or(UNKNOWN)));
    let mut text = match running.progress() {
        Some((done, all)) => format!(
            "{step}: {} of {} ({} %).",
            size(Some(done)),
            size(Some(all)),
            running.percent().unwrap_or(0)
        ),
        None => format!("{step}."),
    };
    if let Some(waiting) = &running.waiting {
        text.push_str(&format!(
            " The device says that it is still at it ({}).",
            visible(waiting)
        ));
    }
    text
}

/// How the last update of a node ended, and the tone of it.
#[must_use]
pub fn update_ended(last: &EndedUpdate) -> (String, Tone) {
    let version = number(last.version);
    let time = last
        .ended
        .map_or_else(String::new, |time| format!(" ({})", utc(time)));
    match last.end.as_deref() {
        Some("updated") => (
            format!("The update to version {version} was installed{time}."),
            Tone::Good,
        ),
        Some("cancelled") => (
            format!("The update to version {version} was cancelled{time}."),
            Tone::Neutral,
        ),
        end => {
            let said = last
                .message
                .as_deref()
                .filter(|message| !message.trim().is_empty())
                .or(end);
            (
                format!(
                    "The update to version {version} did not succeed{time}: {} It can be tried \
                     again.",
                    full(&or_unknown(said))
                ),
                Tone::Bad,
            )
        }
    }
}

/// What names an update in the question before it is installed, each with its heading.
#[must_use]
pub fn update_facts(node: u64, offer: &Offer) -> [(&'static str, String); 3] {
    [
        ("Device", node_name(Some(node), offer.label.as_deref())),
        ("Installed now", version(offer.installed.as_ref())),
        ("New version", version(Some(&offer.version))),
    ]
}

/// The address as a link may have it: `http` or `https`, a host, no credentials and nothing
/// that does not show as itself. Whatever else the vendor wrote is shown as text.
#[must_use]
pub fn web_link(address: &str) -> Option<&str> {
    let rest = ["https://", "http://"].iter().find_map(|scheme| {
        address
            .get(..scheme.len())
            .filter(|start| start.eq_ignore_ascii_case(scheme))
            .map(|_| &address[scheme.len()..])
    })?;
    let host = rest.split(['/', '?', '#', '\\']).next()?;
    (!host.is_empty()
        && !host.starts_with(':')
        && !host.contains('@')
        && !address.contains(char::is_whitespace)
        && !address.contains('\\')
        && visible(address) == address)
        .then_some(address)
}
