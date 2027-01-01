//! The routes of the management API and their handlers.
//!
//! One table ([`table`]) lists every route with its method, its demand on the caller and its
//! handler. The router is built from it and [`routes`] reports it, so the two cannot differ;
//! the `OpenAPI` document is compared with [`routes`] by a test.

use std::hash::{BuildHasher, RandomState};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::header::{
    CACHE_CONTROL, ETAG, HeaderName, HeaderValue, IF_MATCH, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post, put};
use matter_rs_adapter_api::{Health, NodeState};
use matter_rs_config::{
    ConfigSource, Diagnostic, Error as ConfigError, REDACTED_PLACEHOLDER, Report, Severity,
    config_schema, mapping_schemas, redact_secrets, restore_secrets,
};
use matter_rs_engine::Secret;
use serde_json::{Value, json};

pub use crate::auth::Access;
use crate::auth::{Refusal, TokenVerifier, check};
use crate::config_file::{self, Current};
use crate::source::{ManagementSource, ReloadReport, ReloadResult};
#[cfg(feature = "ble-proxy")]
pub use radio::LENT_RADIO_PATH;

#[cfg(feature = "controller")]
mod controller;
mod devices_file;
mod fabrics;
#[cfg(feature = "ble-proxy")]
mod radio;
#[cfg(feature = "self-update")]
mod self_update;
mod window;

/// The path prefix of every route.
pub const API_PREFIX: &str = "/api/v1";

/// The largest request body the API reads, in bytes (256 KiB). A larger one is answered 413.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// One route of the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The HTTP method.
    pub method: Method,
    /// The full path, with the prefix.
    pub path: String,
    /// What the route demands of its caller.
    pub access: Access,
}

/// What every handler shares.
pub(crate) struct Shared {
    source: Arc<dyn ManagementSource>,
    pub(crate) verifier: Option<TokenVerifier>,
    /// The key of the entity tags. An entity tag is a hash of the configuration file including
    /// its secrets; hashed with a key that never leaves the process it tells a client whether
    /// the file changed and nothing about what is in it.
    etag_key: RandomState,
    /// Held while the configuration file is compared and replaced, so that two writes cannot
    /// interleave.
    write: tokio::sync::Mutex<()>,
}

pub(crate) type AppState = Arc<Shared>;

/// One row of the route table.
struct Entry {
    path: &'static str,
    method: Method,
    access: Access,
    handler: MethodRouter<AppState>,
}

