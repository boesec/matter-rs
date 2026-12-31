//! Shared helpers of the management API tests: a source with fixed data over a configuration
//! file in a scratch directory, a log that keeps every record, and a way to send a request to
//! the router without a socket.
//!
//! Each integration test is its own crate and uses only part of this module, hence the
//! dead-code allowance.

#![allow(dead_code)]

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, HOST, IF_MATCH};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use matter_rs_adapter_api::{AdapterId, Health, NodeState, WindowDuration};
use matter_rs_engine::{BoxFuture, Secret, Window};
use matter_rs_mgmt_api::{
    AdapterStatus, Device, DevicePart, FabricConfirmation, FabricRefusal, FabricRefusalKind,
    ManagementSource, NodeFabric, Pairing, PairingCode, ReloadReport, Status, Unavailable,
    WindowRefusal, router,
};
use serde_json::Value;
use tower::ServiceExt as _;

/// The management token of the tests.
pub const TOKEN: &str = "mgmt-token-SECRET-0123456789";
/// The setup passcode of the tests.
pub const PASSCODE: u32 = 73_914_826;
/// The broker password of the tests.
pub const BROKER_PASSWORD: &str = "broker-password-SECRET";
/// The password inside the second broker's URL.
pub const URL_PASSWORD: &str = "url-password-SECRET";
/// The QR payload the fake source hands out.
pub const QR_PAYLOAD: &str = "MT:Y.K9042C00KA0648G00";
/// The manual pairing code the fake source hands out.
pub const MANUAL_CODE: &str = "34970112332";

/// Every secret of the tests, by name: none of them may show up where it does not belong.
pub fn secrets() -> Vec<(&'static str, String)> {
    vec![
        ("management token", String::from(TOKEN)),
        ("passcode", PASSCODE.to_string()),
        ("broker password", String::from(BROKER_PASSWORD)),
        ("broker password in the URL", String::from(URL_PASSWORD)),
        ("QR payload", String::from(QR_PAYLOAD)),
        ("manual pairing code", String::from(MANUAL_CODE)),
    ]
}

/// Asserts that `text` contains none of the secrets.
#[track_caller]
pub fn assert_no_secret(text: &str, context: &str) {
    for (name, secret) in secrets() {
        assert!(
            !text.contains(&secret),
            "{context}: contains the {name}: {text}"
        );
    }
}

/// A valid configuration with every kind of secret written into it.
pub fn config_text() -> String {
    format!(
        "# the test configuration
[node]
passcode = {PASSCODE}
discriminator = 2049

[state]
dir = \"state\"

[bridge]

[management]
enabled = true
token = \"{TOKEN}\"

[adapters.home]
kind = \"mqtt\"
url = \"mqtt://broker.local:1883\"
password = \"{BROKER_PASSWORD}\"

[adapters.second]
kind = \"mqtt\"
url = \"mqtt://user:{URL_PASSWORD}@other.local\"
name = \"second\"
"
    )
}

/// A fresh, empty scratch directory for one test.
pub fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-mgmt-api-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

