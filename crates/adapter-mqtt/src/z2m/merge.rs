//! One import run: the device list against the devices file as it is, giving the text to append
//! and a report.
//!
//! The file is the truth once it exists. An import adds the tables of devices that are not in
//! it and changes nothing else: not a table, not a comment, not a blank line. Devices that have
//! gone from `Zigbee2MQTT`, tables that no longer match what `Zigbee2MQTT` exposes and tables
//! that name no availability topic are named in the report, for the owner of the file to act
//! on. So are tables without a state query for a device whose state `Zigbee2MQTT` can read,
//! each with the line to add.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use matter_rs_bridge::{DeviceKind, Layout};

use super::info::{AvailabilitySetting, bridge_info_topic};
use super::map::{
    ID_PREFIX, ImportOptions, ImportedDevice, Mapped, availability_lines, availability_topic,
    bridge_state_topic, map_device, printable, quoted,
};
use super::parse::Device;
use super::render::{availability_table, file_header, query_table, relay_line, render_device};

/// Why an import cannot work with the existing devices file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeError {
    /// The existing file is not valid TOML. The import does not append to a file it cannot
    /// read; the message says where the problem is.
    InvalidFile(String),
    /// The existing file is valid TOML, but tables cannot be appended to it: its `devices` is
    /// not written as `[devices.<id>]` tables.
    CannotAppend(String),
    /// The options are not usable (the base topic).
    Options(String),
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFile(message) => write!(
                f,
                "the existing devices file is not valid TOML, so nothing is appended to it: \
                 {message}"
            ),
            Self::CannotAppend(message) => write!(
                f,
                "`[devices.<id>]` tables cannot be appended to the existing devices file, so \
                 it is left as it is; write its devices as `[devices.<id>]` tables: {message}"
            ),
            Self::Options(message) => f.write_str(message),
        }
    }
}

impl core::error::Error for MergeError {}

/// A device named in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The id of its table; empty for a device without a usable IEEE address.
    pub id: String,
    /// Its friendly name in `Zigbee2MQTT`. For a device that is not imported: how the report
    /// names it, the friendly name in quotes with the address as far as they are known.
    pub name: String,
    /// What there is to say: the kinds of an added device (for its buttons also the action
    /// values grouped into each), the differences of a changed one, the reason of one that is
    /// left out.
    pub detail: String,
}

/// What an import run found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// The base topic of the `Zigbee2MQTT` instance the run was for.
    pub base_topic: String,
    /// Whether `Zigbee2MQTT` publishes the availability of its devices, as far as the run knew.
    pub availability: AvailabilitySetting,
    /// The entries of the device list, the coordinator not counted.
    pub listed: usize,
    /// Devices whose tables are appended.
    pub added: Vec<Entry>,
    /// Devices that are in the file already and match it.
    pub unchanged: Vec<Entry>,
    /// Devices that are in the file already, with a table that differs from what the import
    /// would write now. The file is not changed.
    pub differing: Vec<Entry>,
    /// Devices that are in the file already with a table that names no availability topic
    /// for the instance (`source_availability`), for the device (`availability`) or for both;
    /// the detail says which. Such a device also counts as unchanged or differing. The file is
    /// not changed.
    pub without_availability: Vec<Entry>,
    /// Devices that are in the file already with a table that has no `query`, although the
    /// import would write one now; the detail is the line to add. Such a device also counts as
    /// unchanged or differing, and is nothing that needs attention: it works as before, and
    /// only learns its state from the device's next report. The file is not changed.
    pub without_query: Vec<Entry>,
    /// Room thermostats whose heating relay the import leaves out, among the added devices and
    /// those whose table has a plug-in unit the import would no longer write; the detail is the
    /// line that adds it by hand. A note, nothing that needs attention by itself.
    pub relays_left_out: Vec<Entry>,
    /// The layout the run was asked for.
    pub layout: Layout,
    /// Devices that are in the file already with several parts in another layout than the run
    /// asked for; the detail says which the table has. A note, nothing that needs attention.
    /// The file is not changed.
    pub other_layout: Vec<Entry>,
    /// Imported devices of the file that `Zigbee2MQTT` no longer lists. The file is not changed.
    pub gone: Vec<String>,
    /// Devices whose id is defined elsewhere in the configuration, not in the devices file.
    pub elsewhere: Vec<Entry>,
    /// Devices that cannot be imported, with the reason.
    pub not_imported: Vec<Entry>,
}

