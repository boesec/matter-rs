//! Showing a configuration file without its secrets, and putting them back.
//!
//! The management API hands the configuration file out and takes an edited copy back. On the
//! way out every secret written into the file is replaced by the placeholder
//! [`REDACTED_PLACEHOLDER`] ([`redact_secrets`]); on the way in a secret that still is the
//! placeholder gets the value of the current file again ([`restore_secrets`]), so that a client
//! can change the file without ever seeing a secret.
//!
//! Both work on the text of the file, at the spans of the values, so that comments, order and
//! formatting survive. Which values are secrets is the list in [`secret_kind`]; a test compares
//! it with the secret types in the schema.

use core::ops::Range;

use serde_json::Value;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::diagnostic::Collector;
use crate::error::Error;

/// What stands in place of a secret in a redacted configuration: the TOML string `"<redacted>"`.
pub const REDACTED_PLACEHOLDER: &str = "<redacted>";

/// The placeholder as it is written into the file.
const PLACEHOLDER_LITERAL: &str = "\"<redacted>\"";

/// A configuration file without its secrets.
#[derive(Debug, Clone, PartialEq)]
pub struct RedactedConfig {
    /// The text of the file with every secret replaced by `"<redacted>"`; comments, order and
    /// formatting are those of the file.
    pub text: String,
    /// The same content as a JSON value: tables are objects, date-times are strings.
    pub json: Value,
}

/// How a value at a secret position is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretKind {
    /// The value is a secret unless it names an environment variable or a file.
    Value,
    /// A URL: a secret when it carries credentials (`user:password@`).
    UrlWithCredentials,
}

/// Whether the value at `path` is a secret.
fn secret_kind(path: &[&str]) -> Option<SecretKind> {
    match path {
        ["node", "passcode"]
        | ["node", "passcode_verifier", "verifier"]
        | ["management", "token"]
        | ["controller", "wifi", "password"]
        | ["adapters", _, "password"]
        // The environment of a program a process adapter starts.
        | ["adapters", _, "env", _] => Some(SecretKind::Value),
        ["adapters", _, "url"] => Some(SecretKind::UrlWithCredentials),
        _ => None,
    }
}

/// A value at a secret position.
struct SecretPosition<'d, 'i> {
    path: Vec<&'d str>,
    kind: SecretKind,
    value: &'d Spanned<DeValue<'i>>,
}

/// Collects the values at secret positions, in document order.
fn secret_positions<'d, 'i>(document: &'d DeTable<'i>) -> Vec<SecretPosition<'d, 'i>> {
    fn walk<'d, 'i>(
        table: &'d DeTable<'i>,
        path: &mut Vec<&'d str>,
        found: &mut Vec<SecretPosition<'d, 'i>>,
    ) {
        for (key, value) in table {
            path.push(key.get_ref().as_ref());
            if let Some(kind) = secret_kind(path) {
                found.push(SecretPosition {
                    path: path.clone(),
                    kind,
                    value,
                });
            } else if let DeValue::Table(inner) = value.get_ref() {
                // No secret position lies below another one or inside an array.
                walk(inner, path, found);
            }
            path.pop();
        }
    }
    let mut found = Vec::new();
    walk(document, &mut Vec::new(), &mut found);
    found
}

/// Whether a table is `{ env = "NAME" }` or `{ file = "PATH" }`: it says where a secret is
/// read from and is not a secret itself.
fn is_source_form(table: &DeTable<'_>) -> bool {
    let mut entries = table.iter();
    match (entries.next(), entries.next()) {
        (Some((key, value)), None) => {
            matches!(key.get_ref().as_ref(), "env" | "file")
                && matches!(value.get_ref(), DeValue::String(_))
        }
        _ => false,
    }
}

/// Whether a URL carries credentials. Anything with an `@` counts, so that a URL this check
/// does not understand is hidden rather than shown.
fn has_credentials(url: &str) -> bool {
    url.contains('@')
}

