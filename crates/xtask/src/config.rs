//! The budget file `footprint.toml`: the build profiles, the targets, the engine example, the
//! budgets and the reference values, how it is read and checked, and how `--bless` and
//! `--bless-references` write it back.
//!
//! The file is ours, so it is read strictly: unknown keys are refused, because a misspelt
//! budget key would otherwise silently turn a budget into "measure only". TOML has no `null`;
//! a budget key that is absent means "measure only", and the file shows it as a comment.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Deserialize;

use crate::report::{Metric, Row};

/// The whole budget file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Footprint {
    /// The target the binaries are measured on, sizes and memory (the Linux runner).
    pub(crate) host_target: String,
    /// The cross targets whose binary sizes are measured with `--cross`.
    pub(crate) cross_targets: Vec<String>,
    /// The build profiles of the service binary, in the order of the report.
    #[serde(rename = "profile")]
    pub(crate) profiles: Vec<Profile>,
    /// The engine example that stands in for a bridge with devices.
    pub(crate) example: Example,
    /// The scale case: the example and a profile with many devices.
    pub(crate) scale: Option<Scale>,
    /// The update helper, the second program of the packages.
    pub(crate) helper: Option<Helper>,
}

/// The update helper: a program of its own package that the release packages carry beside
/// the service. Only the size of its binary is measured: it runs for the minutes of an
/// installation, not all the time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Helper {
    /// The package the program belongs to.
    pub(crate) package: String,
    /// The program's name, and the subject of its measurements.
    pub(crate) name: String,
    /// The budgets by target.
    #[serde(default)]
    pub(crate) budget: BTreeMap<String, Budget>,
}

/// One build profile: a feature set of the service binary.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    /// The profile name, kebab-case.
    pub(crate) name: String,
    /// What the profile contains, in one line.
    pub(crate) description: String,
    /// A profile that is listed but not built yet.
    #[serde(default)]
    pub(crate) planned: bool,
    /// Whether the binary's default features are on.
    #[serde(default = "default_true")]
    pub(crate) default_features: bool,
    /// The features enabled on top.
    #[serde(default)]
    pub(crate) features: Vec<String>,
    /// The `mode` the service is measured in; the configuration's default when absent.
    #[serde(default)]
    pub(crate) mode: Option<String>,
    /// The budgets by target.
    #[serde(default)]
    pub(crate) budget: BTreeMap<String, Budget>,
}

/// The budgets of one subject on one target (`None` is "measure only") and the reference values
/// that jumps are measured against (`None` is "no reference").
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Budget {
    /// The size of the stripped binary.
    pub(crate) max_binary_bytes: Option<u64>,
    /// The resident set size (`VmRSS`).
    pub(crate) max_rss_bytes: Option<u64>,
    /// The heap peak the counting allocator reports.
    pub(crate) max_heap_peak_bytes: Option<u64>,
    /// The reference size of the stripped binary.
    pub(crate) reference_binary_bytes: Option<u64>,
    /// The reference resident set size.
    pub(crate) reference_rss_bytes: Option<u64>,
    /// The reference heap peak.
    pub(crate) reference_heap_peak_bytes: Option<u64>,
}

/// The engine example with bridged devices: the stand-in for the service with devices until
/// the service has an adapter that feeds it devices.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Example {
    /// The package the example belongs to.
    pub(crate) package: String,
    /// The example's name.
    pub(crate) name: String,
    /// How many devices are added before the memory is read.
    pub(crate) devices: u16,
    /// The endpoint of the first device; the others follow without gaps.
    pub(crate) first_endpoint: u16,
    /// The device type of every device, as the example's `add` command names it.
    pub(crate) device_kind: String,
    /// The budgets on the host target.
    #[serde(default)]
    pub(crate) budget: Budget,
}

/// The scale case: a bridge with many devices, measured on the engine example and on the
/// service binary of one profile, on the host target. The binaries are those of the other cases,
/// so only memory is measured.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scale {
    /// How many bridged devices are added or configured.
    pub(crate) devices: u16,
    /// Every this many devices one is composed of a parent and two parts.
    pub(crate) composed_every: u16,
    /// The device kinds the other devices take in turn, by the device's index.
    pub(crate) single_kinds: Vec<String>,
    /// The profile whose service binary runs with the devices configured.
    pub(crate) profile: String,
    /// The budgets of the example with the devices: resident set size and heap peak.
    #[serde(default)]
    pub(crate) example_budget: Budget,
    /// The budgets of the profile with the devices: resident set size.
    #[serde(default)]
    pub(crate) profile_budget: Budget,
}

/// What the subject names of the scale case end with.
const SCALE_SUFFIX: &str = "-scale";

