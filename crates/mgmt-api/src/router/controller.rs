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
//!
//! The pairing codes of a commissioning window the controller opened on a device are the
//! answer to the request that opened it, for a caller with the token, once: no other route
//! gives them out again. That a window was asked for is logged with who asked; the answer
//! never is.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;

use std::net::SocketAddr;

use axum::Extension;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::header::{ETAG, HeaderValue, IF_MATCH, LOCATION};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::{API_PREFIX, AppState, MAX_BODY_BYTES, etag_of, if_match_names, peer_text};
use crate::source::ControllerFailure;

/// The HTTP status a failure code stands for. A code this crate does not know is a 500.
#[must_use]
pub fn status_of(code: &str) -> StatusCode {
    match code {
        // A removal that was not confirmed lacks a part of the request.
        "invalid_request" | "unsupported_version" | "confirmation_missing" => {
            StatusCode::BAD_REQUEST
        }
        "forbidden" => StatusCode::FORBIDDEN,
        "body_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "unknown_node"
        | "unknown_commissioning"
        | "unknown_admin"
        | "unknown_thread_network"
        | "unknown_group"
        | "unknown_member" => StatusCode::NOT_FOUND,
        "not_controller_mode"
        | "commissioning_in_progress"
        | "too_many_nodes"
        | "window_already_open"
        | "no_window_open"
        | "own_fabric"
        | "admin_changed"
        | "topic_taken"
        | "radio_not_enabled"
        | "thread_not_enabled"
        | "thread_name_taken"
        | "thread_radio_not_enabled"
        | "thread_radio_in_use"
        | "thread_radio_idle"
        | "thread_network_changed"
        | "groups_not_enabled"
        | "too_many_groups"
        | "group_full"
        // An update that is not the one found, a second one beside the one in progress,
        // none to cancel, or one that cannot be cancelled any more.
        | "update_not_found"
        | "update_in_progress"
        | "no_update"
        | "update_not_cancellable" => StatusCode::CONFLICT,
        "exposure_changed" => StatusCode::PRECONDITION_FAILED,
        // The request is well formed and cannot be carried out as it is: a pairing code that
        // is none, a device that needs a network the request did not name.
        // Or a dataset that is none, or one no device can join a network with.
        // Or an endpoint that serves no groups.
        "invalid_pairing_code"
        | "network_credentials_missing"
        | "invalid_dataset"
        | "no_groups_cluster" => StatusCode::UNPROCESSABLE_ENTITY,
        // A device of the controller answered and refused.
        "device_refused" | "network_refused" => StatusCode::BAD_GATEWAY,
        // Bluetooth can come back without a restart, like the controller itself.
        // The same holds for the Thread radio and its border router agent.
        "controller_unavailable"
        | "stopping"
        | "busy"
        | "bluetooth_unavailable"
        | "thread_radio_unavailable"
        | "network_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        // The controller, or a device of it, did not answer.
        "timeout" | "node_unreachable" | "device_not_found" => StatusCode::GATEWAY_TIMEOUT,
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
pub(super) fn arguments(
    body: Result<Bytes, BytesRejection>,
) -> Result<Map<String, Value>, ControllerFailure> {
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

pub(super) async fn call(
    state: &AppState,
    op: &'static str,
    arguments: Map<String, Value>,
) -> Result<Value, ControllerFailure> {
    state.source.controller(op, arguments).await
}

pub(super) fn answer(result: Result<Value, ControllerFailure>) -> Response {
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
        let mut detail = call(&state, "node", arguments).await?;
        if let Some(exposure) = detail.get_mut("exposure") {
            tag(&state, exposure);
        }
        Ok(detail)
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

/// The members of an exposure that are settings. The others say what the device has and what
/// became of its parts, and change without anybody changing a setting.
const SETTINGS: [&str; 4] = ["topic", "mirrored", "set", "bridged"];

/// The settings of an exposure, as a change names them.
fn settings(exposure: &Value) -> Map<String, Value> {
    SETTINGS
        .into_iter()
        .filter_map(|name| Some((String::from(name), exposure.get(name)?.clone())))
        .collect()
}

/// Puts the entity tag of the settings into an exposure and returns it. `None` for an answer
/// that is no object.
fn tag(state: &AppState, exposure: &mut Value) -> Option<String> {
    let settings = Value::Object(settings(exposure)).to_string();
    let etag = etag_of(state, settings.as_bytes());
    exposure
        .as_object_mut()?
        .insert(String::from("etag"), json!(etag));
    Some(etag)
}

fn set_etag(response: &mut Response, etag: Option<&str>) {
    if let Some(Ok(value)) = etag.map(HeaderValue::from_str) {
        response.headers_mut().insert(ETAG, value);
    }
}

/// An exposure as the answer, with its entity tag in the body and as the `ETag` header.
fn exposure_answer(state: &AppState, result: Result<Value, ControllerFailure>) -> Response {
    match result {
        Ok(mut exposure) => {
            let etag = tag(state, &mut exposure);
            let mut response = Json(exposure).into_response();
            set_etag(&mut response, etag.as_deref());
            response
        }
        Err(refused) => failure(refused),
    }
}

/// Asks the source for the exposure of the node.
async fn read_exposure(state: &AppState, node: &Value) -> Result<Value, ControllerFailure> {
    let mut arguments = Map::new();
    arguments.insert(String::from("node"), node.clone());
    call(state, "exposure", arguments).await
}

/// How a node is shown to the outside: its settings, its parts and the endpoints that are
/// no part.
pub(super) async fn exposure(State(state): State<AppState>, Path(node): Path<String>) -> Response {
    let result = async { read_exposure(&state, &id(&node, "the node id")?).await };
    exposure_answer(&state, result.await)
}

/// Changes how a node is shown to the outside: the members of the body are what changes,
/// the others stay; a body without any of them changes nothing. The answer is the state
/// afterwards.
///
/// An `If-Match` header names the settings the change was made for. They are compared twice:
/// here with the entity tag, which only this API knows, and then by the controller itself,
/// which is told the settings the tag stood for and compares and changes them in one step.
/// So a change that arrives in between, also one of the command line, is not lost.
pub(super) async fn expose(
    State(state): State<AppState>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let result = async {
        let mut arguments = arguments(body)?;
        let node = id(&node, "the node id")?;
        // The condition is the header; a member of this name is one the API does not know.
        arguments.remove("expected");
        if let Some(if_match) = headers.get(IF_MATCH) {
            let mut current = read_exposure(&state, &node).await?;
            let etag = tag(&state, &mut current);
            if !etag.is_some_and(|etag| if_match_names(if_match, &etag)) {
                return Err(exposure_changed(node));
            }
            arguments.insert(String::from("expected"), Value::Object(settings(&current)));
        }
        arguments.insert(String::from("node"), node);
        call(&state, "expose", arguments).await
    };
    match result.await {
        Err(refused) if refused.code == "exposure_changed" => {
            // The entity tag of the settings as they are now, as for a changed file.
            let etag = match refused.details.get("node") {
                Some(node) => read_exposure(&state, node).await.ok(),
                None => None,
            }
            .and_then(|mut current| tag(&state, &mut current));
            let mut response = failure(refused);
            set_etag(&mut response, etag.as_deref());
            response
        }
        result => exposure_answer(&state, result),
    }
}

fn exposure_changed(node: Value) -> ControllerFailure {
    let mut details = Map::new();
    details.insert(String::from("node"), node);
    ControllerFailure {
        code: String::from("exposure_changed"),
        message: String::from(
            "the settings of the node are not the version the `If-Match` header names: they \
             changed since they were read, or the service restarted. Nothing was changed; read \
             them again",
        ),
        details,
    }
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

/// Opens a commissioning window on the device of a node. The answer carries the pairing
/// codes of the window, which are given out this once.
pub(super) async fn open_window(
    State(state): State<AppState>,
    Path(node): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    // Who asked is logged; the answer, which holds the pairing codes, never is.
    log::info!(
        "management API: commissioning window on a node requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async {
        let mut arguments = arguments(body)?;
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "window_open", arguments).await
    };
    answer(result.await)
}

pub(super) async fn close_window(
    State(state): State<AppState>,
    Path(node): Path<String>,
) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "window_close", arguments).await
    };
    answer(result.await)
}

/// The firmware updates of every node: what each runs, what was found and where, the update
/// in progress and how the last one ended.
pub(super) async fn updates(State(state): State<AppState>) -> Response {
    answer(call(&state, "updates", Map::new()).await)
}

/// Asks the ledger and reads the folder of update files now: for the node the body names,
/// or for every node. Nothing is downloaded and nothing is installed.
pub(super) async fn check_updates(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let result = async { call(&state, "update_check", arguments(body)?).await };
    answer(result.await)
}

pub(super) async fn update(State(state): State<AppState>, Path(node): Path<String>) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "update_status", arguments).await
    };
    answer(result.await)
}

