//! The routes of the controller against a source with a fake controller: what each route
//! asks the source for, how answers and failures become HTTP, who may call what, and that a
//! pairing code is neither logged nor answered.

#![cfg(feature = "controller")]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{FakeSource, TOKEN, app_over, call, capture_log, get, log_records, scratch};
use matter_rs_engine::{BoxFuture, Secret};
use matter_rs_mgmt_api::{
    Access, ControllerFailure, ControllerSummary, Device, ManagementSource, Pairing, PairingCode,
    ReloadReport, Status, Unavailable, router, routes,
};
use serde_json::{Map, Value, json};

/// What the fake controller answers to an operation with its arguments.
type FakeController =
    Box<dyn Fn(&str, &Map<String, Value>) -> Result<Value, ControllerFailure> + Send + Sync>;

/// The fake source of the other tests as a service in controller mode: everything but the
/// controller is what that source answers.
struct ControllerSource {
    service: FakeSource,
    controller: FakeController,
}

impl ManagementSource for ControllerSource {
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

    fn controller_summary(&self) -> Option<ControllerSummary> {
        Some(ControllerSummary {
            state: String::from("running"),
            reason: None,
        })
    }

    fn controller(
        &self,
        op: &'static str,
        arguments: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, ControllerFailure>> {
        Box::pin(async move { (self.controller)(op, &arguments) })
    }
}

const PAIRING_CODE: &str = "34970112332";
/// The pairing codes of a window the fake controller opened on a device.
const WINDOW_CODE: &str = "21987604431";
const WINDOW_QR: &str = "MT:W0GU2OTB00KA0648G00";

/// The operations the fake controller was asked for, with their arguments.
type Asked = Arc<Mutex<Vec<(String, Value)>>>;

fn failure(code: &str) -> ControllerFailure {
    let mut details = Map::new();
    details.insert(String::from("node"), json!(99));
    ControllerFailure {
        code: String::from(code),
        message: format!("the fake says {code}"),
        details,
    }
}

/// The router over a source whose controller records what it is asked and answers with
/// fixed data.
fn controller_app(name: &str, with_token: bool) -> (Router, Asked) {
    let asked: Asked = Arc::default();
    let record = Arc::clone(&asked);
    let controller: FakeController = Box::new(move |op, arguments| {
        record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((String::from(op), Value::Object(arguments.clone())));
        match op {
            "state" => Ok(json!({"mode": "controller", "state": "running", "max_nodes": 128})),
            "nodes" => Ok(json!({"nodes": [{"node": 2, "label": "lamp"}], "max_nodes": 128})),
            "node" if arguments["node"] == 2 => Ok(json!({"node": 2, "endpoints": []})),
            "node" => Err(failure("unknown_node")),
            "discover" => Ok(json!({"window_s": 5, "devices": []})),
            "commission" if arguments.get("code").is_none() => Err(failure("invalid_request")),
            "commission" if arguments["code"] == "busy" => {
                Err(failure("commissioning_in_progress"))
            }
            "commission" => Ok(json!({"id": 7, "state": "running", "node": 3})),
            "commissioning" => Ok(json!({"id": arguments["id"], "state": "succeeded"})),
            "cancel" if arguments["id"] == 7 => Ok(json!({"id": 7, "state": "running"})),
            "cancel" => Ok(json!({"id": arguments["id"], "state": "cancelled"})),
            "label" => Ok(json!({"node": arguments["node"], "label": arguments["label"]})),
            "exposure" | "expose" if arguments["node"] == 99 => Err(failure("unknown_node")),
            "expose" if arguments.get("topic") == Some(&json!("taken")) => {
                Err(failure("topic_taken"))
            }
            "exposure" | "expose" => Ok(json!({
                "node": arguments["node"],
                "topic": arguments.get("topic").cloned().unwrap_or(json!("hall")),
                "mirrored": true,
                "set": true,
                "bridged": arguments.get("bridged").cloned().unwrap_or(json!("none")),
                "parts": [{"endpoint": 1, "kind": "on-off-light", "features": [],
                           "label": null, "bridged": false}],
                "not_exposed": [{"endpoint": 0, "device_types": [22],
                                 "reason": "structure of the node"}],
            })),
            "remove" if arguments["node"] == 2 => {
                Ok(json!({"node": 2, "removed": true, "fabric": "removed"}))
            }
            "remove" => Ok(json!({"node": arguments["node"], "removed": false})),
            "window_open" if arguments["node"] == 3 => Err(failure("window_already_open")),
            "window_open" if arguments["node"] == 4 => Err(failure("node_unreachable")),
            "window_open" if arguments["node"] == 5 => Err(failure("device_refused")),
            "window_open" => Ok(json!({
                "node": arguments["node"],
                "manual_code": WINDOW_CODE,
                "qr_text": WINDOW_QR,
                "minutes": arguments.get("minutes").cloned().unwrap_or(json!(15)),
            })),
            "window_close" if arguments["node"] == 3 => Err(failure("no_window_open")),
            "window_close" => Ok(json!({"node": arguments["node"], "closed": true})),
            "admins" => Ok(json!({"node": arguments["node"], "admins": [
                {"fabric_index": 1, "vendor_id": 65521, "fabric_id": "0000000000000FAB",
                 "ours": true},
                {"fabric_index": 2, "vendor_id": 24582, "fabric_id": "00000000000011AA",
                 "ours": false},
            ]})),
            "admin_remove" if arguments["fabric_index"] == 1 => Err(failure("own_fabric")),
            "admin_remove" if arguments["fabric_index"] == 9 => Err(failure("unknown_admin")),
            "admin_remove"
                if arguments.get("vendor_id").is_none() || arguments.get("fabric_id").is_none() =>
            {
                Err(failure("confirmation_missing"))
            }
            "admin_remove" if arguments["fabric_id"] != "00000000000011AA" => {
                Err(failure("admin_changed"))
            }
            "admin_remove" => Ok(json!({
                "node": arguments["node"],
                "removed": {"fabric_index": arguments["fabric_index"]},
            })),
            other => panic!("unknown operation {other}"),
        }
    });
    let source = ControllerSource {
        service: FakeSource::new(&scratch(name)),
        controller,
    };
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    (router(Arc::new(source), token), asked)
}

fn last(asked: &Asked) -> (String, Value) {
    asked
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .last()
        .cloned()
        .expect("the controller was asked")
}

fn count(asked: &Asked) -> usize {
    asked.lock().unwrap_or_else(PoisonError::into_inner).len()
}

#[tokio::test]
async fn state_and_nodes_are_read_like_the_devices() {
    let (app, asked) = controller_app("controller-read", false);
    let answer = get("/api/v1/controller").send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["state"], "running");
    assert_eq!(last(&asked), (String::from("state"), json!({})));

