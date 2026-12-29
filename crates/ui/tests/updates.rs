//! Firmware updates on the controller page: each request against the router of the management
//! API with the reader of the real service behind it, and the committed bundle in a headless
//! Firefox.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;
#[allow(
    dead_code,
    reason = "the fake controller has more than these tests look at"
)]
mod controller;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "the browser can do more than these tests ask for")]
mod firefox;

use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use common::{TOKEN, scratch};
use controller::ControllerService;
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::router;
use matter_rs_ui_core::api::{Failure, Request, Response, Token};
use matter_rs_ui_core::controller::{Firmware, NodeUpdate, NodeUpdates};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt as _;

/// The firmware of node 3 with an update to version 2.
fn found() -> Value {
    json!({
        "node": 3, "label": "Hall lamp", "state": "subscribed", "vendor_id": 65521,
        "product_id": 32769, "updatable": true,
        "installed": {"version": 1, "version_string": "1.0"},
        "availability": "available",
        "found": {"version": 2, "version_string": "2.0", "source": "ledger",
                  "ledger": "mainnet", "file": null, "size": 1_234_567,
                  "release_notes": "https://example.org/notes"},
        "newer": null, "checked": {"time": 1_798_243_000, "error": null},
        "known_since": 1_798_243_000, "update": null, "last": null,
    })
}

async fn call<T: DeserializeOwned>(
    source: &Arc<ControllerService>,
    request: Request,
) -> Result<T, Failure> {
    let app = router(
        Arc::<ControllerService>::clone(source),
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
async fn the_requests_of_the_page_are_the_ones_the_service_reads() {
    let source = Arc::new(ControllerService::new(&scratch("ui-updates")));
    source.world().firmware = found();
    let all: NodeUpdates = call(&source, Request::updates()).await.unwrap();
    assert!(all.of(3).is_some());
    let mut page = Firmware::default();
    let number = page.ask();
    page.answered(number, call(&source, Request::update(3)).await);
    assert!(source.world().take_asked().is_empty());

    let _: NodeUpdates = call(&source, Request::check_updates(None)).await.unwrap();
    let _: NodeUpdate = call(&source, Request::check_updates(Some(3)))
        .await
        .unwrap();
    page.confirm();
    let request = page.confirmed(3).expect("a request");
    page.acted(call(&source, request).await, None);
    assert!(page.is_following());
    page.acted(call(&source, Request::cancel_update(3)).await, None);
    assert!(!page.is_following());
    assert_eq!(
        source.world().take_asked(),
        [
            ("update_check", json!({})),
            ("update_check", json!({"node": 3})),
            ("update_install", json!({"node": 3, "version": 2})),
            ("update_cancel", json!({"node": 3})),
        ]
        .map(|(name, arguments)| (String::from(name), arguments))
    );
}

#[cfg(target_os = "linux")]
mod page {
    use super::*;
    use firefox::{Browser, serve, wait};

    fn shows(browser: &mut Browser, sentence: &str) {
        wait(&format!("the page shows {sentence:?}"), || {
            let text = browser.text();
            text.contains(sentence).then_some(()).ok_or(text)
        });
    }

    #[test]
    fn an_update_is_shown_confirmed_followed_and_cancelled() {
        let directory = scratch("ui-updates-page");
        let source = Arc::new(ControllerService::new(&directory));
        let mut firmware = found();
        firmware["availability"] = json!("no-information");
        firmware["found"] = Value::Null;
        source.world().firmware = firmware;
        let address = serve(Arc::<ControllerService>::clone(&source));
        let Some(mut browser) = Browser::open(&directory, address, "#/controller") else {
            return;
        };
        wait("the field for the token", || {
            browser.try_element("//input[@id='token']")
        });
        // Without the token the page asks for no firmware and offers no look for updates.
        browser.type_into("//input[@id='token']", TOKEN);
        browser.click("Use");

        // The list: the version, and that nobody knows of an update.
        shows(&mut browser, "1.0 (1) no information");
        assert!(!browser.text().contains("up to date"));
        browser.click("Look for firmware updates now");
        wait("the look for updates", || {
            let asked = source.world().take_asked();
            (asked == [(String::from("update_check"), json!({}))])
                .then_some(())
                .ok_or(format!("{asked:?}"))
        });

        browser.click("Show");
        shows(
            &mut browser,
            "Nobody who was asked says anything about this product.",
        );
        assert!(!browser.text().contains("Install this update"));

        // Found meanwhile: the page follows by itself.
        source.world().firmware = found();
        shows(&mut browser, "update to 2.0 (2)");
        shows(&mut browser, "the ledger (ledger “mainnet”), 1.2 MB");
        let link = browser.script(
            "const link = document.querySelector('a[target]');
             return [link.href, link.rel, link.target];",
        );
        assert_eq!(
            link,
            json!(["https://example.org/notes", "noopener noreferrer", "_blank"])
        );

        // The question names the device and both versions; without a yes nothing is sent.
        browser.click("Install this update…");
        shows(
            &mut browser,
            "Going back to the old version is usually not possible.",
        );
        let question = browser.script(
            "return document.querySelector('[aria-label=\"Install the update\"]').innerText;",
        );
        let question = question.as_str().expect("the question");
        for named in ["“Hall lamp” (node 3)", "1.0 (1)", "2.0 (2)"] {
            assert!(question.contains(named), "{question}");
        }
        browser.click("Do not install it");
        assert!(source.world().take_asked().is_empty());

        // Another version was found between question and answer: refused, and it says so.
        browser.click("Install this update…");
        source.world().firmware["found"]["version"] = json!(3);
        browser.click("Install the update");
        shows(
            &mut browser,
            "Nothing was installed. Look at what is found now.",
        );
        assert_eq!(
            source.world().take_asked(),
            [(
                String::from("update_install"),
                json!({"node": 3, "version": 2})
            )]
        );

        shows(&mut browser, "2.0 (3)");
        browser.click("Install this update…");
        browser.click("Install the update");
        shows(&mut browser, "The update has begun.");
        shows(&mut browser, "Downloading the file");
        source.world().firmware["update"]["step"] = json!("transferring");
        source.world().firmware["update"]["transfer"] = json!({"done": 2500, "size": 5000});
        shows(
            &mut browser,
            "Sending the file to the device: 2.5 kB of 5.0 kB (50 %).",
        );
        let progress = browser.script("return document.querySelector('progress').value;");
        assert_eq!(progress, json!(50));
        browser.click("Cancel the update");
        shows(&mut browser, "The update to version 3 was cancelled");
        assert_eq!(
            source.world().take_asked(),
            [
                ("update_install", json!({"node": 3, "version": 3})),
                ("update_cancel", json!({"node": 3})),
            ]
            .map(|(name, arguments)| (String::from(name), arguments))
        );

        // An address that is none is text and no link.
        source.world().firmware["found"]["release_notes"] = json!("javascript:alert(1)");
        shows(&mut browser, "javascript:alert(1)");
        assert_eq!(
            browser.script("return document.querySelector('a[target]');"),
            Value::Null
        );
        // A ledger that failed is said beside what is known.
        source.world().firmware["checked"]["error"] =
            json!("ledger mainnet: version 4: the answer is no JSON");
        shows(&mut browser, "Not everything could be asked");
    }
}
