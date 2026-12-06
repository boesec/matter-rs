//! The rules of the `[management]` section beyond its schema, and the resolution of its token.

use std::net::SocketAddr;

use matter_rs_engine::Secret;
use toml::Spanned;
use toml::de::DeTable;

use super::{span_at, str_at};
use crate::diagnostic::Collector;
use crate::environment::Environment;
use crate::load::ConfigSource;
use crate::model::{ConfigFile, DEFAULT_MANAGEMENT_LISTEN};
use crate::secret::{FileSource, SecretValue};

/// A token shorter than this is reported as a warning.
const SHORT_TOKEN: usize = 16;

/// The management API as configured, with its address parsed and its token resolved.
///
/// Its [`Debug`](core::fmt::Debug) output does not contain the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementConfig {
    /// Whether the API is served.
    pub enabled: bool,
    /// The address the API listens on.
    pub listen: SocketAddr,
    /// The bearer token; `None` when the API runs without one, which the validation allows on
    /// a loopback address only.
    pub token: Option<Secret<String>>,
}

/// Checks the `[management]` section and resolves its token.
///
/// The outer `None` means the section is not usable (everything is reported); the inner `None`
/// that the file has no such section.
pub(super) fn resolve_management(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Option<ManagementConfig>> {
    if !document
        .get_ref()
        .iter()
        .any(|(key, _)| key.get_ref() == "management")
    {
        return Some(None);
    }

    // The address is read from the document, so that it is checked even when another part of
    // the file is not valid.
    let listen_span = span_at(document, &["management", "listen"]);
    let listen = match super::value_at(document, &["management", "listen"]) {
        None => DEFAULT_MANAGEMENT_LISTEN.parse::<SocketAddr>().ok(),
        Some(_) => match str_at(document, &["management", "listen"]) {
            // Not a string: the schema check has reported it.
            None => None,
            Some(text) => {
                let parsed = text.parse::<SocketAddr>().ok();
                if parsed.is_none() {
                    out.error(
                        &listen_span,
                        "`management.listen` must be an IP address with a port, such as \
                         `127.0.0.1:8080` or `[::1]:8080`",
                    );
                }
                parsed
            }
        },
    };

    let section = file?.management.as_ref()?;
    let token = match (&section.token, &section.token_file) {
        (Some(_), Some(_)) => {
            out.error(
                &span_at(document, &["management", "token_file"]),
                "`management.token` and `management.token_file` are both set; use one of them",
            );
            Err(())
        }
        (Some(token), None) => resolve_token(token, "token", document, source, environment, out),
        (None, Some(file)) => resolve_token(
            &SecretValue::File(FileSource { file: file.clone() }),
            "token_file",
            document,
            source,
            environment,
            out,
        ),
        (None, None) => Ok(None),
    };

    if let (Some(listen), Ok(None)) = (listen, &token)
        && !listen.ip().is_loopback()
    {
        out.error(
            &listen_span,
            "`management.listen` is not a loopback address, so the management API needs a \
             token: set `management.token` or `management.token_file`, or listen on \
             `127.0.0.1` or `[::1]`",
        );
        return None;
    }

    Some(Some(ManagementConfig {
        enabled: section.enabled,
        listen: listen?,
        token: token.ok()?,
    }))
}

/// Resolves the token written at `management.<key>` and checks that a client can present it.
/// `Err` when it is not usable; the reason is reported and never contains the token.
fn resolve_token(
    token: &SecretValue<String>,
    key: &str,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Result<Option<Secret<String>>, ()> {
    let span = span_at(document, &["management", key]);
    let name = format!("`management.{key}`");

    if token.is_plain()
        && let Some(mode) = source.mode
        && mode & 0o004 != 0
    {
        out.warning(
            &span,
            format!(
                "{name} is written into a file that other users can read (mode {:o}); restrict \
                 the file (chmod 600) or read the token with `{{ env = \"NAME\" }}` or \
                 `{{ file = \"PATH\" }}`",
                mode & 0o777
            ),
        );
    }

    let secret = match token.resolve(environment, source.directory) {
        Ok(secret) => secret,
        Err(error) => {
            out.error(&span, format!("{name}: {error}"));
            return Err(());
        }
    };
    // What a file or variable holds is trimmed; a token written in place is taken as it is and
    // must not need trimming.
    let text = secret.expose();
    if text.is_empty() {
        out.error(&span, format!("{name}: the token must not be empty"));
        return Err(());
    }
    if !text.chars().all(|c| c.is_ascii_graphic()) {
        out.error(
            &span,
            format!(
                "{name}: the token must consist of printable ASCII characters without spaces, \
                 so that it fits into an `Authorization` header"
            ),
        );
        return Err(());
    }
    if text.len() < SHORT_TOKEN {
        out.warning(
            &span,
            format!(
                "{name}: the token is shorter than {SHORT_TOKEN} characters; use a long random \
                 one"
            ),
        );
    }
    Ok(Some(secret))
}
