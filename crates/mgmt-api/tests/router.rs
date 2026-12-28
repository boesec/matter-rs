//! The management API against a source with fixed data: every endpoint, the authentication,
//! the redaction of secrets and the writing of the configuration file.

mod common;

use std::fs;

use axum::http::{Method, StatusCode};
use common::{
    BROKER_PASSWORD, FakeSource, MANUAL_CODE, PASSCODE, QR_PAYLOAD, TOKEN, URL_PASSWORD, app,
    app_over, assert_no_secret, call, capture_log, config_text, get, log_records, scratch,
};
use matter_rs_config::{Diagnostic, Location, Severity};
use matter_rs_mgmt_api::{
    Access, MAX_BODY_BYTES, ReloadFailure, ReloadReport, ReloadResult, Unavailable, routes,
};
use serde_json::{Value, json};

const STATUS: &str = "/api/v1/status";
const DEVICES: &str = "/api/v1/devices";
const PAIRING: &str = "/api/v1/pairing";
const PAIRING_CODE: &str = "/api/v1/pairing/code";
const CONFIG: &str = "/api/v1/config";
const VALIDATE: &str = "/api/v1/config/validate";
const RELOAD: &str = "/api/v1/config/reload";

fn put(path: &str) -> common::Call {
    call(Method::PUT, path)
}

fn post(path: &str) -> common::Call {
    call(Method::POST, path)
}

/// The entity tag of the configuration file, as `GET /config` returns it.
async fn current_etag(app: &axum::Router) -> String {
    let answer = get(CONFIG).authorized().send(app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    answer.header("etag").expect("an entity tag").to_owned()
}

/// The redacted configuration text, as `GET /config` returns it.
async fn shown_config(app: &axum::Router) -> String {
    let answer = get(CONFIG).authorized().send(app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    answer.json()["toml"].as_str().expect("the text").to_owned()
}

#[tokio::test]
async fn status_reports_version_node_and_adapters() {
    let (app, _) = app("status", false);
    let answer = get(STATUS).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.header("content-type"),
        Some("application/json"),
        "{:?}",
        answer.headers
    );
    let mut status = answer.json();
    // A build with the controller's routes also says what the service runs as: this source is
    // a service in bridge mode.
    if cfg!(feature = "controller") {
        let object = status.as_object_mut().expect("an object");
        assert_eq!(object.remove("mode"), Some(json!("bridge")));
        assert_eq!(object.remove("controller"), Some(Value::Null));
    }
    assert_eq!(
        status,
        json!({
            "version": "1.2.3",
            "node": {
                "running": true,
                "commissioned": false,
                "window_open": true,
                "fabric_count": 0,
            },
            "adapters": [
                { "id": "home", "kind": "mqtt", "health": { "state": "healthy" } },
                {
                    "id": "second",
                    "kind": "mqtt",
                    "health": { "state": "degraded", "detail": "broker unreachable" },
                },
            ],
            "reload": null,
        })
    );
}

/// A service whose node advertises over Bluetooth says what the node does about it and
/// where it stands with the Wi-Fi of its machine; every other service answers without the
/// key (the test above compares the whole answer).
#[tokio::test]
async fn status_of_a_node_that_advertises_says_what_it_does_about_it() {
    let source = FakeSource::new(&scratch("status-bluetooth"));
    *source.bluetooth_pairing.lock().unwrap() = Some(matter_rs_mgmt_api::BluetoothPairing {
        advertising: "advertising",
        advertising_reason: None,
        host_wifi: "offered",
        host_wifi_fault: Some("access-denied"),
        host_wifi_message: Some("the system does not let the service"),
        missing_rights: vec![String::from("org.example.right")],
    });
    let app = app_over(source, false);
    let status = get(STATUS).send(&app).await.json();
    assert_eq!(
        status["bluetooth_pairing"],
        json!({
            "advertising": "advertising",
            "advertising_reason": null,
            "host_wifi": "offered",
            "host_wifi_fault": "access-denied",
            "host_wifi_message": "the system does not let the service",
            "missing_rights": ["org.example.right"],
        })
    );
}

#[tokio::test]
async fn status_of_a_node_that_is_not_running_invents_nothing() {
    let source = FakeSource::new(&scratch("status-stopped"));
    source.set_node(None, None, None);
    source.fake_window().max_fabrics = None;
    let app = app_over(source, false);
    let node = get(STATUS).send(&app).await.json()["node"].clone();
    assert_eq!(
        node,
        json!({
            "running": false,
            "commissioned": null,
            "window_open": null,
            "fabric_count": null,
        })
    );
    let pairing = get(PAIRING).send(&app).await.json();
    assert_eq!(pairing["commissioned"], Value::Null);
    assert_eq!(pairing["window_open"], Value::Null);
}

#[tokio::test]
async fn devices_list_key_name_parts_adapter_and_reachability() {
    let (app, _) = app("devices", false);
    let answer = get(DEVICES).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({
            "devices": [
                {
                    "key": "lamp",
                    "name": "Desk lamp",
                    "parts": [{ "kind": "dimmable-light", "label": null }],
                    "layout": "composed",
                    "adapter": "home",
                    "reachable": true,
                },
                {
                    "key": "strip",
                    "name": "Power strip",
                    "parts": [
                        { "kind": "on-off-plug-in-unit", "label": "left" },
                        { "kind": "on-off-plug-in-unit", "label": "right" },
                    ],
                    "layout": "composed",
                    "adapter": "second",
                    "reachable": null,
                },
                {
                    "key": "remote",
                    "name": "Remote",
                    "parts": [
                        { "kind": "generic-switch", "label": "up", "name": "Remote up" },
                        { "kind": "generic-switch", "label": null, "name": "Hall dimmer" },
                    ],
                    "layout": "split",
                    "adapter": "home",
                    "reachable": false,
                },
            ],
        })
    );
}