impl Scale {
    /// The subject name of the example in the scale case.
    pub(crate) fn example_subject(&self, example: &Example) -> String {
        format!("{}{SCALE_SUFFIX}", example.name)
    }

    /// The subject name of the profile in the scale case.
    pub(crate) fn profile_subject(&self) -> String {
        format!("{}{SCALE_SUFFIX}", self.profile)
    }
}

fn default_true() -> bool {
    true
}

impl Budget {
    /// The budget for `metric`; the peak RSS is never budgeted.
    pub(crate) fn get(&self, metric: Metric) -> Option<u64> {
        match metric {
            Metric::BinarySize => self.max_binary_bytes,
            Metric::Rss => self.max_rss_bytes,
            Metric::HeapPeak => self.max_heap_peak_bytes,
            Metric::RssHighWater => None,
        }
    }

    /// The reference value for `metric`; the peak RSS has none.
    pub(crate) fn reference(&self, metric: Metric) -> Option<u64> {
        match metric {
            Metric::BinarySize => self.reference_binary_bytes,
            Metric::Rss => self.reference_rss_bytes,
            Metric::HeapPeak => self.reference_heap_peak_bytes,
            Metric::RssHighWater => None,
        }
    }

    fn set_reference(&mut self, metric: Metric, value: u64) {
        match metric {
            Metric::BinarySize => self.reference_binary_bytes = Some(value),
            Metric::Rss => self.reference_rss_bytes = Some(value),
            Metric::HeapPeak => self.reference_heap_peak_bytes = Some(value),
            Metric::RssHighWater => {}
        }
    }

    fn set(&mut self, metric: Metric, value: u64) {
        match metric {
            Metric::BinarySize => self.max_binary_bytes = Some(value),
            Metric::Rss => self.max_rss_bytes = Some(value),
            Metric::HeapPeak => self.max_heap_peak_bytes = Some(value),
            Metric::RssHighWater => {}
        }
    }
}