/// The route table: the one place that says what the API serves.
fn table() -> Vec<Entry> {
    let entry = |path, method, access, handler| Entry {
        path,
        method,
        access,
        handler,
    };
    #[cfg_attr(not(feature = "controller"), allow(unused_mut))]
    let mut table = vec![
        entry("/status", Method::GET, Access::Read, get(status)),
        entry("/devices", Method::GET, Access::Read, get(devices)),
        entry("/pairing", Method::GET, Access::Read, get(pairing)),
        entry(
            "/pairing/code",
            Method::GET,
            Access::Token,
            get(pairing_code),
        ),
        entry(
            "/pairing/window",
            Method::POST,
            Access::Token,
            post(window::open),
        ),
        entry(
            "/pairing/window",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(window::close),
        ),
        // Who the node is paired with says which ecosystems its owner uses, so the list needs
        // the token like the removal does.
        entry(
            "/pairing/fabrics",
            Method::GET,
            Access::Token,
            get(fabrics::list),
        ),
        entry(
            "/pairing/fabrics/{fabric_index}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(fabrics::remove),
        ),
        entry("/config", Method::GET, Access::Read, get(get_config)),
        entry("/config", Method::PUT, Access::Token, put(put_config)),
        entry(
            "/config/validate",
            Method::POST,
            Access::Read,
            post(validate_config),
        ),
        entry(
            "/config/reload",
            Method::POST,
            Access::Token,
            post(reload_config),
        ),
        entry("/config/schema", Method::GET, Access::Read, get(schema)),
        entry(
            "/config/devices-file",
            Method::GET,
            Access::Read,
            get(devices_file::get_devices_file),
        ),
        entry(
            "/config/devices-file",
            Method::PUT,
            Access::Token,
            put(devices_file::put_devices_file),
        ),
        entry(
            "/config/devices-file/validate",
            Method::POST,
            Access::Read,
            post(devices_file::validate_devices_file),
        ),
    ];
    // The controller. Its state and the list of its nodes follow the rule of `/devices`;
    // whatever shows what a device reported, looks for devices or changes something needs
    // the token.
    #[cfg(feature = "controller")]
    table.extend([
        entry(
            "/controller",
            Method::GET,
            Access::Read,
            get(controller::state),
        ),
        entry(
            "/controller/nodes",
            Method::GET,
            Access::Read,
            get(controller::nodes),
        ),
        entry(
            "/controller/nodes/{node}",
            Method::GET,
            Access::Token,
            get(controller::node),
        ),
        entry(
            "/controller/nodes/{node}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::remove),
        ),
        entry(
            "/controller/nodes/{node}/label",
            Method::PUT,
            Access::Token,
            put(controller::label),
        ),
        entry(
            "/controller/nodes/{node}/exposure",
            Method::GET,
            Access::Token,
            get(controller::exposure),
        ),
        entry(
            "/controller/nodes/{node}/exposure",
            Method::PATCH,
            Access::Token,
            axum::routing::patch(controller::expose),
        ),
        entry(
            "/controller/nodes/{node}/window",
            Method::POST,
            Access::Token,
            post(controller::open_window),
        ),
        entry(
            "/controller/nodes/{node}/window",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::close_window),
        ),
        entry(
            "/controller/nodes/{node}/admins",
            Method::GET,
            Access::Token,
            get(controller::admins),
        ),
        entry(
            "/controller/nodes/{node}/admins/{fabric_index}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::remove_admin),
        ),
        // Firmware updates. Asking the ledger reaches out to the internet and an installation
        // changes a device for good, so all of it needs the token.
        entry(
            "/controller/updates",
            Method::GET,
            Access::Token,
            get(controller::updates),
        ),
        entry(
            "/controller/updates/check",
            Method::POST,
            Access::Token,
            post(controller::check_updates),
        ),
        entry(
            "/controller/nodes/{node}/update",
            Method::GET,
            Access::Token,
            get(controller::update),
        ),
        entry(
            "/controller/nodes/{node}/update",
            Method::POST,
            Access::Token,
            post(controller::install_update),
        ),
        entry(
            "/controller/nodes/{node}/update",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::cancel_update),
        ),
        entry(
            "/controller/discover",
            Method::POST,
            Access::Token,
            post(controller::discover),
        ),
        entry(
            "/controller/commissioning",
            Method::POST,
            Access::Token,
            post(controller::commission),
        ),
        entry(
            "/controller/commissioning/{id}",
            Method::GET,
            Access::Token,
            get(controller::commissioning),
        ),
        entry(
            "/controller/commissioning/{id}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::cancel),
        ),
    ]);
    // The Thread networks of the controller. Their names and ids are what every border
    // router announces, and all the same none of it is given out without the token.
    #[cfg(feature = "thread")]
    table.extend([
        entry(
            "/controller/thread/networks",
            Method::GET,
            Access::Token,
            get(controller::thread::networks),
        ),
        entry(
            "/controller/thread/networks",
            Method::POST,
            Access::Token,
            post(controller::thread::import),
        ),
        entry(
            "/controller/thread/networks/{name}",
            Method::GET,
            Access::Token,
            get(controller::thread::network),
        ),
        entry(
            "/controller/thread/networks/{name}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::thread::forget),
        ),
        entry(
            "/controller/thread/default",
            Method::PUT,
            Access::Token,
            put(controller::thread::set_default),
        ),
        entry(
            "/controller/thread/border-routers",
            Method::POST,
            Access::Token,
            post(controller::thread::routers),
        ),
    ]);
    // The groups of the controller: what they are, and the commands for them. All of it
    // changes devices or says which devices there are, so all of it needs the token.
    #[cfg(feature = "groups")]
    table.extend([
        entry(
            "/controller/groups",
            Method::GET,
            Access::Token,
            get(controller::groups::list),
        ),
        entry(
            "/controller/groups",
            Method::POST,
            Access::Token,
            post(controller::groups::create),
        ),
        entry(
            "/controller/groups/{group}",
            Method::GET,
            Access::Token,
            get(controller::groups::show),
        ),
        entry(
            "/controller/groups/{group}",
            Method::PATCH,
            Access::Token,
            axum::routing::patch(controller::groups::change),
        ),
        entry(
            "/controller/groups/{group}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::groups::delete),
        ),
        entry(
            "/controller/groups/{group}/members",
            Method::POST,
            Access::Token,
            post(controller::groups::add),
        ),
        entry(
            "/controller/groups/{group}/members/{node}",
            Method::DELETE,
            Access::Token,
            axum::routing::delete(controller::groups::remove),
        ),
        entry(
            "/controller/groups/{group}/send",
            Method::POST,
            Access::Token,
            post(controller::groups::send),
        ),
    ]);
    // The Thread radio of this machine: its state, what is around it, and the three requests
    // that change its network.
    #[cfg(feature = "thread-radio")]
    table.extend([
        entry(
            "/controller/thread/radio",
            Method::GET,
            Access::Token,
            get(controller::thread_radio::state),
        ),
        entry(
            "/controller/thread/radio/survey",
            Method::POST,
            Access::Token,
            post(controller::thread_radio::survey),
        ),
        entry(
            "/controller/thread/radio/form",
            Method::POST,
            Access::Token,
            post(controller::thread_radio::form),
        ),
        entry(
            "/controller/thread/radio/join",
            Method::POST,
            Access::Token,
            post(controller::thread_radio::join),
        ),
        entry(
            "/controller/thread/radio/leave",
            Method::POST,
            Access::Token,
            post(controller::thread_radio::leave),
        ),
    ]);
    // The updates of the service itself. The state names the providers of the ecosystems,
    // and the rest confirms, starts or ends an installation: all of it needs the token.
    #[cfg(feature = "self-update")]
    table.extend([
        entry(
            "/self-update",
            Method::GET,
            Access::Token,
            get(self_update::state),
        ),
        entry(
            "/self-update/check",
            Method::POST,
            Access::Token,
            post(self_update::check),
        ),
        entry(
            "/self-update/allow",
            Method::POST,
            Access::Token,
            post(self_update::allow),
        ),
        entry(
            "/self-update/install",
            Method::POST,
            Access::Token,
            post(self_update::install),
        ),
        entry(
            "/self-update/cancel",
            Method::POST,
            Access::Token,
            post(self_update::cancel),
        ),
    ]);
    // The way in for machines that lend their Bluetooth radio is opened and closed by
    // whoever has the token. The route they connect to is not in this table: it has a gate
    // of its own ([`radio`]).
    #[cfg(feature = "ble-proxy")]
    table.extend([
        entry(radio::PATH, Method::POST, Access::Token, post(radio::open)),
        entry(
            radio::PATH,
            Method::DELETE,
            Access::Token,
            axum::routing::delete(radio::close),
        ),
    ]);
    table
}

