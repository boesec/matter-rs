use serde_json::{Value, json};

use super::{Firmware, NodeUpdate, NodeUpdates};
use crate::api::{Failure, Response, parse};
use crate::controller::words;
use crate::text::Tone;

fn answer<T: serde::de::DeserializeOwned>(body: &Value) -> T {
    parse(&Response {
        status: 200,
        body: body.to_string(),
    })
    .expect("an answer of the API")
}

/// A node with an update from the ledger, changed by `more`.
fn node(more: Value) -> NodeUpdate {
    let mut body = json!({
        "node": 3, "label": "Hall lamp", "state": "subscribed",
        "vendor_id": 65521, "product_id": 32769, "updatable": true,
        "installed": {"version": 1, "version_string": "1.0"},
        "availability": "available",
        "found": {"version": 2, "version_string": "2.0", "source": "ledger",
                  "ledger": "mainnet", "file": null, "size": 1_234_567,
                  "release_notes": "https://example.org/notes"},
        "newer": null, "checked": {"time": 1_798_243_200, "error": null},
        "known_since": 1_798_243_200, "update": null, "last": null,
    });
    for (key, value) in more.as_object().expect("members") {
        body[key] = value.clone();
    }
    answer(&body)
}

fn availability(availability: &str) -> NodeUpdate {
    node(json!({"availability": availability, "found": null}))
}

fn refused(code: &str) -> Failure {
    parse::<NodeUpdate>(&Response {
        status: 409,
        body: json!({"error": code, "message": "version 2 is not the update found"}).to_string(),
    })
    .unwrap_err()
}

#[test]
fn no_information_never_looks_like_up_to_date() {
    let (current, good) = words::firmware(&availability("up-to-date"));
    assert_eq!((current.as_str(), good), ("up to date", Tone::Good));
    for other in [
        "no-information",
        "unknown",
        "not-supported",
        "newer-without-file",
        "a-word-of-a-later-service",
    ] {
        let node = availability(other);
        let (text, tone) = words::firmware(&node);
        assert_ne!(tone, Tone::Good, "{other}");
        assert!(!text.contains("up to date"), "{text}");
        let explained = words::firmware_explained(&node).unwrap_or_default();
        assert!(!explained.contains("up to date"), "{explained}");
    }
    assert_eq!(
        words::firmware(&availability("no-information")).0,
        "no information"
    );
    // A service that says nothing is not one that says "up to date" either.
    let nothing: NodeUpdate = answer(&json!({}));
    assert_eq!(
        words::firmware(&nothing),
        (String::from("unknown"), Tone::Neutral)
    );
    assert_eq!(words::version(nothing.installed.as_ref()), "unknown");

    let newer = node(json!({"availability": "newer-without-file", "found": null,
        "newer": {"version": 7, "reason": "the vendor entered no update file for it"}}));
    assert_eq!(
        words::firmware_explained(&newer).unwrap(),
        "Version 7 is newer and cannot be installed from here: The vendor entered no update \
         file for it."
    );
}

#[test]
fn what_was_found_is_said_with_its_version_source_and_size() {
    let node = node(json!({}));
    let found = node.found.as_ref().expect("found");
    assert_eq!(words::firmware(&node).0, "update to 2.0 (2)");
    assert_eq!(words::version(node.installed.as_ref()), "1.0 (1)");
    assert_eq!(words::update_source(found), "the ledger (ledger “mainnet”)");
    assert_eq!(words::size(found.size), "1.2 MB");
    for (bytes, text) in [
        (None, "unknown"),
        (Some(999), "999 bytes"),
        (Some(5_096), "5.0 kB"),
    ] {
        assert_eq!(words::size(bytes), text);
    }
    // Text of a vendor cannot reorder ours.
    let odd = self::node(
        json!({"found": {"version": 2, "version_string": "2\u{202e}0",
        "source": "folder", "file": "a\u{202e}b.ota", "size": 1}}),
    );
    let found = odd.found.expect("found");
    assert_eq!(words::version(Some(&found.version)), "2\\u{202e}0 (2)");
    assert_eq!(
        words::update_source(&found),
        "the folder of update files (file “a\\u{202e}b.ota”)"
    );
}

#[test]
fn the_progress_and_the_end_are_said_in_words() {
    let running = |more: Value| {
        let mut update = json!({"version": 2, "source": "ledger", "step": "transferring",
            "started": 1, "cancellable": true, "download": {"done": 5000, "size": 5000},
            "transfer": {"done": 2500, "size": 5000}, "waiting": null});
        for (key, value) in more.as_object().unwrap() {
            update[key] = value.clone();
        }
        node(json!({ "update": update }))
    };
    let sending = running(json!({}));
    assert_eq!(words::firmware(&sending).0, "updating to 2, 50 %");
    assert_eq!(
        words::update_progress(sending.running.as_ref().unwrap()),
        "Sending the file to the device: 2.5 kB of 5.0 kB (50 %)."
    );
    // A step without an amount has no percentage, and neither has an amount of nothing.
    let applying = running(json!({"step": "applying", "cancellable": false}));
    let update = applying.running.unwrap();
    assert_eq!(update.percent(), None);
    assert_eq!(update.cancellable, Some(false));
    let nothing = running(json!({"transfer": {"done": 0, "size": 0}}));
    assert_eq!(nothing.running.unwrap().percent(), None);
    let more = running(json!({"transfer": {"done": 9, "size": 3}}));
    assert_eq!(more.running.unwrap().percent(), Some(100));

    let ended = |end: &str, message: &str| {
        let node = node(
            json!({"last": {"version": 2, "ended": 1_798_243_200, "end": end,
                                        "message": message}}),
        );
        words::update_ended(&node.last.unwrap())
    };
    let (text, tone) = ended("updated", "the device runs version 2");
    assert!(
        text.contains("was installed") && tone == Tone::Good,
        "{text}"
    );
    let (text, tone) = ended("device-refused", "the device refused the update");
    assert!(text.contains("The device refused the update."), "{text}");
    assert_eq!(tone, Tone::Bad);
    // A failure without a message is named.
    assert!(ended("a-new-end", "").0.contains("A-new-end"));
}

