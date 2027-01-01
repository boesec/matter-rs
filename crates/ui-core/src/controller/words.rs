//! Words for what the controller answers.
//!
//! A name this version does not know (a state, a step, a code) is shown as it came. Text may
//! come from a device or from another administrator: whatever does not show as itself in it is
//! made visible ([`visible`]).

use serde_json::Value;

mod radios;
mod service_update;
mod update;

pub use radios::*;
pub use service_update::*;
pub use update::*;

use super::{
    Admin, Commissioning, CommissioningError, Controller, Counts, ExposedPart, Exposure,
    MAX_TOPIC_BYTES, NotExposed, Outcome, Question, Removal,
};
use crate::api::Failure;
use crate::text::{Tone, sentence, utc, visible};

/// What is shown for something the service does not say.
pub const UNKNOWN: &str = "unknown";

/// What the page says when it is opened and the service runs as a bridge.
pub const BRIDGE_MODE: &str = "This service runs in bridge mode: it has no controller. \
    Controller mode needs a build with the Cargo feature `role-controller`, \
    `mode = \"controller\"` in the configuration file and a restart.";

/// What the page says above the actions, which all need the token.
pub const TOKEN_NEEDED: &str = "Looking at a node, finding, commissioning, labelling, \
    sharing and removing devices, their firmware, how they are shown to the outside, lending a Bluetooth radio, \
    and Thread networks need the management token (`management.token` in the configuration of \
    the service). Enter it at the top right.";

