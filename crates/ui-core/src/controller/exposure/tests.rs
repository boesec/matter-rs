//! The form of the settings that say how a node is shown to the outside.

use serde_json::{Value, json};

use super::{Bridged, Choice, Exposure, NewNode, Outcome, Outside, Switch};
use crate::api::{Failure, Request, Response, parse};
use crate::controller::words;
use crate::text::Tone;

fn read(body: &Value) -> Exposure {
    parse(&Response {
        status: 200,
        body: body.to_string(),
    })
    .expect("an answer of the API")
}

fn refused(status: u16, code: &str) -> Failure {
    parse::<Exposure>(&Response {
        status,
        body: json!({"error": code, "message": "the message"}).to_string(),
    })
    .unwrap_err()
}

/// The node with three parts, one after the other on the endpoints 1 to 3, and what it has
/// `bridged` on.
fn exposure(topic: &str, mirrored: bool, set: bool, bridged: &Value) -> Value {
    let on = |endpoint: u64| match bridged {
        Value::String(word) => word == "all",
        other => other.as_array().unwrap().contains(&json!(endpoint)),
    };
    json!({
        "node": 2, "name": "Hall", "topic": topic, "mirrored": mirrored, "set": set,
        "bridged": bridged,
        "parts": [
            {"endpoint": 1, "kind": "on-off-light", "features": [], "label": "Left", "bridged": on(1)},
            {"endpoint": 2, "kind": "on-off-light", "features": [], "label": null, "bridged": on(2)},
            {"endpoint": 3, "kind": "generic-switch", "features": [], "label": null, "bridged": on(3)},
        ],
        "not_exposed": [
            {"endpoint": 0, "device_types": [22], "reason": "structure of the node"},
        ],
    })
}

fn page(current: &Value) -> Outside {
    let mut page = Outside::default();
    let number = page.ask();
    page.answered(number, Ok(read(current)));
    page
}

/// The user saves while the service has `now`: the request, if there is one.
fn save(page: &mut Outside, now: &Value) -> Option<Request> {
    let number = page.save()?;
    page.read_before_saving(2, number, Ok(read(now)))
}