impl Footprint {
    /// Reads and checks the file's text.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let footprint: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        footprint.check()?;
        Ok(footprint)
    }

    /// The profiles that are built and measured.
    pub(crate) fn active_profiles(&self) -> impl Iterator<Item = &Profile> {
        self.profiles.iter().filter(|profile| !profile.planned)
    }

    /// The budget of a subject (a profile name, the example's name or a subject of the scale
    /// case) on a target.
    pub(crate) fn budget(&self, subject: &str, target: &str) -> Option<&Budget> {
        if subject == self.example.name {
            return (target == self.host_target).then_some(&self.example.budget);
        }
        if let Some(helper) = &self.helper
            && subject == helper.name
        {
            return helper.budget.get(target);
        }
        if let Some(budget) = self.scale_budget(subject) {
            return (target == self.host_target).then_some(budget);
        }
        self.profiles
            .iter()
            .find(|profile| profile.name == subject)
            .and_then(|profile| profile.budget.get(target))
    }

    /// The budget of a subject of the scale case; `None` for any other subject.
    fn scale_budget(&self, subject: &str) -> Option<&Budget> {
        let scale = self.scale.as_ref()?;
        if subject == scale.example_subject(&self.example) {
            Some(&scale.example_budget)
        } else if subject == scale.profile_subject() {
            Some(&scale.profile_budget)
        } else {
            None
        }
    }

    /// The subjects of the scale case with the budgets they may have: (subject, budget,
    /// whether the subject has a heap peak).
    pub(crate) fn scale_subjects(&self) -> Vec<(String, &Budget, bool)> {
        self.scale.as_ref().map_or_else(Vec::new, |scale| {
            vec![
                (
                    scale.example_subject(&self.example),
                    &scale.example_budget,
                    true,
                ),
                (scale.profile_subject(), &scale.profile_budget, false),
            ]
        })
    }

    fn check(&self) -> Result<(), String> {
        if self.cross_targets.contains(&self.host_target) {
            return Err(format!(
                "{} is the host target and a cross target",
                self.host_target
            ));
        }
        let mut names: Vec<&str> = Vec::new();
        for profile in &self.profiles {
            let name = profile.name.as_str();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                return Err(format!("profile name {name:?} is not kebab-case"));
            }
            if names.contains(&name) || name == self.example.name {
                return Err(format!("profile {name} is listed twice"));
            }
            names.push(name);
            if profile.planned && !profile.budget.is_empty() {
                return Err(format!("profile {name} is planned and cannot have budgets"));
            }
            if profile
                .mode
                .as_deref()
                .is_some_and(|mode| mode != "controller")
            {
                return Err(format!(
                    "profile {name}: the mode is \"controller\" or absent (the bridge)"
                ));
            }
            for (target, budget) in &profile.budget {
                if *target != self.host_target && !self.cross_targets.contains(target) {
                    return Err(format!(
                        "profile {name}: {target} is neither the host target nor a cross target"
                    ));
                }
                if budget.max_heap_peak_bytes.is_some()
                    || budget.reference_heap_peak_bytes.is_some()
                {
                    return Err(format!(
                        "profile {name}: the service binary's heap peak is not measured yet; \
                         only the example has a heap peak budget and reference"
                    ));
                }
                if *target != self.host_target
                    && (budget.max_rss_bytes.is_some() || budget.reference_rss_bytes.is_some())
                {
                    return Err(format!(
                        "profile {name}: {target} is a cross target, only its binary size is measured"
                    ));
                }
            }
        }
        if let Some(helper) = &self.helper {
            let name = helper.name.as_str();
            if names.contains(&name) || name == self.example.name {
                return Err(format!("helper: {name} is the name of another subject"));
            }
            for (target, budget) in &helper.budget {
                if *target != self.host_target && !self.cross_targets.contains(target) {
                    return Err(format!(
                        "helper: {target} is neither the host target nor a cross target"
                    ));
                }
                let binary_only = Budget {
                    max_binary_bytes: budget.max_binary_bytes,
                    reference_binary_bytes: budget.reference_binary_bytes,
                    ..Budget::default()
                };
                if *budget != binary_only {
                    return Err(String::from(
                        "helper: only the size of its binary is measured",
                    ));
                }
            }
        }
        let example = &self.example;
        if example.devices == 0 {
            return Err(String::from("example: devices must be at least 1"));
        }
        // Endpoint 0 is the root node and endpoint 1 the aggregator of the bridge.
        if example.first_endpoint < 2 {
            return Err(String::from("example: first_endpoint must be 2 or more"));
        }
        if example
            .first_endpoint
            .checked_add(example.devices - 1)
            .is_none()
        {
            return Err(String::from("example: the endpoints exceed 16 bits"));
        }
        if let Some(scale) = &self.scale {
            self.check_scale(scale, &names)?;
        }
        Ok(())
    }

    fn check_scale(&self, scale: &Scale, profiles: &[&str]) -> Result<(), String> {
        if scale.devices == 0 {
            return Err(String::from("scale: devices must be at least 1"));
        }
        for kind in &scale.single_kinds {
            if kind.is_empty()
                || !kind
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                return Err(format!("scale: device kind {kind:?} is not kebab-case"));
            }
        }
        crate::scale::plan(scale, self.example.first_endpoint)?;
        if !self
            .active_profiles()
            .any(|profile| profile.name == scale.profile)
        {
            return Err(format!(
                "scale: profile {:?} is not a profile that is built",
                scale.profile
            ));
        }
        for subject in [
            scale.example_subject(&self.example),
            scale.profile_subject(),
        ] {
            if profiles.contains(&subject.as_str()) {
                return Err(format!(
                    "scale: the subject {subject} is also a profile name"
                ));
            }
        }
        if [&scale.example_budget, &scale.profile_budget]
            .iter()
            .any(|budget| {
                budget.max_binary_bytes.is_some() || budget.reference_binary_bytes.is_some()
            })
        {
            return Err(String::from(
                "scale: the binaries are those of the other cases; only memory is budgeted",
            ));
        }
        if scale.profile_budget.max_heap_peak_bytes.is_some()
            || scale.profile_budget.reference_heap_peak_bytes.is_some()
        {
            return Err(String::from(
                "scale: the service binary's heap peak is not measured yet; only the example \
                 has a heap peak budget and reference",
            ));
        }
        Ok(())
    }

    /// Writes the budgets of the engine example, in both its cases: each measured value plus
    /// `margin_percent`, rounded up to a whole KiB. The limits of the service profiles are fixed
    /// by a decision, not by a measurement, so they are never written. Budgets of what was not
    /// measured stay as they are; the peak RSS is never budgeted.
    pub(crate) fn bless(&mut self, rows: &[Row], margin_percent: u32) {
        let example_subject = self.example.name.clone();
        let scale_subject = self
            .scale
            .as_ref()
            .map(|scale| scale.example_subject(&self.example));
        for row in rows {
            let of_example =
                row.subject == example_subject || Some(&row.subject) == scale_subject.as_ref();
            let Some(value) = row.value else { continue };
            if !of_example {
                continue;
            }
            if let Some(budget) = self.measured_budget(row) {
                budget.set(row.metric, with_margin(value, margin_percent));
            }
        }
    }

    /// Writes every measured value as its reference, without a margin and without touching a
    /// budget. References of what was not measured stay as they are.
    pub(crate) fn bless_references(&mut self, rows: &[Row]) {
        for row in rows {
            let Some(value) = row.value else { continue };
            if let Some(budget) = self.measured_budget(row) {
                budget.set_reference(row.metric, value);
            }
        }
    }

    /// The table a measured row is written into; `None` for what the file keeps nothing of
    /// (the peak RSS, a binary of the scale case, a heap peak of the service, memory on a cross
    /// target, an unknown or planned subject).
    fn measured_budget(&mut self, row: &Row) -> Option<&mut Budget> {
        let host = row.target == self.host_target;
        let memory = matches!(row.metric, Metric::Rss | Metric::HeapPeak);
        if row.metric == Metric::RssHighWater {
            return None;
        }
        if row.subject == self.example.name {
            return host.then_some(&mut self.example.budget);
        }
        if let Some(helper) = &mut self.helper
            && row.subject == helper.name
        {
            let known = host || self.cross_targets.contains(&row.target);
            return (known && row.metric == Metric::BinarySize)
                .then(|| helper.budget.entry(row.target.clone()).or_default());
        }
        if let Some(scale) = &mut self.scale {
            if row.subject == scale.example_subject(&self.example) {
                return (host && memory).then_some(&mut scale.example_budget);
            }
            if row.subject == scale.profile_subject() {
                return (host && row.metric == Metric::Rss).then_some(&mut scale.profile_budget);
            }
        }
        if row.metric == Metric::HeapPeak || (!host && row.metric != Metric::BinarySize) {
            return None;
        }
        if !host && !self.cross_targets.contains(&row.target) {
            return None;
        }
        self.profiles
            .iter_mut()
            .find(|profile| profile.name == row.subject && !profile.planned)
            .map(|profile| profile.budget.entry(row.target.clone()).or_default())
    }

    /// The file's text in its one canonical layout, with the explaining comments.
    pub(crate) fn render(&self) -> String {
        let mut out = String::from(HEADER);
        let _ = writeln!(out, "host_target = {}", quoted(&self.host_target));
        let _ = writeln!(out, "cross_targets = {}", string_array(&self.cross_targets));
        for profile in &self.profiles {
            out.push('\n');
            out.push_str("[[profile]]\n");
            let _ = writeln!(out, "name = {}", quoted(&profile.name));
            let _ = writeln!(out, "description = {}", quoted(&profile.description));
            if profile.planned {
                out.push_str("planned = true\n");
                continue;
            }
            let _ = writeln!(out, "default_features = {}", profile.default_features);
            let _ = writeln!(out, "features = {}", string_array(&profile.features));
            if let Some(mode) = &profile.mode {
                let _ = writeln!(out, "mode = {}", quoted(mode));
            }
            let empty = Budget::default();
            let host = profile.budget.get(&self.host_target).unwrap_or(&empty);
            out.push('\n');
            out.push_str(HOST_BUDGET_COMMENT);
            let _ = writeln!(out, "[profile.budget.{}]", self.host_target);
            render_key(&mut out, "max_binary_bytes", host.max_binary_bytes);
            render_key(&mut out, "max_rss_bytes", host.max_rss_bytes);
            render_reference(
                &mut out,
                "reference_binary_bytes",
                host.reference_binary_bytes,
            );
            render_reference(&mut out, "reference_rss_bytes", host.reference_rss_bytes);
            for target in &self.cross_targets {
                let cross = profile.budget.get(target).unwrap_or(&empty);
                out.push('\n');
                let _ = writeln!(out, "[profile.budget.{target}]");
                render_key(&mut out, "max_binary_bytes", cross.max_binary_bytes);
                render_reference(
                    &mut out,
                    "reference_binary_bytes",
                    cross.reference_binary_bytes,
                );
            }
        }
        let example = &self.example;
        out.push('\n');
        out.push_str(EXAMPLE_COMMENT);
        out.push_str("[example]\n");
        let _ = writeln!(out, "package = {}", quoted(&example.package));
        let _ = writeln!(out, "name = {}", quoted(&example.name));
        let _ = writeln!(out, "devices = {}", example.devices);
        let _ = writeln!(out, "first_endpoint = {}", example.first_endpoint);
        let _ = writeln!(out, "device_kind = {}", quoted(&example.device_kind));
        out.push('\n');
        out.push_str(EXAMPLE_BUDGET_COMMENT);
        out.push_str("[example.budget]\n");
        render_key(
            &mut out,
            "max_binary_bytes",
            example.budget.max_binary_bytes,
        );
        render_key(&mut out, "max_rss_bytes", example.budget.max_rss_bytes);
        render_key(
            &mut out,
            "max_heap_peak_bytes",
            example.budget.max_heap_peak_bytes,
        );
        render_reference(
            &mut out,
            "reference_binary_bytes",
            example.budget.reference_binary_bytes,
        );
        render_reference(
            &mut out,
            "reference_rss_bytes",
            example.budget.reference_rss_bytes,
        );
        render_reference(
            &mut out,
            "reference_heap_peak_bytes",
            example.budget.reference_heap_peak_bytes,
        );
        if let Some(scale) = &self.scale {
            out.push('\n');
            out.push_str(SCALE_COMMENT);
            out.push_str("[scale]\n");
            let _ = writeln!(out, "devices = {}", scale.devices);
            let _ = writeln!(out, "composed_every = {}", scale.composed_every);
            let _ = writeln!(out, "single_kinds = {}", string_array(&scale.single_kinds));
            let _ = writeln!(out, "profile = {}", quoted(&scale.profile));
            out.push('\n');
            out.push_str(SCALE_EXAMPLE_BUDGET_COMMENT);
            out.push_str("[scale.example_budget]\n");
            render_key(
                &mut out,
                "max_rss_bytes",
                scale.example_budget.max_rss_bytes,
            );
            render_key(
                &mut out,
                "max_heap_peak_bytes",
                scale.example_budget.max_heap_peak_bytes,
            );
            render_reference(
                &mut out,
                "reference_rss_bytes",
                scale.example_budget.reference_rss_bytes,
            );
            render_reference(
                &mut out,
                "reference_heap_peak_bytes",
                scale.example_budget.reference_heap_peak_bytes,
            );
            out.push('\n');
            out.push_str(SCALE_PROFILE_BUDGET_COMMENT);
            out.push_str("[scale.profile_budget]\n");
            render_key(
                &mut out,
                "max_rss_bytes",
                scale.profile_budget.max_rss_bytes,
            );
            render_reference(
                &mut out,
                "reference_rss_bytes",
                scale.profile_budget.reference_rss_bytes,
            );
        }
        if let Some(helper) = &self.helper {
            out.push('\n');
            out.push_str(HELPER_COMMENT);
            out.push_str("[helper]\n");
            let _ = writeln!(out, "package = {}", quoted(&helper.package));
            let _ = writeln!(out, "name = {}", quoted(&helper.name));
            let empty = Budget::default();
            for target in std::iter::once(&self.host_target).chain(&self.cross_targets) {
                let budget = helper.budget.get(target).unwrap_or(&empty);
                out.push('\n');
                let _ = writeln!(out, "[helper.budget.{target}]");
                render_key(&mut out, "max_binary_bytes", budget.max_binary_bytes);
                render_reference(
                    &mut out,
                    "reference_binary_bytes",
                    budget.reference_binary_bytes,
                );
            }
        }
        out
    }
}

