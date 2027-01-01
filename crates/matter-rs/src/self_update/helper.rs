//! What the update helper says: its status file, read by the service.
//!
//! The helper (`matter-rs-update`, root) answers no request. It writes one JSON file that
//! everyone may read; the service learns from it whether the helper is switched on and can
//! install here, which keys it trusts, which versions failed, the nonce of an attempt in
//! progress and how the last attempt ended.
//!
//! The file is not ours, so it is read as external input: at most [`MAX_STATUS_LEN`] bytes
//! of a regular file, every member optional, unknown members ignored, texts cut to a length
//! that can be shown, lists cut to a number of entries. What is no status at all is
//! [`Read::Unreadable`], never a panic; a member that is missing or of another type is
//! "not said", never a default that means something.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Where the helper of the package writes its status.
pub(crate) const STATUS_FILE: &str = "/var/lib/matter-rs-update/status.json";

/// The environment variable that names another status file. The file tells the service
/// what the helper will do; it gives the service no right and adds no key, so a wrong one
/// makes the service offer what the helper then refuses, or not offer at all.
pub(crate) const STATUS_ENV: &str = "MATTER_RS_UPDATE_STATUS";

/// The longest status file that is read.
pub(crate) const MAX_STATUS_LEN: u64 = 64 * 1024;

/// The longest text of the file that is kept, in characters.
const MAX_TEXT: usize = 160;

/// The most entries of a list of the file that are kept.
const MAX_ENTRIES: usize = 64;

/// The status file of this installation.
pub(crate) fn status_path() -> PathBuf {
    std::env::var_os(STATUS_ENV)
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from(STATUS_FILE), PathBuf::from)
}

/// How the helper's last attempt ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Last {
    /// `installed`, `rolled back`, `refused`, `abandoned` or `broken`.
    pub(crate) result: Option<String>,
    /// The fixed name of the reason.
    pub(crate) reason: Option<String>,
    /// More about it, for a person.
    pub(crate) detail: Option<String>,
    /// The version that was installed before.
    pub(crate) from: Option<String>,
    /// The version of the image.
    pub(crate) to: Option<String>,
    /// When, in seconds since 1970.
    pub(crate) at: Option<u64>,
}

/// What the status file says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HelperStatus {
    /// Whether the helper is switched on. A file that does not say is one of a helper that
    /// is not.
    pub(crate) enabled: bool,
    /// Whether the helper can install an update here.
    pub(crate) ready: bool,
    /// Why it cannot.
    pub(crate) not_ready: Option<String>,
    /// Whether the helper is a build for tests.
    pub(crate) test_build: bool,
    /// The ids of the keys the helper trusts, as it writes them.
    pub(crate) keys: Vec<String>,
    /// The installed version of the package.
    pub(crate) installed: Option<String>,
    /// The phase of the update in progress.
    pub(crate) phase: Option<String>,
    /// The version being installed.
    pub(crate) target: Option<String>,
    /// The nonce of the attempt in progress: 32 hexadecimal digits.
    pub(crate) nonce: Option<String>,
    /// How the last attempt ended.
    pub(crate) last: Option<Last>,
    /// The versions that failed here and are not tried again.
    pub(crate) failed: Vec<String>,
    /// The directory the helper takes offers from, when it says so.
    pub(crate) offers: Option<String>,
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    Some(text.chars().take(MAX_TEXT).collect())
}

fn texts(value: &Value) -> Vec<String> {
    value.as_array().map_or_else(Vec::new, |entries| {
        entries.iter().filter_map(text).take(MAX_ENTRIES).collect()
    })
}

