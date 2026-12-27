//! The rules of the `[node]` section beyond its schema: the setup credentials, what the product
//! says about itself, and the attestation credentials read from files.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use matter_rs_engine::{Attestation, PasscodeVerifier, ProductDetails, Secret, SetupCredentials};
use serde::Deserialize;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{span_at, value_at};
use crate::diagnostic::Collector;
use crate::environment::Environment;
use crate::load::ConfigSource;
use crate::model::{ConfigFile, DEFAULT_VENDOR_ID, NodeAttestationSection, NodeSection};
use crate::passcode::{TEST_PASSCODE, check_passcode};
use crate::secret::SecretValue;

/// The permission bit that lets every user of the machine read a file.
const OTHERS_READ: u32 = 0o004;

/// What the rules make of the `[node]` section beyond the keys that are taken as they are.
pub(super) struct ResolvedNode {
    pub(super) setup: SetupCredentials,
    pub(super) product: ProductDetails,
    pub(super) attestation: Attestation,
}

/// Applies the rules of the section. `None` when a part is not usable; everything that is wrong
/// is reported.
pub(super) fn resolve_node(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<ResolvedNode> {
    let setup = resolve_setup(file, document, source, environment, out);
    let node = &file?.node;
    let product = resolve_product(node, document, out);
    let attestation = resolve_attestation(node, document, environment, out);
    Some(ResolvedNode {
        setup: setup?,
        product: product?,
        attestation: attestation?,
    })
}

/// The setup credentials of the node: the passcode or its verifier, exactly one of them.
/// `None` when neither is usable; the reason is reported.
fn resolve_setup(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<SetupCredentials> {
    // Without the section there is nothing to say about its keys; the structure check has
    // reported it.
    let node = value_at(document, &["node"])?;
    let DeValue::Table(_) = node.get_ref() else {
        return None;
    };
    let has_passcode = value_at(document, &["node", "passcode"]).is_some();
    let has_verifier = value_at(document, &["node", "passcode_verifier"]).is_some();
    match (has_passcode, has_verifier) {
        (false, false) => {
            out.error(
                &node.span(),
                "missing required key `passcode` in `[node]` (or `[node.passcode_verifier]`, for \
                 a node that is not to know its passcode)",
            );
            None
        }
        (true, true) => {
            out.error(
                &span_at(document, &["node", "passcode_verifier"]),
                "`node.passcode` and `node.passcode_verifier` are both set; use one of them",
            );
            None
        }
        (true, false) => {
            resolve_passcode(file, document, source, environment, out).map(SetupCredentials::from)
        }
        (false, true) => {
            resolve_verifier(file?, document, source, environment, out).map(SetupCredentials::from)
        }
    }
}

/// Warns about a secret that is written into a configuration file others can read.
fn warn_about_plain<T>(
    secret: &SecretValue<T>,
    path: &[&str],
    what: &str,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    out: &mut Collector<'_>,
) {
    if secret.is_plain()
        && let Some(mode) = source.mode
        && mode & OTHERS_READ != 0
    {
        out.warning(
            &span_at(document, path),
            format!(
                "`{}` is written into a file that other users can read (mode {:o}); restrict \
                 the file (chmod 600) or read the {what} with `{{ env = \"NAME\" }}` or \
                 `{{ file = \"PATH\" }}`",
                path.join("."),
                mode & 0o777
            ),
        );
    }
}

/// Resolves the passcode, checks it against the rules of the specification and warns about the
/// test passcode and about a plain passcode in a file others can read.
fn resolve_passcode(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Secret<u32>> {
    const PATH: [&str; 2] = ["node", "passcode"];
    let span = span_at(document, &PATH);
    let secret: SecretValue<u32> = match file {
        Some(file) => file.node.passcode.clone()?,
        // Without a valid file, read the value on its own: it is an inline value whose span
        // covers exactly its text.
        None => {
            let value = value_at(document, &PATH)?;
            let text = source.text.get(value.span())?;
            let deserializer = toml::de::ValueDeserializer::parse(text).ok()?;
            SecretValue::deserialize(deserializer).ok()?
        }
    };
    warn_about_plain(&secret, &PATH, "passcode", document, source, out);

    match secret.resolve(environment, source.directory) {
        Ok(passcode) => {
            let value = *passcode.expose();
            match check_passcode(value) {
                Ok(()) if value == TEST_PASSCODE => out.warning(
                    &span,
                    "`node.passcode` is the well-known test passcode; anybody who knows it can \
                     commission this node",
                ),
                Ok(()) => {}
                Err(error) => {
                    out.error(&span, format!("`node.passcode`: {error}"));
                    return None;
                }
            }
            Some(passcode)
        }
        Err(error) => {
            out.error(&span, format!("`node.passcode`: {error}"));
            None
        }
    }
}

/// Resolves the passcode verifier and checks it. No message contains anything of it.
fn resolve_verifier(
    file: &ConfigFile,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<PasscodeVerifier> {
    const TABLE: [&str; 2] = ["node", "passcode_verifier"];
    const VERIFIER: [&str; 3] = ["node", "passcode_verifier", "verifier"];
    const SALT: [&str; 3] = ["node", "passcode_verifier", "salt"];

    let section = file.node.passcode_verifier.as_ref()?;
    warn_about_plain(
        &section.verifier,
        &VERIFIER,
        "verifier",
        document,
        source,
        out,
    );
    let verifier = match section.verifier.resolve(environment, source.directory) {
        Ok(text) => STANDARD.decode(text.expose()).ok().map(Secret::new),
        Err(error) => {
            out.error(
                &span_at(document, &VERIFIER),
                format!("`{}`: {error}", VERIFIER.join(".")),
            );
            return None;
        }
    };
    let salt = STANDARD.decode(section.salt.trim()).ok();
    for (missing, path) in [(verifier.is_none(), &VERIFIER), (salt.is_none(), &SALT)] {
        if missing {
            out.error(
                &span_at(document, path),
                format!("`{}` is not base64 text", path.join(".")),
            );
        }
    }
    let verifier = PasscodeVerifier {
        verifier: verifier?,
        salt: salt?,
        iterations: section.iterations,
    };
    let checked = verifier
        .check()
        .map_err(String::from)
        .and_then(|()| environment.check_setup(&verifier.clone().into()));
    match checked {
        Ok(()) => Some(verifier),
        Err(reason) => {
            out.error(
                &span_at(document, &TABLE),
                format!("`{}`: {reason}", TABLE.join(".")),
            );
            None
        }
    }
}

/// What the product says about itself, with the rules the schema cannot express. `None` when a
/// value is refused.
fn resolve_product(
    node: &NodeSection,
    document: &Spanned<DeTable<'_>>,
    out: &mut Collector<'_>,
) -> Option<ProductDetails> {
    let errors = out.error_count();
    // The schema counts characters, Matter counts bytes.
    for (key, value, max) in [
        ("hardware_version_string", &node.hardware_version_string, 64),
        ("manufacturing_date", &node.manufacturing_date, 16),
        ("part_number", &node.part_number, 32),
        ("product_url", &node.product_url, 256),
        ("product_label", &node.product_label, 64),
    ] {
        if let Some(value) = value
            && value.len() > max
        {
            out.error(
                &span_at(document, &["node", key]),
                format!(
                    "`node.{key}` takes {} bytes; Matter allows {max}",
                    value.len()
                ),
            );
        }
    }
    if let Some(date) = &node.manufacturing_date
        && !starts_with_date(date)
    {
        out.error(
            &span_at(document, &["node", "manufacturing_date"]),
            "`node.manufacturing_date` must start with a date as YYYYMMDD, such as `20261224`; \
             up to 8 characters of the vendor's own may follow",
        );
    }
    if let Some(url) = &node.product_url
        && !(url.strip_prefix("https://").is_some_and(|rest| {
            !rest.is_empty() && rest.chars().all(|character| character.is_ascii_graphic())
        }))
    {
        out.error(
            &span_at(document, &["node", "product_url"]),
            "`node.product_url` must be an `https://` address without spaces",
        );
    }
    (out.error_count() == errors).then(|| ProductDetails {
        hardware_version: node.hardware_version,
        hardware_version_string: node.hardware_version_string.clone(),
        manufacturing_date: node.manufacturing_date.clone(),
        part_number: node.part_number.clone(),
        product_url: node.product_url.clone(),
        product_label: node.product_label.clone(),
    })
}

/// Whether the first eight characters are a day of the calendar, `YYYYMMDD`.
fn starts_with_date(text: &str) -> bool {
    let Some(date) = text
        .get(..8)
        .filter(|date| date.bytes().all(|byte| byte.is_ascii_digit()))
    else {
        return false;
    };
    let number = |range: core::ops::Range<usize>| date[range].parse::<u32>().unwrap_or(0);
    let (year, month, day) = (number(0..4), number(4..6), number(6..8));
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// The attestation credentials: those of the files `[node.attestation]` names, or the test
/// credentials without the section. `None` when the files are not usable.
fn resolve_attestation(
    node: &NodeSection,
    document: &Spanned<DeTable<'_>>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Attestation> {
    let Some(section) = &node.attestation else {
        if node.vendor_id != DEFAULT_VENDOR_ID {
            out.warning(
                &span_at(document, &["node", "vendor_id"]),
                format!(
                    "`node.vendor_id` is {:#06X}, but without `[node.attestation]` the node \
                     attests with the test credentials of vendor {DEFAULT_VENDOR_ID:#06X}; \
                     commissioners will refuse it or warn about it",
                    node.vendor_id
                ),
            );
        }
        return Some(Attestation::Test);
    };
    let NodeAttestationSection {
        certification_declaration,
        pai,
        dac,
        dac_key,
    } = section;
    let mut read = |key: &str, path: &Path| read_credential(key, path, document, environment, out);
    // All four are read before any is given up, so that one run reports every file.
    let cd = read("certification_declaration", certification_declaration);
    let pai = read("pai", pai);
    let dac = read("dac", dac);
    let key = read("dac_key", dac_key).map(Secret::new);

    if key.is_some()
        && let Some(mode) = environment.file_mode(dac_key)
        && mode & OTHERS_READ != 0
    {
        out.warning(
            &span_at(document, &["node", "attestation", "dac_key"]),
            format!(
                "`node.attestation.dac_key`: other users can read the private key `{}` (mode \
                 {:o}); restrict the file (chmod 600)",
                dac_key.display(),
                mode & 0o777
            ),
        );
    }

    let attestation = Attestation::Files {
        cd: cd?,
        pai: pai?,
        dac: dac?,
        dac_key: key?,
    };
    match environment.check_attestation(node.vendor_id, node.product_id, &attestation) {
        Ok(()) => Some(attestation),
        Err(reason) => {
            out.error(
                &span_at(document, &["node", "attestation"]),
                format!("`node.attestation`: {reason}"),
            );
            None
        }
    }
}

/// Reads one file of `[node.attestation]`.
fn read_credential(
    key: &str,
    path: &Path,
    document: &Spanned<DeTable<'_>>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Vec<u8>> {
    let span = span_at(document, &["node", "attestation", key]);
    if !path.is_absolute() {
        out.error(
            &span,
            format!(
                "`node.attestation.{key}` must be an absolute path, not `{}`",
                path.display()
            ),
        );
        return None;
    }
    match environment.read_credential_file(path) {
        Ok(content) => Some(content),
        Err(error) => {
            out.error(
                &span,
                format!(
                    "`node.attestation.{key}`: the file `{}` cannot be read: {error}",
                    path.display()
                ),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::starts_with_date;

    #[test]
    fn a_manufacturing_date_starts_with_a_day_of_the_calendar() {
        for valid in ["20261224", "20240229", "20000229", "20261224LINE-7"] {
            assert!(starts_with_date(valid), "{valid}");
        }
        for invalid in [
            "2026-12-24",
            "20261324",
            "20260230",
            "20250229",
            "19000229",
            "20260100",
            "2026122",
            "2026122\u{e4}",
            "",
        ] {
            assert!(!starts_with_date(invalid), "{invalid}");
        }
    }
}
