//! What Home Assistant makes of the discovery messages: their templates are rendered with
//! the payloads the instance publishes. Every state an update can be in for the firmware
//! entity, and the empty message that deletes an item for every entity.
//!
//! What is read and not there is an error here. Home Assistant renders a missing member as
//! nothing and logs a warning (`Template variable warning: 'dict object' has no attribute
//! ...`), and an error when there is no `value_json` at all, so a template can look right and
//! fill the log of whoever uses it. What the firmware entity has to be given is read from its
//! schema
//! (<https://github.com/home-assistant/core/blob/2026.12.3/homeassistant/components/mqtt/update.py>).

#![cfg(feature = "role-controller")]

mod support;

use std::path::Path;

use matter_rs_adapter_api::controlled::{
    ControlledState, FirmwareUpdate, FirmwareVersion, UpdateAvailability,
};
use matter_rs_adapter_mqtt::{discovery, nodes};
use matter_rs_bridge::DeviceKind;
use minijinja::{Environment, UndefinedBehavior, value::Serde};
use serde_json::{Value as Json, json};

use support::controlled::{Readings, device, ended, firmware, found, running, values};

/// Renders `template` the way Home Assistant does for a message with this payload. There is
/// a `value_json` only when the payload is JSON, which an empty one is not.
fn render(template: &str, payload: &str) -> String {
    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    environment.add_filter("to_json", |value: minijinja::Value| {
        serde_json::to_string(&value).expect("a value of JSON")
    });
    // `int` with the value for what is no number, which the filter built in does not have.
    environment.add_filter("int", |value: minijinja::Value, default: Option<i64>| {
        let text = value.to_string();
        let whole = text.split('.').next().unwrap_or_default();
        whole.parse::<i64>().ok().or(default).unwrap_or_default()
    });
    let value_json = serde_json::from_str::<Json>(payload)
        .map_or(minijinja::Value::UNDEFINED, |json| Serde(json).into());
    environment
        .render_str(
            template,
            minijinja::context! { value => payload, value_json },
        )
        .unwrap_or_else(|error| panic!("{error:#} for {payload:?}"))
}