const HEADER: &str = "\
# Footprint budgets of the matter-rs build profiles. All values are bytes.
#
# `cargo xtask footprint` builds every profile with the Cargo profile `release-small` (stripped,
# fat LTO, one codegen unit), measures it on Linux and compares the numbers with the budgets
# below; a measurement above its budget fails the run and the footprint workflow. A budget key
# that is commented out means \"measure only\" (TOML has no null).
#
# The `reference_*` keys are the values of an earlier run. A measurement more than 10 % above
# its reference is a jump: it is marked in the table and as a warning of the workflow, and does
# not fail the run. A measurement without such a key is shown as having no reference.
#
# `cargo xtask footprint --bless-references` writes the measured values as the references;
# with `--from-report <report.json>` they come from the report of a workflow run, where the
# check runs. `cargo xtask footprint --bless` writes the budgets of the engine example, the
# measured values plus a margin (15 % by default). Both rewrite the whole file in this layout,
# so edit the values only, and both refuse to run in CI, which checks and never changes.
#
# The profiles of the service and its scale case have fixed limits instead of measured values: a
# binary of at most 30 MB and at most 30 MB of resident memory, the same on every platform.
# `--bless` does not write them. A jump far below a limit is still looked into. Memory is
# measured on the host target only.

";

const HOST_BUDGET_COMMENT: &str = "\
# The stripped binary, and the resident set size of `matter-rs run` with the starter
# configuration and no devices, a few seconds after the node is running. Cross targets: the
# stripped binary only.
";

