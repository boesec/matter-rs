//! The UI's client logic against the real management API: the requests `matter-rs-ui-core`
//! builds are answered by the router, and the answers are read by the same code the browser
//! application runs. What the user sees after each step is what the editor says.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;

use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request as HttpRequest;
use common::{
    BROKER_PASSWORD, FakeSource, MANUAL_CODE, PASSCODE, QR_PAYLOAD, TOKEN, assert_no_secret,
    scratch,
};
use matter_rs_engine::{Secret, Window};
use matter_rs_mgmt_api::{ReloadReport, ReloadResult, router_with_site};
use matter_rs_ui_core::api::{
    Devices, Document, Failure, File, Pairing, PairingCode, Request, Response, Status,
    TOKEN_MISSING, TOKEN_WRONG, Token,
};
use matter_rs_ui_core::editor::{Editor, Level};
use matter_rs_ui_core::pairing::{Board, WindowState, open_request};
use matter_rs_ui_core::qr::Modules;
use matter_rs_ui_core::text::split_parts;
use serde::de::{DeserializeOwned, IgnoredAny};
use tower::ServiceExt as _;

/// The service the UI talks to: the router with the UI's site, over a fake source.
struct Service {
    app: Router,
    path: std::path::PathBuf,
    source: Arc<FakeSource>,
}

fn service(name: &str, with_token: bool) -> Service {
    let mut source = FakeSource::new(&scratch(name));
    source.reload = Some(Ok(ReloadReport {
        time: SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_800_000),
        trigger: String::from("api"),
        result: ReloadResult::Applied,
        message: String::from("the configuration was reloaded"),
        restart_required: Vec::new(),
        adapters_added: Vec::new(),
        adapters_removed: Vec::new(),
        adapters_restarted: vec![String::from("home")],
        devices_added: Vec::new(),
        devices_removed: Vec::new(),
        devices_replaced: Vec::new(),
        failed: Vec::new(),
        diagnostics: Vec::new(),
    }));
    let path = source.path.clone();
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    let source = Arc::new(source);
    Service {
        app: router_with_site(
            Arc::<FakeSource>::clone(&source),
            token,
            matter_rs_ui::site(),
        ),
        path,
        source,
    }
}