/// The spans of every scalar a secret position holds. Tables and arrays are walked rather than
/// replaced as a whole, so that nothing depends on the span of a container. `forced` is set
/// below a table that is not a source form: everything in it counts as secret.
fn secret_spans(value: &Spanned<DeValue<'_>>, forced: bool, spans: &mut Vec<Range<usize>>) {
    match value.get_ref() {
        DeValue::Table(table) => {
            if !forced && is_source_form(table) {
                return;
            }
            for (_, child) in table {
                secret_spans(child, true, spans);
            }
        }
        DeValue::Array(items) => {
            for item in items {
                secret_spans(item, true, spans);
            }
        }
        _ => spans.push(value.span()),
    }
}

/// The spans to redact in a document.
fn redaction_spans(document: &DeTable<'_>) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    for position in secret_positions(document) {
        match position.kind {
            SecretKind::Value => secret_spans(position.value, false, &mut spans),
            SecretKind::UrlWithCredentials => match position.value.get_ref() {
                DeValue::String(url) if !has_credentials(url) => {}
                // A URL with credentials, or something that is not a string at all.
                _ => secret_spans(position.value, true, &mut spans),
            },
        }
    }
    spans
}

/// Replaces `spans` of `text`; `replacement` gives the new text of each.
fn replace_spans(text: &str, mut spans: Vec<(Range<usize>, String)>) -> Option<String> {
    spans.sort_by_key(|(span, _)| span.start);
    let mut out = String::with_capacity(text.len());
    let mut position = 0;
    for (span, replacement) in spans {
        if span.start < position || span.end < span.start {
            return None;
        }
        out.push_str(text.get(position..span.start)?);
        out.push_str(&replacement);
        position = span.end;
    }
    out.push_str(text.get(position..)?);
    Some(out)
}

/// The syntax errors of `text` as a report, or its document.
fn parse<'t>(name: &str, text: &'t str) -> Result<Spanned<DeTable<'t>>, Error> {
    let (document, errors) = DeTable::parse_recoverable(text);
    if errors.is_empty() {
        return Ok(document);
    }
    let mut out = Collector::new(name, text);
    for error in errors {
        let span = error.span().unwrap_or(0..0);
        out.error(&span, error.message().trim_end().to_owned());
    }
    Err(Error::Invalid(out.into_report()))
}

/// An error about the whole file.
fn refuse(name: &str, text: &str, message: &str) -> Error {
    let mut out = Collector::new(name, text);
    out.error(&(0..0), message);
    Error::Invalid(out.into_report())
}

/// The configuration `text` with every secret written into it replaced by `"<redacted>"`.
///
/// Secrets are the setup passcode or its verifier, the management token, the broker passwords and a broker URL
/// that carries credentials. A secret that is read from an environment variable or a file
/// (`{ env = "NAME" }`, `{ file = "PATH" }`) names its source, not its value, and stays as it
/// is. `name` is the file name used in diagnostics.
///
/// # Errors
///
/// [`Error::Invalid`] with the syntax errors when `text` is not TOML: where the secrets are is
/// then unknown, so nothing of the file is shown.
pub fn redact_secrets(name: &str, text: &str) -> Result<RedactedConfig, Error> {
    const INTERNAL: &str = "the configuration cannot be shown without its secrets";

    let document = parse(name, text)?;
    let spans = redaction_spans(document.get_ref())
        .into_iter()
        .map(|span| (span, String::from(PLACEHOLDER_LITERAL)))
        .collect();
    let redacted = replace_spans(text, spans).ok_or_else(|| refuse(name, text, INTERNAL))?;

    // The redacted text is checked rather than trusted: it must parse, and no secret position
    // may hold anything but the placeholder or a source.
    let (checked, errors) = DeTable::parse_recoverable(&redacted);
    let clean = errors.is_empty()
        && redaction_spans(checked.get_ref())
            .into_iter()
            .all(|span| redacted.get(span) == Some(PLACEHOLDER_LITERAL));
    if !clean {
        return Err(refuse(name, text, INTERNAL));
    }
    let json = table_to_json(checked.get_ref());
    drop(checked);
    Ok(RedactedConfig {
        text: redacted,
        json,
    })
}