fn body(request: &Request) -> Value {
    assert_eq!(
        (request.method.name(), request.path.as_str()),
        ("PATCH", "/api/v1/controller/nodes/2/exposure")
    );
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

#[test]
fn the_settings_are_read_with_the_parts_and_what_is_none() {
    let page = page(&exposure("hall", true, false, &json!([1, 3])));
    let current = page.current().unwrap();
    assert_eq!(current.topic.as_deref(), Some("hall"));
    assert_eq!(page.switch(Switch::Mirrored), Some(true));
    assert_eq!(page.switch(Switch::Set), Some(false));
    assert_eq!(page.choice(), Some(Choice::Single));
    assert_eq!(
        [1, 2, 3].map(|part| page.is_ticked(part)),
        [true, false, true]
    );
    let parts = current.parts.as_ref().unwrap();
    assert_eq!(parts[0].kind.as_deref(), Some("on-off-light"));
    assert_eq!(parts[0].label.as_deref(), Some("Left"));
    assert_eq!(parts[1].label, None);
    assert_eq!(
        current.not_exposed[0].reason.as_deref(),
        Some("structure of the node")
    );
    assert!(!page.is_changed());

    for (bridged, choice, ticked) in [
        (json!("all"), Choice::All, true),
        (json!("none"), Choice::Nothing, false),
        (json!([]), Choice::Nothing, false),
    ] {
        let mut answer = exposure("hall", true, true, &json!("none"));
        answer["bridged"] = bridged;
        let page = self::page(&answer);
        assert_eq!(page.choice(), Some(choice));
        assert_eq!(page.is_ticked(2), ticked);
    }
}

#[test]
fn what_the_service_does_not_say_is_unknown_and_never_sent() {
    for odd in [
        json!({}),
        json!({"topic": 7, "mirrored": "yes", "set": null, "bridged": "some", "parts": 1}),
        json!({"bridged": [1, "2"]}),
        json!({"bridged": [1, -2]}),
    ] {
        let mut page = page(&odd);
        assert_eq!(page.switch(Switch::Mirrored), None, "{odd}");
        assert_eq!(page.choice(), None, "{odd}");
        assert_eq!(page.current().unwrap().parts, None, "{odd}");
        page.turn(Switch::Mirrored, false);
        page.choose(Choice::Nothing);
        page.tick(1, true);
        assert!(!page.is_ticked(1), "{odd}");
        assert!(!page.is_changed(), "{odd}");
    }
    // Before there is any answer nothing can be changed either.
    let mut page = Outside::default();
    page.type_topic("attic");
    page.turn(Switch::Set, false);
    assert!(!page.is_changed());
}

#[test]
fn only_what_changed_is_sent_and_the_answer_is_shown() {
    let now = exposure("hall", true, true, &json!([1]));
    let mut form = page(&now);
    form.turn(Switch::Set, false);
    assert!(form.is_changed());
    assert_eq!(form.switch(Switch::Set), Some(false));
    assert_eq!(body(&save(&mut form, &now).unwrap()), json!({"set": false}));
    // The service has the last word, whatever was asked for.
    form.saved(Ok(read(&exposure("hall", false, false, &json!("none")))));
    assert_eq!(form.switch(Switch::Mirrored), Some(false));
    assert_eq!(form.choice(), Some(Choice::Nothing));
    assert!(!form.is_changed());
    assert_eq!(
        form.notice().unwrap(),
        &(words::EXPOSURE_SAVED.into(), Tone::Good)
    );

    let mut form = page(&now);
    form.turn(Switch::Mirrored, false);
    assert_eq!(
        body(&save(&mut form, &now).unwrap()),
        json!({"mirrored": false})
    );

    for (choice, sent) in [(Choice::All, json!("all")), (Choice::Single, json!([1, 2]))] {
        let mut form = page(&now);
        form.choose(choice);
        if choice == Choice::Single {
            assert!(!form.is_changed());
            form.tick(2, true);
        }
        assert_eq!(
            body(&save(&mut form, &now).unwrap()),
            json!({"bridged": sent})
        );
    }

    // Turned there and back is no change, and neither is the name the node has.
    let mut form = page(&now);
    form.turn(Switch::Set, false);
    form.turn(Switch::Set, true);
    form.tick(2, true);
    form.tick(2, false);
    form.choose(Choice::All);
    form.choose(Choice::Single);
    form.type_topic(" hall ");
    assert!(!form.is_changed());
    form.type_topic("  ");
    assert!(!form.is_changed());
    form.turn(Switch::Set, false);
    form.discard();
    assert!(!form.is_changed());
}

#[test]
fn a_change_made_elsewhere_is_not_overwritten() {
    // The user touches `set` and one part. Meanwhile somebody else changes the rest.
    let mut form = page(&exposure("hall", true, true, &json!("none")));
    form.turn(Switch::Set, false);
    form.choose(Choice::Single);
    form.tick(2, true);
    let elsewhere = exposure("attic", false, true, &json!([1]));
    let request = save(&mut form, &elsewhere).unwrap();
    assert_eq!(body(&request), json!({"set": false, "bridged": [1, 2]}));

    // The same when the page saw it before the user saved, and it shows it.
    let mut form = page(&exposure("hall", true, true, &json!([1])));
    form.tick(2, true);
    let number = form.ask();
    form.answered(
        number,
        Ok(read(&exposure("attic", false, true, &json!([1, 3])))),
    );
    assert_eq!(form.switch(Switch::Mirrored), Some(false));
    assert_eq!(
        [1, 2, 3].map(|part| form.is_ticked(part)),
        [true, true, true]
    );

    // All parts were switched on elsewhere, which holds the wish already.
    let request = save(&mut form, &exposure("attic", false, true, &json!("all")));
    assert_eq!(request, None);
    assert_eq!(form.notice().unwrap().0, words::EXPOSURE_AS_WANTED);
    assert_eq!(form.choice(), Some(Choice::All));

    // What somebody else did as the user wanted it is no change of the user's any more.
    let mut form = page(&exposure("hall", true, true, &json!("none")));
    form.turn(Switch::Set, false);
    form.choose(Choice::All);
    for settings in [
        exposure("hall", true, false, &json!("all")),
        exposure("hall", true, true, &json!("none")),
    ] {
        let number = form.ask();
        form.answered(number, Ok(read(&settings)));
        assert!(!form.is_changed());
    }
}

#[test]
fn a_new_topic_name_asks_first() {
    let now = exposure("hall", true, true, &json!("none"));
    let mut form = page(&now);
    form.type_topic(" attic ");
    assert_eq!(save(&mut form, &now), None);
    let question = form.asking().expect("a question").clone();
    assert_eq!(
        question.topic,
        Some((Some("hall".into()), String::from("attic")))
    );
    assert!(question.parts.is_empty());
    // "Keep it" sends nothing and leaves the form as it is.
    form.keep();
    assert_eq!((form.asking(), form.typed_topic()), (None, " attic "));

    assert_eq!(save(&mut form, &now), None);
    let request = save(&mut form, &now).expect("confirmed");
    assert_eq!(body(&request), json!({"topic": "attic"}));
    assert_eq!(form.asking(), None);
    form.saved(Ok(read(&exposure("attic", true, true, &json!("none")))));
    assert_eq!(form.typed_topic(), "");

    // One that cannot be a topic name is not even asked about.
    for topic in ["a/b", "#", &"x".repeat(65)] {
        form.type_topic(topic);
        assert_eq!(form.save(), None);
        assert_eq!(form.notice().unwrap().1, Tone::Bad);
        assert_eq!(form.asking(), None);
    }
}

#[test]
fn switching_a_part_off_asks_first_and_names_it() {
    let now = exposure("hall", true, true, &json!([1, 2]));
    let mut form = page(&now);
    form.tick(1, false);
    form.tick(3, true);
    assert_eq!(save(&mut form, &now), None);
    let question = form.asking().unwrap();
    let endpoints: Vec<_> = question.parts.iter().map(|part| part.endpoint).collect();
    assert_eq!(endpoints, [Some(1)]);
    assert!(!question.later);
    assert_eq!(
        body(&save(&mut form, &now).unwrap()),
        json!({"bridged": [2, 3]})
    );

    let all = exposure("hall", true, true, &json!("all"));
    let mut form = page(&all);
    form.choose(Choice::Nothing);
    assert_eq!(save(&mut form, &all), None);
    assert_eq!(form.asking().unwrap().parts.len(), 3);
    assert!(form.asking().unwrap().later);
    assert_eq!(
        body(&save(&mut form, &all).unwrap()),
        json!({"bridged": "none"})
    );

    // From all to every part singly nothing disappears, so nothing is asked.
    let mut form = page(&all);
    form.choose(Choice::Single);
    assert!(form.is_ticked(3));
    assert_eq!(
        body(&save(&mut form, &all).unwrap()),
        json!({"bridged": [1, 2, 3]})
    );

    // A part the service does not bridge on is missed by nobody.
    let mut own = all.clone();
    own["own_node"] = json!(true);
    for part in own["parts"].as_array_mut().unwrap() {
        part["bridged"] = json!(false);
    }
    let mut form = page(&own);
    form.choose(Choice::Nothing);
    assert_eq!(
        body(&save(&mut form, &own).unwrap()),
        json!({"bridged": "none"})
    );
}

#[test]
fn a_confirmation_holds_only_for_what_was_shown() {
    let now = exposure("hall", true, true, &json!([1]));
    let mut form = page(&now);
    form.choose(Choice::Nothing);
    assert_eq!(save(&mut form, &now), None);
    // Another part was switched on while the user was reading: it would go as well.
    let elsewhere = exposure("hall", true, true, &json!([1, 2]));
    assert_eq!(save(&mut form, &elsewhere), None);
    assert_eq!(form.asking().unwrap().parts.len(), 2);
    assert_eq!(form.notice().unwrap().0, words::QUESTION_CHANGED);
    assert!(save(&mut form, &elsewhere).is_some());

    // The same for a label the device changed, and for a change of the form itself.
    let mut form = page(&now);
    form.tick(1, false);
    assert_eq!(save(&mut form, &now), None);
    let mut renamed = now.clone();
    renamed["parts"][0]["label"] = json!("Right");
    assert_eq!(save(&mut form, &renamed), None);
    assert!(form.asking().is_some());
    form.turn(Switch::Set, false);
    assert_eq!(form.asking(), None, "asked again with the next attempt");
    assert_eq!(save(&mut form, &renamed), None);
    assert!(form.asking().is_some());
}

#[test]
fn an_endpoint_without_a_part_is_shown_and_not_sent_again() {
    let now = exposure("hall", true, true, &json!([1, 9]));
    let mut form = page(&now);
    assert_eq!(form.current().unwrap().without_part(), [9]);
    assert!(!form.is_changed());
    form.turn(Switch::Set, false);
    assert_eq!(body(&save(&mut form, &now).unwrap()), json!({"set": false}));
    // The service would refuse a list with it.
    let mut form = page(&now);
    form.tick(2, true);
    assert_eq!(
        body(&save(&mut form, &now).unwrap()),
        json!({"bridged": [1, 2]})
    );
    assert_eq!(
        read(&exposure("hall", true, true, &json!("all"))).without_part(),
        [0_u64; 0]
    );
}

#[test]
fn a_refusal_is_said_and_keeps_the_form() {
    let now = exposure("hall", true, true, &json!("none"));
    for (failure, perhaps) in [
        (refused(409, "topic_taken"), false),
        (refused(400, "invalid_request"), false),
        (refused(404, "unknown_node"), false),
        (refused(500, "storage"), false),
        (refused(504, "timeout"), true),
        (Failure::unreachable("down"), true),
    ] {
        let mut form = page(&now);
        form.turn(Switch::Set, false);
        assert!(save(&mut form, &now).is_some());
        form.saved(Err(failure.clone()));
        let (text, tone) = form.notice().unwrap();
        assert_eq!(*tone, Tone::Bad);
        assert!(text.starts_with(&words::failure(&failure)), "{text}");
        assert_eq!(
            text.ends_with(words::EXPOSURE_PERHAPS_SAVED),
            perhaps,
            "{text}"
        );
        assert!(form.is_changed(), "the form keeps what was typed");
        // It may have been made all the same: then the next answer shows it.
        let number = form.ask();
        form.answered(
            number,
            Ok(read(&exposure("hall", true, false, &json!("none")))),
        );
        assert!(!form.is_changed());
    }

    // The settings could not be read before the change: nothing was sent.
    let mut form = page(&now);
    form.turn(Switch::Set, false);
    let number = form.save().unwrap();
    let request = form.read_before_saving(2, number, Err(refused(503, "stopping")));
    assert_eq!(request, None);
    assert!(form.notice().unwrap().0.ends_with(words::NOTHING_CHANGED));
    assert!(form.is_changed());
}

#[test]
fn an_answer_from_before_a_change_is_dropped() {
    let now = exposure("hall", true, true, &json!("none"));
    let after = exposure("hall", true, false, &json!("none"));
    let mut form = page(&now);
    form.turn(Switch::Set, false);
    let request = save(&mut form, &now);
    assert!(request.is_some());
    let early = form.ask();
    form.saved(Ok(read(&after)));
    form.answered(early, Ok(read(&now)));
    assert_eq!(form.switch(Switch::Set), Some(false));
    // A failure later on is said beside what is known.
    let number = form.ask();
    form.answered(number, Err(Failure::unreachable("down")));
    assert!(form.failure().is_some() && form.current().is_some());
    let number = form.ask();
    form.answered(number, Ok(read(&now)));
    assert!(form.failure().is_none());
}

#[test]
fn a_new_device_is_shown_as_the_command_line_shows_it() {
    // `nodes commission` without options: mirrored, `set` taken, nothing bridged on.
    let NewNode {
        mirrored,
        set,
        bridge_all,
    } = NewNode::default();
    assert!(mirrored && set && !bridge_all);
    let sent = read(&NewNode::default().to_json());
    assert_eq!(sent.bridged, Some(Bridged::Endpoints([].into())));
}

/// The settings with an entity tag, as the service answers them.
fn tagged(mut exposure: Value, etag: &str) -> Value {
    exposure["etag"] = json!(etag);
    exposure
}

#[test]
fn a_change_names_the_version_it_was_made_for() {
    let seen = tagged(exposure("hall", true, true, &json!([1])), "\"1\"");
    let mut form = page(&seen);
    form.tick(2, true);
    // The one that was read right before, not the one the page showed.
    let now = tagged(exposure("hall", true, true, &json!([1, 3])), "\"2\"");
    let request = save(&mut form, &now).unwrap();
    assert_eq!(request.if_match.as_deref(), Some("\"2\""));
    assert!(
        request
            .headers()
            .contains(&("If-Match", String::from("\"2\"")))
    );
    assert_eq!(body(&request), json!({"bridged": [1, 2, 3]}));

    // Changed once more before the request arrived: refused, said, and nothing is dropped.
    form.saved(Err(refused(412, "exposure_changed")));
    let (text, tone) = form.notice().unwrap();
    assert_eq!(*tone, Tone::Warning);
    assert!(text.contains("changed elsewhere"), "{text}");
    assert!(text.contains("Nothing was saved"), "{text}");
    // The page reads the settings again and shows them with the change still to be saved.
    let number = form.ask();
    let latest = tagged(exposure("attic", true, true, &json!([1])), "\"3\"");
    form.answered(number, Ok(read(&latest)));
    assert_eq!(form.current().unwrap().topic.as_deref(), Some("attic"));
    assert_eq!(
        [1, 2, 3].map(|part| form.is_ticked(part)),
        [true, true, false]
    );
    assert!(form.notice().is_some(), "it stays until the user goes on");
    let request = save(&mut form, &latest).unwrap();
    assert_eq!(request.if_match.as_deref(), Some("\"3\""));
    assert_eq!(body(&request), json!({"bridged": [1, 2]}));
}

#[test]
fn what_became_of_a_part_is_read_and_is_no_change_of_the_settings() {
    let with = |outcomes: [Value; 3]| {
        let mut answer = exposure("hall", true, true, &json!("all"));
        for (index, outcome) in outcomes.into_iter().enumerate() {
            answer["parts"][index]["outcome"] = outcome;
        }
        answer
    };
    let now = with([json!("bridged"), json!("no-room"), json!("unknown")]);
    let mut form = page(&now);
    let current = form.current().unwrap();
    let outcomes: Vec<_> = current.parts.iter().flatten().map(|p| p.outcome).collect();
    assert_eq!(
        outcomes,
        [Outcome::Bridged, Outcome::NoRoom, Outcome::Unknown].map(Some)
    );
    assert_eq!(current.without_room(), [2]);
    assert!(!form.is_changed());

    // A part that is not there is missed by nobody; one nothing is known about may be.
    form.choose(Choice::Nothing);
    assert_eq!(save(&mut form, &now), None);
    let asked: Vec<_> = form
        .asking()
        .unwrap()
        .parts
        .iter()
        .map(|part| part.endpoint)
        .collect();
    assert_eq!(asked, [Some(1), Some(3)]);
    // The outcome became known while the user was reading: the question is the same.
    let later = with([json!("bridged"), json!("no-room"), json!("bridged")]);
    assert!(save(&mut form, &later).is_some());

    // What a later service may say is not taken for bridged on, nor is a wrong type.
    let odd = page(&with([json!("on another node"), json!(7), json!(null)]));
    let parts = odd.current().unwrap().parts.clone().unwrap();
    assert_eq!(parts[0].outcome, Some(Outcome::Unknown));
    assert_eq!((parts[1].outcome, parts[2].outcome), (None, None));
}

#[test]
fn a_part_without_room_is_named_with_the_number_of_endpoints_only_when_the_service_says_it() {
    let said = |outcomes: [&str; 3], needed: Option<Value>| {
        let mut answer = exposure("hall", true, true, &json!("all"));
        for (index, outcome) in outcomes.into_iter().enumerate() {
            answer["parts"][index]["outcome"] = json!(outcome);
        }
        if let Some(needed) = needed {
            answer["max_endpoints_needed"] = needed;
        }
        words::without_room(&read(&answer))
    };
    let one = ["bridged", "no-room", "bridged"];
    assert_eq!(
        said(one, Some(json!(40))).unwrap(),
        "Endpoint 2 is switched on and not bridged on: this service has no room for more \
         devices. Set `node.max_endpoints` to at least 40 in the configuration and restart \
         the service."
    );
    assert_eq!(
        said(["no-room", "bridged", "no-room"], Some(json!(41))).unwrap(),
        "Endpoints 1, 3 are switched on and not bridged on: this service has no room for more \
         devices. Set `node.max_endpoints` to at least 41 in the configuration and restart \
         the service."
    );
    // An older service does not say it, and what is no number is not taken for one.
    for needed in [None, Some(json!(null)), Some(json!("40")), Some(json!(-1))] {
        assert_eq!(
            said(one, needed.clone()).unwrap(),
            "Endpoint 2 is switched on and not bridged on: this service has no room for more \
             devices. Raise `node.max_endpoints` in the configuration and restart the service.",
            "{needed:?}"
        );
    }
    assert_eq!(said(["bridged"; 3], None), None);
    assert_eq!(said(["bridged"; 3], Some(json!(40))), None);
}