#[tokio::test]
async fn pairing_names_the_node_without_any_code() {
    for with_token in [false, true] {
        let (app, _) = app(&format!("pairing-{with_token}"), with_token);
        let request = if with_token {
            get(PAIRING).authorized()
        } else {
            get(PAIRING)
        };
        let answer = request.send(&app).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        assert_eq!(
            answer.json(),
            json!({
                "discriminator": 2049,
                "vendor_id": 0xFFF1,
                "product_id": 0x8001,
                "commissioned": false,
                "window_open": true,
                "window_kind": "basic",
                "window_seconds_left": null,
                "fabric_count": 0,
                "code_known": true,
                "max_fabrics": 7,
            })
        );
        assert_no_secret(&answer.text, "GET /pairing");
        assert!(!answer.text.contains("MT:"), "{}", answer.text);
    }
}

#[tokio::test]
async fn pairing_code_is_refused_without_a_configured_token() {
    let (app, _) = app("code-no-token", false);
    // On loopback, and whatever the request presents: there is no token to compare it with.
    for request in [get(PAIRING_CODE), get(PAIRING_CODE).bearer(TOKEN)] {
        let answer = request.send(&app).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.text);
        let body = answer.json();
        assert_eq!(body["error"], "token_required");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("`management.token`"), "{message}");
        assert!(!answer.text.contains(QR_PAYLOAD), "{}", answer.text);
        assert!(!answer.text.contains(MANUAL_CODE), "{}", answer.text);
    }
}

#[tokio::test]
async fn pairing_code_needs_the_token_and_every_access_is_logged() {
    capture_log();
    let (app, _) = app("code-token", true);

    for request in [
        get(PAIRING_CODE),
        get(PAIRING_CODE).bearer("not-the-token"),
        get(PAIRING_CODE).bearer(&TOKEN[..TOKEN.len() - 1]),
    ] {
        let answer = request.send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.text);
        assert_eq!(answer.json()["error"], "unauthorized");
        assert_no_secret(&answer.text, "401 of GET /pairing/code");
    }

    let answer = get(PAIRING_CODE)
        .authorized()
        .peer(Some("127.0.0.1:50123"))
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({ "qr_payload": QR_PAYLOAD, "manual_code": MANUAL_CODE })
    );
    assert_eq!(answer.header("cache-control"), Some("no-store"));

    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record.contains("pairing codes read by 127.0.0.1:50123")),
        "{records:#?}"
    );
    assert_no_secret(&records.join("\n"), "the log");
}

#[tokio::test]
async fn pairing_code_says_when_the_node_has_none() {
    let mut source = FakeSource::new(&scratch("code-unavailable"));
    source.code = Err(Unavailable(String::from("the node is not running")));
    let app = app_over(source, true);
    let answer = get(PAIRING_CODE).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.text
    );
    let body = answer.json();
    assert_eq!(body["error"], "pairing_code_unavailable");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("the node is not running"),
        "{body}"
    );
}