/// Puts the secrets of the `current` configuration file back into `text`, an edited copy of
/// what [`redact_secrets`] returned: every secret of `text` that is the placeholder
/// `"<redacted>"` gets the value `current` has at the same key. Everything else stays as it is,
/// so a secret that was changed, added or removed in `text` stays changed, added or removed.
///
/// A `text` that is not TOML is returned unchanged; loading it reports its syntax errors.
/// `name` is the file name used in diagnostics.
///
/// # Errors
///
/// [`Error::Invalid`] when `text` holds the placeholder where `current` has no plain value to
/// keep (a new adapter, a renamed table, a secret that is read from a variable or file). The
/// placeholder is never kept as the secret itself.
pub fn restore_secrets(name: &str, text: &str, current: &str) -> Result<String, Error> {
    let (document, errors) = DeTable::parse_recoverable(text);
    if !errors.is_empty() {
        return Ok(text.to_owned());
    }
    let (current_document, current_errors) = DeTable::parse_recoverable(current);
    let current_positions = if current_errors.is_empty() {
        secret_positions(current_document.get_ref())
    } else {
        Vec::new()
    };

    let mut out = Collector::new(name, text);
    let mut replacements = Vec::new();
    for position in secret_positions(document.get_ref()) {
        if !is_placeholder(position.value) {
            continue;
        }
        let kept = current_positions
            .iter()
            .find(|candidate| candidate.path == position.path)
            .filter(|candidate| is_scalar(candidate.value) && !is_placeholder(candidate.value))
            .and_then(|candidate| current.get(candidate.value.span()));
        match kept {
            Some(raw) => replacements.push((position.value.span(), raw.to_owned())),
            None => out.error(
                &position.value.span(),
                format!(
                    "`{}` is the placeholder `{PLACEHOLDER_LITERAL}`, but the current \
                     configuration file has no value to keep there; write the value itself",
                    position.path.join(".")
                ),
            ),
        }
    }
    if out.error_count() > 0 {
        return Err(Error::Invalid(out.into_report()));
    }
    replace_spans(text, replacements).ok_or_else(|| {
        refuse(
            name,
            text,
            "the secrets of the current configuration cannot be put back",
        )
    })
}

/// The secret positions of a document that hold the placeholder instead of a secret, with
/// their dotted key. A setup passcode is left out: it is a number, so the placeholder is
/// reported there as a value of the wrong type already.
pub(crate) fn placeholder_positions(document: &DeTable<'_>) -> Vec<(Range<usize>, String)> {
    secret_positions(document)
        .into_iter()
        .filter(|position| position.path != ["node", "passcode"])
        .filter(|position| is_placeholder(position.value))
        .map(|position| (position.value.span(), position.path.join(".")))
        .collect()
}

fn is_placeholder(value: &Spanned<DeValue<'_>>) -> bool {
    matches!(value.get_ref(), DeValue::String(text) if text.as_ref() == REDACTED_PLACEHOLDER)
}

fn is_scalar(value: &Spanned<DeValue<'_>>) -> bool {
    !matches!(value.get_ref(), DeValue::Table(_) | DeValue::Array(_))
}

/// A TOML table as a JSON object.
fn table_to_json(table: &DeTable<'_>) -> Value {
    Value::Object(
        table
            .iter()
            .map(|(key, value)| (key.get_ref().to_string(), value_to_json(value.get_ref())))
            .collect(),
    )
}

