//! Words for what the controller answers.
//!
//! A name this version does not know (a state, a step, a code) is shown as it came. Text may
//! come from a device or from another administrator: whatever does not show as itself in it is
//! made visible ([`visible`]).

use serde_json::Value;

use super::{Admin, Commissioning, CommissioningError, Controller, Counts, Removal};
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
    sharing and removing devices need the management token (`management.token` in the configuration of the \
    service). Enter it at the top right.";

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
        "discovering" => "Looking for the device on the network",
        "establishing-pase" => "Opening a session with the pairing code",
        "reading-device-info" => "Reading what the device is",
        "arming-fail-safe" => "Arming the fail-safe of the device",
        "requesting-attestation" => "Asking for the device attestation",
        "verifying-attestation" => "Verifying the device attestation",
        "requesting-csr" => "Asking for the certificate request",
        "installing-credentials" => "Installing the credentials of the fabric",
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
            let mut text = said("the commissioning failed");
            text.push_str(match error.step.as_deref() {
                Some("discovering") => {
                    " Check that the code belongs to the device, that the device is in pairing \
                     mode and that it is on this network."
                }
                Some("establishing-pase") => " Check that the code belongs to the device.",
                _ => "",
            });
            text.push_str(" The device can be commissioned again.");
            text
        }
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

/// Why the service refused something on this page: what it said, and what to do about it.
#[must_use]
pub fn failure(failure: &Failure) -> String {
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
        _ => "",
    };
    if !own.is_empty() {
        return own.to_owned();
    }
    let said = if failure.message.trim().is_empty() {
        format!("The service refused it with `{}`.", failure.code)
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
        "storage" => "Check the state directory of the service.",
        _ => "",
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
        controller_state, failure, freshness, id, node_name, node_state, number, or_unknown,
        problems, removal, removal_question, step, time_left, trust_roots, value, vendor,
    };
    use crate::api::{Failure, Request, Response, Status, TOKEN_MISSING, parse};
    use crate::controller::{Admin, Commissioning, Controller, Removal};
    use crate::text::Tone;

    fn ended(state: &str, error: &serde_json::Value) -> String {
        let value: Commissioning =
            serde_json::from_value(json!({"id": 1, "node": 2, "state": state, "error": error}))
                .unwrap();
        commissioning(&value).0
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
            "establishing-pase",
            "reading-device-info",
            "arming-fail-safe",
            "requesting-attestation",
            "verifying-attestation",
            "requesting-csr",
            "installing-credentials",
            "finding-operational",
            "establishing-case",
            "completing",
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