/// A node that has only the verifier of its passcode knows no code, now or later: that is not
/// a service that is unavailable, and `GET /pairing` says so beforehand.
#[tokio::test]
async fn pairing_code_of_a_node_with_a_verifier_is_unknown() {
    let mut source = FakeSource::new(&scratch("code-unknown"));
    source.code_known = false;
    let app = app_over(source, true);
    let pairing = get(PAIRING).authorized().send(&app).await;
    assert_eq!(pairing.json()["code_known"], false, "{}", pairing.text);

    let answer = get(PAIRING_CODE).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["error"], "pairing_code_unknown");
    assert!(
        body["message"].as_str().unwrap().contains("verifier"),
        "{body}"
    );
    // Whether there is a code is for those who may read it.
    let refused = get(PAIRING_CODE).send(&app).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn with_a_token_every_endpoint_needs_it() {
    let (app, path) = app("token-everywhere", true);
    let before = fs::read_to_string(&path).unwrap();

    let mut requests: Vec<(Method, String)> = routes()
        .into_iter()
        .map(|route| (route.method, route.path))
        .collect();
    // What the router does not serve is not answered without the token either.
    requests.push((Method::GET, String::from("/")));
    requests.push((Method::GET, String::from("/api/v1/unknown")));
    requests.push((Method::DELETE, String::from(CONFIG)));
    requests.push((Method::POST, String::from(STATUS)));

    for (method, path) in &requests {
        for request in [
            call(method.clone(), path),
            call(method.clone(), path).bearer("wrong"),
            // Being local does not replace the token.
            call(method.clone(), path)
                .host("localhost")
                .peer(Some("127.0.0.1:1")),
        ] {
            let answer = request.body(config_text()).send(&app).await;
            assert_eq!(
                answer.status,
                StatusCode::UNAUTHORIZED,
                "{method} {path}: {}",
                answer.text
            );
            assert_eq!(
                answer.header("www-authenticate"),
                Some("Bearer realm=\"matter-rs\""),
                "{method} {path}"
            );
            assert_eq!(answer.json()["error"], "unauthorized", "{method} {path}");
            assert_no_secret(&answer.text, "a 401");
        }
        // With the token the request gets past the gate, from any address and host name.
        let answer = call(method.clone(), path)
            .authorized()
            .host("bridge.example.org")
            .peer(Some("192.168.1.20:40000"))
            .send(&app)
            .await;
        assert_ne!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_ne!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn without_a_token_reads_are_open_to_local_clients_only() {
    let (app, path) = app("no-token", false);
    let before = fs::read_to_string(&path).unwrap();

    for route in routes() {
        let name = format!("{} {}", route.method, route.path);
        let request = || call(route.method.clone(), &route.path).body(config_text());
        match route.access {
            Access::Read => {
                // This configuration names no devices file: the answer that there is none
                // shows as well that the request passed the gate.
                let passed = if route.path.contains("/devices-file") {
                    StatusCode::NOT_FOUND
                } else if route.path.contains("/controller") {
                    // Likewise for a service in bridge mode, which this source is.
                    StatusCode::CONFLICT
                } else {
                    StatusCode::OK
                };
                for local in [
                    request(),
                    request().host("localhost:8080"),
                    request().host("127.0.0.1:8080"),
                    request().host("[::1]:8080").peer(Some("[::1]:40000")),
                ] {
                    let answer = local.send(&app).await;
                    assert_eq!(answer.status, passed, "{name}: {}", answer.text);
                }
                // A page that reaches the server under another name (DNS rebinding), and a
                // client on another machine.
                let answer = request().host("attacker.example").send(&app).await;
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(answer.json()["error"], "host_not_allowed", "{name}");
                let answer = request().peer(Some("192.168.1.20:40000")).send(&app).await;
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(answer.json()["error"], "not_local", "{name}");
                // A request without connection information is not known to be local.
                let answer = request().peer(None).send(&app).await;
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(answer.json()["error"], "not_local", "{name}");
            }
            Access::Token => {
                let answer = request().if_match("\"x\"").send(&app).await;
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(answer.json()["error"], "token_required", "{name}");
            }
            // Without its secret the route is one that does not exist.
            #[cfg(feature = "ble-proxy")]
            Access::Secret => {
                let answer = request().send(&app).await;
                assert_eq!(answer.status, StatusCode::NOT_FOUND, "{name}");
                let answer = request().peer(Some("192.168.1.20:40000")).send(&app).await;
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(answer.json()["error"], "not_local", "{name}");
            }
        }
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    assert!(!path.with_file_name("config.toml.bak").exists());
}

#[tokio::test]
async fn failed_authentication_is_logged_without_what_was_presented() {
    capture_log();
    let (app, _) = app("auth-log", true);
    let presented = "presented-SECRET-value-42";
    let answer = get("/api/v1/status?token=query-SECRET-value-43")
        .bearer(presented)
        .peer(Some("192.168.1.77:41000"))
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.text);
    assert!(!answer.text.contains(presented), "{}", answer.text);

    let records = log_records();
    let record = records
        .iter()
        .find(|record| record.contains("192.168.1.77:41000"))
        .unwrap_or_else(|| panic!("the failure is not logged: {records:#?}"));
    assert!(record.starts_with("WARN "), "{record}");
    assert!(
        record
            .contains("GET /api/v1/status from 192.168.1.77:41000 refused: authentication failed"),
        "{record}"
    );
    let log = records.join("\n");
    for hidden in [presented, "query-SECRET-value-43", "Bearer"] {
        assert!(!log.contains(hidden), "the log contains {hidden:?}: {log}");
    }
    assert_no_secret(&log, "the log");
}

#[tokio::test]
async fn config_is_shown_without_its_secrets() {
    let (app, path) = app("config-get", true);
    let answer = get(CONFIG).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_no_secret(&answer.text, "GET /config");

    let body = answer.json();
    assert_eq!(body["path"], path.display().to_string());
    assert_eq!(body["redacted"], "<redacted>");
    let shown = body["toml"].as_str().unwrap();
    assert_eq!(
        shown,
        config_text()
            .replace(&PASSCODE.to_string(), "\"<redacted>\"")
            .replace(TOKEN, "<redacted>")
            .replace(BROKER_PASSWORD, "<redacted>")
            .replace(
                &format!("mqtt://user:{URL_PASSWORD}@other.local"),
                "<redacted>"
            )
    );
    assert_eq!(
        body["config"],
        json!({
            "node": { "passcode": "<redacted>", "discriminator": 2049 },
            "state": { "dir": "state" },
            "bridge": {},
            "management": { "enabled": true, "token": "<redacted>" },
            "adapters": {
                "home": {
                    "kind": "mqtt",
                    "url": "mqtt://broker.local:1883",
                    "password": "<redacted>",
                },
                "second": { "kind": "mqtt", "url": "<redacted>", "name": "second" },
            },
        })
    );

    // The entity tag is a quoted validator, the same in header and body, stable while the
    // file is, and different once the file changes, also when only a secret does.
    let etag = answer.header("etag").expect("an entity tag").to_owned();
    assert!(
        etag.starts_with('"') && etag.ends_with('"') && etag.len() == 18,
        "{etag}"
    );
    assert_eq!(body["etag"], etag.as_str());
    assert_eq!(current_etag(&app).await, etag);
    let changed = config_text().replace(BROKER_PASSWORD, "another-broker-password");
    common::write_private(&path, &changed);
    assert_ne!(current_etag(&app).await, etag);
}

#[tokio::test]
async fn config_without_a_token_is_open_locally_and_still_redacted() {
    let (app, _) = app("config-get-open", false);
    let answer = get(CONFIG).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_no_secret(&answer.text, "GET /config without a token");
}

#[tokio::test]
async fn a_config_file_that_cannot_be_redacted_is_not_shown() {
    let (app, path) = app("config-broken", true);

    // Not TOML: where the secrets are is unknown.
    common::write_private(
        &path,
        &format!(
            "[node\npasscode = {PASSCODE}\n[management]\ntoken = \"{TOKEN}\npassword = '{BROKER_PASSWORD}\n"
        ),
    );
    let answer = get(CONFIG).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        answer.text
    );
    let body = answer.json();
    assert_eq!(body["error"], "config_not_shown");
    assert!(
        !body["diagnostics"].as_array().unwrap().is_empty(),
        "{body}"
    );
    assert_no_secret(&answer.text, "the answer for a broken file");
    assert!(answer.header("etag").is_none());

    // Not text at all.
    fs::write(&path, [0xFF, 0xFE, 0x00]).unwrap();
    let answer = get(CONFIG).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "config_not_shown");

    // Gone.
    fs::remove_file(&path).unwrap();
    let answer = get(CONFIG).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "config_unreadable");
}