/// A TOML value as JSON. What JSON cannot hold as a number (an integer beyond 64 bits, `nan`,
/// `inf`) and date-times become strings.
fn value_to_json(value: &DeValue<'_>) -> Value {
    match value {
        DeValue::String(text) => Value::String(text.to_string()),
        DeValue::Integer(integer) => {
            let digits = integer.as_str();
            let radix = integer.radix();
            i64::from_str_radix(digits, radix)
                .map(Value::from)
                .or_else(|_| u64::from_str_radix(digits, radix).map(Value::from))
                .unwrap_or_else(|_| Value::String(digits.to_owned()))
        }
        DeValue::Float(float) => float
            .as_str()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| Value::String(float.as_str().to_owned()), Value::Number),
        DeValue::Boolean(flag) => Value::Bool(*flag),
        DeValue::Datetime(datetime) => Value::String(datetime.to_string()),
        DeValue::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| value_to_json(item.get_ref()))
                .collect(),
        ),
        DeValue::Table(table) => table_to_json(table),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{REDACTED_PLACEHOLDER, redact_secrets, restore_secrets, secret_kind};
    use crate::error::Error;

    const FILE: &str = "config.toml";

    /// A file with every kind of secret written in place, each easy to spot.
    const SECRETS: &str = "# the node
[node]
passcode = 13572468 # the setup code
discriminator = 3840

[management]
enabled = true
token = \"token-SECRET-0001\"

[adapters.home]
kind = \"mqtt\"
url = \"mqtt://user:url-SECRET-0002@broker.local\"
password = 'password-SECRET-0003'

