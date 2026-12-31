//! `matter-rs fabrics list|remove`: shows the ecosystems the bridge of the running service is
//! paired with, and takes it out of one (Unix).
//!
//! The command finds the service like `matter-rs commissioning` does, through the PID file in
//! the state directory, and asks it through the files of [`super::files`].

use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::Signal;
use serde_json::{Value, json};

use super::files::{self, Request};
use super::{Confirmation, Refusal, RefusalKind, parse_fabric_id};
use crate::commissioning::cli::{configured_state_dir, find_service};
use crate::commissioning::files::Token;
use crate::terminal::{is_yes, json_line, label, lines, shown, table, text};
use crate::{EXIT_FAILURE, fail};

/// How long the command waits for the service's answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How often it looks for the answer.
const POLL: Duration = Duration::from_millis(25);

/// What the command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Show the fabrics.
    List,
    /// Take the bridge out of one.
    Remove {
        fabric_index: u8,
        vendor_id: Option<u16>,
        fabric_id: Option<u64>,
        /// Without asking.
        yes: bool,
    },
}

/// Why the command ends without an answer.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The service or this command refused, by a stable code.
    Refused(Refusal),
    /// The service was not reached or did not answer.
    Local(String),
}

/// Runs the command; the exit code is 0 when the service did what was asked and 1 otherwise.
pub(crate) fn run(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    action: Action,
) -> ExitCode {
    let result = state_dir
        .map_or_else(|| configured_state_dir(config), Ok)
        .map_err(Failure::Local)
        .and_then(|state_dir| {
            carry_out(
                action,
                |request| ask(&state_dir, request, ANSWER_TIMEOUT),
                confirmed,
            )
        });
    match result {
        Ok(answer) => {
            if json {
                println!("{}", json_line(&answer));
            } else {
                print!("{}", lines(&render(&answer)));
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

/// Carries out `action`: `ask` puts a request to the service, `confirmed` a question to the
/// person at the terminal.
fn carry_out(
    action: Action,
    ask: impl Fn(Request) -> Result<Value, Failure>,
    confirmed: impl FnOnce(&str) -> Result<bool, Failure>,
) -> Result<Value, Failure> {
    let Action::Remove {
        fabric_index,
        vendor_id,
        fabric_id,
        yes,
    } = action
    else {
        return ask(Request::List);
    };
    // The list as it is now: the removal names the entry as it is shown here, and the service
    // refuses when the index stands for another one by then.
    let listed = ask(Request::List)?;
    let (confirmation, question) =
        removal(&listed, fabric_index, vendor_id, fabric_id).map_err(Failure::Refused)?;
    if !yes && !confirmed(&question)? {
        return Err(Failure::Local(String::from("nothing was removed")));
    }
    ask(Request::Remove {
        fabric_index,
        confirmation: Some(confirmation),
    })
}

/// The confirmation of a removal and the question before it, from the list the service gave.
///
/// The vendor id and the fabric id are the ones of the command line or, without them, the ones
/// of the entry.
fn removal(
    listed: &Value,
    fabric_index: u8,
    vendor_id: Option<u16>,
    fabric_id: Option<u64>,
) -> Result<(Confirmation, String), Refusal> {
    let entries = listed["fabrics"].as_array().map_or(&[][..], Vec::as_slice);
    let own = |entry: &Value| entry["ours"] == true;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry["fabric_index"].as_u64() == Some(u64::from(fabric_index)))
    else {
        let names_own = fabric_id.is_some_and(|id| {
            entries.iter().any(|entry| {
                own(entry) && entry["fabric_id"].as_str().and_then(parse_fabric_id) == Some(id)
            })
        });
        return Err(if names_own {
            Refusal::own()
        } else {
            Refusal::new(
                RefusalKind::Unknown,
                format!(
                    "the bridge is in no fabric with index {fabric_index}; `matter-rs fabrics \
                     list` shows the ones it is in"
                ),
            )
        });
    };
    if own(entry) {
        return Err(Refusal::own());
    }
    let listed_vendor = entry["vendor_id"]
        .as_u64()
        .and_then(|vendor| u16::try_from(vendor).ok());
    let listed_fabric = entry["fabric_id"].as_str().and_then(parse_fabric_id);
    let (Some(vendor_id), Some(fabric_id)) =
        (vendor_id.or(listed_vendor), fabric_id.or(listed_fabric))
    else {
        return Err(Refusal::new(
            RefusalKind::NotConfirmed,
            format!(
                "the service does not name the vendor id and the fabric id of the fabric with \
                 index {fabric_index}, so the removal cannot be confirmed"
            ),
        ));
    };
    let mut question = format!(
        "Take the bridge out of the fabric with index {fabric_index} (vendor {}, fabric \
         {fabric_id:016X}, label {})?\n\
         The ecosystem is not told: it may go on showing the devices as unreachable until the \
         bridge is removed there as well.\n",
        vendor(entry),
        label(&entry["label"]),
    );
    if entries.iter().filter(|entry| !own(entry)).count() == 1 {
        question.push_str(
            "It is the last ecosystem: the bridge is not commissioned any more afterwards and \
             opens its commissioning window by itself.\n",
        );
    }
    question.push_str("Remove it? [y/N] ");
    Ok((
        Confirmation {
            vendor_id,
            fabric_id,
        },
        question,
    ))
}

/// The vendor of an entry: its id, and the name where it is known.
fn vendor(entry: &Value) -> String {
    match entry["vendor_name"].as_str() {
        Some(name) => format!("{} ({})", text(&entry["vendor_id"]), shown(name)),
        None => text(&entry["vendor_id"]),
    }
}

/// An answer of the service for people.
fn render(answer: &Value) -> String {
    let removed = &answer["removed"];
    if removed.is_object() {
        return format!(
            "the bridge was taken out of the fabric with index {} (vendor {}, fabric {})\n\
             remove the bridge in the ecosystem's app as well, which was not told\n",
            text(&removed["fabric_index"]),
            vendor(removed),
            text(&removed["fabric_id"]),
        );
    }
    let entries = answer["fabrics"].as_array().map_or(&[][..], Vec::as_slice);
    if entries.is_empty() {
        return String::from("the bridge is paired with no ecosystem\n");
    }
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            vec![
                text(&entry["fabric_index"]),
                vendor(entry),
                text(&entry["fabric_id"]),
                String::from(match entry["ours"].as_bool() {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "unknown",
                }),
                label(&entry["label"]),
            ]
        })
        .collect();
    table(&["INDEX", "VENDOR", "FABRIC", "OURS", "LABEL"], &rows)
}

/// Asks the person at the terminal; without a terminal nobody can be asked.
fn confirmed(question: &str) -> Result<bool, Failure> {
    if !io::stdin().is_terminal() {
        return Err(Failure::Refused(Refusal::new(
            RefusalKind::NotConfirmed,
            "the removal needs a confirmation and standard input is no terminal: give --yes to \
             remove without being asked",
        )));
    }
    eprint!("{}", lines(question));
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| Failure::Local(format!("cannot read the terminal: {error}")))?;
    Ok(is_yes(&line))
}