#[tokio::test]
async fn validate_answers_the_diagnostics() {
    let (app, path) = app("validate", true);
    let before = fs::read_to_string(&path).unwrap();

    // The configuration as it was shown: the placeholders stand for the current secrets.
    let shown = shown_config(&app).await;
    let answer = post(VALIDATE)
        .authorized()
        .body(shown.clone())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json(), json!({ "valid": true, "diagnostics": [] }));

    // Errors come with their place; the answer is still 200, it is the answer to a question.
    let invalid = shown.replace("discriminator = 2049", "discriminator = 5000");
    let answer = post(VALIDATE).authorized().body(invalid).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({
            "valid": false,
            "diagnostics": [{
                "file": path.display().to_string(),
                "severity": "error",
                "line": 4,
                "column": 17,
                "message": "`node.discriminator` must be between 0 and 4095",
            }],
        })
    );

    // Warnings do not make it invalid.
    let weak = shown.replace("token = \"<redacted>\"", "token = \"short\"");
    let body = post(VALIDATE)
        .authorized()
        .body(weak)
        .send(&app)
        .await
        .json();
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["diagnostics"][0]["severity"], "warning", "{body}");

    // Not TOML, and not text.
    let body = post(VALIDATE)
        .authorized()
        .body("[node\n")
        .send(&app)
        .await
        .json();
    assert_eq!(body["valid"], false, "{body}");
    assert_eq!(body["diagnostics"][0]["line"], 1, "{body}");
    let answer = post(VALIDATE)
        .authorized()
        .body(vec![0xFF, 0xFE])
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);
    assert_eq!(answer.json()["error"], "bad_request");

    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    assert!(!path.with_file_name("config.toml.bak").exists());
}