    let answer = get("/api/v1/controller/nodes").send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["nodes"][0]["label"], "lamp");
    assert_eq!(last(&asked), (String::from("nodes"), json!({})));

    // The status names the mode and the controller.
    let status = get("/api/v1/status").send(&app).await.json();
    assert_eq!(status["mode"], "controller");
    assert_eq!(
        status["controller"],
        json!({"state": "running", "reason": null})
    );
}

#[tokio::test]
async fn everything_else_needs_the_token() {
    // Without a token configured the routes are closed, also on loopback, and the
    // controller is not asked.
    let (app, asked) = controller_app("controller-closed", false);
    for (method, path) in [
        (Method::GET, "/api/v1/controller/nodes/2"),
        (Method::DELETE, "/api/v1/controller/nodes/2"),
        (Method::PUT, "/api/v1/controller/nodes/2/label"),
        (Method::GET, "/api/v1/controller/nodes/2/exposure"),
        (Method::PATCH, "/api/v1/controller/nodes/2/exposure"),
        (Method::POST, "/api/v1/controller/nodes/2/window"),
        (Method::DELETE, "/api/v1/controller/nodes/2/window"),
        (Method::GET, "/api/v1/controller/nodes/2/admins"),
        (Method::DELETE, "/api/v1/controller/nodes/2/admins/2"),
        (Method::POST, "/api/v1/controller/discover"),
        (Method::POST, "/api/v1/controller/commissioning"),
        (Method::GET, "/api/v1/controller/commissioning/7"),
        (Method::DELETE, "/api/v1/controller/commissioning/7"),
    ] {
        let answer = call(method.clone(), path).send(&app).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(answer.json()["error"], "token_required");
    }
    assert_eq!(count(&asked), 0);

    // With a token configured nothing is served without it.
    let (app, asked) = controller_app("controller-token", true);
    for route in routes()
        .into_iter()
        .filter(|route| route.path.starts_with("/api/v1/controller"))
    {
        let path = route
            .path
            .replace("{node}", "2")
            .replace("{id}", "7")
            .replace("{fabric_index}", "2");
        let answer = call(route.method.clone(), &path).send(&app).await;
        assert_eq!(
            answer.status,
            StatusCode::UNAUTHORIZED,
            "{} {path}",
            route.method
        );
        let answer = call(route.method.clone(), &path)
            .bearer("a wrong token")
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::UNAUTHORIZED,
            "{} {path}",
            route.method
        );
    }
    assert_eq!(count(&asked), 0);
}

