//! TLS to the broker (`mqtts://`, feature `tls`): the trusted root certificates and the rustls
//! client configuration the adapter hands to rumqttc.
//!
//! The configuration uses the `ring` provider of rustls with its default protocol versions
//! (TLS 1.2 and 1.3) and trusts either the certificates of the configured CA file (`tls_ca`)
//! or, without one, the system's root certificates. There are no client certificates and no
//! way to switch the server's certificate check off. The server name the certificate must carry
//! is the URL's host: rumqttc derives it from the broker address the adapter sets.
//!
//! PEM is parsed here with `rustls-pki-types`, never by rumqttc. Messages name the CA file but
//! never repeat its content.

use std::path::Path;
use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::{PemObject, SectionKind};

/// The rustls client configuration for `mqtts://`: the roots of the CA file `tls_ca`, or the
/// system's roots without one.
///
/// The CA file is read on every call; the adapter calls this whenever it is built, so a
/// restarted adapter picks up a renewed CA.
///
/// # Errors
///
/// A text for the configuration error: the CA file cannot be read, holds anything but
/// certificates, or a certificate cannot be used as a trust anchor; without `tls_ca`, the
/// system has no usable root certificate.
pub(crate) fn client_config(tls_ca: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let roots = match tls_ca {
        Some(path) => ca_file_roots(path)?,
        None => system_roots()?,
    };
    let config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("the TLS settings cannot be built: {error}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The `ring` crypto provider of rustls with its default cipher suites and key exchange groups.
///
/// rustls 0.23.48 marks this constructor deprecated because *ring* offers no post-quantum key
/// exchange; the provider itself is maintained and checked by rustls as before. `ring` is used on
/// purpose: the alternative provider, `aws-lc-rs`, needs a `CMake` and C toolchain for every cross
/// target and makes the binary considerably larger. Post-quantum key exchange to an MQTT broker
/// is not a goal of this adapter.
#[expect(
    deprecated,
    reason = "the ring provider is chosen deliberately; it lacks post-quantum key exchange only"
)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// The certificates of the PEM file `path` as trust anchors.
fn ca_file_roots(path: &Path) -> Result<RootCertStore, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        format!(
            "`tls_ca`: the CA file `{}` cannot be read: {error}",
            path.display()
        )
    })?;
    ca_roots(&bytes)
        .map_err(|problem| format!("`tls_ca`: the CA file `{}` {problem}", path.display()))
}

/// The certificates of a PEM text as trust anchors. The error completes the sentence "the CA
/// file `...` ..." and never repeats the text.
fn ca_roots(pem: &[u8]) -> Result<RootCertStore, String> {
    // Sections with a label rustls-pki-types does not know are skipped by its iterator; counting
    // the begin markers finds them, so that nothing but certificates passes unnoticed.
    let markers = pem
        .split(|byte| *byte == b'\n' || *byte == b'\r')
        .filter(|line| line.trim_ascii_start().starts_with(b"-----BEGIN "))
        .count();
    let mut certificates = Vec::new();
    for (index, section) in <(SectionKind, Vec<u8>)>::pem_slice_iter(pem).enumerate() {
        let (kind, der) = section.map_err(|_| {
            format!(
                "is not valid PEM (block {}); it must hold `CERTIFICATE` blocks only",
                index + 1
            )
        })?;
        if kind != SectionKind::Certificate {
            return Err(format!(
                "holds a {} block; it must hold `CERTIFICATE` blocks only",
                section_name(kind)
            ));
        }
        certificates.push(CertificateDer::from(der));
    }
    if markers > certificates.len() {
        return Err(String::from(
            "holds a PEM block of another kind; it must hold `CERTIFICATE` blocks only",
        ));
    }
    if certificates.is_empty() {
        return Err(String::from(
            "holds no `CERTIFICATE` block; it must be a PEM file with the broker's CA certificate",
        ));
    }
    let mut roots = RootCertStore::empty();
    for (index, certificate) in certificates.into_iter().enumerate() {
        roots.add(certificate).map_err(|error| {
            format!(
                "holds a certificate that cannot be used as a CA (certificate {}): {error}",
                index + 1
            )
        })?;
    }
    Ok(roots)
}

/// The label of a PEM section kind, as the begin marker spells it.
fn section_name(kind: SectionKind) -> &'static str {
    match kind {
        SectionKind::Certificate => "`CERTIFICATE`",
        SectionKind::PublicKey => "`PUBLIC KEY`",
        SectionKind::RsaPrivateKey => "`RSA PRIVATE KEY`",
        SectionKind::PrivateKey => "`PRIVATE KEY`",
        SectionKind::EcPrivateKey => "`EC PRIVATE KEY`",
        SectionKind::Crl => "`X509 CRL`",
        SectionKind::Csr => "`CERTIFICATE REQUEST`",
        SectionKind::EchConfigList => "`ECHCONFIG`",
        _ => "non-certificate",
    }
}

/// The system's root certificates.
fn system_roots() -> Result<RootCertStore, String> {
    let found = rustls_native_certs::load_native_certs();
    for error in &found.errors {
        log::warn!("a system root certificate store could not be read: {error}");
    }
    usable_roots(found.certs)
}