#[tokio::test]
async fn diagnostics_never_echo_a_secret() {
    let (app, _) = app("validate-secrets", true);
    // Secrets in the wrong place, of the wrong shape and in a file that is not TOML: the
    // diagnostics name the keys, never the values.
    for text in [
        format!("[node]\npasscode = \"{TOKEN}\"\ndiscriminator = 1\n"),
        format!(
            "[node]\npasscode = 11111111\ndiscriminator = 1\n[management]\ntoken = \"{TOKEN} \"\n"
        ),
        format!(
            "[node]\npasscode = {PASSCODE}\ndiscriminator = 1\npassword = \"{BROKER_PASSWORD}\"\n"
        ),
        format!(
            "[node]\npasscode = {PASSCODE}\ndiscriminator = 1\n[management]\ntoken = [\"{TOKEN}\"]\n"
        ),
        format!(
            "[node]\npasscode = {PASSCODE}\n[management]\ntoken = \"{TOKEN}\ndiscriminator = 1\n"
        ),
        format!(
            "[node]\npasscode = {PASSCODE}\ndiscriminator = 1\n[adapters.x]\nkind = \"mqtt\"\nurl = \"mqtt://u:{URL_PASSWORD}@\"\n"
        ),
        format!(
            "[node]\npasscode = {PASSCODE}\ndiscriminator = 1\n[adapters.home]\nkind = \"mqtt\"\nurl = 5\npassword = \"<redacted>\"\n[adapters.new]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = \"<redacted>\"\n"
        ),
    ] {
        let answer = post(VALIDATE)
            .authorized()
            .body(text.clone())
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        let body = answer.json();
        assert_eq!(body["valid"], false, "{text}\n{body}");
        assert_no_secret(&answer.text, "the diagnostics");
        assert!(!answer.text.contains("11111111"), "{}", answer.text);
    }
}

#[tokio::test]
async fn put_writes_atomically_keeps_a_backup_and_the_redacted_secrets() {
    let (app, path) = app("put", true);
    let backup = path.with_file_name("config.toml.bak");
    let original = fs::read_to_string(&path).unwrap();
    let etag = current_etag(&app).await;

    // Edit what was shown: one setting changes, one secret is replaced, the others stay
    // placeholders.
    let edited = shown_config(&app)
        .await
        .replace("discriminator = 2049", "discriminator = 77")
        .replace(
            "password = \"<redacted>\"",
            "password = \"a-new-broker-password\"",
        );
    assert!(edited.contains("passcode = \"<redacted>\""), "{edited}");

    let answer = put(CONFIG)
        .authorized()
        .if_match(&etag)
        .body(edited)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["restart_required"], true);
    assert_eq!(body["path"], path.display().to_string());
    assert_eq!(body["backup"], backup.display().to_string());
    assert_eq!(body["diagnostics"], json!([]));
    assert_no_secret(&answer.text, "the answer of PUT /config");
    assert!(
        !answer.text.contains("a-new-broker-password"),
        "{}",
        answer.text
    );

    // The file holds the edit with the kept secrets in full, the backup the previous file.
    let written = fs::read_to_string(&path).unwrap();
    assert_eq!(
        written,
        original
            .replace("discriminator = 2049", "discriminator = 77")
            .replace(BROKER_PASSWORD, "a-new-broker-password")
    );
    assert!(!written.contains("<redacted>"), "{written}");
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);

    // Nothing else is left in the directory.
    let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["config.toml", "config.toml.bak"]);

    // The answer carries the entity tag of the new file; the old one is stale now.
    let new_etag = answer.header("etag").expect("an entity tag").to_owned();
    assert_ne!(new_etag, etag);
    assert_eq!(body["etag"], new_etag.as_str());
    assert_eq!(current_etag(&app).await, new_etag);

    let again = put(CONFIG)
        .authorized()
        .if_match(&etag)
        .body(written.clone())
        .send(&app)
        .await;
    assert_eq!(
        again.status,
        StatusCode::PRECONDITION_FAILED,
        "{}",
        again.text
    );

    // A second write with the new tag replaces the backup.
    let second = written.replace("discriminator = 77", "discriminator = 78");
    let answer = put(CONFIG)
        .authorized()
        .if_match(&new_etag)
        .body(second.clone())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), second);
    assert_eq!(fs::read_to_string(&backup).unwrap(), written);
}