const EXAMPLE_COMMENT: &str = "\
# The engine example with bridged devices, the stand-in for a bridge with devices until the
# service has an adapter that feeds it devices. It is built with `release-small`, started with
# `--heap-stats`, gets its devices through its line protocol on standard input, and is measured
# once the last device is served: the resident set size from /proc, then the heap peak it prints
# on `quit`.
";

const EXAMPLE_BUDGET_COMMENT: &str = "\
# Budgets on the host target.
";

const SCALE_COMMENT: &str = "\
# The scale case: a bridge with many devices, in the device mix of the interop scale scenario.
# Every `composed_every`-th device is composed of a parent and two parts; the others take the
# `single_kinds` in turn. Measured on the host target, with the binaries of the cases above, so
# memory only: `<example>-scale` is the engine example with the devices added through its line
# protocol (a composed device as a `bridged-node` with two on/off lights as its parts) and an
# endpoint capacity of exactly these devices; `<profile>-scale` is `matter-rs run` of `profile`
# with the devices configured for an MQTT adapter whose broker address has no broker listening
# (a composed device with two `on-off-plug-in-unit` parts), the endpoint limit derived from the
# configuration. The configuration is generated for the run.
";

const HELPER_COMMENT: &str = "\
# The update helper, the program of root that installs a signed update image (doc/self-update.md)
# and that the release packages carry beside the service. It is built with `release-small` like
# everything here; only the stripped binary is measured, on every target. Its limit is fixed
# like those of the service, and `--bless` does not write it.
";

