//! The commissioning window of the node over the API: opening and closing it, who may, what is
//! refused, and that no pairing code is in any answer or log line.

mod common;

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use common::{
    FakeSource, app_shared, assert_no_secret, call, capture_log, get, log_records, scratch,
};
use matter_rs_engine::Window;
use serde_json::{Value, json};

const PAIRING: &str = "/api/v1/pairing";
const WINDOW: &str = "/api/v1/pairing/window";

/// A commissioned node with a closed window.
fn commissioned(name: &str) -> Arc<FakeSource> {
    let source = Arc::new(FakeSource::new(&scratch(name)));
    source.set_node(Some(2), None, None);
    source
}

/// The members of `GET /pairing` that describe the window.
async fn window(app: &axum::Router) -> Value {
    let answer = get(PAIRING).authorized().send(app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_no_secret(&answer.text, "GET /pairing");
    let pairing = answer.json();
    json!([
        pairing["window_open"],
        pairing["window_kind"],
        pairing["window_seconds_left"]
    ])
}

#[tokio::test]
async fn the_window_opens_and_closes_and_no_answer_or_log_line_has_a_code() {
    capture_log();
    let source = commissioned("window-open");
    let app = app_shared(&source, true);
    assert_eq!(window(&app).await, json!([false, null, null]));

    // Without a body, and without the member, the window stays open for 15 minutes.
    let opened = call(Method::POST, WINDOW).authorized().send(&app).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.text);
    assert_eq!(opened.json(), json!({ "minutes": 15, "replaced": false }));
    assert_eq!(window(&app).await, json!([true, "basic", 900]));

    // A window that is open is replaced: the new time counts.
    let shorter = call(Method::POST, WINDOW)
        .authorized()
        .body(r#"{ "minutes": 3 }"#)
        .send(&app)
        .await;
    assert_eq!(shorter.status, StatusCode::OK, "{}", shorter.text);
    assert_eq!(shorter.json(), json!({ "minutes": 3, "replaced": true }));
    assert_eq!(window(&app).await, json!([true, "basic", 180]));

    // Closing is no error when none is open, as on the command line.
    for closed in [true, false] {
        let answer = call(Method::DELETE, WINDOW).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        assert_eq!(answer.json(), json!({ "closed": closed }));
        assert_no_secret(&answer.text, "DELETE /pairing/window");
    }
    assert_eq!(window(&app).await, json!([false, null, null]));
    for answer in [&opened, &shorter] {
        assert_no_secret(&answer.text, "POST /pairing/window");
    }
    assert_eq!(
        source.fake_window().asked,
        ["open 900", "open 180", "close", "close"]
    );

    let log = log_records().join("\n");
    assert!(
        log.contains("commissioning window for 180 s requested by 127.0.0.1:50000"),
        "{log}"
    );
    assert_no_secret(&log, "the log");
}

/// What somebody else did with the window is what the next answer says; what is not known is
/// `null` and not a guess.
#[tokio::test]
async fn the_answer_follows_a_window_of_somebody_else() {
    let source = commissioned("window-follows");
    let app = app_shared(&source, true);
    source.set_node(Some(2), Some(Window::Enhanced), None);
    assert_eq!(window(&app).await, json!([true, "enhanced", null]));
    source.set_node(Some(2), Some(Window::Basic), Some(299));
    assert_eq!(window(&app).await, json!([true, "basic", 299]));
    // A commissioning through it closed it.
    source.set_node(Some(3), None, None);
    assert_eq!(window(&app).await, json!([false, null, null]));
    let answer = get(PAIRING).authorized().send(&app).await.json();
    assert_eq!(answer["fabric_count"], 3);

    source.set_node(None, None, None);
    source.fake_window().max_fabrics = None;
    assert_eq!(window(&app).await, json!([null, null, null]));
    let answer = get(PAIRING).authorized().send(&app).await.json();
    for unknown in ["commissioned", "fabric_count", "max_fabrics"] {
        assert_eq!(answer[unknown], Value::Null, "{unknown}: {answer}");
    }
}

#[tokio::test]
async fn nothing_opens_or_closes_without_the_token() {
    for with_token in [true, false] {
        let source = commissioned(&format!("window-token-{with_token}"));
        let app = app_shared(&source, with_token);
        for method in [Method::POST, Method::DELETE] {
            let mut requests = vec![call(method.clone(), WINDOW).host("localhost")];
            if with_token {
                requests.push(call(method.clone(), WINDOW).bearer("wrong"));
            }
            for request in requests {
                let answer = request.send(&app).await;
                let (status, code) = if with_token {
                    (StatusCode::UNAUTHORIZED, "unauthorized")
                } else {
                    (StatusCode::FORBIDDEN, "token_required")
                };
                assert_eq!(answer.status, status, "{method}: {}", answer.text);
                assert_eq!(answer.json()["error"], code, "{method}");
            }
        }
        assert!(source.fake_window().asked.is_empty());
    }
}

#[tokio::test]
async fn only_three_to_fifteen_minutes_are_accepted() {
    let source = commissioned("window-minutes");
    let app = app_shared(&source, true);
    for body in [
        r#"{ "minutes": 2 }"#,
        r#"{ "minutes": 16 }"#,
        r#"{ "minutes": 0 }"#,
        r#"{ "minutes": -5 }"#,
        r#"{ "minutes": 3.5 }"#,
        r#"{ "minutes": "5" }"#,
        r#"{ "minutes": 18446744073709551615 }"#,
        "5",
        "[]",
        "minutes = 5",
        "\u{0}",
    ] {
        let answer = call(Method::POST, WINDOW)
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(answer.json()["error"], "invalid_request", "{body}");
    }
    let answer = call(Method::POST, WINDOW)
        .authorized()
        .body(vec![b' '; matter_rs_mgmt_api::MAX_BODY_BYTES + 1])
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.json()["error"], "body_too_large");
    assert!(source.fake_window().asked.is_empty());

    for body in ["", " \n", "{}", r#"{ "minutes": null }"#] {
        let answer = call(Method::POST, WINDOW)
            .authorized()
            .body(body)
            .send(&app)
            .await;
        assert_eq!(answer.json()["minutes"], 15, "{body:?}: {}", answer.text);
    }
}

#[tokio::test]
async fn a_node_without_a_free_place_refuses_with_that_reason() {
    let source = commissioned("window-full");
    let app = app_shared(&source, true);
    source.fake_window().max_fabrics = Some(2);
    let answer = call(Method::POST, WINDOW).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["error"], "no_free_fabric");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("part of 2 fabrics and has places for 2"),
        "{message}"
    );
    assert_eq!(window(&app).await, json!([false, null, null]));
}

#[tokio::test]
async fn a_node_that_cannot_change_its_window_says_why() {
    let source = commissioned("window-unavailable");
    let app = app_shared(&source, true);
    source.fake_window().unavailable = Some(String::from("the service is stopping"));
    for method in [Method::POST, Method::DELETE] {
        let answer = call(method.clone(), WINDOW).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{method}");
        assert_eq!(answer.json()["error"], "window_unavailable");
        assert_eq!(
            answer.json()["message"],
            "the commissioning window was not changed: the service is stopping"
        );
    }
}
