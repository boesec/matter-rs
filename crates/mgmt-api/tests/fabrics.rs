//! The fabrics of the node over the API: the list, taking the node out of one, who may, what
//! is refused, and that no answer or log line has a secret.

mod common;

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use common::{
    FakeSource, app_shared, assert_no_secret, call, capture_log, get, log_records, scratch,
};
use matter_rs_mgmt_api::{FabricRefusal, FabricRefusalKind, NodeFabric};
use serde_json::{Value, json};

const FABRICS: &str = "/api/v1/pairing/fabrics";

fn paired(name: &str) -> Arc<FakeSource> {
    let source = Arc::new(FakeSource::new(&scratch(name)));
    *source.fake_fabrics() = Ok(vec![
        NodeFabric {
            fabric_index: Some(1),
            vendor_id: 0x6006,
            vendor_name: Some("Google"),
            fabric_id: 0x11AA,
            label: String::from("Home"),
            ours: Some(false),
        },
        NodeFabric {
            fabric_index: Some(3),
            vendor_id: 0x1234,
            vendor_name: None,
            fabric_id: u64::MAX,
            label: String::new(),
            ours: Some(false),
        },
        NodeFabric {
            fabric_index: None,
            vendor_id: 0xFFF1,
            vendor_name: None,
            fabric_id: 0x5A1C_0F3E_9B2D_4471,
            label: String::from("matter-rs"),
            ours: Some(true),
        },
    ]);
    source
}

/// The list the API gives.
async fn listed(app: &axum::Router) -> Value {
    let answer = get(FABRICS).authorized().send(app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_no_secret(&answer.text, "GET /pairing/fabrics");
    answer.json()
}

#[tokio::test]
async fn the_fabrics_are_listed_and_one_is_removed_with_its_confirmation() {
    capture_log();
    let source = paired("fabrics-remove");
    let app = app_shared(&source, true);
    let google = json!({ "fabric_index": 1, "vendor_id": 24582, "vendor_name": "Google",
                         "fabric_id": "00000000000011AA", "label": "Home", "ours": false });
    // What is not known is `null`: the name of a vendor, the index of the controller's own.
    let unnamed = json!({ "fabric_index": 3, "vendor_id": 4660, "vendor_name": null,
                          "fabric_id": "FFFFFFFFFFFFFFFF", "label": "", "ours": false });
    let own = json!({ "fabric_index": null, "vendor_id": 65521, "vendor_name": null,
                      "fabric_id": "5A1C0F3E9B2D4471", "label": "matter-rs", "ours": true });
    assert_eq!(
        listed(&app).await,
        json!({ "fabrics": [google, unnamed, own] })
    );

    let answer = call(
        Method::DELETE,
        &format!("{FABRICS}/1?vendor_id=24582&fabric_id=0x11aa"),
    )
    .authorized()
    .send(&app)
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json(), json!({ "removed": google }));
    assert_no_secret(&answer.text, "DELETE /pairing/fabrics");
    assert_eq!(listed(&app).await, json!({ "fabrics": [unnamed, own] }));

    let log = log_records().join("\n");
    assert!(
        log.contains("removal of the node from a fabric requested by 127.0.0.1:50000"),
        "{log}"
    );
    assert_no_secret(&log, "the log");
}

/// Every refusal has a code of its own and leaves the fabrics as they are.
#[tokio::test]
async fn a_removal_that_is_refused_removes_nothing() {
    let source = paired("fabrics-refused");
    let app = app_shared(&source, true);
    let before = listed(&app).await;
    for (request, status, code) in [
        ("1", 400, "confirmation_missing"),
        ("1?vendor_id=24582", 400, "confirmation_missing"),
        ("1?fabric_id=11AA", 400, "confirmation_missing"),
        ("1?vendor_id=24582&fabric_id=11AB", 409, "fabric_changed"),
        ("1?vendor_id=24583&fabric_id=11AA", 409, "fabric_changed"),
        ("2?vendor_id=24582&fabric_id=11AA", 404, "unknown_fabric"),
        (
            "2?vendor_id=65521&fabric_id=5A1C0F3E9B2D4471",
            409,
            "own_fabric",
        ),
        ("0?vendor_id=24582&fabric_id=11AA", 400, "invalid_request"),
        ("255?vendor_id=24582&fabric_id=11AA", 400, "invalid_request"),
        ("one?vendor_id=24582&fabric_id=11AA", 400, "invalid_request"),
        ("1?vendor_id=65536&fabric_id=11AA", 400, "invalid_request"),
        ("1?vendor_id=24582&fabric_id=", 400, "invalid_request"),
        ("1?vendor_id=24582&fabric_id=xyz", 400, "invalid_request"),
        (
            "1?vendor_id=24582&fabric_id=00000000000011AA0",
            400,
            "invalid_request",
        ),
        (
            "1?vendor_id=24582&fabric_id=11AA&confirm=true",
            400,
            "invalid_request",
        ),
    ] {
        let answer = call(Method::DELETE, &format!("{FABRICS}/{request}"))
            .authorized()
            .send(&app)
            .await;
        assert_eq!(answer.status.as_u16(), status, "{request}: {}", answer.text);
        assert_eq!(answer.json()["error"], code, "{request}");
        assert_eq!(listed(&app).await, before, "{request}");
    }
}

/// The list says which ecosystems the owner uses: it needs the token like the removal, also
/// on the machine itself.
#[tokio::test]
async fn the_list_and_the_removal_need_the_token() {
    let removal = format!("{FABRICS}/1?vendor_id=24582&fabric_id=11AA");
    for (with_token, status, code) in [(true, 401, "unauthorized"), (false, 403, "token_required")]
    {
        let source = paired(&format!("fabrics-token-{with_token}"));
        let app = app_shared(&source, with_token);
        for request in [get(FABRICS), call(Method::DELETE, &removal)] {
            let answer = request.send(&app).await;
            assert_eq!(answer.status.as_u16(), status, "{}", answer.text);
            assert_eq!(answer.json()["error"], code);
            assert!(!answer.text.contains("Google"), "{}", answer.text);
        }
        assert_eq!(source.fake_fabrics().as_ref().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn fabrics_that_cannot_be_read_are_no_empty_list() {
    let source = paired("fabrics-unavailable");
    let app = app_shared(&source, true);
    *source.fake_fabrics() = Err(FabricRefusal {
        kind: FabricRefusalKind::Unavailable,
        message: String::from("the node is not running"),
    });
    for request in [
        get(FABRICS),
        call(
            Method::DELETE,
            &format!("{FABRICS}/1?vendor_id=24582&fabric_id=11AA"),
        ),
    ] {
        let answer = request.authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            answer.json(),
            json!({ "error": "fabrics_unavailable", "message": "the node is not running" })
        );
    }
}
