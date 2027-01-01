//! The updates of the service itself on the status page: each request against the router of
//! the management API, and the committed bundle in a headless Firefox, also while the service
//! restarts under the page and in front of a build that takes no updates of itself.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "the browser can do more than these tests ask for")]
mod firefox;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use axum::extract::ConnectInfo;
use common::{FakeSource, TOKEN, scratch};
use matter_rs_engine::{BoxFuture, Secret};
use matter_rs_mgmt_api::{
    Device, FabricRefusal, ManagementSource, NodeFabric, Pairing, PairingCode, ReloadReport,
    SelfUpdateFailure, Status, Unavailable, router,
};
use matter_rs_ui_core::api::{Failure, Request, Response, Token};
use matter_rs_ui_core::controller::{OwnAction, OwnAnswer, OwnState, OwnUpdates, ServiceUpdate};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

/// What the service says and what it was asked for.
struct World {
    status: Value,
    asked: Vec<(String, Value)>,
}

/// The fake source of the management API's tests as a service whose node takes updates.
struct UpdatingService {
    service: FakeSource,
    world: Mutex<World>,
}

/// A service nobody offers anything.
fn quiet() -> Value {
    json!({
        "enabled": true, "confirm": "local", "check": true,
        "installed": {"version": 10200, "version_string": "1.2.0"},
        "state": "idle", "target": null, "download": null,
        "providers": [{"fabric_index": 2, "node": 5, "endpoint": 0}],
        "offer": null, "allowed_until": null, "last": null, "helper": null, "helper_error": null,
    })
}

/// The same with an offer of `version`.
fn offering(version: u64) -> Value {
    let mut status = quiet();
    status["state"] = json!("waiting-for-consent");
    status["offer"] = json!({
        "version": version, "version_string": format!("1.{}.0", version / 100 % 100),
        "provider": {"fabric_index": 2, "node": 5, "endpoint": 0}, "seen": 1_798_243_200,
    });
    status
}

impl UpdatingService {
    fn new(directory: &Path) -> Arc<Self> {
        let service = FakeSource::new(directory);
        *service.fake_fabrics() = Ok(vec![NodeFabric {
            fabric_index: Some(2),
            vendor_id: 24582,
            vendor_name: Some("Google"),
            fabric_id: 7,
            label: String::from("Our flat"),
            ours: Some(false),
        }]);
        Arc::new(Self {
            service,
            world: Mutex::new(World {
                status: quiet(),
                asked: Vec::new(),
            }),
        })
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_asked(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.world().asked)
    }
}

impl ManagementSource for UpdatingService {
    fn status(&self) -> BoxFuture<'_, Status> {
        self.service.status()
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        self.service.devices()
    }

    fn pairing(&self) -> BoxFuture<'_, Pairing> {
        self.service.pairing()
    }

    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
        self.service.pairing_code()
    }

    fn config_path(&self) -> &Path {
        self.service.config_path()
    }

    fn reload(&self) -> BoxFuture<'_, Result<ReloadReport, Unavailable>> {
        self.service.reload()
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<NodeFabric>, FabricRefusal>> {
        self.service.fabrics()
    }

    fn self_update(
        &self,
        op: &'static str,
        arguments: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, SelfUpdateFailure>> {
        Box::pin(async move {
            let mut world = self.world();
            if op == "status" {
                return Ok(world.status.clone());
            }
            world
                .asked
                .push((op.to_owned(), Value::Object(arguments.clone())));
            Ok(match op {
                "check" => json!({"asking": 1}),
                "allow" => {
                    world.status["allowed_until"] = json!(1_798_246_800);
                    json!({"minutes": arguments["minutes"], "allowed_until": 1_798_246_800})
                }
                "install" => {
                    let offer = world.status["offer"].clone();
                    if arguments["version"] != json!(offer["version"].to_string()) {
                        return Err(SelfUpdateFailure {
                            code: String::from("unknown_offer"),
                            message: String::from("no update with this version is offered"),
                        });
                    }
                    world.status["state"] = json!("downloading");
                    world.status["target"] = offer.clone();
                    world.status["offer"] = Value::Null;
                    json!({"installing": offer})
                }
                "cancel" => {
                    let state = world.status["state"].clone();
                    let window = world.status["allowed_until"].take() != Value::Null;
                    world.status["state"] = json!("idle");
                    world.status["offer"] = Value::Null;
                    let ended = (state != "idle").then_some(state);
                    json!({"cancelled": ended, "window_closed": window})
                }
                other => panic!("the page asks for {other}"),
            })
        })
    }
}

