//! The two files in the state directory through which `matter-rs fabrics` and the running
//! service talk to each other (Unix). They work like the ones of `matter-rs commissioning`
//! (see `commissioning::files`), next to the same PID file, and in both modes of the service.
//!
//! | File | Written by | Content |
//! |---|---|---|
//! | `fabrics.request` | the command, before `SIGURG` | one JSON object: a token, when it was written, what is asked for |
//! | `fabrics.result` | the service, after the signal | one JSON object: the token of the request, and the answer or the refusal |
//!
//! The service removes the request when it reads it, and the command the result; what is left
//! by a command that died is removed at the service's next start or stop. A signal without a
//! request does nothing. Neither file ever holds a key or a code.

use std::fs;
use std::io;
use std::path::Path;

use matter_rs_bridge::Bridge;
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::{
    Confirmation, Entry, NodeFabrics, Refusal, RefusalKind, Route, parse_fabric_id, vendor_name,
};
use crate::commissioning::files::{REQUEST_MAX_AGE, Token, remove, unix_seconds, write_with_mode};

/// The file with what the command asks for.
pub(crate) const REQUEST_FILE: &str = "fabrics.request";
/// The file with the answer.
pub(crate) const RESULT_FILE: &str = "fabrics.result";

/// What the command asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    /// The fabrics of the node.
    List,
    /// Take the node out of a fabric.
    Remove {
        fabric_index: u8,
        confirmation: Option<Confirmation>,
    },
}

/// An entry as JSON, the same shape the management API has.
pub(crate) fn entry_json(entry: &Entry) -> Value {
    json!({
        "fabric_index": entry.fabric_index,
        "vendor_id": entry.vendor_id,
        "vendor_name": vendor_name(entry.vendor_id),
        "fabric_id": format!("{:016X}", entry.fabric_id),
        "label": entry.label,
        "ours": entry.ours,
    })
}

fn request_json(request: Request, token: &Token, written: u64) -> Value {
    let mut value = json!({ "token": token.as_str(), "written": written });
    match request {
        Request::List => value["op"] = json!("list"),
        Request::Remove {
            fabric_index,
            confirmation,
        } => {
            value["op"] = json!("remove");
            value["fabric_index"] = json!(fabric_index);
            if let Some(confirmation) = confirmation {
                value["vendor_id"] = json!(confirmation.vendor_id);
                value["fabric_id"] = json!(format!("{:016X}", confirmation.fabric_id));
            }
        }
    }
    value
}

/// Writes the request file.
pub(crate) fn write_request(state_dir: &Path, request: Request, token: &Token) -> io::Result<()> {
    write_with_mode(
        &state_dir.join(REQUEST_FILE),
        &format!("{}\n", request_json(request, token, unix_seconds())),
        0o644,
    )
}

/// The token a request or a result carries.
fn token_of(value: &Value) -> Option<Token> {
    value["token"].as_str().and_then(Token::parse)
}

fn read(path: &Path) -> io::Result<Option<Value>> {
    match fs::read(path) {
        // Anything that is no JSON is no request and no result.
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).unwrap_or(Value::Null))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Removes the request file if it is still the one with `token`; whether it was.
pub(crate) fn remove_request(state_dir: &Path, token: &Token) -> bool {
    let path = state_dir.join(REQUEST_FILE);
    let own = matches!(read(&path), Ok(Some(value)) if token_of(&value).as_ref() == Some(token));
    own && fs::remove_file(&path).is_ok()
}