#[cfg(unix)]
#[tokio::test]
async fn put_keeps_the_file_private() {
    use std::os::unix::fs::PermissionsExt;

    let (app, path) = app("put-mode", true);
    let etag = current_etag(&app).await;
    let answer = put(CONFIG)
        .authorized()
        .if_match(&etag)
        .body(shown_config(&app).await)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    for file in [path.clone(), path.with_file_name("config.toml.bak")] {
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", file.display());
    }
}

#[tokio::test]
async fn put_of_an_invalid_config_is_422_and_writes_nothing() {
    let (app, path) = app("put-invalid", true);
    let original = fs::read_to_string(&path).unwrap();
    let etag = current_etag(&app).await;
    let shown = shown_config(&app).await;

    for (invalid, expected) in [
        (
            shown.replace("discriminator = 2049", "discriminator = 5000"),
            "`node.discriminator` must be between 0 and 4095",
        ),
        (String::from("[node\n"), "unclosed table"),
        (
            // A placeholder where the current file has nothing to keep.
            format!(
                "{shown}\n[adapters.new]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = \"<redacted>\"\n"
            ),
            "`adapters.new.password` is the placeholder",
        ),
        (
            // A listen address that would open the API without a token.
            shown.replace("token = \"<redacted>\"\n", "").replace(
                "enabled = true",
                "enabled = true\nlisten = \"0.0.0.0:8080\"",
            ),
            "needs a token",
        ),
    ] {
        let answer = put(CONFIG)
            .authorized()
            .if_match(&etag)
            .body(invalid)
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{expected}: {}",
            answer.text
        );
        let body = answer.json();
        assert_eq!(body["error"], "invalid_config");
        let diagnostics = body["diagnostics"].as_array().expect("diagnostics");
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["severity"] == "error"
                    && diagnostic["line"].is_u64()
                    && diagnostic["message"].as_str().unwrap().contains(expected)
            }),
            "{expected}: {body}"
        );
        assert_no_secret(&answer.text, "a 422");
        assert_eq!(answer.header("etag"), Some(etag.as_str()));
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_file_name("config.toml.bak").exists());
}

#[tokio::test]
async fn put_needs_the_entity_tag_of_the_current_file() {
    let (app, path) = app("put-etag", true);
    let original = fs::read_to_string(&path).unwrap();
    let etag = current_etag(&app).await;
    let shown = shown_config(&app).await;

    // Without `If-Match`.
    let answer = put(CONFIG)
        .authorized()
        .body(shown.clone())
        .send(&app)
        .await;
    assert_eq!(
        answer.status,
        StatusCode::PRECONDITION_REQUIRED,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "if_match_required");

    // With a tag that names no version, a weak tag, and `*`.
    let unquoted = etag.trim_matches('"').to_owned();
    for stale in ["\"0000000000000000\"", &format!("W/{etag}"), "*", &unquoted] {
        let answer = put(CONFIG)
            .authorized()
            .if_match(stale)
            .body(shown.clone())
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::PRECONDITION_FAILED,
            "{stale}: {}",
            answer.text
        );
        assert_eq!(answer.json()["error"], "config_changed", "{stale}");
        assert_eq!(answer.header("etag"), Some(etag.as_str()), "{stale}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    // The file changes on disk after the client read it.
    let changed = original.replace("discriminator = 2049", "discriminator = 1");
    common::write_private(&path, &changed);
    let answer = put(CONFIG)
        .authorized()
        .if_match(&etag)
        .body(shown.clone())
        .send(&app)
        .await;
    assert_eq!(
        answer.status,
        StatusCode::PRECONDITION_FAILED,
        "{}",
        answer.text
    );
    let current = answer.header("etag").expect("the current tag").to_owned();
    assert_ne!(current, etag);
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    assert!(!path.with_file_name("config.toml.bak").exists());

    // With the tag of the changed file the write goes through.
    let answer = put(CONFIG)
        .authorized()
        .if_match(&current)
        .body(shown)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
}

#[tokio::test]
async fn a_body_over_the_limit_is_413() {
    let (app, path) = app("too-large", true);
    let original = fs::read_to_string(&path).unwrap();
    let etag = current_etag(&app).await;

    // A valid configuration padded with a comment: at the limit it is read, one byte more is
    // refused.
    let padded = |size: usize| {
        let mut text = original.clone();
        text.push('#');
        text.push_str(&"x".repeat(size - text.len()));
        text
    };
    let at_limit = padded(MAX_BODY_BYTES);
    assert_eq!(at_limit.len(), 256 * 1024);
    let answer = post(VALIDATE).authorized().body(at_limit).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["valid"], true, "{}", answer.text);

    for request in [
        post(VALIDATE).authorized(),
        put(CONFIG).authorized().if_match(&etag),
    ] {
        let answer = request.body(padded(MAX_BODY_BYTES + 1)).send(&app).await;
        assert_eq!(
            answer.status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{}",
            answer.text
        );
        let body = answer.json();
        assert_eq!(body["error"], "body_too_large");
        assert!(
            body["message"].as_str().unwrap().contains("262144"),
            "{body}"
        );
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_file_name("config.toml.bak").exists());
}