fn is_nonce(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl HelperStatus {
    /// Reads the bytes of a status file; `None` when they are no JSON object.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() as u64 > MAX_STATUS_LEN {
            return None;
        }
        let value: Value = serde_json::from_slice(bytes).ok()?;
        if !value.is_object() {
            return None;
        }
        let last = &value["last"];
        Some(Self {
            enabled: value["enabled"].as_bool().unwrap_or(false),
            ready: value["ready"].as_bool().unwrap_or(false),
            not_ready: text(&value["not_ready"]),
            test_build: value["test_build"].as_bool().unwrap_or(false),
            keys: texts(&value["keys"]),
            installed: text(&value["installed"]),
            phase: text(&value["phase"]),
            target: text(&value["target"]),
            nonce: text(&value["nonce"]).filter(|nonce| is_nonce(nonce)),
            last: last.is_object().then(|| Last {
                result: text(&last["result"]),
                reason: text(&last["reason"]),
                detail: text(&last["detail"]),
                from: text(&last["from"]),
                to: text(&last["to"]),
                at: last["at"].as_u64(),
            }),
            failed: texts(&value["failed"]),
            offers: text(&value["offers"]),
        })
    }

    /// Whether the helper is installing `version` right now, or watching it.
    pub(crate) fn installs(&self, version: &str) -> bool {
        self.phase.is_some() && self.target.as_deref() == Some(version)
    }

    /// How an attempt for `version` ended that began at `since` (seconds since 1970) or
    /// later; `None` while the file says nothing about one. A helper that refused an image
    /// before it could tell its version names none: it is given one image at a time, so
    /// that is this one too.
    pub(crate) fn ended(&self, version: &str, since: u64) -> Option<&Last> {
        if self.phase.is_some() {
            return None;
        }
        self.last.as_ref().filter(|last| {
            let it = match last.to.as_deref() {
                Some(to) => to == version,
                None => last.result.as_deref() == Some("refused"),
            };
            it && last.at.is_some_and(|at| at >= since)
        })
    }

    /// The status for the interfaces: what a person who wonders why nothing is installed
    /// wants to see. It holds no secret; the nonce is left out because nobody needs it.
    pub(crate) fn to_json(&self) -> Value {
        serde_json::json!({
            "enabled": self.enabled,
            "ready": self.ready,
            "not_ready": self.not_ready,
            "test_build": self.test_build,
            "installed": self.installed,
            "phase": self.phase,
            "target": self.target,
            "last": self.last.as_ref().map(|last| serde_json::json!({
                "result": last.result,
                "reason": last.reason,
                "detail": last.detail,
                "from": last.from,
                "to": last.to,
                "at": last.at,
            })),
            "failed": self.failed,
            "offers": self.offers,
        })
    }
}

/// What holds for every status file, whatever its bytes: it is read without a panic, what
/// is read is bounded, a nonce is one the helper could have made, and what is shown of it
/// does not hold the nonce.
///
/// # Panics
///
/// When it does not hold.
#[cfg_attr(
    not(all(test, target_os = "linux")),
    allow(
        dead_code,
        reason = "the entry of the fuzz target, which includes this file"
    )
)]
pub(crate) fn check_status_promises(bytes: &[u8]) {
    let Some(status) = HelperStatus::parse(bytes) else {
        return;
    };
    assert!(bytes.len() as u64 <= MAX_STATUS_LEN);
    assert!(status.keys.len() <= MAX_ENTRIES && status.failed.len() <= MAX_ENTRIES);
    let texts = [
        &status.not_ready,
        &status.installed,
        &status.phase,
        &status.target,
    ];
    assert!(
        texts
            .into_iter()
            .chain(status.last.iter().flat_map(|last| {
                [
                    &last.result,
                    &last.reason,
                    &last.detail,
                    &last.from,
                    &last.to,
                ]
            }))
            .flatten()
            .chain(status.keys.iter())
            .chain(status.failed.iter())
            .all(|text| text.chars().count() <= MAX_TEXT),
        "every text is cut"
    );
    assert!(status.nonce.as_deref().is_none_or(is_nonce));
    let shown = status.to_json();
    assert!(
        shown.is_object() && shown.get("nonce").is_none(),
        "the nonce is not shown"
    );
    // Asking about a version never panics, whatever the file says.
    for version in status.target.iter().chain(status.failed.iter()) {
        let _ = (status.installs(version), status.ended(version, 0));
    }
}

