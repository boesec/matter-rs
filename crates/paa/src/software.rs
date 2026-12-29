//! The software versions a vendor entered in the ledger for a product, and the download of an
//! image file.
//!
//! A vendor may enter, for each software version of a product, where its update file is, how
//! large it is and which digest it has. This module asks a ledger for them and fetches such a
//! file. It decides nothing: which version is for which device, and whether a file is what
//! the ledger said, is checked by whoever uses it.
//!
//! # The ledger's interface
//!
//! The REST interface of a ledger observer node (described in
//! <https://github.com/zigbee-alliance/distributed-compliance-ledger/blob/master/docs/transactions.md>):
//!
//! * `GET /dcl/model/versions/{vid}/{pid}` lists the software versions of a product, as
//!   numbers; a product nobody entered is answered 404;
//! * `GET /dcl/model/versions/{vid}/{pid}/{softwareVersion}` returns one version.
//!
//! Every field of both answers is optional to the reader and unknown fields are ignored: a
//! field that is missing, of another type, too long or not what its name says is absent in
//! what is returned ([`SoftwareVersion`]), never a default. Numbers are taken as numbers and
//! as decimal text, which is how the ledger writes 64-bit ones. An answer that is not JSON of
//! the expected outer shape, or that is about another product or version than was asked for,
//! is an error.
//!
//! # Files
//!
//! [`SoftwareLedger::download`] fetches over HTTPS only. The one exception is a ledger whose
//! own address was configured as plain HTTP on the loopback interface, a stand-in for tests:
//! its files may come from the loopback interface over plain HTTP as well. The limits of
//! every request are in the crate's `http` module: time, size, redirects.

use base64::Engine as _;

use crate::Ledger;
use crate::http::{Got, Http, is_loopback};

/// The largest answer about versions that is read: a record is about a kilobyte.
const MAX_BODY: usize = 256 * 1024;

/// The most versions of one product that are taken from a list.
pub const MAX_VERSIONS: usize = 4096;

/// The longest address of a file or of release notes that is taken.
pub const MAX_URL_LEN: usize = 2048;

/// The longest version string that is taken: the length Matter gives `SoftwareVersionString`.
pub const MAX_VERSION_STRING_LEN: usize = 64;

/// The longest digest that is taken, in bytes.
const MAX_DIGEST_LEN: usize = 64;

/// One software version of a product, as a ledger has it. What the ledger did not say, or
/// said in a way that cannot be used, is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SoftwareVersion {
    /// The version, the number that is compared.
    pub version: u32,
    /// The version as text for people.
    pub version_string: Option<String>,
    /// Whether the vendor still calls the version valid.
    pub valid: Option<bool>,
    /// Where the update file is.
    pub ota_url: Option<String>,
    /// The size of the update file in bytes.
    pub ota_file_size: Option<u64>,
    /// The digest of the whole update file.
    pub ota_checksum: Option<Vec<u8>>,
    /// The hash function of the digest, by its id in IANA's registry of named information
    /// hash algorithms (1 is SHA-256).
    pub ota_checksum_type: Option<u8>,
    /// The lowest version a device may run to take this one.
    pub min_applicable: Option<u32>,
    /// The highest version a device may run to take this one.
    pub max_applicable: Option<u32>,
    /// Where the release notes are: an `http` or `https` address.
    pub release_notes_url: Option<String>,
}

fn object<'a>(
    body: &'a serde_json::Value,
    key: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, String> {
    body.get(key)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("the answer has no `{key}` object"))
}

/// A whole number, written as a number or as decimal text.
fn number(entry: &serde_json::Map<String, serde_json::Value>, field: &str) -> Option<u64> {
    match entry.get(field)? {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text)
            if !text.is_empty() && text.len() <= 20 && text.bytes().all(|b| b.is_ascii_digit()) =>
        {
            text.parse().ok()
        }
        _ => None,
    }
}