#[tokio::test]
async fn unknown_paths_and_methods_answer_json() {
    let (app, _) = app("unknown", false);
    for path in [
        "/",
        "/api/v1",
        "/api/v1/unknown",
        "/api/v2/status",
        "/api/v1/status/",
    ] {
        let answer = get(path).send(&app).await;
        assert_eq!(
            answer.status,
            StatusCode::NOT_FOUND,
            "{path}: {}",
            answer.text
        );
        assert_eq!(answer.json()["error"], "not_found", "{path}");
    }
    let answer = call(Method::DELETE, CONFIG).send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::METHOD_NOT_ALLOWED,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "method_not_allowed");
}

#[tokio::test]
async fn answers_are_never_cached_and_carry_no_cors_header() {
    let (app, _) = app("headers", false);
    for path in [STATUS, CONFIG, "/api/v1/unknown", PAIRING_CODE] {
        let answer = get(path).host("localhost").send(&app).await;
        assert_eq!(answer.header("cache-control"), Some("no-store"), "{path}");
        assert_eq!(
            answer.header("x-content-type-options"),
            Some("nosniff"),
            "{path}"
        );
        assert!(
            answer
                .headers
                .keys()
                .all(|name| !name.as_str().starts_with("access-control-")),
            "{path}: {:?}",
            answer.headers
        );
    }
    // A preflight request is not answered as one.
    let answer = call(Method::OPTIONS, STATUS).send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::METHOD_NOT_ALLOWED,
        "{}",
        answer.text
    );
}

/// A reload report as a service would return it after a reload that applied most of a file.
fn reload_report(result: ReloadResult) -> ReloadReport {
    ReloadReport {
        time: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_765_800_000),
        trigger: String::from("api"),
        result,
        message: String::from("the configuration was reloaded"),
        restart_required: vec![String::from("network.port")],
        adapters_added: vec![String::from("garden")],
        adapters_removed: vec![String::from("attic")],
        adapters_restarted: vec![String::from("home")],
        devices_added: vec![String::from("porch")],
        devices_removed: vec![String::from("old")],
        devices_replaced: vec![String::from("lamp")],
        failed: vec![ReloadFailure {
            subject: String::from("adapter `cellar`"),
            message: String::from("the CA file cannot be read"),
        }],
        diagnostics: vec![Diagnostic {
            severity: Severity::Warning,
            file: String::from("config.toml"),
            location: Location { line: 4, column: 1 },
            message: String::from("the token is short"),
        }],
    }
}

fn reloading_app(
    name: &str,
    reload: Result<ReloadReport, Unavailable>,
    with_token: bool,
) -> axum::Router {
    let mut source = FakeSource::new(&scratch(name));
    source.reload = Some(reload);
    app_over(source, with_token)
}

