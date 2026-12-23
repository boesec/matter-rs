//! The `set` item of the bridge's own instance: `<name>/set/commissioning/window_open`.
//!
//! With `commissioning_set = true` in the adapter's configuration a message on that topic
//! opens or closes the commissioning window of the node. This module reads the payload; the
//! adapter passes the request on to the host through the commissioning control of its context.
//!
//! The payload is a boolean, or the number of seconds the window stays open:
//!
//! | Payload | Request |
//! |---|---|
//! | `true`, `1` | open for the default duration (900 seconds) |
//! | `false`, `0` | close |
//! | an integer from 180 to 900 | open for that many seconds |
//!
//! Each is accepted plain and in the mqtt-smarthome object form `{"val": ...}`, and as text
//! (`"300"`); a boolean may also be one of the other words the specification allows (`on`,
//! `off`, `yes`, `no`, in any case). Everything else is refused with the reason, a duration
//! out of range included: it is not clamped, because a window that stays open longer than
//! asked for would be a surprise where it matters. Nothing a broker delivers makes [`parse`]
//! panic.

use core::fmt;

use matter_rs_adapter_api::WindowDuration;
use serde_json::Value;

use crate::payload;

/// The topic of the item below the instance name.
pub const SET_TOPIC_SUFFIX: &str = "set/commissioning/window_open";

/// What a message on the `set` item asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRequest {
    /// Open a commissioning window for the duration.
    Open(WindowDuration),
    /// Close the commissioning window.
    Close,
}

/// Why a payload on the `set` item is not a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The payload is empty.
    Empty,
    /// The payload is a whole number, but not `0`, `1` or a duration a window can have.
    Duration(u64),
    /// The payload is neither a boolean nor a whole number of seconds.
    NotARequest,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the payload is empty"),
            Self::Duration(seconds) => write!(
                f,
                "{seconds} is not a duration a commissioning window can have: use {} to {} \
                 seconds, `true` or `1` for {} seconds, `false` or `0` to close",
                WindowDuration::MIN_SECONDS,
                WindowDuration::MAX_SECONDS,
                WindowDuration::DEFAULT.seconds()
            ),
            Self::NotARequest => write!(
                f,
                "the payload is neither a boolean (`true`, `false`) nor a whole number of seconds \
                 from {} to {}",
                WindowDuration::MIN_SECONDS,
                WindowDuration::MAX_SECONDS
            ),
        }
    }
}

/// Reads the payload of a message on the `set` item.
///
/// # Errors
///
/// [`Refused`] when the payload is not one of the forms the module documentation lists.
pub fn parse(bytes: &[u8]) -> Result<WindowRequest, Refused> {
    let value = payload::parse(bytes).ok_or(Refused::Empty)?;
    match payload::unwrap_val(value) {
        Value::Bool(open) => Ok(from_bool(open)),
        Value::Number(number) => number
            .as_u64()
            .ok_or(Refused::NotARequest)
            .and_then(from_seconds),
        Value::String(text) => {
            let text = text.trim();
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
                // Digits only: a number too long for `u64` is no duration either.
                from_seconds(text.parse().unwrap_or(u64::MAX))
            } else {
                // The words the specification lists for a boolean (section 5.3).
                payload::to_bool(&Value::String(text.to_owned()))
                    .map(from_bool)
                    .ok_or(Refused::NotARequest)
            }
        }
        Value::Null | Value::Array(_) | Value::Object(_) => Err(Refused::NotARequest),
    }
}

fn from_bool(open: bool) -> WindowRequest {
    if open {
        WindowRequest::Open(WindowDuration::DEFAULT)
    } else {
        WindowRequest::Close
    }
}