/// Reads what `value` asks for at the time `now` (seconds since the Unix epoch).
fn parse_request(value: &Value, now: u64) -> Option<(Token, Request)> {
    let token = token_of(value)?;
    let written = value["written"].as_u64()?;
    if now.abs_diff(written) > REQUEST_MAX_AGE.as_secs() {
        return None;
    }
    let request = match value["op"].as_str()? {
        "list" => Request::List,
        "remove" => {
            let vendor_id = match &value["vendor_id"] {
                Value::Null => None,
                given => Some(u16::try_from(given.as_u64()?).ok()?),
            };
            let fabric_id = match &value["fabric_id"] {
                Value::Null => None,
                given => Some(parse_fabric_id(given.as_str()?)?),
            };
            Request::Remove {
                fabric_index: u8::try_from(value["fabric_index"].as_u64()?).ok()?,
                confirmation: vendor_id
                    .zip(fabric_id)
                    .map(|(vendor_id, fabric_id)| Confirmation {
                        vendor_id,
                        fabric_id,
                    }),
            }
        }
        _ => return None,
    };
    Some((token, request))
}

/// Reads and removes the request file; `None` when there is none, or none that can be served:
/// one that is no request, or that is older than [`REQUEST_MAX_AGE`].
fn take_request(state_dir: &Path, now: u64) -> Option<(Token, Request)> {
    let path = state_dir.join(REQUEST_FILE);
    let value = match read(&path) {
        Ok(None) => {
            debug!("SIGURG without a request about the fabrics of the node");
            return None;
        }
        Ok(Some(value)) => value,
        Err(error) => {
            warn!(%error, "the request file {REQUEST_FILE} cannot be read");
            return None;
        }
    };
    // First of all: a request that cannot be removed would be served again by the next signal.
    if let Err(error) = remove(&path) {
        warn!(%error, "the request file {REQUEST_FILE} cannot be removed; it is not served");
        return None;
    }
    let request = parse_request(&value, now);
    if request.is_none() {
        warn!("the request file {REQUEST_FILE} is outdated or not a request and was ignored");
    }
    request
}

fn result_json(token: &Token, result: &Result<Value, Refusal>) -> Value {
    match result {
        Ok(answer) => json!({ "token": token.as_str(), "ok": answer }),
        Err(refusal) => json!({
            "token": token.as_str(),
            "error": { "code": refusal.kind.code(), "message": refusal.message },
        }),
    }
}

/// Reads the result for the request with `token` and removes it; `None` while there is none.
pub(crate) fn take_result(state_dir: &Path, token: &Token) -> Option<Result<Value, Refusal>> {
    let path = state_dir.join(RESULT_FILE);
    let mut value = read(&path).ok()??;
    if token_of(&value).as_ref() != Some(token) {
        return None;
    }
    let result = if value["ok"].is_object() {
        Ok(value["ok"].take())
    } else {
        let error = &value["error"];
        Err(Refusal::new(
            error["code"]
                .as_str()
                .and_then(RefusalKind::from_code)
                .unwrap_or(RefusalKind::Unavailable),
            error["message"]
                .as_str()
                .unwrap_or("the service gave no reason"),
        ))
    };
    let _ = remove(&path);
    Some(result)
}

