//! The two answers of the ledger's REST interface this crate reads.
//!
//! Both are JSON written by a third party: every field is optional, unknown fields are
//! ignored, and an entry that lacks what is needed is skipped instead of failing the whole
//! answer. Only an answer that is not JSON of the expected outer shape is an error.

use serde::Deserialize;

use crate::files;

/// The largest answer that is read. The production ledger's list of roots is a few tens of
/// kilobytes; a certificate entry is a few kilobytes.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;

/// The subject of the ledger's own root, base64 as the ledger writes it. It signs
/// Certification Declarations, not devices, and is listed among the approved roots; the
/// Matter SDK's mirror script leaves it out for the same reason.
const DECLARATION_AUTHORITY_SUBJECT: &str = "MFIxDDAKBgNVBAoMA0NTQTEsMCoGA1UEAwwjTWF0dGVyIENlcnRpZmljYXRpb24gYW5kIFRlc3RpbmcgQ0ExFDASBgorBgEEAYKifAIBDARDNUEw";
/// The subject key identifier of that root.
const DECLARATION_AUTHORITY_KEY_ID: &str =
    "97:E4:69:D0:C5:04:14:C2:6F:C7:01:F7:7E:94:77:39:09:8D:F6:A5";

/// How the ledger names one certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateId {
    /// The subject, base64 of its DER as the ledger writes it.
    pub subject: String,
    /// The subject key identifier, hex bytes separated by colons as the ledger writes it.
    pub subject_key_id: String,
}

impl CertificateId {
    /// Whether this is the ledger's own root for Certification Declarations.
    pub(crate) fn is_declaration_authority(&self) -> bool {
        self.subject == DECLARATION_AUTHORITY_SUBJECT
            && self
                .subject_key_id
                .eq_ignore_ascii_case(DECLARATION_AUTHORITY_KEY_ID)
    }
}

/// The list of approved roots.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RootList {
    pub(crate) ids: Vec<CertificateId>,
    /// Entries without a subject or key identifier.
    pub(crate) skipped: usize,
}

#[derive(Deserialize)]
struct RootListBody {
    #[serde(rename = "approvedRootCertificates")]
    approved: Option<RootListCerts>,
}

#[derive(Deserialize)]
struct RootListCerts {
    certs: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct CertificatesBody {
    #[serde(rename = "approvedCertificates")]
    approved: Option<CertificatesCerts>,
}

#[derive(Deserialize)]
struct CertificatesCerts {
    certs: Option<Vec<serde_json::Value>>,
}

fn text<'a>(entry: &'a serde_json::Value, field: &str) -> Option<&'a str> {
    entry
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Reads the answer of `GET /dcl/pki/root-certificates`.
pub(crate) fn parse_root_list(body: &[u8]) -> Result<RootList, String> {
    let body: RootListBody = serde_json::from_slice(body)
        .map_err(|error| format!("the list of root certificates is not readable: {error}"))?;
    let mut list = RootList::default();
    for entry in body.approved.and_then(|a| a.certs).unwrap_or_default() {
        match (text(&entry, "subject"), text(&entry, "subjectKeyId")) {
            (Some(subject), Some(key)) => list.ids.push(CertificateId {
                subject: subject.to_owned(),
                subject_key_id: key.to_owned(),
            }),
            _ => list.skipped += 1,
        }
    }
    Ok(list)
}

/// Reads the answer of `GET /dcl/pki/certificates/{subject}/{subjectKeyId}`: the DER of every
/// certificate whose PEM can be read. Entries without readable PEM are left out.
pub(crate) fn parse_certificates(body: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let body: CertificatesBody = serde_json::from_slice(body)
        .map_err(|error| format!("a certificate entry is not readable: {error}"))?;
    let mut certificates = Vec::new();
    for entry in body.approved.and_then(|a| a.certs).unwrap_or_default() {
        if let Some(pem) = text(&entry, "pemCert") {
            certificates.extend(files::pem_certificates(pem.as_bytes()));
        }
    }
    Ok(certificates)
}

/// `text` as one path segment of a URL: everything but unreserved characters is
/// percent-encoded (the subject is base64 and may contain `/`, `+` and `=`).
pub(crate) fn path_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Entry point of the fuzz target for the list of roots: any bytes, no panic.
#[doc(hidden)]
pub fn fuzz_root_list(body: &[u8]) {
    if let Ok(list) = parse_root_list(body) {
        for id in &list.ids {
            let _ = id.is_declaration_authority();
            let _ = path_segment(&id.subject);
            let _ = path_segment(&id.subject_key_id);
        }
    }
}

/// Entry point of the fuzz target for a certificate entry: any bytes, no panic.
#[doc(hidden)]
pub fn fuzz_certificates(body: &[u8]) {
    let _ = parse_certificates(body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_list_is_read_tolerantly() {
        let body = br#"{
            "approvedRootCertificates": {
                "certs": [
                    {"subject": "QUJD", "subjectKeyId": "01:02", "future": 7},
                    {"subject": "REVG"},
                    {"subject": "", "subjectKeyId": "03"},
                    {"subject": 5, "subjectKeyId": "04"},
                    "not an object",
                    {"subject": "R0hJ", "subjectKeyId": "05:06"}
                ],
                "schemaVersion": 0
            },
            "pagination": null
        }"#;
        let list = parse_root_list(body).unwrap();
        assert_eq!(
            list.ids,
            [
                CertificateId {
                    subject: "QUJD".into(),
                    subject_key_id: "01:02".into()
                },
                CertificateId {
                    subject: "R0hJ".into(),
                    subject_key_id: "05:06".into()
                },
            ]
        );
        assert_eq!(list.skipped, 4);
    }

    #[test]
    fn an_answer_without_the_list_is_empty_and_garbage_is_an_error() {
        assert_eq!(parse_root_list(b"{}").unwrap(), RootList::default());
        assert_eq!(
            parse_root_list(br#"{"approvedRootCertificates": {}}"#).unwrap(),
            RootList::default()
        );
        assert!(parse_root_list(b"<html>").is_err());
        assert!(parse_root_list(br#"{"approvedRootCertificates": 3}"#).is_err());
        assert_eq!(parse_certificates(b"{}").unwrap(), Vec::<Vec<u8>>::new());
        assert!(parse_certificates(b"").is_err());
    }

    #[test]
    fn certificates_without_readable_pem_are_left_out() {
        let body = br#"{"approvedCertificates": {"certs": [
            {"pemCert": "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n", "subjectAsText": "CN=x"},
            {"pemCert": "no pem"},
            {"serialNumber": "1"}
        ]}}"#;
        assert_eq!(parse_certificates(body).unwrap(), [vec![1, 2, 3]]);
    }

    #[test]
    fn the_declaration_authority_is_recognised() {
        let id = CertificateId {
            subject: DECLARATION_AUTHORITY_SUBJECT.into(),
            subject_key_id: DECLARATION_AUTHORITY_KEY_ID.to_ascii_lowercase(),
        };
        assert!(id.is_declaration_authority());
        let other = CertificateId {
            subject: "QUJD".into(),
            subject_key_id: DECLARATION_AUTHORITY_KEY_ID.into(),
        };
        assert!(!other.is_declaration_authority());
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(path_segment("aZ09-._~"), "aZ09-._~");
        assert_eq!(path_segment("a/b+c=="), "a%2Fb%2Bc%3D%3D");
        assert_eq!(path_segment("01:AB"), "01%3AAB");
        assert_eq!(path_segment("ä"), "%C3%A4");
    }
}
