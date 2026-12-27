//! A Bluetooth radio lent by another machine (Cargo feature `ble-proxy`).
//!
//! Three routes. Two belong to whoever has the token: one opens the way in for a limited
//! time and answers with the address to give to the lending machine, once, and one closes
//! it. They are operations of the source's controller like the other routes of it.
//!
//! The third is where the lending machine connects: a WebSocket under a path that ends in
//! the secret the opening gave out. That machine has no token and need not be local, so the
//! route stands outside the gate of the others and has its own: the secret is asked of the
//! source's lent radios ([`ManagementSource::lent_radios`](crate::ManagementSource)), which
//! compare it in constant time. A request that does not present the secret of the moment
//! is answered exactly as a request for a path the API does not have, whatever else is
//! wrong with it, so that the route cannot be told from one that is not there.
//!
//! The secret is part of the path, and the path of a request is therefore never logged
//! here; [`without_secret`] removes it from the one log line of this crate that names a
//! path.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use matter_rs_ble_proxy::{Frame, Hub, Refusal, Ticket, Wire};
use serde_json::Map;

use super::controller::{answer, arguments, call};
use super::{API_PREFIX, ApiError, AppState, no_such_endpoint, peer_of, peer_text, refused};
use crate::auth::{Access, check};

/// The path, below the prefix, of the routes that open and close the way in.
pub(super) const PATH: &str = "/controller/bluetooth/proxy";

/// The path, below the prefix, a lending machine connects to.
pub(super) const CONNECT_PATH: &str = "/controller/bluetooth/proxy/{secret}";

/// The full path a lending machine connects to, without the secret that follows it after a
/// slash.
pub const LENT_RADIO_PATH: &str = "/api/v1/controller/bluetooth/proxy";

/// How long a frame may take to be taken by a client before its connection is given up.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// `path` without what follows the route of the lent radios: the secret, or an attempt at
/// it.
pub(super) fn without_secret(path: &str) -> Cow<'_, str> {
    match path
        .strip_prefix(LENT_RADIO_PATH)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(rest) if !rest.is_empty() => Cow::Owned(format!("{LENT_RADIO_PATH}/<not shown>")),
        _ => Cow::Borrowed(path),
    }
}

/// Opens the way in. The answer carries the address with the secret, which is given out
/// this once.
pub(super) async fn open(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    // Who asked is logged; the answer, which holds the secret, never is.
    log::info!(
        "management API: a way in for lent Bluetooth radios requested by {}",
        peer_text(peer.map(|Extension(ConnectInfo(peer))| peer))
    );
    let result = async { call(&state, "radio_open", arguments(body)?).await };
    answer(result.await)
}

pub(super) async fn close(State(state): State<AppState>) -> Response {
    answer(call(&state, "radio_close", Map::new()).await)
}

/// The answer to a request for a path the API does not have: the gate for reading, then
/// "no such endpoint".
fn unknown(state: &AppState, request: &Request) -> Response {
    match check(
        state.verifier.as_ref(),
        Access::Read,
        request.headers(),
        peer_of(request),
    ) {
        Ok(()) => no_such_endpoint().into_response(),
        Err(refusal) => refused(request, refusal),
    }
}

/// Where a lending machine connects. Serves every method, so that none of them is
/// answered differently from a path that does not exist.
pub(super) async fn connect(State(state): State<AppState>, request: Request) -> Response {
    debug_assert_eq!(format!("{API_PREFIX}{PATH}"), LENT_RADIO_PATH);
    let Some(hub) = state.source.lent_radios() else {
        return unknown(&state, &request);
    };
    if request.method() != Method::GET {
        return unknown(&state, &request);
    }
    let presented = request
        .uri()
        .path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let peer = peer_of(&request);
    let (mut parts, body) = request.into_parts();
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &state).await;
    let request = Request::from_parts(parts, body);
    // Asked before the secret is looked at: what is no WebSocket request learns nothing
    // about it, not even by the time the answer takes.
    let Ok(upgrade) = upgrade else {
        return unknown(&state, &request);
    };
    match hub.admit(&presented) {
        Err(Refusal::Unknown) => unknown(&state, &request),
        Err(Refusal::Full) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too_many_radios",
            "as many machines as may lend their Bluetooth radio are connected",
        )
        .into_response(),
        Ok(ticket) => {
            let limits = hub.limits();
            let largest = limits.max_text_bytes.max(limits.max_binary_bytes);
            log::info!(
                "management API: {} lends its Bluetooth radio",
                peer_text(peer)
            );
            upgrade
                .max_message_size(largest)
                .max_frame_size(largest)
                .on_upgrade(move |socket| async move {
                    carry(&hub, ticket, socket).await;
                    log::info!(
                        "management API: the Bluetooth radio lent by {} is gone",
                        peer_text(peer)
                    );
                })
        }
    }
}

/// Carries the frames of one connection between the WebSocket and the lent radios until
/// either side ends it.
async fn carry(hub: &Hub, ticket: Ticket, mut socket: WebSocket) {
    let (wire, mut remote) = Wire::pair(hub.limits());
    let pump = async move {
        loop {
            tokio::select! {
                frame = remote.from_hub.recv() => {
                    // The other side ended the connection and has said why, if it did.
                    let Some(frame) = frame else { break };
                    let last = matches!(frame, Frame::Close(_));
                    let message = match frame {
                        Frame::Text(text) => Message::Text(text.into()),
                        Frame::Binary(bytes) => Message::Binary(bytes.into()),
                        Frame::Ping => Message::Ping(Bytes::new()),
                        Frame::Pong => Message::Pong(Bytes::new()),
                        Frame::Close(close) => Message::Close(Some(CloseFrame {
                            code: close.code(),
                            reason: "".into(),
                        })),
                    };
                    // A client that does not take its frames is let go.
                    let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(message)).await;
                    if last || !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
                message = socket.recv() => {
                    let frame = match message {
                        Some(Ok(Message::Text(text))) => Frame::Text(text.as_str().to_owned()),
                        Some(Ok(Message::Binary(bytes))) => Frame::Binary(bytes.to_vec()),
                        Some(Ok(Message::Ping(_))) => Frame::Ping,
                        Some(Ok(Message::Pong(_))) => Frame::Pong,
                        // Closed, gone, or a frame the limits do not allow.
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    };
                    if remote.to_hub.send(frame).await.is_err() {
                        break;
                    }
                }
            }
        }
        // Dropping the remote end here is how the lent radios learn that the client is
        // gone.
    };
    tokio::join!(hub.serve(ticket, wire), pump);
}

#[cfg(test)]
mod tests {
    use super::{LENT_RADIO_PATH, without_secret};

    #[test]
    fn a_path_is_logged_without_the_secret() {
        for (path, shown) in [
            ("/api/v1/status", "/api/v1/status"),
            (LENT_RADIO_PATH, LENT_RADIO_PATH),
            (
                "/api/v1/controller/bluetooth/proxy/",
                "/api/v1/controller/bluetooth/proxy/",
            ),
            (
                "/api/v1/controller/bluetooth/proxy/THE-SECRET",
                "/api/v1/controller/bluetooth/proxy/<not shown>",
            ),
            (
                "/api/v1/controller/bluetooth/proxy/THE-SECRET/and/more",
                "/api/v1/controller/bluetooth/proxy/<not shown>",
            ),
            (
                "/api/v1/controller/bluetooth/proxyTHE-SECRET",
                "/api/v1/controller/bluetooth/proxyTHE-SECRET",
            ),
        ] {
            assert_eq!(without_secret(path), shown);
        }
    }
}
