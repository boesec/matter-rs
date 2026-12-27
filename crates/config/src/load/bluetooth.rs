//! The rules of the `[bluetooth]` section beyond its schema.

use toml::Spanned;
use toml::de::DeTable;

use super::{span_at, str_at, value_at};
use crate::diagnostic::Collector;
use crate::model::ConfigFile;

/// Bluetooth as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothConfig {
    /// Whether Bluetooth is used.
    pub enabled: bool,
    /// The adapter to use, by the name the system gives it; the first one the Bluetooth
    /// service has when none is named.
    pub adapter: Option<String>,
}

/// Checks the `[bluetooth]` section.
///
/// The outer `None` means the section is not usable (everything is reported); the inner `None`
/// that the file has no such section.
pub(super) fn resolve_bluetooth(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    out: &mut Collector<'_>,
) -> Option<Option<BluetoothConfig>> {
    if value_at(document, &["bluetooth"]).is_none() {
        return Some(None);
    }
    // Read from the document, so that the name is checked even when another part of the file
    // is not valid. A value of the wrong type is left to the structure check.
    let mut usable = true;
    if let Some(adapter) = str_at(document, &["bluetooth", "adapter"])
        && !adapter.is_empty()
        && !adapter
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "adapter"]),
            "`bluetooth.adapter` must be the name of a Bluetooth adapter as the system gives \
             it, such as `\"hci0\"`: letters, digits, `_` and `-`",
        );
    }
    let file = file?;
    let section = file.bluetooth.as_ref()?;
    if section.enabled && str_at(document, &["mode"]) != Some("controller") {
        out.warning(
            &span_at(document, &["bluetooth"]),
            "the `[bluetooth]` section has no effect in bridge mode: Bluetooth is used by the \
             controller (`mode = \"controller\"`)",
        );
    }
    if !usable {
        return None;
    }
    Some(Some(BluetoothConfig {
        enabled: section.enabled,
        adapter: section.adapter.clone(),
    }))
}
