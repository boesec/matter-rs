//! Words for the updates of the service itself.

use super::update::{size, version};
use super::{UNKNOWN, full, number, or_unknown};
use crate::api::Failure;
use crate::controller::{OwnAction, OwnAnswer, OwnQuestion, ServiceUpdate, ServiceUpdateEnd};
use crate::text::{Tone, utc, visible};

/// What is said in place of the card's content without a token.
pub const OWN_NEEDS_TOKEN: &str = "The updates of matter-rs itself need the management token \
    (`management.token` in the configuration of the service). Enter it at the top right. On the \
    machine itself, `matter-rs self-update status` does the same without a token.";

/// What is said of a build that takes no updates of itself.
pub const OWN_NOT_BUILT: &str = "This build of matter-rs takes no updates of itself: it was made \
    without the Cargo feature `self-update`. The release packages have it; any other \
    installation is updated the way it was installed.";

/// What is said while the service restarts for an update.
pub const OWN_RESTARTING: &str = "The service does not answer: it restarts for the update, which \
    takes a minute or two. This page goes on asking and shows how it ended; there is nothing to \
    do, and the machine should stay switched on.";

/// What is said while the service does not answer for another reason.
pub const OWN_SILENT: &str = "The service does not answer at the moment. What is shown here is \
    what it said last; this page goes on asking.";

/// What installing means, said in the question before it.
pub const OWN_WARNING: &str = "The service restarts, and the bridged devices do not answer for \
    a moment. When the new version does not start, the version before is installed again by \
    itself.";

/// What a window for an installation means, said in the question before it.
pub const OWN_ALLOW_WARNING: &str = "The first update that is offered in this time is installed \
    without a further question, whatever its version is. Only releases signed with a key of \
    matter-rs are installed.";

/// What is shown of whether the service takes updates and what it does, and the tone of it.
/// That nobody offers anything is never said as if the service were up to date.
#[must_use]
pub fn own_state(service: &ServiceUpdate) -> (String, Tone) {
    match service.enabled {
        Some(true) => {}
        Some(false) => return (String::from("takes no updates"), Tone::Neutral),
        None => return (UNKNOWN.to_owned(), Tone::Neutral),
    }
    let offered = || version(service.offer.as_ref().map(|offer| &offer.version));
    match service.state.as_deref() {
        Some("idle") if service.offer.is_none() => {
            (String::from("nothing is offered"), Tone::Neutral)
        }
        Some("querying") => (String::from("asking for updates"), Tone::Neutral),
        Some("delayed-on-query") => (String::from("asked again later"), Tone::Neutral),
        Some("idle" | "waiting-for-consent") => {
            (format!("update to {} is offered", offered()), Tone::Warning)
        }
        Some("rolling-back") => (String::from("going back to the version before"), Tone::Bad),
        Some(_) if service.is_running() => {
            let percent = service
                .percent()
                .map_or_else(String::new, |percent| format!(", {percent} %"));
            (
                format!("updating to {}{percent}", version(service.target.as_ref())),
                Tone::Warning,
            )
        }
        other => (or_unknown(other), Tone::Neutral),
    }
}

/// Why the service takes no updates, and what to do about it. `None` when it takes them.
#[must_use]
pub fn own_off(service: &ServiceUpdate) -> Option<String> {
    if service.enabled != Some(false) {
        return None;
    }
    let said = service.message.as_deref().unwrap_or_default();
    let own = match service.reason.as_deref().unwrap_or_default() {
        "not-configured" => {
            "Updates of matter-rs over Matter are not switched on. To switch them on, run \
             `sudo matter-rs-update enable` on the machine, set `enabled = true` under \
             `[self_update]` in the configuration, and restart the service."
        }
        "helper-not-installed" => {
            "The update helper is not installed or was never switched on. It comes with the \
             packages of matter-rs: run `sudo matter-rs-update enable` on the machine and restart \
             the service."
        }
        "helper-not-enabled" => {
            "The update helper is switched off. Run `sudo matter-rs-update enable` on the \
             machine and restart the service."
        }
        "no-packages" => {
            "There are no packages of matter-rs for this system, so an update cannot be \
             installed by itself. Update it the way it was installed."
        }
        _ => "",
    };
    if !own.is_empty() {
        return Some(own.to_owned());
    }
    let hint = match service.reason.as_deref().unwrap_or_default() {
        "helper-not-ready" => {
            " `sudo matter-rs-update status` on the machine says more; restart the service once \
             it is put right."
        }
        "helper-status-unreadable" => {
            " Run `sudo matter-rs-update enable` on the machine again and restart the service."
        }
        "other-state-directory" => {
            " The packages keep the state in `/var/lib/matter-rs`; updates of matter-rs work with \
             that directory only."
        }
        "no-requestor" => " Restart the service.",
        _ => "",
    };
    let said = if said.trim().is_empty() {
        format!(
            "The service gives the reason `{}`.",
            or_unknown(service.reason.as_deref())
        )
    } else {
        full(said)
    };
    Some(format!("{said}{hint}"))
}