/// Installs the update that was found for a node. The body names the version: that is the
/// confirmation, and the source refuses any other version than the one found. The answer
/// comes when the update has begun, `202`; the update of the node shows how it goes on.
pub(super) async fn install_update(
    State(state): State<AppState>,
    Path(node): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    log::info!(
        "management API: firmware update of a node requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async {
        let mut arguments = arguments(body)?;
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "update_install", arguments).await
    };
    match result.await {
        Ok(value) => (StatusCode::ACCEPTED, Json(value)).into_response(),
        Err(refused) => failure(refused),
    }
}

pub(super) async fn cancel_update(
    State(state): State<AppState>,
    Path(node): Path<String>,
) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "update_cancel", arguments).await
    };
    answer(result.await)
}

pub(super) async fn admins(State(state): State<AppState>, Path(node): Path<String>) -> Response {
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        call(&state, "admins", arguments).await
    };
    answer(result.await)
}

/// Removes another administrator from the device of a node. The query repeats the vendor
/// id and the fabric id of the entry, as the list showed them: that is the confirmation,
/// and the source refuses a removal without it or with one the device no longer matches.
pub(super) async fn remove_admin(
    State(state): State<AppState>,
    Path((node, fabric_index)): Path<(String, String)>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
) -> Response {
    log::info!(
        "management API: removal of an administrator requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async {
        let mut arguments = Map::new();
        arguments.insert(String::from("node"), id(&node, "the node id")?);
        arguments.insert(
            String::from("fabric_index"),
            id(&fabric_index, "the fabric index")?,
        );
        for pair in uri.query().unwrap_or("").split('&') {
            match pair.split_once('=') {
                Some(("vendor_id", vendor)) => {
                    arguments.insert(String::from("vendor_id"), id(vendor, "`vendor_id`")?);
                }
                // The hexadecimal digits of the fabric id, as the list gives them.
                Some(("fabric_id", fabric)) => {
                    arguments.insert(String::from("fabric_id"), json!(fabric));
                }
                _ if pair.is_empty() => {}
                _ => {
                    return Err(invalid(
                        "the query parameters are `vendor_id` and `fabric_id`",
                    ));
                }
            }
        }
        call(&state, "admin_remove", arguments).await
    };
    answer(result.await)
}