impl Service {
    /// What `fetch` does in the browser: carries a request of the UI to the server and hands
    /// its answer back.
    async fn send(&self, request: &Request) -> Response {
        let mut builder = HttpRequest::builder()
            .method(request.method.name())
            .uri(&request.path)
            .header("host", "localhost:8080");
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        let body = request.body.clone().map_or_else(Body::empty, Body::from);
        let mut outgoing = builder.body(body).expect("build the request");
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        outgoing.extensions_mut().insert(ConnectInfo(peer));
        let answer = self.app.clone().oneshot(outgoing).await.expect("an answer");
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("read the body");
        Response {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        request: Request,
        token: Option<&Token>,
    ) -> Result<T, Failure> {
        let request = request.with_token(token);
        request.answer(&self.send(&request).await)
    }
}

fn token() -> Token {
    Token::new(TOKEN).expect("a token")
}

fn level(editor: &Editor) -> Level {
    editor.notice.as_ref().expect("a notice").level
}

#[tokio::test]
async fn the_pages_read_what_the_service_answers() {
    let service = service("ui-pages", true);
    let token = token();

    let status: Status = service.call(Request::status(), Some(&token)).await.unwrap();
    assert_eq!(status.version, "1.2.3");
    assert!(status.node.running);
    assert_eq!(status.node.window_open, Some(true));
    let health: Vec<(&str, &str)> = status
        .adapters
        .iter()
        .map(|adapter| (adapter.id.as_str(), adapter.health.state.as_str()))
        .collect();
    assert_eq!(health, [("home", "healthy"), ("second", "degraded")]);
    assert_eq!(
        status.adapters[1].health.detail.as_deref(),
        Some("broker unreachable")
    );
    assert_eq!(status.reload, None);

    let devices: Devices = service
        .call(Request::devices(), Some(&token))
        .await
        .unwrap();
    let reachable: Vec<(&str, Option<bool>)> = devices
        .devices
        .iter()
        .map(|device| (device.key.as_str(), device.reachable))
        .collect();
    assert_eq!(
        reachable,
        [
            ("lamp", Some(true)),
            ("strip", None),
            ("remote", Some(false))
        ]
    );
    assert_eq!(devices.devices[1].parts[1].label.as_deref(), Some("right"));
    assert_eq!(devices.devices[1].layout.as_deref(), Some("composed"));
    assert_eq!(split_parts(&devices.devices[1]), None);
    assert_eq!(devices.devices[2].layout.as_deref(), Some("split"));
    assert_eq!(
        split_parts(&devices.devices[2]),
        Some(vec![
            (
                String::from("Remote up"),
                String::from("generic-switch (up)")
            ),
            (String::from("Hall dimmer"), String::from("generic-switch")),
        ])
    );

    let pairing: Pairing = service
        .call(Request::pairing(), Some(&token))
        .await
        .unwrap();
    assert_eq!(pairing.discriminator, 2049);
    assert_eq!(pairing.vendor_id, 0xFFF1);
    assert_eq!(pairing.commissioned, Some(false));
}

#[tokio::test]
async fn the_pairing_code_and_its_qr_code_come_with_the_token_only() {
    // A service with a token: nothing without it, and the page is told to ask for it.
    let with_token = service("ui-code-token", true);
    let refused = with_token
        .call::<PairingCode>(Request::pairing_code(), None)
        .await
        .unwrap_err();
    assert!(refused.is_unauthorized());
    assert_eq!(refused.message, TOKEN_MISSING);
    let wrong = Token::new("not-the-token").unwrap();
    let refused = with_token
        .call::<PairingCode>(Request::pairing_code(), Some(&wrong))
        .await
        .unwrap_err();
    assert!(refused.is_unauthorized());
    assert_eq!(refused.message, TOKEN_WRONG);
    assert_no_secret(&format!("{refused:?}"), "the refusal");

    let code: PairingCode = with_token
        .call(Request::pairing_code(), Some(&token()))
        .await
        .unwrap();
    assert_eq!(code.qr_payload, QR_PAYLOAD);
    assert_eq!(code.manual_code, MANUAL_CODE);
    // The QR code is computed in the UI from the payload.
    let modules = Modules::encode(&code.qr_payload).expect("a QR code");
    assert_eq!(modules.size(), 25);
    assert!(!modules.svg_path().is_empty());

    // A local service without a token never hands the codes out, and says why.
    let without_token = service("ui-code-open", false);
    let closed = without_token
        .call::<PairingCode>(Request::pairing_code(), None)
        .await
        .unwrap_err();
    assert!(closed.is_token_not_configured());
    assert!(closed.message.contains("management.token"), "{closed}");
    // The rest of the pairing page is open there.
    let pairing: Pairing = without_token.call(Request::pairing(), None).await.unwrap();
    assert_eq!(pairing.discriminator, 2049);
}

/// What the pairing page does when it asks for the state.
async fn look(service: &Service, board: &mut Board, token: Option<&Token>) {
    let number = board.ask();
    let answer = service.call(Request::pairing(), token).await;
    board.answered(number, Duration::ZERO, Duration::ZERO, answer);
}

#[tokio::test]
async fn the_pairing_page_opens_closes_and_follows_the_window() {
    let service = service("ui-window", true);
    let token = token();
    let mut board = Board::default();

    // Without the token the page learns nothing, and nothing opens.
    look(&service, &mut board, None).await;
    assert_eq!(board.state(), WindowState::Unknown);
    let refused = service
        .call::<IgnoredAny>(open_request("15").unwrap(), None)
        .await;
    board.acted(refused);
    assert!(board.notice().unwrap().contains("management token"));
    assert!(service.source.fake_window().asked.is_empty());

    // A bridge that nobody commissioned: open by itself.
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(board.state(), WindowState::Open);
    assert_eq!(board.seconds_left(), None);
    assert!(board.meaning().unwrap().0.contains("by itself"));

    // A commissioning closed it; the page opens and closes one of its own.
    service.source.set_node(Some(1), None, None);
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(board.state(), WindowState::Closed);
    assert!(board.meaning().unwrap().0.contains("not accepted now"));
    let answer = service
        .call::<IgnoredAny>(open_request("5").unwrap(), Some(&token))
        .await;
    board.acted(answer);
    assert_eq!(board.notice(), None);
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(
        (board.state(), board.seconds_left()),
        (WindowState::Open, Some(300))
    );
    let answer = service
        .call::<IgnoredAny>(Request::close_own_window(), Some(&token))
        .await;
    board.acted(answer);
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(board.state(), WindowState::Closed);

    // An ecosystem opened one with a code of its own.
    service
        .source
        .set_node(Some(1), Some(Window::Enhanced), None);
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(board.state(), WindowState::OpenForAnotherCode);

    // No free place: said before the user asks, and by the service all the same.
    service.source.fake_window().max_fabrics = Some(1);
    service.source.set_node(Some(1), None, None);
    let answer = service
        .call::<IgnoredAny>(open_request("5").unwrap(), Some(&token))
        .await;
    board.acted(answer);
    assert!(board.notice().unwrap().contains("places for 1"));
    look(&service, &mut board, Some(&token)).await;
    assert_eq!(board.full(), Some(1));
    assert!(!board.can_open());
}

#[tokio::test]
async fn the_editor_validates_refuses_a_stale_version_saves_and_reloads() {
    let service = service("ui-editor", true);
    let token = token();

    // Open: the file as the service shows it, without its secrets.
    let document: Document = service
        .call(Request::read(File::Config), Some(&token))
        .await
        .unwrap();
    assert_no_secret(&document.toml, "the text in the editor");
    assert!(document.toml.contains("passcode = \"<redacted>\""));
    assert!(document.toml.starts_with("# the test configuration"));
    let mut editor = Editor::open(File::Config, document);
    assert!(!editor.is_dirty());

    // Validate: the loader's diagnostics, with line and column, are shown.
    editor.text = editor
        .text
        .replace("discriminator = 2049", "discriminator = 5000");
    let answer = service.call(editor.validate_request(), Some(&token)).await;
    editor.validated(answer);
    assert_eq!(level(&editor), Level::Bad);
    assert_eq!(editor.diagnostics.len(), 1, "{:?}", editor.diagnostics);
    let diagnostic = &editor.diagnostics[0];
    assert!(diagnostic.is_error());
    assert_eq!((diagnostic.line, diagnostic.column), (4, 17));
    assert!(
        diagnostic.message.contains("4095"),
        "{}",
        diagnostic.message
    );

    // Saving the invalid text is refused with the same diagnostics; the file is untouched.
    let before = fs::read_to_string(&service.path).unwrap();
    let request = editor.write_request();
    let sent = request.body.clone().unwrap();
    let answer = service.call(request, Some(&token)).await;
    editor.written(&sent, answer);
    assert_eq!(level(&editor), Level::Bad);
    assert_eq!(editor.diagnostics.len(), 1);
    assert_eq!(fs::read_to_string(&service.path).unwrap(), before);

    // A valid change validates.
    editor.text = editor
        .text
        .replace("discriminator = 5000", "discriminator = 1234");
    let answer = service.call(editor.validate_request(), Some(&token)).await;
    editor.validated(answer);
    assert_eq!(level(&editor), Level::Good, "{:?}", editor.diagnostics);

    // Meanwhile the file changes on the machine: the save is refused and shown, and nothing
    // is written.
    let by_hand = before.replace("# the test configuration", "# edited by hand");
    fs::write(&service.path, &by_hand).unwrap();
    let request = editor.write_request();
    let sent = request.body.clone().unwrap();
    let answer = service.call(request, Some(&token)).await;
    editor.written(&sent, answer);
    assert!(editor.has_conflict());
    assert_eq!(level(&editor), Level::Bad);
    assert!(
        editor.text.contains("discriminator = 1234"),
        "the edits are kept"
    );
    assert_eq!(fs::read_to_string(&service.path).unwrap(), by_hand);

    // Load the current version, make the change again, save: written, secrets kept.
    let document: Document = service
        .call(Request::read(File::Config), Some(&token))
        .await
        .unwrap();
    let mut editor = Editor::open(File::Config, document);
    assert!(editor.text.starts_with("# edited by hand"));
    editor.text = editor
        .text
        .replace("discriminator = 2049", "discriminator = 1234");
    let request = editor.write_request();
    let sent = request.body.clone().unwrap();
    let answer = service.call(request, Some(&token)).await;
    editor.written(&sent, answer);
    assert_eq!(level(&editor), Level::Good, "{:?}", editor.notice);
    assert!(!editor.is_dirty() && !editor.has_conflict());
    let written = fs::read_to_string(&service.path).unwrap();
    assert!(written.starts_with("# edited by hand"), "comments are kept");
    assert!(written.contains("discriminator = 1234"));
    assert!(
        written.contains(&format!("passcode = {PASSCODE}")),
        "{written}"
    );
    assert!(written.contains(&format!("password = \"{BROKER_PASSWORD}\"")));

    // The editor is on the new version: a second save needs no reload of the page.
    editor.text.push_str("# a note\n");
    let request = editor.write_request();
    let sent = request.body.clone().unwrap();
    let answer = service.call(request, Some(&token)).await;
    editor.written(&sent, answer);
    assert_eq!(level(&editor), Level::Good, "{:?}", editor.notice);
    assert!(
        fs::read_to_string(&service.path)
            .unwrap()
            .ends_with("# a note\n")
    );

    // Reload: the report is shown, and the status page has it from then on.
    let answer = service.call(Request::reload(), Some(&token)).await;
    editor.reloaded(answer);
    assert_eq!(level(&editor), Level::Good);
    let text = editor.notice.clone().unwrap().text;
    assert!(text.contains("Adapters restarted: home"), "{text}");
    let status: Status = service.call(Request::status(), Some(&token)).await.unwrap();
    let report = status.reload.expect("the last reload");
    assert_eq!(report.result, "applied");
    assert_eq!(report.time, 1_765_800_000);
}

#[tokio::test]
async fn without_a_token_the_editor_reads_and_validates_but_cannot_write() {
    let service = service("ui-editor-open", false);
    let document: Document = service
        .call(Request::read(File::Config), None)
        .await
        .unwrap();
    let mut editor = Editor::open(File::Config, document);
    let answer = service.call(editor.validate_request(), None).await;
    editor.validated(answer);
    assert_eq!(level(&editor), Level::Good, "{:?}", editor.diagnostics);

    editor.text.push_str("# a note\n");
    let before = fs::read_to_string(&service.path).unwrap();
    let request = editor.write_request();
    let sent = request.body.clone().unwrap();
    let answer = service.call(request, None).await;
    editor.written(&sent, answer);
    assert_eq!(level(&editor), Level::Bad);
    let text = editor.notice.clone().unwrap().text;
    assert!(text.contains("management.token"), "{text}");
    assert_eq!(fs::read_to_string(&service.path).unwrap(), before);

    let answer = service.call(Request::reload(), None).await;
    editor.reloaded(answer);
    assert_eq!(level(&editor), Level::Bad);
}