/// The outcome of an import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPlan {
    /// The text to append to the devices file; empty when there is nothing to add. For a file
    /// that does not exist yet it is the whole file.
    pub append: String,
    /// The report.
    pub report: ImportReport,
}

/// Plans an import.
///
/// `existing` is the text of the devices file, `None` when it does not exist yet. `defined
/// elsewhere` are the device ids the configuration defines outside that file; they are never
/// written a second time.
///
/// # Errors
///
/// [`MergeError`] when the existing file is not valid TOML, when tables cannot be appended to
/// it, or when the options are not usable.
pub fn plan_import(
    devices: &[Device],
    existing: Option<&str>,
    defined_elsewhere: &BTreeSet<String>,
    options: &ImportOptions<'_>,
) -> Result<ImportPlan, MergeError> {
    options.check().map_err(MergeError::Options)?;
    let tables = match existing {
        Some(text) => existing_tables(text)?,
        None => BTreeMap::new(),
    };

    let mut report = ImportReport {
        base_topic: options.base_topic.to_owned(),
        availability: options.availability,
        layout: options.layout,
        ..ImportReport::default()
    };
    let mut new_tables = String::new();
    let mut seen = BTreeSet::new();
    for device in devices {
        let imported = match map_device(device, options) {
            Mapped::Coordinator => continue,
            Mapped::Imported(imported) => {
                report.listed += 1;
                imported
            }
            Mapped::NotImported(not_imported) => {
                report.listed += 1;
                if let Some(id) = &not_imported.id {
                    seen.insert(id.clone());
                    if let Some(table) = tables.get(id) {
                        if let Some(detail) = other_layout(table, options.layout) {
                            report.other_layout.push(Entry {
                                id: id.clone(),
                                name: device.friendly_name.clone().unwrap_or_default(),
                                detail,
                            });
                        }
                        report.differing.push(Entry {
                            id: id.clone(),
                            name: device.friendly_name.clone().unwrap_or_default(),
                            detail: format!(
                                "the import would no longer write it: {}",
                                not_imported.reason
                            ),
                        });
                        continue;
                    }
                }
                report.not_imported.push(Entry {
                    id: not_imported.id.unwrap_or_default(),
                    name: not_imported.label,
                    detail: not_imported.reason,
                });
                continue;
            }
        };
        let entry = |detail: String| Entry {
            id: imported.id.clone(),
            name: imported.friendly_name.clone(),
            detail,
        };
        if !seen.insert(imported.id.clone()) {
            report.not_imported.push(Entry {
                id: imported.id.clone(),
                name: format!(
                    "{} ({})",
                    quoted(&imported.friendly_name),
                    imported.ieee_address
                ),
                detail: String::from("its IEEE address is in the device list a second time"),
            });
            continue;
        }
        if let Some(table) = tables.get(&imported.id) {
            let missing = missing_availability(table, options.availability);
            if !missing.is_empty() {
                report
                    .without_availability
                    .push(entry(format!("no {}", missing.join(" and no "))));
            }
            if let Some(query) = &imported.mapping.query
                && table
                    .get("mapping")
                    .and_then(|mapping| mapping.get("query"))
                    .is_none()
            {
                report
                    .without_query
                    .push(entry(format!("query = {}", query_table(query))));
            }
            if let Some(detail) = other_layout(table, options.layout) {
                report.other_layout.push(entry(detail));
            }
            let differences = differences(table, &imported);
            if let Some(relay) = &imported.relay
                && !differences.is_empty()
                && kinds_of(table)
                    .iter()
                    .any(|kind| kind == DeviceKind::OnOffPlugInUnit.name())
            {
                report.relays_left_out.push(entry(relay_line(relay)));
            }
            if differences.is_empty() {
                report.unchanged.push(entry(String::new()));
            } else {
                report.differing.push(entry(differences.join("; ")));
            }
        } else if defined_elsewhere.contains(&imported.id) {
            report.elsewhere.push(entry(String::new()));
        } else {
            new_tables.push('\n');
            new_tables.push_str(&render_device(&imported, options.adapter));
            report.added.push(entry(imported.summary()));
            if let Some(relay) = &imported.relay {
                report.relays_left_out.push(entry(relay_line(relay)));
            }
        }
    }
    report.gone = tables
        .keys()
        .filter(|id| id.starts_with(ID_PREFIX) && !seen.contains(*id))
        .cloned()
        .collect();

    let append = if new_tables.is_empty() {
        String::new()
    } else {
        match existing {
            None => format!("{}{new_tables}", file_header(options.availability)),
            // A last line without its newline is completed, not changed.
            Some(text) if !text.is_empty() && !text.ends_with('\n') => format!("\n{new_tables}"),
            Some(_) => new_tables,
        }
    };
    // The file with the new tables must still be one valid TOML document. It is not when the
    // file writes `devices` as an inline table or as another value, which a table header cannot
    // extend; such a file is not touched.
    if let Some(text) = existing
        && !append.is_empty()
    {
        let file = format!("{text}{append}")
            .parse::<toml::Table>()
            .map_err(|error| MergeError::CannotAppend(error.to_string()))?;
        let arrived = match file.get("devices") {
            Some(toml::Value::Table(devices)) => report
                .added
                .iter()
                .all(|entry| devices.contains_key(&entry.id)),
            _ => false,
        };
        if !arrived {
            return Err(MergeError::CannotAppend(String::from(
                "`devices` is not a table of devices in it",
            )));
        }
    }
    Ok(ImportPlan { append, report })
}