/// Every route the API serves, in the order of the documentation.
#[must_use]
pub fn routes() -> Vec<Route> {
    #[cfg_attr(not(feature = "ble-proxy"), allow(unused_mut))]
    let mut routes: Vec<Route> = table()
        .into_iter()
        .map(|entry| Route {
            method: entry.method,
            path: format!("{API_PREFIX}{}", entry.path),
            access: entry.access,
        })
        .collect();
    #[cfg(feature = "ble-proxy")]
    routes.push(Route {
        method: Method::GET,
        path: format!("{API_PREFIX}{}", radio::CONNECT_PATH),
        access: Access::Secret,
    });
    routes
}

/// The router of the management API over `source`.
///
/// With a `token` every request must present it. Without one, routes with [`Access::Token`]
/// answer 403 and the others are open to local clients; serve such a router on a loopback
/// address only ([`Server`](crate::Server) refuses anything else).
///
/// Serve it with connection information (`into_make_service_with_connect_info::<SocketAddr>`),
/// as [`Server`](crate::Server) does: the peer address is checked when there is no token and
/// named in the log.
pub fn router(source: Arc<dyn ManagementSource>, token: Option<Secret<String>>) -> Router {
    build(source, token, |router, _| router)
}

/// The router of the management API over `source` that also serves the static `site` next to
/// the API; see [`router`] for the API and [`Site`](crate::Site) for who may fetch the site.
#[cfg(feature = "site")]
pub fn router_with_site(
    source: Arc<dyn ManagementSource>,
    token: Option<Secret<String>>,
    site: crate::site::Site,
) -> Router {
    build(source, token, |router, state| {
        crate::site::mount(router, state, site)
    })
}

/// Builds the router. `extend` adds routes that pass their own gate instead of the one for
/// reading.
fn build(
    source: Arc<dyn ManagementSource>,
    token: Option<Secret<String>>,
    extend: impl FnOnce(Router<AppState>, &AppState) -> Router<AppState>,
) -> Router {
    let state: AppState = Arc::new(Shared {
        source,
        verifier: token.map(TokenVerifier::new),
        etag_key: RandomState::new(),
        write: tokio::sync::Mutex::new(()),
    });
    let gate =
        |access: Access| middleware::from_fn_with_state((Arc::clone(&state), access), authorize);

    let mut api: Router<AppState> = Router::new();
    for entry in table() {
        // The gate wraps the handler itself, so no route can be reached around it. Routes
        // that share a path are merged by the router.
        api = api.route(entry.path, entry.handler.layer(gate(entry.access)));
    }
    let router = Router::new()
        .nest(API_PREFIX, api)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        // Everything else (unknown paths, wrong methods) is gated as reading, so that a server
        // with a token answers nothing at all without it.
        .layer(gate(Access::Read));
    // After the gate for reading, so that it does not stand in front of this route: a
    // machine that lends its radio has the secret of the path and no token.
    #[cfg(feature = "ble-proxy")]
    let router = router.route(
        &format!("{API_PREFIX}{}", radio::CONNECT_PATH),
        axum::routing::any(radio::connect),
    );
    extend(router, &state)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn(common_headers))
        .with_state(state)
}