/// The groups of the controller (Cargo feature `groups`), under `/controller/groups`.
///
/// A group is named in the path by its id or by its topic name. The key of a group is in
/// no request and no answer.
#[cfg(feature = "groups")]
pub(super) mod groups {
    use super::{
        Bytes, BytesRejection, ControllerFailure, Map, Path, Response, State, Uri, Value, answer,
        arguments, call, id, invalid, json,
    };
    use crate::router::AppState;

    /// The group a path names: a decimal number is its id, anything else its topic name.
    fn group(text: &str) -> Value {
        match text.parse::<u16>() {
            Ok(id) if id.to_string() == text => json!(id),
            _ => json!(text),
        }
    }

    fn named(name: &str) -> Map<String, Value> {
        let mut arguments = Map::new();
        arguments.insert(String::from("group"), group(name));
        arguments
    }

    /// The query of a request that has no body: `confirm`, `endpoint` and `wait_s`, each
    /// where `allowed` names it.
    fn query(
        uri: &Uri,
        allowed: &[&str],
        arguments: &mut Map<String, Value>,
    ) -> Result<(), ControllerFailure> {
        for pair in uri.query().unwrap_or("").split('&') {
            match pair.split_once('=') {
                Some((name, value)) if allowed.contains(&name) => {
                    let value = match (name, value) {
                        ("confirm", "true") => json!(true),
                        ("confirm", "false") => json!(false),
                        ("confirm", _) => {
                            return Err(invalid("`confirm` must be `true` or `false`"));
                        }
                        _ => id(value, &format!("`{name}`"))?,
                    };
                    arguments.insert(String::from(name), value);
                }
                _ if pair.is_empty() => {}
                _ => {
                    return Err(invalid(&format!(
                        "the query parameters are: {}",
                        allowed.join(", ")
                    )));
                }
            }
        }
        Ok(())
    }

    pub(in crate::router) async fn list(State(state): State<AppState>) -> Response {
        answer(call(&state, "groups", Map::new()).await)
    }

    pub(in crate::router) async fn create(
        State(state): State<AppState>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async { call(&state, "group_create", arguments(body)?).await };
        answer(result.await)
    }