#[tokio::test]
async fn the_routes_that_need_no_token_are_the_state_and_the_list() {
    let open: Vec<String> = routes()
        .into_iter()
        .filter(|route| route.path.starts_with("/api/v1/controller"))
        .filter(|route| route.access == Access::Read)
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    assert_eq!(
        open,
        ["GET /api/v1/controller", "GET /api/v1/controller/nodes"]
    );
}

#[tokio::test]
async fn a_node_is_shown_labelled_and_removed() {
    let (app, asked) = controller_app("controller-node", true);
    let answer = get("/api/v1/controller/nodes/2")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("node"), json!({"node": 2})));

    let answer = get("/api/v1/controller/nodes/99")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({"error": "unknown_node", "message": "the fake says unknown_node", "node": 99})
    );

    for path in [
        "/api/v1/controller/nodes/two",
        "/api/v1/controller/nodes/-2",
        "/api/v1/controller/nodes/99999999999999999999999",
    ] {
        let before = count(&asked);
        let answer = get(path).authorized().send(&app).await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{path}: {}",
            answer.text
        );
        assert_eq!(answer.json()["error"], "invalid_request");
        assert_eq!(count(&asked), before, "{path}");
    }

    let answer = call(Method::PUT, "/api/v1/controller/nodes/2/label")
        .authorized()
        .body(r#"{"label": "desk"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("label"), json!({"node": 2, "label": "desk"}))
    );
    let answer = call(Method::PUT, "/api/v1/controller/nodes/2/label")
        .authorized()
        .body(r#"{"label": null}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked).1["label"], Value::Null);
    // A body without the label is not a request to clear it.
    for body in ["", "{}", "[]", "\"desk\"", "{\"label\":"] {
        let before = count(&asked);
        let answer = call(Method::PUT, "/api/v1/controller/nodes/2/label")
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(answer.json()["error"], "invalid_request");
        assert_eq!(count(&asked), before);
    }

    let answer = call(Method::DELETE, "/api/v1/controller/nodes/2")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["fabric"], "removed");
    assert_eq!(last(&asked), (String::from("remove"), json!({"node": 2})));
    // A removal that has not ended is accepted, not done.
    let answer = call(Method::DELETE, "/api/v1/controller/nodes/3?wait_s=0")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("remove"), json!({"node": 3, "wait_s": 0}))
    );
    let answer = call(Method::DELETE, "/api/v1/controller/nodes/3?force=1")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);
}

#[tokio::test]
async fn a_commissioning_is_accepted_followed_and_cancelled() {
    capture_log();
    let (app, asked) = controller_app("controller-commission", true);
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .body(json!({"code": PAIRING_CODE, "label": "lamp"}).to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(
        answer.header("location"),
        Some("/api/v1/controller/commissioning/7")
    );
    assert_eq!(
        answer.json(),
        json!({"id": 7, "state": "running", "node": 3})
    );
    assert_eq!(
        last(&asked),
        (
            String::from("commission"),
            json!({"code": PAIRING_CODE, "label": "lamp"})
        )
    );
    // The code went to the controller and nowhere else.
    assert!(!answer.text.contains(PAIRING_CODE));
    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record.contains("commissioning requested by 127.0.0.1:50000")),
        "{records:?}"
    );
    for record in &records {
        assert!(!record.contains(PAIRING_CODE), "{record}");
        assert!(!record.contains(TOKEN), "{record}");
    }

    let answer = get("/api/v1/controller/commissioning/7")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("commissioning"), json!({"id": 7}))
    );

    // Cancelling one that runs is accepted; one that has ended is answered with its end.
    let answer = call(Method::DELETE, "/api/v1/controller/commissioning/7")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("cancel"), json!({"id": 7})));
    let answer = call(Method::DELETE, "/api/v1/controller/commissioning/6")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);

    // A second one while the first runs, and a body that is no request.
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .body(r#"{"code": "busy"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "commissioning_in_progress");
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .body(vec![b' '; matter_rs_mgmt_api::MAX_BODY_BYTES + 1])
        .send(&app)
        .await;
    assert_eq!(
        answer.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "body_too_large");

    let answer = call(Method::POST, "/api/v1/controller/discover")
        .authorized()
        .body(r#"{"window_s": 3, "discriminator": 3840}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (
            String::from("discover"),
            json!({"window_s": 3, "discriminator": 3840})
        )
    );
    // Without a body the controller's defaults apply.
    let answer = call(Method::POST, "/api/v1/controller/discover")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("discover"), json!({})));
}

