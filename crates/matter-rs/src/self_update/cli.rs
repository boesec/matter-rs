//! `matter-rs self-update status|check|allow|install|cancel`: shows what the running service
//! does about updates of itself, and confirms or ends one (Unix).
//!
//! The command finds the service like `matter-rs fabrics` does, through the PID file in the
//! state directory, and asks it through the files of [`super::request`].

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::Signal;
use serde_json::{Value, json};

use super::request;
use super::{Refusal, Request};
use crate::commissioning::cli::{configured_state_dir, find_service};
use crate::commissioning::files::Token;
use crate::terminal::{json_line, lines, shown, text};
use crate::{EXIT_FAILURE, fail};

/// How long the command waits for the service's answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How often it looks for the answer.
const POLL: Duration = Duration::from_millis(25);

/// Why the command ends without an answer.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The service refused, by a stable code.
    Refused(Refusal),
    /// The service was not reached or did not answer.
    Local(String),
}

/// Runs the command; the exit code is 0 when the service did what was asked and 1 otherwise.
pub(crate) fn run(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    request: &Request,
) -> ExitCode {
    let result = state_dir
        .map_or_else(|| configured_state_dir(config), Ok)
        .map_err(Failure::Local)
        .and_then(|state_dir| ask(&state_dir, request, ANSWER_TIMEOUT));
    match result {
        Ok(answer) => {
            if json {
                println!("{}", json_line(&answer));
            } else {
                print!("{}", lines(&render(request, &answer)));
            }
            ExitCode::SUCCESS
        }
        Err(Failure::Local(message)) => fail(&message),
        Err(Failure::Refused(refusal)) => {
            if json {
                println!(
                    "{}",
                    json_line(&json!({
                        "error": { "code": refusal.kind.code(), "message": refusal.message }
                    }))
                );
            }
            eprintln!("error: {}", shown(&refusal.message));
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

/// A version of an answer: its text and its number, as far as they are known.
fn version(value: &Value) -> String {
    match (&value["version_string"], &value["version"]) {
        (Value::Null, Value::Null) => String::from("-"),
        (Value::Null, number) => format!("number {}", text(number)),
        (string, Value::Null) => text(string),
        (string, number) => format!("{} (number {})", text(string), text(number)),
    }
}

fn provider(value: &Value) -> String {
    format!(
        "node {} of the fabric with index {}",
        text(&value["node"]),
        text(&value["fabric_index"])
    )
}

/// The status of the service for people.
fn render_status(answer: &Value) -> String {
    let mut out = format!("installed: {}\n", version(&answer["installed"]));
    if answer["enabled"] == false {
        out.push_str(&format!(
            "updates over Matter: off ({})\n{}\n",
            text(&answer["reason"]),
            text(&answer["message"])
        ));
    } else {
        out.push_str(&format!(
            "updates over Matter: on, confirmed {}\nstate: {}\n",
            match answer["confirm"].as_str() {
                Some("local") => "here (`install`, or within a window opened by `allow`)",
                _ => "by the administrator that offers them",
            },
            text(&answer["state"])
        ));
        if answer["target"].is_object() {
            out.push_str(&format!("in the works: {}\n", version(&answer["target"])));
        }
        match answer["providers"].as_array().map(Vec::as_slice) {
            None | Some([]) => out.push_str("providers: none named by an ecosystem\n"),
            Some(providers) => {
                let named: Vec<String> = providers.iter().map(provider).collect();
                out.push_str(&format!("providers: {}\n", named.join("; ")));
            }
        }
        let offer = &answer["offer"];
        if offer.is_object() {
            out.push_str(&format!(
                "offered: {} by {}, waiting for `matter-rs self-update install {}`\n",
                version(offer),
                provider(&offer["provider"]),
                match &offer["version_string"] {
                    Value::Null => text(&offer["version"]),
                    string => text(string),
                }
            ));
        }
        if !answer["allowed_until"].is_null() {
            out.push_str(&format!(
                "window: open, an offer is installed without a further confirmation (until {} \
                 in seconds since 1970)\n",
                text(&answer["allowed_until"])
            ));
        }
        let last = &answer["last"];
        if last.is_object() {
            out.push_str(&format!(
                "last attempt: {} ({}), version {}",
                text(&last["result"]),
                text(&last["reason"]),
                version(last)
            ));
            if !last["detail"].is_null() {
                out.push_str(&format!(": {}", text(&last["detail"])));
            }
            out.push('\n');
        }
    }
    let helper = &answer["helper"];
    if helper.is_object() {
        out.push_str(&format!(
            "update helper: {}, {}\n",
            if helper["enabled"] == true {
                "switched on"
            } else {
                "not switched on"
            },
            match (helper["ready"].as_bool(), &helper["not_ready"]) {
                (Some(true), _) => String::from("can install here"),
                (_, Value::Null) => String::from("cannot install here"),
                (_, why) => format!("cannot install here ({})", text(why)),
            }
        ));
        if !helper["phase"].is_null() {
            out.push_str(&format!(
                "update helper: installing version {} ({})\n",
                text(&helper["target"]),
                text(&helper["phase"])
            ));
        }
        let last = &helper["last"];
        if last.is_object() {
            out.push_str(&format!(
                "update helper, last attempt: {} ({}), from {} to {}\n",
                text(&last["result"]),
                text(&last["reason"]),
                text(&last["from"]),
                text(&last["to"])
            ));
        }
        if let Some(failed) = helper["failed"]
            .as_array()
            .filter(|failed| !failed.is_empty())
        {
            let failed: Vec<String> = failed.iter().map(text).collect();
            out.push_str(&format!(
                "not tried again: {} (`matter-rs-update forget-failed`)\n",
                failed.join(", ")
            ));
        }
    } else if !answer["helper_error"].is_null() {
        out.push_str(&format!(
            "update helper: {}\n",
            text(&answer["helper_error"])
        ));
    }
    out
}

/// An answer of the service for people.
fn render(request: &Request, answer: &Value) -> String {
    match request {
        Request::Status => render_status(answer),
        Request::Check => format!(
            "asking {} provider(s); `matter-rs self-update status` shows what they say\n",
            text(&answer["asking"])
        ),
        Request::Allow { .. } => format!(
            "for {} minutes an offered update is installed without a further confirmation; \
             `matter-rs self-update cancel` closes the window\n",
            text(&answer["minutes"])
        ),
        Request::Install { .. } => format!(
            "installing {} from {}; `matter-rs self-update status` shows how far it is\n",
            version(&answer["installing"]),
            provider(&answer["installing"]["provider"])
        ),
        Request::Cancel => {
            let window = if answer["window_closed"] == true {
                "the window is closed\n"
            } else {
                ""
            };
            match answer["cancelled"].as_str() {
                Some(state) => format!("cancelled ({})\n{window}", shown(state)),
                None if window.is_empty() => String::from("nothing was under way\n"),
                None => String::from(window),
            }
        }
    }
}

/// Puts `request` to the service whose PID file is in `state_dir` and waits up to `timeout`
/// for the answer.
fn ask(state_dir: &Path, request: &Request, timeout: Duration) -> Result<Value, Failure> {
    let service = find_service(state_dir).map_err(Failure::Local)?;
    let token = Token::new();
    request::write_request(state_dir, request, &token).map_err(|error| {
        Failure::Local(format!(
            "cannot write {} in {}: {error}; run the command as root or as the user of the \
             service",
            request::REQUEST_FILE,
            state_dir.display()
        ))
    })?;
    // Nothing happens by default on this signal, so a service that does not know it stays
    // unharmed.
    if let Err(error) = service.signal(Signal::URG) {
        request::remove_request(state_dir, &token);
        return Err(Failure::Local(format!(
            "cannot send SIGURG to the service (process {}): {error}; run the command as root \
             or as the user of the service",
            service.pid
        )));
    }
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = request::take_result(state_dir, &token) {
            return result.map_err(Failure::Refused);
        }
        if Instant::now() >= deadline {
            // Taken back, so that it cannot be carried out later. A request that is still
            // there was not begun; one that is gone may have been.
            let begun = !request::remove_request(state_dir, &token);
            let outcome = match (request, begun) {
                (Request::Status, _) => "",
                (_, true) => {
                    "; whether it was carried out is not known, `matter-rs self-update status` \
                     shows it"
                }
                (_, false) => "; nothing was changed",
            };
            return Err(Failure::Local(format!(
                "the service (process {}) did not answer within {} seconds{outcome}. Its log \
                 says what happened; a service built without the Cargo feature `self-update`, \
                 or of an older version, does not know this command",
                service.pid,
                timeout.as_secs()
            )));
        }
        thread::sleep(POLL);
    }
}

// On Linux only, like the update helper these files are for.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use serde_json::json;

    use super::{Request, render};

    #[test]
    fn a_service_that_takes_no_updates_says_why() {
        let text = render(
            &Request::Status,
            &json!({
                "enabled": false, "reason": "helper-not-enabled",
                "message": "the update helper is not switched on",
                "confirm": "administrator",
                "installed": { "version": 1_002_004, "version_string": "1.2.3" },
                "helper": { "enabled": false, "ready": true, "not_ready": null, "phase": null,
                            "last": null, "failed": [] },
                "helper_error": null,
            }),
        );
        assert_eq!(
            text,
            "installed: 1.2.3 (number 1002004)\n\
             updates over Matter: off (helper-not-enabled)\n\
             the update helper is not switched on\n\
             update helper: not switched on, can install here\n"
        );
    }

    #[test]
    fn the_status_names_the_offer_and_how_to_confirm_it() {
        let text = render(
            &Request::Status,
            &json!({
                "enabled": true, "confirm": "local", "check": true,
                "installed": { "version": 1_002_004, "version_string": "1.2.3" },
                "state": "waiting-for-consent",
                "target": { "version": 1_002_005, "version_string": "1.2.4" },
                "providers": [{ "fabric_index": 2, "node": 77, "endpoint": 0 }],
                "offer": { "version": 1_002_005, "version_string": "1.2.4",
                           "provider": { "fabric_index": 2, "node": 77, "endpoint": 0 },
                           "seen": 1_798_761_600 },
                "allowed_until": null,
                "last": { "result": "refused", "reason": "offer changed", "detail": "a detail",
                          "version": 1_002_004, "version_string": null, "at": 1 },
                "helper": { "enabled": true, "ready": false, "not_ready": "no systemd",
                            "phase": "watching", "target": "1.2.4",
                            "last": { "result": "rolled back", "reason": "did not start",
                                      "from": "1.2.3", "to": "1.2.4" },
                            "failed": ["1.2.4"] },
            }),
        );
        for line in [
            "state: waiting-for-consent\n",
            "in the works: 1.2.4 (number 1002005)\n",
            "providers: node 77 of the fabric with index 2\n",
            "waiting for `matter-rs self-update install 1.2.4`\n",
            "last attempt: refused (offer changed), version number 1002004: a detail\n",
            "update helper: switched on, cannot install here (no systemd)\n",
            "update helper: installing version 1.2.4 (watching)\n",
            "update helper, last attempt: rolled back (did not start), from 1.2.3 to 1.2.4\n",
            "not tried again: 1.2.4 (`matter-rs-update forget-failed`)\n",
        ] {
            assert!(text.contains(line), "{line:?} is missing in:\n{text}");
        }
    }

    /// What the service was told by a provider or read from the helper's file never reaches
    /// the terminal as it is.
    #[test]
    fn text_from_elsewhere_cannot_act_on_the_terminal() {
        let text = render(
            &Request::Status,
            &json!({
                "enabled": true, "confirm": "administrator",
                "installed": { "version": 1, "version_string": "0.0.0" },
                "state": "idle", "providers": [],
                "offer": { "version": 2, "version_string": "1.0\u{1b}[2J\nstate: idle",
                           "provider": { "fabric_index": 1, "node": 1, "endpoint": 0 } },
                "helper": { "enabled": true, "ready": false,
                            "not_ready": "x\u{1b}]0;title\u{7}\u{202e}" },
            }),
        );
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{202e}'),
            "{text:?}"
        );
        // The line a provider tried to add is no line: it stays inside the text it came in.
        assert_eq!(text.lines().count(), 6, "{text:?}");
    }

    #[test]
    fn the_other_answers_say_what_was_done() {
        assert!(render(&Request::Check, &json!({ "asking": 2 })).starts_with("asking 2 provider"));
        assert!(
            render(&Request::Allow { minutes: None }, &json!({ "minutes": 15 }))
                .starts_with("for 15 minutes")
        );
        let installing = json!({ "installing": {
            "version": 1_002_005, "version_string": "1.2.4",
            "provider": { "fabric_index": 2, "node": 77, "endpoint": 0 },
        }});
        let install = Request::Install {
            version: String::from("1.2.4"),
        };
        assert!(
            render(&install, &installing)
                .starts_with("installing 1.2.4 (number 1002005) from node 77 of the fabric")
        );
        for (answer, text) in [
            (
                json!({ "cancelled": null, "window_closed": false }),
                "nothing was under way\n",
            ),
            (
                json!({ "cancelled": null, "window_closed": true }),
                "the window is closed\n",
            ),
            (
                json!({ "cancelled": "downloading", "window_closed": false }),
                "cancelled (downloading)\n",
            ),
            (
                json!({ "cancelled": "applying", "window_closed": true }),
                "cancelled (applying)\nthe window is closed\n",
            ),
        ] {
            assert_eq!(render(&Request::Cancel, &answer), text);
        }
    }
}