/// Answers that are never cached and never sniffed: they describe a moment and may hold
/// pairing codes.
async fn common_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// The address of the client, when the router is served with connection information.
pub(crate) fn peer_of(request: &Request) -> Option<SocketAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0)
}

/// The peer for a log line.
fn peer_text(peer: Option<SocketAddr>) -> String {
    peer.map_or_else(|| String::from("an unknown peer"), |peer| peer.to_string())
}

/// The gate in front of every route.
async fn authorize(
    State((state, access)): State<(AppState, Access)>,
    request: Request,
    next: Next,
) -> Response {
    let peer = peer_of(&request);
    match check(state.verifier.as_ref(), access, request.headers(), peer) {
        Ok(()) => next.run(request).await,
        Err(refusal) => refused(&request, refusal),
    }
}

/// Logs a refused request and answers it.
pub(crate) fn refused(request: &Request, refusal: Refusal) -> Response {
    // The log names who asked for what, never what was presented: neither the
    // `Authorization` header nor the query string, where a client may have put a token by
    // mistake.
    let path: String = loggable_path(request.uri().path())
        .chars()
        .take(120)
        .collect();
    log::warn!(
        "management API: {} {path} from {} refused: {}",
        request.method(),
        peer_text(peer_of(request)),
        refusal_reason(refusal)
    );
    refuse(refusal).into_response()
}

/// A path as a log line may show it.
#[cfg(not(feature = "ble-proxy"))]
fn loggable_path(path: &str) -> &str {
    path
}

/// A path as a log line may show it: what follows the route of the lent radios is the
/// secret of that route, or an attempt at it, and is left out.
#[cfg(feature = "ble-proxy")]
fn loggable_path(path: &str) -> std::borrow::Cow<'_, str> {
    radio::without_secret(path)
}

fn refusal_reason(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Unauthorized => "authentication failed",
        Refusal::TokenNotConfigured => "the route needs a token and none is configured",
        Refusal::HostNotLocal => "the Host header does not name this machine",
        Refusal::PeerNotLocal => "the client is not on this machine",
    }
}

fn refuse(refusal: Refusal) -> ApiError {
    match refusal {
        Refusal::Unauthorized => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "present the management token: `Authorization: Bearer <token>`",
        )
        .with_challenge(),
        Refusal::TokenNotConfigured => ApiError::new(
            StatusCode::FORBIDDEN,
            "token_required",
            "this endpoint is served to clients that present a token only, and the management \
             API has none: set `management.token` or `management.token_file` in the \
             configuration and restart the service",
        ),
        Refusal::HostNotLocal => ApiError::new(
            StatusCode::FORBIDDEN,
            "host_not_allowed",
            "without a token the management API answers requests addressed to `localhost` or a \
             loopback address only; configure `management.token` to reach it under another name",
        ),
        Refusal::PeerNotLocal => ApiError::new(
            StatusCode::FORBIDDEN,
            "not_local",
            "without a token the management API answers clients on the same machine only",
        ),
    }
}

/// An error answer: `{ "error": <code>, "message": <text> }`, with the diagnostics of the
/// configuration where there are any. Boxed, so that the handlers' results stay small.
pub(crate) struct ApiError(Box<Problem>);