/// What the state means and whose confirmation counts, in a sentence or two; `None` for a
/// service that takes no updates.
#[must_use]
pub fn own_explained(service: &ServiceUpdate) -> Option<String> {
    if service.enabled != Some(true) {
        return None;
    }
    let mut text = match service.confirm.as_deref() {
        Some("administrator") => String::from(
            "An update is confirmed in the ecosystem that offers it, for example with its \
             install button; nothing is confirmed here (`self_update.confirm`).",
        ),
        Some("local") => String::from(
            "An ecosystem can offer an update; it is installed only when it is confirmed here \
             or on the machine itself.",
        ),
        other => format!("Whose confirmation counts: {}.", or_unknown(other)),
    };
    match service.check {
        Some(true) => text.push_str(" The ecosystems are asked once a day."),
        Some(false) => text.push_str(
            " The ecosystems are asked only on request (`self_update.check` is off), or when one \
             announces an update.",
        ),
        None => {}
    }
    if service.providers.as_ref().is_some_and(Vec::is_empty) {
        text.push_str(
            " None of them has said yet that it gives updates, so there is nobody to ask; one \
             that announces an update is asked at once.",
        );
    }
    Some(text)
}

/// Where the update in progress is, in a sentence.
#[must_use]
pub fn own_progress(service: &ServiceUpdate) -> String {
    match service.state.as_deref() {
        Some("downloading") => match service.download.zip(service.percent()) {
            Some(((done, all), percent)) => format!(
                "Downloading the update: {} of {} ({percent} %).",
                size(Some(done)),
                size(Some(all))
            ),
            None => String::from("Downloading the update."),
        },
        Some("checking") => String::from("Checking the downloaded file."),
        Some("delayed-on-apply") => String::from(
            "The file is here. The ecosystem asks to wait before it is installed, and is asked \
             again.",
        ),
        Some("applying") => String::from(
            "The update is being installed. The service restarts on the way, and this page does \
             not get an answer for a while.",
        ),
        Some("rolling-back") => String::from(
            "The new version did not run as it should; the version before is installed again.",
        ),
        other => full(&or_unknown(other)),
    }
}

/// How the last update ended, and the tone of it.
#[must_use]
pub fn own_ended(last: &ServiceUpdateEnd) -> (String, Tone) {
    let what = match (&last.version.number, &last.version.text) {
        (None, None) => String::from("The update"),
        _ => format!("The update to {}", version(Some(&last.version))),
    };
    let time = last
        .at
        .map_or_else(String::new, |time| format!(" ({})", utc(time)));
    let given = |text: &Option<String>| {
        text.as_deref()
            .filter(|text| !text.trim().is_empty())
            .map(visible)
    };
    let why = match (given(&last.reason), given(&last.detail)) {
        (Some(reason), Some(detail)) => full(&format!("{reason}: {detail}")),
        (Some(one), None) | (None, Some(one)) => full(&one),
        (None, None) => String::new(),
    };
    let (ended, tone) = match last.result.as_deref() {
        Some("installed") => return (format!("{what} was installed{time}."), Tone::Good),
        Some("rolled back") => (
            "was installed and did not run as it should, so the version before is back",
            Tone::Bad,
        ),
        Some("refused") => ("was refused", Tone::Bad),
        Some("failed") => ("failed", Tone::Bad),
        Some("discarded") => ("was not installed", Tone::Neutral),
        Some("not confirmed") => ("was not confirmed", Tone::Neutral),
        Some("cancelled") => return (format!("{what} was cancelled{time}."), Tone::Neutral),
        other => {
            let text = format!("{what} ended with “{}”{time}. {why}", or_unknown(other));
            return (text.trim_end().to_owned(), Tone::Neutral);
        }
    };
    let text = format!("{what} {ended}{time}. {why}");
    (text.trim_end().to_owned(), tone)
}