[adapters.second]
kind = \"mqtt\"
url = \"mqtt://broker.local:1883\"
password = { env = \"MQTT_PASSWORD\" }
";

    fn redacted(text: &str) -> super::RedactedConfig {
        match redact_secrets(FILE, text) {
            Ok(redacted) => redacted,
            Err(error) => panic!("redaction failed: {error:?}"),
        }
    }

    fn messages(error: &Error) -> Vec<String> {
        match error {
            Error::Invalid(report) => report
                .diagnostics()
                .iter()
                .map(ToString::to_string)
                .collect(),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn every_secret_in_place_is_replaced_and_the_rest_is_kept() {
        let redacted = redacted(SECRETS);
        assert_eq!(
            redacted.text,
            "# the node
[node]
passcode = \"<redacted>\" # the setup code
discriminator = 3840

[management]
enabled = true
token = \"<redacted>\"

[adapters.home]
kind = \"mqtt\"
url = \"<redacted>\"
password = \"<redacted>\"

[adapters.second]
kind = \"mqtt\"
url = \"mqtt://broker.local:1883\"
password = { env = \"MQTT_PASSWORD\" }
"
        );
        let json = redacted.json.to_string();
        for secret in ["13572468", "SECRET"] {
            assert!(!redacted.text.contains(secret), "{}", redacted.text);
            assert!(!json.contains(secret), "{json}");
        }
        assert_eq!(
            redacted.json,
            json!({
                "node": { "passcode": "<redacted>", "discriminator": 3840 },
                "management": { "enabled": true, "token": "<redacted>" },
                "adapters": {
                    "home": { "kind": "mqtt", "url": "<redacted>", "password": "<redacted>" },
                    "second": {
                        "kind": "mqtt",
                        "url": "mqtt://broker.local:1883",
                        "password": { "env": "MQTT_PASSWORD" },
                    },
                },
            })
        );
    }

    #[test]
    fn secrets_are_found_in_every_notation() {
        for text in [
            // Dotted keys, another radix, multi-line and literal strings.
            "node.passcode = 0xCF_1234\nnode.discriminator = 1\n",
            "node = { passcode = 0o1234567, discriminator = 1 }\n",
            "[management]\ntoken = \"\"\"\nSECRET\nSECRET\"\"\"\n",
            "[management]\ntoken = '''SECRET'''\n",
            "management.token = \"SECRET\"\n",
            "[adapters]\nhome = { kind = \"mqtt\", url = \"mqtt://a:SECRET@b\", password = \"SECRET\" }\n",
            "[adapters.home]\n\"password\" = \"SECRET\"\n",
            // Secrets of the wrong shape are hidden all the same.
            "[node]\npasscode = \"SECRET\"\n",
            "[node]\npasscode = 1234.5678\n",
            "[node]\npasscode = [0xCF1234, \"SECRET\"]\n",
            "[node]\npasscode = { value = 1234567, env = \"SECRET\" }\n",
            "[node.passcode]\nvalue = \"SECRET\"\nnested = { deeper = [\"SECRET\"] }\n",
            "[[node.passcode]]\nvalue = \"SECRET\"\n",
            "[management]\ntoken = { env = 1234567 }\n",
            "[management]\ntoken = { file = \"a\", env = \"SECRET\" }\n",
            "[adapters.home]\nurl = [\"mqtt://a:SECRET@b\"]\n",
            "[adapters.home]\nurl = { env = \"SECRET\" }\n",
        ] {
            let redacted = redacted(text);
            let json = redacted.json.to_string();
            for secret in ["SECRET", "1234", "0xCF", "0o12"] {
                assert!(
                    !redacted.text.contains(secret),
                    "{text:?} became {:?}",
                    redacted.text
                );
                assert!(!json.contains(secret), "{text:?} became {json}");
            }
            assert!(
                redacted.text.contains(REDACTED_PLACEHOLDER),
                "{:?}",
                redacted.text
            );
        }
    }

    #[test]
    fn sources_and_other_values_are_not_redacted() {
        let text = "[node]
passcode = { file = \"/run/secrets/passcode\" }
discriminator = 3840
vendor_name = \"<redacted>\"

[management]
token_file = \"token.txt\"

[adapters.home]
kind = \"mqtt\"
url = \"mqtt://broker.local\"
username = \"matter\"
password = { env = \"MQTT_PASSWORD\" }

[devices.lamp]
kind = \"on-off-light\"
adapter = \"home\"
mapping = { source = \"hue/lamp\", password = \"not a secret position\" }
";
        assert_eq!(redacted(text).text, text);
    }

    #[test]
    fn json_holds_every_value_kind() {
        let text = "big = 0xFFFFFFFFFFFFFFFF
bigger = 99999999999999999999999
negative = -5
float = 1.5
nan = nan
flag = true
when = 2026-12-06T10:00:00Z
list = [1, \"two\", { three = 3 }]
";
        assert_eq!(
            redacted(text).json,
            json!({
                "big": u64::MAX,
                "bigger": "99999999999999999999999",
                "negative": -5,
                "float": 1.5,
                "nan": "nan",
                "flag": true,
                "when": "2026-12-06T10:00:00Z",
                "list": [1, "two", { "three": 3 }],
            })
        );
    }

    #[test]
    fn a_file_that_is_not_toml_is_not_shown() {
        let error = redact_secrets(FILE, "[node\npasscode = 13572468\n").unwrap_err();
        let messages = messages(&error);
        assert!(messages[0].starts_with("config.toml:1:"), "{messages:?}");
        assert!(
            !format!("{error:?}{messages:?}").contains("13572468"),
            "{error:?}"
        );
    }

    #[test]
    fn placeholders_get_the_current_secret_back() {
        let shown = redacted(SECRETS).text;
        assert_eq!(restore_secrets(FILE, &shown, SECRETS).unwrap(), SECRETS);

        // An edit elsewhere keeps the secrets; a changed secret stays changed.
        let edited = shown
            .replace("discriminator = 3840", "discriminator = 77")
            .replace("token = \"<redacted>\"", "token = \"a-new-token-0000\"");
        let restored = restore_secrets(FILE, &edited, SECRETS).unwrap();
        assert_eq!(
            restored,
            SECRETS
                .replace("discriminator = 3840", "discriminator = 77")
                .replace("token-SECRET-0001", "a-new-token-0000")
        );
    }

    #[test]
    fn a_placeholder_without_a_current_value_is_an_error() {
        // A renamed adapter, a secret that the current file reads from a variable, and a
        // current file that is not TOML: nothing to keep.
        let renamed =
            "[adapters.other]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = \"<redacted>\"\n";
        let from_env = "[adapters.second]\npassword = \"<redacted>\"\n";
        for (text, current) in [
            (renamed, SECRETS),
            (from_env, SECRETS),
            ("[node]\npasscode = \"<redacted>\"\n", "[node\n"),
            (
                "[node]\npasscode = \"<redacted>\"\n",
                "[node]\npasscode = \"<redacted>\"\n",
            ),
        ] {
            let error = restore_secrets(FILE, text, current).unwrap_err();
            let messages = messages(&error);
            assert_eq!(messages.len(), 1, "{messages:?}");
            assert!(
                messages[0].contains("has no value to keep there"),
                "{messages:?}"
            );
            assert!(messages[0].contains("error: `"), "{messages:?}");
        }
        let error = restore_secrets(FILE, renamed, SECRETS).unwrap_err();
        assert_eq!(
            messages(&error)[0],
            "config.toml:4:12: error: `adapters.other.password` is the placeholder \
             `\"<redacted>\"`, but the current configuration file has no value to keep there; \
             write the value itself"
        );
    }

    #[test]
    fn restoring_leaves_other_text_alone() {
        // Not TOML: returned as it is, for the loader to report.
        assert_eq!(
            restore_secrets(FILE, "[node\n", SECRETS).unwrap(),
            "[node\n"
        );
        // The placeholder outside a secret position is ordinary text.
        let text = "[node]\npasscode = 1\nvendor_name = \"<redacted>\"\n";
        assert_eq!(restore_secrets(FILE, text, SECRETS).unwrap(), text);
    }

    /// The paths of the schema whose values are secrets: every property that refers to one of
    /// the secret types.
    fn secret_paths_of_the_schema() -> Vec<Vec<String>> {
        fn walk(
            root: &Value,
            schema: &Value,
            path: &mut Vec<String>,
            found: &mut Vec<Vec<String>>,
        ) {
            let reference = schema.get("$ref").and_then(Value::as_str);
            if let Some(name) = reference.and_then(|r| r.strip_prefix("#/$defs/")) {
                if name.starts_with("Secret") {
                    found.push(path.clone());
                    return;
                }
                walk(root, &root["$defs"][name], path, found);
                return;
            }
            for keyword in ["oneOf", "anyOf"] {
                for branch in schema
                    .get(keyword)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    walk(root, branch, path, found);
                }
            }
            if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
                for (key, property) in properties {
                    path.push(key.clone());
                    walk(root, property, path, found);
                    path.pop();
                }
            }
            if let Some(additional) = schema.get("additionalProperties").filter(|a| a.is_object()) {
                path.push(String::from("*"));
                walk(root, additional, path, found);
                path.pop();
            }
        }
        let schema = crate::schema::config_schema();
        let mut found = Vec::new();
        walk(&schema, &schema, &mut Vec::new(), &mut found);
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn every_secret_of_the_schema_is_redacted() {
        let paths = secret_paths_of_the_schema();
        for expected in [&["node", "passcode"][..], &["management", "token"][..]] {
            assert!(
                paths.iter().any(|path| path == expected),
                "{expected:?} is not a secret in the schema: {paths:?}"
            );
        }
        #[cfg(feature = "adapter-mqtt")]
        assert!(
            paths
                .iter()
                .any(|path| path == &["adapters", "*", "password"]),
            "{paths:?}"
        );
        #[cfg(feature = "adapter-process")]
        assert!(
            paths
                .iter()
                .any(|path| path == &["adapters", "*", "env", "*"]),
            "{paths:?}"
        );
        for path in &paths {
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            assert_eq!(
                secret_kind(&path),
                Some(super::SecretKind::Value),
                "{path:?} is a secret in the schema but not in the redaction list"
            );
        }
    }
}
