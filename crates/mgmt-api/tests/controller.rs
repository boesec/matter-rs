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
            "discover" | "commission" if arguments.get("over") == Some(&json!("bluetooth")) => {
                let mut failure = failure("bluetooth_unavailable");
                failure
                    .details
                    .insert(String::from("reason"), json!("no-adapter"));
                Err(failure)
            }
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
            "updates" => Ok(json!({"nodes": [{"node": 2, "availability": "available"}],
                                   "in_progress": null})),
            "update_check" => Ok(match arguments.get("node") {
                Some(node) => json!({"node": node, "availability": "up-to-date"}),
                None => json!({"nodes": [], "in_progress": null}),
            }),
            "update_status" if arguments["node"] == 9 => Err(failure("unknown_node")),
            "update_status" => Ok(json!({"node": arguments["node"], "update": null})),
            "update_install" if arguments["node"] == 3 => Err(failure("update_in_progress")),
            "update_install" if arguments["version"] != 7 => Err(failure("update_not_found")),
            "update_install" => Ok(json!({
                "node": arguments["node"],
                "update": {"version": arguments["version"], "step": "copying"},
            })),
            "update_cancel" if arguments["node"] == 3 => Err(failure("no_update")),
            "update_cancel" if arguments["node"] == 4 => Err(failure("update_not_cancellable")),
            "update_cancel" => Ok(json!({"node": arguments["node"], "update": null,
                                         "last": {"end": "cancelled"}})),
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
            "thread_networks" => Ok(json!({"networks": [thread_network()], "default": "home"})),
            "thread_network" if arguments["name"] == "home" => Ok(thread_network()),
            "thread_network" | "thread_forget" | "thread_default"
                if arguments.get("name") != Some(&json!("home")) =>
            {
                Err(failure("unknown_thread_network"))
            }
            "thread_import" if arguments.get("dataset").is_none() => {
                Err(failure("invalid_request"))
            }
            "thread_import" if arguments["dataset"] == "zz" => Err(failure("invalid_dataset")),
            "thread_import" if arguments.get("name") == Some(&json!("taken")) => {
                Err(failure("thread_name_taken"))
            }
            "thread_import" => Ok(json!({"network": thread_network(), "replaced": false})),
            "thread_forget" if arguments.get("confirm") == Some(&json!(false)) => {
                let mut failure = failure("confirmation_missing");
                for (key, value) in [
                    ("kind", json!("thread-network")),
                    ("thread_network", json!("home")),
                    ("in_use", json!(true)),
                ] {
                    failure.details.insert(String::from(key), value);
                }
                Err(failure)
            }
            "thread_forget" => Ok(json!({"forgotten": "home", "default": null})),
            "thread_default" => Ok(json!({"default": "home"})),
            "thread_routers" if arguments.get("window_s") == Some(&json!(99)) => {
                Err(failure("thread_not_enabled"))
            }
            "thread_routers" => Ok(json!({"window_s": 3, "searched": true, "routers": []})),
            "thread_radio" => Ok(thread_radio()),
            "thread_survey" => Ok(json!({"radio": thread_radio(), "heard": [],
                                         "border_routers": null, "window_s": 3})),
            "thread_form" | "thread_leave" if arguments.get("confirm") != Some(&json!(true)) => {
                Err(failure("confirmation_missing"))
            }
            "thread_form" if arguments.get("name") == Some(&json!("taken")) => {
                Err(failure("thread_radio_in_use"))
            }
            "thread_form" => Ok(json!({"name": "house", "default": true, "formed": true,
                                       "has_network_key": true, "radio": thread_radio()})),
            "thread_join" if arguments.get("name") == Some(&json!("down")) => {
                Err(failure("thread_radio_unavailable"))
            }
            "thread_join" => Ok(json!({"name": "home", "joined": true, "radio": thread_radio()})),
            "thread_leave" if arguments.get("name") == Some(&json!("garden")) => {
                let mut failure = failure("thread_network_changed");
                failure
                    .details
                    .insert(String::from("thread_network"), json!("home"));
                Err(failure)
            }
            "thread_leave" => Err(failure("thread_radio_idle")),
            "groups" => Ok(json!({"groups": [group()], "max_groups": 32, "max_members": 256})),
            op if op.starts_with("group") => group_answer(op, arguments),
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