/// Writes a file that only its owner may read, as a configuration with secrets should be.
pub fn write_private(path: &Path, text: &str) {
    fs::write(path, text).expect("write the file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// The commissioning window of the fake node, next to its [`NodeState`].
#[derive(Debug, Clone, Default)]
pub struct FakeWindow {
    pub kind: Option<Window>,
    pub seconds_left: Option<u64>,
    pub max_fabrics: Option<u32>,
    /// Why the node changes nothing; `None` for one that does what it is asked.
    pub unavailable: Option<String>,
    /// What the source was asked for, in order.
    pub asked: Vec<String>,
}

/// A source with fixed data and a window that opens and closes.
pub struct FakeSource {
    pub path: PathBuf,
    pub node: Mutex<Option<NodeState>>,
    pub window: Mutex<FakeWindow>,
    pub code: Result<PairingCode, Unavailable>,
    /// Whether the node has its passcode, and not only the verifier.
    pub code_known: bool,
    /// What a reload answers; `None` leaves the trait's default, a source that cannot reload.
    pub reload: Option<Result<ReloadReport, Unavailable>>,
    /// The last report a reload returned, as the status shows it.
    pub last_reload: Mutex<Option<ReloadReport>>,
    /// What the node does about being paired over Bluetooth; `None` leaves the trait's
    /// default, a node that does not advertise.
    pub bluetooth_pairing: Mutex<Option<matter_rs_mgmt_api::BluetoothPairing>>,
    /// The fabrics of the node, or why they cannot be read.
    pub fabrics: Mutex<Result<Vec<NodeFabric>, FabricRefusal>>,
}

impl FakeSource {
    /// A source over a new configuration file `config.toml` in `directory`.
    pub fn new(directory: &Path) -> Self {
        let path = directory.join("config.toml");
        write_private(&path, &config_text());
        Self {
            path,
            node: Mutex::new(Some(NodeState {
                commissioned: false,
                window_open: true,
                fabric_count: 0,
            })),
            window: Mutex::new(FakeWindow {
                kind: Some(Window::Basic),
                max_fabrics: Some(7),
                ..FakeWindow::default()
            }),
            code_known: true,
            code: Ok(PairingCode {
                qr_payload: Secret::new(String::from(QR_PAYLOAD)),
                manual_code: Secret::new(String::from(MANUAL_CODE)),
            }),
            reload: None,
            last_reload: Mutex::new(None),
            bluetooth_pairing: Mutex::new(None),
            fabrics: Mutex::new(Ok(Vec::new())),
        }
    }

    pub fn node_state(&self) -> Option<NodeState> {
        *self.node.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts the node into a state that somebody else brought about: a controller, the command
    /// line, the end of a commissioning. `None` is a node that does not run.
    pub fn set_node(&self, fabrics: Option<u32>, kind: Option<Window>, seconds_left: Option<u64>) {
        *self.node.lock().unwrap_or_else(PoisonError::into_inner) =
            fabrics.map(|fabric_count| NodeState {
                commissioned: fabric_count > 0,
                window_open: kind.is_some(),
                fabric_count,
            });
        let mut window = self.fake_window();
        window.kind = kind;
        window.seconds_left = seconds_left;
    }

    pub fn fake_fabrics(&self) -> MutexGuard<'_, Result<Vec<NodeFabric>, FabricRefusal>> {
        self.fabrics.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn fake_window(&self) -> MutexGuard<'_, FakeWindow> {
        self.window.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ManagementSource for FakeSource {
    fn bluetooth_pairing(&self) -> BoxFuture<'_, Option<matter_rs_mgmt_api::BluetoothPairing>> {
        Box::pin(async move {
            self.bluetooth_pairing
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }

    fn status(&self) -> BoxFuture<'_, Status> {
        Box::pin(async move {
            Status {
                version: String::from("1.2.3"),
                node: self.node_state(),
                adapters: vec![
                    AdapterStatus {
                        id: AdapterId::new("mqtt", "home"),
                        health: Health::Healthy,
                    },
                    AdapterStatus {
                        id: AdapterId::new("mqtt", "second"),
                        health: Health::Degraded(String::from("broker unreachable")),
                    },
                ],
                reload: self
                    .last_reload
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            }
        })
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        Box::pin(async move {
            vec![
                Device {
                    key: String::from("lamp"),
                    name: String::from("Desk lamp"),
                    parts: vec![DevicePart {
                        kind: String::from("dimmable-light"),
                        label: None,
                        name: None,
                    }],
                    layout: "composed",
                    adapter: String::from("home"),
                    reachable: Some(true),
                },
                Device {
                    key: String::from("strip"),
                    name: String::from("Power strip"),
                    parts: vec![
                        DevicePart {
                            kind: String::from("on-off-plug-in-unit"),
                            label: Some(String::from("left")),
                            name: None,
                        },
                        DevicePart {
                            kind: String::from("on-off-plug-in-unit"),
                            label: Some(String::from("right")),
                            name: None,
                        },
                    ],
                    layout: "composed",
                    adapter: String::from("second"),
                    reachable: None,
                },
                Device {
                    key: String::from("remote"),
                    name: String::from("Remote"),
                    parts: vec![
                        DevicePart {
                            kind: String::from("generic-switch"),
                            label: Some(String::from("up")),
                            name: Some(String::from("Remote up")),
                        },
                        DevicePart {
                            kind: String::from("generic-switch"),
                            label: None,
                            name: Some(String::from("Hall dimmer")),
                        },
                    ],
                    layout: "split",
                    adapter: String::from("home"),
                    reachable: Some(false),
                },
            ]
        })
    }

    fn pairing(&self) -> BoxFuture<'_, Pairing> {
        Box::pin(async move {
            let window = self.fake_window().clone();
            Pairing {
                discriminator: 2049,
                vendor_id: 0xFFF1,
                product_id: 0x8001,
                state: self.node_state(),
                window: window.kind,
                window_seconds_left: window.seconds_left,
                max_fabrics: window.max_fabrics,
                code_known: self.code_known,
            }
        })
    }

    fn open_window(&self, duration: WindowDuration) -> BoxFuture<'_, Result<bool, WindowRefusal>> {
        Box::pin(async move {
            let (unavailable, max_fabrics) = {
                let mut window = self.fake_window();
                window.asked.push(format!("open {}", duration.seconds()));
                (window.unavailable.clone(), window.max_fabrics)
            };
            if let Some(reason) = unavailable {
                return Err(WindowRefusal::Unavailable(reason));
            }
            let state = self.node_state().expect("a running node");
            if let Some(max_fabrics) = max_fabrics.filter(|max| state.fabric_count >= *max) {
                return Err(WindowRefusal::NoFreePlace {
                    fabrics: state.fabric_count,
                    max_fabrics,
                });
            }
            self.set_node(
                Some(state.fabric_count),
                Some(Window::Basic),
                Some(u64::from(duration.seconds())),
            );
            Ok(state.window_open)
        })
    }

    fn close_window(&self) -> BoxFuture<'_, Result<bool, Unavailable>> {
        Box::pin(async move {
            let unavailable = {
                let mut window = self.fake_window();
                window.asked.push(String::from("close"));
                window.unavailable.clone()
            };
            if let Some(reason) = unavailable {
                return Err(Unavailable(reason));
            }
            let state = self.node_state().expect("a running node");
            self.set_node(Some(state.fabric_count), None, None);
            Ok(state.window_open)
        })
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<NodeFabric>, FabricRefusal>> {
        Box::pin(async move { self.fake_fabrics().clone() })
    }

    /// Refuses as the service does.
    fn remove_fabric(
        &self,
        fabric_index: u8,
        confirmation: Option<FabricConfirmation>,
    ) -> BoxFuture<'_, Result<NodeFabric, FabricRefusal>> {
        Box::pin(async move {
            let refused = |kind| {
                Err(FabricRefusal {
                    kind,
                    message: String::from("nothing was removed"),
                })
            };
            let mut fabrics = self.fake_fabrics();
            let list = fabrics.as_mut().map_err(|refusal| refusal.clone())?;
            let Some(confirmed) = confirmation else {
                return refused(FabricRefusalKind::NotConfirmed);
            };
            let is_ours = |fabric: &NodeFabric| {
                fabric.ours == Some(true) && fabric.fabric_id == confirmed.fabric_id
            };
            if list.iter().any(is_ours) {
                return refused(FabricRefusalKind::Own);
            }
            let Some(at) = list
                .iter()
                .position(|fabric| fabric.fabric_index == Some(fabric_index))
            else {
                return refused(FabricRefusalKind::Unknown);
            };
            if (list[at].vendor_id, list[at].fabric_id)
                != (confirmed.vendor_id, confirmed.fabric_id)
            {
                return refused(FabricRefusalKind::Changed);
            }
            Ok(list.remove(at))
        })
    }

    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
        Box::pin(async move { self.code.clone() })
    }

    fn config_path(&self) -> &Path {
        &self.path
    }

    fn reload(&self) -> BoxFuture<'_, Result<ReloadReport, Unavailable>> {
        Box::pin(async move {
            let Some(result) = &self.reload else {
                return Err(Unavailable(String::from("the fake source has no reload")));
            };
            if let Ok(report) = result {
                *self
                    .last_reload
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(report.clone());
            }
            result.clone()
        })
    }
}