/// The templates in a discovery message that read a status topic, with their keys.
fn status_templates(json: &Json, found: &mut Vec<(String, String)>) {
    match json {
        Json::Object(members) => {
            for (key, member) in members {
                match member {
                    // The others make what Home Assistant sends.
                    Json::String(template)
                        if key.ends_with("template")
                            && !key.contains("command")
                            && !key.starts_with("set_") =>
                    {
                        found.push((key.clone(), template.clone()));
                    }
                    _ => status_templates(member, found),
                }
            }
        }
        Json::Array(items) => {
            for item in items {
                status_templates(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn a_deleted_item_is_no_error_for_any_entity() {
    let messages = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/discovery");
    let mut rendered = 0;
    for entry in std::fs::read_dir(&messages).expect("the golden files") {
        let path = entry.expect("a golden file").path();
        let text = std::fs::read_to_string(&path).expect("a golden file");
        let message: Json = serde_json::from_str(&text).expect("a discovery message");
        let mut templates = Vec::new();
        status_templates(&message, &mut templates);
        assert!(!templates.is_empty(), "{}", path.display());
        for (key, template) in templates {
            // Not known, not available, or nothing at all: never a value.
            let shown = render(&template, "");
            assert!(
                ["None", "none", "offline", ""].contains(&&*shown),
                "{}: {key} makes {shown:?} of a deleted item: {template}",
                path.display()
            );
            rendered += 1;
        }
    }
    assert!(rendered > 50, "only {rendered} templates were looked at");
}

#[test]
fn a_level_or_position_that_is_not_known_is_nothing_and_not_a_word() {
    // Home Assistant makes a number of whatever these templates give it, except of nothing:
    // <https://github.com/home-assistant/core/blob/2026.12.3/homeassistant/components/mqtt/light/schema_basic.py>,
    // <https://github.com/home-assistant/core/blob/2026.12.3/homeassistant/components/mqtt/cover.py>.
    let template = |kind: DeviceKind, key: &str, json_payloads: bool| {
        let instance = discovery::Instance {
            name: "matter",
            json_payloads,
            version: "1.0.0",
        };
        let device = device(7, "Hall", "hall", &[kind]);
        let document = discovery::document(instance, &device, None).expect("announced");
        document["components"]
            .as_object()
            .and_then(|components| components.values().next())
            .and_then(|entity| entity[key].as_str())
            .unwrap_or_else(|| panic!("{kind:?} has no {key}"))
            .to_owned()
    };
    for (kind, key, value, shown) in [
        (
            DeviceKind::ColorTemperatureLight,
            "brightness_value_template",
            120,
            "120",
        ),
        (
            DeviceKind::ColorTemperatureLight,
            "color_temp_value_template",
            300,
            "300",
        ),
        (DeviceKind::WindowCovering, "position_template", 2500, "75"),
        (DeviceKind::WindowCovering, "tilt_status_template", 0, "100"),
    ] {
        let json = template(kind, key, true);
        assert_eq!(render(&json, r#"{"val":null,"ts":1,"lc":1}"#), "", "{key}");
        assert_eq!(render(&json, &json!({ "val": value }).to_string()), shown);
        let plain = template(kind, key, false);
        assert_eq!(render(&plain, "null"), "", "{key}");
        assert_eq!(render(&plain, &value.to_string()), shown);
    }
}

/// Whether the entity is available, and the state it is given, for a node with this
/// firmware, as an instance with these payloads publishes it.
fn shown(update: &FirmwareUpdate, json_payloads: bool) -> (bool, Json) {
    let instance = discovery::Instance {
        name: "matter",
        json_payloads,
        version: "1.0.0",
    };
    let device = device(7, "Hall", "hall", &[DeviceKind::OnOffLight]);
    let document = discovery::document(instance, &device, Some(update)).expect("announced");
    let entity = &document["components"]["update"];
    let published = nodes::status_of(&ControlledState {
        device: device.into(),
        reachable: true,
        values: values(&[]),
        readings: Readings::new(),
        update: Some(update.clone().into()),
    });
    let (_, item) = published
        .into_iter()
        .find(|(topic, _)| topic == "nodes/hall/update")
        .expect("the firmware is published");
    let payload = if json_payloads {
        json!({ "val": item, "ts": 1, "lc": 1 }).to_string()
    } else {
        item.to_string()
    };
    let template = |of: &Json| {
        of["value_template"]
            .as_str()
            .expect("a template")
            .to_owned()
    };
    let available = match &*render(&template(&entity["availability"][1]), &payload) {
        "online" => true,
        "offline" => false,
        other => panic!("{other} is no availability"),
    };
    let state = render(&template(entity), &payload);
    (
        available,
        serde_json::from_str(&state).unwrap_or_else(|error| panic!("{error}: {state}")),
    )
}

#[test]
fn every_state_of_an_update_is_rendered_from_members_that_are_there() {
    let availabilities = [
        // The state, whether the entity is available, and the latest version it is given.
        (UpdateAvailability::Unknown, false, None),
        (UpdateAvailability::NoInformation, false, None),
        (UpdateAvailability::UpToDate, true, Some("1.0 (1)")),
        (
            // Only the number of a version that cannot be installed is known.
            UpdateAvailability::NewerWithoutFile {
                version: 7,
                reason: "the vendor entered no update file for it".into(),
            },
            true,
            Some("7"),
        ),
        (
            UpdateAvailability::Available(found(2)),
            true,
            Some("2.0 (2)"),
        ),
        (
            UpdateAvailability::Available({
                let mut found = found(2);
                found.version.text = None;
                found
            }),
            true,
            Some("2"),
        ),
    ];
    for json_payloads in [true, false] {
        for (availability, available, latest) in &availabilities {
            let mut update = firmware(1);
            update.availability = availability.clone();
            let mut state = json!({
                "installed_version": "1.0 (1)", "in_progress": false, "update_percentage": null,
                "release_summary": "",
            });
            if let Some(latest) = latest {
                state["latest_version"] = json!(latest);
            }
            assert_eq!(
                shown(&update, json_payloads),
                (*available, state.clone()),
                "{availability:?}"
            );

            // An update that succeeded leaves no text.
            update.last = Some(ended(2, "updated"));
            assert_eq!(shown(&update, json_payloads), (*available, state));

            // While version 3 is installed the entity is there and names that version, with
            // its number only when what was found is another one.
            for percent in [None, Some(0), Some(41), Some(100)] {
                update.running = Some(running(3, "transferring", percent));
                assert_eq!(
                    shown(&update, json_payloads),
                    (
                        true,
                        json!({
                            "installed_version": "1.0 (1)", "latest_version": "3",
                            "in_progress": true, "update_percentage": percent,
                            "release_summary": "",
                        })
                    ),
                    "{availability:?}"
                );
            }
        }
    }

    // The version that is installed is the one that was found.
    let mut update = firmware(1);
    update.availability = UpdateAvailability::Available(found(3));
    update.running = Some(running(3, "applying", None));
    assert_eq!(shown(&update, true).1["latest_version"], "3.0 (3)");
}

#[test]
fn a_device_that_does_not_say_what_it_runs_has_no_installed_version() {
    let mut update = FirmwareUpdate::default();
    let nothing = json!({
        "in_progress": false, "update_percentage": null, "release_summary": "",
    });
    assert_eq!(shown(&update, true), (false, nothing));
    // Its version without the text the vendor gave it.
    update.installed = Some(FirmwareVersion {
        number: 6600,
        text: None,
    });
    update.availability = UpdateAvailability::UpToDate;
    let (available, state) = shown(&update, true);
    assert!(available);
    assert_eq!(state["installed_version"], "6600");
    assert_eq!(state["latest_version"], "6600");
}

/// A node that runs version 1 and for which the update to `failed` just ended with `message`,
/// with `availability` as what there is for it now.
fn after_failure(failed: u32, message: &str, availability: UpdateAvailability) -> FirmwareUpdate {
    let mut update = firmware(1);
    update.availability = availability;
    let mut last = ended(failed, "transfer-broken");
    last.message = message.into();
    update.last = Some(last);
    update
}

/// The release summary Home Assistant is given for this firmware.
fn summary(update: &FirmwareUpdate, json_payloads: bool) -> String {
    shown(update, json_payloads).1["release_summary"]
        .as_str()
        .expect("always a text, so that an older one is cleared")
        .to_owned()
}

#[test]
fn a_failed_update_is_told_in_the_release_summary() {
    let available = |number| UpdateAvailability::Available(found(number));
    let told = "The update to version 3 did not succeed: the transfer broke off";
    for json_payloads in [true, false] {
        for availability in [
            available(3),
            // Another one that is not newer than what failed.
            available(2),
            UpdateAvailability::NewerWithoutFile {
                version: 3,
                reason: "no file".into(),
            },
            UpdateAvailability::Unknown,
            UpdateAvailability::NoInformation,
        ] {
            let update = after_failure(3, "the transfer broke off", availability);
            assert_eq!(summary(&update, json_payloads), told);
        }
        // The device did not say what it runs: the failure still stands.
        let mut update = after_failure(3, "the transfer broke off", available(3));
        update.installed = None;
        assert_eq!(summary(&update, json_payloads), told);
    }
}

#[test]
fn the_text_of_a_failure_goes_when_it_no_longer_says_anything() {
    let available = |number| UpdateAvailability::Available(found(number));
    let failed = after_failure(3, "the transfer broke off", available(3));
    assert_ne!(summary(&failed, true), "");

    // A new attempt.
    let mut update = failed.clone();
    update.running = Some(running(3, "transferring", None));
    assert_eq!(summary(&update, true), "");
    // It succeeded.
    let mut update = failed.clone();
    update.last = Some(ended(3, "updated"));
    assert_eq!(summary(&update, true), "");
    // The device has that version, or a newer one, by whatever way.
    for installed in [3, 4] {
        let mut update = failed.clone();
        update.installed = firmware(installed).installed;
        assert_eq!(summary(&update, true), "");
    }
    let mut update = failed.clone();
    update.availability = UpdateAvailability::UpToDate;
    assert_eq!(summary(&update, true), "");
    // A newer version is offered instead, with or without a file.
    for availability in [
        available(4),
        UpdateAvailability::NewerWithoutFile {
            version: 4,
            reason: "no file".into(),
        },
    ] {
        let mut update = failed.clone();
        update.availability = availability;
        assert_eq!(summary(&update, true), "");
    }
}

#[test]
fn a_long_reason_is_cut_at_a_character_boundary() {
    let availability = UpdateAvailability::Available(found(3));
    // Characters of two and four bytes.
    let update = after_failure(3, &"ä😀".repeat(400), availability.clone());
    let text = summary(&update, true);
    assert_eq!(text.chars().count(), 255);
    assert!(text.ends_with('…'), "{text}");

    let prefix = "The update to version 3 did not succeed: ".chars().count();
    let exact = "x".repeat(255 - prefix);
    let update = after_failure(3, &exact, availability);
    assert!(summary(&update, true).ends_with("xx"));
}

#[test]
fn a_reason_names_no_address_or_path_and_is_one_line() {
    let reason = "error for url (https://user:pw@files.example.org/a.ota): tcp 192.0.2.7:443, \
                  [2001:db8::1]:5540 fe80::1%eth0 2001:db8::2: host.example.org:8443 \
                  /var/lib/x/y.ota C:\\fw\\y.ota\n\tdone\u{1b}[31m \u{202e}now at 3 bytes: 12:30";
    let update = after_failure(3, reason, UpdateAvailability::Available(found(3)));
    assert_eq!(
        summary(&update, true),
        "The update to version 3 did not succeed: error for url [removed]: tcp [removed] \
         [removed] [removed] [removed]: [removed] [removed] [removed] done [31m now at 3 bytes: \
         12:30"
    );
}
