//! Reloading the configuration into the running service.
//!
//! A reload is asked for by the reload signal (`SIGHUP` on Unix) or through the management API;
//! the service never watches its file. Every reload goes through the same steps, one reload at
//! a time:
//!
//! 1. The file, with the devices file it names, is loaded and checked as at a start. An
//!    invalid or unreadable file changes nothing.
//! 2. The loaded configuration is compared with the one the service runs with
//!    ([`ConfigDiff`]). A new `log.level` is applied to the running log. Keys a running service
//!    cannot apply are reported as "restart required" and keep their running value.
//! 3. Every adapter instance the reload would start, restart or give other devices is built
//!    once and its devices are resolved ([`prepare`]), still without any effect. An instance
//!    that fails this check keeps what it runs with (a new one is not started) and is reported;
//!    the others go on. What remains must fit into the endpoint limit the node started with,
//!    or the reload is refused as a whole.
//! 4. Only then the running node changes, through the supervisor: removed adapters stop,
//!    changed ones restart, added ones start, and an adapter whose devices changed is handed
//!    the change or restarted, as its kind allows. An adapter whose table and devices are the
//!    same is not touched.
//!
//! The outcome is kept as the last [`Report`], which the management API shows in its status.
//! A report names adapter and device ids and configuration keys, never a value.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::SystemTime;

use matter_rs_adapter_api::{AdapterId, DeviceChange, DeviceDefinition, DeviceUpdate, Supervisor};
use matter_rs_bridge::DeviceKey;
use matter_rs_config::{
    AdapterConfig, Changes, Config, ConfigDiff, Diagnostic, Error as ConfigError, LogLevel,
    ReloadCapacityError, endpoints_needed, load,
};
use tracing::{debug, error, info, warn};

use crate::error_chain;
use crate::identity::ServiceEnvironment;
use crate::logging::LogHandle;
use crate::service::{Prepared, prepare};

/// What asked for a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// The reload signal.
    Signal,
    /// The management API.
    #[cfg_attr(not(feature = "mgmt-api"), allow(dead_code))]
    Api,
}

impl Trigger {
    /// The trigger as the management API spells it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Signal => "signal",
            Self::Api => "api",
        }
    }
}

/// How a reload ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Everything a running service can apply was applied.
    Applied,
    /// Some adapters or devices could not be applied; the others were.
    Partial,
    /// The file is not valid; nothing changed.
    Invalid,
    /// The file needs more endpoints than the node runs with; nothing changed.
    Refused,
    /// The file could not be read; nothing changed.
    Failed,
}

/// One adapter or device a reload could not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    /// What failed, such as ``adapter `home` ``.
    pub(crate) subject: String,
    /// Why.
    pub(crate) message: String,
}

/// What a reload did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) time: SystemTime,
    pub(crate) trigger: Trigger,
    pub(crate) outcome: Outcome,
    /// The outcome in one sentence.
    pub(crate) message: String,
    /// The keys that differ from the running configuration and wait for a restart.
    pub(crate) restart_required: Vec<&'static str>,
    /// The log level the reload set, when `log.level` changed and could be applied.
    pub(crate) log_level: Option<LogLevel>,
    pub(crate) adapters_added: Vec<String>,
    pub(crate) adapters_removed: Vec<String>,
    /// Adapters whose table changed, and adapters whose devices changed and that do not take
    /// that while they run.
    pub(crate) adapters_restarted: Vec<String>,
    pub(crate) devices_added: Vec<String>,
    pub(crate) devices_removed: Vec<String>,
    pub(crate) devices_replaced: Vec<String>,
    pub(crate) failed: Vec<Failure>,
    /// The errors of an invalid file, the warnings of a valid one.
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl Report {
    /// A report of a reload that changed nothing.
    fn unchanged(trigger: Trigger, outcome: Outcome, message: String) -> Self {
        Self {
            time: SystemTime::now(),
            trigger,
            outcome,
            message,
            restart_required: Vec::new(),
            log_level: None,
            adapters_added: Vec::new(),
            adapters_removed: Vec::new(),
            adapters_restarted: Vec::new(),
            devices_added: Vec::new(),
            devices_removed: Vec::new(),
            devices_replaced: Vec::new(),
            failed: Vec::new(),
            diagnostics: Vec::new(),
        }
    }
}

/// Reloads the configuration file into the running service; see the [module](self)
/// documentation. Cloning gives another handle on the same reloader.
#[derive(Clone)]
pub(crate) struct Reloader {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    /// The supervisor the reloads change; `None` once the reloader is closed.
    supervisor: Mutex<Option<Supervisor>>,
    /// The configuration the service runs with: the one it started with, changed by every
    /// reload since. The settings a reload cannot apply are those of the start.
    running: RwLock<Arc<Config>>,
    last: Mutex<Option<Report>>,
    /// The filter of the log, which a reload sets the level of; `None` where no log of the
    /// service is installed (tests).
    log: Option<LogHandle>,
    /// Held for the length of a reload: one at a time.
    gate: tokio::sync::Mutex<()>,
}

impl Reloader {
    /// A reloader for the service that runs `config`, loaded from `path`, on `supervisor`.
    pub(crate) fn new(
        supervisor: Supervisor,
        config: Config,
        path: &Path,
        log: Option<LogHandle>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                path: path.to_owned(),
                supervisor: Mutex::new(Some(supervisor)),
                running: RwLock::new(Arc::new(config)),
                last: Mutex::new(None),
                log,
                gate: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// The configuration the service runs with.
    #[cfg_attr(
        not(any(feature = "mgmt-api", all(test, feature = "adapter-mqtt"))),
        allow(dead_code)
    )]
    pub(crate) fn config(&self) -> Arc<Config> {
        Arc::clone(
            &self
                .inner
                .running
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// The last reload since the service started, whatever its outcome.
    #[cfg_attr(
        not(any(feature = "mgmt-api", all(test, feature = "adapter-mqtt"))),
        allow(dead_code)
    )]
    pub(crate) fn last(&self) -> Option<Report> {
        self.inner
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Reloads the configuration file and returns what that did; `None` when the service is
    /// stopping. A reload that has begun runs to its end even when the caller stops waiting,
    /// so that a client that hangs up never leaves the node half changed.
    pub(crate) async fn reload(&self, trigger: Trigger) -> Option<Report> {
        let inner = Arc::clone(&self.inner);
        match tokio::spawn(async move { inner.reload(trigger).await }).await {
            Ok(report) => report,
            Err(join_error) => {
                error!(error = %join_error, "the configuration reload failed");
                None
            }
        }
    }

    /// Waits for a reload that is under way and refuses every later one. The reloader gives up
    /// its handle on the supervisor, so that the service decides alone when the node is dropped.
    pub(crate) async fn close(&self) {
        let _reloading = self.inner.gate.lock().await;
        let supervisor = self
            .inner
            .supervisor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(supervisor);
    }
}