#[tokio::test]
async fn reload_answers_with_its_report_and_the_status_keeps_it() {
    capture_log();
    let app = reloading_app("reload", Ok(reload_report(ReloadResult::Partial)), true);
    assert_eq!(
        get(STATUS).authorized().send(&app).await.json()["reload"],
        Value::Null
    );

    let answer = post(RELOAD)
        .authorized()
        .peer(Some("127.0.0.1:50321"))
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let expected = json!({
        "time": 1_765_800_000_u64,
        "trigger": "api",
        "result": "partial",
        "message": "the configuration was reloaded",
        "restart_required": ["network.port"],
        "adapters": { "added": ["garden"], "removed": ["attic"], "restarted": ["home"] },
        "devices": { "added": ["porch"], "removed": ["old"], "replaced": ["lamp"] },
        "failed": [
            { "subject": "adapter `cellar`", "message": "the CA file cannot be read" },
        ],
        "diagnostics": [
            {
                "file": "config.toml",
                "severity": "warning",
                "line": 4,
                "column": 1,
                "message": "the token is short",
            },
        ],
    });
    assert_eq!(answer.json(), expected);
    assert_eq!(answer.header("cache-control"), Some("no-store"));
    assert_no_secret(&answer.text, "POST /config/reload");

    // The last reload is part of the status from then on.
    assert_eq!(
        get(STATUS).authorized().send(&app).await.json()["reload"],
        expected
    );
    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record.contains("configuration reload requested by 127.0.0.1:50321")),
        "{records:#?}"
    );
}

#[tokio::test]
async fn reload_always_needs_the_token() {
    // Without a configured token the route is closed, also to a local client.
    let app = reloading_app(
        "reload-no-token",
        Ok(reload_report(ReloadResult::Applied)),
        false,
    );
    for request in [post(RELOAD), post(RELOAD).bearer(TOKEN)] {
        let answer = request.send(&app).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.text);
        assert_eq!(answer.json()["error"], "token_required");
    }
    assert_eq!(get(STATUS).send(&app).await.json()["reload"], Value::Null);

    let app = reloading_app(
        "reload-token",
        Ok(reload_report(ReloadResult::Applied)),
        true,
    );
    for request in [post(RELOAD), post(RELOAD).bearer("not-the-token")] {
        let answer = request.send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.text);
    }
    assert_eq!(
        get(STATUS).authorized().send(&app).await.json()["reload"],
        Value::Null
    );
    // Reloading is asked for, not read.
    let answer = get(RELOAD).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::METHOD_NOT_ALLOWED,
        "{}",
        answer.text
    );
}

#[tokio::test]
async fn reload_that_changed_nothing_is_an_error_with_its_reason() {
    let mut invalid = reload_report(ReloadResult::Invalid);
    invalid.message = String::from("config.toml is not valid; the running configuration stays");
    invalid.diagnostics[0].severity = Severity::Error;
    let mut refused = reload_report(ReloadResult::Refused);
    refused.message = String::from("the new configuration needs 24 endpoints, the limit is 23");
    let mut failed = reload_report(ReloadResult::Failed);
    failed.message = String::from("config.toml cannot be read");

    for (name, report, status, code) in [
        (
            "invalid",
            invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_config",
        ),
        ("refused", refused, StatusCode::CONFLICT, "reload_refused"),
        (
            "failed",
            failed,
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_unreadable",
        ),
    ] {
        let message = report.message.clone();
        let app = reloading_app(&format!("reload-{name}"), Ok(report), true);
        let answer = post(RELOAD).authorized().send(&app).await;
        assert_eq!(answer.status, status, "{name}: {}", answer.text);
        let body = answer.json();
        assert_eq!(body["error"], code, "{body}");
        assert_eq!(body["message"], message.as_str(), "{body}");
        if name == "invalid" {
            assert_eq!(
                body["diagnostics"],
                json!([
                    {
                        "file": "config.toml",
                        "severity": "error",
                        "line": 4,
                        "column": 1,
                        "message": "the token is short",
                    },
                ])
            );
        } else {
            assert_eq!(body.get("diagnostics"), None, "{body}");
        }
        // The failed reload is the last reload the status shows.
        let shown = get(STATUS).authorized().send(&app).await.json();
        assert_eq!(shown["reload"]["result"], name, "{shown}");
        assert_eq!(shown["reload"]["message"], message.as_str(), "{shown}");
    }
}

#[tokio::test]
async fn reload_of_a_source_that_cannot_reload_is_unavailable() {
    let app = reloading_app(
        "reload-unavailable",
        Err(Unavailable(String::from("the service is shutting down"))),
        true,
    );
    let answer = post(RELOAD).authorized().send(&app).await;
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.text
    );
    let body = answer.json();
    assert_eq!(body["error"], "reload_unavailable");
    assert_eq!(
        body["message"],
        "the configuration cannot be reloaded: the service is shutting down"
    );
}
