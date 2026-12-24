//! The devices file: the second file a configuration may name with `devices_file`, which holds
//! `[devices.<id>]` tables only. It is read, checked and written like the configuration file,
//! and checked as what it is: a part of the configuration that names it.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::header::{ETAG, IF_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use matter_rs_config::{
    ConfigSource, Error as ConfigError, REDACTED_PLACEHOLDER, devices_file_path, redact_secrets,
    restore_secrets,
};
use serde_json::{Value, json};

use super::{
    ApiError, AppState, Checked, body_text, diagnostics_json, display_name, etag_of,
    if_match_names, read_current,
};
use crate::config_file::{self, Current};

/// The devices file of the configuration as it is on disk: the configuration file, which the
/// devices are checked with, and the path it names.
struct Located {
    main: Current,
    path: PathBuf,
}

/// Finds the devices file the configuration names.
async fn locate(state: &AppState) -> Result<Located, ApiError> {
    let main = read_current(state).await?;
    let config_path = state.source.config_path();
    let name = display_name(config_path);
    let text = String::from_utf8_lossy(&main.bytes);
    let found = devices_file_path(&ConfigSource {
        name: &name,
        text: &text,
        directory: config_path.parent(),
        mode: None,
    });
    match found {
        Some(path) => Ok(Located { main, path }),
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_devices_file",
            format!(
                "the configuration file {name} names no devices file; set `devices_file` in it \
                 to keep devices in a file of their own"
            ),
        )),
    }
}

/// Reads the devices file, on a blocking thread; `None` when it does not exist yet. A
/// configuration may name a file that the first write creates.
async fn read_devices(path: &std::path::Path) -> Result<Option<Current>, ApiError> {
    let reading = path.to_owned();
    let result = tokio::task::spawn_blocking(move || config_file::read(&reading)).await;
    match result {
        Ok(Ok(current)) => Ok(Some(current)),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(Err(error)) => Err(ApiError::internal(
            "devices_file_unreadable",
            format!(
                "the devices file {} cannot be read: {error}",
                display_name(path)
            ),
        )),
        Err(_) => Err(ApiError::internal(
            "internal",
            "reading the devices file failed",
        )),
    }
}

/// The content of the devices file; a file that does not exist yet is an empty one.
fn bytes_of(current: Option<&Current>) -> &[u8] {
    current.map_or(&[], |current| current.bytes.as_slice())
}

pub(super) async fn get_devices_file(State(state): State<AppState>) -> Result<Response, ApiError> {
    let located = locate(&state).await?;
    let current = read_devices(&located.path).await?;
    let bytes = bytes_of(current.as_ref());
    let name = display_name(&located.path);
    let text = core::str::from_utf8(bytes).map_err(|_| {
        ApiError::internal(
            "devices_file_not_shown",
            format!("the devices file {name} is not UTF-8 text"),
        )
    })?;
    let redacted = redact_secrets(&name, text).map_err(|error| {
        let answer = ApiError::internal(
            "devices_file_not_shown",
            format!(
                "the devices file {name} is not valid TOML, so it cannot be shown without its \
                 secrets; repair it on the machine"
            ),
        );
        match &error {
            ConfigError::Invalid(report) => answer.with_diagnostics(diagnostics_json(report)),
            _ => answer,
        }
    })?;
    let etag = etag_of(&state, bytes);
    let body = json!({
        "path": name,
        "exists": current.is_some(),
        "etag": etag,
        "redacted": REDACTED_PLACEHOLDER,
        "toml": redacted.text,
        "devices": redacted.json.get("devices").cloned().unwrap_or_else(|| json!({})),
    });
    let mut response = Json(body).into_response();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(ETAG, value);
    }
    Ok(response)
}