/// Serves the request `SIGURG` announced: reads it, carries it out on the node behind
/// `bridge`, and writes the answer.
pub(crate) async fn on_signal(fabrics: &NodeFabrics, bridge: &Bridge, state_dir: &Path) {
    let Some((token, request)) = take_request(state_dir, unix_seconds()) else {
        return;
    };
    let result = match request {
        Request::List => fabrics.list(bridge).await.map(|entries| {
            let entries: Vec<Value> = entries.iter().map(entry_json).collect();
            json!({ "fabrics": entries })
        }),
        Request::Remove {
            fabric_index,
            confirmation,
        } => fabrics
            .remove(bridge, fabric_index, confirmation, Route::Cli)
            .await
            .map(|removed| json!({ "removed": entry_json(&removed) })),
    };
    // Only for the user of the service and root: the ecosystems of a home are nobody else's
    // business.
    if let Err(error) = write_with_mode(
        &state_dir.join(RESULT_FILE),
        &format!("{}\n", result_json(&token, &result)),
        0o600,
    ) {
        warn!(%error, "the answer to `matter-rs fabrics` cannot be written");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        Confirmation, REQUEST_FILE, REQUEST_MAX_AGE, RESULT_FILE, Refusal, RefusalKind, Request,
        Token, parse_request, remove_request, request_json, result_json, take_request, take_result,
        unix_seconds, write_request,
    };
    use crate::fabrics::tests::Scratch;

    const REMOVE: Request = Request::Remove {
        fabric_index: 2,
        confirmation: Some(Confirmation {
            vendor_id: 0x6006,
            fabric_id: u64::MAX,
        }),
    };

    #[test]
    fn a_request_is_read_back_as_it_was_written_and_only_once() {
        let directory = Scratch::new("request");
        for request in [
            Request::List,
            REMOVE,
            Request::Remove {
                fabric_index: 254,
                confirmation: None,
            },
        ] {
            let token = Token::new();
            write_request(directory.path(), request, &token).unwrap();
            assert_eq!(
                take_request(directory.path(), unix_seconds()),
                Some((token, request))
            );
            assert_eq!(take_request(directory.path(), unix_seconds()), None);
        }
    }

    /// A removal whose command is long gone must not be carried out by a later signal.
    #[test]
    fn an_old_request_is_dropped() {
        let directory = Scratch::new("old");
        write_request(directory.path(), REMOVE, &Token::new()).unwrap();
        let later = unix_seconds() + REQUEST_MAX_AGE.as_secs() + 2;
        assert_eq!(take_request(directory.path(), later), None);
        assert!(!directory.path().join(REQUEST_FILE).exists());
    }

    #[test]
    fn what_is_no_request_is_dropped() {
        let directory = Scratch::new("garbage");
        for text in [&b""[..], b"{", b"[]", b"\xff\xfe", b"{\"op\":\"list\"}"] {
            std::fs::write(directory.path().join(REQUEST_FILE), text).unwrap();
            assert_eq!(take_request(directory.path(), unix_seconds()), None);
            assert!(!directory.path().join(REQUEST_FILE).exists());
        }
        let good = request_json(REMOVE, &Token::new(), 100);
        assert!(parse_request(&good, 100).is_some());
        for (member, value) in [
            ("token", json!("-")),
            ("token", json!(7)),
            ("written", json!("100")),
            ("op", json!("reset")),
            ("fabric_index", json!(256)),
            ("fabric_index", json!(null)),
            ("vendor_id", json!(65_536)),
            ("vendor_id", json!("24582")),
            ("fabric_id", json!("+1")),
            ("fabric_id", json!("")),
            ("fabric_id", json!(1)),
        ] {
            let mut bad = good.clone();
            bad[member] = value;
            assert_eq!(parse_request(&bad, 100), None, "{bad}");
        }
    }

    #[test]
    fn only_the_result_of_its_own_request_is_taken() {
        let directory = Scratch::new("result");
        let (own, other) = (Token::new(), Token::new());
        let path = directory.path().join(RESULT_FILE);
        assert_eq!(take_result(directory.path(), &own), None);

        let answer = Ok(json!({ "fabrics": [] }));
        std::fs::write(&path, result_json(&other, &answer).to_string()).unwrap();
        assert_eq!(take_result(directory.path(), &own), None);
        assert!(path.exists(), "the answer to another command stays");
        assert_eq!(take_result(directory.path(), &other), Some(answer));
        assert!(!path.exists(), "an answer is removed when it is read");

        for kind in [
            RefusalKind::NotConfirmed,
            RefusalKind::Unknown,
            RefusalKind::Changed,
            RefusalKind::Own,
            RefusalKind::Unavailable,
        ] {
            let refusal = Err(Refusal::new(kind, "a reason"));
            std::fs::write(&path, result_json(&own, &refusal).to_string()).unwrap();
            assert_eq!(take_result(directory.path(), &own), Some(refusal));
        }
    }

    #[test]
    fn a_command_takes_back_only_its_own_request() {
        let directory = Scratch::new("take-back");
        let token = Token::new();
        write_request(directory.path(), Request::List, &token).unwrap();
        assert!(!remove_request(directory.path(), &Token::new()));
        assert!(remove_request(directory.path(), &token));
        assert!(!remove_request(directory.path(), &token));
    }
}