const SCALE_EXAMPLE_BUDGET_COMMENT: &str = "\
# The example: the resident set size once the last device is served, and the heap peak.
";

const SCALE_PROFILE_BUDGET_COMMENT: &str = "\
# The service: the resident set size a few seconds after the node is running.
";

fn render_key(out: &mut String, key: &str, value: Option<u64>) {
    match value {
        Some(value) => {
            let _ = writeln!(out, "{key} = {}", grouped(value));
        }
        None => {
            let _ = writeln!(out, "# {key} = (measure only)");
        }
    }
}

/// A reference line; a measurement without a reference has none.
fn render_reference(out: &mut String, key: &str, value: Option<u64>) {
    if let Some(value) = value {
        let _ = writeln!(out, "{key} = {}", grouped(value));
    }
}

fn quoted(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

fn string_array(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|item| quoted(item)).collect();
    format!("[{}]", items.join(", "))
}

/// An integer with `_` between groups of three digits, as TOML allows.
pub(crate) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('_');
        }
        out.push(digit);
    }
    out
}

/// `value` plus `margin_percent`, rounded up to a whole KiB.
pub(crate) fn with_margin(value: u64, margin_percent: u32) -> u64 {
    const KIB: u128 = 1024;
    let raised = (u128::from(value) * (100 + u128::from(margin_percent))).div_ceil(100);
    let rounded = raised.div_ceil(KIB) * KIB;
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

/// The committed budget file of the workspace.
#[cfg(test)]
pub(crate) const COMMITTED: &str = include_str!("../../../footprint.toml");

#[cfg(test)]
mod tests {
    use super::{COMMITTED, Footprint, grouped, with_margin};
    use crate::report::{Metric, Row, Verdict};

    /// A budget file with budgets on nearly every measurement, for the comparison tests.
    const FIXTURE: &str = include_str!("../fixtures/footprint.toml");

    fn row(subject: &str, target: &str, metric: Metric, value: Option<u64>) -> Row {
        Row {
            subject: subject.to_owned(),
            target: target.to_owned(),
            metric,
            value,
            budget: None,
            verdict: Verdict::MeasureOnly,
            reference: None,
        }
    }

    #[test]
    fn committed_file_is_valid_and_canonical() {
        let footprint = Footprint::parse(COMMITTED).expect("footprint.toml is valid");
        assert_eq!(
            footprint.render(),
            COMMITTED,
            "footprint.toml is not in the layout `--bless` writes"
        );
    }

    #[test]
    fn fixture_round_trips_through_render() {
        let footprint = Footprint::parse(FIXTURE).expect("the fixture is valid");
        assert_eq!(Footprint::parse(&footprint.render()), Ok(footprint));
    }

    #[test]
    fn invalid_files_are_refused_with_a_reason() {
        let cases: [(&str, &str, &str); 19] = [
            (
                "max_binary_bytes = 4_000_000",
                "max_binarry_bytes = 4_000_000",
                "unknown field",
            ),
            (
                "name = \"full-bridge\"",
                "name = \"minimal-bridge\"",
                "listed twice",
            ),
            (
                "name = \"full-bridge\"",
                "name = \"Full Bridge\"",
                "kebab-case",
            ),
            ("devices = 20", "devices = 0", "at least 1"),
            ("first_endpoint = 2", "first_endpoint = 1", "2 or more"),
            (
                "[profile.budget.aarch64-unknown-linux-musl]\n",
                "[profile.budget.aarch64-unknown-linux-musl]\nmax_rss_bytes = 1\n",
                "only its binary size",
            ),
            (
                "max_rss_bytes = 12_000_000\n\n[profile.budget.aarch64",
                "max_rss_bytes = 12_000_000\nmax_heap_peak_bytes = 1\n\n[profile.budget.aarch64",
                "heap peak is not measured",
            ),
            (
                "[[profile]]
name = \"full-bridge\"",
                "[profile.budget.riscv64gc-unknown-linux-musl]

[[profile]]
name = \"full-bridge\"",
                "neither the host target",
            ),
            (
                "planned = true
",
                "planned = true

[profile.budget.x86_64-unknown-linux-gnu]
",
                "planned and cannot have budgets",
            ),
            (
                "[profile.budget.aarch64-unknown-linux-musl]\n",
                "[profile.budget.aarch64-unknown-linux-musl]\nreference_rss_bytes = 1\n",
                "only its binary size",
            ),
            (
                "[scale.profile_budget]\n",
                "[scale.profile_budget]\nreference_heap_peak_bytes = 1\n",
                "scale: the service binary's heap peak",
            ),
            (
                "devices = 250",
                "devices = 0",
                "scale: devices must be at least 1",
            ),
            ("composed_every = 5", "composed_every = 0", "composed_every"),
            (
                "single_kinds = [\"on-off-light\", \"dimmable-light\", \"contact-sensor\", \"temperature-sensor\"]",
                "single_kinds = []",
                "single_kinds must name at least one kind",
            ),
            (
                "\"contact-sensor\", \"temperature",
                "\"Contact Sensor\", \"temperature",
                "is not kebab-case",
            ),
            (
                "devices = 250",
                "devices = 60000",
                "the endpoints exceed 16 bits",
            ),
            (
                "profile = \"full-bridge\"",
                "profile = \"controller\"",
                "not a profile that is built",
            ),
            (
                "max_rss_bytes = 14_000_000",
                "max_rss_bytes = 14_000_000\nmax_heap_peak_bytes = 1",
                "scale: the service binary's heap peak",
            ),
            (
                "[scale.example_budget]\n",
                "[scale.example_budget]\nmax_binary_bytes = 1\n",
                "only memory is budgeted",
            ),
        ];
        for (from, to, expected) in cases {
            assert!(FIXTURE.contains(from), "the fixture contains {from:?}");
            let text = FIXTURE.replacen(from, to, 1);
            let error = Footprint::parse(&text).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} not in: {error}");
        }
    }

    /// The scale case is optional, and its budget keys that are absent render as "measure
    /// only" and read back as absent.
    #[test]
    fn scale_section_is_optional_and_measure_only_round_trips() {
        let start = FIXTURE
            .find("\n[scale]")
            .expect("the fixture has a scale case");
        let without = Footprint::parse(&FIXTURE[..=start]).expect("valid without a scale case");
        assert_eq!(without.scale, None);
        assert!(!without.render().contains("[scale]"));
        assert!(without.scale_subjects().is_empty());

        let mut footprint = Footprint::parse(FIXTURE).expect("the fixture is valid");
        let scale = footprint.scale.as_mut().expect("the scale case");
        scale.example_budget = super::Budget::default();
        scale.profile_budget = super::Budget::default();
        let text = footprint.render();
        assert!(
            text.contains(
                "[scale.example_budget]\n# max_rss_bytes = (measure only)\n\
                 # max_heap_peak_bytes = (measure only)\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("[scale.profile_budget]\n# max_rss_bytes = (measure only)\n"),
            "{text}"
        );
        assert_eq!(Footprint::parse(&text), Ok(footprint));
    }

    #[test]
    fn scale_subjects_have_their_budgets_on_the_host_only() {
        let footprint = Footprint::parse(FIXTURE).expect("the fixture is valid");
        let host = footprint.host_target.as_str();
        let cross = footprint.cross_targets[0].as_str();
        let example = footprint
            .budget("onoff_node-scale", host)
            .expect("the example's scale budget");
        assert_eq!(example.max_rss_bytes, Some(8_000_000));
        assert_eq!(example.max_heap_peak_bytes, Some(1_200_000));
        let service = footprint
            .budget("full-bridge-scale", host)
            .expect("the service's scale budget");
        assert_eq!(service.max_rss_bytes, Some(14_000_000));
        assert_eq!(footprint.budget("full-bridge-scale", cross), None);
        assert_eq!(footprint.budget("minimal-bridge-scale", host), None);
        // A profile named like a scale subject is refused.
        let clash = FIXTURE.replacen(
            "name = \"minimal-bridge\"",
            "name = \"full-bridge-scale\"",
            1,
        );
        let error = Footprint::parse(&clash).expect_err("a subject twice");
        assert!(error.contains("also a profile name"), "{error}");
    }

    #[test]
    fn margin_is_added_and_rounded_up_to_a_kib() {
        assert_eq!(with_margin(1_000_000, 15), 1_150_976);
        assert_eq!(with_margin(1024, 0), 1024);
        assert_eq!(with_margin(1025, 0), 2048);
        assert_eq!(with_margin(0, 15), 0);
        assert_eq!(with_margin(u64::MAX, 15), u64::MAX);
    }

    /// Rows of every kind a run produces, and of kinds the file keeps nothing of.
    fn measured_rows(host: &str, cross: &str) -> Vec<Row> {
        vec![
            row("minimal-bridge", host, Metric::BinarySize, Some(1_000_000)),
            row("minimal-bridge", host, Metric::Rss, Some(900_000)),
            row("minimal-bridge", host, Metric::RssHighWater, Some(9)),
            row("minimal-bridge", cross, Metric::BinarySize, Some(2_000_000)),
            row("full-bridge", cross, Metric::BinarySize, None),
            row("onoff_node", host, Metric::HeapPeak, Some(3_000_000)),
            row("controller", host, Metric::BinarySize, Some(5)),
            row("onoff_node-scale", host, Metric::Rss, Some(1_000_000)),
            row("onoff_node-scale", host, Metric::RssHighWater, Some(9)),
            row("full-bridge-scale", host, Metric::Rss, Some(2_000_000)),
            // Neither a heap peak of the service nor memory on a cross target is kept.
            row("full-bridge-scale", host, Metric::HeapPeak, Some(7)),
            row("full-bridge-scale", cross, Metric::Rss, Some(7)),
            row("minimal-bridge", cross, Metric::Rss, Some(7)),
            row("minimal-bridge", host, Metric::HeapPeak, Some(7)),
        ]
    }

    #[test]
    fn bless_writes_the_example_budgets_and_no_service_limit() {
        let before = Footprint::parse(FIXTURE).expect("the fixture is valid");
        let mut footprint = before.clone();
        let host = footprint.host_target.clone();
        let cross = footprint.cross_targets[0].clone();
        footprint.bless(&measured_rows(&host, &cross), 15);
        // The limits of the service, its scale case included, are decisions.
        assert_eq!(footprint.profiles, before.profiles);
        let scale = footprint.scale.as_ref().expect("the scale case");
        assert_eq!(
            Some(&scale.profile_budget),
            before.scale.as_ref().map(|scale| &scale.profile_budget)
        );
        assert_eq!(
            footprint.example.budget.max_heap_peak_bytes,
            Some(3_450_880)
        );
        // Not measured in this run: kept.
        assert_eq!(footprint.example.budget.max_rss_bytes, Some(16_000_000));
        assert_eq!(scale.example_budget.max_rss_bytes, Some(1_150_976));
        assert_eq!(scale.example_budget.max_heap_peak_bytes, Some(1_200_000));
        assert_eq!(footprint.example.budget.reference_heap_peak_bytes, None);
        // The result is a valid file again.
        assert_eq!(Footprint::parse(&footprint.render()), Ok(footprint));
    }

    #[test]
    fn bless_references_writes_measured_values_and_no_budget() {
        let before = Footprint::parse(FIXTURE).expect("the fixture is valid");
        let mut footprint = before.clone();
        let host = footprint.host_target.clone();
        let cross = footprint.cross_targets[0].clone();
        footprint.bless_references(&measured_rows(&host, &cross));
        let minimal = &footprint.profiles[0];
        assert_eq!(
            minimal.budget[&host].reference_binary_bytes,
            Some(1_000_000)
        );
        assert_eq!(minimal.budget[&host].reference_rss_bytes, Some(900_000));
        assert_eq!(minimal.budget[&host].reference_heap_peak_bytes, None);
        assert_eq!(
            minimal.budget[&cross].reference_binary_bytes,
            Some(2_000_000)
        );
        assert_eq!(minimal.budget[&cross].reference_rss_bytes, None);
        assert_eq!(footprint.profiles[1], before.profiles[1]);
        assert!(footprint.profiles[2].budget.is_empty());
        assert_eq!(
            footprint.example.budget.reference_heap_peak_bytes,
            Some(3_000_000)
        );
        let scale = footprint.scale.as_ref().expect("the scale case");
        assert_eq!(scale.example_budget.reference_rss_bytes, Some(1_000_000));
        assert_eq!(scale.profile_budget.reference_rss_bytes, Some(2_000_000));
        assert_eq!(scale.profile_budget.reference_heap_peak_bytes, None);
        // Budgets are as they were.
        for metric in [Metric::BinarySize, Metric::Rss, Metric::HeapPeak] {
            assert_eq!(
                minimal.budget[&host].get(metric),
                before.profiles[0].budget[&host].get(metric)
            );
            assert_eq!(
                footprint.example.budget.get(metric),
                before.example.budget.get(metric)
            );
        }
        // The references are written and read back.
        assert_eq!(Footprint::parse(&footprint.render()), Ok(footprint));
    }

    #[test]
    fn integers_are_grouped_by_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1_000");
        assert_eq!(grouped(4_194_304), "4_194_304");
        assert_eq!(grouped(123_456_789_012), "123_456_789_012");
    }
}