/// What reading the status file gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Read {
    /// There is no such file: the helper is not installed, or never ran.
    Missing,
    /// There is something that is no status; the text says what.
    Unreadable(String),
    /// The status.
    Status(Box<HelperStatus>),
}

impl Read {
    /// The status, when there is one.
    pub(crate) fn status(self) -> Option<HelperStatus> {
        match self {
            Self::Status(status) => Some(*status),
            Self::Missing | Self::Unreadable(_) => None,
        }
    }
}

/// Reads at most `limit` bytes of the regular file at `path`. `Ok(None)` when there is no
/// such file.
///
/// # Errors
///
/// What is there is no regular file (a link is not followed), is longer than `limit`, or
/// cannot be read.
pub(crate) fn read_limited(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::{Error, ErrorKind};

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(Error::new(ErrorKind::InvalidData, "not a regular file"));
    }
    if metadata.len() > limit {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("longer than {limit} bytes"),
        ));
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The file may have grown since it was looked at: one byte more than allowed is read,
    // and no more.
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("longer than {limit} bytes"),
        ));
    }
    Ok(Some(bytes))
}

/// Reads the status file at `path`.
pub(crate) fn read(path: &Path) -> Read {
    match read_limited(path, MAX_STATUS_LEN) {
        Ok(None) => Read::Missing,
        Err(error) => Read::Unreadable(error.to_string()),
        Ok(Some(bytes)) => HelperStatus::parse(&bytes).map_or_else(
            || Read::Unreadable(String::from("not a status: no JSON object")),
            |status| Read::Status(Box::new(status)),
        ),
    }
}

