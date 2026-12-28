//! The rules of the `[thread.radio]` table beyond its schema, and the way the unit of the
//! border router agent reads it.

use matter_rs_thread_radio::RadioSettings;
use toml::Spanned;
use toml::de::DeTable;

use super::{Build, span_at, str_at, value_at};
use crate::diagnostic::Collector;
use crate::model::{ConfigFile, ThreadRadioSection};

fn settings(section: &ThreadRadioSection) -> RadioSettings {
    RadioSettings {
        device: section.device.clone(),
        baudrate: section.baudrate,
        flow_control: section.flow_control,
        interface: section.interface.clone(),
        backbone: section.backbone.clone(),
        forwarding: section.forwarding,
    }
}

/// Checks the `[thread.radio]` table.
///
/// The outer `None` means the table is not usable (everything is reported); the inner `None`
/// that the file has no such table, or that the radio or Thread is switched off.
pub(super) fn resolve_thread_radio(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    build: &Build,
    out: &mut Collector<'_>,
) -> Option<Option<RadioSettings>> {
    if value_at(document, &["thread", "radio"]).is_none() {
        return Some(None);
    }
    // Refused where the sections are checked.
    if !build.thread_radio {
        return None;
    }
    let file = file?;
    let thread = file.thread.as_ref()?;
    let section = thread.radio.as_ref()?;
    let radio = settings(section);
    if let Err(error) = radio.validate() {
        use matter_rs_thread_radio::SettingsError;
        let key = match error {
            SettingsError::Baudrate => "baudrate",
            SettingsError::Interface | SettingsError::SameInterface => "interface",
            SettingsError::Backbone => "backbone",
            _ => "device",
        };
        out.error(
            &span_at(document, &["thread", "radio", key]),
            format!("`[thread.radio]`: {error}"),
        );
        return None;
    }
    if thread.enabled && section.enabled && str_at(document, &["mode"]) != Some("controller") {
        out.warning(
            &span_at(document, &["thread", "radio"]),
            "the service does not use `[thread.radio]` in bridge mode: the radio is driven by \
             the controller (`mode = \"controller\"`). The unit of the border router agent \
             starts the agent with it all the same",
        );
    }
    Some((thread.enabled && section.enabled).then_some(radio))
}

/// The radio a configuration file names, for the command that starts the border router
/// agent. Only the `[thread]` section is read: the agent's unit has not the environment of
/// the service, so a secret the rest of the file takes from there is not looked at, and a
/// mistake elsewhere in the file does not keep the agent from starting.
///
/// `Ok(None)` when the file names no radio or switches it or Thread off.
///
/// # Errors
///
/// A sentence for the log of the unit: the file is no TOML, the section has not its form,
/// or a value is not what the agent may be given. It names keys, never a value.
pub fn thread_radio_from_text(text: &str) -> Result<Option<RadioSettings>, String> {
    #[derive(serde::Deserialize)]
    struct Only {
        #[serde(default)]
        thread: Option<crate::model::ThreadSection>,
    }
    let only: Only = toml::from_str(text).map_err(|error| {
        // The message of the parser, without the lines of the file it quotes.
        format!(
            "the configuration is not readable: {}",
            error.message().lines().next().unwrap_or_default()
        )
    })?;
    let Some(thread) = only.thread else {
        return Ok(None);
    };
    let Some(section) = thread.radio.as_ref() else {
        return Ok(None);
    };
    let radio = settings(section);
    radio
        .validate()
        .map_err(|error| format!("`[thread.radio]`: {error}"))?;
    Ok((thread.enabled && section.enabled).then_some(radio))
}
