use serde_json::{Value, json};

use super::{OwnAction, OwnAnswer, OwnQuestion, OwnState, OwnUpdates, ServiceUpdate, fabric_name};
use crate::api::{Failure, Request, Response, parse};
use crate::controller::{Ecosystems, words};
use crate::text::Tone;

fn answer<T: serde::de::DeserializeOwned>(body: &Value) -> T {
    parse(&Response {
        status: 200,
        body: body.to_string(),
    })
    .expect("an answer of the API")
}

/// A service with an offer that waits for a confirmation here, changed by `more`.
fn service(more: Value) -> ServiceUpdate {
    let mut body = json!({
        "enabled": true, "confirm": "local", "check": true,
        "installed": {"version": 10200, "version_string": "1.2.0"},
        "state": "waiting-for-consent", "target": null, "download": null,
        "providers": [{"fabric_index": 2, "node": 5, "endpoint": 0}],
        "offer": {"version": 10300, "version_string": "1.3.0", "seen": 1_798_243_200,
                  "provider": {"fabric_index": 2, "node": 5, "endpoint": 0}},
        "allowed_until": null, "last": null, "helper": null, "helper_error": null,
    });
    for (key, value) in more.as_object().expect("members") {
        body[key] = value.clone();
    }
    answer(&body)
}

fn idle(more: Value) -> ServiceUpdate {
    let mut members = json!({"state": "idle", "offer": null});
    for (key, value) in more.as_object().expect("members") {
        members[key] = value.clone();
    }
    service(members)
}

fn refused(status: u16, code: &str, message: &str) -> Failure {
    parse::<ServiceUpdate>(&Response {
        status,
        body: json!({"error": code, "message": message}).to_string(),
    })
    .unwrap_err()
}

fn page(answer: Result<ServiceUpdate, Failure>) -> OwnUpdates {
    let mut page = OwnUpdates::default();
    tell(&mut page, answer);
    page
}

fn tell(page: &mut OwnUpdates, answer: Result<ServiceUpdate, Failure>) {
    let number = page.ask();
    page.answered(number, answer);
}

#[test]
fn nothing_offered_never_looks_like_up_to_date() {
    let quiet = idle(json!({}));
    let (text, tone) = words::own_state(&quiet);
    assert_eq!((text.as_str(), tone), ("nothing is offered", Tone::Neutral));
    for state in [
        "idle",
        "querying",
        "delayed-on-query",
        "waiting-for-consent",
        "downloading",
        "checking",
        "delayed-on-apply",
        "applying",
        "rolling-back",
        "a-word-of-a-later-service",
    ] {
        for service in [
            service(json!({"state": state})),
            idle(json!({"state": state})),
        ] {
            let (text, tone) = words::own_state(&service);
            assert_ne!(tone, Tone::Good, "{state}");
            assert!(!text.contains("up to date") && !text.is_empty(), "{text}");
        }
    }
    let (text, _) = words::own_state(&service(json!({})));
    assert_eq!(text, "update to 1.3.0 (10300) is offered");
}

#[test]
fn every_reason_says_what_to_do() {
    for reason in [
        "not-configured",
        "helper-not-installed",
        "helper-not-enabled",
        "helper-not-ready",
        "helper-status-unreadable",
        "other-state-directory",
        "no-packages",
        "no-requestor",
    ] {
        let off = service(json!({
            "enabled": false, "reason": reason, "state": null, "offer": null,
            "message": "the update helper says: this build has no release key",
        }));
        let (text, tone) = words::own_state(&off);
        assert_eq!((text.as_str(), tone), ("takes no updates", Tone::Neutral));
        let said = words::own_off(&off).expect("a reason");
        assert!(
            [
                "estart the service",
                "way it was installed",
                "/var/lib/matter-rs"
            ]
            .iter()
            .any(|hint| said.contains(hint)),
            "{reason}: {said}"
        );
        assert_eq!(words::own_explained(&off), None);
    }
    // What the helper says itself is not lost, and an unknown reason is shown as it came.
    let off = |reason: Value, message: Value| {
        words::own_off(&service(
            json!({"enabled": false, "reason": reason, "message": message}),
        ))
        .unwrap()
    };
    assert!(
        off(json!("helper-not-ready"), json!("no release key")).starts_with("No release key. ")
    );
    assert_eq!(
        off(json!("moon-phase"), json!("")),
        "The service gives the reason `moon-phase`."
    );
    assert_eq!(off(json!("moon-phase"), json!("wait")), "Wait.");
    assert_eq!(
        off(Value::Null, Value::Null),
        "The service gives the reason `unknown`."
    );
    assert_eq!(words::own_off(&service(json!({}))), None);
}