/// What the fake controller answers to a request about a group.
fn group_answer(op: &str, arguments: &Map<String, Value>) -> Result<Value, ControllerFailure> {
    let failure = |code: &str| ControllerFailure {
        code: String::from(code),
        message: format!("refused with {code}"),
        details: Map::new(),
    };
    let known =
        arguments.get("group") == Some(&json!(1)) || arguments.get("group") == Some(&json!("hall"));
    let node = arguments.get("node").and_then(Value::as_u64);
    let refused = match op {
        "group_create" => {
            (arguments.get("name") == Some(&json!("full"))).then_some("too_many_groups")
        }
        "group_delete" if arguments.get("confirm") != Some(&json!(true)) => {
            Some("confirmation_missing")
        }
        _ if !known => Some("unknown_group"),
        "group_add" if node == Some(9) => Some("no_groups_cluster"),
        "group_add" if node == Some(8) => Some("group_full"),
        "group_remove" if node == Some(9) => Some("unknown_member"),
        "group_send" if arguments.get("command") == Some(&json!("off")) => {
            Some("network_unavailable")
        }
        _ => None,
    };
    if let Some(code) = refused {
        return Err(failure(code));
    }
    Ok(match op {
        "group_delete" => json!({"group": 1, "deleted": true, "leaving": []}),
        "group_send" => json!({"group": 1, "command": arguments["command"],
                               "result": "sent", "not_ready": []}),
        "group" | "group_create" | "group_change" | "group_add" | "group_remove" => group(),
        other => panic!("unknown operation {other}"),
    })
}

/// A group as the fake controller shows it.
fn group() -> Value {
    json!({"group": 1, "name": "Hall", "topic": "hall", "set": true,
           "members": [{"node": 2, "endpoint": 1, "state": "done", "reason": null}],
           "done": 1, "pending": 0, "refused": 0, "leaving": []})
}

/// A Thread network as the fake controller shows it.
fn thread_network() -> Value {
    json!({"name": "home", "default": true, "network_name": "OpenThread-1234",
           "channel": 15, "extended_pan_id": "1111111122222222", "has_network_key": true})
}

/// The Thread radio as the fake controller shows it.
fn thread_radio() -> Value {
    json!({"configured": true, "state": "running", "role": "leader",
           "settings": {"device": "/dev/ttyACM0", "interface": "wpan0"}})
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
        (Method::GET, "/api/v1/controller/updates"),
        (Method::POST, "/api/v1/controller/updates/check"),
        (Method::GET, "/api/v1/controller/nodes/2/update"),
        (Method::POST, "/api/v1/controller/nodes/2/update"),
        (Method::DELETE, "/api/v1/controller/nodes/2/update"),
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

/// Where to look and the Wi-Fi network of a device go to the controller as they are; the
/// network appears in no answer and no log line, and a radio that is not there is a `503`
/// that says why.
#[tokio::test]
async fn bluetooth_and_the_network_of_a_device_are_passed_on() {
    const WIFI_PASSWORD: &str = "wifi-password-of-the-api-test";
    const WIFI_NAME: &str = "network-of-the-api-test";
    capture_log();
    let (app, asked) = controller_app("controller-bluetooth", true);
    let body = json!({
        "code": PAIRING_CODE,
        "over": "both",
        "wifi": {"ssid": WIFI_NAME, "password": WIFI_PASSWORD},
    });
    let answer = call(Method::POST, "/api/v1/controller/commissioning")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("commission"), body));
    assert!(!answer.text.contains(WIFI_PASSWORD), "{}", answer.text);
    assert!(!answer.text.contains(WIFI_NAME), "{}", answer.text);

    let answer = call(Method::POST, "/api/v1/controller/discover")
        .authorized()
        .body(r#"{"over": "network"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("discover"), json!({"over": "network"}))
    );

    for (path, body) in [
        ("/api/v1/controller/discover", json!({"over": "bluetooth"})),
        (
            "/api/v1/controller/commissioning",
            json!({
                "code": PAIRING_CODE,
                "over": "bluetooth",
                "wifi": {"ssid": WIFI_NAME, "password": WIFI_PASSWORD},
            }),
        ),
    ] {
        let answer = call(Method::POST, path)
            .authorized()
            .body(body.to_string())
            .send(&app)
            .await;
        assert_eq!(
            answer.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            answer.text
        );
        assert_eq!(answer.json()["error"], "bluetooth_unavailable");
        assert_eq!(answer.json()["reason"], "no-adapter");
        assert!(!answer.text.contains(WIFI_PASSWORD), "{}", answer.text);
        assert!(!answer.text.contains(WIFI_NAME), "{}", answer.text);
    }
    for record in log_records() {
        assert!(!record.contains(WIFI_PASSWORD), "{record}");
        assert!(!record.contains(WIFI_NAME), "{record}");
        assert!(!record.contains(PAIRING_CODE), "{record}");
    }
}