/// The usable certificates of `certificates` as trust anchors; an error when none is usable.
fn usable_roots(certificates: Vec<CertificateDer<'static>>) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    let (_, ignored) = roots.add_parsable_certificates(certificates);
    if ignored > 0 {
        log::debug!("{ignored} system root certificate(s) cannot be used and were skipped");
    }
    if roots.is_empty() {
        return Err(String::from(
            "`mqtts://` without `tls_ca` trusts the system's root certificates, but the system \
             has none; install them (for example the `ca-certificates` package) or name the \
             broker's CA with `tls_ca`",
        ));
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;

    use super::{ca_file_roots, ca_roots, client_config, usable_roots};

    /// Two self-signed test CAs (certificates only; their keys were never kept).
    const CA_A: &str = include_str!("../tests/fixtures/ca-a.pem");
    const CA_B: &str = include_str!("../tests/fixtures/ca-b.pem");
    /// Not a key: base64 of a short text under a private-key label.
    const KEY: &str = "-----BEGIN PRIVATE KEY-----\nbm90IGEga2V5\n-----END PRIVATE KEY-----\n";

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    /// A file in a fresh scratch directory of this test.
    fn scratch_file(test: &str, content: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("matter-rs-mqtt-tls-{}-{test}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("create the scratch directory");
        let path = directory.join("ca.pem");
        std::fs::write(&path, content).expect("write the scratch file");
        path
    }

    #[test]
    fn one_certificate_loads() {
        let roots = ca_roots(CA_A.as_bytes()).expect("one CA loads");
        assert_eq!(roots.len(), 1);
        let roots = ca_file_roots(&fixture("ca-a.pem")).expect("the file loads");
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn several_certificates_load_with_text_around_them() {
        let bundle = format!("# test bundle\n{CA_A}\nsubject=CN = matter-rs test CA b\n{CA_B}");
        let roots = ca_roots(bundle.as_bytes()).expect("two CAs load");
        assert_eq!(roots.len(), 2);
        let crlf = bundle.replace('\n', "\r\n");
        assert_eq!(ca_roots(crlf.as_bytes()).expect("CRLF loads").len(), 2);
    }

    #[test]
    fn a_key_is_refused_naming_the_file_not_the_content() {
        let path = scratch_file("key", &format!("{CA_A}{KEY}"));
        let error = ca_file_roots(&path).expect_err("a key is refused");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("`PRIVATE KEY` block"), "{error}");
        assert!(!error.contains("bm90IGEga2V5"), "{error}");
        assert!(!error.contains("MIIB"), "{error}");
    }

    #[test]
    fn unknown_blocks_and_garbage_are_refused() {
        let unknown =
            format!("{CA_A}-----BEGIN SOMETHING ELSE-----\nAAAA\n-----END SOMETHING ELSE-----\n");
        let error = ca_roots(unknown.as_bytes()).expect_err("an unknown block is refused");
        assert!(error.contains("another kind"), "{error}");

        let error = ca_roots(b"just some text\n").expect_err("text is refused");
        assert!(error.contains("no `CERTIFICATE` block"), "{error}");
        let error = ca_roots(b"").expect_err("an empty file is refused");
        assert!(error.contains("no `CERTIFICATE` block"), "{error}");

        let unterminated = "-----BEGIN CERTIFICATE-----\nc2VjcmV0LWlzaA==\n";
        let error = ca_roots(unterminated.as_bytes()).expect_err("an open block is refused");
        assert!(error.contains("not valid PEM"), "{error}");
        assert!(!error.contains("c2VjcmV0"), "{error}");

        let not_a_certificate =
            "-----BEGIN CERTIFICATE-----\nc2VjcmV0LWlzaA==\n-----END CERTIFICATE-----\n";
        let error = ca_roots(not_a_certificate.as_bytes()).expect_err("no certificate inside");
        assert!(error.contains("cannot be used as a CA"), "{error}");
        assert!(!error.contains("c2VjcmV0"), "{error}");

        let path = scratch_file("garbage", "\u{0}\u{1}binary garbage\u{ff}");
        let error = ca_file_roots(&path).expect_err("garbage is refused");
        assert!(error.contains(&path.display().to_string()), "{error}");
    }

    #[test]
    fn a_missing_file_is_refused_naming_it() {
        let path = fixture("does-not-exist.pem");
        let error = ca_file_roots(&path).expect_err("a missing file is refused");
        assert!(error.contains("cannot be read"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        let error = client_config(Some(&path)).expect_err("and so is the configuration");
        assert!(error.starts_with("`tls_ca`"), "{error}");
    }

    #[test]
    fn the_client_configuration_trusts_the_ca_file_only() {
        let config = client_config(Some(&fixture("ca-a.pem"))).expect("the configuration builds");
        assert!(!config.client_auth_cert_resolver.has_certs());
        assert!(config.alpn_protocols.is_empty());
    }

    #[test]
    fn an_empty_system_store_is_an_error() {
        let error = usable_roots(Vec::new()).expect_err("no roots, no TLS");
        assert!(error.contains("tls_ca"), "{error}");
        let garbage = vec![CertificateDer::from(b"not a certificate".to_vec())];
        assert!(usable_roots(garbage).is_err());
        let ca = CertificateDer::from_pem_slice(CA_A.as_bytes()).expect("the fixture parses");
        assert_eq!(usable_roots(vec![ca]).expect("one usable root").len(), 1);
    }
}
