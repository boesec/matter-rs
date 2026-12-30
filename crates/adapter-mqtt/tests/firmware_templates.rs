//! What Home Assistant makes of the `update` item of a node: the templates of the firmware
//! entity are rendered with the payload the instance publishes, for every state an update
//! can be in.
//!
//! A member that is read and not there is an error here. Home Assistant renders it as
//! nothing and logs a warning (`Template variable warning: 'dict object' has no attribute
//! ...`), so a template can look right and fill the log of whoever uses it. What the entity
//! has to be given is read from its schema
//! (<https://github.com/home-assistant/core/blob/2026.12.3/homeassistant/components/mqtt/update.py>).

#![cfg(feature = "role-controller")]

mod support;

use matter_rs_adapter_api::controlled::{
    ControlledState, FirmwareUpdate, FirmwareVersion, UpdateAvailability,
};
use matter_rs_adapter_mqtt::{discovery, nodes};
use matter_rs_bridge::DeviceKind;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Value as Json, json};

use support::controlled::{Readings, device, ended, firmware, found, running, values};

/// Renders `template` the way Home Assistant does for a message with this payload.
fn render(template: &str, payload: &str) -> String {
    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    environment.add_filter("to_json", |value: minijinja::Value| {
        serde_json::to_string(&value).expect("a value of JSON")
    });
    let value_json: Json = serde_json::from_str(payload).expect("the item is JSON");
    environment
        .render_str(
            template,
            minijinja::context! {
                value => payload,
                value_json => minijinja::value::Serde(&value_json),
            },
        )
        .unwrap_or_else(|error| panic!("{error:#} for {payload}"))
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
            });
            if let Some(latest) = latest {
                state["latest_version"] = json!(latest);
            }
            assert_eq!(
                shown(&update, json_payloads),
                (*available, state.clone()),
                "{availability:?}"
            );

            // How the last update ended changes nothing: the entity has no place for it.
            update.last = Some(ended(2, "image-refused"));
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
    let nothing = json!({ "in_progress": false, "update_percentage": null });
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