    pub(in crate::router) async fn show(
        State(state): State<AppState>,
        Path(name): Path<String>,
    ) -> Response {
        answer(call(&state, "group", named(&name)).await)
    }

    pub(in crate::router) async fn change(
        State(state): State<AppState>,
        Path(name): Path<String>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async {
            let mut arguments = arguments(body)?;
            arguments.insert(String::from("group"), group(&name));
            call(&state, "group_change", arguments).await
        };
        answer(result.await)
    }

    /// Deletes a group. The query carries the confirmation, `confirm=true`: the source
    /// refuses a deletion without it.
    pub(in crate::router) async fn delete(
        State(state): State<AppState>,
        Path(name): Path<String>,
        uri: Uri,
    ) -> Response {
        let result = async {
            let mut arguments = named(&name);
            query(&uri, &["confirm", "wait_s"], &mut arguments)?;
            call(&state, "group_delete", arguments).await
        };
        answer(result.await)
    }

    pub(in crate::router) async fn add(
        State(state): State<AppState>,
        Path(name): Path<String>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async {
            let mut arguments = arguments(body)?;
            arguments.insert(String::from("group"), group(&name));
            call(&state, "group_add", arguments).await
        };
        answer(result.await)
    }

    pub(in crate::router) async fn remove(
        State(state): State<AppState>,
        Path((name, node)): Path<(String, String)>,
        uri: Uri,
    ) -> Response {
        let result = async {
            let mut arguments = named(&name);
            arguments.insert(String::from("node"), id(&node, "the node id")?);
            query(&uri, &["endpoint", "wait_s"], &mut arguments)?;
            call(&state, "group_remove", arguments).await
        };
        answer(result.await)
    }

    pub(in crate::router) async fn send(
        State(state): State<AppState>,
        Path(name): Path<String>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async {
            let mut arguments = arguments(body)?;
            arguments.insert(String::from("group"), group(&name));
            call(&state, "group_send", arguments).await
        };
        answer(result.await)
    }
}

/// The Thread networks of the controller (Cargo feature `thread`), under
/// `/controller/thread`.
///
/// The dataset of a network arrives in the body of the request that imports it and goes to
/// the source. It holds the key of the network: it is never logged, and no answer carries
/// it or a part of it.
#[cfg(feature = "thread")]
pub(super) mod thread {
    use super::{
        Bytes, BytesRejection, ConnectInfo, Extension, Map, Path, Response, SocketAddr, State, Uri,
        Value, answer, arguments, call, json, peer_text,
    };
    use crate::router::AppState;

    fn named(name: String) -> Map<String, Value> {
        let mut arguments = Map::new();
        arguments.insert(String::from("name"), json!(name));
        arguments
    }

    pub(in crate::router) async fn networks(State(state): State<AppState>) -> Response {
        answer(call(&state, "thread_networks", Map::new()).await)
    }

    pub(in crate::router) async fn network(
        State(state): State<AppState>,
        Path(name): Path<String>,
    ) -> Response {
        answer(call(&state, "thread_network", named(name)).await)
    }

    /// Takes the dataset of a network in; the answer is the network as it is known now.
    pub(in crate::router) async fn import(
        State(state): State<AppState>,
        peer: Option<Extension<ConnectInfo<SocketAddr>>>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        // Who asked is logged; the body, which holds the dataset, never is.
        log::info!(
            "management API: import of a Thread network requested by {}",
            peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
        );
        let result = async { call(&state, "thread_import", arguments(body)?).await };
        answer(result.await)
    }

    /// Forgets a network. The query says `confirm=true` where the controller asks for a
    /// confirmation; as this request took no query before, any other parameter is passed
    /// over.
    pub(in crate::router) async fn forget(
        State(state): State<AppState>,
        Path(name): Path<String>,
        uri: Uri,
    ) -> Response {
        let mut arguments = named(name);
        let confirm = uri
            .query()
            .unwrap_or("")
            .split('&')
            .find_map(|pair| pair.strip_prefix("confirm="));
        if let Some(confirm) = confirm {
            // What is neither of the two is the controller's to refuse.
            let confirm = match confirm {
                "true" => json!(true),
                "false" => json!(false),
                other => json!(other),
            };
            arguments.insert(String::from("confirm"), confirm);
        }
        answer(call(&state, "thread_forget", arguments).await)
    }

    pub(in crate::router) async fn set_default(
        State(state): State<AppState>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async { call(&state, "thread_default", arguments(body)?).await };
        answer(result.await)
    }