/// Checks a devices file a client sent: puts the secrets of the current file back where the
/// text holds the placeholder, then loads the configuration file as it is on disk with the
/// text as its devices file, as the service would at its next start.
async fn check_devices(
    state: &AppState,
    text: String,
    located: &Located,
    current: Option<&Current>,
) -> Result<Checked, ApiError> {
    let checker = Arc::clone(state);
    let main_text = String::from_utf8_lossy(&located.main.bytes).into_owned();
    let mode = located.main.mode;
    let current_text = String::from_utf8_lossy(bytes_of(current)).into_owned();
    let devices_name = display_name(&located.path);
    let result = tokio::task::spawn_blocking(move || {
        let restored = match restore_secrets(&devices_name, &text, &current_text) {
            Ok(restored) => restored,
            Err(error) => return (text, Err(error)),
        };
        let config_path = checker.source.config_path();
        let name = display_name(config_path);
        let loaded = checker.source.load_config_with_devices(
            &ConfigSource {
                name: &name,
                text: &main_text,
                directory: config_path.parent(),
                mode,
            },
            &restored,
        );
        (restored, loaded)
    })
    .await;
    match result {
        Ok((text, Ok(loaded))) => Ok(Checked {
            text,
            report: loaded.report,
            valid: true,
        }),
        Ok((text, Err(ConfigError::Invalid(report)))) => Ok(Checked {
            text,
            report,
            valid: false,
        }),
        Ok((_, Err(error))) => Err(ApiError::internal(
            "internal",
            format!("the devices file cannot be checked: {error}"),
        )),
        Err(_) => Err(ApiError::internal(
            "internal",
            "checking the devices file failed",
        )),
    }
}

pub(super) async fn validate_devices_file(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let text = body_text(body)?;
    let located = locate(&state).await?;
    // Without a readable current file there is nothing to keep; a placeholder is then an
    // error of the checked text.
    let current = read_devices(&located.path).await.unwrap_or(None);
    let checked = check_devices(&state, text, &located, current.as_ref()).await?;
    Ok(Json(json!({
        "valid": checked.valid,
        "diagnostics": diagnostics_json(&checked.report),
    })))
}

pub(super) async fn put_devices_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let text = body_text(body)?;
    let Some(if_match) = headers.get(IF_MATCH) else {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "if_match_required",
            "send the entity tag of the devices file you edited in an `If-Match` header; \
             `GET /api/v1/config/devices-file` returns it as `ETag`",
        ));
    };

    let _writing = state.write.lock().await;
    let located = locate(&state).await?;
    let current = read_devices(&located.path).await?;
    let current_etag = etag_of(&state, bytes_of(current.as_ref()));
    if !if_match_names(if_match, &current_etag) {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            "devices_file_changed",
            "the devices file is not the version the `If-Match` header names: it changed since \
             it was read, or the service restarted; read it again",
        )
        .with_etag(current_etag));
    }

    let checked = check_devices(&state, text, &located, current.as_ref()).await?;
    if !checked.valid {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_devices_file",
            "the configuration is not valid with this devices file, which was not written",
        )
        .with_diagnostics(diagnostics_json(&checked.report))
        .with_etag(current_etag));
    }

    let new_etag = etag_of(&state, checked.text.as_bytes());
    let path = located.path.clone();
    let text = checked.text;
    let written = tokio::task::spawn_blocking(move || match current {
        Some(current) => config_file::replace(&path, &text, &current).map(Some),
        None => config_file::create(&path, &text).map(|()| None),
    })
    .await;
    let name = display_name(&located.path);
    let backup = match written {
        Ok(Ok(backup)) => backup,
        Ok(Err(error)) => {
            log::error!("management API: the devices file {name} cannot be written: {error}");
            return Err(ApiError::internal(
                "devices_file_not_written",
                format!(
                    "the devices file {name} cannot be written: {error}; the service needs \
                     write access to the file's directory"
                ),
            ));
        }
        Err(_) => {
            return Err(ApiError::internal(
                "internal",
                "writing the devices file failed",
            ));
        }
    };
    match &backup {
        Some(backup) => log::info!(
            "management API: devices file {name} written, previous version kept as {}",
            backup.display()
        ),
        None => log::info!("management API: devices file {name} created"),
    }

    let mut body = json!({
        "restart_required": true,
        "path": name,
        "etag": new_etag,
        "diagnostics": diagnostics_json(&checked.report),
    });
    if let Some(backup) = &backup {
        body["backup"] = json!(display_name(backup));
    }
    let mut response = Json(body).into_response();
    if let Ok(value) = HeaderValue::from_str(&new_etag) {
        response.headers_mut().insert(ETAG, value);
    }
    Ok(response)
}