/// The device tables of the existing file by id.
fn existing_tables(text: &str) -> Result<BTreeMap<String, toml::Value>, MergeError> {
    let table: toml::Table = text
        .parse()
        .map_err(|error: toml::de::Error| MergeError::InvalidFile(error.to_string()))?;
    Ok(match table.get("devices") {
        Some(toml::Value::Table(devices)) => devices
            .iter()
            .map(|(id, device)| (id.clone(), device.clone()))
            .collect(),
        _ => BTreeMap::new(),
    })
}

/// What of a table differs from what the import would write for the device now: the kinds, the
/// mapped attributes, the action values of its buttons, the topic the device publishes on. The label, the `set` topics and the
/// transforms are the owner's to change and are not compared.
fn differences(table: &toml::Value, imported: &ImportedDevice) -> Vec<String> {
    let mut differences = Vec::new();
    let code = |names: &[String]| {
        if names.is_empty() {
            String::from("none")
        } else {
            names
                .iter()
                .map(|name| format!("`{}`", printable(name, 60)))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };

    let table_kinds = kinds_of(table);
    let imported_kinds: Vec<String> = imported.kinds().into_iter().map(str::to_owned).collect();
    if table_kinds != imported_kinds {
        differences.push(format!(
            "the table has the kind {}, the exposes now map to {}",
            code(&table_kinds),
            code(&imported_kinds)
        ));
    }

    let mapping = table.get("mapping");
    let table_items = items_of(mapping);
    let imported_items: Vec<Vec<String>> = if imported.mapping.parts.is_empty() {
        vec![imported.mapping.items.keys().cloned().collect()]
    } else {
        imported
            .mapping
            .parts
            .iter()
            .map(|part| part.items.keys().cloned().collect())
            .collect()
    };
    if table_kinds == imported_kinds && table_items != imported_items {
        let flat = |items: &[Vec<String>]| items.concat();
        differences.push(format!(
            "the table maps {}, the exposes now map {}",
            code(&flat(&table_items)),
            code(&flat(&imported_items))
        ));
    }

    let table_actions = actions_of(mapping);
    let imported_actions: Vec<Vec<String>> = if imported.mapping.parts.is_empty() {
        vec![action_values(imported.mapping.events.as_ref())]
    } else {
        imported
            .mapping
            .parts
            .iter()
            .map(|part| action_values(part.events.as_ref()))
            .collect()
    };
    if table_kinds == imported_kinds && table_actions != imported_actions {
        let flat = |actions: &[Vec<String>]| actions.concat();
        differences.push(format!(
            "the buttons of the table read the action values {}, the exposes now group {}",
            code(&flat(&table_actions)),
            code(&flat(&imported_actions))
        ));
    }

    // A device publishes its state on one topic, `<base>/<friendly name>`. A table that reads
    // other topics only still carries the name the device had when it was imported.
    let mut table_topics = BTreeSet::new();
    collect_status_topics(mapping, &mut table_topics);
    let imported_topics: BTreeSet<String> = imported
        .mapping
        .items
        .values()
        .chain(
            imported
                .mapping
                .parts
                .iter()
                .flat_map(|part| part.items.values()),
        )
        .filter_map(|item| item.status.clone())
        .chain(
            imported
                .mapping
                .events
                .iter()
                .chain(
                    imported
                        .mapping
                        .parts
                        .iter()
                        .filter_map(|part| part.events.as_ref()),
                )
                .filter_map(|events| events.status.clone()),
        )
        .collect();
    if !table_topics.is_empty() && table_topics.is_disjoint(&imported_topics) {
        let table_topics: Vec<String> = table_topics.into_iter().collect();
        let imported_topics: Vec<String> = imported_topics.into_iter().collect();
        differences.push(format!(
            "the table reads {}, the device now publishes on {} (renamed in Zigbee2MQTT?)",
            code(&table_topics),
            code(&imported_topics)
        ));
    }
    differences
}

/// The availability keys the mapping of a table does not have. With `Zigbee2MQTT`'s device
/// availability off, the device's own key is not missing.
fn missing_availability(
    table: &toml::Value,
    availability: AvailabilitySetting,
) -> Vec<&'static str> {
    let mapping = table.get("mapping");
    let keys: &[&str] = if availability == AvailabilitySetting::Disabled {
        &["source_availability"]
    } else {
        &["source_availability", "availability"]
    };
    keys.iter()
        .filter(|key| mapping.and_then(|mapping| mapping.get(**key)).is_none())
        .map(|key| match *key {
            "source_availability" => "`source_availability`",
            _ => "`availability`",
        })
        .collect()
}