/// Puts `request` to the service whose PID file is in `state_dir` and waits up to `timeout`
/// for the answer.
fn ask(state_dir: &Path, request: Request, timeout: Duration) -> Result<Value, Failure> {
    let service = find_service(state_dir).map_err(Failure::Local)?;
    let token = Token::new();
    files::write_request(state_dir, request, &token).map_err(|error| {
        Failure::Local(format!(
            "cannot write {} in {}: {error}; run the command as root or as the user of the \
             service",
            files::REQUEST_FILE,
            state_dir.display()
        ))
    })?;
    // Nothing happens by default on this signal, so a service that does not know it stays
    // unharmed.
    if let Err(error) = service.signal(Signal::URG) {
        files::remove_request(state_dir, &token);
        return Err(Failure::Local(format!(
            "cannot send SIGURG to the service (process {}): {error}; run the command as root \
             or as the user of the service",
            service.pid
        )));
    }
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = files::take_result(state_dir, &token) {
            return result.map_err(Failure::Refused);
        }
        if Instant::now() >= deadline {
            // Taken back, so that it cannot be carried out later. A request that is still
            // there was not begun; one that is gone may have been.
            let begun = !files::remove_request(state_dir, &token);
            let outcome = match (request, begun) {
                (Request::Remove { .. }, true) => {
                    "; whether the bridge was removed from the fabric is not known, `matter-rs \
                     fabrics list` shows it"
                }
                (Request::Remove { .. }, false) => "; nothing was removed",
                (Request::List, _) => "",
            };
            return Err(Failure::Local(format!(
                "the service (process {}) did not answer within {} seconds{outcome}. Its log \
                 says what happened; a service of an older version does not know this command",
                service.pid,
                timeout.as_secs()
            )));
        }
        thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::{Value, json};

    use super::{Action, Confirmation, Failure, RefusalKind, Request, carry_out, removal, render};
    use crate::fabrics::Entry;
    use crate::fabrics::files::entry_json;

    fn entry(index: Value, vendor: u16, name: Value, fabric: u64, ours: Value) -> Value {
        json!({
            "fabric_index": index, "vendor_id": vendor, "vendor_name": name,
            "fabric_id": format!("{fabric:016X}"), "label": "", "ours": ours,
        })
    }

    /// Two ecosystems and the controller's own fabric.
    fn listed() -> Value {
        let mut other = entry(json!(3), 0xFFF1, json!(null), 0xB, json!(false));
        other["label"] = json!("Flat\u{1b}[2J");
        json!({ "fabrics": [
            entry(json!(1), 0x6006, json!("Google"), 0x11AA, json!(false)),
            other,
            entry(json!(null), 0xFFF1, json!(null), 0xC0, json!(true)),
        ]})
    }

    fn remove(fabric_index: u8, yes: bool) -> Action {
        Action::Remove {
            fabric_index,
            vendor_id: None,
            fabric_id: None,
            yes,
        }
    }

    /// Runs `action` against a service that lists [`listed`] and removes whatever it is told
    /// to; the outcome and the requests it got.
    fn run(action: Action, answer: bool) -> (Result<Value, Failure>, Vec<Request>) {
        let requests = RefCell::new(Vec::new());
        let result = carry_out(
            action,
            |request| {
                requests.borrow_mut().push(request);
                Ok(match request {
                    Request::List => listed(),
                    Request::Remove { .. } => json!({ "removed": listed()["fabrics"][0] }),
                })
            },
            |_| Ok(answer),
        );
        (result, requests.into_inner())
    }

    #[test]
    fn the_list_is_a_table_that_names_the_known_ecosystems_only() {
        assert_eq!(
            render(&listed()),
            "INDEX  VENDOR          FABRIC            OURS  LABEL\n\
             1      24582 (Google)  00000000000011AA  no    -\n\
             3      65521           000000000000000B  no    Flat\\u{1b}[2J\n\
             -      65521           00000000000000C0  yes   -\n"
        );
        assert_eq!(
            render(&json!({ "fabrics": [] })),
            "the bridge is paired with no ecosystem\n"
        );
        let unknown = json!({ "fabrics": [entry(json!(1), 1, json!(null), 1, json!(null))] });
        assert!(render(&unknown).contains("unknown"));
    }

    /// The names of the service's own list, through the value the API has and into the table:
    /// none of them brings brackets of its own.
    #[test]
    fn a_name_stands_once_in_brackets_beside_the_vendor_id() {
        let entries: Vec<Value> = [(1, 0x134B), (2, 0x1384)]
            .map(|(index, vendor_id)| {
                entry_json(&Entry {
                    fabric_index: Some(index),
                    vendor_id,
                    fabric_id: 1,
                    label: String::new(),
                    ours: Some(false),
                })
            })
            .into();
        assert_eq!(entries[0]["vendor_name"], "Home Assistant");
        assert_eq!(entries[1]["vendor_name"], "Apple Keychain");
        let table = render(&json!({ "fabrics": entries }));
        assert!(table.contains(" 4939 (Home Assistant) "), "{table}");
        assert!(table.contains(" 4996 (Apple Keychain) "), "{table}");
    }

    #[test]
    fn a_removal_is_confirmed_with_the_ids_of_the_entry_after_a_yes() {
        let removal = Request::Remove {
            fabric_index: 1,
            confirmation: Some(Confirmation {
                vendor_id: 0x6006,
                fabric_id: 0x11AA,
            }),
        };
        let (result, requests) = run(remove(1, false), true);
        assert!(render(&result.unwrap()).starts_with(
            "the bridge was taken out of the fabric with index 1 (vendor 24582 (Google), \
             fabric 00000000000011AA)\n"
        ));
        assert_eq!(requests, [Request::List, removal]);

        let (result, requests) = run(remove(1, false), false);
        assert_eq!(
            result,
            Err(Failure::Local(String::from("nothing was removed")))
        );
        assert_eq!(requests, [Request::List]);

        // --yes: nobody is asked.
        let (result, requests) = run(remove(1, true), false);
        assert!(result.is_ok());
        assert_eq!(requests, [Request::List, removal]);
    }

    #[test]
    fn the_question_says_what_the_removal_means() {
        let (_, question) = removal(&listed(), 3, None, None).unwrap();
        assert!(question.contains("index 3 (vendor 65521, fabric 000000000000000B"));
        assert!(question.contains("label Flat\\u{1b}[2J"), "{question}");
        assert!(question.contains("The ecosystem is not told"));
        assert!(!question.contains("last ecosystem"), "{question}");

        // The controller's own fabric is no ecosystem.
        let mut one = listed();
        one["fabrics"].as_array_mut().unwrap().remove(1);
        let (_, question) = removal(&one, 1, None, None).unwrap();
        assert!(question.contains("last ecosystem"), "{question}");
        assert!(question.contains("opens its commissioning window by itself"));
    }

    #[test]
    fn what_cannot_be_removed_is_refused_before_anybody_is_asked() {
        let kind = |index, vendor, fabric| {
            removal(&listed(), index, vendor, fabric).map_err(|refusal| refusal.kind)
        };
        assert_eq!(kind(9, None, None), Err(RefusalKind::Unknown));
        // The own fabric has no index; whoever names it by its fabric id is told what it is.
        assert_eq!(kind(2, None, Some(0xC0)), Err(RefusalKind::Own));
        let mut with_index = listed();
        with_index["fabrics"][2]["fabric_index"] = json!(2);
        let refusal = removal(&with_index, 2, None, None).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Own);
        // Ids of the command line go to the service, which compares them.
        assert_eq!(
            kind(1, Some(5), Some(6)).unwrap().0,
            Confirmation {
                vendor_id: 5,
                fabric_id: 6
            }
        );
        let mut unnamed = listed();
        unnamed["fabrics"][0]["fabric_id"] = json!(null);
        assert_eq!(
            removal(&unnamed, 1, None, None).unwrap_err().kind,
            RefusalKind::NotConfirmed
        );
    }
}
