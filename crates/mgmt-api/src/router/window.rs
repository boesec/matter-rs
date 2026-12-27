//! The commissioning window of the node itself, under `/pairing/window`.
//!
//! The window is a basic one: it takes the node's own pairing code, so opening it brings no
//! new code into being, and no answer or log line here holds one. The codes are handed out by
//! `GET /pairing/code` alone.

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use matter_rs_adapter_api::WindowDuration;
use matter_rs_engine::Window;
use serde_json::{Value, json};
use std::net::SocketAddr;

use super::{ApiError, AppState, MAX_BODY_BYTES, peer_text};
use crate::source::WindowRefusal;

/// The kind of a window as the API spells it; `None` for one this version has no name for.
pub(super) fn kind(window: Window) -> Option<&'static str> {
    match window {
        Window::Basic => Some("basic"),
        Window::Enhanced => Some("enhanced"),
        _ => None,
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// How long the window is asked to stay open: the `minutes` of the body, or the default
/// without a body or without the member.
fn duration(body: Result<Bytes, BytesRejection>) -> Result<WindowDuration, ApiError> {
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
            )
        } else {
            invalid("the request body cannot be read")
        }
    })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(WindowDuration::DEFAULT);
    }
    let Ok(Value::Object(body)) = serde_json::from_slice(&bytes) else {
        return Err(invalid("the request body must be a JSON object"));
    };
    match body.get("minutes") {
        None | Some(Value::Null) => Ok(WindowDuration::DEFAULT),
        Some(minutes) => minutes
            .as_u64()
            .and_then(|minutes| minutes.checked_mul(60))
            .and_then(|seconds| WindowDuration::from_seconds(seconds).ok())
            .ok_or_else(|| {
                invalid(format!(
                    "`minutes` must be a whole number from {} to {}",
                    WindowDuration::MIN_SECONDS / 60,
                    WindowDuration::MAX_SECONDS / 60
                ))
            }),
    }
}

fn unavailable(reason: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "window_unavailable",
        format!("the commissioning window was not changed: {reason}"),
    )
}

/// Opens the window. A window that is open already is replaced.
pub(super) async fn open(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let duration = match duration(body) {
        Ok(duration) => duration,
        Err(error) => return error.into_response(),
    };
    log::info!(
        "management API: commissioning window for {duration} requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    match state.source.open_window(duration).await {
        Ok(replaced) => Json(json!({
            "minutes": duration.seconds() / 60,
            "replaced": replaced,
        }))
        .into_response(),
        Err(refusal @ WindowRefusal::NoFreePlace { .. }) => ApiError::new(
            StatusCode::CONFLICT,
            "no_free_fabric",
            format!("the commissioning window was not opened: {refusal}"),
        )
        .into_response(),
        Err(WindowRefusal::Unavailable(reason)) => unavailable(&reason).into_response(),
    }
}

/// Closes the window. As on the command line it is no error when none is open.
pub(super) async fn close(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    log::info!(
        "management API: closing the commissioning window requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    match state.source.close_window().await {
        Ok(closed) => Json(json!({ "closed": closed })).into_response(),
        Err(reason) => unavailable(&reason.0).into_response(),
    }
}