#[test]
fn only_a_web_address_becomes_a_link() {
    for good in [
        "https://example.org/notes?a=1#b",
        "http://example.org",
        "HTTPS://example.org/",
    ] {
        assert_eq!(words::web_link(good), Some(good));
    }
    for bad in [
        "",
        "javascript:alert(1)",
        "JavaScript://example.org/%0aalert(1)",
        "data:text/html,<script>",
        "//example.org",
        "https://",
        "https:///path",
        "https://:80/",
        "https://user:word@example.org/",
        "https://example.org\\@evil.example/",
        "https://example.org/a b",
        "https://example.org/\u{202e}gpj",
        " https://example.org/",
        "ftp://example.org/",
        "é",
    ] {
        assert_eq!(words::web_link(bad), None, "{bad}");
    }
}

#[test]
fn an_installation_names_the_version_the_user_saw() {
    let mut page = Firmware::default();
    page.confirm();
    assert_eq!(page.confirming(), None, "nothing is known yet");
    let number = page.ask();
    page.answered(number, Ok(node(json!({}))));
    page.confirm();
    let facts = words::update_facts(3, page.confirming().expect("asked"));
    assert_eq!(
        facts.map(|(_, fact)| fact),
        ["“Hall lamp” (node 3)", "1.0 (1)", "2.0 (2)"].map(String::from)
    );

    // Another version is found while the user reads.
    let number = page.ask();
    page.answered(number, Ok(node(json!({"found": {"version": 3}}))));
    let request = page.confirmed(3).expect("a request");
    assert_eq!(
        (
            request.method.name(),
            request.path.as_str(),
            request.body.as_deref()
        ),
        (
            "POST",
            "/api/v1/controller/nodes/3/update",
            Some(r#"{"version":2}"#)
        )
    );
    assert!(page.confirming().is_none());
    assert!(page.confirmed(3).is_none(), "once");

    page.confirm();
    page.keep();
    assert!(page.confirmed(3).is_none());
    // A finding without a number cannot be named.
    let number = page.ask();
    page.answered(number, Ok(node(json!({"found": {"version": null}}))));
    page.confirm();
    assert!(page.confirmed(3).is_none());
}

#[test]
fn an_answer_from_before_an_action_is_dropped_and_a_refusal_changes_nothing() {
    let mut page = Firmware::default();
    let number = page.ask();
    page.answered(number, Ok(node(json!({}))));
    assert!(!page.is_following());
    let early = page.ask();
    let begun = node(json!({"update": {"version": 2, "step": "downloading"}}));
    page.acted(Ok(begun), Some(words::UPDATE_BEGUN));
    page.answered(early, Ok(node(json!({}))));
    assert!(page.is_following());
    assert_eq!(page.notice().unwrap().1, Tone::Good);

    page.asking();
    assert_eq!(page.notice(), None);
    page.acted(Err(refused("update_not_found")), None);
    let (text, tone) = page.notice().unwrap();
    assert_eq!(
        text,
        "Version 2 is not the update found. Nothing was installed. Look at what is found now."
    );
    assert_eq!(*tone, Tone::Bad);
    assert!(page.is_following(), "what is shown stays");
    for code in ["update_not_cancellable", "no_update", "update_in_progress"] {
        assert!(words::failure(&refused(code)).ends_with('.'), "{code}");
    }
}

#[test]
fn the_list_finds_a_node_by_its_number() {
    let all: NodeUpdates = answer(&json!({
        "nodes": [{"node": 3, "availability": "no-information"}, 7, {"node": 4}],
        "in_progress": null, "ledger": {"check": false}, "folder": null,
    }));
    assert_eq!(all.nodes.len(), 2);
    assert_eq!(
        all.of(3).unwrap().availability.as_deref(),
        Some("no-information")
    );
    assert!(all.of(5).is_none());
    assert!(all.is_nowhere());
    for somewhere in [
        json!({"ledger": {"check": true}, "folder": null}),
        json!({"ledger": {"check": false}, "folder": {"path": "/srv/updates"}}),
        json!({}),
    ] {
        assert!(
            !answer::<NodeUpdates>(&somewhere).is_nowhere(),
            "{somewhere}"
        );
    }
}