/// The router over a fake source in a new scratch directory, with or without a token, and the
/// path of the configuration file.
pub fn app(name: &str, with_token: bool) -> (Router, PathBuf) {
    let source = FakeSource::new(&scratch(name));
    let path = source.path.clone();
    (app_over(source, with_token), path)
}

/// The router over `source`.
pub fn app_over(source: FakeSource, with_token: bool) -> Router {
    app_shared(&Arc::new(source), with_token)
}

/// The router over a `source` the test keeps and changes.
pub fn app_shared(source: &Arc<FakeSource>, with_token: bool) -> Router {
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    router(Arc::<FakeSource>::clone(source), token)
}

/// An answer of the router.
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub text: String,
}

impl Answer {
    /// The body as JSON.
    #[track_caller]
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text)
            .unwrap_or_else(|error| panic!("the body is not JSON ({error}): {}", self.text))
    }

    /// A header as text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// A request under construction.
pub struct Call {
    method: Method,
    path: String,
    headers: Vec<(axum::http::HeaderName, String)>,
    body: Vec<u8>,
    peer: Option<SocketAddr>,
}

/// A request to `path` (with the API prefix).
pub fn call(method: Method, path: &str) -> Call {
    Call {
        method,
        path: path.to_owned(),
        headers: Vec::new(),
        body: Vec::new(),
        peer: Some("127.0.0.1:50000".parse().unwrap()),
    }
}