async fn call<T: DeserializeOwned>(
    source: &Arc<UpdatingService>,
    request: Request,
) -> Result<T, Failure> {
    let app = router(
        Arc::<UpdatingService>::clone(source),
        Some(Secret::new(String::from(TOKEN))),
    );
    let request = request.with_token(Token::new(TOKEN).as_ref());
    let mut builder = axum::http::Request::builder()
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
    let answer = app.oneshot(outgoing).await.expect("an answer");
    let status = answer.status().as_u16();
    let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .expect("read the body");
    request.answer(&Response {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

#[tokio::test]
async fn the_requests_of_the_card_are_the_ones_the_service_reads() {
    let source = UpdatingService::new(&scratch("ui-own-updates"));
    source.world().status = offering(10300);
    let mut page = OwnUpdates::default();
    let number = page.ask();
    page.answered(number, call(&source, Request::own_updates()).await);
    let Some(OwnState::Known(service)) = page.state() else {
        panic!("{:?}", page.state());
    };
    assert_eq!(service.fabrics(), [2]);
    assert!(source.take_asked().is_empty());

    let answer: OwnAnswer = call(&source, Request::check_own_updates()).await.unwrap();
    assert_eq!(answer.asking, Some(1));
    page.confirm_allow(60);
    let (_, request) = page.confirmed().expect("a request");
    let answer: OwnAnswer = call(&source, request).await.unwrap();
    assert!(answer.allowed_until.is_some());
    page.confirm_install();
    let (action, request) = page.confirmed().expect("a request");
    assert_eq!(action, OwnAction::Install);
    let _: OwnAnswer = call(&source, request).await.unwrap();
    let answer: OwnAnswer = call(&source, Request::cancel_own_update()).await.unwrap();
    assert!(answer.cancelled);
    assert_eq!(answer.window_closed, Some(true));
    assert_eq!(
        source.take_asked(),
        [
            ("check", json!({})),
            ("allow", json!({"minutes": 60})),
            ("install", json!({"version": "10300"})),
            ("cancel", json!({})),
        ]
        .map(|(name, arguments)| (String::from(name), arguments))
    );
}

/// A build without the routes answers like for any other path it does not have.
#[tokio::test]
async fn a_build_without_the_routes_is_told_from_a_service_that_refuses() {
    let source = UpdatingService::new(&scratch("ui-own-updates-none"));
    let mut request = Request::own_updates();
    request.path.push_str("-of-another-build");
    let mut page = OwnUpdates::default();
    let number = page.ask();
    page.answered(number, call::<ServiceUpdate>(&source, request).await);
    assert_eq!(page.state(), Some(&OwnState::NotBuilt));
}

#[cfg(target_os = "linux")]
mod page {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use axum::extract::Request as HttpRequest;
    use axum::http::{StatusCode, header};
    use axum::middleware::{Next, from_fn};
    use axum::response::IntoResponse as _;
    use matter_rs_mgmt_api::router_with_site;
    use tokio::sync::oneshot;

    use super::*;
    use firefox::{Browser, wait};

    /// The service answers.
    const UP: u8 = 0;
    /// What a proxy before it says while it restarts.
    const BEHIND_A_PROXY: u8 = 1;
    /// The routes of the updates are not in the build.
    const NOT_BUILT: u8 = 2;

    /// The service on an address it can go away from and come back to.
    struct Served {
        address: SocketAddr,
        mode: Arc<AtomicU8>,
        running: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
    }

    impl Served {
        fn start(source: &Arc<UpdatingService>) -> Self {
            let mut served = Self {
                address: "127.0.0.1:0".parse().unwrap(),
                mode: Arc::new(AtomicU8::new(UP)),
                running: None,
            };
            served.up(source);
            served
        }

        fn up(&mut self, source: &Arc<UpdatingService>) {
            let mode = Arc::clone(&self.mode);
            let app = router_with_site(
                Arc::<UpdatingService>::clone(source),
                Some(Secret::new(String::from(TOKEN))),
                matter_rs_ui::site(),
            )
            .layer(from_fn(move |request: HttpRequest, next: Next| {
                let mode = mode.load(Ordering::SeqCst);
                async move {
                    let path = request.uri().path();
                    if mode == BEHIND_A_PROXY && path.starts_with("/api/") {
                        (
                            StatusCode::BAD_GATEWAY,
                            [(header::CONTENT_TYPE, "text/html")],
                            "<html>502 Bad Gateway</html>",
                        )
                            .into_response()
                    } else if mode == NOT_BUILT && path.starts_with("/api/v1/self-update") {
                        (
                            StatusCode::NOT_FOUND,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"error":"not_found","message":"there is nothing at this path"}"#,
                        )
                            .into_response()
                    } else {
                        next.run(request).await
                    }
                }
            }));
            let (stop, stopped) = oneshot::channel::<()>();
            let (sender, bound) = mpsc::channel();
            let address = self.address;
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime");
                runtime.block_on(async move {
                    let listener = tokio::net::TcpListener::bind(address).await.expect("bind");
                    sender
                        .send(listener.local_addr().expect("an address"))
                        .expect("the test waits");
                    let service = app.into_make_service_with_connect_info::<SocketAddr>();
                    tokio::select! {
                        served = async { axum::serve(listener, service).await } => {
                            served.expect("serve");
                        }
                        _ = stopped => {}
                    }
                });
                // The open connections end with the runtime, as they do with the process.
            });
            self.address = bound.recv().expect("the server is bound");
            self.running = Some((stop, thread));
        }

        fn down(&mut self) {
            if let Some((stop, thread)) = self.running.take() {
                let _ = stop.send(());
                thread.join().expect("the server ends");
            }
        }

        fn set(&self, mode: u8) {
            self.mode.store(mode, Ordering::SeqCst);
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            self.down();
        }
    }

    /// The text of the card.
    fn card(browser: &mut Browser) -> String {
        browser
            .script("return document.querySelector('#own-updates')?.innerText ?? '';")
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn shows(browser: &mut Browser, sentence: &str) {
        wait(&format!("the card shows {sentence:?}"), || {
            let text = card(browser);
            text.contains(sentence).then_some(()).ok_or(text)
        });
    }

    fn has_button(browser: &mut Browser, label: &str) -> bool {
        let script = format!(
            "return [...document.querySelectorAll('#own-updates button')]
                 .some(button => button.innerText.trim() === {});",
            json!(label)
        );
        browser.script(&script) == json!(true)
    }

    /// Opens the status page and enters the token.
    fn open(directory: &Path, address: SocketAddr) -> Option<Browser> {
        let mut browser = Browser::open(directory, address, "#/status")?;
        // Without the token nothing is asked, and the card says what it needs.
        shows(&mut browser, "need the management token");
        assert!(!has_button(&mut browser, "Ask for updates now"));
        browser.type_into("//input[@id='token']", TOKEN);
        browser.click("Use");
        Some(browser)
    }

    fn asked(source: &Arc<UpdatingService>, expected: &[(&str, Value)]) {
        let expected: Vec<(String, Value)> = expected
            .iter()
            .map(|(name, arguments)| ((*name).to_owned(), arguments.clone()))
            .collect();
        wait("the request of the page", || {
            let seen = source.world().asked.clone();
            (seen == expected).then_some(()).ok_or(format!("{seen:?}"))
        });
        source.take_asked();
    }

    #[test]
    fn an_update_is_shown_confirmed_and_followed_through_the_restart() {
        let directory = scratch("ui-own-updates-page");
        let source = UpdatingService::new(&directory);
        let mut served = Served::start(&source);
        let Some(mut browser) = open(&directory, served.address) else {
            return;
        };
        shows(&mut browser, "1.2.0 (10200)");
        shows(&mut browser, "nothing is offered");
        assert!(!card(&mut browser).contains("up to date"));
        assert!(!has_button(&mut browser, "Install this update…"));
        browser.click("Ask for updates now");
        shows(&mut browser, "One ecosystem is asked.");
        asked(&source, &[("check", json!({}))]);

        // The offer comes by itself, with the name of who offers it.
        source.world().status = offering(10300);
        shows(&mut browser, "update to 1.3.0 (10300) is offered");
        shows(
            &mut browser,
            "Google, 0x6006 (24582), label “Our flat” (fabric 2)",
        );

        // Nothing is sent without a yes, and the question names both versions.
        browser.click("Install this update…");
        shows(&mut browser, "Install this update of matter-rs?");
        let question = browser.script(
            "return document.querySelector('[aria-label=\"Update of matter-rs\"]').innerText;",
        );
        let question = question.as_str().expect("the question");
        for named in ["1.2.0 (10200)", "1.3.0 (10300)", "Google"] {
            assert!(question.contains(named), "{question}");
        }
        browser.click("Do not install it");
        assert!(source.take_asked().is_empty());

        // Something else is offered by the time of the answer: refused, and it says so.
        browser.click("Install this update…");
        source.world().status = offering(10400);
        browser.click("Install the update");
        shows(&mut browser, "This version is not offered any more.");
        asked(&source, &[("install", json!({"version": "10300"}))]);

        shows(&mut browser, "update to 1.4.0 (10400) is offered");
        browser.click("Install this update…");
        browser.click("Install the update");
        shows(&mut browser, "The update is confirmed.");
        asked(&source, &[("install", json!({"version": "10400"}))]);
        source.world().status["download"] = json!({"done": 2_500_000, "size": 10_000_000});
        shows(&mut browser, "2.5 MB of 10.0 MB (25 %)");
        assert_eq!(
            browser.script("return document.querySelector('#own-updates progress').value;"),
            json!(25)
        );

        // The service restarts: first a proxy answers for it, then nobody.
        source.world().status["state"] = json!("applying");
        source.world().status["download"] = Value::Null;
        shows(&mut browser, "The update is being installed.");
        served.set(BEHIND_A_PROXY);
        shows(&mut browser, "it restarts for the update");
        shows(&mut browser, "1.2.0 (10200)");
        served.down();
        wait("the page to notice that the status is gone", || {
            let text = browser.text();
            text.contains("the service did not answer")
                .then_some(())
                .ok_or(text)
        });
        assert!(card(&mut browser).contains("it restarts for the update"));

        // The new version: nothing of the restart stays, here and above.
        let mut status = quiet();
        status["installed"] = json!({"version": 10400, "version_string": "1.4.0"});
        status["last"] = json!({
            "result": "installed", "reason": null, "detail": null, "version": 10400,
            "version_string": "1.4.0", "at": 1_798_243_200,
        });
        source.world().status = status;
        served.set(UP);
        served.up(&source);
        shows(&mut browser, "The update to 1.4.0 (10400) was installed");
        shows(&mut browser, "Another version of matter-rs runs now");
        wait("the status to be back", || {
            let text = browser.text();
            (text.contains("Service version") && !text.contains("did not answer"))
                .then_some(())
                .ok_or(text)
        });
        let text = card(&mut browser);
        assert!(!text.contains("does not answer"), "{text}");
        assert!(!text.contains("The update is confirmed."), "{text}");
    }

    #[test]
    fn a_window_is_allowed_after_a_question_and_closed_again() {
        let directory = scratch("ui-own-updates-window");
        let source = UpdatingService::new(&directory);
        let served = Served::start(&source);
        let Some(mut browser) = open(&directory, served.address) else {
            return;
        };
        shows(&mut browser, "nothing is offered");
        browser.script(
            "const minutes = document.querySelector('#own-updates-minutes');
             minutes.value = '60';",
        );
        browser.click("Allow…");
        shows(&mut browser, "without asking again?");
        shows(&mut browser, "1 hour");
        browser.click("Do not allow it");
        assert!(source.take_asked().is_empty());
        browser.click("Allow…");
        browser.click("Allow it");
        asked(&source, &[("allow", json!({"minutes": 60}))]);
        shows(&mut browser, "is installed without a further question.");
        browser.click("Close the window for an installation");
        shows(&mut browser, "The window is closed");
        asked(&source, &[("cancel", json!({}))]);

        // On a phone the card stays within the page, with a question open.
        source.world().status = offering(10300);
        browser.command(
            "WebDriver:SetWindowRect",
            &json!({"width": 360, "height": 740}),
        );
        browser.click("Install this update…");
        shows(&mut browser, "Install this update of matter-rs?");
        let widths = browser.script(
            "const card = document.querySelector('#own-updates');
             return [window.innerWidth, document.documentElement.scrollWidth,
                     card.scrollWidth, card.clientWidth];",
        );
        assert!(widths[0].as_u64() < Some(640), "{widths}");
        assert!(widths[1].as_u64() <= widths[0].as_u64(), "{widths}");
        assert!(widths[2].as_u64() <= widths[3].as_u64(), "{widths}");
    }

    #[test]
    fn a_service_that_takes_no_updates_says_why_and_what_to_do() {
        let directory = scratch("ui-own-updates-off");
        let source = UpdatingService::new(&directory);
        source.world().status = json!({
            "enabled": false, "reason": "helper-not-enabled", "message": "not switched on",
            "confirm": "administrator", "helper": null, "helper_error": null,
            "installed": {"version": 10200, "version_string": "1.2.0"},
        });
        let served = Served::start(&source);
        let Some(mut browser) = open(&directory, served.address) else {
            return;
        };
        shows(&mut browser, "takes no updates");
        shows(&mut browser, "sudo matter-rs-update enable");
        for button in ["Ask for updates now", "Allow…", "Install this update…"] {
            assert!(!has_button(&mut browser, button), "{button}");
        }

        // The ecosystem confirms: it is shown who offers, and nothing can be installed here.
        let mut status = quiet();
        status["confirm"] = json!("administrator");
        source.world().status = status;
        shows(&mut browser, "confirmed in the ecosystem that offers it");
        assert!(has_button(&mut browser, "Ask for updates now"));
        assert!(!has_button(&mut browser, "Allow…"));
    }

    #[test]
    fn a_build_without_updates_of_itself_says_so() {
        let directory = scratch("ui-own-updates-not-built");
        let source = UpdatingService::new(&directory);
        let served = Served::start(&source);
        served.set(NOT_BUILT);
        let Some(mut browser) = open(&directory, served.address) else {
            return;
        };
        shows(
            &mut browser,
            "This build of matter-rs takes no updates of itself",
        );
        assert!(!has_button(&mut browser, "Ask for updates now"));
        assert!(browser.text().contains("Service version"));
        assert!(source.take_asked().is_empty());
    }
}