struct Problem {
    status: StatusCode,
    code: &'static str,
    message: String,
    diagnostics: Option<Value>,
    etag: Option<String>,
    challenge: bool,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self(Box::new(Problem {
            status,
            code,
            message: message.into(),
            diagnostics: None,
            etag: None,
            challenge: false,
        }))
    }

    fn internal(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
    }

    /// Adds the diagnostics of a configuration.
    fn with_diagnostics(mut self, diagnostics: Value) -> Self {
        self.0.diagnostics = Some(diagnostics);
        self
    }

    /// Adds the entity tag of the current configuration file.
    fn with_etag(mut self, etag: String) -> Self {
        self.0.etag = Some(etag);
        self
    }

    /// Adds the `WWW-Authenticate` challenge of a 401.
    fn with_challenge(mut self) -> Self {
        self.0.challenge = true;
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let problem = *self.0;
        let mut body = json!({ "error": problem.code, "message": problem.message });
        if let Some(diagnostics) = problem.diagnostics {
            body["diagnostics"] = diagnostics;
        }
        let mut response = (problem.status, Json(body)).into_response();
        if let Some(etag) = problem
            .etag
            .and_then(|etag| HeaderValue::from_str(&etag).ok())
        {
            response.headers_mut().insert(ETAG, etag);
        }
        if problem.challenge {
            response.headers_mut().insert(
                WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"matter-rs\""),
            );
        }
        response
    }
}

async fn not_found() -> ApiError {
    no_such_endpoint()
}

/// The answer to a request for a path the API does not have.
fn no_such_endpoint() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        "no such endpoint; the endpoints are listed in doc/mgmt-api.md",
    )
}

pub(crate) async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "the endpoint does not serve this method",
    )
}

/// The commissioning state as JSON members; all `null` while the node is not running.
fn node_state_json(state: Option<NodeState>) -> Value {
    json!({
        "running": state.is_some(),
        "commissioned": state.map(|state| state.commissioned),
        "window_open": state.map(|state| state.window_open),
        "fabric_count": state.map(|state| state.fabric_count),
    })
}

fn health_json(health: &Health) -> Value {
    match health {
        Health::Starting => json!({ "state": "starting" }),
        Health::Healthy => json!({ "state": "healthy" }),
        Health::Degraded(detail) => json!({ "state": "degraded", "detail": detail }),
        Health::Failed(detail) => json!({ "state": "failed", "detail": detail }),
        Health::Restarting { attempt, next_in } => json!({
            "state": "restarting",
            "attempt": attempt,
            "next_in_seconds": next_in.as_secs_f64(),
        }),
        Health::Stopped => json!({ "state": "stopped" }),
        // A state a later version of the adapter contract adds.
        other => json!({ "state": "unknown", "detail": other.to_string() }),
    }
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let status = state.source.status().await;
    let adapters: Vec<Value> = status
        .adapters
        .iter()
        .map(|adapter| {
            json!({
                "id": adapter.id.instance,
                "kind": adapter.id.kind,
                "health": health_json(&adapter.health),
            })
        })
        .collect();
    let mut body = json!({
        "version": status.version,
        "node": node_state_json(status.node),
        "adapters": adapters,
        "reload": status.reload.as_ref().map(reload_json),
    });
    // Only on a service whose node advertises over Bluetooth: every other one answers what
    // it always did.
    if let Some(pairing) = state.source.bluetooth_pairing().await {
        body["bluetooth_pairing"] = json!({
            "advertising": pairing.advertising,
            "advertising_reason": pairing.advertising_reason,
            "host_wifi": pairing.host_wifi,
            "host_wifi_fault": pairing.host_wifi_fault,
            "host_wifi_message": pairing.host_wifi_message,
            "missing_rights": pairing.missing_rights,
        });
    }
    #[cfg(feature = "controller")]
    {
        let controller = state.source.controller_summary();
        body["mode"] = json!(if controller.is_some() {
            "controller"
        } else {
            "bridge"
        });
        body["controller"] = json!(controller.map(|controller| json!({
            "state": controller.state,
            "reason": controller.reason,
        })));
    }
    Json(body)
}

/// A reload report as JSON. The time is in seconds since the Unix epoch.
fn reload_json(report: &ReloadReport) -> Value {
    let failed: Vec<Value> = report
        .failed
        .iter()
        .map(|failure| json!({ "subject": failure.subject, "message": failure.message }))
        .collect();
    json!({
        "time": report
            .time
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        "trigger": report.trigger,
        "result": report.result.name(),
        "message": report.message,
        "restart_required": report.restart_required,
        "adapters": {
            "added": report.adapters_added,
            "removed": report.adapters_removed,
            "restarted": report.adapters_restarted,
        },
        "devices": {
            "added": report.devices_added,
            "removed": report.devices_removed,
            "replaced": report.devices_replaced,
        },
        "failed": failed,
        "diagnostics": report.diagnostics.iter().map(diagnostic_json).collect::<Vec<_>>(),
    })
}