pub fn get(path: &str) -> Call {
    call(Method::GET, path)
}

impl Call {
    /// Presents `token` as the bearer token.
    pub fn bearer(mut self, token: &str) -> Self {
        self.headers
            .push((AUTHORIZATION, format!("Bearer {token}")));
        self
    }

    /// Presents the right token.
    pub fn authorized(self) -> Self {
        self.bearer(TOKEN)
    }

    pub fn host(mut self, host: &str) -> Self {
        self.headers.push((HOST, host.to_owned()));
        self
    }

    pub fn if_match(mut self, etag: &str) -> Self {
        self.headers.push((IF_MATCH, etag.to_owned()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// The address the request comes from; `None` for a router served without connection
    /// information.
    pub fn peer(mut self, peer: Option<&str>) -> Self {
        self.peer = peer.map(|peer| peer.parse().unwrap());
        self
    }

    /// Sends the request to the router and reads the whole answer.
    pub async fn send(self, app: &Router) -> Answer {
        let mut builder = Request::builder().method(self.method).uri(&self.path);
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        let mut request = builder
            .body(Body::from(self.body))
            .expect("build the request");
        if let Some(peer) = self.peer {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read the body");
        Answer {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }
}

/// A log that keeps every record of the test process.
struct Capture {
    records: Mutex<Vec<String>>,
}

impl log::Log for Capture {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "{} {} {}",
                record.level(),
                record.target(),
                record.args()
            ));
    }

    fn flush(&self) {}
}

static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();

fn capture() -> &'static Capture {
    CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture {
            records: Mutex::new(Vec::new()),
        }));
        log::set_logger(capture).expect("no other logger is installed");
        log::set_max_level(log::LevelFilter::Trace);
        capture
    })
}

/// Starts keeping the log records. Call it before the requests whose records matter.
pub fn capture_log() {
    let _ = capture();
}

/// Every log record so far, of all tests of the process.
pub fn log_records() -> Vec<String> {
    capture()
        .records
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}