// On Linux only, like the update helper these files are for.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{HelperStatus, Last, MAX_STATUS_LEN, Read, read, read_limited};
    use crate::self_update::tests::Scratch;

    const FULL: &str = r#"{"format":1,"helper":"1.2.3","test_build":false,"enabled":true,"ready":true,
        "not_ready":null,"keys":["0011223344556677"],"installed":"1.2.3","phase":"watching",
        "target":"1.2.4","nonce":"000102030405060708090a0b0c0d0e0f",
        "last":{"result":"rolled back","reason":"did not start","detail":null,
                "from":"1.2.3","to":"1.2.4","at":1798761600},
        "failed":["1.2.4"],"offers":"/var/lib/matter-rs/self-update"}"#;

    #[test]
    fn the_file_of_the_helper_is_read() {
        let status = HelperStatus::parse(FULL.as_bytes()).expect("a status");
        assert_eq!(
            status,
            HelperStatus {
                enabled: true,
                ready: true,
                not_ready: None,
                test_build: false,
                keys: vec![String::from("0011223344556677")],
                installed: Some(String::from("1.2.3")),
                phase: Some(String::from("watching")),
                target: Some(String::from("1.2.4")),
                nonce: Some(String::from("000102030405060708090a0b0c0d0e0f")),
                last: Some(Last {
                    result: Some(String::from("rolled back")),
                    reason: Some(String::from("did not start")),
                    detail: None,
                    from: Some(String::from("1.2.3")),
                    to: Some(String::from("1.2.4")),
                    at: Some(1_798_761_600),
                }),
                failed: vec![String::from("1.2.4")],
                offers: Some(String::from("/var/lib/matter-rs/self-update")),
            }
        );
        assert!(status.installs("1.2.4"));
        assert!(!status.installs("1.2.5"));
        assert!(
            status.ended("1.2.4", 0).is_none(),
            "an attempt is under way"
        );
        // The nonce is nobody's business outside.
        assert!(!status.to_json().to_string().contains("0001020304"));
    }

    #[test]
    fn what_is_missing_is_not_said_and_never_switched_on() {
        let status = HelperStatus::parse(b"{}").expect("an object");
        assert_eq!(status, HelperStatus::default());
        assert!(!status.enabled && !status.ready);
        // Another type is as good as missing.
        let status = HelperStatus::parse(
            br#"{"enabled":"true","ready":1,"keys":"all","nonce":7,"last":[],"failed":{},
                "phase":false,"unknown":{"deep":[1,2,3]}}"#,
        )
        .expect("an object");
        assert_eq!(status, HelperStatus::default());
    }

    #[test]
    fn an_attempt_has_ended_only_for_its_version_and_its_time() {
        let mut status = HelperStatus::parse(FULL.as_bytes()).unwrap();
        status.phase = None;
        assert!(status.ended("1.2.4", 1_798_761_600).is_some());
        assert!(
            status.ended("1.2.4", 1_798_761_601).is_none(),
            "an older attempt"
        );
        assert!(status.ended("1.2.5", 0).is_none(), "another version");
        // A helper that could not read the image, or does not know its key, names no version.
        let last = status.last.as_mut().unwrap();
        last.to = None;
        assert!(status.ended("1.2.4", 0).is_none(), "only a refusal may");
        status.last.as_mut().unwrap().result = Some("refused".into());
        assert!(status.ended("1.2.4", 1_798_761_600).is_some());
        assert!(
            status.ended("1.2.4", 1_798_761_601).is_none(),
            "a refusal of the image before"
        );
        status.last.as_mut().unwrap().at = None;
        assert!(status.ended("1.2.4", 0).is_none(), "nobody knows when");
    }

    #[test]
    fn what_is_no_status_is_no_status() {
        for bytes in [
            &b""[..],
            b"{",
            b"[]",
            b"null",
            b"7",
            b"\xff\xfe\x00",
            b"\"text\"",
        ] {
            assert_eq!(HelperStatus::parse(bytes), None, "{bytes:?}");
        }
        let long = vec![b' '; usize::try_from(MAX_STATUS_LEN).unwrap() + 1];
        assert_eq!(HelperStatus::parse(&long), None);
    }

    #[test]
    fn the_promises_hold_for_a_status_and_for_what_is_none() {
        for bytes in [
            FULL.as_bytes(),
            b"{}",
            b"[1]",
            b"",
            b"\xff",
            br#"{"last":{"at":-1}}"#,
        ] {
            super::check_status_promises(bytes);
        }
    }

    #[test]
    fn texts_and_lists_are_cut() {
        let long = "x".repeat(10_000);
        let many: Vec<String> = (0..1000)
            .map(|number| format!("\"1.0.{number}\""))
            .collect();
        let text = format!(
            r#"{{"not_ready":"{long}","failed":[{}],"nonce":"{long}"}}"#,
            many.join(",")
        );
        let status = HelperStatus::parse(text.as_bytes()).expect("a status");
        assert_eq!(status.not_ready.unwrap().len(), 160);
        assert_eq!(status.failed.len(), 64);
        assert_eq!(status.nonce, None, "no nonce");
        for nonce in [
            "000102030405060708090A0B0C0D0E0F",
            "0001",
            "g00102030405060708090a0b0c0d0e0f",
        ] {
            let text = format!(r#"{{"nonce":"{nonce}"}}"#);
            assert_eq!(HelperStatus::parse(text.as_bytes()).unwrap().nonce, None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_regular_file_of_a_bounded_size_is_read() {
        let scratch = Scratch::new("helper-read");
        let path = scratch.path().join("status.json");
        assert_eq!(read(&path), Read::Missing);

        std::fs::write(&path, FULL).unwrap();
        assert!(matches!(read(&path), Read::Status(_)));

        std::fs::write(&path, "no json").unwrap();
        assert!(matches!(read(&path), Read::Unreadable(_)));

        // A file that is too long is not read at all.
        std::fs::write(
            &path,
            vec![b'{'; usize::try_from(MAX_STATUS_LEN).unwrap() + 1],
        )
        .unwrap();
        let Read::Unreadable(why) = read(&path) else {
            panic!("a long file was read");
        };
        assert!(why.contains("longer than"), "{why}");

        // A link is not followed, wherever it points.
        let target = scratch.path().join("elsewhere");
        std::fs::write(&target, FULL).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(matches!(read(&path), Read::Unreadable(_)));

        // Nor is a directory read.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read_limited(&path, 10).is_err());
    }
}