/// Reloads the configuration file into the running service. A reload that changed the service
/// is answered 200 with its report, also when single adapters or devices failed or keys wait
/// for a restart; a reload that changed nothing because the file cannot be used is an error.
async fn reload_config(State(state): State<AppState>, request: Request) -> Response {
    log::info!(
        "management API: configuration reload requested by {}",
        peer_text(peer_of(&request))
    );
    let report = match state.source.reload().await {
        Ok(report) => report,
        Err(unavailable) => {
            return ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "reload_unavailable",
                format!("the configuration cannot be reloaded: {unavailable}"),
            )
            .into_response();
        }
    };
    let diagnostics = || Value::Array(report.diagnostics.iter().map(diagnostic_json).collect());
    match report.result {
        ReloadResult::Applied | ReloadResult::Partial => Json(reload_json(&report)).into_response(),
        ReloadResult::Invalid => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_config",
            report.message.clone(),
        )
        .with_diagnostics(diagnostics())
        .into_response(),
        ReloadResult::Refused => ApiError::new(
            StatusCode::CONFLICT,
            "reload_refused",
            report.message.clone(),
        )
        .into_response(),
        ReloadResult::Failed => {
            ApiError::internal("config_unreadable", report.message.clone()).into_response()
        }
    }
}

async fn devices(State(state): State<AppState>) -> Json<Value> {
    let devices: Vec<Value> = state
        .source
        .devices()
        .await
        .into_iter()
        .map(|device| {
            let parts: Vec<Value> = device
                .parts
                .into_iter()
                .map(|part| {
                    let mut entry = json!({ "kind": part.kind, "label": part.label });
                    if let Some(name) = part.name {
                        entry["name"] = Value::String(name);
                    }
                    entry
                })
                .collect();
            json!({
                "key": device.key,
                "name": device.name,
                "parts": parts,
                "layout": device.layout,
                "adapter": device.adapter,
                "reachable": device.reachable,
            })
        })
        .collect();
    Json(json!({ "devices": devices }))
}

async fn pairing(State(state): State<AppState>) -> Json<Value> {
    let pairing = state.source.pairing().await;
    Json(json!({
        "discriminator": pairing.discriminator,
        "vendor_id": pairing.vendor_id,
        "product_id": pairing.product_id,
        "commissioned": pairing.state.map(|state| state.commissioned),
        "window_open": pairing.state.map(|state| state.window_open),
        "window_kind": pairing.window.and_then(window::kind),
        "window_seconds_left": pairing.window_seconds_left,
        "fabric_count": pairing.state.map(|state| state.fabric_count),
        "max_fabrics": pairing.max_fabrics,
        "code_known": pairing.code_known,
    }))
}

async fn pairing_code(State(state): State<AppState>, request: Request) -> Response {
    if !state.source.pairing().await.code_known {
        return ApiError::new(
            StatusCode::NOT_FOUND,
            "pairing_code_unknown",
            "the service has the verifier of the setup passcode and not the passcode, so it does \
             not know the pairing codes; they are where the passcode was made",
        )
        .into_response();
    }
    // Every access is logged, whoever asks; the codes themselves never are.
    log::info!(
        "management API: pairing codes read by {}",
        peer_text(peer_of(&request))
    );
    match state.source.pairing_code().await {
        Ok(code) => Json(json!({
            "qr_payload": code.qr_payload.expose(),
            "manual_code": code.manual_code.expose(),
        }))
        .into_response(),
        Err(unavailable) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "pairing_code_unavailable",
            format!("the pairing codes are not available: {unavailable}"),
        )
        .into_response(),
    }
}

/// The entity tag of a content: a strong validator in quotes.
fn etag_of(state: &Shared, bytes: &[u8]) -> String {
    format!("\"{:016x}\"", state.etag_key.hash_one(bytes))
}

/// Whether an `If-Match` header names `etag`. `*` is not accepted: the point of the header is
/// that the client says which version it edited.
fn if_match_names(header: &HeaderValue, etag: &str) -> bool {
    header
        .to_str()
        .is_ok_and(|value| value.split(',').any(|candidate| candidate.trim() == etag))
}

fn diagnostic_json(diagnostic: &Diagnostic) -> Value {
    json!({
        "file": diagnostic.file,
        "severity": match diagnostic.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        },
        "line": diagnostic.location.line,
        "column": diagnostic.location.column,
        "message": diagnostic.message,
    })
}

fn diagnostics_json(report: &Report) -> Value {
    Value::Array(report.diagnostics().iter().map(diagnostic_json).collect())
}

/// The name of the configuration file in diagnostics and answers.
fn display_name(path: &Path) -> String {
    path.display().to_string()
}