#[tokio::test]
async fn firmware_updates_are_listed_checked_installed_and_cancelled() {
    let (app, asked) = controller_app("controller-updates", true);
    let answer = get("/api/v1/controller/updates")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["nodes"][0]["availability"], "available");
    assert_eq!(last(&asked), (String::from("updates"), json!({})));

    // A check of every node, and of one.
    let answer = call(Method::POST, "/api/v1/controller/updates/check")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("update_check"), json!({})));
    let answer = call(Method::POST, "/api/v1/controller/updates/check")
        .authorized()
        .body(r#"{"node": 2}"#)
        .send(&app)
        .await;
    assert_eq!(answer.json()["availability"], "up-to-date");
    assert_eq!(
        last(&asked),
        (String::from("update_check"), json!({"node": 2}))
    );

    let answer = get("/api/v1/controller/nodes/2/update")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("update_status"), json!({"node": 2}))
    );
    let answer = get("/api/v1/controller/nodes/9/update")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);

    // An installation names its version, and is answered when it has begun.
    let answer = call(Method::POST, "/api/v1/controller/nodes/2/update")
        .authorized()
        .body(r#"{"version": 7, "node": 77}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(answer.json()["update"]["version"], 7);
    assert_eq!(
        last(&asked),
        (
            String::from("update_install"),
            json!({"node": 2, "version": 7})
        ),
        "the node of the path wins over one in the body"
    );
    for (node, body, code) in [
        (2, r#"{"version": 8}"#, "update_not_found"),
        (3, r#"{"version": 7}"#, "update_in_progress"),
    ] {
        let answer = call(
            Method::POST,
            &format!("/api/v1/controller/nodes/{node}/update"),
        )
        .authorized()
        .body(body)
        .send(&app)
        .await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
        assert_eq!(answer.json()["error"], code);
    }
    // What is no request does not reach the controller.
    for (path, body) in [
        ("/api/v1/controller/nodes/2/update", "[7]"),
        ("/api/v1/controller/nodes/x/update", r#"{"version": 7}"#),
        ("/api/v1/controller/updates/check", "2"),
    ] {
        let before = count(&asked);
        let answer = call(Method::POST, path)
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path} {body}");
        assert_eq!(count(&asked), before);
    }

    let answer = call(Method::DELETE, "/api/v1/controller/nodes/2/update")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["last"]["end"], "cancelled");
    assert_eq!(
        last(&asked),
        (String::from("update_cancel"), json!({"node": 2}))
    );
    for (node, code) in [(3, "no_update"), (4, "update_not_cancellable")] {
        let answer = call(
            Method::DELETE,
            &format!("/api/v1/controller/nodes/{node}/update"),
        )
        .authorized()
        .send(&app)
        .await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
        assert_eq!(answer.json()["error"], code);
    }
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
        // Where a lent radio connects is no operation of the controller: without its
        // secret the path does not exist, in any mode.
        .filter(|route| !route.path.ends_with("/{secret}"))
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

/// A controller with one node whose settings are kept, that compares and changes them in one
/// step as the service does. `on_expose` runs right before that step: what somebody else
/// changes between the reading and the writing of the API.
struct Kept {
    settings: Value,
    outcome: &'static str,
    asked: Vec<(String, Value)>,
    on_expose: Option<fn(&mut Value)>,
}

fn kept_app(name: &str) -> (Router, Arc<Mutex<Kept>>) {
    let kept = Arc::new(Mutex::new(Kept {
        settings: json!({"topic": "hall", "mirrored": true, "set": true, "bridged": [1]}),
        outcome: "unknown",
        asked: Vec::new(),
        on_expose: None,
    }));
    let state = Arc::clone(&kept);
    let controller: FakeController = Box::new(move |op, arguments| {
        let mut kept = state.lock().unwrap_or_else(PoisonError::into_inner);
        kept.asked
            .push((String::from(op), Value::Object(arguments.clone())));
        if op == "expose" {
            if let Some(elsewhere) = kept.on_expose.take() {
                elsewhere(&mut kept.settings);
            }
            if arguments
                .get("expected")
                .is_some_and(|expected| *expected != kept.settings)
            {
                let mut refused = failure("exposure_changed");
                refused.details.insert(String::from("node"), json!(2));
                return Err(refused);
            }
            for name in ["topic", "mirrored", "set", "bridged"] {
                if let Some(value) = arguments.get(name) {
                    kept.settings[name] = value.clone();
                }
            }
        }
        let mut exposure = kept.settings.clone();
        exposure["node"] = json!(2);
        exposure["parts"] = json!([{"endpoint": 1, "bridged": true, "outcome": kept.outcome}]);
        Ok(match op {
            "node" => json!({"node": 2, "exposure": exposure}),
            _ => exposure,
        })
    });
    let source = ControllerSource {
        service: FakeSource::new(&scratch(name)),
        controller,
    };
    let token = Some(Secret::new(String::from(TOKEN)));
    (router(Arc::new(source), token), kept)
}

const EXPOSURE: &str = "/api/v1/controller/nodes/2/exposure";

fn etag_header(answer: &common::Answer) -> String {
    answer
        .headers
        .get("etag")
        .expect("an entity tag")
        .to_str()
        .expect("text")
        .to_owned()
}

#[tokio::test]
async fn the_entity_tag_of_an_exposure_stands_for_the_settings_only() {
    let (app, kept) = kept_app("controller-exposure-etag");
    let read = || get(EXPOSURE).authorized().send(&app);
    let answer = read().await;
    let etag = etag_header(&answer);
    assert_eq!(answer.json()["etag"], json!(etag));
    assert_eq!(answer.json()["parts"][0]["outcome"], "unknown");

    // What became of a part is news, but no other version of the settings.
    kept.lock().unwrap().outcome = "no-room";
    let answer = read().await;
    assert_eq!(answer.json()["parts"][0]["outcome"], "no-room");
    assert_eq!(etag_header(&answer), etag);
    // The node's detail carries the same tag for them.
    let detail = get("/api/v1/controller/nodes/2")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(detail.json()["exposure"], answer.json());

    // Every setting is part of the version.
    for (name, value) in [
        ("topic", json!("attic")),
        ("mirrored", json!(false)),
        ("set", json!(false)),
        ("bridged", json!("all")),
    ] {
        let before = kept.lock().unwrap().settings.clone();
        kept.lock().unwrap().settings[name] = value;
        assert_ne!(etag_header(&read().await), etag, "{name}");
        kept.lock().unwrap().settings = before;
        assert_eq!(etag_header(&read().await), etag, "{name}");
    }
}

#[tokio::test]
async fn of_two_changes_from_the_same_settings_the_second_is_refused() {
    let (app, kept) = kept_app("controller-exposure-if-match");
    let patch = |etag: Option<&str>, body: &str| {
        let mut request = call(Method::PATCH, EXPOSURE).authorized().body(body);
        if let Some(etag) = etag {
            request = request.if_match(etag);
        }
        request.send(&app)
    };
    let etag = etag_header(&get(EXPOSURE).authorized().send(&app).await);

    let first = patch(Some(&etag), r#"{"bridged": [1, 2]}"#).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let after = etag_header(&first);
    assert_eq!(first.json()["etag"], json!(after));
    assert_ne!(after, etag);
    // The controller was told which settings the change was made for.
    assert_eq!(
        kept.lock().unwrap().asked.last().unwrap().1,
        json!({"node": 2, "bridged": [1, 2], "expected":
            {"topic": "hall", "mirrored": true, "set": true, "bridged": [1]}})
    );

    let second = patch(Some(&etag), r#"{"bridged": [1, 3]}"#).await;
    assert_eq!(
        second.status,
        StatusCode::PRECONDITION_FAILED,
        "{}",
        second.text
    );
    assert_eq!(second.json()["error"], "exposure_changed");
    assert_eq!(second.json()["node"], 2);
    // With the current tag, as for a changed file.
    assert_eq!(etag_header(&second), after);
    assert_eq!(kept.lock().unwrap().settings["bridged"], json!([1, 2]));

    // What names no version is refused as well.
    for other in ["*", "\"0\"", "", "W/\"0\""] {
        let answer = patch(Some(other), r#"{"set": false}"#).await;
        assert_eq!(answer.status, StatusCode::PRECONDITION_FAILED, "{other:?}");
    }
    assert_eq!(kept.lock().unwrap().settings["set"], true);

    // Without the header the change is made whatever the settings are, and the controller is
    // asked for that alone. The condition is no member of the body.
    let asked = kept.lock().unwrap().asked.len();
    let answer = patch(None, r#"{"bridged": [3], "expected": {"set": false}}"#).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["bridged"], json!([3]));
    let kept = kept.lock().unwrap();
    assert_eq!(
        kept.asked[asked..],
        [(String::from("expose"), json!({"node": 2, "bridged": [3]}))]
    );
}

#[tokio::test]
async fn a_change_that_arrives_after_the_tag_was_compared_is_not_lost_either() {
    let (app, kept) = kept_app("controller-exposure-race");
    let etag = etag_header(&get(EXPOSURE).authorized().send(&app).await);
    // The command line is a moment faster.
    kept.lock().unwrap().on_expose = Some(|settings| settings["bridged"] = json!([1, 2]));
    let answer = call(Method::PATCH, EXPOSURE)
        .authorized()
        .if_match(&etag)
        .body(r#"{"bridged": [1, 3]}"#)
        .send(&app)
        .await;
    assert_eq!(
        answer.status,
        StatusCode::PRECONDITION_FAILED,
        "{}",
        answer.text
    );
    assert_eq!(answer.json()["error"], "exposure_changed");
    assert_eq!(kept.lock().unwrap().settings["bridged"], json!([1, 2]));
    let now = etag_header(&get(EXPOSURE).authorized().send(&app).await);
    assert_eq!(etag_header(&answer), now);
}

/// The Thread networks: what each route asks the controller for, and that the dataset of an
/// import, which holds the key of the network, is in no answer and in no log line.
#[cfg(feature = "thread")]
#[tokio::test]
async fn thread_networks_are_imported_listed_and_forgotten_without_their_dataset() {
    // The dataset of the chip-tool guide of the Matter SDK; its key is public.
    const DATASET: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
    const KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";
    capture_log();
    let (app, asked) = controller_app("controller-thread", true);

    let body = json!({"dataset": DATASET, "name": "home", "default": true});
    let answer = call(Method::POST, "/api/v1/controller/thread/networks")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_import"), body));
    assert_eq!(answer.json()["network"]["name"], "home");
    assert!(!answer.text.contains(KEY), "{}", answer.text);
    assert!(!answer.text.contains(DATASET), "{}", answer.text);

    let answer = get("/api/v1/controller/thread/networks")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_networks"), json!({})));
    assert_eq!(answer.json()["default"], "home");

    let answer = get("/api/v1/controller/thread/networks/home")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("thread_network"), json!({"name": "home"}))
    );
    let answer = get("/api/v1/controller/thread/networks/attic")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
    assert_eq!(answer.json()["error"], "unknown_thread_network");

    let answer = call(Method::PUT, "/api/v1/controller/thread/default")
        .authorized()
        .body(r#"{"name": "home"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("thread_default"), json!({"name": "home"}))
    );

    let answer = call(Method::POST, "/api/v1/controller/thread/border-routers")
        .authorized()
        .body(r#"{"window_s": 5}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("thread_routers"), json!({"window_s": 5}))
    );
    // Without a body the search takes its default.
    let answer = call(Method::POST, "/api/v1/controller/thread/border-routers")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_routers"), json!({})));
    let answer = call(Method::POST, "/api/v1/controller/thread/border-routers")
        .authorized()
        .body(r#"{"window_s": 99}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "thread_not_enabled");

    let answer = call(Method::DELETE, "/api/v1/controller/thread/networks/home")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("thread_forget"), json!({"name": "home"}))
    );
    // The confirmation is passed on as it is given, and nothing else of the query.
    for (query, arguments) in [
        ("confirm=true", json!({"name": "home", "confirm": true})),
        ("a=b&confirm=true", json!({"name": "home", "confirm": true})),
        ("confirm=1", json!({"name": "home", "confirm": "1"})),
        ("confirmed=true", json!({"name": "home"})),
        ("", json!({"name": "home"})),
    ] {
        let answer = call(
            Method::DELETE,
            &format!("/api/v1/controller/thread/networks/home?{query}"),
        )
        .authorized()
        .send(&app)
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{query}: {}", answer.text);
        assert_eq!(last(&asked), (String::from("thread_forget"), arguments));
    }
    let answer = call(
        Method::DELETE,
        "/api/v1/controller/thread/networks/home?confirm=false",
    )
    .authorized()
    .send(&app)
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);
    let refused = answer.json();
    assert_eq!(refused["error"], "confirmation_missing");
    assert_eq!(refused["kind"], "thread-network");
    assert_eq!(refused["thread_network"], "home");
    assert_eq!(refused["in_use"], true);

    // The refusals of an import keep the dataset to themselves as well.
    for (body, status, code) in [
        (
            json!({"name": "home"}),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            json!({"dataset": "zz"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_dataset",
        ),
        (
            json!({"dataset": DATASET, "name": "taken"}),
            StatusCode::CONFLICT,
            "thread_name_taken",
        ),
    ] {
        let answer = call(Method::POST, "/api/v1/controller/thread/networks")
            .authorized()
            .body(body.to_string())
            .send(&app)
            .await;
        assert_eq!(answer.status, status, "{}", answer.text);
        assert_eq!(answer.json()["error"], code);
        assert!(!answer.text.contains(KEY), "{}", answer.text);
    }

    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record.contains("import of a Thread network requested by")),
        "{records:?}"
    );
    for record in records {
        assert!(!record.contains(KEY), "{record}");
        assert!(!record.contains(DATASET), "{record}");
    }
}

/// A build without the feature has none of the routes.
#[cfg(not(feature = "thread"))]
#[tokio::test]
async fn a_build_without_thread_has_none_of_its_routes() {
    let (app, asked) = controller_app("controller-no-thread", true);
    for (method, path) in [
        (Method::GET, "/api/v1/controller/thread/networks"),
        (Method::POST, "/api/v1/controller/thread/networks"),
        (Method::PUT, "/api/v1/controller/thread/default"),
        (Method::POST, "/api/v1/controller/thread/border-routers"),
    ] {
        let answer = call(method.clone(), path).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert_eq!(count(&asked), 0);
    assert!(
        routes().iter().all(|route| !route.path.contains("/thread")),
        "no route of Thread networks"
    );
}

/// The radio of this machine: every route asks the controller for its operation, the two
/// that change a network pass the confirmation on as it was given, and the failures have
/// their status.
#[cfg(feature = "thread-radio")]
#[tokio::test]
async fn the_thread_radio_is_shown_and_changed_only_with_a_confirmation() {
    capture_log();
    let (app, asked) = controller_app("controller-thread-radio", true);

    let answer = get("/api/v1/controller/thread/radio")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_radio"), json!({})));
    assert_eq!(answer.json()["role"], "leader");

    let answer = call(Method::POST, "/api/v1/controller/thread/radio/survey")
        .authorized()
        .body(r#"{"window_s": 5}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("thread_survey"), json!({"window_s": 5}))
    );

    // Without a confirmation the controller refuses, and the route adds none of its own.
    for body in ["", r#"{"confirm": false}"#, r#"{"name": "house"}"#] {
        let answer = call(Method::POST, "/api/v1/controller/thread/radio/form")
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(answer.json()["error"], "confirmation_missing");
        assert_ne!(last(&asked).1.get("confirm"), Some(&json!(true)));
    }
    let body = json!({"confirm": true, "name": "house", "network_name": "home", "channel": 15});
    let answer = call(Method::POST, "/api/v1/controller/thread/radio/form")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_form"), body));
    assert_eq!(answer.json()["formed"], true);
    let answer = call(Method::POST, "/api/v1/controller/thread/radio/form")
        .authorized()
        .body(r#"{"confirm": true, "name": "taken"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "thread_radio_in_use");

    let answer = call(Method::POST, "/api/v1/controller/thread/radio/join")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("thread_join"), json!({})));
    let answer = call(Method::POST, "/api/v1/controller/thread/radio/join")
        .authorized()
        .body(r#"{"name": "down"}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.json()["error"], "thread_radio_unavailable");

    let answer = call(Method::POST, "/api/v1/controller/thread/radio/leave")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);
    assert_eq!(answer.json()["error"], "confirmation_missing");
    let answer = call(Method::POST, "/api/v1/controller/thread/radio/leave")
        .authorized()
        .body(r#"{"confirm": true}"#)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "thread_radio_idle");
    assert_eq!(
        last(&asked),
        (String::from("thread_leave"), json!({"confirm": true}))
    );
    // The network it was confirmed for is the controller's to compare.
    let body = json!({"confirm": true, "extended_pan_id": "b182e6a17996cecc", "name": "garden"});
    let answer = call(Method::POST, "/api/v1/controller/thread/radio/leave")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "thread_network_changed");
    assert_eq!(answer.json()["thread_network"], "home");
    assert_eq!(last(&asked), (String::from("thread_leave"), body));

    // Who asked for a change is in the log.
    let records = log_records();
    for line in [
        "a new Thread network requested by",
        "leaving the Thread network requested by",
    ] {
        assert!(
            records.iter().any(|record| record.contains(line)),
            "{records:?}"
        );
    }

    // None of it without the token.
    for (method, path) in [
        (Method::GET, "/api/v1/controller/thread/radio"),
        (Method::POST, "/api/v1/controller/thread/radio/survey"),
        (Method::POST, "/api/v1/controller/thread/radio/form"),
        (Method::POST, "/api/v1/controller/thread/radio/join"),
        (Method::POST, "/api/v1/controller/thread/radio/leave"),
    ] {
        let before = count(&asked);
        let answer = call(method.clone(), path).send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(count(&asked), before);
    }
}

/// A build without the feature has none of the routes of the radio.
#[cfg(not(feature = "thread-radio"))]
#[tokio::test]
async fn a_build_without_the_thread_radio_has_none_of_its_routes() {
    let (app, asked) = controller_app("controller-no-thread-radio", true);
    for (method, path) in [
        (Method::GET, "/api/v1/controller/thread/radio"),
        (Method::POST, "/api/v1/controller/thread/radio/survey"),
        (Method::POST, "/api/v1/controller/thread/radio/form"),
        (Method::POST, "/api/v1/controller/thread/radio/join"),
        (Method::POST, "/api/v1/controller/thread/radio/leave"),
    ] {
        let answer = call(method.clone(), path).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert_eq!(count(&asked), 0);
    assert!(
        routes()
            .iter()
            .all(|route| !route.path.contains("/thread/radio")),
        "no route of the Thread radio"
    );
}

/// The groups: what each route asks the controller for, how a group is named in a path, and
/// the status of every failure.
#[cfg(feature = "groups")]
#[tokio::test]
async fn groups_are_kept_and_switched_through_their_routes() {
    let (app, asked) = controller_app("controller-groups", true);

    let answer = get("/api/v1/controller/groups")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("groups"), json!({})));
    assert_eq!(answer.json()["groups"][0]["topic"], "hall");

    let body = json!({"name": "Hall", "topic": "hall", "set": true});
    let answer = call(Method::POST, "/api/v1/controller/groups")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("group_create"), body));
    let answer = call(Method::POST, "/api/v1/controller/groups")
        .authorized()
        .body(json!({"name": "full"}).to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(answer.json()["error"], "too_many_groups");

    // A group is named by its id or by its topic name.
    let answer = get("/api/v1/controller/groups/1")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(&asked), (String::from("group"), json!({"group": 1})));
    let answer = get("/api/v1/controller/groups/hall")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (String::from("group"), json!({"group": "hall"}))
    );
    let answer = get("/api/v1/controller/groups/attic")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.json()["error"], "unknown_group");

    let answer = call(Method::PATCH, "/api/v1/controller/groups/1")
        .authorized()
        .body(json!({"name": "Stairs", "group": 7}).to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    // The group of the path, whatever the body says.
    assert_eq!(
        last(&asked),
        (
            String::from("group_change"),
            json!({"name": "Stairs", "group": 1})
        )
    );

    let body = json!({"node": 2, "endpoint": 1, "wait_s": 5});
    let answer = call(Method::POST, "/api/v1/controller/groups/hall/members")
        .authorized()
        .body(body.to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (
            String::from("group_add"),
            json!({"node": 2, "endpoint": 1, "wait_s": 5, "group": "hall"})
        )
    );
    for (node, status, error) in [
        (9, StatusCode::UNPROCESSABLE_ENTITY, "no_groups_cluster"),
        (8, StatusCode::CONFLICT, "group_full"),
    ] {
        let answer = call(Method::POST, "/api/v1/controller/groups/1/members")
            .authorized()
            .body(json!({"node": node}).to_string())
            .send(&app)
            .await;
        assert_eq!(answer.status, status, "{}", answer.text);
        assert_eq!(answer.json()["error"], error);
    }

    let answer = call(
        Method::DELETE,
        "/api/v1/controller/groups/1/members/2?endpoint=1&wait_s=0",
    )
    .authorized()
    .send(&app)
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (
            String::from("group_remove"),
            json!({"group": 1, "node": 2, "endpoint": 1, "wait_s": 0})
        )
    );
    let answer = call(Method::DELETE, "/api/v1/controller/groups/1/members/9")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.json()["error"], "unknown_member");
    let before = count(&asked);
    for path in [
        "/api/v1/controller/groups/1/members/two",
        "/api/v1/controller/groups/1/members/2?confirm=true",
        "/api/v1/controller/groups/1/members/2?endpoint=x",
    ] {
        let answer = call(Method::DELETE, path).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(count(&asked), before);

    let answer = call(Method::POST, "/api/v1/controller/groups/1/send")
        .authorized()
        .body(json!({"command": "level", "level": 100}).to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["result"], "sent");
    assert_eq!(
        last(&asked),
        (
            String::from("group_send"),
            json!({"command": "level", "level": 100, "group": 1})
        )
    );
    let answer = call(Method::POST, "/api/v1/controller/groups/1/send")
        .authorized()
        .body(json!({"command": "off"}).to_string())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.json()["error"], "network_unavailable");

    // A deletion passes the confirmation on as it was given.
    let answer = call(Method::DELETE, "/api/v1/controller/groups/1")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.json()["error"], "confirmation_missing");
    assert_eq!(
        last(&asked),
        (String::from("group_delete"), json!({"group": 1}))
    );
    let answer = call(Method::DELETE, "/api/v1/controller/groups/1?confirm=maybe")
        .authorized()
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let answer = call(
        Method::DELETE,
        "/api/v1/controller/groups/1?confirm=true&wait_s=3",
    )
    .authorized()
    .send(&app)
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        last(&asked),
        (
            String::from("group_delete"),
            json!({"group": 1, "confirm": true, "wait_s": 3})
        )
    );
    assert_eq!(answer.json()["deleted"], true);
}