#[test]
fn an_answer_of_any_shape_is_read_as_far_as_it_goes() {
    let empty: ServiceUpdate = answer(&json!({}));
    assert_eq!(empty, ServiceUpdate::default());
    assert_eq!(
        words::own_state(&empty),
        ("unknown".to_owned(), Tone::Neutral)
    );
    assert_eq!(words::own_off(&empty), None);
    assert!(!empty.is_running() && !empty.is_cancellable());
    let odd = service(json!({
        "enabled": "yes", "installed": [], "state": 7, "download": {"done": 1},
        "providers": [3, {"fabric_index": "x"}], "offer": 1, "last": false,
    }));
    assert_eq!(
        (odd.enabled, odd.installed.as_ref(), odd.download),
        (None, None, None)
    );
    assert_eq!(odd.providers.as_ref().map(Vec::len), Some(1));
    assert!(odd.fabrics().is_empty() && odd.offer.is_none() && odd.last.is_none());
    assert!(
        parse::<ServiceUpdate>(&Response {
            status: 200,
            body: String::from("[]"),
        })
        .is_err()
    );
}

#[test]
fn whose_confirmation_counts_and_who_is_asked_is_said() {
    let said = words::own_explained(&idle(json!({"confirm": "administrator"}))).unwrap();
    assert!(said.contains("confirmed in the ecosystem"), "{said}");
    assert!(said.contains("once a day"), "{said}");
    let said = words::own_explained(&idle(json!({"check": false, "providers": []}))).unwrap();
    assert!(said.contains("confirmed here"), "{said}");
    assert!(
        said.contains("only on request") && said.contains("nobody to ask"),
        "{said}"
    );
    assert!(!idle(json!({"confirm": "administrator"})).is_confirmed_here());
    assert!(idle(json!({})).is_confirmed_here());
}