fn from_seconds(seconds: u64) -> Result<WindowRequest, Refused> {
    match seconds {
        0 => Ok(WindowRequest::Close),
        1 => Ok(WindowRequest::Open(WindowDuration::DEFAULT)),
        _ => WindowDuration::from_seconds(seconds)
            .map(WindowRequest::Open)
            .map_err(|_| Refused::Duration(seconds)),
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_adapter_api::WindowDuration;
    use proptest::prelude::*;

    use super::{Refused, WindowRequest, parse};

    fn open(seconds: u64) -> WindowRequest {
        WindowRequest::Open(WindowDuration::from_seconds(seconds).unwrap())
    }

    #[test]
    fn booleans_open_for_the_default_and_close() {
        for payload in [
            "true",
            "1",
            " true\n",
            "TRUE",
            "on",
            "Yes",
            r#""true""#,
            r#""1""#,
            r#"{"val": true}"#,
            r#"{"val": 1}"#,
            r#"{"val": "true", "ts": 1}"#,
        ] {
            assert_eq!(parse(payload.as_bytes()), Ok(open(900)), "{payload}");
        }
        for payload in [
            "false",
            "0",
            "False",
            "OFF",
            "no",
            r#""0""#,
            r#"{"val": false}"#,
            r#"{"val": 0}"#,
        ] {
            assert_eq!(
                parse(payload.as_bytes()),
                Ok(WindowRequest::Close),
                "{payload}"
            );
        }
    }

    #[test]
    fn a_duration_within_the_bounds_opens_for_it() {
        assert_eq!(parse(b"180"), Ok(open(180)));
        assert_eq!(parse(b"300"), Ok(open(300)));
        assert_eq!(parse(b"900"), Ok(open(900)));
        assert_eq!(parse(br#"{"val": 300}"#), Ok(open(300)));
        assert_eq!(parse(br#""300""#), Ok(open(300)));
        assert_eq!(parse(br#"{"val": "600"}"#), Ok(open(600)));
    }

    #[test]
    fn durations_out_of_bounds_are_refused_with_the_bounds() {
        for (payload, seconds) in [
            ("2", 2),
            ("179", 179),
            ("901", 901),
            ("86400", 86_400),
            (r#"{"val": 60}"#, 60),
            ("18446744073709551615", u64::MAX),
            // Too long for any integer: still a duration, and still refused.
            (r#""99999999999999999999999999""#, u64::MAX),
        ] {
            assert_eq!(
                parse(payload.as_bytes()),
                Err(Refused::Duration(seconds)),
                "{payload}"
            );
        }
        let message = Refused::Duration(60).to_string();
        assert!(message.contains("60 is not a duration"), "{message}");
        assert!(message.contains("180 to 900 seconds"), "{message}");
    }

    #[test]
    fn everything_else_is_refused() {
        assert_eq!(parse(b""), Err(Refused::Empty));
        assert_eq!(parse(b"  \n"), Err(Refused::Empty));
        for payload in [
            "open",
            "close",
            "-300",
            "300.5",
            "3e2",
            "null",
            "[300]",
            "{}",
            r#"{"value": true}"#,
            r#"{"val": null}"#,
            r#"{"val": {"val": true}}"#,
            r#"{"val": [true]}"#,
            "+300",
            "0x12c",
            "300 s",
        ] {
            assert_eq!(
                parse(payload.as_bytes()),
                Err(Refused::NotARequest),
                "{payload}"
            );
        }
        assert_eq!(parse(&[0xFF, 0xFE, 0x00]), Err(Refused::NotARequest));
        assert!(
            Refused::NotARequest
                .to_string()
                .contains("neither a boolean (`true`, `false`) nor a whole number")
        );
        assert_eq!(Refused::Empty.to_string(), "the payload is empty");
    }

    proptest! {
        /// No payload panics, and a request that is read keeps the bounds of a window.
        #[test]
        fn any_payload_is_a_request_or_refused(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            if let Ok(WindowRequest::Open(duration)) = parse(&bytes) {
                prop_assert!((180..=900).contains(&duration.seconds()));
            }
        }

        /// Every whole number is read the same plain, as text and in the object form.
        #[test]
        fn a_number_reads_the_same_in_every_form(seconds in 0_u64..2000) {
            let plain = parse(seconds.to_string().as_bytes());
            prop_assert_eq!(parse(format!("\"{seconds}\"").as_bytes()), plain);
            prop_assert_eq!(parse(format!("{{\"val\": {seconds}}}").as_bytes()), plain);
            let expected = match seconds {
                0 => Ok(WindowRequest::Close),
                1 | 900 => Ok(open(900)),
                180..=899 => Ok(open(seconds)),
                _ => Err(Refused::Duration(seconds)),
            };
            prop_assert_eq!(plain, expected);
        }
    }
}