/// What the button that ends something says.
#[must_use]
pub fn own_cancel(service: &ServiceUpdate) -> &'static str {
    if service.is_running() {
        "Cancel the update"
    } else if service.offer.is_some() {
        "Drop the offer"
    } else if service.allowed_until.is_some() {
        "Close the window for an installation"
    } else {
        "Stop asking"
    }
}

/// What names the thing in the question before it, each with its heading. `origin` is who
/// offers the update.
#[must_use]
pub fn own_facts(question: &OwnQuestion, origin: String) -> Vec<(&'static str, String)> {
    match question {
        OwnQuestion::Install { installed, offer } => vec![
            ("Installed now", version(installed.as_ref())),
            ("New version", version(Some(&offer.version))),
            ("Offered by", origin),
        ],
        OwnQuestion::Allow { minutes } => vec![("For", minutes_text(*minutes))],
    }
}

/// A number of minutes as people read it.
#[must_use]
pub fn minutes_text(minutes: u64) -> String {
    match minutes {
        1 => String::from("1 minute"),
        60 => String::from("1 hour"),
        hours if hours > 60 && hours.is_multiple_of(60) => format!("{} hours", hours / 60),
        minutes => format!("{minutes} minutes"),
    }
}

/// What came of a request that was carried out.
pub(crate) fn own_answer(action: OwnAction, answer: &OwnAnswer) -> String {
    match action {
        OwnAction::Check => match answer.asking {
            Some(1) => String::from("One ecosystem is asked. What it offers is shown here."),
            count => format!(
                "Ecosystems that are asked: {}. What they offer is shown here.",
                number(count)
            ),
        },
        OwnAction::Allow => match answer.allowed_until {
            Some(until) => format!(
                "An update that is offered until {} is installed without a further question.",
                utc(until)
            ),
            None => String::from("An update that is offered now is installed."),
        },
        OwnAction::Install => String::from(
            "The update is confirmed. The ecosystem is asked once more, then the update is \
             fetched and installed; this goes on when the page is left.",
        ),
        OwnAction::Cancel => match (answer.cancelled, answer.window_closed) {
            (true, _) => String::from("What was under way was ended. Nothing was installed."),
            (false, Some(true)) => String::from(
                "The window is closed: nothing is installed without a confirmation any more.",
            ),
            (false, _) => String::from("Nothing was under way any more."),
        },
    }
}

/// Why something was not carried out, and what to do about it.
pub(crate) fn own_refusal(action: OwnAction, failure: &Failure) -> String {
    if failure.is_unanswered() || matches!(failure.status, 502..=504) {
        let perhaps = match action {
            OwnAction::Check => "",
            _ => {
                " It may have been done all the same; what is shown here tells once the service \
                  answers again."
            }
        };
        return format!("The service did not answer.{perhaps}");
    }
    let hint = match failure.code.as_str() {
        "token_required" => return OWN_NEEDS_TOKEN.to_owned(),
        "unknown_offer" => {
            return String::from(
                "This version is not offered any more. Nothing was installed; look at what is \
                 offered now.",
            );
        }
        "update_in_progress" => " Nothing was begun; try again when it has ended.",
        _ => "",
    };
    own_failure(failure) + hint
}

/// Why nothing is known of the updates.
#[must_use]
pub fn own_failure(failure: &Failure) -> String {
    if failure.is_token_not_configured() {
        return OWN_NEEDS_TOKEN.to_owned();
    }
    if failure.message.trim().is_empty() {
        format!("The service refused it with `{}`.", visible(&failure.code))
    } else {
        full(&failure.message)
    }
}
