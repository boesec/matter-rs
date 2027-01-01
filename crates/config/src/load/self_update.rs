//! The rules of the `[self_update]` section beyond its schema.

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{Build, bool_at, span_at, str_at};
use crate::diagnostic::Collector;
use crate::model::{ConfigFile, DEFAULT_SELF_UPDATE_IMAGE_SIZE, UpdateConfirmation};

const MEGABYTE: u64 = 1_000_000;

/// Updates of matter-rs itself, as configured. Without the section everything is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfUpdateConfig {
    /// Whether the node takes updates of matter-rs. Never `true` in a build without the
    /// Cargo feature `self-update`, which refuses it.
    pub enabled: bool,
    /// Whose confirmation an installation needs.
    pub confirm: UpdateConfirmation,
    /// Whether the installation of an update that is offered may be started over MQTT.
    pub mqtt_start: bool,
    /// Whether the default providers are asked once a day.
    pub check: bool,
    /// The largest image that is downloaded, in bytes.
    pub max_image_size: u64,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            confirm: UpdateConfirmation::default(),
            mqtt_start: false,
            check: true,
            max_image_size: u64::from(DEFAULT_SELF_UPDATE_IMAGE_SIZE) * MEGABYTE,
        }
    }
}

/// Why `mqtt_start = true` starts nothing in this file, if that is so.
fn idle_mqtt_start(document: &Spanned<DeTable<'_>>) -> Option<&'static str> {
    if bool_at(document, &["self_update", "enabled"], false) != Some(true) {
        return Some("the service takes no updates of itself (`self_update.enabled`)");
    }
    let confirm = str_at(document, &["self_update", "confirm"]);
    if confirm.is_none_or(|confirm| confirm == UpdateConfirmation::Administrator.name()) {
        return Some(
            "with `self_update.confirm = \"administrator\"` an update is confirmed where it is \
             offered, in the ecosystem, and no offer waits here to be installed. Set it to \
             \"local\" to confirm updates at this service",
        );
    }
    let on_a_broker = match document.get_ref().get("adapters").map(Spanned::get_ref) {
        Some(DeValue::Table(adapters)) => adapters.values().any(|adapter| {
            let DeValue::Table(adapter) = adapter.get_ref() else {
                return false;
            };
            adapter.get("kind").and_then(|kind| kind.get_ref().as_str()) == Some("mqtt")
        }),
        _ => false,
    };
    (!on_a_broker).then_some("no adapter of the kind `mqtt` is configured")
}

/// Checks the `[self_update]` section. What it refuses is reported; the answer is what the
/// section says, or the defaults without one.
pub(super) fn resolve_self_update(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    build: &Build,
    out: &mut Collector<'_>,
) -> SelfUpdateConfig {
    // Read from the document, so that it is said even when another part of the file is
    // not valid.
    if bool_at(document, &["self_update", "enabled"], false) == Some(true) && !build.self_update {
        out.error(
            &span_at(document, &["self_update", "enabled"]),
            "`self_update.enabled = true` needs the Cargo feature `self-update`, which is not \
             compiled into this build: this build cannot take updates of itself",
        );
    }
    if bool_at(document, &["self_update", "mqtt_start"], false) == Some(true)
        && let Some(why) = idle_mqtt_start(document)
    {
        out.warning(
            &span_at(document, &["self_update", "mqtt_start"]),
            format!("`self_update.mqtt_start` has no effect: {why}"),
        );
    }
    file.and_then(|file| file.self_update.as_ref()).map_or_else(
        SelfUpdateConfig::default,
        |section| SelfUpdateConfig {
            enabled: section.enabled,
            confirm: section.confirm,
            mqtt_start: section.mqtt_start,
            check: section.check,
            max_image_size: u64::from(section.max_image_size) * MEGABYTE,
        },
    )
}