/// Every route of the groups needs the token, also on loopback and for reading.
#[cfg(feature = "groups")]
#[tokio::test]
async fn the_groups_are_not_served_without_the_token() {
    let (app, asked) = controller_app("controller-groups-token", true);
    for (method, path) in [
        (Method::GET, "/api/v1/controller/groups"),
        (Method::POST, "/api/v1/controller/groups"),
        (Method::GET, "/api/v1/controller/groups/1"),
        (Method::PATCH, "/api/v1/controller/groups/1"),
        (Method::DELETE, "/api/v1/controller/groups/1?confirm=true"),
        (Method::POST, "/api/v1/controller/groups/1/members"),
        (Method::DELETE, "/api/v1/controller/groups/1/members/2"),
        (Method::POST, "/api/v1/controller/groups/1/send"),
    ] {
        let answer = call(method.clone(), path).send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert_eq!(count(&asked), 0);
    assert!(
        routes()
            .iter()
            .filter(|route| route.path.contains("/groups"))
            .all(|route| route.access == Access::Token),
        "every route of the groups needs the token"
    );
}

/// A build without the feature has none of the routes.
#[cfg(not(feature = "groups"))]
#[tokio::test]
async fn a_build_without_groups_has_none_of_its_routes() {
    let (app, asked) = controller_app("controller-no-groups", true);
    for (method, path) in [
        (Method::GET, "/api/v1/controller/groups"),
        (Method::POST, "/api/v1/controller/groups"),
        (Method::GET, "/api/v1/controller/groups/1"),
        (Method::POST, "/api/v1/controller/groups/1/send"),
    ] {
        let answer = call(method.clone(), path).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert_eq!(count(&asked), 0);
    assert!(
        routes().iter().all(|route| !route.path.contains("/groups")),
        "no route of groups"
    );
}