impl Inner {
    async fn reload(&self, trigger: Trigger) -> Option<Report> {
        // Declared first, so that it is released last: when the next reload or the close
        // gets the gate, this reload holds nothing any more.
        let _reloading = self.gate.lock().await;
        let supervisor = self
            .supervisor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        info!(
            trigger = trigger.name(),
            config = %self.path.display(),
            "reloading the configuration"
        );
        let report = self.reload_with(&supervisor, trigger).await;
        log_report(&report);
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(report.clone());
        Some(report)
    }

    async fn reload_with(&self, supervisor: &Supervisor, trigger: Trigger) -> Report {
        let path = self.path.clone();
        let name = path.display().to_string();
        let loaded = tokio::task::spawn_blocking(move || load(&path, &ServiceEnvironment)).await;
        let loaded = match loaded {
            Ok(Ok(loaded)) => loaded,
            Ok(Err(ConfigError::Invalid(report))) => {
                let errors = report
                    .diagnostics()
                    .iter()
                    .filter(|diagnostic| diagnostic.severity == matter_rs_config::Severity::Error)
                    .count();
                let mut failed = Report::unchanged(
                    trigger,
                    Outcome::Invalid,
                    format!(
                        "{name} is not valid ({errors} error(s)); the running configuration stays \
                         as it is"
                    ),
                );
                failed.diagnostics = report.diagnostics().to_vec();
                return failed;
            }
            Ok(Err(error)) => {
                return Report::unchanged(
                    trigger,
                    Outcome::Failed,
                    format!(
                        "{}; the running configuration stays as it is",
                        error_chain(&error)
                    ),
                );
            }
            Err(join_error) => {
                return Report::unchanged(
                    trigger,
                    Outcome::Failed,
                    format!("loading {name} failed: {join_error}"),
                );
            }
        };
        let diagnostics = loaded.report.diagnostics().to_vec();
        let new = loaded.config;
        let running = Arc::clone(&self.running.read().unwrap_or_else(PoisonError::into_inner));

        let ConfigDiff {
            restart_required,
            log_level: new_level,
            ..
        } = ConfigDiff::between(&running, &new);
        let plan = plan(&running, &new);
        if let Err(refusal) = plan.capacity {
            let mut refused = Report::unchanged(
                trigger,
                Outcome::Refused,
                format!("{refusal}; the running configuration stays as it is"),
            );
            refused.diagnostics = diagnostics;
            return refused;
        }

        let Plan {
            target,
            mut prepared,
            mut failed,
            ..
        } = plan;
        let diff = ConfigDiff::between(&running, &target);
        let mut restarted: BTreeSet<String> = BTreeSet::new();
        // A device that moves to another adapter leaves its old one before it is added to the
        // new one: two steps, with the configuration without the moved devices in between.
        let moved = moved_devices(&running, &target, &diff.devices);
        let steps: Vec<Config> = if moved.is_empty() {
            vec![target]
        } else {
            let mut between = target.clone();
            between.devices.retain(|id, _| !moved.contains(id));
            vec![between, target]
        };
        let mut current: Arc<Config> = running;
        let mut log_level = None;
        if let Some(level) = new_level {
            if self.log.as_ref().is_some_and(|log| log.set_level(level)) {
                log_level = Some(level);
                debug!(?level, "reload: the log level was changed");
            } else {
                warn!(
                    ?level,
                    "reload: `log.level` is not applied because `RUST_LOG` sets the log filter"
                );
            }
        }
        for step in steps {
            apply(
                supervisor,
                &current,
                &step,
                &mut prepared,
                &mut restarted,
                &mut failed,
            )
            .await;
            current = Arc::new(step);
        }
        if let Some(level) = new_level {
            Arc::make_mut(&mut current).log.level = level;
        }
        *self.running.write().unwrap_or_else(PoisonError::into_inner) = current;

        let outcome = if failed.is_empty() {
            Outcome::Applied
        } else {
            Outcome::Partial
        };
        restarted.extend(diff.adapters.changed.iter().cloned());
        let mut report = Report {
            time: SystemTime::now(),
            trigger,
            outcome,
            message: String::new(),
            restart_required,
            log_level,
            adapters_added: diff.adapters.added,
            adapters_removed: diff.adapters.removed,
            adapters_restarted: restarted.into_iter().collect(),
            devices_added: diff.devices.added,
            devices_removed: diff.devices.removed,
            devices_replaced: diff.devices.changed,
            failed,
            diagnostics,
        };
        report.message = summary(&report);
        report
    }
}

/// What a reload is going to do, decided before anything changes.
struct Plan {
    /// The configuration the service runs with after the reload: the adapters and devices of
    /// the new file, except where an adapter failed its check and keeps what it runs with.
    /// Everything a reload cannot apply is that of the running configuration.
    target: Config,
    /// The adapters the reload starts, restarts or gives other devices, checked and ready.
    prepared: BTreeMap<String, Prepared>,
    /// The adapters and devices that are left out, with the reason.
    failed: Vec<Failure>,
    /// Whether the target fits into the endpoint limit of the running node.
    capacity: Result<(), ReloadCapacityError>,
}

