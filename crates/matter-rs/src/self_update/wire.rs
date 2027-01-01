//! What goes between the command line and the running service about an update of the
//! service: the requests, the refusals, and how both are written into and read from the two
//! files in the state directory (see `request`). The files are external input: whatever is in
//! them is read without a panic, and what is no request or no result is none.
//!
//! This file depends on nothing of the service, so that its readers can be fuzzed as they are.

use serde_json::{Value, json};

/// What is asked of the updates of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    /// What is going on.
    Status,
    /// Ask the default providers now.
    Check,
    /// Open the window in which an offer is installed, for this many minutes.
    Allow {
        /// The minutes; the default without them.
        minutes: Option<u32>,
    },
    /// Install the offer that is shown, which has this version.
    Install {
        /// The version, as its number or as its text.
        version: String,
    },
    /// End what is going on and close the window.
    Cancel,
}

/// Why a request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalKind {
    /// The node takes no updates of the service.
    Off,
    /// An update is under way.
    InProgress,
    /// No ecosystem has named a provider.
    NoProvider,
    /// There is no such offer.
    UnknownOffer,
    /// The confirmation is the administrator's, not given here.
    NotLocal,
    /// The helper has the image.
    TooLate,
    /// The request is none.
    Invalid,
    /// The service cannot answer right now.
    Unavailable,
}

#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the codes are read back by the command line, which only Unix has"
    )
)]
impl RefusalKind {
    pub(crate) const ALL: [Self; 8] = [
        Self::Off,
        Self::InProgress,
        Self::NoProvider,
        Self::UnknownOffer,
        Self::NotLocal,
        Self::TooLate,
        Self::Invalid,
        Self::Unavailable,
    ];

    /// The stable code of the refusal.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Off => "self_update_off",
            Self::InProgress => "update_in_progress",
            Self::NoProvider => "no_provider",
            Self::UnknownOffer => "unknown_offer",
            Self::NotLocal => "confirmation_not_local",
            Self::TooLate => "too_late",
            Self::Invalid => "invalid_request",
            Self::Unavailable => "self_update_unavailable",
        }
    }

    /// The refusal with this code.
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }
}

/// A request that was refused: nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// The kind, with its stable code.
    pub(crate) kind: RefusalKind,
    /// The reason, for people.
    pub(crate) message: String,
}

impl Refusal {
    pub(crate) fn new(kind: RefusalKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// The longest version a request names.
pub(crate) const MAX_VERSION_LEN: usize = 64;

/// The request file's content: `request`, asked under `token` at the time `written`.
pub(crate) fn request_json(request: &Request, token: &str, written: u64) -> Value {
    let mut value = json!({ "token": token, "written": written });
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

/// The token a request or a result names, as it is written.
pub(crate) fn token_text(value: &Value) -> Option<&str> {
    value["token"].as_str()
}

/// Reads what `value` asks for at the time `now` (seconds since the Unix epoch): `None` for
/// what is no request, or one written more than `max_age` seconds before or after.
pub(crate) fn request_of(value: &Value, now: u64, max_age: u64) -> Option<Request> {
    let written = value["written"].as_u64()?;
    if now.abs_diff(written) > max_age {
        return None;
    }
    Some(match value["op"].as_str()? {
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
    })
}

/// The result file's content: the answer to the request with `token`, or its refusal.
pub(crate) fn result_json(token: &str, result: &Result<Value, Refusal>) -> Value {
    match result {
        Ok(answer) => json!({ "token": token, "ok": answer }),
        Err(refusal) => json!({
            "token": token,
            "error": { "code": refusal.kind.code(), "message": refusal.message },
        }),
    }
}

/// Reads the answer or the refusal out of a result. Whatever is no answer is a refusal, and
/// one without a code this build knows is [`RefusalKind::Unavailable`].
pub(crate) fn result_of(mut value: Value) -> Result<Value, Refusal> {
    if value["ok"].is_object() {
        return Ok(value["ok"].take());
    }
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
}

/// What the fuzz target and the tests hold the readers of the two files to, for any bytes:
/// no panic; a request that is read is one that is written and read again as the same one,
/// names a version of a bounded length and is not served outside its time; a result that is
/// read is written and read again as the same one.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "called by the fuzz target, which includes this file, and by the tests"
    )
)]
pub(crate) fn check_wire_promises(bytes: &[u8]) {
    const MAX_AGE: u64 = 30;
    let value: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let token = token_text(&value).unwrap_or("");
    let written = value["written"].as_u64();

    if let Some(written) = written {
        if let Some(request) = request_of(&value, written, MAX_AGE) {
            if let Request::Install { version } = &request {
                assert!(!version.is_empty() && version.len() <= MAX_VERSION_LEN);
            }
            let again = request_json(&request, token, written);
            assert_eq!(request_of(&again, written, MAX_AGE), Some(request));
            assert_eq!(token_text(&again), Some(token));
        }
        // Never outside its time, whatever it asks for.
        if let Some(late) = written.checked_add(MAX_AGE + 1) {
            assert_eq!(request_of(&value, late, MAX_AGE), None);
        }
    } else {
        assert_eq!(request_of(&value, 0, u64::MAX), None);
    }

    let result = result_of(value.clone());
    let again = result_json(token, &result);
    assert_eq!(result_of(again), result);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Refusal, RefusalKind, Request, check_wire_promises, request_of, result_of};

    #[test]
    fn the_promises_hold_for_requests_and_results_and_for_what_is_none() {
        let texts = [
            json!({ "token": "a", "written": 5, "op": "status" }).to_string(),
            json!({ "token": "a", "written": 5, "op": "allow", "minutes": 20 }).to_string(),
            json!({ "token": "a", "written": 5, "op": "allow", "minutes": -1 }).to_string(),
            json!({ "token": "a", "written": u64::MAX, "op": "install", "version": "1.2.0" })
                .to_string(),
            json!({ "token": 7, "written": "5", "op": "install", "version": "" }).to_string(),
            json!({ "token": "a", "ok": { "state": "idle" } }).to_string(),
            json!({ "token": "a", "ok": 1, "error": { "code": "too_late", "message": 5 } })
                .to_string(),
            json!({ "error": { "code": "no such code" } }).to_string(),
            String::from("[1, 2"),
            String::from("\u{0}\u{ff}"),
            String::new(),
        ];
        for text in &texts {
            check_wire_promises(text.as_bytes());
        }
    }

    #[test]
    fn a_request_is_served_only_in_its_time_and_a_result_without_an_answer_is_a_refusal() {
        let request = json!({ "written": 100, "op": "cancel" });
        assert_eq!(request_of(&request, 130, 30), Some(Request::Cancel));
        assert_eq!(request_of(&request, 70, 30), Some(Request::Cancel));
        assert_eq!(request_of(&request, 131, 30), None);
        assert_eq!(request_of(&request, 69, 30), None);
        assert_eq!(
            result_of(json!("neither")),
            Err(Refusal::new(
                RefusalKind::Unavailable,
                "the service gave no reason"
            ))
        );
    }
}