fn number_u32(entry: &serde_json::Map<String, serde_json::Value>, field: &str) -> Option<u32> {
    number(entry, field).and_then(|number| u32::try_from(number).ok())
}

/// Text of at most `max` bytes without control characters, and not empty.
fn text(
    entry: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    max: usize,
) -> Option<String> {
    entry
        .get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.len() <= max)
        .filter(|text| !text.chars().any(char::is_control))
        .map(str::to_owned)
}

/// An address people may be shown and sent to: `http` or `https`, with a host, without
/// credentials and without control characters. The text comes from a ledger or from an
/// image file.
#[must_use]
pub fn web_address(text: String) -> Option<String> {
    let url = reqwest::Url::parse(&text).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && !text.chars().any(char::is_control)
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(text)
}

/// Checks that the answer is about what was asked for, where it says what it is about.
fn about(
    entry: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    asked: u64,
) -> Result<(), String> {
    match number(entry, field) {
        Some(answered) if answered != asked => Err(format!(
            "the answer is about `{field}` {answered}, not {asked}"
        )),
        _ => Ok(()),
    }
}

/// Reads the answer of `GET /dcl/model/versions/{vid}/{pid}`: the versions, ascending and
/// each once. Entries that are no version number are left out.
pub(crate) fn parse_versions(body: &[u8], vid: u16, pid: u16) -> Result<Vec<u32>, String> {
    let body: serde_json::Value = serde_json::from_slice(body)
        .map_err(|error| format!("the list of versions is not readable: {error}"))?;
    let entry = object(&body, "modelVersions")?;
    about(entry, "vid", u64::from(vid))?;
    about(entry, "pid", u64::from(pid))?;
    let mut versions: Vec<u32> = entry
        .get("softwareVersions")
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .take(MAX_VERSIONS)
                .filter_map(serde_json::Value::as_u64)
                .filter_map(|version| u32::try_from(version).ok())
                .collect()
        })
        .unwrap_or_default();
    versions.sort_unstable();
    versions.dedup();
    Ok(versions)
}

/// Reads the answer of `GET /dcl/model/versions/{vid}/{pid}/{softwareVersion}`.
pub(crate) fn parse_version(
    body: &[u8],
    vid: u16,
    pid: u16,
    version: u32,
) -> Result<SoftwareVersion, String> {
    let body: serde_json::Value = serde_json::from_slice(body)
        .map_err(|error| format!("a version is not readable: {error}"))?;
    let entry = object(&body, "modelVersion")?;
    about(entry, "vid", u64::from(vid))?;
    about(entry, "pid", u64::from(pid))?;
    about(entry, "softwareVersion", u64::from(version))?;
    Ok(SoftwareVersion {
        version,
        version_string: text(entry, "softwareVersionString", MAX_VERSION_STRING_LEN),
        valid: entry
            .get("softwareVersionValid")
            .and_then(serde_json::Value::as_bool),
        ota_url: text(entry, "otaUrl", MAX_URL_LEN),
        ota_file_size: number(entry, "otaFileSize").filter(|size| *size > 0),
        ota_checksum: text(entry, "otaChecksum", MAX_DIGEST_LEN * 2)
            .and_then(|text| {
                base64::engine::general_purpose::STANDARD
                    .decode(text.as_bytes())
                    .ok()
            })
            .filter(|digest| !digest.is_empty() && digest.len() <= MAX_DIGEST_LEN),
        ota_checksum_type: number(entry, "otaChecksumType")
            .and_then(|kind| u8::try_from(kind).ok())
            .filter(|kind| *kind != 0),
        min_applicable: number_u32(entry, "minApplicableSoftwareVersion"),
        max_applicable: number_u32(entry, "maxApplicableSoftwareVersion"),
        release_notes_url: text(entry, "releaseNotesUrl", MAX_URL_LEN).and_then(web_address),
    })
}

