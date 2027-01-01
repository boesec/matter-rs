//! The routes of the service's updates of itself against a source that records what it is
//! asked: what each route asks for, how answers and refusals become HTTP, that every one of
//! them needs the token, and that what is no request never reaches the source.

#![cfg(feature = "self-update")]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{
    FakeSource, TOKEN, app_over, assert_no_secret, call, capture_log, get, log_records, scratch,
};
use matter_rs_engine::{BoxFuture, Secret};
use matter_rs_mgmt_api::{
    Access, Device, ManagementSource, Pairing, PairingCode, ReloadReport, SelfUpdateFailure,
    Status, Unavailable, router, routes,
};
use serde_json::{Map, Value, json};

const BASE: &str = "/api/v1/self-update";

/// The operations the fake was asked for, with their arguments.
type Asked = Arc<Mutex<Vec<(String, Value)>>>;

/// The fake source of the other tests as a service whose node takes updates of itself.
struct UpdatingSource {
    service: FakeSource,
    asked: Asked,
}

fn refusal(code: &str) -> SelfUpdateFailure {
    SelfUpdateFailure {
        code: String::from(code),
        message: format!("the fake says {code}"),
    }
}

impl ManagementSource for UpdatingSource {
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

    fn self_update(
        &self,
        op: &'static str,
        arguments: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, SelfUpdateFailure>> {
        Box::pin(async move {
            self.asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((String::from(op), Value::Object(arguments.clone())));
            match op {
                "status" => Ok(json!({ "enabled": true, "state": "waiting-for-consent",
                                       "offer": { "version": 1_001_001 },
                                       "download": { "done": 5, "size": 10 } })),
                "check" => Ok(json!({ "asking": 1 })),
                "allow" if arguments.get("minutes") == Some(&json!(5000)) => {
                    Err(refusal("invalid_request"))
                }
                "allow" if arguments.get("minutes") == Some(&json!(7)) => {
                    Err(refusal("confirmation_not_local"))
                }
                "allow" => Ok(json!({ "minutes": arguments.get("minutes").cloned()
                                                          .unwrap_or(json!(15)) })),
                "install" => match arguments["version"].as_str() {
                    Some("1.1.0" | "1001001") => {
                        Ok(json!({ "installing": { "version": 1_001_001 } }))
                    }
                    Some("busy") => Err(refusal("update_in_progress")),
                    Some("none") => Err(refusal("no_provider")),
                    Some("stopping") => Err(refusal("self_update_unavailable")),
                    Some("odd") => Err(refusal("a_code_of_tomorrow")),
                    _ => Err(refusal("unknown_offer")),
                },
                "cancel" => Err(refusal("too_late")),
                _ => Err(refusal("invalid_request")),
            }
        })
    }
}

fn updating_app(name: &str, with_token: bool) -> (Router, Asked) {
    let asked: Asked = Arc::default();
    let source = UpdatingSource {
        service: FakeSource::new(&scratch(name)),
        asked: Arc::clone(&asked),
    };
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    (router(Arc::new(source), token), asked)
}

fn asked(asked: &Asked) -> Vec<(String, Value)> {
    asked.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn post(path: &str) -> common::Call {
    call(Method::POST, &format!("{BASE}/{path}")).authorized()
}

#[tokio::test]
async fn every_route_needs_the_token_the_state_included() {
    let ours: Vec<_> = routes()
        .into_iter()
        .filter(|route| route.path.starts_with(BASE))
        .collect();
    let listed: Vec<String> = ours
        .iter()
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    assert_eq!(
        listed,
        [
            "GET /api/v1/self-update",
            "POST /api/v1/self-update/check",
            "POST /api/v1/self-update/allow",
            "POST /api/v1/self-update/install",
            "POST /api/v1/self-update/cancel",
        ]
    );
    assert!(ours.iter().all(|route| route.access == Access::Token));

    // A service without a token serves none of them.
    let (app, log) = updating_app("self-update-no-token", false);
    for route in &ours {
        let answer = call(route.method.clone(), &route.path).send(&app).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", route.path);
        assert_eq!(answer.json()["error"], "token_required");
    }
    // With a token nothing is served without it, or with another one.
    let (app, log_with) = updating_app("self-update-token", true);
    for route in &ours {
        for token in [None, Some("a wrong token")] {
            let request = call(route.method.clone(), &route.path).body(r#"{"version":"1.1.0"}"#);
            let request = match token {
                Some(token) => request.bearer(token),
                None => request,
            };
            let answer = request.send(&app).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", route.path);
        }
    }
    assert_eq!(asked(&log), []);
    assert_eq!(asked(&log_with), []);
}

#[tokio::test]
async fn each_route_is_one_operation_of_the_source() {
    capture_log();
    let (app, log) = updating_app("self-update-routes", true);

    let answer = get(BASE).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["state"], "waiting-for-consent");
    assert_eq!(answer.json()["download"], json!({ "done": 5, "size": 10 }));
    assert_no_secret(&answer.text, "GET /self-update");

    let answer = post("check").send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json(), json!({ "asking": 1 }));

    // The window: the default without a body, with an empty one, and with the minutes.
    for (body, minutes) in [("", 15), ("  ", 15), ("{}", 15), (r#"{"minutes": 30}"#, 30)] {
        let answer = post("allow").body(body).send(&app).await;
        assert_eq!(answer.status, StatusCode::OK, "{body:?}: {}", answer.text);
        assert_eq!(answer.json(), json!({ "minutes": minutes }), "{body:?}");
    }

    // The version as its text or as its number.
    for body in [r#"{"version": "1.1.0"}"#, r#"{"version": 1001001}"#] {
        let answer = post("install").body(body).send(&app).await;
        assert_eq!(answer.status, StatusCode::OK, "{body}: {}", answer.text);
        assert_eq!(answer.json()["installing"]["version"], 1_001_001);
    }

    assert_eq!(
        asked(&log),
        [
            (String::from("status"), json!({})),
            (String::from("check"), json!({})),
            (String::from("allow"), json!({})),
            (String::from("allow"), json!({})),
            (String::from("allow"), json!({})),
            (String::from("allow"), json!({ "minutes": 30 })),
            (String::from("install"), json!({ "version": "1.1.0" })),
            (String::from("install"), json!({ "version": "1001001" })),
        ]
    );
    let records = log_records().join("\n");
    assert!(
        records.contains("the installation of an update of the service requested by"),
        "{records}"
    );
    assert_no_secret(&records, "the log");
}

#[tokio::test]
async fn a_refusal_has_its_code_and_its_status() {
    let (app, _) = updating_app("self-update-refusals", true);
    for (path, body, status, code) in [
        ("install", r#"{"version": "9.9.9"}"#, 404, "unknown_offer"),
        (
            "install",
            r#"{"version": "busy"}"#,
            409,
            "update_in_progress",
        ),
        ("install", r#"{"version": "none"}"#, 409, "no_provider"),
        (
            "install",
            r#"{"version": "stopping"}"#,
            503,
            "self_update_unavailable",
        ),
        (
            "install",
            r#"{"version": "odd"}"#,
            500,
            "a_code_of_tomorrow",
        ),
        ("allow", r#"{"minutes": 7}"#, 409, "confirmation_not_local"),
        ("allow", r#"{"minutes": 5000}"#, 400, "invalid_request"),
        ("cancel", "", 409, "too_late"),
    ] {
        let answer = post(path).body(body).send(&app).await;
        assert_eq!(
            answer.status.as_u16(),
            status,
            "{path} {body}: {}",
            answer.text
        );
        assert_eq!(
            answer.json(),
            json!({ "error": code, "message": format!("the fake says {code}") }),
            "{path} {body}"
        );
    }
}

#[tokio::test]
async fn what_is_no_request_never_reaches_the_service() {
    let (app, log) = updating_app("self-update-invalid", true);
    let long = format!(r#"{{"version": "{}"}}"#, "1".repeat(65));
    let huge = format!(r#"{{"version": "{}"}}"#, "1".repeat(2 * 1024 * 1024));
    for (path, body, status) in [
        ("install", "", 400),
        ("install", "{}", 400),
        ("install", "[]", 400),
        ("install", "{", 400),
        ("install", r#"{"version": ""}"#, 400),
        ("install", r#"{"version": null}"#, 400),
        ("install", r#"{"version": -1}"#, 400),
        ("install", r#"{"version": 1.5}"#, 400),
        ("install", r#"{"version": ["1.1.0"]}"#, 400),
        ("install", r#"{"version": "1.1.0", "force": true}"#, 400),
        ("install", long.as_str(), 400),
        ("install", huge.as_str(), 413),
        ("allow", r#"{"minutes": "30"}"#, 400),
        ("allow", r#"{"minutes": -5}"#, 400),
        ("allow", r#"{"minutes": 2.5}"#, 400),
        ("allow", r#"{"minutes": 4294967296}"#, 400),
        ("allow", r#"{"minutes": 30, "version": "1.1.0"}"#, 400),
        ("allow", "\"30\"", 400),
        ("check", r#"{"provider": 1}"#, 400),
        ("cancel", r#"{"force": true}"#, 400),
    ] {
        let answer = post(path).body(body).send(&app).await;
        let shown: String = body.chars().take(60).collect();
        assert_eq!(
            answer.status.as_u16(),
            status,
            "{path} {shown}: {}",
            answer.text
        );
        let code = if status == 413 {
            "body_too_large"
        } else {
            "invalid_request"
        };
        assert_eq!(answer.json()["error"], code, "{path} {shown}");
    }
    assert_eq!(asked(&log), []);
}

#[tokio::test]
async fn a_service_that_takes_no_updates_refuses_by_name() {
    let app = app_over(FakeSource::new(&scratch("self-update-off")), true);
    for route in routes()
        .into_iter()
        .filter(|route| route.path.starts_with(BASE))
    {
        let answer = call(route.method.clone(), &route.path)
            .authorized()
            .body(r#"{"version": "1.1.0"}"#)
            .send(&app)
            .await;
        // The body of `install` is no body of the others: those are refused as requests.
        if route.path.ends_with("/install") || route.method == Method::GET {
            assert_eq!(
                answer.status,
                StatusCode::CONFLICT,
                "{}: {}",
                route.path,
                answer.text
            );
            assert_eq!(answer.json()["error"], "self_update_off");
        } else {
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", route.path);
        }
    }
    let answer = call(Method::POST, &format!("{BASE}/check"))
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(answer.json()["error"], "self_update_off");
}
