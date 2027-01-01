//! The two files in the state directory through which `matter-rs self-update` and the
//! running service talk to each other (Unix). They work like the ones of `matter-rs fabrics`
//! (see `fabrics::files`), next to the same PID file and with the same signal, in both modes
//! of the service.
//!
//! | File | Written by | Content |
//! |---|---|---|
//! | `self-update.request` | the command, before `SIGURG` | one JSON object: a token, when it was written, what is asked for |
//! | `self-update.result` | the service, after the signal | one JSON object: the token of the request, and the answer or the refusal |
//!
//! The service removes the request when it reads it, and the command the result. A signal
//! without a request does nothing. Whoever can write into the state directory is the user of
//! the service or root: that is who confirms an update here. Neither file ever holds a key or
//! a token of an update.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};
use tracing::warn;

use super::{Refusal, RefusalKind, Request, SelfUpdates};
use crate::commissioning::files::{REQUEST_MAX_AGE, Token, remove, unix_seconds, write_with_mode};

/// The file with what the command asks for.
pub(crate) const REQUEST_FILE: &str = "self-update.request";
/// The file with the answer.
pub(crate) const RESULT_FILE: &str = "self-update.result";

/// The longest request or result that is read.
const MAX_LEN: u64 = 64 * 1024;

/// The longest version a request names.
const MAX_VERSION_LEN: usize = 64;

fn request_json(request: &Request, token: &Token, written: u64) -> Value {
    let mut value = json!({ "token": token.as_str(), "written": written });
    match request {
        Request::Status => value["op"] = json!("status"),
        Request::Check => value["op"] = json!("check"),
        Request::Cancel => value["op"] = json!("cancel"),
        Request::Allow { minutes } => {
            value["op"] = json!("allow");
            value["minutes"] = json!(minutes);
        }
        Request::Install { version } => {
            value["op"] = json!("install");
            value["version"] = json!(version);
        }
    }
    value
}

/// Writes the request file.
pub(crate) fn write_request(state_dir: &Path, request: &Request, token: &Token) -> io::Result<()> {
    write_with_mode(
        &state_dir.join(REQUEST_FILE),
        &format!("{}\n", request_json(request, token, unix_seconds())),
        0o644,
    )
}

fn token_of(value: &Value) -> Option<Token> {
    value["token"].as_str().and_then(Token::parse)
}