/// Checks the address of an image file: HTTPS, or with `plain_loopback` also plain HTTP on
/// the loopback interface; a host, and no credentials. No message repeats the address.
///
/// # Errors
///
/// Why the address is not fetched from, in words.
pub fn check_image_url(url: &str, plain_loopback: bool) -> Result<(), String> {
    image_url(url, plain_loopback).map(|_| ())
}

fn image_url(url: &str, plain_loopback: bool) -> Result<reqwest::Url, String> {
    if url.len() > MAX_URL_LEN {
        return Err(String::from("the address of the file is too long"));
    }
    let url = reqwest::Url::parse(url)
        .map_err(|_| String::from("the address of the file is no address"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(String::from("the address of the file carries credentials"));
    }
    let Some(host) = url.host_str() else {
        return Err(String::from("the address of the file names no host"));
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if plain_loopback && is_loopback(host) => Ok(url),
        "http" => Err(String::from(
            "the file is offered over plain HTTP; files are fetched over HTTPS only",
        )),
        other => Err(format!(
            "the file is offered over `{other}`; files are fetched over HTTPS only"
        )),
    }
}

/// The ledgers that are asked for software versions.
pub struct SoftwareLedger {
    ledgers: Vec<Ledger>,
    http: Http,
}

impl SoftwareLedger {
    /// Over these ledgers, asked in this order.
    #[must_use]
    pub fn new(ledgers: Vec<Ledger>) -> Self {
        Self {
            ledgers,
            http: Http::default(),
        }
    }

    /// The ledgers.
    #[must_use]
    pub fn ledgers(&self) -> &[Ledger] {
        &self.ledgers
    }

    /// The software versions `ledger` lists for a product, ascending; `None` when it has no
    /// entry for the product.
    ///
    /// # Errors
    ///
    /// What went wrong with the request or its answer, in words.
    pub async fn versions(
        &self,
        ledger: &Ledger,
        vid: u16,
        pid: u16,
    ) -> Result<Option<Vec<u32>>, String> {
        let url = format!("{}/dcl/model/versions/{vid}/{pid}", ledger.url);
        match self.http.get_optional(&url, MAX_BODY).await? {
            Got::NotFound => Ok(None),
            Got::Body(body) => parse_versions(&body, vid, pid).map(Some),
        }
    }

    /// One software version of a product as `ledger` has it; `None` when it has none.
    ///
    /// # Errors
    ///
    /// What went wrong with the request or its answer, in words.
    pub async fn version(
        &self,
        ledger: &Ledger,
        vid: u16,
        pid: u16,
        version: u32,
    ) -> Result<Option<SoftwareVersion>, String> {
        let url = format!("{}/dcl/model/versions/{vid}/{pid}/{version}", ledger.url);
        match self.http.get_optional(&url, MAX_BODY).await? {
            Got::NotFound => Ok(None),
            Got::Body(body) => parse_version(&body, vid, pid, version).map(Some),
        }
    }

    /// Fetches the file at `url`, which `ledger` named, and hands it to `sink` piece by
    /// piece; the number of bytes. A file of more than `max` bytes is given up, by its
    /// announced length before anything is fetched where the server announces one.
    ///
    /// # Errors
    ///
    /// Why the address is not fetched from ([`check_image_url`]), or what went wrong with
    /// the request, in words. `sink` may have been handed a part of the file by then.
    pub async fn download(
        &self,
        ledger: &Ledger,
        url: &str,
        max: u64,
        sink: &mut (dyn FnMut(&[u8]) -> std::io::Result<()> + Send),
    ) -> Result<u64, String> {
        let url = image_url(url, ledger.is_plain_loopback())?;
        self.http.download(url, max, sink).await
    }
}

/// Entry point of the fuzz target for the list of versions: any bytes, no panic.
#[doc(hidden)]
pub fn fuzz_versions(body: &[u8]) {
    let _ = parse_versions(body, 0xFFF1, 0x8000);
}

/// Entry point of the fuzz target for one version: any bytes, no panic.
#[doc(hidden)]
pub fn fuzz_version(body: &[u8]) {
    if let Ok(version) = parse_version(body, 0xFFF1, 0x8000, 2) {
        if let Some(url) = &version.ota_url {
            let _ = check_image_url(url, false);
            let _ = check_image_url(url, true);
        }
        assert!(
            version
                .release_notes_url
                .is_none_or(|url| url.starts_with("http"))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record of the production ledger, as it answered on 2026-12-29 (the creator's
    /// account left out).
    const RECORD: &[u8] = br#"{"modelVersion":{"vid":4874,"pid":80,"softwareVersion":9082,
        "softwareVersionString":"3.5.0","cdVersionNumber":1,"firmwareInformation":"",
        "softwareVersionValid":true,
        "otaUrl":"https://eve-updates.evehome.com/matter/eve_energy_eu-r3.5.0.bin",
        "otaFileSize":"881923",
        "otaChecksum":"G+g+y5ksfMqzxwoq6uDblACdFkiGzB1cMJoypqSTSTA=","otaChecksumType":1,
        "minApplicableSoftwareVersion":6200,"maxApplicableSoftwareVersion":9081,
        "releaseNotesUrl":"https://www.evehome.com/matter-release-notes?product=eve-energy-europe\u0026version=r3-5-0_9082",
        "schemaVersion":0,"specificationVersion":0}}"#;

    #[test]
    fn a_record_of_the_ledger_is_read() {
        let version = parse_version(RECORD, 4874, 80, 9082).unwrap();
        assert_eq!(version.version, 9082);
        assert_eq!(version.version_string.as_deref(), Some("3.5.0"));
        assert_eq!(version.valid, Some(true));
        assert_eq!(
            version.ota_url.as_deref(),
            Some("https://eve-updates.evehome.com/matter/eve_energy_eu-r3.5.0.bin")
        );
        // The ledger writes the size as text.
        assert_eq!(version.ota_file_size, Some(881_923));
        let digest = version.ota_checksum.unwrap();
        assert_eq!(digest.len(), 32);
        assert_eq!(digest[..4], [0x1B, 0xE8, 0x3E, 0xCB]);
        assert_eq!(version.ota_checksum_type, Some(1));
        assert_eq!(version.min_applicable, Some(6200));
        assert_eq!(version.max_applicable, Some(9081));
        assert_eq!(
            version.release_notes_url.as_deref(),
            Some(
                "https://www.evehome.com/matter-release-notes?product=eve-energy-europe&version=r3-5-0_9082"
            )
        );
    }

    #[test]
    fn what_a_record_does_not_say_is_absent_and_never_a_default() {
        let version = parse_version(br#"{"modelVersion":{}}"#, 1, 2, 3).unwrap();
        assert_eq!(
            version,
            SoftwareVersion {
                version: 3,
                ..SoftwareVersion::default()
            }
        );
        // A vendor that entered a version without a file: empty text, a size of zero.
        let version = parse_version(
            br#"{"modelVersion":{"vid":1,"pid":2,"softwareVersion":3,"otaUrl":"",
                "otaFileSize":"0","otaChecksum":"","otaChecksumType":0,
                "softwareVersionValid":true,"releaseNotesUrl":""}}"#,
            1,
            2,
            3,
        )
        .unwrap();
        assert_eq!(
            version,
            SoftwareVersion {
                version: 3,
                valid: Some(true),
                ..SoftwareVersion::default()
            }
        );
    }

    #[test]
    fn fields_of_the_wrong_kind_are_absent() {
        let version = parse_version(
            br#"{"modelVersion":{"softwareVersionString":7,"softwareVersionValid":"yes",
                "otaUrl":["x"],"otaFileSize":-4,"otaChecksum":"not base64 !",
                "otaChecksumType":"sha","minApplicableSoftwareVersion":4294967296,
                "maxApplicableSoftwareVersion":1.5,
                "releaseNotesUrl":"javascript:alert(1)","more":{"nested":[1,2]}}}"#,
            1,
            2,
            3,
        )
        .unwrap();
        assert_eq!(
            version,
            SoftwareVersion {
                version: 3,
                ..SoftwareVersion::default()
            }
        );
        // Text with a control character, and text that is too long.
        let long = "x".repeat(MAX_VERSION_STRING_LEN + 1);
        let body = format!(
            r#"{{"modelVersion":{{"softwareVersionString":"{long}",
                "releaseNotesUrl":"https://example.org/a\u001b[2Jb"}}}}"#
        );
        let version = parse_version(body.as_bytes(), 1, 2, 3).unwrap();
        assert_eq!(version.version_string, None);
        assert_eq!(version.release_notes_url, None);
        // Release notes with credentials are not passed on.
        let version = parse_version(
            br#"{"modelVersion":{"releaseNotesUrl":"https://user:secret@example.org/"}}"#,
            1,
            2,
            3,
        )
        .unwrap();
        assert_eq!(version.release_notes_url, None);
    }

    #[test]
    fn an_answer_about_something_else_is_an_error() {
        assert!(parse_version(RECORD, 4874, 80, 9083).is_err());
        assert!(parse_version(RECORD, 4874, 81, 9082).is_err());
        assert!(parse_version(RECORD, 4875, 80, 9082).is_err());
        assert!(parse_version(b"{}", 1, 2, 3).is_err());
        assert!(parse_version(b"<html>", 1, 2, 3).is_err());
        assert!(parse_version(br#"{"modelVersion":[]}"#, 1, 2, 3).is_err());
        assert!(
            parse_versions(
                br#"{"modelVersions":{"vid":1,"pid":3,"softwareVersions":[1]}}"#,
                1,
                2
            )
            .is_err()
        );
        assert!(parse_versions(b"", 1, 2).is_err());
        assert!(parse_versions(br#"{"modelVersions":7}"#, 1, 2).is_err());
    }

    #[test]
    fn the_list_of_versions_is_sorted_and_keeps_only_versions() {
        let versions = parse_versions(
            br#"{"modelVersions":{"vid":4874,"pid":80,
                "softwareVersions":[9082,6200,"x",6650,6620,6200,-1,4294967296,null],
                "schemaVersion":0}}"#,
            4874,
            80,
        )
        .unwrap();
        assert_eq!(versions, [6200, 6620, 6650, 9082]);
        assert_eq!(
            parse_versions(br#"{"modelVersions":{}}"#, 1, 2).unwrap(),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn files_come_over_https_only() {
        assert_eq!(check_image_url("https://example.org/a.ota", false), Ok(()));
        for refused in [
            "http://example.org/a.ota",
            "http://127.0.0.1:8080/a.ota",
            "ftp://example.org/a.ota",
            "file:///etc/passwd",
            "/etc/passwd",
            "",
            "https://user:pass@example.org/a.ota",
            "https://user@example.org/a.ota",
        ] {
            assert!(check_image_url(refused, false).is_err(), "{refused}");
        }
        // A stand-in on the loopback interface may offer its files there, and only there.
        assert_eq!(check_image_url("http://127.0.0.1:8080/a.ota", true), Ok(()));
        assert_eq!(check_image_url("http://[::1]:8080/a.ota", true), Ok(()));
        assert_eq!(check_image_url("http://localhost/a.ota", true), Ok(()));
        assert!(check_image_url("http://192.168.1.4/a.ota", true).is_err());
        assert!(check_image_url("http://example.org/a.ota", true).is_err());
        // No message repeats the address, which may carry credentials.
        let message = check_image_url("https://user:hunter2@example.org/a.ota", false).unwrap_err();
        assert!(!message.contains("hunter2"), "{message}");
        let long = format!("https://example.org/{}", "a".repeat(MAX_URL_LEN));
        assert!(check_image_url(&long, false).is_err());
    }
}