/// The ids of the devices of `config` that the adapter `adapter` feeds.
fn devices_of<'a>(config: &'a Config, adapter: &'a str) -> impl Iterator<Item = &'a String> + 'a {
    config
        .devices
        .iter()
        .filter(move |(_, device)| device.adapter == adapter)
        .map(|(id, _)| id)
}

/// Plans a reload from `running` to `new` without changing anything.
///
/// An adapter the reload has to touch is built and its devices are resolved here. One that
/// fails keeps its running table and devices when it runs already, and is left out when it is
/// new. A device a failed adapter keeps cannot go to another adapter in the same reload; it
/// is left out there, which may in turn make that adapter's check worth repeating, so the
/// checks run until nothing changes any more.
fn plan(running: &Config, new: &Config) -> Plan {
    let mut failed: Vec<Failure> = Vec::new();
    // Adapters that keep their running state, and new adapters that are not started.
    let mut kept: BTreeSet<String> = BTreeSet::new();
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    let mut prepared: BTreeMap<String, Prepared> = BTreeMap::new();
    let mut target = running.clone();
    loop {
        // The devices the kept adapters hold on to.
        let held: BTreeSet<&String> = kept
            .iter()
            .flat_map(|adapter| devices_of(running, adapter))
            .collect();
        target.adapters = new
            .adapters
            .iter()
            .filter(|(id, _)| !skipped.contains(*id))
            .map(|(id, instance)| match running.adapters.get(id) {
                Some(current) if kept.contains(id) => (id.clone(), current.clone()),
                _ => (id.clone(), instance.clone()),
            })
            .collect();
        target.devices = new
            .devices
            .iter()
            .filter(|(id, device)| {
                !held.contains(id)
                    && !kept.contains(&device.adapter)
                    && !skipped.contains(&device.adapter)
            })
            .chain(running.devices.iter().filter(|(id, _)| held.contains(id)))
            .map(|(id, device)| (id.clone(), device.clone()))
            .collect();
        target.devices_file.clone_from(&new.devices_file);

        let diff = ConfigDiff::between(running, &target);
        let touched = touched_adapters(running, &target, &diff);
        prepared.clear();
        let mut settled = true;
        for id in touched {
            let Some(instance) = target.adapters.get(&id) else {
                continue;
            };
            let wanted = |device: &str| target.devices.contains_key(device);
            match prepare(&id, instance, &target, &wanted) {
                Ok(ready) => {
                    prepared.insert(id, ready);
                }
                Err(error) => {
                    let keeps = running.adapters.contains_key(&id);
                    failed.push(Failure {
                        subject: format!("adapter `{id}`"),
                        message: format!(
                            "{}; {}",
                            error.message(),
                            if keeps {
                                "it keeps running with its previous configuration and devices"
                            } else {
                                "it is not started"
                            }
                        ),
                    });
                    if keeps {
                        kept.insert(id);
                    } else {
                        skipped.insert(id);
                    }
                    settled = false;
                }
            }
        }
        if settled {
            break;
        }
    }
    // A device the new file gives to another adapter while its old adapter keeps it.
    for adapter in &kept {
        for id in devices_of(running, adapter) {
            if new
                .devices
                .get(id)
                .is_some_and(|device| device.adapter != *adapter)
            {
                failed.push(Failure {
                    subject: format!("device `{id}`"),
                    message: format!(
                        "it stays with adapter `{adapter}`, which keeps its previous devices"
                    ),
                });
            }
        }
    }

    let needed = endpoints_needed(
        target
            .devices
            .values()
            .map(|device| device.layout.endpoint_count(device.parts.len())),
    );
    let limit = running.node.endpoints.limit;
    let capacity = if needed > limit {
        Err(ReloadCapacityError { needed, limit })
    } else {
        Ok(())
    };
    Plan {
        target,
        prepared,
        failed,
        capacity,
    }
}

/// The adapters of `target` a reload from `running` has to touch: new ones, those whose table
/// changed, and those that feed a device that was added, removed or changed.
fn touched_adapters(running: &Config, target: &Config, diff: &ConfigDiff) -> BTreeSet<String> {
    let mut touched: BTreeSet<String> = diff
        .adapters
        .added
        .iter()
        .chain(&diff.adapters.changed)
        .cloned()
        .collect();
    let Changes {
        added,
        removed,
        changed,
        ..
    } = &diff.devices;
    for id in added.iter().chain(changed) {
        if let Some(device) = target.devices.get(id) {
            touched.insert(device.adapter.clone());
        }
    }
    for id in removed.iter().chain(changed) {
        if let Some(device) = running.devices.get(id) {
            touched.insert(device.adapter.clone());
        }
    }
    touched
}

/// The devices that change their adapter between the two configurations.
fn moved_devices(running: &Config, target: &Config, devices: &Changes) -> BTreeSet<String> {
    devices
        .changed
        .iter()
        .filter(|id| {
            let adapter = |config: &Config| config.devices.get(*id).map(|d| d.adapter.clone());
            adapter(running) != adapter(target)
        })
        .cloned()
        .collect()
}

/// The device key of a device id of the configuration. The loader has checked the ids.
fn device_key(id: &str) -> Option<DeviceKey> {
    DeviceKey::new(id).ok()
}

