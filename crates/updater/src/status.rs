//! The status file: what the helper tells everyone else.
//!
//! The helper has no socket and answers no request. What it has to say it writes into one
//! JSON file that everyone may read and only the helper writes; the service reads it to show
//! the state of an update, and takes the nonce for its sign of life from it. It holds no
//! secret.
//!
//! ```json
//! {"format":1,"helper":"1.2.3","test_build":false,"enabled":true,"ready":true,"not_ready":null,
//!  "keys":["0011223344556677"],"installed":"1.2.3","phase":"installing","target":"1.2.4",
//!  "nonce":"000102030405060708090a0b0c0d0e0f",
//!  "last":{"result":"rolled back","reason":"did not start","detail":null,
//!          "from":"1.2.3","to":"1.2.4","at":1798761600},
//!  "failed":["1.2.4"],"offers":"/var/lib/matter-rs/self-update"}
//! ```
//!
//! `phase` is `null` while no update is in progress; `last` is how the last attempt ended.
//! `enabled` says whether the unit that starts the helper for an offer is switched on, as
//! far as the helper knew when it wrote the file: `enable` and `disable` write it, and so
//! does every run. The service offers updates only while it is.

use std::fmt::Write as _;

use crate::journal::Phase;

/// The number of this format of the status file.
pub const FORMAT: u32 = 1;

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// `installed`, `rolled back`, `refused`, `abandoned` or `broken`.
    pub result: &'static str,
    /// The fixed name of the reason, for everything but `installed`.
    pub reason: Option<String>,
    /// More about it, for a person.
    pub detail: Option<String>,
    /// The version that was installed before.
    pub from: Option<String>,
    /// The version of the image, as far as it is known.
    pub to: Option<String>,
    /// When, in seconds since 1970.
    pub at: u64,
}

/// Everything the status file says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// The version of the helper.
    pub helper: String,
    /// Whether the helper is a build for tests, which trusts a key that is no release key.
    pub test_build: bool,
    /// Whether the unit that starts the helper for an offer is switched on.
    pub enabled: bool,
    /// Why no update can be installed here; `None` when one can.
    pub not_ready: Option<String>,
    /// The ids of the keys the helper trusts.
    pub keys: Vec<String>,
    /// The installed version of the package, when it is known.
    pub installed: Option<String>,
    /// The phase of the update in progress.
    pub phase: Option<Phase>,
    /// The version being installed.
    pub target: Option<String>,
    /// The nonce of the attempt in progress.
    pub nonce: Option<String>,
    /// How the last attempt ended.
    pub last: Option<Finished>,
    /// The versions that failed here and are not tried again.
    pub failed: Vec<String>,
    /// The directory the helper takes offers from and reads the sign of life in. The
    /// service compares it with where it puts them: one with another state directory would
    /// hand its images to nobody.
    pub offers: String,
}

impl Status {
    /// The status as the text of its file: one JSON object and a line end.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(512);
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{{\"format\":{FORMAT},\"helper\":");
        string(&mut out, &self.helper);
        let _ = write!(
            out,
            ",\"test_build\":{},\"enabled\":{},\"ready\":{},\"not_ready\":",
            self.test_build,
            self.enabled,
            self.not_ready.is_none()
        );
        optional(&mut out, self.not_ready.as_deref());
        out.push_str(",\"keys\":");
        list(&mut out, &self.keys);
        out.push_str(",\"installed\":");
        optional(&mut out, self.installed.as_deref());
        out.push_str(",\"phase\":");
        optional(&mut out, self.phase.map(Phase::name));
        out.push_str(",\"target\":");
        optional(&mut out, self.target.as_deref());
        out.push_str(",\"nonce\":");
        optional(&mut out, self.nonce.as_deref());
        out.push_str(",\"last\":");
        match &self.last {
            None => out.push_str("null"),
            Some(last) => {
                out.push_str("{\"result\":");
                string(&mut out, last.result);
                out.push_str(",\"reason\":");
                optional(&mut out, last.reason.as_deref());
                out.push_str(",\"detail\":");
                optional(&mut out, last.detail.as_deref());
                out.push_str(",\"from\":");
                optional(&mut out, last.from.as_deref());
                out.push_str(",\"to\":");
                optional(&mut out, last.to.as_deref());
                let _ = write!(out, ",\"at\":{}}}", last.at);
            }
        }
        out.push_str(",\"failed\":");
        list(&mut out, &self.failed);
        out.push_str(",\"offers\":");
        string(&mut out, &self.offers);
        out.push_str("}\n");
        out
    }
}

