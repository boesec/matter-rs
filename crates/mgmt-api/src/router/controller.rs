//! The routes of the controller (Cargo feature `controller`), under `/controller`.
//!
//! Each route is one operation of the source's controller
//! ([`ManagementSource::controller`](crate::ManagementSource::controller)): the handler turns
//! the path and the body into the operation's arguments, and the answer or the failure into
//! HTTP. What an operation does is decided behind the source, by the same code that serves
//! the service's command line, so the two cannot differ.
//!
//! A failure is answered `{ "error": <code>, "message": <text>, ... }` with the status its
//! code stands for ([`status_of`]). A service that runs in bridge mode answers every route
//! `409 not_controller_mode`.
//!
//! The pairing code of a commissioning arrives in a request body and goes to the source. It
//! is never logged and no answer carries it.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;

use std::net::SocketAddr;

use axum::Extension;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::header::{HeaderValue, LOCATION};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::{API_PREFIX, AppState, MAX_BODY_BYTES, peer_text};
use crate::source::ControllerFailure;

/// The HTTP status a failure code stands for. A code this crate does not know is a 500.
#[must_use]
pub fn status_of(code: &str) -> StatusCode {
    match code {
        "invalid_request" | "unsupported_version" => StatusCode::BAD_REQUEST,
        "forbidden" => StatusCode::FORBIDDEN,
        "body_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "unknown_node" | "unknown_commissioning" => StatusCode::NOT_FOUND,
        "not_controller_mode" | "commissioning_in_progress" | "too_many_nodes" => {
            StatusCode::CONFLICT
        }
        "invalid_pairing_code" => StatusCode::UNPROCESSABLE_ENTITY,
        "controller_unavailable" | "stopping" | "busy" => StatusCode::SERVICE_UNAVAILABLE,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn failure(failure: ControllerFailure) -> Response {
    let mut body = Map::new();
    // The further members first, so that none of them can replace the two that follow.
    body.extend(failure.details);
    body.insert(String::from("error"), json!(failure.code));
    body.insert(String::from("message"), json!(failure.message));
    (status_of(&failure.code), Json(Value::Object(body))).into_response()
}

fn invalid(message: &str) -> ControllerFailure {
    ControllerFailure {
        code: String::from("invalid_request"),
        message: String::from(message),
        details: Map::new(),
    }
}

/// The request body as the arguments of an operation: a JSON object, or nothing at all.
fn arguments(body: Result<Bytes, BytesRejection>) -> Result<Map<String, Value>, ControllerFailure> {
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ControllerFailure {
                code: String::from("body_too_large"),
                message: format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
                details: Map::new(),
            }
        } else {
            invalid("the request body cannot be read")
        }
    })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(invalid("the request body must be a JSON object")),
    }
}

/// An id in a path: a decimal number.
fn id(text: &str, what: &str) -> Result<Value, ControllerFailure> {
    text.parse::<u64>()
        .map(|id| json!(id))
        .map_err(|_| invalid(&format!("{what} in the path must be a decimal number")))
}

async fn call(
    state: &AppState,
    op: &'static str,
    arguments: Map<String, Value>,
) -> Result<Value, ControllerFailure> {
    state.source.controller(op, arguments).await
}

fn answer(result: Result<Value, ControllerFailure>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(refused) => failure(refused),
    }
}

pub(super) async fn state(State(state): State<AppState>) -> Response {
    answer(call(&state, "state", Map::new()).await)
}

pub(super) async fn nodes(State(state): State<AppState>) -> Response {
    answer(call(&state, "nodes", Map::new()).await)
}

pub(super) async fn node(State(state): State<AppState>, Path(node): Path<String>) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "node", arguments).await
    };
    answer(result.await)
}

pub(super) async fn discover(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let result = async { call(&state, "discover", arguments(body)?).await };
    answer(result.await)
}

