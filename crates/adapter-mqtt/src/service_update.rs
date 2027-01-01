//! The updates of the service itself on the broker: the pure part.
//!
//! | Topic | Retained | Payload |
//! |---|---|---|
//! | `<name>/status/update` | yes | whether the service takes updates, what runs, what is offered, what is in progress, how the last one ended ([`json_of`]) |
//! | `<name>/set/update` | – | the number of the version to install, plain or `{"val": ...}` ([`version_of`]); only where the configuration allows it (`self_update.mqtt_start`) |
//!
//! The members that mean the same as in the `update` item of a node (`nodes`) have
//! the same names. What differs: there is no `availability` and no `newer`. A provider only
//! ever says "here is something for you" or "nothing for you", and the second is no statement
//! that the version that runs is the newest one.
//!
//! # Home Assistant
//!
//! [`document`] is the discovery message of the instance's own device, with one `update`
//! entity. It follows the entity of a node's firmware (see `discovery`):
//!
//! - The button names the version that is offered, and there is none without an offer or
//!   where updates are not started over MQTT.
//! - The entity is available while there is something to say about a newer version: one is
//!   offered, one is being installed, or one was not installed. Otherwise it is unavailable,
//!   because Home Assistant has only "up to date" for it, which nobody said.
//! - A failure is the `release_summary`.

use matter_rs_adapter_api::{ServiceUpdate, SoftwareVersion};
use serde_json::{Value as Json, json};

use crate::instance::service_discovery_id;
pub use crate::update_text::version_of;
use crate::update_text::{FAILURE_MAX, plain_text};

/// The topic of the status below the instance name.
pub const STATUS_TOPIC_SUFFIX: &str = "status/update";

/// The topic that takes the version to install, below the instance name.
pub const SET_TOPIC_SUFFIX: &str = "set/update";

/// Why the last update did not succeed, in words, for as long as that is what there is to
/// say: not while another one runs, not once that version or a newer one runs, and not when a
/// newer one is offered.
fn failure_of(update: &ServiceUpdate) -> Option<String> {
    let last = update.last.as_ref().filter(|last| last.end != "updated")?;
    let version = last.version.as_ref()?;
    if update.running.is_some()
        || update.installed.number >= version.number
        || update
            .offered
            .as_ref()
            .is_some_and(|offered| offered.number > version.number)
    {
        return None;
    }
    let name = version
        .text
        .clone()
        .unwrap_or_else(|| version.number.to_string());
    let why = last.reason.as_ref().unwrap_or(&last.end);
    Some(plain_text(
        &format!("The update to version {name} did not succeed: {why}"),
        FAILURE_MAX,
    ))
}

/// The value of the `update` item. Every member is always there; what is not known, or does
/// not apply, is null. Times are milliseconds since the Unix epoch, as `ts` and `lc` around
/// them.
#[must_use]
pub fn json_of(update: &ServiceUpdate) -> Json {
    let version = |version: &SoftwareVersion| json!({ "version": version.number, "version_string": version.text });
    json!({
        "enabled": update.off.is_none(),
        "reason": update.off,
        "confirm": update.confirm,
        "installed": version(&update.installed),
        "found": update.offered.as_ref().map(version),
        "failure": failure_of(update),
        "in_progress": update.running.as_ref().map(|running| json!({
            "version": running.version.number,
            "version_string": running.version.text,
            "step": running.step,
            "percent": running.percent,
        })),
        "last": update.last.as_ref().map(|last| json!({
            "version": last.version.as_ref().map(|version| version.number),
            "version_string": last.version.as_ref().and_then(|version| version.text.as_ref()),
            "ended": last.ended.saturating_mul(1000),
            "end": last.end,
            "reason": last.reason,
        })),
    })
}

/// The topic of the discovery message of the instance's own device.
#[must_use]
pub fn config_topic(prefix: &str, instance: &str) -> String {
    format!("{prefix}/device/{}/config", service_discovery_id(instance))
}

/// The discovery message of the instance's own device. `instance` is the instance name,
/// `json_payloads` the form of its status items, `start_allowed` whether an installation can
/// be started over MQTT.
#[must_use]
pub fn document(
    instance: &str,
    json_payloads: bool,
    start_allowed: bool,
    update: &ServiceUpdate,
) -> Json {
    let id = service_discovery_id(instance);
    let topic = format!("{instance}/{STATUS_TOPIC_SUFFIX}");
    // Null for the empty message that deletes the item, too: there is no `value_json` then.
    let value = if json_payloads {
        "(value_json.val if value_json is defined else none)"
    } else {
        "(value_json if value_json is defined else none)"
    };
    // Written like the template of a node's firmware: a member that is not known is left
    // out, because Home Assistant refuses a null there, and an empty summary clears the one
    // before.
    let state = [
        "{% macro name(v) %}{{ v.version_string ~ ' (' ~ v.version ~ ')' \
         if v.version_string else v.version }}{% endmacro %}",
        &format!("{{% set u = {value} %}}"),
        "{% if u %}{% set r = u.in_progress %}",
        "{% set n = r or u.found or (u.last if u.failure else none) %}",
        "{% set s = {'in_progress': r is not none, \
         'update_percentage': r.percent if r else none, \
         'release_summary': u.failure if u.failure else '', \
         'installed_version': name(u.installed)} %}",
        "{% if n %}{% set s = dict(s, latest_version=name(n)) %}{% endif %}",
        "{{ s | to_json }}{% endif %}",
    ]
    .concat();
    let connected = json!({
        "topic": format!("{instance}/connected"),
        "value_template": "{{ 'online' if value | int(0) > 0 else 'offline' }}",
    });
    let mut entity = json!({
        "platform": "update",
        "name": "Update",
        "device_class": "firmware",
        "entity_category": "config",
        "state_topic": topic,
        "value_template": state,
        "availability": [
            connected,
            {
                "topic": topic,
                "value_template": format!(
                    "{{% set u = {value} %}}{{{{ 'online' if u and (u.in_progress or u.found or \
                     u.failure) else 'offline' }}}}"
                ),
            },
        ],
        "availability_mode": "all",
        "unique_id": format!("{id}_update"),
    });
    if let Some(offered) = update.offered.as_ref().filter(|_| start_allowed) {
        entity["command_topic"] = json!(format!("{instance}/{SET_TOPIC_SUFFIX}"));
        entity["payload_install"] = json!(offered.number.to_string());
    }
    let running = &update.installed;
    json!({
        "device": {
            "identifiers": [id],
            "name": format!("matter-rs ({instance})"),
            "sw_version": running.text.clone().unwrap_or_else(|| running.number.to_string()),
        },
        "origin": {
            "name": "matter-rs",
            "sw_version": env!("CARGO_PKG_VERSION"),
            "support_url": "https://github.com/boesec/matter-rs",
        },
        "components": { "update": entity },
    })
}