/// Appends `values` as a JSON array of strings.
fn list(out: &mut String, values: &[String]) {
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        string(out, value);
    }
    out.push(']');
}

/// Appends `value` as a JSON string, or `null`.
fn optional(out: &mut String, value: Option<&str>) {
    match value {
        Some(value) => string(out, value),
        None => out.push_str("null"),
    }
}

/// Appends `value` as a JSON string.
fn string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if u32::from(control) < 0x20 || control == '\u{7f}' => {
                // Writing to a `String` cannot fail.
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::{Finished, Status};
    use crate::journal::Phase;

    #[test]
    fn the_status_is_one_json_object_with_every_field() {
        let status = Status {
            helper: "1.2.3".to_owned(),
            test_build: false,
            enabled: true,
            not_ready: None,
            keys: vec!["0011223344556677".to_owned()],
            installed: Some("1.2.3".to_owned()),
            phase: Some(Phase::RollingBack),
            target: Some("1.2.4".to_owned()),
            nonce: Some("00".repeat(16)),
            last: Some(Finished {
                result: "rolled back",
                reason: Some("did not start".to_owned()),
                detail: Some("a \"quoted\" \\ text\nwith\u{1} lines\ttabs \u{e4}".to_owned()),
                from: Some("1.2.3".to_owned()),
                to: Some("1.2.4".to_owned()),
                at: 1_798_761_600,
            }),
            failed: vec!["1.2.4".to_owned(), "1.2.5".to_owned()],
            offers: "/var/lib/matter-rs/self-update".to_owned(),
        };
        let text = status.to_json();
        assert!(text.ends_with("}\n"));
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(value["format"], 1);
        assert_eq!(value["ready"], true);
        assert_eq!(value["not_ready"], serde_json::Value::Null);
        assert_eq!(value["test_build"], false);
        assert_eq!(value["enabled"], true);
        assert_eq!(value["keys"][0], "0011223344556677");
        assert_eq!(value["installed"], "1.2.3");
        assert_eq!(value["phase"], "rolling-back");
        assert_eq!(value["target"], "1.2.4");
        assert_eq!(value["nonce"], "00".repeat(16));
        assert_eq!(value["last"]["result"], "rolled back");
        assert_eq!(value["last"]["reason"], "did not start");
        assert_eq!(
            value["last"]["detail"],
            "a \"quoted\" \\ text\nwith\u{1} lines\ttabs \u{e4}"
        );
        assert_eq!(value["last"]["at"], 1_798_761_600_u64);
        assert_eq!(value["failed"][1], "1.2.5");
        assert_eq!(value["offers"], "/var/lib/matter-rs/self-update");
    }

    #[test]
    fn an_empty_status_says_what_is_not_known_as_null() {
        let status = Status {
            not_ready: Some("no systemd".to_owned()),
            ..Status::default()
        };
        let value: serde_json::Value = serde_json::from_str(&status.to_json()).expect("valid JSON");
        assert_eq!(value["ready"], false);
        assert_eq!(value["enabled"], false);
        assert_eq!(value["not_ready"], "no systemd");
        for name in ["installed", "phase", "target", "nonce", "last"] {
            assert!(value[name].is_null(), "{name}");
        }
        assert_eq!(value["keys"], serde_json::json!([]));
        assert_eq!(value["failed"], serde_json::json!([]));
    }
}