/// Starts a commissioning: `202` with the commissioning as it begins and its address. It
/// goes on when the client goes away; its end is read from that address.
pub(super) async fn commission(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    // Who asked is logged; the body, which holds the pairing code, never is.
    log::info!(
        "management API: commissioning requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async { call(&state, "commission", arguments(body)?).await };
    match result.await {
        Ok(commissioning) => {
            let mut response = (StatusCode::ACCEPTED, Json(commissioning.clone())).into_response();
            if let Some(id) = commissioning["id"].as_u64()
                && let Ok(location) =
                    HeaderValue::from_str(&format!("{API_PREFIX}/controller/commissioning/{id}"))
            {
                response.headers_mut().insert(LOCATION, location);
            }
            response
        }
        Err(refused) => failure(refused),
    }
}

pub(super) async fn commissioning(
    State(state): State<AppState>,
    Path(commissioning): Path<String>,
) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(
            String::from("id"),
            id(&commissioning, "the commissioning id")?,
        );
        call(&state, "commissioning", arguments).await
    };
    answer(result.await)
}

/// Cancels a commissioning: `202` while it still runs (it ends shortly), `200` with its end
/// when it had ended already.
pub(super) async fn cancel(
    State(state): State<AppState>,
    Path(commissioning): Path<String>,
) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(
            String::from("id"),
            id(&commissioning, "the commissioning id")?,
        );
        call(&state, "cancel", arguments).await
    };
    match result.await {
        Ok(commissioning) if commissioning["state"] == "running" => {
            (StatusCode::ACCEPTED, Json(commissioning)).into_response()
        }
        other => answer(other),
    }
}

pub(super) async fn label(
    State(state): State<AppState>,
    Path(node): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let result = async {
        let mut arguments = arguments(body)?;
        if !arguments.contains_key("label") {
            return Err(invalid(
                "`label` is missing: a string, or null to clear the label",
            ));
        }
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "label", arguments).await
    };
    answer(result.await)
}

/// Removes a node: `200` when it is gone, `202` while the device is still being told. The
/// query `wait_s` says how long the answer may wait for the end.
pub(super) async fn remove(
    State(state): State<AppState>,
    Path(node): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
) -> Response {
    log::info!(
        "management API: removal of a node requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        for pair in uri.query().unwrap_or("").split('&') {
            match pair.split_once('=') {
                Some(("wait_s", seconds)) => {
                    arguments.insert(String::from("wait_s"), id(seconds, "`wait_s`")?);
                }
                _ if pair.is_empty() => {}
                _ => return Err(invalid("the only query parameter is `wait_s`")),
            }
        }
        call(&state, "remove", arguments).await
    };
    match result.await {
        Ok(removal) if removal["removed"] == false => {
            (StatusCode::ACCEPTED, Json(removal)).into_response()
        }
        other => answer(other),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::status_of;

    #[test]
    fn every_code_has_its_status() {
        for (code, status) in [
            ("invalid_request", StatusCode::BAD_REQUEST),
            ("unknown_node", StatusCode::NOT_FOUND),
            ("unknown_commissioning", StatusCode::NOT_FOUND),
            ("not_controller_mode", StatusCode::CONFLICT),
            ("commissioning_in_progress", StatusCode::CONFLICT),
            ("too_many_nodes", StatusCode::CONFLICT),
            ("invalid_pairing_code", StatusCode::UNPROCESSABLE_ENTITY),
            ("controller_unavailable", StatusCode::SERVICE_UNAVAILABLE),
            ("stopping", StatusCode::SERVICE_UNAVAILABLE),
            ("busy", StatusCode::SERVICE_UNAVAILABLE),
            ("timeout", StatusCode::GATEWAY_TIMEOUT),
            ("body_too_large", StatusCode::PAYLOAD_TOO_LARGE),
            ("storage", StatusCode::INTERNAL_SERVER_ERROR),
            ("internal", StatusCode::INTERNAL_SERVER_ERROR),
            (
                "a code of a later version",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status_of(code), status, "{code}");
        }
    }
}
