//! The static site next to the API (Cargo feature `site`): the files are served under their
//! paths with their media types and a strict content security policy, the API is unchanged,
//! and the gate of the site is the one a browser can pass: open with a token (the API behind
//! it is not), local clients only without one.

#![cfg(feature = "site")]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{FakeSource, TOKEN, call, capture_log, get, log_records, scratch};
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::{CONTENT_SECURITY_POLICY, Site, SiteFile, router_with_site};

const FILES: &[SiteFile] = &[
    SiteFile {
        path: "/",
        content_type: "text/html; charset=utf-8",
        body: b"<!doctype html><title>site</title>",
    },
    SiteFile {
        path: "/app.js",
        content_type: "text/javascript; charset=utf-8",
        body: b"export default function init() {}",
    },
    SiteFile {
        path: "/app_bg.wasm",
        content_type: "application/wasm",
        body: b"\0asm\x01\0\0\0",
    },
    // Not servable: below the API, and a path that is taken.
    SiteFile {
        path: "/api/v1/status",
        content_type: "text/plain",
        body: b"shadow",
    },
    SiteFile {
        path: "/app.js",
        content_type: "text/plain",
        body: b"second",
    },
];

fn app(name: &str, with_token: bool) -> Router {
    let source = FakeSource::new(&scratch(name));
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    router_with_site(Arc::new(source), token, Site::new(FILES))
}

#[tokio::test]
async fn the_files_are_served_with_their_types_and_a_strict_policy() {
    let app = app("site-files", false);
    for file in &FILES[..3] {
        let answer = get(file.path).send(&app).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", file.path);
        assert_eq!(answer.header("content-type"), Some(file.content_type));
        assert_eq!(answer.text.as_bytes(), file.body, "{}", file.path);
        assert_eq!(
            answer.header("content-security-policy"),
            Some(CONTENT_SECURITY_POLICY)
        );
        assert_eq!(answer.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(answer.header("cache-control"), Some("no-store"));
        assert_eq!(answer.header("referrer-policy"), Some("no-referrer"));
    }
}

#[test]
fn the_policy_allows_nothing_inline_and_nothing_foreign() {
    let policy = CONTENT_SECURITY_POLICY;
    assert!(policy.starts_with("default-src 'self';"), "{policy}");
    assert!(
        policy.contains("script-src 'self' 'wasm-unsafe-eval';"),
        "{policy}"
    );
    for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "*", "data:", "http"] {
        assert!(!policy.contains(forbidden), "{forbidden} in {policy}");
    }
    for directive in [
        "frame-ancestors 'none'",
        "base-uri 'none'",
        "object-src 'none'",
    ] {
        assert!(
            policy.contains(directive),
            "{directive} missing in {policy}"
        );
    }
}

#[tokio::test]
async fn the_api_is_unchanged_next_to_the_site() {
    let app = app("site-api", false);
    let status = get("/api/v1/status").send(&app).await;
    assert_eq!(status.status, StatusCode::OK);
    // A site file cannot shadow a route of the API: the answer is the API's.
    assert!(status.json()["version"].is_string(), "{}", status.text);
    assert_eq!(status.header("content-security-policy"), None);
    // Nor replace a file that is already there.
    let script = get("/app.js").send(&app).await;
    assert_eq!(script.text.as_bytes(), FILES[1].body);

    let missing = get("/nowhere.js").send(&app).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json()["error"], "not_found");
    let wrong = call(Method::POST, "/").send(&app).await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong.json()["error"], "method_not_allowed");
    // HEAD is GET without the body.
    let head = call(Method::HEAD, "/").send(&app).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header("content-type"), Some(FILES[0].content_type));
}

#[tokio::test]
async fn with_a_token_the_site_is_open_and_the_api_is_not() {
    let app = app("site-token", true);
    // A browser loads the page without presenting anything, from anywhere.
    for peer in [Some("127.0.0.1:50000"), Some("192.168.1.20:50000")] {
        for file in &FILES[..3] {
            let answer = get(file.path)
                .peer(peer)
                .host("bridge.example:8080")
                .send(&app)
                .await;
            assert_eq!(answer.status, StatusCode::OK, "{} from {peer:?}", file.path);
        }
    }
    // Everything else still needs the token: the API, unknown paths, wrong methods.
    for path in ["/api/v1/status", "/api/v1/config", "/nowhere.js"] {
        let answer = get(path).send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let api = get("/api/v1/status").authorized().send(&app).await;
    assert_eq!(api.status, StatusCode::OK);
}

#[tokio::test]
async fn without_a_token_the_site_is_for_local_clients_only() {
    capture_log();
    let app = app("site-local", false);
    let local = get("/").host("localhost:8080").send(&app).await;
    assert_eq!(local.status, StatusCode::OK);

    let remote = get("/").peer(Some("192.168.1.20:50000")).send(&app).await;
    assert_eq!(remote.status, StatusCode::FORBIDDEN);
    assert_eq!(remote.json()["error"], "not_local");
    let unknown = get("/app.js").peer(None).send(&app).await;
    assert_eq!(unknown.status, StatusCode::FORBIDDEN);
    // A page under a foreign name that points at the loopback address gets nothing.
    let rebound = get("/app_bg.wasm").host("evil.example").send(&app).await;
    assert_eq!(rebound.status, StatusCode::FORBIDDEN);
    assert_eq!(rebound.json()["error"], "host_not_allowed");
    assert!(!rebound.text.contains("asm"), "{}", rebound.text);

    let refusals: Vec<String> = log_records()
        .into_iter()
        .filter(|record| record.contains("refused"))
        .collect();
    assert!(
        refusals
            .iter()
            .any(|record| record.contains("GET /app_bg.wasm")),
        "{refusals:?}"
    );
}