/// Reads the configuration file, on a blocking thread.
async fn read_current(state: &AppState) -> Result<Current, ApiError> {
    let reader = Arc::clone(state);
    let result =
        tokio::task::spawn_blocking(move || config_file::read(reader.source.config_path())).await;
    match result {
        Ok(Ok(current)) => Ok(current),
        Ok(Err(error)) => Err(ApiError::internal(
            "config_unreadable",
            format!(
                "the configuration file {} cannot be read: {error}",
                display_name(state.source.config_path())
            ),
        )),
        Err(_) => Err(ApiError::internal(
            "internal",
            "reading the configuration file failed",
        )),
    }
}

/// The schemas that describe the configuration: the schema of the file, and the schemas of a
/// device's `mapping` table by adapter kind, which the file's schema leaves open.
async fn schema() -> Json<Value> {
    Json(json!({
        "config": config_schema(),
        "mappings": mapping_schemas(),
    }))
}

async fn get_config(State(state): State<AppState>) -> Result<Response, ApiError> {
    let current = read_current(&state).await?;
    let path = state.source.config_path();
    let name = display_name(path);
    let text = core::str::from_utf8(&current.bytes).map_err(|_| {
        ApiError::internal(
            "config_not_shown",
            format!("the configuration file {name} is not UTF-8 text"),
        )
    })?;
    let redacted = redact_secrets(&name, text).map_err(|error| {
        let answer = ApiError::internal(
            "config_not_shown",
            format!(
                "the configuration file {name} is not valid TOML, so it cannot be shown without \
                 its secrets; repair it on the machine"
            ),
        );
        match &error {
            ConfigError::Invalid(report) => answer.with_diagnostics(diagnostics_json(report)),
            _ => answer,
        }
    })?;
    let etag = etag_of(&state, &current.bytes);
    let body = json!({
        "path": name,
        "etag": etag,
        "redacted": REDACTED_PLACEHOLDER,
        "toml": redacted.text,
        "config": redacted.json,
    });
    let mut response = Json(body).into_response();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(ETAG, value);
    }
    Ok(response)
}

/// The request body as text.
fn body_text(body: Result<Bytes, BytesRejection>) -> Result<String, ApiError> {
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
            )
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "the request body cannot be read",
            )
        }
    })?;
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the request body must be the configuration as UTF-8 TOML text",
        )
    })
}

/// A configuration that was checked: the text as it would be written, and what the loader
/// said about it.
struct Checked {
    text: String,
    report: Report,
    valid: bool,
}

/// Checks a configuration a client sent: puts the secrets of the current file back where the
/// text holds the placeholder, then loads the result as the service would at its next start.
async fn check_config(
    state: &AppState,
    text: String,
    current: &Current,
) -> Result<Checked, ApiError> {
    let checker = Arc::clone(state);
    let current_text = String::from_utf8_lossy(&current.bytes).into_owned();
    let mode = current.mode;
    let result = tokio::task::spawn_blocking(move || {
        let path = checker.source.config_path();
        let name = display_name(path);
        let restored = match restore_secrets(&name, &text, &current_text) {
            Ok(restored) => restored,
            Err(error) => return (text, Err(error)),
        };
        let loaded = checker.source.load_config(&ConfigSource {
            name: &name,
            text: &restored,
            directory: path.parent(),
            mode,
        });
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
            format!("the configuration cannot be checked: {error}"),
        )),
        Err(_) => Err(ApiError::internal(
            "internal",
            "checking the configuration failed",
        )),
    }
}

async fn validate_config(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let text = body_text(body)?;
    // Without a readable current file there is nothing to keep; a placeholder is then an
    // error of the checked text.
    let current = read_current(&state).await.unwrap_or(Current {
        bytes: Vec::new(),
        mode: None,
    });
    let checked = check_config(&state, text, &current).await?;
    Ok(Json(json!({
        "valid": checked.valid,
        "diagnostics": diagnostics_json(&checked.report),
    })))
}