/// What a table of several parts has for a layout when that is not the `wanted` one. A table
/// without the key is composed. A value that is no layout is left to the configuration.
fn other_layout(table: &toml::Value, wanted: Layout) -> Option<String> {
    if kinds_of(table).len() < 2 {
        return None;
    }
    let written = table.get("layout");
    let layout = match written {
        Some(value) => Layout::from_name(value.as_str()?)?,
        None => Layout::Composed,
    };
    (layout != wanted).then(|| match written {
        Some(_) => format!("layout = \"{}\"", layout.name()),
        None => format!("no `layout`, which is `{}`", layout.name()),
    })
}

/// The kinds of a device table: its `kind`, or the kinds of its `parts`.
fn kinds_of(table: &toml::Value) -> Vec<String> {
    if let Some(kind) = table.get("kind").and_then(toml::Value::as_str) {
        return vec![kind.to_owned()];
    }
    match table.get("parts") {
        Some(toml::Value::Array(parts)) => parts
            .iter()
            .map(|part| {
                part.get("kind")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("?")
                    .to_owned()
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The attribute names a mapping lists, per part (one list for a single device).
fn items_of(mapping: Option<&toml::Value>) -> Vec<Vec<String>> {
    let names = |holder: Option<&toml::Value>| -> Vec<String> {
        match holder.and_then(|holder| holder.get("items")) {
            Some(toml::Value::Table(items)) => {
                let mut names: Vec<String> = items.keys().cloned().collect();
                names.sort();
                names
            }
            _ => Vec::new(),
        }
    };
    match mapping.and_then(|mapping| mapping.get("parts")) {
        Some(toml::Value::Array(parts)) if !parts.is_empty() => {
            parts.iter().map(|part| names(Some(part))).collect()
        }
        _ => vec![names(mapping)],
    }
}

/// The action values an events table lists, in the order of a table read from a file.
fn action_values(events: Option<&crate::mapping::EventsMapping>) -> Vec<String> {
    events
        .map(|events| events.map.keys().cloned().collect())
        .unwrap_or_default()
}

/// The action values the events tables of a mapping list, per part (one list for a single
/// device).
fn actions_of(mapping: Option<&toml::Value>) -> Vec<Vec<String>> {
    let values = |holder: Option<&toml::Value>| -> Vec<String> {
        match holder
            .and_then(|holder| holder.get("events"))
            .and_then(|events| events.get("map"))
        {
            Some(toml::Value::Table(map)) => {
                let mut values: Vec<String> = map.keys().cloned().collect();
                values.sort();
                values
            }
            _ => Vec::new(),
        }
    };
    match mapping.and_then(|mapping| mapping.get("parts")) {
        Some(toml::Value::Array(parts)) if !parts.is_empty() => {
            parts.iter().map(|part| values(Some(part))).collect()
        }
        _ => vec![values(mapping)],
    }
}

/// Every `status` topic below a mapping.
fn collect_status_topics(value: Option<&toml::Value>, topics: &mut BTreeSet<String>) {
    match value {
        Some(toml::Value::Table(table)) => {
            for (key, value) in table {
                match value {
                    toml::Value::String(topic) if key == "status" => {
                        topics.insert(topic.clone());
                    }
                    other => collect_status_topics(Some(other), topics),
                }
            }
        }
        Some(toml::Value::Array(items)) => {
            for item in items {
                collect_status_topics(Some(item), topics);
            }
        }
        _ => {}
    }
}

impl ImportReport {
    /// Whether the run found something the owner of the file should look at.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        !(self.differing.is_empty()
            && self.without_availability.is_empty()
            && self.gone.is_empty()
            && self.not_imported.is_empty())
    }
}

impl fmt::Display for ImportReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Zigbee2MQTT lists {} {} (the coordinator not counted).",
            self.listed,
            if self.listed == 1 {
                "device"
            } else {
                "devices"
            }
        )?;
        match self.availability {
            AvailabilitySetting::Enabled => writeln!(
                f,
                "Zigbee2MQTT publishes the availability of its devices (its availability feature \
                 is on)."
            )?,
            AvailabilitySetting::Disabled => writeln!(
                f,
                "Zigbee2MQTT's availability feature is off, so it publishes no availability per \
                 device: the tables read only `source_availability` and have no `availability` \
                 line."
            )?,
            AvailabilitySetting::Unknown => writeln!(
                f,
                "warning: the import could not read whether Zigbee2MQTT's availability feature \
                 is on (no usable `{}` within the timeout). The tables read both availability \
                 topics; if the feature is off, the devices stay unreachable: switch it on in \
                 Zigbee2MQTT or remove the `availability` line of the tables.",
                bridge_info_topic(&self.base_topic)
            )?,
        }
        let named = |entry: &Entry| format!("{} {}", entry.id, quoted(&entry.name));
        if !self.added.is_empty() {
            writeln!(f, "\nAdded ({}):", self.added.len())?;
            for entry in &self.added {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
        }
        if !self.relays_left_out.is_empty() {
            writeln!(
                f,
                "\nRoom thermostats whose relay (`switch`) is left out, because the thermostat \
                 drives it itself ({}). To bridge it anyway, give the device a part of kind \
                 `on-off-plug-in-unit` with this line in its block of the mapping's parts:",
                self.relays_left_out.len()
            )?;
            for entry in &self.relays_left_out {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
        }
        if !self.unchanged.is_empty() {
            writeln!(
                f,
                "\nAlready in the file and left as they are: {}.",
                self.unchanged.len()
            )?;
        }
        if !self.elsewhere.is_empty() {
            writeln!(
                f,
                "\nDefined elsewhere in the configuration and not written ({}):",
                self.elsewhere.len()
            )?;
            for entry in &self.elsewhere {
                writeln!(f, "  {}", named(entry))?;
            }
        }
        if !self.differing.is_empty() {
            writeln!(
                f,
                "\nIn the file, but different from what Zigbee2MQTT exposes now; the file is \
                 not changed ({}):",
                self.differing.len()
            )?;
            for entry in &self.differing {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
        }
        if !self.without_availability.is_empty() {
            writeln!(
                f,
                "\nIn the file without an availability topic, so not reachable as Zigbee2MQTT \
                 reports it; the file is not changed ({}):",
                self.without_availability.len()
            )?;
            for entry in &self.without_availability {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
            // The lines as the import writes them now, with a placeholder for the name.
            writeln!(
                f,
                "  To read the availability, add to the `mapping` table of such a device \
                 (before its item tables):"
            )?;
            for (name, availability) in
                availability_lines(&self.base_topic)
                    .into_iter()
                    .filter(|(name, _)| {
                        self.availability != AvailabilitySetting::Disabled
                            || *name != "availability"
                    })
            {
                writeln!(f, "    {name} = {}", availability_table(&availability))?;
            }
        }
        if !self.without_query.is_empty() {
            writeln!(
                f,
                "\nIn the file without a state query, although Zigbee2MQTT can read their \
                 state; the file is not changed ({}). Such a device is known to the bridge \
                 after a start only once it has reported, or from the bridge's last run. To \
                 ask for its state at every start, add the line to its `mapping` table \
                 (before its item tables):",
                self.without_query.len()
            )?;
            for entry in &self.without_query {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
        }
        if !self.other_layout.is_empty() {
            writeln!(
                f,
                "\nNote: in the file with another layout than `--layout {}` asks for; the file \
                 is not changed ({}):",
                self.layout.name(),
                self.other_layout.len()
            )?;
            for entry in &self.other_layout {
                writeln!(f, "  {}: {}", named(entry), entry.detail)?;
            }
        }
        if !self.gone.is_empty() {
            writeln!(
                f,
                "\nIn the file, but gone from Zigbee2MQTT; the file is not changed ({}):",
                self.gone.len()
            )?;
            for id in &self.gone {
                writeln!(f, "  {id}")?;
            }
        }
        if !self.not_imported.is_empty() {
            writeln!(f, "\nNot imported ({}):", self.not_imported.len())?;
            for entry in &self.not_imported {
                writeln!(f, "  {}: {}", entry.name, entry.detail)?;
            }
        }
        if !self.added.is_empty() {
            let state = bridge_state_topic(&self.base_topic);
            match self.availability {
                AvailabilitySetting::Disabled => writeln!(
                    f,
                    "\nAn added device is reachable while Zigbee2MQTT says `online` on `{state}`. \
                     It has no `availability` line because the availability feature of \
                     Zigbee2MQTT is off; with it on, add the line as shown above for devices \
                     without one."
                )?,
                _ => writeln!(
                    f,
                    "\nAn added device is reachable while Zigbee2MQTT says `online` on `{state}` \
                     and on the device's `{}`. Zigbee2MQTT publishes the latter only with its \
                     availability feature switched on; without it, remove the `availability` \
                     line of the added tables.",
                    availability_topic(&self.base_topic, "<friendly name>")
                )?,
            }
        }
        Ok(())
    }
}