    pub(in crate::router) async fn routers(
        State(state): State<AppState>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async { call(&state, "thread_routers", arguments(body)?).await };
        answer(result.await)
    }
}

/// The Thread radio of this machine (Cargo feature `thread-radio`), under
/// `/controller/thread/radio`.
///
/// No body and no answer here carries a dataset: the radio is given a network by the name
/// the controller knows it under, and a network it forms goes to the controller's store
/// without passing through a request.
#[cfg(feature = "thread-radio")]
pub(super) mod thread_radio {
    use super::{
        Bytes, BytesRejection, ConnectInfo, Extension, Map, Response, SocketAddr, State, answer,
        arguments, call, peer_text,
    };
    use crate::router::AppState;

    pub(in crate::router) async fn state(State(state): State<AppState>) -> Response {
        answer(call(&state, "thread_radio", Map::new()).await)
    }

    /// What is around: the networks the radio hears and the border routers on the local
    /// network. It changes nothing.
    pub(in crate::router) async fn survey(
        State(state): State<AppState>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async { call(&state, "thread_survey", arguments(body)?).await };
        answer(result.await)
    }

    /// Forms a network; without `"confirm": true` in the body nothing is changed.
    pub(in crate::router) async fn form(
        State(state): State<AppState>,
        peer: Option<Extension<ConnectInfo<SocketAddr>>>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        log::info!(
            "management API: a new Thread network requested by {}",
            peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
        );
        let result = async { call(&state, "thread_form", arguments(body)?).await };
        answer(result.await)
    }

    pub(in crate::router) async fn join(
        State(state): State<AppState>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let result = async { call(&state, "thread_join", arguments(body)?).await };
        answer(result.await)
    }

    /// Leaves the network; without `"confirm": true` in the body nothing is changed.
    pub(in crate::router) async fn leave(
        State(state): State<AppState>,
        peer: Option<Extension<ConnectInfo<SocketAddr>>>,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        log::info!(
            "management API: leaving the Thread network requested by {}",
            peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
        );
        let result = async { call(&state, "thread_leave", arguments(body)?).await };
        answer(result.await)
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
            ("window_already_open", StatusCode::CONFLICT),
            ("no_window_open", StatusCode::CONFLICT),
            ("own_fabric", StatusCode::CONFLICT),
            ("admin_changed", StatusCode::CONFLICT),
            ("exposure_changed", StatusCode::PRECONDITION_FAILED),
            ("unknown_admin", StatusCode::NOT_FOUND),
            ("confirmation_missing", StatusCode::BAD_REQUEST),
            ("device_refused", StatusCode::BAD_GATEWAY),
            ("node_unreachable", StatusCode::GATEWAY_TIMEOUT),
            ("internal", StatusCode::INTERNAL_SERVER_ERROR),
            ("bluetooth_unavailable", StatusCode::SERVICE_UNAVAILABLE),
            ("device_not_found", StatusCode::GATEWAY_TIMEOUT),
            (
                "network_credentials_missing",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            ("network_refused", StatusCode::BAD_GATEWAY),
            ("thread_not_enabled", StatusCode::CONFLICT),
            ("thread_name_taken", StatusCode::CONFLICT),
            ("unknown_thread_network", StatusCode::NOT_FOUND),
            ("invalid_dataset", StatusCode::UNPROCESSABLE_ENTITY),
            ("thread_radio_not_enabled", StatusCode::CONFLICT),
            ("thread_radio_in_use", StatusCode::CONFLICT),
            ("thread_radio_idle", StatusCode::CONFLICT),
            ("thread_network_changed", StatusCode::CONFLICT),
            ("thread_radio_unavailable", StatusCode::SERVICE_UNAVAILABLE),
            ("groups_not_enabled", StatusCode::CONFLICT),
            ("unknown_group", StatusCode::NOT_FOUND),
            ("unknown_member", StatusCode::NOT_FOUND),
            ("too_many_groups", StatusCode::CONFLICT),
            ("group_full", StatusCode::CONFLICT),
            ("no_groups_cluster", StatusCode::UNPROCESSABLE_ENTITY),
            ("network_unavailable", StatusCode::SERVICE_UNAVAILABLE),
            ("update_not_found", StatusCode::CONFLICT),
            ("update_in_progress", StatusCode::CONFLICT),
            ("no_update", StatusCode::CONFLICT),
            ("update_not_cancellable", StatusCode::CONFLICT),
            (
                "a code of a later version",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status_of(code), status, "{code}");
        }
    }
}
