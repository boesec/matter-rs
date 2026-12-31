//! The fabrics the node itself is part of, under `/pairing/fabrics`: which ecosystems the
//! bridge is paired with, and taking it out of one.
//!
//! The removal is confirmed like that of an administrator of a controlled device: the query
//! repeats the vendor id and the fabric id of the entry, and an entry that is another one by
//! then is refused. What can be removed is decided behind the source, by the code that serves
//! the command line as well.

use std::net::SocketAddr;

use axum::Extension;
use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::{ApiError, AppState, peer_text};
use crate::source::{FabricConfirmation, FabricRefusal, FabricRefusalKind, NodeFabric};

fn fabric_json(fabric: &NodeFabric) -> Value {
    json!({
        "fabric_index": fabric.fabric_index,
        "vendor_id": fabric.vendor_id,
        "vendor_name": fabric.vendor_name,
        "fabric_id": format!("{:016X}", fabric.fabric_id),
        "label": fabric.label,
        "ours": fabric.ours,
    })
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// Reads a fabric id: 1 to 16 hexadecimal digits, with or without `0x`.
fn fabric_id(text: &str) -> Option<u64> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    (digits.len() <= 16 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(digits, 16).ok())
        .flatten()
}

/// The entry the query confirms; `None` when it does not name both ids.
fn confirmation(query: &str) -> Result<Option<FabricConfirmation>, ApiError> {
    let (mut vendor, mut fabric) = (None, None);
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        match pair.split_once('=') {
            Some(("vendor_id", text)) => {
                vendor = Some(text.parse::<u16>().map_err(|_| {
                    invalid("`vendor_id` must be a decimal number from 0 to 65535")
                })?);
            }
            Some(("fabric_id", text)) => {
                fabric = Some(fabric_id(text).ok_or_else(|| {
                    invalid("`fabric_id` must be the 1 to 16 hexadecimal digits of a fabric id")
                })?);
            }
            _ => {
                return Err(invalid(
                    "the query parameters are `vendor_id` and `fabric_id`",
                ));
            }
        }
    }
    Ok(vendor
        .zip(fabric)
        .map(|(vendor_id, fabric_id)| FabricConfirmation {
            vendor_id,
            fabric_id,
        }))
}

fn refused(refusal: FabricRefusal) -> Response {
    let status = match refusal.kind {
        FabricRefusalKind::NotConfirmed => StatusCode::BAD_REQUEST,
        FabricRefusalKind::Unknown => StatusCode::NOT_FOUND,
        FabricRefusalKind::Changed | FabricRefusalKind::Own => StatusCode::CONFLICT,
        FabricRefusalKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    ApiError::new(status, refusal.kind.code(), refusal.message).into_response()
}

/// The fabrics of the node, the one of its own controller included.
pub(super) async fn list(State(state): State<AppState>) -> Response {
    match state.source.fabrics().await {
        Ok(fabrics) => {
            let fabrics: Vec<Value> = fabrics.iter().map(fabric_json).collect();
            Json(json!({ "fabrics": fabrics })).into_response()
        }
        Err(refusal) => refused(refusal),
    }
}

/// Takes the node out of a fabric.
pub(super) async fn remove(
    State(state): State<AppState>,
    Path(fabric_index): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
) -> Response {
    log::info!(
        "management API: removal of the node from a fabric requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let request = fabric_index
        .parse::<u8>()
        .ok()
        .filter(|index| (1..=254).contains(index))
        .ok_or_else(|| invalid("the fabric index in the path must be a number from 1 to 254"))
        .and_then(|index| Ok((index, confirmation(uri.query().unwrap_or(""))?)));
    let (index, confirmation) = match request {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match state.source.remove_fabric(index, confirmation).await {
        Ok(removed) => Json(json!({ "removed": fabric_json(&removed) })).into_response(),
        Err(refusal) => refused(refusal),
    }
}