#[test]
fn an_installation_names_the_version_that_was_asked_about() {
    let mut page = page(Ok(service(json!({}))));
    assert_eq!(page.confirmed(), None, "nobody was asked");
    page.confirm_install();
    let question = page.confirming().cloned().expect("a question");
    let facts = words::own_facts(&question, String::from("fabric 2"));
    assert_eq!(
        facts
            .iter()
            .map(|(_, fact)| fact.as_str())
            .collect::<Vec<_>>(),
        ["1.2.0 (10200)", "1.3.0 (10300)", "fabric 2"]
    );
    // Another offer came while the user read the question.
    tell(
        &mut page,
        Ok(service(
            json!({"offer": {"version": 10400, "version_string": "1.4.0"}}),
        )),
    );
    let (action, request) = page.confirmed().expect("a request");
    assert_eq!(action, OwnAction::Install);
    assert_eq!(request.path, "/api/v1/self-update/install");
    assert_eq!(request.body.as_deref(), Some(r#"{"version":10300}"#));
    assert_eq!(page.confirming(), None);
    page.acted(
        action,
        &Err(refused(
            404,
            "unknown_offer",
            "no update with this version is offered",
        )),
    );
    let (said, tone) = page.notice().expect("a notice");
    assert_eq!(*tone, Tone::Bad);
    assert!(said.contains("Nothing was installed"), "{said}");

    // An offer without a number cannot be named, and without an offer there is no question.
    tell(
        &mut page,
        Ok(service(json!({"offer": {"version_string": "1.4.0"}}))),
    );
    page.confirm_install();
    assert_eq!(page.confirmed(), None);
    tell(&mut page, Ok(idle(json!({}))));
    page.confirm_install();
    assert_eq!(page.confirming(), None);
    page.confirm_install();
    page.keep();
    assert_eq!(page.confirmed(), None);
}

#[test]
fn a_window_is_confirmed_as_well() {
    let mut page = page(Ok(idle(json!({}))));
    page.confirm_allow(60);
    assert_eq!(page.confirming(), Some(&OwnQuestion::Allow { minutes: 60 }));
    assert_eq!(
        words::own_facts(&OwnQuestion::Allow { minutes: 60 }, String::new()),
        [("For", String::from("1 hour"))]
    );
    let (action, request) = page.confirmed().unwrap();
    assert_eq!(request.path, "/api/v1/self-update/allow");
    assert_eq!(request.body.as_deref(), Some(r#"{"minutes":60}"#));
    page.acted(
        action,
        &Ok(answer(
            &json!({"minutes": 60, "allowed_until": 1_798_243_200}),
        )),
    );
    let (said, tone) = page.notice().unwrap();
    assert!(said.contains("until 2026-12-26"), "{said}");
    assert_eq!(*tone, Tone::Good);
    for (minutes, text) in [
        (1, "1 minute"),
        (15, "15 minutes"),
        (90, "90 minutes"),
        (1440, "24 hours"),
    ] {
        assert_eq!(words::minutes_text(minutes), text);
    }
}

#[test]
fn a_restart_for_the_update_is_no_error_that_stays() {
    let mut page = page(Ok(service(json!({
        "state": "applying", "offer": null,
        "target": {"version": 10300, "version_string": "1.3.0"},
    }))));
    assert!(page.is_following());
    assert_eq!(page.silence(), None);
    page.acted(OwnAction::Install, &Ok(OwnAnswer::default()));
    // No answer, the last words of the service, and what a proxy before it says meanwhile.
    for away in [
        Failure::unreachable("connection refused"),
        refused(503, "self_update_unavailable", "the service is stopping"),
        parse::<ServiceUpdate>(&Response {
            status: 502,
            body: String::from("<html>Bad Gateway</html>"),
        })
        .unwrap_err(),
    ] {
        tell(&mut page, Err(away));
        assert_eq!(page.silence(), Some(words::OWN_RESTARTING));
        assert!(matches!(page.state(), Some(OwnState::Known(_))));
        assert!(page.is_following(), "it is asked again soon");
    }
    tell(
        &mut page,
        Ok(idle(json!({
            "installed": {"version": 10300, "version_string": "1.3.0"},
            "last": {"result": "installed", "reason": null, "detail": null, "version": 10300,
                     "version_string": "1.3.0", "at": 1_798_243_200},
        }))),
    );
    assert_eq!(page.silence(), None);
    assert_eq!(words::version(page.before()), "1.2.0 (10200)");
    assert_eq!(
        page.notice(),
        None,
        "what was said before the restart is over"
    );
    assert!(!page.is_following());
}

#[test]
fn a_service_that_is_away_keeps_what_it_said_last() {
    let mut page = page(Err(Failure::unreachable("refused")));
    assert!(matches!(page.state(), Some(OwnState::Failed(_))));
    assert_eq!(page.silence(), None);
    tell(&mut page, Ok(service(json!({}))));
    tell(&mut page, Err(Failure::unreachable("refused")));
    assert_eq!(page.silence(), Some(words::OWN_SILENT));
    // A refusal is an answer: it is shown in place of what was known.
    tell(
        &mut page,
        Err(refused(401, "unauthorized", "the token is wrong")),
    );
    assert_eq!(page.silence(), None);
    assert!(matches!(page.state(), Some(OwnState::Failed(_))));
    page.forget();
    assert_eq!(page.state(), None);
}

#[test]
fn a_build_without_updates_of_itself_says_so() {
    let page = page(Err(refused(404, "not_found", "there is nothing here")));
    assert_eq!(page.state(), Some(&OwnState::NotBuilt));
    assert!(words::OWN_NOT_BUILT.contains("release packages"));
}

#[test]
fn an_answer_that_is_older_than_what_is_known_is_dropped() {
    let mut page = page(Ok(service(json!({}))));
    let old = page.ask();
    page.acted(
        OwnAction::Cancel,
        &Ok(answer(&json!({"cancelled": "waiting-for-consent"}))),
    );
    tell(&mut page, Ok(idle(json!({}))));
    page.answered(old, Ok(service(json!({}))));
    assert_eq!(
        page.state(),
        Some(&OwnState::Known(Box::new(idle(json!({})))))
    );
    page.asking();
    assert_eq!(page.notice(), None);
    // The answer to a question of before the token was taken away says nothing either.
    let old = page.ask();
    page.forget();
    page.answered(old, Ok(service(json!({}))));
    assert_eq!(page.state(), None);
}

#[test]
fn the_progress_is_in_numbers_only_where_there_are_some() {
    let downloading = |download: Value| {
        service(
            json!({"state": "downloading", "offer": null, "download": download,
                       "target": {"version": 10300, "version_string": null}}),
        )
    };
    let half = downloading(json!({"done": 5_000_000, "size": 10_000_000}));
    assert_eq!(half.percent(), Some(50));
    assert_eq!(
        words::own_progress(&half),
        "Downloading the update: 5.0 MB of 10.0 MB (50 %)."
    );
    assert_eq!(words::own_state(&half).0, "updating to 10300, 50 %");
    for unknown in [
        Value::Null,
        json!({"done": 1}),
        json!({"done": 0, "size": 0}),
    ] {
        let service = downloading(unknown);
        assert_eq!(service.percent(), None);
        assert_eq!(words::own_progress(&service), "Downloading the update.");
    }
    for state in ["checking", "delayed-on-apply", "applying", "rolling-back"] {
        let said = words::own_progress(&service(json!({"state": state})));
        assert!(!said.contains(state), "{state} has no words");
    }
    assert!(!service(json!({"state": "rolling-back"})).is_cancellable());
    assert!(service(json!({"state": "applying"})).is_cancellable());
    assert!(idle(json!({"allowed_until": 1})).is_cancellable());
    assert!(!idle(json!({})).is_cancellable());
}

#[test]
fn the_end_of_an_update_says_what_runs_and_why() {
    let ended = |last: Value| {
        let service = service(json!({"last": last}));
        words::own_ended(service.last.as_ref().expect("an end"))
    };
    assert_eq!(
        ended(
            json!({"result": "installed", "version": 10300, "version_string": "1.3.0",
                     "at": 1_798_243_200})
        ),
        (
            String::from("The update to 1.3.0 (10300) was installed (2026-12-26 00:00:00 UTC)."),
            Tone::Good
        )
    );
    let (said, tone) = ended(json!({"result": "rolled back", "reason": "did not start",
                                    "detail": "exit code 1", "version": 10300}));
    assert!(
        said.contains("the version before is back. Did not start: exit code 1."),
        "{said}"
    );
    assert_eq!(tone, Tone::Bad);
    for (result, tone) in [
        ("refused", Tone::Bad),
        ("failed", Tone::Bad),
        ("discarded", Tone::Neutral),
        ("not confirmed", Tone::Neutral),
        ("cancelled", Tone::Neutral),
        ("a-word-of-a-later-service", Tone::Neutral),
    ] {
        assert_eq!(
            ended(json!({"result": result, "version": 10300})).1,
            tone,
            "{result}"
        );
    }
    assert_eq!(ended(json!({})).0, "The update ended with “unknown”.");
}

#[test]
fn the_origin_of_an_offer_is_named_as_far_as_it_is_known() {
    let list: Ecosystems = answer(&json!({"fabrics": [
        {"fabric_index": 1, "vendor_id": 4937, "vendor_name": "Apple", "label": "Home"},
        {"fabric_index": 2, "vendor_id": 24582, "vendor_name": "Google", "label": "Our \u{202e}flat"},
        {"fabric_index": null, "vendor_id": 65521, "ours": true},
    ]}));
    let name = fabric_name(Some(2), Some(&list));
    assert!(
        name.starts_with("Google, 0x6006 (24582), label “"),
        "{name}"
    );
    assert!(
        name.ends_with("(fabric 2)") && !name.contains('\u{202e}'),
        "{name}"
    );
    assert_eq!(fabric_name(Some(3), Some(&list)), "fabric 3");
    assert_eq!(fabric_name(Some(2), None), "fabric 2");
    assert_eq!(fabric_name(None, Some(&list)), "fabric unknown");
    assert_eq!(service(json!({})).fabrics(), [2]);
}

#[test]
fn what_an_action_came_to_is_said() {
    let said = |action, body: Value| {
        let mut page = OwnUpdates::default();
        page.acted(action, &Ok(answer(&body)));
        page.notice().unwrap().0.clone()
    };
    assert!(said(OwnAction::Check, json!({"asking": 1})).starts_with("One ecosystem is asked."));
    assert!(said(OwnAction::Check, json!({"asking": 3})).contains("asked: 3."));
    assert!(said(OwnAction::Check, json!({})).contains("asked: unknown."));
    assert!(said(OwnAction::Install, json!({"installing": {}})).contains("confirmed"));
    assert!(said(OwnAction::Cancel, json!({"cancelled": "downloading"})).contains("was ended"));
    assert!(
        said(
            OwnAction::Cancel,
            json!({"cancelled": null, "window_closed": true})
        )
        .contains("window is closed")
    );
    assert!(said(OwnAction::Cancel, json!({"cancelled": null})).contains("Nothing was under way"));

    let refusal = |action, failure| {
        let mut page = OwnUpdates::default();
        page.acted(action, &Err(failure));
        page.notice().unwrap().0.clone()
    };
    assert!(refusal(OwnAction::Install, Failure::unreachable("refused")).contains("all the same"));
    assert!(!refusal(OwnAction::Check, Failure::unreachable("refused")).contains("all the same"));
    assert!(
        refusal(OwnAction::Check, refused(403, "token_required", "no token"))
            .contains("matter-rs self-update status")
    );
    assert_eq!(
        refusal(
            OwnAction::Cancel,
            refused(409, "too_late", "the helper has it")
        ),
        "The helper has it."
    );
    assert!(
        refusal(
            OwnAction::Check,
            refused(409, "update_in_progress", "an update runs")
        )
        .ends_with("try again when it has ended.")
    );
    assert!(refusal(OwnAction::Check, refused(500, "odd", "")).contains("`odd`"));
}

#[test]
fn the_button_that_ends_something_says_what_it_ends() {
    for (service, label) in [
        (
            service(json!({"state": "downloading"})),
            "Cancel the update",
        ),
        (service(json!({})), "Drop the offer"),
        (
            idle(json!({"allowed_until": 5})),
            "Close the window for an installation",
        ),
        (idle(json!({"state": "querying"})), "Stop asking"),
    ] {
        assert!(service.is_cancellable());
        assert_eq!(words::own_cancel(&service), label);
    }
    assert_eq!(
        Request::cancel_own_update().path,
        "/api/v1/self-update/cancel"
    );
    assert_eq!(Request::check_own_updates().body, None);
}