/// Changes the running node from the configuration `from` to the configuration `to`, adapter
/// by adapter. A failure of one adapter is recorded and does not stop the others.
async fn apply(
    supervisor: &Supervisor,
    from: &Config,
    to: &Config,
    prepared: &mut BTreeMap<String, Prepared>,
    restarted: &mut BTreeSet<String>,
    failed: &mut Vec<Failure>,
) {
    let diff = ConfigDiff::between(from, to);
    let mut fail = |id: &str, error: &dyn std::error::Error| {
        warn!(adapter = id, error = %error_chain(error), "the reload could not change the adapter cleanly");
        failed.push(Failure {
            subject: format!("adapter `{id}`"),
            message: error_chain(error),
        });
    };
    let kind_of = |config: &Config, id: &str| config.adapters.get(id).map(AdapterConfig::kind);
    let supervised =
        |config: &Config, id: &str| kind_of(config, id).map(|kind| AdapterId::new(kind, id));
    // The definitions of an adapter for this step: those it was prepared with, without the
    // devices this step does not have yet.
    let definitions_for = |ready: &Prepared| -> Vec<DeviceDefinition> {
        ready
            .definitions
            .iter()
            .filter(|definition| to.devices.contains_key(definition.key.as_str()))
            .cloned()
            .collect()
    };
    // The devices an adapter no longer has after this step.
    let lost = |id: &str| -> Vec<DeviceKey> {
        devices_of(from, id)
            .filter(|device| to.devices.get(*device).is_none_or(|d| d.adapter != id))
            .filter_map(|device| device_key(device))
            .collect()
    };

    // Stops come first: they free endpoints the starts below may need.
    for id in &diff.adapters.removed {
        let Some(adapter) = supervised(from, id) else {
            continue;
        };
        match supervisor.stop_adapter(&adapter).await {
            Ok(()) => info!(adapter = id.as_str(), "adapter instance removed"),
            Err(error) => fail(id, &error),
        }
    }

    for id in &diff.adapters.changed {
        let (Some(adapter), Some(ready)) = (supervised(from, id), prepared.get(id)) else {
            continue;
        };
        let definitions = definitions_for(ready);
        let devices = definitions.len();
        let factory = Arc::clone(&ready.factory);
        let result = if adapter == ready.id {
            supervisor
                .restart_adapter(&adapter, definitions, &lost(id), move || factory())
                .await
        } else {
            // Another kind under the same name is another adapter.
            let stopped = supervisor.stop_adapter(&adapter).await;
            let started = supervisor
                .start_adapter(ready.id.clone(), definitions, move || factory())
                .await;
            stopped.and(started)
        };
        match result {
            Ok(()) => info!(adapter = id.as_str(), devices, "adapter instance restarted"),
            Err(error) => fail(id, &error),
        }
    }

    // Adapters whose own table is the same and whose devices differ.
    let mut with_other_devices: BTreeSet<&String> = BTreeSet::new();
    for id in diff.devices.added.iter().chain(&diff.devices.changed) {
        with_other_devices.extend(to.devices.get(id).map(|device| &device.adapter));
    }
    for id in diff.devices.removed.iter().chain(&diff.devices.changed) {
        with_other_devices.extend(from.devices.get(id).map(|device| &device.adapter));
    }
    for id in with_other_devices {
        if !diff.adapters.unchanged.contains(id) {
            continue;
        }
        let (Some(adapter), Some(ready)) = (supervised(to, id), prepared.get(id)) else {
            continue;
        };
        let definitions = definitions_for(ready);
        let mut change = DeviceChange {
            removed: lost(id),
            ..DeviceChange::default()
        };
        for definition in &definitions {
            let key = definition.key.as_str();
            match from.devices.get(key) {
                Some(device) if device.adapter == *id => {
                    if to.devices.get(key) != Some(device) {
                        change.changed.push(definition.clone());
                    }
                }
                _ => change.added.push(definition.clone()),
            }
        }
        if change.is_empty() {
            continue;
        }
        match supervisor
            .update_devices(&adapter, definitions, change)
            .await
        {
            Ok(DeviceUpdate::Live) => {
                info!(
                    adapter = id.as_str(),
                    "adapter instance took its changed devices"
                );
            }
            Ok(_) => {
                info!(
                    adapter = id.as_str(),
                    "adapter instance restarted for its changed devices"
                );
                restarted.insert(id.clone());
            }
            Err(error) => fail(id, &error),
        }
    }

    for id in &diff.adapters.added {
        let Some(ready) = prepared.get(id) else {
            continue;
        };
        let definitions = definitions_for(ready);
        let devices = definitions.len();
        let factory = Arc::clone(&ready.factory);
        match supervisor
            .start_adapter(ready.id.clone(), definitions, move || factory())
            .await
        {
            Ok(()) => info!(adapter = id.as_str(), devices, "adapter instance added"),
            Err(error) => fail(id, &error),
        }
    }
}

/// `count` things with their name in singular or plural.
fn counted(count: usize, singular: &str) -> Option<String> {
    match count {
        0 => None,
        1 => Some(format!("1 {singular}")),
        more => Some(format!("{more} {singular}s")),
    }
}

/// The level as the configuration file spells it.
fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    }
}

