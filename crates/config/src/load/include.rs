//! The devices file a configuration names with `devices_file`: a second TOML file that holds
//! `[devices.<id>]` tables and nothing else.
//!
//! Its tables follow the rules of the main file's and are checked with them; the diagnostics
//! name the devices file and the position in it. An id that both files define is an error
//! reported in both, each naming both positions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{ConfigSource, value_at};
use crate::diagnostic::{Collector, Location};
use crate::environment::Environment;
use crate::model::DeviceSection;

/// The devices file as read: where it is, how diagnostics name it, and its text.
pub(super) struct DevicesFile {
    /// The path, with a relative `devices_file` resolved against the main file's directory.
    pub(super) path: PathBuf,
    /// The name used in diagnostics: the path as it displays.
    pub(super) name: String,
    /// The content.
    pub(super) text: String,
}

/// The devices file as written: `[devices.<id>]` tables only.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DevicesFileModel {
    /// The devices by id.
    #[serde(default)]
    pub(super) devices: BTreeMap<String, DeviceSection>,
}

/// The path `devices_file` names, relative to the main file's directory; `None` when the key is
/// absent or not a usable string (which the structure check reports).
pub(super) fn devices_file_path(
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
) -> Option<PathBuf> {
    let DeValue::String(path) = value_at(document, &["devices_file"])?.get_ref() else {
        return None;
    };
    if path.is_empty() {
        return None;
    }
    let path = PathBuf::from(path.as_ref());
    Some(match source.directory {
        Some(directory) if path.is_relative() => directory.join(path),
        _ => path,
    })
}

/// Reads the file `devices_file` names. An empty path and a file that cannot be read are errors
/// at the key.
pub(super) fn read_devices_file(
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<DevicesFile> {
    let value = value_at(document, &["devices_file"])?;
    let DeValue::String(written) = value.get_ref() else {
        // Reported by the structure check.
        return None;
    };
    if written.is_empty() {
        out.error(&value.span(), "`devices_file` must not be empty");
        return None;
    }
    let path = devices_file_path(document, source)?;
    match environment.read_devices_file(&path) {
        Ok(text) => Some(DevicesFile {
            name: path.display().to_string(),
            path,
            text,
        }),
        Err(error) => {
            out.error(
                &value.span(),
                format!("cannot read the devices file `{}`: {error}", path.display()),
            );
            None
        }
    }
}

/// The structure of a devices file: `[devices.<id>]` tables and nothing else. The device tables
/// themselves are checked by the caller with the rules of the main file.
pub(super) fn check_top_level(document: &Spanned<DeTable<'_>>, out: &mut Collector<'_>) {
    for key in document.get_ref().keys() {
        if key.get_ref() != "devices" {
            out.error(
                &key.span(),
                format!(
                    "unknown key `{}`; a devices file holds `[devices.<id>]` tables only",
                    key.get_ref()
                ),
            );
        }
    }
}

/// Reports every device id that both files define, in both files, each message naming both
/// positions. Returns whether there was one.
pub(super) fn check_duplicate_ids(
    main: &Spanned<DeTable<'_>>,
    main_source: &ConfigSource<'_>,
    main_out: &mut Collector<'_>,
    included: &Spanned<DeTable<'_>>,
    included_file: &DevicesFile,
    included_out: &mut Collector<'_>,
) -> bool {
    let devices_of = |document: &Spanned<DeTable<'_>>| -> Vec<(String, core::ops::Range<usize>)> {
        match value_at(document, &["devices"]).map(Spanned::get_ref) {
            Some(DeValue::Table(devices)) => devices
                .keys()
                .map(|key| (key.get_ref().to_string(), key.span()))
                .collect(),
            _ => Vec::new(),
        }
    };
    let in_main = devices_of(main);
    let mut found = false;
    for (id, included_span) in devices_of(included) {
        let Some((_, main_span)) = in_main.iter().find(|(main_id, _)| *main_id == id) else {
            continue;
        };
        found = true;
        let message = format!(
            "device `{id}` is defined twice: at `{}:{}` and at `{}:{}`; remove one of the two \
             tables",
            main_source.name,
            Location::from_offset(main_source.text, main_span.start),
            included_file.name,
            Location::from_offset(&included_file.text, included_span.start),
        );
        main_out.error(main_span, message.clone());
        included_out.error(&included_span, message);
    }
    found
}

/// A devices file while it is checked: its own diagnostics, its document when the syntax is
/// valid, and its tables when the structure is valid too.
pub(super) struct Included<'f> {
    pub(super) out: Collector<'f>,
    document: Option<Spanned<DeTable<'f>>>,
    model: Option<DevicesFileModel>,
}

impl<'f> Included<'f> {
    /// Parses the devices file and checks its structure: the syntax, the top-level keys, every
    /// device table against the schema and against the adapters of the main file, and the ids
    /// against those of the main file.
    pub(super) fn check(
        file: &'f DevicesFile,
        main: &Spanned<DeTable<'_>>,
        main_source: &ConfigSource<'_>,
        schema: &serde_json::Value,
        mapping_schemas: &mut crate::adapters::MappingSchemas,
        main_out: &mut Collector<'_>,
    ) -> Self {
        let mut out = Collector::new(&file.name, &file.text);
        let (document, syntax_errors) = DeTable::parse_recoverable(&file.text);
        if !syntax_errors.is_empty() {
            for error in syntax_errors {
                let span = error.span().unwrap_or(0..0);
                out.error(&span, error.message().trim_end().to_owned());
            }
            return Self {
                out,
                document: None,
                model: None,
            };
        }

        check_top_level(&document, &mut out);
        if let Some(devices) = value_at(&document, &["devices"]) {
            let validator = crate::validate::Validator::new(schema);
            super::devices::check_devices(
                &validator,
                schema,
                main,
                devices,
                mapping_schemas,
                &mut out,
            );
        }
        check_duplicate_ids(main, main_source, main_out, &document, file, &mut out);

        let model = if out.error_count() == 0 {
            match toml::from_str(&file.text) {
                Ok(model) => Some(model),
                Err(error) => {
                    // As in the main file: a mismatch between schema and types, reported with
                    // its location.
                    let span = error.span().unwrap_or(0..0);
                    out.error(&span, error.message().trim_end().to_owned());
                    None
                }
            }
        } else {
            None
        };
        Self {
            out,
            document: Some(document),
            model,
        }
    }

    /// The device tables of a structurally valid file.
    pub(super) fn devices(&self) -> Option<&BTreeMap<String, DeviceSection>> {
        self.model.as_ref().map(|model| &model.devices)
    }

    /// The ids of the device tables, for the list of sections.
    pub(super) fn ids(&self) -> Vec<String> {
        match self
            .document
            .as_ref()
            .and_then(|document| value_at(document, &["devices"]))
            .map(Spanned::get_ref)
        {
            Some(DeValue::Table(devices)) => devices
                .keys()
                .map(|key| key.get_ref().to_string())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The typed devices of the file, with the adapters of the main file; `None` when the file
    /// or one of its mappings is not valid.
    pub(super) fn resolve(
        &mut self,
        adapters: &BTreeMap<String, crate::adapters::AdapterConfig>,
    ) -> Option<BTreeMap<String, super::DeviceConfig>> {
        let (Some(document), Some(model)) = (&self.document, &self.model) else {
            return None;
        };
        super::devices::resolve_devices(&model.devices, adapters, document, &mut self.out)
    }
}