#[tokio::test]
async fn a_window_is_opened_with_its_codes_once_and_closed() {
    capture_log();
    let (app, asked) = controller_app("controller-window", true);
    // Without a body the window stays open for the controller's default.
    let answer = call(Method::POST, "/api/v1/controller/nodes/2/window")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({"node": 2, "manual_code": WINDOW_CODE, "qr_text": WINDOW_QR, "minutes": 15})
    );
    // The codes are not for a cache.
    assert_eq!(answer.header("cache-control"), Some("no-store"));
    assert_eq!(
        last(&asked),
        (String::from("window_open"), json!({"node": 2}))
    );
    let answer = call(Method::POST, "/api/v1/controller/nodes/2/window")
        .authorized()
        .body(r#"{"minutes": 3}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["minutes"], 3);
    assert_eq!(
        last(&asked),
        (
            String::from("window_open"),
            json!({"node": 2, "minutes": 3})
        )
    );
    // The node of the path wins over one in the body.
    let answer = call(Method::POST, "/api/v1/controller/nodes/2/window")
        .authorized()
        .body(r#"{"node": 77}"#)
        .send(&app)
        .await;
    assert_eq!(answer.json()["node"], 2, "{}", answer.text);

    // Each failure has its own name and status.
    for (node, status, code) in [
        (3, StatusCode::CONFLICT, "window_already_open"),
        (4, StatusCode::GATEWAY_TIMEOUT, "node_unreachable"),
        (5, StatusCode::BAD_GATEWAY, "device_refused"),
    ] {
        let answer = call(
            Method::POST,
            &format!("/api/v1/controller/nodes/{node}/window"),
        )
        .authorized()
        .send(&app)
        .await;
        assert_eq!(answer.status, status, "{}", answer.text);
        assert_eq!(answer.json()["error"], code);
    }
    for body in ["[]", "15", "{\"minutes\":"] {
        let before = count(&asked);
        let answer = call(Method::POST, "/api/v1/controller/nodes/2/window")
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(count(&asked), before);
    }

    let answer = call(Method::DELETE, "/api/v1/controller/nodes/2/window")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json(), json!({"node": 2, "closed": true}));
    assert_eq!(
        last(&asked),
        (String::from("window_close"), json!({"node": 2}))
    );
    let answer = call(Method::DELETE, "/api/v1/controller/nodes/3/window")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "no_window_open");

    // Who asked is logged; the codes and the token never are.
    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record
                .contains("commissioning window on a node requested by 127.0.0.1:50000")),
        "{records:?}"
    );
    for record in &records {
        assert!(!record.contains(WINDOW_CODE), "{record}");
        assert!(!record.contains(WINDOW_QR), "{record}");
        assert!(!record.contains(TOKEN), "{record}");
    }
}