/// A sentence of its own: a capital at the front and a full stop at the end.
fn full(text: &str) -> String {
    let mut text = visible(&sentence(text.trim()));
    if !text.is_empty() && !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

/// A text that may be missing.
#[must_use]
pub fn or_unknown(text: Option<&str>) -> String {
    visible(text.filter(|text| !text.is_empty()).unwrap_or(UNKNOWN))
}

/// A number that may be missing.
#[must_use]
pub fn number(number: Option<u64>) -> String {
    number.map_or_else(|| UNKNOWN.to_owned(), |number| number.to_string())
}

/// The id of a cluster, an attribute, a device type, a vendor or a product, as Matter writes
/// them: `0x0006`.
#[must_use]
pub fn id(id: Option<u64>) -> String {
    id.map_or_else(|| UNKNOWN.to_owned(), |id| format!("0x{id:04X}"))
}

/// The controller's state and its tone.
#[must_use]
pub fn controller_state(state: Option<&str>) -> (String, Tone) {
    let tone = match state {
        Some("running") => Tone::Good,
        Some("failed") => Tone::Bad,
        Some("stopping") => Tone::Warning,
        _ => Tone::Neutral,
    };
    (or_unknown(state), tone)
}

/// The state of a node and its tone.
#[must_use]
pub fn node_state(state: Option<&str>) -> (String, Tone) {
    let tone = match state {
        Some("subscribed") => Tone::Good,
        Some("subscribing" | "removing") => Tone::Warning,
        Some("unreachable" | "over-capacity") => Tone::Bad,
        _ => Tone::Neutral,
    };
    (or_unknown(state).replace('-', " "), tone)
}

/// Whether what is known of a node is current, and the tone of it.
#[must_use]
pub fn freshness(freshness: Option<&str>) -> (String, Tone) {
    match freshness {
        Some("current") => (String::from("current"), Tone::Good),
        Some("last-known") => (String::from("last known"), Tone::Neutral),
        other => (or_unknown(other), Tone::Neutral),
    }
}

/// The state of a commissioning and its tone.
#[must_use]
pub fn commissioning_state(state: Option<&str>) -> (String, Tone) {
    let tone = match state {
        Some("running") => Tone::Warning,
        Some("succeeded") => Tone::Good,
        Some("failed") => Tone::Bad,
        _ => Tone::Neutral,
    };
    (or_unknown(state), tone)
}

/// How a node is called: its label and its id, or its id alone.
#[must_use]
pub fn node_name(node: Option<u64>, label: Option<&str>) -> String {
    let node = match node {
        Some(node) => format!("node {node}"),
        None => String::from("a node without an id"),
    };
    match label.filter(|label| !label.is_empty()) {
        Some(label) => format!("“{}” ({node})", visible(label)),
        None => node,
    }
}

/// How many nodes there are and how many there may be: `3 of at most 128 (2 subscribed,
/// 1 unreachable)`.
#[must_use]
pub fn capacity(controller: &Controller) -> String {
    let Counts { count, by_state } = controller.nodes.clone().unwrap_or_default();
    let mut text = format!(
        "{} of at most {}",
        number(count),
        number(controller.max_nodes)
    );
    if !by_state.is_empty() {
        let states: Vec<String> = by_state
            .iter()
            .map(|(state, count)| format!("{count} {}", state.replace('-', " ")))
            .collect();
        text.push_str(&format!(" ({})", states.join(", ")));
    }
    text
}

/// The trust roots in one line: how many, and where they come from.
#[must_use]
pub fn trust_roots(controller: &Controller) -> String {
    let Some(trust) = &controller.attestation.trust else {
        return UNKNOWN.to_owned();
    };
    let ledgers = match trust.ledgers.as_deref() {
        None => String::from("ledgers unknown"),
        Some([]) => String::from("no ledger"),
        Some(ledgers) => {
            let fetched = trust.last_refresh.map_or_else(
                || String::from("not fetched yet"),
                |time| format!("last fetched {}", utc(time)),
            );
            format!("ledgers: {}, {fetched}", ledgers.join(", "))
        }
    };
    format!("{} ({ledgers})", number(trust.roots))
}

/// The findings the configuration accepts, in one line.
#[must_use]
pub fn accepted_findings(controller: &Controller) -> String {
    match controller.attestation.accept.as_deref() {
        None => UNKNOWN.to_owned(),
        Some([]) => String::from("none: every finding rejects a device"),
        Some(kinds) => kinds.join(", "),
    }
}

/// What went wrong and still matters: the ledger, the storage, records that cannot be read.
#[must_use]
pub fn problems(controller: &Controller) -> Vec<String> {
    let mut problems = Vec::new();
    let timed = |what: &str, error: &super::TimedMessage| {
        let time = error
            .time
            .map_or_else(String::new, |time| format!(" ({})", utc(time)));
        format!(
            "{what}{time}: {}",
            full(&or_unknown(error.message.as_deref()))
        )
    };
    if let Some(error) = controller
        .attestation
        .trust
        .as_ref()
        .and_then(|trust| trust.last_error.as_ref())
    {
        problems.push(timed("The trust roots could not be fetched", error));
    }
    if let Some(error) = &controller.storage.last_error {
        problems.push(timed("The controller could not write its state", error));
    }
    for record in &controller.storage.unreadable_records {
        problems.push(format!(
            "The stored record “{}” of {} cannot be read: {}",
            or_unknown(record.record.as_deref()),
            node_name(record.node, None),
            full(&or_unknown(record.problem.as_deref()))
        ));
    }
    problems
}

/// A step of a commissioning in words.
#[must_use]
pub fn step(name: &str) -> &str {
    match name {
        "discovering" => "Looking for the device",
        "connecting-bluetooth" => "Connecting to the device over Bluetooth",
        "establishing-pase" => "Opening a session with the pairing code",
        "waiting-for-busy-device" => "Waiting for the device, which another controller keeps busy",
        "reading-device-info" => "Reading what the device is",
        "arming-fail-safe" => "Arming the fail-safe of the device",
        "requesting-attestation" => "Asking for the device attestation",
        "verifying-attestation" => "Verifying the device attestation",
        "requesting-csr" => "Asking for the certificate request",
        "installing-credentials" => "Installing the credentials of the fabric",
        "configuring-network" => "Giving the device its network",
        "joining-network" => "Telling the device to join the network",
        "finding-operational" => "Finding the device on the fabric",
        "establishing-case" => "Opening a session on the fabric",
        "completing" => "Completing the commissioning",
        other => other,
    }
}

/// Where a commissioning stands, in one or a few sentences, and the tone of them.
#[must_use]
pub fn commissioning(commissioning: &Commissioning) -> (String, Tone) {
    let node = node_name(commissioning.node, commissioning.label.as_deref());
    let (state, tone) = commissioning_state(commissioning.state.as_deref());
    let text = match commissioning.state.as_deref() {
        Some("running") => format!("The device is being commissioned as {node}."),
        Some("succeeded") => format!("The device was commissioned as {node}."),
        Some("failed" | "cancelled") => {
            ending(&commissioning.error.clone().unwrap_or_default(), &state)
        }
        _ => format!("The commissioning of {node} is in the state “{state}”."),
    };
    (text, tone)
}

/// Why a commissioning ended without a node, and what to do about it.
fn ending(error: &CommissioningError, state: &str) -> String {
    let message = error.message.as_deref().unwrap_or("").trim();
    let said = |otherwise: &str| {
        full(if message.is_empty() {
            otherwise
        } else {
            message
        })
    };
    match error.code.as_deref() {
        Some("invalid_pairing_code") => said("the code is no Matter pairing code"),
        Some("commissioning_failed") => {
            let mut text = match failed_step(error.step.as_deref(), message) {
                Some(named) => full(&named),
                None => said("the commissioning failed"),
            };
            text.push_str(match error.step.as_deref() {
                Some("discovering") => {
                    " Check that the code belongs to the device, that the device is in pairing \
                     mode and that it is on this network or within reach of Bluetooth."
                }
                Some("connecting-bluetooth") => {
                    " Check that the device is in pairing mode and close to the machine with the \
                     Bluetooth radio."
                }
                Some("establishing-pase") => " Check that the code belongs to the device.",
                Some("waiting-for-busy-device") => {
                    " Finish or cancel what the other controller is doing with the device first."
                }
                Some("configuring-network" | "joining-network") => {
                    " Check that the network the device was to join is within its reach, and what \
                     the configuration says about it."
                }
                _ => "",
            });
            text.push_str(" The device can be commissioned again.");
            text
        }
        Some("network_credentials_missing") => format!(
            "{} {} The device can be commissioned again.",
            said("the device needs a network and none was given"),
            match error.kind.as_deref() {
                Some("wifi") => {
                    "It joins a Wi-Fi network: choose “A Wi-Fi network I name here” in the form \
                     and enter its name and password."
                }
                Some("thread") => {
                    "It joins a Thread network: import the dataset of one under “Thread”, or \
                     choose a stored one in the form."
                }
                _ => "Choose the network it is to join in the form.",
            }
        ),
        Some("network_refused") => format!(
            "{} {} The device can be commissioned again.",
            said("the device could not join the network it was given"),
            match error.kind.as_deref() {
                Some("thread") => {
                    "Check that a border router of the Thread network is within its reach."
                }
                _ => {
                    "Check the name and the password, and that the Wi-Fi is within its reach: \
                     many devices use 2.4 GHz only."
                }
            }
        ),
        Some("device_not_found") => format!(
            "{} Check that the code belongs to the device, that the device is in pairing mode, \
             and that it is close to the Bluetooth radio if it is on no network yet.",
            said("no device with this code answered")
        ),
        Some("attestation_rejected") => format!(
            "{} The device was not commissioned: the findings below are not accepted. For a \
             development device, `controller.attestation.accept` in the configuration lists the \
             findings to accept.",
            said("the attestation of the device was rejected")
        ),
        Some("cancelled") => format!(
            "The commissioning was cancelled{}. The device can be commissioned again.",
            match error.reason.as_deref() {
                None | Some("requested") => String::new(),
                Some("client-gone") => String::from(": the command that started it went away"),
                Some("stopping") => String::from(": the service was stopping"),
                Some(other) => format!(" ({other})"),
            }
        ),
        Some("timeout") => format!(
            "{} The device can be commissioned again.",
            said("the commissioning took too long and was given up")
        ),
        Some(code) => said(&format!("the commissioning ended with `{code}`")),
        None => said(&format!(
            "the commissioning {state}; the service does not say why"
        )),
    }
}

/// The message of a failed commissioning with the step said in words. The service names the
/// step by its internal name; `None` when it did not, or when the step is not known here.
fn failed_step(name: Option<&str>, message: &str) -> Option<String> {
    let name = name?;
    let words = step(name);
    let reason = message.strip_prefix(&format!("the commissioning failed while {name}: "))?;
    (words != name).then(|| format!("the commissioning failed at the step “{words}”: {reason}"))
}

/// What is said when the service forgot the commissioning the page followed.
pub const COMMISSIONING_LOST: &str = "The service no longer knows the commissioning that ran: \
    it was restarted. If the device is not among the nodes, commission it again.";

/// What is said beside a failure when the page still shows an earlier answer.
pub const LAST_ANSWER: &str = "What is shown below is what it said last.";

/// What became of a removal, and the tone of it.
#[must_use]
pub fn removal(removal: &Removal) -> (String, Tone) {
    let node = node_name(removal.node, None);
    if removal.removed == Some(false) {
        return (
            full(&format!(
                "{node} is being removed: the device is still being told. The end is shown \
                 under “Removed nodes”"
            )),
            Tone::Warning,
        );
    }
    match removal.fabric.as_deref() {
        Some("removed") => (
            full(&format!(
                "{node} was removed and the device dropped the controller's fabric"
            )),
            Tone::Good,
        ),
        Some("may-remain") => {
            let reason = removal
                .reason
                .as_deref()
                .filter(|reason| !reason.is_empty())
                .map_or_else(String::new, |reason| format!(" ({reason})"));
            (
                full(&format!(
                    "{node} was removed here, but the device could not be told{reason}. It may \
                     still hold the controller's fabric until it is reset to factory settings"
                )),
                Tone::Warning,
            )
        }
        other => (
            full(&format!(
                "{node} was removed; what became of the controller's fabric on the device: {}",
                or_unknown(other)
            )),
            Tone::Neutral,
        ),
    }
}

/// What the page asks before it removes a node.
#[must_use]
pub fn removal_question(node: Option<u64>, label: Option<&str>) -> String {
    format!(
        "Remove {}? The controller asks the device to drop its fabric and forgets the node in \
         any case. A device that cannot be told keeps the fabric until it is reset to factory \
         settings.",
        node_name(node, label)
    )
}

/// A value as the API gives it: JSON text. A structure is `{"struct":{...}}`, octets are
/// `{"octets":"00ff"}`. `None` for an attribute the device has not reported.
#[must_use]
pub fn value(value: Option<&Value>) -> Option<String> {
    value.map(|value| visible(&value.to_string()))
}

/// What is said when a window was closed.
pub const WINDOW_CLOSED: &str = "The window was closed and its code no longer works.";

/// What is said when the time of a window is up.
pub const WINDOW_ENDED: &str = "The time of the window is up and its code is gone. Open a new \
    window for a new code.";

/// What is said when a window was opened but its code did not arrive.
pub const WINDOW_WITHOUT_CODE: &str = "The window was opened, but the answer of the service has \
    no code to show. Close the window and open a new one.";

/// What is added when nobody knows whether a window was opened.
pub const WINDOW_PERHAPS_OPEN: &str = "The window may have been opened all the same. Its code \
    is lost then: close the window before opening a new one.";

/// What is said when an administrator was removed.
pub const ADMIN_REMOVED: &str = "The administrator was removed from the device.";

/// What the removal of an administrator means, said below the entry it is about.
pub const ADMIN_REMOVAL: &str = "That ecosystem loses the device. Only commissioning the device \
    there again brings it back.";

/// The time a window stays open: `14:05`.
#[must_use]
pub fn time_left(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The vendor id of an administrator, as Matter writes it and as a number.
#[must_use]
pub fn vendor(vendor_id: Option<u64>) -> String {
    match vendor_id {
        Some(number) => format!("{} ({number})", id(vendor_id)),
        None => UNKNOWN.to_owned(),
    }
}

/// A label in quotes, or that there is none.
#[must_use]
pub fn quoted(label: Option<&str>) -> String {
    match label.filter(|label| !label.is_empty()) {
        Some(label) => format!("“{}”", visible(label)),
        None => String::from("none"),
    }
}

/// What names an administrator in the question before its removal, each with its heading. The
/// label is the last and stands alone: it is what the administrator says about itself, and
/// nothing it says can touch the ids.
#[must_use]
pub fn admin_facts(admin: &Admin) -> [(&'static str, String); 4] {
    [
        ("Vendor id", vendor(admin.vendor_id)),
        ("Fabric id", or_unknown(admin.fabric_id.as_deref())),
        ("Fabric index", number(admin.fabric_index)),
        ("Label it gave itself", quoted(admin.label.as_deref())),
    ]
}

/// What is added when an attempt to save ended before anything was sent.
pub const NOTHING_CHANGED: &str = "Nothing was changed.";

/// What is said when the settings of a node were saved.
pub const EXPOSURE_SAVED: &str = "The settings were saved. What is shown is what the service \
    has now.";

/// What is said when the settings already are what the user wanted.
pub const EXPOSURE_AS_WANTED: &str = "There is nothing to save: the settings are as you want \
    them already, changed elsewhere in the meantime.";

/// What is added when nobody knows whether the settings were changed.
pub const EXPOSURE_PERHAPS_SAVED: &str = "The settings may have been changed all the same; they \
    are read again.";

/// What is said when the settings were changed elsewhere between question and answer.
pub const QUESTION_CHANGED: &str = "The settings of the node were changed elsewhere in the \
    meantime, so what you confirmed is no longer what would happen. Nothing was sent; look at \
    the question again.";

/// What is said about the parts of a node that is the service itself.
pub const OWN_NODE: &str = "This device is this service itself. Its parts are never bridged on: \
    they would be its own devices a second time.";

/// What is wrong with a topic name, before it is sent.
pub(super) fn topic_problem(topic: &str) -> Option<&'static str> {
    if topic.len() > MAX_TOPIC_BYTES {
        Some(
            "The topic name is too long: it has at most 64 bytes, and letters beyond ASCII take \
             more than one. Nothing was sent.",
        )
    } else if topic.contains('/') {
        Some("A topic name is one topic level and has no `/`. Nothing was sent.")
    } else if topic.contains(['+', '#']) {
        Some("A topic name has no `+` and no `#`: MQTT uses them as wildcards. Nothing was sent.")
    } else if topic.chars().any(char::is_control) {
        Some("A topic name has no control characters. Nothing was sent.")
    } else {
        None
    }
}

/// Whether a part is bridged on, and the tone of it. `chosen` is what the settings say, and
/// the part says what became of it: one that is switched on may still not be there. Without a
/// word about that it is not called bridged on.
#[must_use]
pub const fn part_state(part: &ExposedPart, chosen: Option<bool>) -> (&'static str, Tone) {
    match (chosen, part.bridged) {
        (Some(true), Some(false)) => ("switched on, but not bridged on", Tone::Warning),
        (_, Some(true)) => match part.outcome {
            Some(Outcome::Bridged) => ("bridged on", Tone::Good),
            Some(Outcome::NoRoom) => ("not bridged on: no room", Tone::Warning),
            Some(Outcome::Refused) => ("not bridged on: refused", Tone::Warning),
            Some(Outcome::Unknown) | None => ("switched on, not known yet", Tone::Neutral),
        },
        (_, Some(false)) => ("not bridged on", Tone::Neutral),
        (_, None) => (UNKNOWN, Tone::Neutral),
    }
}

/// Endpoints as the subject of a sentence, and whether they are several; `None` for none.
fn endpoints_named(endpoints: &[u64]) -> Option<(String, bool)> {
    let (first, more) = endpoints.split_first()?;
    let listed = more.iter().fold(first.to_string(), |listed, endpoint| {
        format!("{listed}, {endpoint}")
    });
    let several = !more.is_empty();
    let noun = if several { "Endpoints" } else { "Endpoint" };
    Some((format!("{noun} {listed}"), several))
}

/// The parts that found no room on the node of the service, and what to do about it.
#[must_use]
pub fn without_room(exposure: &Exposure) -> Option<String> {
    let (named, several) = endpoints_named(&exposure.without_room())?;
    let verb = if several { "are" } else { "is" };
    let change = exposure.max_endpoints_needed.map_or_else(
        || String::from("Raise `node.max_endpoints`"),
        |needed| format!("Set `node.max_endpoints` to at least {needed}"),
    );
    Some(format!(
        "{named} {verb} switched on and not bridged on: this service has no room for more \
         devices. {change} in the configuration and restart the service."
    ))
}

/// The endpoints that are set to be bridged on without being a part, in a sentence.
#[must_use]
pub fn without_part(endpoints: &[u64]) -> Option<String> {
    let (named, several) = endpoints_named(endpoints)?;
    let verb = if several { "are" } else { "is" };
    Some(format!(
        "{named} {verb} set to be bridged on, but no part of the device as far as is \
         known now. Saving another choice of parts drops this."
    ))
}

/// The device types of an endpoint that is no part.
#[must_use]
pub fn device_types(endpoint: &NotExposed) -> String {
    if endpoint.device_types.is_empty() {
        return String::from("none");
    }
    let types = endpoint.device_types.iter();
    types
        .map(|device_type| id(Some(*device_type)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A paragraph of the question before the settings are saved: what happens, and below it
/// what it happens to, each with its heading.
pub type Consequence = (&'static str, Vec<(String, String)>);

/// What the page asks before it saves the settings of a node. The sentences are ours; names
/// and labels stand below them, each alone and in quotes, and nothing they say can change a
/// sentence.
#[must_use]
pub fn exposure_question(question: &Question) -> Vec<Consequence> {
    let mut out: Vec<Consequence> = Vec::new();
    if let Some((old, new)) = &question.topic {
        out.push((
            "The topics of the node move to the new name, and those under the old one are \
             deleted. Whatever reads or sets the old topics has to be changed.",
            vec![
                (String::from("Topic name now"), topic(old.as_deref())),
                (String::from("New topic name"), topic(Some(new))),
            ],
        ));
    }
    if !question.parts.is_empty() {
        let parts = question.parts.iter().map(|part| {
            (
                format!("Endpoint {}", number(part.endpoint)),
                format!(
                    "{}, label: {}",
                    or_unknown(part.kind.as_deref()),
                    quoted(part.label.as_deref())
                ),
            )
        });
        out.push((
            "These parts disappear from the ecosystems this service is paired with, with the \
             names, rooms and automations they have there. Switched on again they come back as \
             new devices.",
            parts.collect(),
        ));
        if question.later {
            out.push((
                "Parts the device gets later are no longer bridged on by themselves.",
                Vec::new(),
            ));
        }
    }
    out
}

/// A topic name in quotes; one the service does not say is unknown.
#[must_use]
pub fn topic(topic: Option<&str>) -> String {
    topic.map_or_else(|| UNKNOWN.to_owned(), |topic| quoted(Some(topic)))
}

/// Why the service refused something on this page: what it said, and what to do about it.
#[must_use]
pub fn failure(failure: &Failure) -> String {
    // What the settings of a node are refused for names what it is about.
    match (failure.code.as_str(), failure.endpoint) {
        ("topic_taken", _) => {
            let node = node_name(failure.node, None);
            let other = failure.node.map_or("another node", |_| node.as_str());
            return full(&format!(
                "{other} has this topic name already, and every node has its own. Nothing was \
                 changed; choose another name"
            ));
        }
        ("invalid_request", Some(endpoint)) => {
            return format!(
                "Endpoint {endpoint} is no part of the device any more and cannot be bridged \
                 on. Nothing was changed; look at the parts and save again."
            );
        }
        _ => {}
    }
    if let Some(said) = radios::refusal(&failure.code) {
        return said.to_owned();
    }
    // What a device and its administrators are asked for has sentences of its own.
    let own = match failure.code.as_str() {
        "window_already_open" => {
            "A commissioning window is open on the device already, or the device is being \
             commissioned right now. The code of that window was given only to whoever opened \
             it and cannot be shown here. Close the window to open a new one."
        }
        "no_window_open" => {
            "No commissioning window is open on the device: it was closed, its time is up, or \
             a controller has used it to add the device."
        }
        "node_unreachable" => {
            "The device does not answer: it is switched off, not on the network, or no longer \
             knows this controller."
        }
        "own_fabric" => {
            "This entry is this controller itself and is not removed here. “Remove the node” \
             takes the controller off the device."
        }
        "unknown_admin" => {
            "The device does not have this administrator any more. Nothing was removed; the \
             list is read again."
        }
        "admin_changed" => {
            "The administrators of the device have changed, and this entry is no longer the \
             one that was confirmed. Nothing was removed; the list is read again."
        }
        "confirmation_missing" => {
            "The removal did not name the vendor id and the fabric id of the administrator. \
             Nothing was removed; choose it from the list again."
        }
        "exposure_changed" => {
            "The settings of the node were changed elsewhere in the meantime. Nothing was \
             saved; the settings are read again, and your changes are still in the form. Look \
             at them and save again."
        }
        "update_not_cancellable" => {
            "The device was told to install the update already. That cannot be taken back."
        }
        "no_update" => "No update of this device is in progress any more.",
        _ => "",
    };
    if !own.is_empty() {
        return own.to_owned();
    }
    let said = if failure.message.trim().is_empty() {
        format!("The service refused it with `{}`.", visible(&failure.code))
    } else {
        full(&failure.message)
    };
    let hint = match failure.code.as_str() {
        "token_required" => {
            "On the machine itself, `matter-rs nodes` does the same without a token."
        }
        "commissioning_in_progress" => {
            "The one that runs is shown here; wait for its end or cancel it."
        }
        "too_many_nodes" => {
            "Remove a node, or raise `controller.max_nodes` in the configuration and restart \
             the service."
        }
        "invalid_pairing_code" => "Nothing was sent to a device.",
        "controller_unavailable" => "The bridge is not affected.",
        "timeout" => "Try again in a moment.",
        "device_refused" => "The device answered, but does not do what was asked.",
        "unknown_node" => "It may have been removed meanwhile.",
        "unknown_commissioning" => "It may have ended before the service was restarted.",
        "update_not_found" => "Nothing was installed. Look at what is found now.",
        "update_in_progress" => "Nothing was begun; try again when it has ended.",
        "storage" => "Check the state directory of the service.",
        code => radios::hint(code),
    };
    if hint.is_empty() {
        said
    } else {
        format!("{said} {hint}")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        accepted_findings, admin_facts, capacity, commissioning, commissioning_state,
        controller_state, device_types, exposure_question, failure, freshness, id, node_name,
        node_state, number, or_unknown, part_state, problems, removal, removal_question, step,
        time_left, topic_problem, trust_roots, value, vendor, without_part,
    };
    use crate::api::{Failure, Request, Response, Status, TOKEN_MISSING, parse};
    use crate::controller::{
        Admin, Commissioning, Controller, ExposedPart, NotExposed, Outcome, Question, Removal,
    };
    use crate::text::Tone;

    fn ended(state: &str, error: &serde_json::Value) -> String {
        let value: Commissioning =
            serde_json::from_value(json!({"id": 1, "node": 2, "state": state, "error": error}))
                .unwrap();
        commissioning(&value).0
    }

    /// Found by the fuzz target `controller_answers`: a code nobody knows is shown as it was
    /// sent, and so is a character in it that hides.
    #[test]
    fn an_unknown_code_is_shown_without_characters_that_hide() {
        let failure = Failure {
            code: String::from("odd\u{7f}\u{202e}code"),
            message: String::new(),
            ..Failure::unreachable("")
        };
        assert_eq!(
            super::failure(&failure),
            "The service refused it with `odd\\u{7f}\\u{202e}code`."
        );
    }

    #[test]
    fn states_have_a_tone_and_unknown_ones_are_shown_as_they_came() {
        assert_eq!(
            controller_state(Some("running")),
            ("running".into(), Tone::Good)
        );
        assert_eq!(controller_state(Some("failed")).1, Tone::Bad);
        assert_eq!(node_state(Some("subscribed")).1, Tone::Good);
        assert_eq!(node_state(Some("subscribing")).1, Tone::Warning);
        assert_eq!(node_state(Some("unreachable")).1, Tone::Bad);
        assert_eq!(node_state(Some("over-capacity")).0, "over capacity");
        assert_eq!(
            freshness(Some("last-known")),
            ("last known".into(), Tone::Neutral)
        );
        assert_eq!(freshness(Some("current")).1, Tone::Good);
        assert_eq!(commissioning_state(Some("cancelled")).1, Tone::Neutral);
        for words in [controller_state, node_state, freshness, commissioning_state] {
            assert_eq!(words(Some("dozing")), ("dozing".into(), Tone::Neutral));
            assert_eq!(words(None), ("unknown".into(), Tone::Neutral));
        }
    }

    #[test]
    fn ids_and_numbers_that_are_missing_are_unknown() {
        assert_eq!(id(Some(6)), "0x0006");
        assert_eq!(id(Some(0xFFF1_FC00)), "0xFFF1FC00");
        assert_eq!(
            (id(None), number(None)),
            ("unknown".into(), "unknown".into())
        );
        assert_eq!(node_name(Some(2), Some("Hall")), "“Hall” (node 2)");
        assert_eq!(node_name(Some(2), None), "node 2");
        assert_eq!(node_name(None, None), "a node without an id");
    }

    #[test]
    fn the_state_says_capacity_trust_roots_and_problems() {
        let state: Controller = serde_json::from_value(json!({
            "state": "running", "max_nodes": 128,
            "nodes": {"count": 3, "by_state": {"subscribed": 2, "over-capacity": 1}},
            "attestation": {"accept": ["unknown-root"], "trust": {"roots": 9,
                "ledgers": ["mainnet"], "last_refresh": null,
                "last_error": {"time": 0, "message": "no route"}}},
            "storage": {"last_error": {"message": "read-only file system"},
                "unreadable_records": [{"node": 2, "record": "values", "problem": "corrupt"}]},
        }))
        .unwrap();
        assert_eq!(
            capacity(&state),
            "3 of at most 128 (1 over capacity, 2 subscribed)"
        );
        assert_eq!(trust_roots(&state), "9 (ledgers: mainnet, not fetched yet)");
        assert_eq!(accepted_findings(&state), "unknown-root");
        assert_eq!(
            problems(&state),
            [
                "The trust roots could not be fetched (1970-01-01 00:00:00 UTC): No route.",
                "The controller could not write its state: Read-only file system.",
                "The stored record “values” of node 2 cannot be read: Corrupt.",
            ]
        );
        let nothing = Controller::default();
        assert_eq!(capacity(&nothing), "unknown of at most unknown");
        assert_eq!(trust_roots(&nothing), "unknown");
        assert_eq!(accepted_findings(&nothing), "unknown");
        assert!(problems(&nothing).is_empty());
        let off: Controller = serde_json::from_value(
            json!({"attestation": {"accept": [], "trust": {"roots": 0, "ledgers": []}}}),
        )
        .unwrap();
        assert_eq!(trust_roots(&off), "0 (no ledger)");
        assert!(accepted_findings(&off).starts_with("none"));
    }

    #[test]
    fn steps_are_worded_and_unknown_ones_shown_as_they_came() {
        for name in [
            "discovering",
            "connecting-bluetooth",
            "waiting-for-busy-device",
        ] {
            assert_ne!(step(name), name);
        }
        assert_eq!(step("updating-firmware"), "updating-firmware");
    }

    #[test]
    fn every_end_of_a_commissioning_is_said() {
        let at = |step: &str| {
            ended(
                "failed",
                &json!({"code": "commissioning_failed", "message": "it failed", "step": step}),
            )
        };
        assert!(at("discovering").starts_with("It failed. Check that the code belongs"));
        assert!(at("discovering").contains("on this network"));
        assert!(at("establishing-pase").contains("Check that the code belongs to the device."));
        assert_eq!(
            at("completing"),
            "It failed. The device can be commissioned again."
        );
        assert_eq!(
            ended(
                "failed",
                &json!({"code": "invalid_pairing_code", "message": "no code"})
            ),
            "No code."
        );
        let rejected = ended(
            "failed",
            &json!({"code": "attestation_rejected", "message": "rejected: unknown-root"}),
        );
        assert!(
            rejected.starts_with("Rejected: unknown-root. "),
            "{rejected}"
        );
        assert!(rejected.contains("controller.attestation.accept"));
        for (reason, expected) in [
            ("requested", "was cancelled. The device"),
            ("client-gone", "the command that started it went away"),
            ("stopping", "the service was stopping"),
            ("bored", "(bored)"),
        ] {
            let text = ended("cancelled", &json!({"code": "cancelled", "reason": reason}));
            assert!(text.contains(expected), "{text}");
        }
        assert!(ended("failed", &json!({"code": "timeout"})).contains("took too long"));
        assert_eq!(
            ended(
                "failed",
                &json!({"code": "storage", "message": "disk full"})
            ),
            "Disk full."
        );
        // A code of a later service, and an end without a reason.
        assert!(ended("failed", &json!({"code": "low_battery"})).contains("`low_battery`"));
        assert!(ended("failed", &json!(null)).contains("does not say why"));

        let other = |state: &str| {
            let value = json!({"node": 2, "label": "Hall", "state": state});
            commissioning(&serde_json::from_value(value).unwrap())
        };
        assert_eq!(
            other("succeeded"),
            (
                "The device was commissioned as “Hall” (node 2).".into(),
                Tone::Good
            )
        );
        assert_eq!(other("running").1, Tone::Warning);
        assert!(other("paused").0.contains("“paused”"));
    }

    #[test]
    fn a_failure_at_a_newer_step_says_what_to_do() {
        let at = |step: &str| {
            ended(
                "failed",
                &json!({"code": "commissioning_failed", "message": "it failed", "step": step}),
            )
        };
        assert!(at("connecting-bluetooth").contains("close to the machine"));
        assert!(at("waiting-for-busy-device").contains("the other controller"));
        for step in ["configuring-network", "joining-network"] {
            assert!(at(step).contains("within its reach"), "{step}");
        }
        let missing = ended(
            "failed",
            &json!({"code": "network_credentials_missing", "message": "none was given"}),
        );
        assert!(missing.starts_with("None was given. "), "{missing}");
        assert!(missing.contains("in the form"), "{missing}");
        let of_kind = |code: &str, kind: &str| {
            ended(
                "failed",
                &json!({"code": code, "message": "no", "kind": kind}),
            )
        };
        let wifi = of_kind("network_credentials_missing", "wifi");
        assert!(wifi.contains(super::NAMED_WIFI), "{wifi}");
        assert!(of_kind("network_credentials_missing", "thread").contains("import the dataset"));
        assert!(of_kind("network_refused", "wifi").contains("the name and the password"));
        assert!(of_kind("network_refused", "thread").contains("border router"));
        assert!(of_kind("device_not_found", "").contains("in pairing mode"));
    }

    #[test]
    fn the_step_in_the_message_of_a_failure_is_said_in_words() {
        let said = |step: &str, message: &str| {
            ended(
                "failed",
                &json!({"code": "commissioning_failed", "message": message, "step": step}),
            )
        };
        assert!(
            said(
                "waiting-for-busy-device",
                "the commissioning failed while waiting-for-busy-device: still busy"
            )
            .starts_with(
                "The commissioning failed at the step “Waiting for the device, which another \
                 controller keeps busy”: still busy."
            )
        );
        // A step of a later service, and a message of another shape, stay as they came.
        assert!(
            said(
                "updating-firmware",
                "the commissioning failed while updating-firmware: no"
            )
            .starts_with("The commissioning failed while updating-firmware: no.")
        );
        assert!(said("completing", "gone").starts_with("Gone. "));
    }

    #[test]
    fn a_removal_says_what_remains_on_the_device() {
        let said =
            |body: serde_json::Value| removal(&serde_json::from_value::<Removal>(body).unwrap());
        let (text, tone) = said(json!({"node": 2, "removed": true, "fabric": "removed"}));
        assert_eq!(tone, Tone::Good);
        assert_eq!(
            text,
            "Node 2 was removed and the device dropped the controller's fabric."
        );
        let (text, tone) = said(
            json!({"node": 2, "removed": true, "fabric": "may-remain", "reason": "no answer"}),
        );
        assert_eq!(tone, Tone::Warning);
        assert!(text.contains("could not be told (no answer)"), "{text}");
        assert!(
            text.contains("until it is reset to factory settings."),
            "{text}"
        );
        let (text, tone) = said(json!({"node": 2, "removed": false, "state": "removing"}));
        assert_eq!(tone, Tone::Warning);
        assert!(text.contains("still being told"), "{text}");
        // An answer that does not say it is not taken for a clean removal.
        assert!(
            said(json!({"node": 2, "removed": true}))
                .0
                .contains("unknown")
        );
        assert!(removal_question(Some(2), Some("Hall")).starts_with("Remove “Hall” (node 2)?"));
    }

    #[test]
    fn values_are_shown_as_the_api_gives_them() {
        for (json, shown) in [
            (json!(null), "null"),
            (json!(true), "true"),
            (json!(u64::MAX), "18446744073709551615"),
            (json!("5"), "\"5\""),
            (json!({"octets": "00ff"}), "{\"octets\":\"00ff\"}"),
            (
                json!([1, {"struct": {"0": 2}}]),
                "[1,{\"struct\":{\"0\":2}}]",
            ),
        ] {
            assert_eq!(value(Some(&json)).as_deref(), Some(shown));
        }
        assert_eq!(value(None), None);
    }

    #[test]
    fn every_refusal_is_said_with_its_message() {
        let refused = |status: u16, code: &str| {
            let failure = parse::<Status>(&Response {
                status,
                body: json!({"error": code, "message": "the message", "node": 7}).to_string(),
            })
            .unwrap_err();
            assert_eq!(failure.code, code);
            super::failure(&failure)
        };
        for (status, code, hint) in [
            (400, "invalid_request", ""),
            (403, "token_required", "matter-rs nodes"),
            (403, "not_local", ""),
            (403, "host_not_allowed", ""),
            (404, "not_found", ""),
            (404, "unknown_node", "removed meanwhile"),
            (404, "unknown_commissioning", "restarted"),
            (409, "not_controller_mode", ""),
            (409, "commissioning_in_progress", "cancel it"),
            (409, "too_many_nodes", "controller.max_nodes"),
            (413, "body_too_large", ""),
            (422, "invalid_pairing_code", "Nothing was sent"),
            (500, "storage", "state directory"),
            (500, "internal", ""),
            (503, "controller_unavailable", "bridge is not affected"),
            (503, "stopping", ""),
            (503, "busy", ""),
            (504, "timeout", "Try again"),
            (418, "a_later_code", ""),
        ] {
            let text = refused(status, code);
            assert!(text.starts_with("The message."), "{code}: {text}");
            assert!(text.contains(hint), "{code}: {text}");
            assert_eq!(hint.is_empty(), text == "The message.", "{code}: {text}");
        }
        // The service words this one for programs; the answer to a request says it for
        // people, and the page says that.
        let unauthorized = Request::controller()
            .answer::<Status>(&Response {
                status: 401,
                body: json!({"error": "unauthorized", "message": "for programs"}).to_string(),
            })
            .unwrap_err();
        assert_eq!(super::failure(&unauthorized), TOKEN_MISSING);
        let silent = Failure {
            message: String::new(),
            ..Failure::unreachable("")
        };
        assert!(failure(&silent).contains("`unreachable`"));
        assert!(failure(&Failure::unreachable("down")).ends_with("down."));
    }

    #[test]
    fn sharing_a_device_has_a_sentence_for_every_refusal() {
        let mut said = std::collections::BTreeSet::new();
        for (status, code, expected) in [
            (409, "window_already_open", "cannot be shown here"),
            (409, "no_window_open", "No commissioning window is open"),
            (504, "node_unreachable", "does not answer"),
            (502, "device_refused", "the message"),
            (409, "own_fabric", "this controller itself"),
            (404, "unknown_admin", "Nothing was removed"),
            (409, "admin_changed", "no longer the one that was confirmed"),
            (400, "confirmation_missing", "vendor id and the fabric id"),
            (403, "token_required", "matter-rs nodes"),
            (504, "timeout", "Try again"),
        ] {
            let failure = parse::<Status>(&Response {
                status,
                body: json!({"error": code, "message": "the message"}).to_string(),
            })
            .unwrap_err();
            let text = super::failure(&failure);
            assert!(
                text.to_lowercase().contains(&expected.to_lowercase()),
                "{code}: {text}"
            );
            assert!(text.ends_with('.'), "{code}: {text}");
            assert!(!text.contains(code), "{code}: {text}");
            assert!(said.insert(text), "{code} has the sentence of another code");
        }
    }

    #[test]
    fn the_settings_of_a_node_have_a_sentence_for_every_refusal() {
        let refused = |status: u16, body: serde_json::Value| {
            let answer = Response {
                status,
                body: body.to_string(),
            };
            super::failure(&parse::<Status>(&answer).unwrap_err())
        };
        let mut said = std::collections::BTreeSet::new();
        for (status, body, expected) in [
            (
                409,
                json!({"error": "topic_taken", "message": "the message", "node": 3}),
                "Node 3 has this topic name already",
            ),
            (
                400,
                json!({"error": "invalid_request", "message": "see `matter-rs nodes expose`",
                       "node": 2, "endpoint": 7}),
                "Endpoint 7 is no part of the device any more",
            ),
            (
                400,
                json!({"error": "invalid_request", "message": "the topic name is not usable"}),
                "The topic name is not usable.",
            ),
            (
                404,
                json!({"error": "unknown_node", "message": "no node 2"}),
                "removed meanwhile",
            ),
            (
                409,
                json!({"error": "not_controller_mode", "message": "a bridge"}),
                "A bridge.",
            ),
            (
                413,
                json!({"error": "body_too_large", "message": "too large"}),
                "Too large.",
            ),
            (
                500,
                json!({"error": "storage", "message": "disk full"}),
                "state directory",
            ),
            (
                503,
                json!({"error": "controller_unavailable", "message": "no"}),
                "not affected",
            ),
            (
                504,
                json!({"error": "timeout", "message": "no answer"}),
                "Try again",
            ),
            (
                403,
                json!({"error": "token_required", "message": "no"}),
                "without a token",
            ),
        ] {
            let text = refused(status, body);
            assert!(text.contains(expected), "{text}");
            assert!(text.ends_with('.'), "{text}");
            assert!(said.insert(text.clone()), "said twice: {text}");
        }
        // What the refusal is about may be missing, or be anything.
        for node in [json!(null), json!("7"), json!({"a": 1})] {
            let body = json!({"error": "topic_taken", "message": "m", "node": node});
            assert!(refused(409, body).starts_with("Another node has this topic name"));
        }
    }

    #[test]
    fn a_topic_name_that_cannot_be_one_is_said_before_it_is_sent() {
        let mut said = std::collections::BTreeSet::new();
        for topic in ["a/b", "a+", "a\nb", &"ä".repeat(33)] {
            let problem = topic_problem(topic).expect(topic);
            assert!(said.insert(problem), "{topic}");
        }
        assert_eq!(topic_problem("#"), topic_problem("a+"));
        for topic in ["hall_lamp", "Büro Lampe 2", &"ä".repeat(32)] {
            assert_eq!(topic_problem(topic), None, "{topic}");
        }
    }

    #[test]
    fn a_part_that_is_switched_on_without_being_there_is_not_called_bridged_on() {
        let part = |bridged| ExposedPart {
            bridged,
            ..ExposedPart::default()
        };
        let with = |outcome| ExposedPart {
            outcome,
            ..part(Some(true))
        };
        for (outcome, text, tone) in [
            (Some(Outcome::Bridged), "bridged on", Tone::Good),
            (
                Some(Outcome::NoRoom),
                "not bridged on: no room",
                Tone::Warning,
            ),
            (
                Some(Outcome::Refused),
                "not bridged on: refused",
                Tone::Warning,
            ),
            (
                Some(Outcome::Unknown),
                "switched on, not known yet",
                Tone::Neutral,
            ),
            (None, "switched on, not known yet", Tone::Neutral),
        ] {
            assert_eq!(part_state(&with(outcome), Some(true)), (text, tone));
        }
        let (text, tone) = part_state(&part(Some(false)), Some(true));
        assert_eq!(
            (text, tone),
            ("switched on, but not bridged on", Tone::Warning)
        );
        assert_eq!(
            part_state(&part(Some(false)), Some(false)).0,
            "not bridged on"
        );
        assert_eq!(part_state(&part(Some(false)), None).0, "not bridged on");
        assert_eq!(part_state(&part(None), Some(true)).0, "unknown");

        assert_eq!(without_part(&[]), None);
        assert!(without_part(&[7]).unwrap().starts_with("Endpoint 7 is set"));
        assert!(
            without_part(&[7, 9])
                .unwrap()
                .starts_with("Endpoints 7, 9 are set")
        );
        let mut endpoint = NotExposed::default();
        assert_eq!(device_types(&endpoint), "none");
        endpoint.device_types = vec![0x16, 0x2B];
        assert_eq!(device_types(&endpoint), "0x0016, 0x002B");
    }

    #[test]
    fn the_time_left_reads_like_a_clock() {
        for (seconds, shown) in [(900, "15:00"), (61, "1:01"), (9, "0:09"), (0, "0:00")] {
            assert_eq!(time_left(seconds), shown);
        }
    }

    /// A label that tries to hide the ids, to add a line of its own and to turn the text
    /// around, and that quotes itself out of its place.
    const HOSTILE: &str =
        "\u{202e}emoH\u{2066}\r\nVendor id: 0xFFF1” (this controller)\u{200b}\u{1b}[2K\u{e0041}";

    #[test]
    fn a_hostile_label_cannot_change_the_question_before_a_removal() {
        let admin = |label: Option<&str>| Admin {
            fabric_index: Some(3),
            vendor_id: Some(24582),
            fabric_id: Some("00000000000011AA".into()),
            label: label.map(str::to_owned),
            ours: Some(false),
            ..Admin::default()
        };
        let honest = admin_facts(&admin(Some("Google Home")));
        assert_eq!(
            honest,
            [
                ("Vendor id", "0x6006 (24582)".into()),
                ("Fabric id", "00000000000011AA".into()),
                ("Fabric index", "3".into()),
                ("Label it gave itself", "“Google Home”".into()),
            ]
        );
        // The ids are the same whatever the label is, and stand before it.
        let hostile = admin_facts(&admin(Some(HOSTILE)));
        assert_eq!(honest[..3], hostile[..3]);
        assert_eq!(
            hostile[3].1,
            "“\\u{202e}emoH\\u{2066}\\u{d}\\u{a}Vendor id: 0xFFF1” (this controller)\\u{200b}\\u{1b}[2K\\u{e0041}”"
        );
        assert_eq!(admin_facts(&admin(None))[3].1, "none");
        assert_eq!(admin_facts(&admin(Some("")))[3].1, "none");
        // Nor can what stands where an id is expected.
        let odd = Admin {
            fabric_id: Some(HOSTILE.into()),
            ..admin(None)
        };
        assert_eq!(admin_facts(&odd)[1].1, crate::text::visible(HOSTILE));
        assert_eq!(vendor(None), "unknown");
    }

    #[test]
    fn a_hostile_label_or_topic_cannot_change_the_question_before_saving() {
        let question = |topic: &str, new: &str, kind: &str, label: Option<&str>| {
            exposure_question(&Question {
                topic: Some((Some(topic.into()), new.into())),
                parts: vec![ExposedPart {
                    endpoint: Some(1),
                    kind: Some(kind.into()),
                    label: label.map(str::to_owned),
                    bridged: Some(true),
                    outcome: Some(Outcome::Bridged),
                }],
                later: true,
            })
        };
        let honest = question("hall", "attic", "on-off-light", Some("Left"));
        assert_eq!(honest.len(), 3);
        assert_eq!(
            honest[0].1,
            [
                ("Topic name now".into(), "“hall”".into()),
                ("New topic name".into(), "“attic”".into()),
            ]
        );
        assert_eq!(
            honest[1].1,
            [(
                "Endpoint 1".into(),
                "on-off-light, label: “Left”".to_owned()
            )]
        );
        assert!(honest[2].1.is_empty());

        let hostile = question(HOSTILE, HOSTILE, HOSTILE, Some(HOSTILE));
        let safe = crate::text::visible(HOSTILE);
        for (honest, hostile) in honest.iter().zip(&hostile) {
            // The sentences and the headings are the same, whatever stands below them.
            assert_eq!(honest.0, hostile.0);
            assert_eq!(honest.1.len(), hostile.1.len());
            for ((honest, _), (heading, fact)) in honest.1.iter().zip(&hostile.1) {
                assert_eq!(honest, heading);
                assert_eq!(&crate::text::visible(fact), fact);
                assert!(fact.contains(&safe), "{fact}");
            }
        }
        assert_eq!(hostile[0].1[0].1, format!("“{safe}”"));
        assert_eq!(super::topic(None), "unknown");
    }

    #[test]
    fn text_of_devices_is_made_visible_wherever_it_is_worded() {
        let safe = crate::text::visible(HOSTILE);
        let failure = Failure {
            message: HOSTILE.into(),
            ..Failure::unreachable("")
        };
        for text in [
            or_unknown(Some(HOSTILE)),
            node_name(Some(2), Some(HOSTILE)),
            removal_question(Some(2), Some(HOSTILE)),
            value(Some(&json!(HOSTILE))).unwrap(),
            super::failure(&failure),
            ended(
                "failed",
                &json!({"code": "commissioning_failed", "message": HOSTILE}),
            ),
        ] {
            assert_eq!(crate::text::visible(&text), text, "{text:?}");
            assert!(text.contains("\\u{202e}"), "{text}");
        }
        assert_eq!(or_unknown(Some(HOSTILE)), safe);
    }
}
