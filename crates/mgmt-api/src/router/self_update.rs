//! The routes of the updates of the service itself (Cargo feature `self-update`), under
//! `/self-update`.
//!
//! Each route is one operation of the source
//! ([`ManagementSource::self_update`](crate::ManagementSource::self_update)): what it does is
//! decided behind the source, by the code that serves `matter-rs self-update` as well, so the
//! two cannot differ. All of them need the token, the state included: it names the providers
//! of the ecosystems, and a confirmation given here is what lets an update be installed.
//!
//! A refusal is answered `{ "error": <code>, "message": <text> }` with the status its code
//! stands for ([`status_of`]). A service whose node takes no updates of itself answers every
//! route but the state `409 self_update_off`; the state says why.
//!
//! No answer and no log line holds the token of an update.

use std::net::SocketAddr;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::{AppState, MAX_BODY_BYTES, peer_text};
use crate::source::SelfUpdateFailure;

/// The HTTP status a refusal code stands for. A code this crate does not know is a 500.
fn status_of(code: &str) -> StatusCode {
    match code {
        "invalid_request" => StatusCode::BAD_REQUEST,
        "body_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "unknown_offer" => StatusCode::NOT_FOUND,
        "self_update_off"
        | "update_in_progress"
        | "no_provider"
        | "confirmation_not_local"
        | "too_late" => StatusCode::CONFLICT,
        "self_update_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn failure(code: &str, message: impl Into<String>) -> SelfUpdateFailure {
    SelfUpdateFailure {
        code: String::from(code),
        message: message.into(),
    }
}

fn answer(result: Result<Value, SelfUpdateFailure>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(refused) => (
            status_of(&refused.code),
            Json(json!({ "error": refused.code, "message": refused.message })),
        )
            .into_response(),
    }
}

/// The request body as the arguments of an operation: a JSON object, or nothing at all.
fn arguments(body: Result<Bytes, BytesRejection>) -> Result<Map<String, Value>, SelfUpdateFailure> {
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            failure(
                "body_too_large",
                format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
            )
        } else {
            failure("invalid_request", "the request body cannot be read")
        }
    })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(failure(
            "invalid_request",
            "the request body must be a JSON object",
        )),
    }
}

/// The only members `arguments` may have are `allowed`; anything else is a request for
/// something this API does not do.
fn only(arguments: &Map<String, Value>, allowed: &[&str]) -> Result<(), SelfUpdateFailure> {
    match arguments
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
    {
        None => Ok(()),
        Some(_) if allowed.is_empty() => {
            Err(failure("invalid_request", "the request takes no body"))
        }
        Some(_) => Err(failure(
            "invalid_request",
            format!(
                "the request body has the member `{}` only",
                allowed.join("`, `")
            ),
        )),
    }
}

fn log_request(what: &str, peer: Option<Extension<ConnectInfo<SocketAddr>>>) {
    log::info!(
        "management API: {what} requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
}

/// What the service does about updates of itself.
pub(super) async fn state(State(state): State<AppState>) -> Response {
    answer(state.source.self_update("status", Map::new()).await)
}

/// Asks the providers now.
pub(super) async fn check(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    log_request("a check for an update of the service", peer);
    let result = async {
        only(&arguments(body)?, &[])?;
        state.source.self_update("check", Map::new()).await
    };
    answer(result.await)
}

/// Opens the window in which an offered update is installed.
pub(super) async fn allow(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    log_request("a window for an update of the service", peer);
    let result = async {
        let arguments = arguments(body)?;
        only(&arguments, &["minutes"])?;
        if arguments.get("minutes").is_some_and(|minutes| {
            minutes
                .as_u64()
                .is_none_or(|minutes| minutes > u64::from(u32::MAX))
        }) {
            return Err(failure(
                "invalid_request",
                "`minutes` must be a whole number of minutes",
            ));
        }
        state.source.self_update("allow", arguments).await
    };
    answer(result.await)
}

/// Installs the update that is offered.
pub(super) async fn install(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    log_request("the installation of an update of the service", peer);
    let result = async {
        let mut arguments = arguments(body)?;
        only(&arguments, &["version"])?;
        // The version as the state shows it: its text, or its number.
        let version = match arguments.get("version") {
            Some(Value::String(text)) if !text.is_empty() && text.len() <= 64 => text.clone(),
            Some(Value::Number(number)) if number.is_u64() => number.to_string(),
            _ => {
                return Err(failure(
                    "invalid_request",
                    "`version` must be the version of the offer, as its text or its number",
                ));
            }
        };
        arguments.insert(String::from("version"), json!(version));
        state.source.self_update("install", arguments).await
    };
    answer(result.await)
}

/// Ends what is under way and closes the window.
pub(super) async fn cancel(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    log_request("the end of an update of the service", peer);
    let result = async {
        only(&arguments(body)?, &[])?;
        state.source.self_update("cancel", Map::new()).await
    };
    answer(result.await)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::status_of;

    #[test]
    fn every_code_of_the_service_has_its_status() {
        for (code, status) in [
            ("invalid_request", StatusCode::BAD_REQUEST),
            ("unknown_offer", StatusCode::NOT_FOUND),
            ("self_update_off", StatusCode::CONFLICT),
            ("update_in_progress", StatusCode::CONFLICT),
            ("no_provider", StatusCode::CONFLICT),
            ("confirmation_not_local", StatusCode::CONFLICT),
            ("too_late", StatusCode::CONFLICT),
            ("self_update_unavailable", StatusCode::SERVICE_UNAVAILABLE),
            ("something_new", StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            assert_eq!(status_of(code), status, "{code}");
        }
    }
}