fn read(path: &Path) -> io::Result<Option<Value>> {
    // Anything that is no JSON is no request and no result.
    Ok(super::helper::read_limited(path, MAX_LEN)?
        .map(|bytes| serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

/// Removes the request file if it is still the one with `token`; whether it was.
pub(crate) fn remove_request(state_dir: &Path, token: &Token) -> bool {
    let path = state_dir.join(REQUEST_FILE);
    let own = matches!(read(&path), Ok(Some(value)) if token_of(&value).as_ref() == Some(token));
    own && fs::remove_file(&path).is_ok()
}

/// Reads what `value` asks for at the time `now` (seconds since the Unix epoch).
pub(crate) fn parse_request(value: &Value, now: u64) -> Option<(Token, Request)> {
    let token = token_of(value)?;
    let written = value["written"].as_u64()?;
    if now.abs_diff(written) > REQUEST_MAX_AGE.as_secs() {
        return None;
    }
    let request = match value["op"].as_str()? {
        "status" => Request::Status,
        "check" => Request::Check,
        "cancel" => Request::Cancel,
        "allow" => Request::Allow {
            minutes: match &value["minutes"] {
                Value::Null => None,
                given => Some(u32::try_from(given.as_u64()?).ok()?),
            },
        },
        "install" => {
            let version = value["version"].as_str()?;
            if version.is_empty() || version.len() > MAX_VERSION_LEN {
                return None;
            }
            Request::Install {
                version: version.to_owned(),
            }
        }
        _ => return None,
    };
    Some((token, request))
}

/// Reads and removes the request file; `None` when there is none, or none that can be
/// served: one that is no request, or that is older than [`REQUEST_MAX_AGE`].
fn take_request(state_dir: &Path, now: u64) -> Option<(Token, Request)> {
    let path = state_dir.join(REQUEST_FILE);
    let value = match read(&path) {
        // The signal is the one of `matter-rs fabrics` as well.
        Ok(None) => return None,
        Ok(Some(value)) => value,
        Err(error) => {
            warn!(%error, "the request file {REQUEST_FILE} cannot be read");
            Value::Null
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

/// Serves the request `SIGURG` announced, if there is one: reads it, puts it to the updates
/// of the service, and writes the answer.
pub(crate) async fn on_signal(updates: &SelfUpdates, state_dir: &Path) {
    let Some((token, request)) = take_request(state_dir, unix_seconds()) else {
        return;
    };
    let result = updates.call(request).await;
    // Only for the user of the service and root: which ecosystem offers what is nobody
    // else's business.
    if let Err(error) = write_with_mode(
        &state_dir.join(RESULT_FILE),
        &format!("{}\n", result_json(&token, &result)),
        0o600,
    ) {
        warn!(%error, "the answer to `matter-rs self-update` cannot be written");
    }
}

// On Linux only, like the update helper these files are for.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use serde_json::json;

    use super::{
        REQUEST_FILE, REQUEST_MAX_AGE, RESULT_FILE, Refusal, RefusalKind, Request, Token,
        parse_request, remove_request, request_json, result_json, take_request, take_result,
        unix_seconds, write_request,
    };
    use crate::self_update::tests::Scratch;

    fn every_request() -> Vec<Request> {
        vec![
            Request::Status,
            Request::Check,
            Request::Cancel,
            Request::Allow { minutes: None },
            Request::Allow { minutes: Some(90) },
            Request::Install {
                version: String::from("1.2.4"),
            },
        ]
    }

    #[test]
    fn a_request_is_read_back_as_it_was_written_and_only_once() {
        let directory = Scratch::new("request");
        for request in every_request() {
            let token = Token::new();
            write_request(directory.path(), &request, &token).unwrap();
            assert_eq!(
                take_request(directory.path(), unix_seconds()),
                Some((token, request))
            );
            assert_eq!(take_request(directory.path(), unix_seconds()), None);
        }
    }

    /// A confirmation whose command is long gone must not be carried out by a later signal.
    #[test]
    fn an_old_request_is_dropped() {
        let directory = Scratch::new("request-old");
        let install = Request::Install {
            version: String::from("1.2.4"),
        };
        write_request(directory.path(), &install, &Token::new()).unwrap();
        let later = unix_seconds() + REQUEST_MAX_AGE.as_secs() + 2;
        assert_eq!(take_request(directory.path(), later), None);
        assert!(!directory.path().join(REQUEST_FILE).exists());
    }

    #[test]
    fn what_is_no_request_is_dropped() {
        let directory = Scratch::new("request-garbage");
        for text in [&b""[..], b"{", b"[]", b"\xff\xfe", b"{\"op\":\"status\"}"] {
            std::fs::write(directory.path().join(REQUEST_FILE), text).unwrap();
            assert_eq!(take_request(directory.path(), unix_seconds()), None);
            assert!(!directory.path().join(REQUEST_FILE).exists());
        }
        // A request that is far too long is not read, and removed all the same.
        std::fs::write(directory.path().join(REQUEST_FILE), vec![b' '; 100_000]).unwrap();
        assert_eq!(take_request(directory.path(), unix_seconds()), None);
        assert!(!directory.path().join(REQUEST_FILE).exists());

        let install = Request::Install {
            version: String::from("1.2.4"),
        };
        let good = request_json(&install, &Token::new(), 100);
        assert!(parse_request(&good, 100).is_some());
        for (member, value) in [
            ("token", json!("-")),
            ("token", json!(7)),
            ("written", json!("100")),
            ("op", json!("reset")),
            ("op", json!(null)),
            ("version", json!("")),
            ("version", json!(1_002_004)),
            ("version", json!("x".repeat(65))),
            ("version", json!(null)),
        ] {
            let mut bad = good.clone();
            bad[member] = value;
            assert_eq!(parse_request(&bad, 100), None, "{bad}");
        }
        let allow = request_json(&Request::Allow { minutes: Some(5) }, &Token::new(), 100);
        for value in [
            json!("5"),
            json!(-1),
            json!(u64::from(u32::MAX) + 1),
            json!(1.5),
        ] {
            let mut bad = allow.clone();
            bad["minutes"] = value;
            assert_eq!(parse_request(&bad, 100), None, "{bad}");
        }
    }

    #[test]
    fn only_the_result_of_its_own_request_is_taken() {
        let directory = Scratch::new("result");
        let (own, other) = (Token::new(), Token::new());
        let path = directory.path().join(RESULT_FILE);
        assert_eq!(take_result(directory.path(), &own), None);

        let answer = Ok(json!({ "state": "idle" }));
        std::fs::write(&path, result_json(&other, &answer).to_string()).unwrap();
        assert_eq!(take_result(directory.path(), &own), None);
        assert!(path.exists(), "the answer to another command stays");
        assert_eq!(take_result(directory.path(), &other), Some(answer));
        assert!(!path.exists(), "an answer is removed when it is read");

        for kind in RefusalKind::ALL {
            let refusal = Err(Refusal::new(kind, "a reason"));
            std::fs::write(&path, result_json(&own, &refusal).to_string()).unwrap();
            assert_eq!(take_result(directory.path(), &own), Some(refusal));
        }
    }

    #[test]
    fn a_command_takes_back_only_its_own_request() {
        let directory = Scratch::new("request-take-back");
        let token = Token::new();
        write_request(directory.path(), &Request::Check, &token).unwrap();
        assert!(!remove_request(directory.path(), &Token::new()));
        assert!(remove_request(directory.path(), &token));
        assert!(!remove_request(directory.path(), &token));
    }
}