async fn put_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let text = body_text(body)?;
    let Some(if_match) = headers.get(IF_MATCH) else {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "if_match_required",
            "send the entity tag of the configuration you edited in an `If-Match` header; \
             `GET /api/v1/config` returns it as `ETag`",
        ));
    };

    let _writing = state.write.lock().await;
    let current = read_current(&state).await?;
    let current_etag = etag_of(&state, &current.bytes);
    if !if_match_names(if_match, &current_etag) {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            "config_changed",
            "the configuration file is not the version the `If-Match` header names: it changed \
             since it was read, or the service restarted; read it again",
        )
        .with_etag(current_etag));
    }

    let checked = check_config(&state, text, &current).await?;
    if !checked.valid {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_config",
            "the configuration is not valid and was not written",
        )
        .with_diagnostics(diagnostics_json(&checked.report))
        .with_etag(current_etag));
    }

    let new_etag = etag_of(&state, checked.text.as_bytes());
    let writer = Arc::clone(&state);
    let text = checked.text;
    let written = tokio::task::spawn_blocking(move || {
        config_file::replace(writer.source.config_path(), &text, &current)
    })
    .await;
    let name = display_name(state.source.config_path());
    let backup = match written {
        Ok(Ok(backup)) => backup,
        Ok(Err(error)) => {
            log::error!("management API: the configuration file {name} cannot be written: {error}");
            return Err(ApiError::internal(
                "config_not_written",
                format!(
                    "the configuration file {name} cannot be written: {error}; the service \
                     needs write access to the file's directory"
                ),
            ));
        }
        Err(_) => {
            return Err(ApiError::internal(
                "internal",
                "writing the configuration failed",
            ));
        }
    };
    log::info!(
        "management API: configuration file {name} written, previous version kept as {}",
        backup.display()
    );

    let body = json!({
        "restart_required": true,
        "path": name,
        "backup": display_name(&backup),
        "etag": new_etag,
        "diagnostics": diagnostics_json(&checked.report),
    });
    let mut response = Json(body).into_response();
    if let Ok(value) = HeaderValue::from_str(&new_etag) {
        response.headers_mut().insert(ETAG, value);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use matter_rs_adapter_api::Health;
    use serde_json::json;

    use super::{API_PREFIX, Access, health_json, if_match_names, node_state_json, routes};

    #[test]
    fn every_route_is_under_the_prefix_and_listed_once() {
        let routes = routes();
        assert_eq!(
            routes.len(),
            if cfg!(feature = "ble-proxy") {
                39
            } else if cfg!(feature = "controller") {
                36
            } else {
                16
            } + if cfg!(feature = "thread") { 6 } else { 0 }
                + if cfg!(feature = "thread-radio") { 5 } else { 0 }
                + if cfg!(feature = "groups") { 8 } else { 0 }
                + if cfg!(feature = "self-update") { 5 } else { 0 }
        );
        for route in &routes {
            assert!(route.path.starts_with(API_PREFIX), "{route:?}");
            let same = routes
                .iter()
                .filter(|other| other.method == route.method && other.path == route.path)
                .count();
            assert_eq!(same, 1, "{route:?}");
        }
    }

    #[test]
    fn secrets_and_writes_always_need_the_token() {
        let needs_token: Vec<String> = routes()
            .into_iter()
            .filter(|route| route.access == Access::Token)
            // The controller's routes have their own test of this, and so have those of
            // the service's updates of itself.
            .filter(|route| !route.path.starts_with("/api/v1/controller"))
            .filter(|route| !route.path.starts_with("/api/v1/self-update"))
            .map(|route| format!("{} {}", route.method, route.path))
            .collect();
        assert_eq!(
            needs_token,
            [
                "GET /api/v1/pairing/code",
                "POST /api/v1/pairing/window",
                "DELETE /api/v1/pairing/window",
                "GET /api/v1/pairing/fabrics",
                "DELETE /api/v1/pairing/fabrics/{fabric_index}",
                "PUT /api/v1/config",
                "POST /api/v1/config/reload",
                "PUT /api/v1/config/devices-file"
            ]
        );
    }

    #[test]
    fn if_match_is_an_exact_strong_comparison() {
        let header = |value: &str| HeaderValue::from_str(value).unwrap();
        let etag = "\"00000000000000ab\"";
        assert!(if_match_names(&header(etag), etag));
        assert!(if_match_names(&header(&format!("\"x\", {etag}")), etag));
        for other in [
            "*",
            "00000000000000ab",
            "W/\"00000000000000ab\"",
            "\"x\"",
            "",
        ] {
            assert!(!if_match_names(&header(other), etag), "{other:?}");
        }
    }

    #[test]
    fn health_and_node_state_have_a_json_form() {
        assert_eq!(health_json(&Health::Healthy), json!({ "state": "healthy" }));
        assert_eq!(
            health_json(&Health::Degraded(String::from("broker unreachable"))),
            json!({ "state": "degraded", "detail": "broker unreachable" })
        );
        assert_eq!(
            health_json(&Health::Restarting {
                attempt: 2,
                next_in: core::time::Duration::from_millis(1500),
            }),
            json!({ "state": "restarting", "attempt": 2, "next_in_seconds": 1.5 })
        );
        assert_eq!(
            node_state_json(None),
            json!({
                "running": false,
                "commissioned": null,
                "window_open": null,
                "fabric_count": null,
            })
        );
    }
}