/// The outcome of an applied reload in one sentence.
fn summary(report: &Report) -> String {
    let parts: Vec<String> = [
        counted(report.adapters_added.len(), "adapter").map(|n| format!("{n} added")),
        counted(report.adapters_removed.len(), "adapter").map(|n| format!("{n} removed")),
        counted(report.adapters_restarted.len(), "adapter").map(|n| format!("{n} restarted")),
        counted(report.devices_added.len(), "device").map(|n| format!("{n} added")),
        counted(report.devices_removed.len(), "device").map(|n| format!("{n} removed")),
        counted(report.devices_replaced.len(), "device").map(|n| format!("{n} replaced")),
        report
            .log_level
            .map(|level| format!("log level set to {}", level_name(level))),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut text = if parts.is_empty() {
        String::from("the configuration was reloaded: no adapter or device changed")
    } else {
        format!("the configuration was reloaded: {}", parts.join(", "))
    };
    if !report.failed.is_empty() {
        let subjects: Vec<&str> = report
            .failed
            .iter()
            .map(|failure| failure.subject.as_str())
            .collect();
        text.push_str(&format!("; not applied: {}", subjects.join(", ")));
    }
    if !report.restart_required.is_empty() {
        text.push_str(&format!(
            "; restart required for {}",
            report.restart_required.join(", ")
        ));
    }
    text
}

/// Writes the outcome of a reload to the log.
fn log_report(report: &Report) {
    for diagnostic in &report.diagnostics {
        match diagnostic.severity {
            matter_rs_config::Severity::Error => error!("{diagnostic}"),
            matter_rs_config::Severity::Warning => warn!("{diagnostic}"),
        }
    }
    for failure in &report.failed {
        error!(
            "reload: {} was not applied: {}",
            failure.subject, failure.message
        );
    }
    match report.outcome {
        Outcome::Applied => info!("{}", report.message),
        Outcome::Partial => warn!("{}", report.message),
        Outcome::Invalid | Outcome::Refused | Outcome::Failed => {
            error!("the configuration was not reloaded: {}", report.message);
        }
    }
    if !report.restart_required.is_empty() {
        warn!(
            keys = report.restart_required.join(", "),
            "restart required: these settings changed in the file and keep their running value \
             until the service is restarted"
        );
    }
}

/// The reload against a bridge on the fake engine, with real MQTT adapter instances on a
/// broker address nothing listens on: an adapter bridges its devices and keeps trying to
/// connect, which is all these tests need.
#[cfg(all(test, feature = "adapter-mqtt"))]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_adapter_api::{Health, Supervisor, SupervisorOptions, TokioTimer};
    use matter_rs_bridge::{Bridge, DeviceHandle, DeviceKey, Options};
    use matter_rs_config::{SystemEnvironment, load};
    use matter_rs_engine::testing::FakeEngine;
    use matter_rs_engine::{Attestation, EndpointId, MemoryStorage, Secret};
    use tokio::task::JoinHandle;

    use super::{Outcome, Reloader, Report, Trigger};
    use crate::service::{identity, network, start_adapters};

    const PASSCODE: u32 = 73_914_826;
    const BROKER_PASSWORD: &str = "broker-password-SECRET";

    fn base() -> String {
        format!(
            "[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n[state]\ndir = \"state\"\n\n\
             [bridge]\n"
        )
    }

    /// An MQTT adapter instance on a broker address nothing listens on.
    fn adapter(id: &str) -> String {
        format!(
            "\n[adapters.{id}]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n\
             name = \"bridge-{id}\"\npassword = \"{BROKER_PASSWORD}\"\nusername = \"bridge\"\n"
        )
    }

    /// A light on the adapter `adapter`; `rest` adds keys to its table.
    fn device(id: &str, adapter: &str, rest: &str) -> String {
        format!(
            "\n[devices.{id}]\nkind = \"on-off-light\"\nadapter = \"{adapter}\"\n\
             mapping = {{ source = \"lights/{id}\" }}\n{rest}"
        )
    }

    struct Node {
        fake: FakeEngine,
        supervisor: Supervisor,
        reloader: Reloader,
        run: JoinHandle<Result<(), matter_rs_adapter_api::Error>>,
        config: PathBuf,
    }

    impl Node {
        /// Starts a bridge on the fake engine with the adapters of the configuration `text`,
        /// as the service does.
        async fn start(name: &str, text: &str) -> Self {
            let directory = std::env::temp_dir()
                .join(format!("matter-rs-reload-{}-{name}", std::process::id()));
            if directory.exists() {
                fs::remove_dir_all(&directory).expect("remove an old scratch directory");
            }
            fs::create_dir_all(&directory).expect("create the scratch directory");
            let config = directory.join("config.toml");
            write(&config, text);
            let loaded = load(&config, &SystemEnvironment).expect("the configuration loads");
            let fake = FakeEngine::new();
            let bridge = Bridge::start_with(
                Box::new(fake.clone()),
                identity(&loaded.config, String::from("reload-test")),
                network(&loaded.config),
                Attestation::Test,
                Arc::new(MemoryStorage::new()),
                Options {
                    timer: Some(Arc::new(TokioTimer)),
                    ..Options::default()
                },
            )
            .await
            .expect("the bridge starts");
            let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
            start_adapters(&supervisor, &loaded.config).expect("the adapters are added");
            let run = tokio::spawn({
                let supervisor = supervisor.clone();
                async move { supervisor.run().await }
            });
            let reloader = Reloader::new(supervisor.clone(), loaded.config, &config, None);
            Self {
                fake,
                supervisor,
                reloader,
                run,
                config,
            }
        }

        /// Replaces the configuration file and reloads it.
        async fn reload(&self, text: &str) -> Report {
            write(&self.config, text);
            let report = self
                .reloader
                .reload(Trigger::Signal)
                .await
                .expect("the reloader is open");
            assert_eq!(self.reloader.last().as_ref(), Some(&report));
            let shown = format!("{report:?}");
            assert!(!shown.contains(BROKER_PASSWORD), "{shown}");
            assert!(!shown.contains(&PASSCODE.to_string()), "{shown}");
            report
        }

        /// Waits until the device `id` is on the bridge and `accepts` it.
        async fn device_where(
            &self,
            id: &str,
            accepts: impl Fn(&DeviceHandle) -> bool,
        ) -> DeviceHandle {
            let key = DeviceKey::new(id).expect("a device key");
            wait(&format!("device `{id}`"), || {
                self.supervisor
                    .bridge()
                    .device(&key)
                    .filter(|device| accepts(device))
            })
            .await
        }

        async fn device(&self, id: &str) -> DeviceHandle {
            self.device_where(id, |_| true).await
        }

        fn has_device(&self, id: &str) -> bool {
            let key = DeviceKey::new(id).expect("a device key");
            self.supervisor.bridge().device(&key).is_some()
        }

        /// What the engine holds for one endpoint: its description and every attribute change
        /// and event it has seen for it. Two equal traces mean that nothing touched the
        /// endpoint in between.
        fn trace(&self, endpoint: EndpointId) -> String {
            let description: Vec<_> = self
                .fake
                .endpoints()
                .into_iter()
                .filter(|description| description.id == endpoint)
                .collect();
            assert_eq!(description.len(), 1, "endpoint {endpoint:?} exists");
            let attributes: Vec<_> = self
                .fake
                .attribute_log()
                .into_iter()
                .filter(|change| change.endpoint == endpoint)
                .collect();
            let events: Vec<_> = self
                .fake
                .event_log()
                .into_iter()
                .filter(|event| event.endpoint == endpoint)
                .collect();
            format!("{description:?}\n{attributes:?}\n{events:?}")
        }

        /// The adapter instances the supervisor runs, in order.
        fn adapters(&self) -> Vec<String> {
            self.supervisor
                .health()
                .into_iter()
                .map(|(id, _)| id.instance)
                .collect()
        }

        fn health(&self, adapter: &str) -> Health {
            self.supervisor
                .health()
                .into_iter()
                .find(|(id, _)| id.instance == adapter)
                .map(|(_, health)| health)
                .unwrap_or_else(|| panic!("adapter `{adapter}` is not supervised"))
        }

        fn configured_devices(&self) -> Vec<String> {
            self.reloader.config().devices.keys().cloned().collect()
        }

        async fn stop(self) {
            self.reloader.close().await;
            assert_eq!(self.reloader.reload(Trigger::Signal).await, None);
            self.supervisor.shutdown();
            self.run
                .await
                .expect("the supervisor task")
                .expect("orderly shutdown");
        }
    }

    fn write(path: &std::path::Path, text: &str) {
        fs::write(path, text).expect("write the configuration");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    /// Polls `probe` until it yields a value; fails after half a minute.
    async fn wait<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(value) = probe() {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} did not come true"))
    }

    fn endpoint(device: &DeviceHandle) -> EndpointId {
        device.endpoints().expect("the device is added")[0].endpoint
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|text| (*text).to_owned()).collect()
    }

    #[tokio::test]
    async fn devices_are_added_removed_and_replaced_and_other_devices_are_not_touched() {
        let start = format!(
            "{}{}{}{}{}{}{}",
            base(),
            adapter("home"),
            adapter("second"),
            device("lamp", "home", ""),
            device("porch", "home", ""),
            device("shelf", "home", ""),
            device("plug", "second", "")
        );
        let node = Node::start("devices", &start).await;
        let lamp = node.device("lamp").await;
        let porch = node.device("porch").await;
        let shelf = node.device("shelf").await;
        let plug = node.device("plug").await;
        let (lamp_endpoint, porch_endpoint, shelf_endpoint, plug_endpoint) = (
            endpoint(&lamp),
            endpoint(&porch),
            endpoint(&shelf),
            endpoint(&plug),
        );
        let shelf_before = node.trace(shelf_endpoint);
        let plug_before = node.trace(plug_endpoint);

        let report = node
            .reload(&format!(
                "{}{}{}{}{}{}{}",
                base(),
                adapter("home"),
                adapter("second"),
                device("lamp", "home", "name = \"Desk lamp\"\n"),
                device("hall", "home", ""),
                device("shelf", "home", ""),
                device("plug", "second", "")
            ))
            .await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.devices_added, strings(&["hall"]));
        assert_eq!(report.devices_removed, strings(&["porch"]));
        assert_eq!(report.devices_replaced, strings(&["lamp"]));
        assert!(report.adapters_added.is_empty() && report.adapters_removed.is_empty());
        // The MQTT adapter takes device changes while it runs: no instance was restarted.
        assert!(report.adapters_restarted.is_empty(), "{report:?}");
        assert!(report.failed.is_empty() && report.restart_required.is_empty());
        assert_eq!(
            report.message,
            "the configuration was reloaded: 1 device added, 1 device removed, 1 device replaced"
        );

        // The added device is there, the removed one is gone with its endpoint number, and
        // the changed one was replaced and kept its number.
        node.device("hall").await;
        assert!(!node.has_device("porch"));
        assert!(
            !node
                .supervisor
                .bridge()
                .reserved_endpoints()
                .contains(&porch_endpoint)
        );
        let replaced = node
            .device_where("lamp", |device| {
                device.spec().is_ok_and(|spec| spec.name == "Desk lamp")
            })
            .await;
        assert_eq!(endpoint(&replaced), lamp_endpoint);
        assert_eq!(node.configured_devices(), ["hall", "lamp", "plug", "shelf"]);

        // The unchanged device of the same adapter: the same endpoint, no report. Its adapter
        // kept running and applied the change around it.
        assert_eq!(node.trace(shelf_endpoint), shelf_before);
        assert_eq!(endpoint(&node.device("shelf").await), shelf_endpoint);
        // The device of the adapter the reload did not touch: the same.
        assert_eq!(node.trace(plug_endpoint), plug_before);
        assert_eq!(endpoint(&node.device("plug").await), plug_endpoint);
        assert_eq!(node.adapters(), ["home", "second"]);
        node.stop().await;
    }

    #[tokio::test]
    async fn adapters_are_started_stopped_and_restarted_and_unchanged_ones_are_not_touched() {
        let start = format!(
            "{}{}{}{}{}{}{}",
            base(),
            adapter("home"),
            adapter("second"),
            adapter("third"),
            device("lamp", "home", ""),
            device("plug", "second", ""),
            device("socket", "third", "")
        );
        let node = Node::start("adapters", &start).await;
        let lamp_endpoint = endpoint(&node.device("lamp").await);
        let plug_endpoint = endpoint(&node.device("plug").await);
        let socket_endpoint = endpoint(&node.device("socket").await);
        let socket_before = node.trace(socket_endpoint);

        let report = node
            .reload(&format!(
                "{}{}{}{}{}{}{}",
                base(),
                adapter("home").replace("127.0.0.1:1", "127.0.0.1:2"),
                adapter("third"),
                adapter("fourth"),
                device("lamp", "home", ""),
                device("socket", "third", ""),
                device("fan", "fourth", "")
            ))
            .await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.adapters_added, strings(&["fourth"]));
        assert_eq!(report.adapters_removed, strings(&["second"]));
        assert_eq!(report.adapters_restarted, strings(&["home"]));
        assert_eq!(report.devices_added, strings(&["fan"]));
        assert_eq!(report.devices_removed, strings(&["plug"]));
        assert!(report.devices_replaced.is_empty(), "{report:?}");

        assert_eq!(node.adapters(), ["home", "third", "fourth"]);
        node.device("fan").await;
        assert!(!node.has_device("plug"));
        assert!(
            !node
                .supervisor
                .bridge()
                .reserved_endpoints()
                .contains(&plug_endpoint)
        );
        // The device of the restarted adapter comes back under its number.
        let lamp = node.device("lamp").await;
        assert_eq!(endpoint(&lamp), lamp_endpoint);
        // The unchanged adapter and its device saw nothing.
        assert_eq!(node.trace(socket_endpoint), socket_before);
        assert_eq!(node.configured_devices(), ["fan", "lamp", "socket"]);

        // The same file again changes nothing at all.
        let lamp_before = node.trace(lamp_endpoint);
        let again = node.reloader.reload(Trigger::Api).await.unwrap();
        assert_eq!(again.outcome, Outcome::Applied);
        assert_eq!(again.trigger, Trigger::Api);
        assert_eq!(
            again.message,
            "the configuration was reloaded: no adapter or device changed"
        );
        assert!(again.adapters_restarted.is_empty(), "{again:?}");
        assert_eq!(node.trace(lamp_endpoint), lamp_before);
        assert_eq!(node.trace(socket_endpoint), socket_before);
        node.stop().await;
    }

    #[tokio::test]
    async fn an_invalid_or_unreadable_file_changes_nothing() {
        let start = format!(
            "{}{}{}",
            base(),
            adapter("home"),
            device("lamp", "home", "")
        );
        let node = Node::start("invalid", &start).await;
        let lamp_endpoint = endpoint(&node.device("lamp").await);
        let before = node.trace(lamp_endpoint);
        let running = node.reloader.config();
        assert_eq!(node.reloader.last(), None);

        // A device that names an adapter the file does not have, next to a valid new device.
        let report = node
            .reload(&format!(
                "{start}{}{}",
                device("porch", "home", ""),
                device("lost", "nowhere", "")
            ))
            .await;
        assert_eq!(report.outcome, Outcome::Invalid, "{report:?}");
        assert!(
            report.message.contains("is not valid (1 error(s))"),
            "{}",
            report.message
        );
        assert!(
            report.message.contains("the running configuration stays"),
            "{}",
            report.message
        );
        assert_eq!(report.diagnostics.len(), 1, "{report:?}");
        assert!(
            report.diagnostics[0]
                .message
                .contains("devices.lost.adapter"),
            "{report:?}"
        );
        assert!(report.devices_added.is_empty());

        // Text that is no TOML at all, and then no file.
        let report = node.reload("this is [not toml").await;
        assert_eq!(report.outcome, Outcome::Invalid, "{report:?}");
        fs::remove_file(&node.config).unwrap();
        let report = node.reloader.reload(Trigger::Signal).await.unwrap();
        assert_eq!(report.outcome, Outcome::Failed, "{report:?}");
        assert!(report.message.contains("config.toml"), "{}", report.message);
        assert_eq!(node.reloader.last(), Some(report));

        // Nothing changed: the same configuration object, the same endpoint without a report,
        // the valid device of the invalid file is not there.
        assert!(Arc::ptr_eq(&running, &node.reloader.config()));
        assert_eq!(node.trace(lamp_endpoint), before);
        assert!(!node.has_device("porch"));
        assert_eq!(node.adapters(), ["home"]);

        // A repaired file is applied.
        let report = node
            .reload(&format!("{start}{}", device("porch", "home", "")))
            .await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        node.device("porch").await;
        node.stop().await;
    }

    #[tokio::test]
    async fn restart_only_keys_are_reported_and_everything_else_is_applied() {
        let start = format!(
            "{}{}{}{}{}",
            base(),
            adapter("home"),
            adapter("second"),
            device("lamp", "home", ""),
            device("plug", "second", "")
        );
        let node = Node::start("restart-only", &start).await;
        let lamp_endpoint = endpoint(&node.device("lamp").await);
        let before = node.trace(lamp_endpoint);
        node.device("plug").await;

        let changed = format!(
            "{}\n[network]\nport = 5999\n\n[log]\nlevel = \"debug\"\n{}",
            start.replace(&PASSCODE.to_string(), "24681357"),
            device("fan", "second", "")
        );
        let report = node.reload(&changed).await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.restart_required, ["node.passcode", "network.port"]);
        assert_eq!(report.devices_added, strings(&["fan"]));
        assert!(
            report
                .message
                .ends_with("; restart required for node.passcode, network.port"),
            "{}",
            report.message
        );
        assert!(!format!("{report:?}").contains("24681357"));
        node.device("fan").await;

        // The running values stay, so the next reload still says what waits for a restart.
        let running = node.reloader.config();
        assert_eq!(running.network.port, matter_rs_config::DEFAULT_PORT);
        assert_eq!(running.node.setup, Secret::new(PASSCODE).into());
        let again = node.reloader.reload(Trigger::Signal).await.unwrap();
        assert_eq!(again.restart_required, report.restart_required);
        assert!(again.devices_added.is_empty() && again.adapters_restarted.is_empty());
        // The adapter whose devices are the same was not touched by either reload.
        assert_eq!(node.trace(lamp_endpoint), before);
        node.stop().await;
    }

    #[tokio::test]
    async fn a_reload_beyond_the_running_endpoint_limit_is_refused_as_a_whole() {
        let start = format!(
            "{}{}{}",
            base(),
            adapter("home"),
            device("lamp", "home", "")
        );
        let node = Node::start("capacity", &start).await;
        let lamp_endpoint = endpoint(&node.device("lamp").await);
        let before = node.trace(lamp_endpoint);
        let running = node.reloader.config();
        // One device: three endpoints needed, and the minimum headroom of sixteen on top.
        assert_eq!(running.node.endpoints.limit, 19);

        // Seventeen more devices need twenty endpoints. The file is valid on its own, also
        // with a higher limit written into it: the node keeps the limit it started with.
        let mut grown = start.replace("discriminator", "max_endpoints = 500\ndiscriminator");
        for index in 0..17 {
            grown.push_str(&device(&format!("extra{index}"), "home", ""));
        }
        let report = node.reload(&grown).await;
        assert_eq!(report.outcome, Outcome::Refused, "{report:?}");
        assert!(
            report.message.starts_with(
                "the new configuration needs 20 endpoints (endpoint 0, the aggregator and 18 \
                 for the devices and their parts), but the node runs with a limit of 19"
            ),
            "{}",
            report.message
        );
        assert!(report.devices_added.is_empty() && report.restart_required.is_empty());
        assert!(Arc::ptr_eq(&running, &node.reloader.config()));
        assert!(!node.has_device("extra0"));
        assert_eq!(node.trace(lamp_endpoint), before);

        // Exactly up to the limit fits.
        let mut fits = start.clone();
        for index in 0..16 {
            fits.push_str(&device(&format!("extra{index}"), "home", ""));
        }
        let report = node.reload(&fits).await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.devices_added.len(), 16);
        node.device("extra15").await;
        node.stop().await;
    }

    /// A device whose source is the adapter's own instance name passes the loader and is
    /// refused when the adapter resolves its devices: the adapter cannot be built.
    fn unusable_device(id: &str, adapter: &str) -> String {
        device(id, adapter, "").replace(&format!("lights/{id}"), &format!("bridge-{adapter}/{id}"))
    }

    #[tokio::test]
    async fn an_adapter_that_cannot_start_does_not_block_the_others() {
        let start = format!(
            "{}{}{}{}{}",
            base(),
            adapter("home"),
            adapter("second"),
            device("lamp", "home", ""),
            device("plug", "second", "")
        );
        let node = Node::start("isolation", &start).await;
        let lamp_endpoint = endpoint(&node.device("lamp").await);
        let lamp_before = node.trace(lamp_endpoint);
        node.device("plug").await;

        // A new adapter that cannot start, a running adapter that gets a device it cannot
        // serve, and next to them a new adapter and a new device that are fine.
        let report = node
            .reload(&format!(
                "{start}{}{}{}{}{}{}",
                adapter("bad"),
                unusable_device("broken", "bad"),
                unusable_device("wrong", "home"),
                adapter("good"),
                device("fan", "good", ""),
                device("socket", "second", "")
            ))
            .await;
        assert_eq!(report.outcome, Outcome::Partial, "{report:?}");
        let failed: Vec<(&str, &str)> = report
            .failed
            .iter()
            .map(|failure| (failure.subject.as_str(), failure.message.as_str()))
            .collect();
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert_eq!(failed[0].0, "adapter `bad`");
        assert!(failed[0].1.contains("device `broken`"), "{failed:?}");
        assert!(failed[0].1.ends_with("it is not started"), "{failed:?}");
        assert_eq!(failed[1].0, "adapter `home`");
        assert!(failed[1].1.contains("own instance name"), "{failed:?}");
        assert!(
            failed[1]
                .1
                .ends_with("it keeps running with its previous configuration and devices"),
            "{failed:?}"
        );
        assert!(
            report
                .message
                .contains("; not applied: adapter `bad`, adapter `home`"),
            "{}",
            report.message
        );

        // The rest was applied.
        assert_eq!(report.adapters_added, strings(&["good"]));
        assert_eq!(report.devices_added, strings(&["fan", "socket"]));
        // The running adapter that got a device took it while it ran.
        assert!(report.adapters_restarted.is_empty(), "{report:?}");
        node.device("fan").await;
        node.device("socket").await;
        assert_eq!(node.adapters(), ["home", "second", "good"]);
        // The adapter that failed its check runs on as it was, device and all.
        assert_eq!(node.trace(lamp_endpoint), lamp_before);
        assert!(!node.has_device("wrong") && !node.has_device("broken"));
        assert_eq!(node.configured_devices(), ["fan", "lamp", "plug", "socket"]);

        // What failed is tried again by the next reload, and applied once the file is right.
        let report = node
            .reload(&format!(
                "{start}{}{}{}{}{}",
                adapter("bad"),
                device("broken", "bad", ""),
                adapter("good"),
                device("fan", "good", ""),
                device("socket", "second", "")
            ))
            .await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.adapters_added, strings(&["bad"]));
        assert_eq!(report.devices_added, strings(&["broken"]));
        assert!(report.adapters_restarted.is_empty(), "{report:?}");
        node.device("broken").await;
        assert_eq!(node.trace(lamp_endpoint), lamp_before);
        node.stop().await;
    }

    #[tokio::test]
    async fn a_device_that_moves_to_another_adapter_is_handed_over() {
        let start = format!(
            "{}{}{}{}{}",
            base(),
            adapter("home"),
            adapter("second"),
            device("lamp", "home", ""),
            device("plug", "home", "")
        );
        let node = Node::start("moved", &start).await;
        node.device("lamp").await;
        node.device("plug").await;

        // The second adapter had no device; the moved one is its only one, so it fails for
        // good if the first adapter has not let go of it.
        let report = node
            .reload(&start.replace(&device("plug", "home", ""), &device("plug", "second", "")))
            .await;
        assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
        assert_eq!(report.devices_replaced, strings(&["plug"]));
        // Both adapters took their side of the move while they ran.
        assert!(report.adapters_restarted.is_empty(), "{report:?}");
        node.device("plug").await;
        node.device("lamp").await;
        // Both adapters run; the one that took the device over did not give up on it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        for adapter in ["home", "second"] {
            let health = node.health(adapter);
            assert!(
                !matches!(health, Health::Failed(_) | Health::Stopped),
                "{adapter}: {health}"
            );
        }
        assert_eq!(node.reloader.config().devices["plug"].adapter, "second");
        node.stop().await;
    }

    #[tokio::test]
    async fn reloads_run_one_at_a_time() {
        let start = format!(
            "{}{}{}",
            base(),
            adapter("home"),
            device("lamp", "home", "")
        );
        let node = Node::start("serial", &start).await;
        node.device("lamp").await;
        write(
            &node.config,
            &format!("{start}{}", device("porch", "home", "")),
        );

        let reloads: Vec<_> = (0..4)
            .map(|_| {
                let reloader = node.reloader.clone();
                tokio::spawn(async move { reloader.reload(Trigger::Signal).await })
            })
            .collect();
        let mut added = 0;
        for reload in reloads {
            let report = reload.await.unwrap().expect("the reloader is open");
            assert_eq!(report.outcome, Outcome::Applied, "{report:?}");
            added += report.devices_added.len();
        }
        // One of them applied the change; the others found nothing left to do.
        assert_eq!(added, 1);
        node.device("porch").await;
        node.stop().await;
    }
}