#[tokio::test]
async fn administrators_are_listed_and_removed_with_their_confirmation() {
    let (app, asked) = controller_app("controller-admins", true);
    let answer = get("/api/v1/controller/nodes/2/admins")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["admins"][0]["ours"], true);
    assert_eq!(last(&asked), (String::from("admins"), json!({"node": 2})));

    let remove = |path: &'static str| {
        let app = app.clone();
        async move { call(Method::DELETE, path).authorized().send(&app).await }
    };
    let answer =
        remove("/api/v1/controller/nodes/2/admins/2?vendor_id=24582&fabric_id=00000000000011AA")
            .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["removed"]["fabric_index"], 2);
    assert_eq!(
        last(&asked),
        (
            String::from("admin_remove"),
            json!({"node": 2, "fabric_index": 2, "vendor_id": 24582,
                   "fabric_id": "00000000000011AA"})
        )
    );

    // Without the confirmation, or with a part of it, nothing is removed.
    for path in [
        "/api/v1/controller/nodes/2/admins/2",
        "/api/v1/controller/nodes/2/admins/2?vendor_id=24582",
        "/api/v1/controller/nodes/2/admins/2?fabric_id=00000000000011AA",
    ] {
        let answer = remove(path).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(answer.json()["error"], "confirmation_missing", "{path}");
    }
    // The entry is another one by now.
    let answer =
        remove("/api/v1/controller/nodes/2/admins/2?vendor_id=24582&fabric_id=00000000000022BB")
            .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "admin_changed");
    // The controller's own fabric, and an entry the device does not have.
    let answer =
        remove("/api/v1/controller/nodes/2/admins/1?vendor_id=65521&fabric_id=0000000000000FAB")
            .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "own_fabric");
    let answer = remove("/api/v1/controller/nodes/2/admins/9?vendor_id=1&fabric_id=1").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
    assert_eq!(answer.json()["error"], "unknown_admin");

    // What is no request never reaches the controller.
    for path in [
        "/api/v1/controller/nodes/2/admins/two",
        "/api/v1/controller/nodes/x/admins/2",
        "/api/v1/controller/nodes/2/admins/2?vendor_id=google",
        "/api/v1/controller/nodes/2/admins/2?force=1",
    ] {
        let before = count(&asked);
        let answer = remove(path).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(answer.json()["error"], "invalid_request", "{path}");
        assert_eq!(count(&asked), before, "{path}");
    }
}

#[tokio::test]
async fn a_service_in_bridge_mode_answers_by_name() {
    let source = FakeSource::new(&scratch("controller-bridge-mode"));
    let app = app_over(source, true);
    for route in routes()
        .into_iter()
        .filter(|route| route.path.starts_with("/api/v1/controller"))
    {
        let path = route
            .path
            .replace("{node}", "2")
            .replace("{id}", "7")
            .replace("{fabric_index}", "2");
        let answer = call(route.method.clone(), &path)
            .authorized()
            .body(r#"{"code": "34970112332", "label": null}"#)
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::CONFLICT,
            "{} {path}: {}",
            route.method,
            answer.text
        );
        assert_eq!(answer.json()["error"], "not_controller_mode");
    }
    let status = get("/api/v1/status").authorized().send(&app).await.json();
    assert_eq!(status["mode"], "bridge");
    assert_eq!(status["controller"], Value::Null);
}

#[tokio::test]
async fn the_exposure_of_a_node_is_shown_and_changed() {
    let (app, asked) = controller_app("controller-exposure", true);
    let answer = call(Method::GET, "/api/v1/controller/nodes/2/exposure")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["topic"], "hall");
    assert_eq!(answer.json()["parts"][0]["kind"], "on-off-light");
    assert_eq!(answer.json()["not_exposed"][0]["endpoint"], 0);
    assert_eq!(last(&asked), (String::from("exposure"), json!({"node": 2})));

    // Only what the body names is changed.
    let answer = call(Method::PATCH, "/api/v1/controller/nodes/2/exposure")
        .authorized()
        .body(r#"{"topic": "desk", "bridged": [1]}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["topic"], "desk");
    assert_eq!(answer.json()["bridged"], json!([1]));
    assert_eq!(
        last(&asked),
        (
            String::from("expose"),
            json!({"node": 2, "topic": "desk", "bridged": [1]})
        )
    );

    // A body that is no object never reaches the controller.
    for body in ["[]", "\"desk\"", "{\"topic\":"] {
        let before = count(&asked);
        let answer = call(Method::PATCH, "/api/v1/controller/nodes/2/exposure")
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{body}: {}",
            answer.text
        );
        assert_eq!(answer.json()["error"], "invalid_request");
        assert_eq!(count(&asked), before, "{body}");
    }

    let answer = call(Method::PATCH, "/api/v1/controller/nodes/2/exposure")
        .authorized()
        .body(r#"{"topic": "taken"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "topic_taken");
    for method in [Method::GET, Method::PATCH] {
        let answer = call(method, "/api/v1/controller/nodes/99/exposure")
            .authorized()
            .body(r#"{"mirrored": false}"#)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
    }

    // A commissioning takes the same object.
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .body(r#"{"code": "34970112332", "exposure": {"topic": "desk", "bridged": "all"}}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(
        last(&asked).1["exposure"],
        json!({"topic": "desk", "bridged": "all"})
    );
}
