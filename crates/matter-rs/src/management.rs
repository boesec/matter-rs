//! The management API of the running service (Cargo feature `mgmt-api`).
//!
//! The service binds the API's address before the node starts, so that an address in use is a
//! start-up error, and serves it once the adapters run: the API reads the node's state and the
//! adapters' health from the supervisor, the devices from the configuration the service runs
//! with and the bridge, and the configuration file from the path the service was started with;
//! a reload asked for through the API goes to the service's reloader. It runs as
//! one task on the service's runtime and is stopped before the adapters and the bridge.
//!
//! With the Cargo feature `ui` the API also serves the web UI under `/` on the same address.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::Supervisor;
use matter_rs_bridge::{DeviceKey, DeviceSpec, PartSpec};
use matter_rs_config::{Config, DeviceConfig};
use matter_rs_engine::BoxFuture;
use matter_rs_mgmt_api::{
    AdapterStatus, Device, DevicePart, ManagementSource, Pairing, PairingCode, ReloadFailure,
    ReloadReport, ReloadResult, Server, Status, Unavailable,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::error_chain;
use crate::reload::{Outcome, Reloader, Report, Trigger};
use crate::service::StartError;

/// How long the API gets to finish the requests in flight when the service stops.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// The parts of a configured device as the API lists them. Those of a split device carry the
/// name controllers show, as the bridge itself derives it ([`DeviceSpec::part_name`]).
fn device_parts(id: &str, device: &DeviceConfig) -> Vec<DevicePart> {
    // The configuration accepts valid keys only; were one not, its parts would have no name.
    let spec = DeviceKey::new(id).ok().map(|key| DeviceSpec {
        key,
        name: device.name.clone(),
        parts: device
            .parts
            .iter()
            .map(|part| {
                let mut spec = PartSpec::new(part.kind);
                spec.label.clone_from(&part.label);
                spec.name.clone_from(&part.name);
                spec
            })
            .collect(),
        layout: device.layout,
    });
    let split = spec.filter(DeviceSpec::is_split);
    (0..)
        .zip(&device.parts)
        .map(|(index, part)| DevicePart {
            kind: String::from(part.kind.name()),
            label: part.label.clone(),
            name: split.as_ref().and_then(|spec| spec.part_name(index)),
        })
        .collect()
}

/// Binds the management API's address if the configuration enables the API.
///
/// # Errors
///
/// A start-up error when the address cannot be bound.
pub(crate) async fn bind(config: &Config) -> Result<Option<Server>, StartError> {
    let Some(management) = &config.management else {
        return Ok(None);
    };
    if !management.enabled {
        debug!("the management API is configured but not enabled");
        return Ok(None);
    }
    let server = Server::bind(management.listen, management.token.clone())
        .await
        .map_err(|error| StartError::new("the management API cannot start", &error))?;
    // The web UI is the management API's static site: same address, same gate.
    #[cfg(feature = "ui")]
    let server = server.with_site(matter_rs_ui::site());
    Ok(Some(server))
}

/// The management API while it is served.
pub(crate) struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

/// Serves the management API over the running node.
pub(crate) fn start(
    server: Server,
    supervisor: Supervisor,
    reloader: Reloader,
    path: &Path,
    #[cfg(feature = "role-controller")] controller: Option<crate::controller::ControllerService>,
) -> Running {
    info!(
        address = %server.local_addr(),
        token = server.has_token(),
        "management API listening"
    );
    #[cfg(feature = "ui")]
    info!(
        "web UI served by the management API at http://{}/",
        server.local_addr()
    );
    if !server.has_token() {
        info!(
            "the management API has no token: local clients can read; the pairing codes, writing \
             the configuration and reloading it are closed"
        );
    }
    let source = Arc::new(ServiceSource {
        supervisor,
        reloader,
        path: path.to_owned(),
        #[cfg(feature = "role-controller")]
        controller,
    });
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let shutdown = async move {
            // A dropped sender stops the server as well.
            let _ = stopped.await;
        };
        // The API is optional: when it fails the node keeps running.
        match server.serve(source, shutdown).await {
            Ok(()) => debug!("management API stopped"),
            Err(error) => error!(error = %error_chain(&error), "the management API failed"),
        }
    });
    Running { stop, task }
}

impl Running {
    /// Stops the API: no new connections, the requests in flight get a moment to finish.
    pub(crate) async fn stop(self) {
        let _ = self.stop.send(());
        let mut task = self.task;
        if tokio::time::timeout(STOP_TIMEOUT, &mut task).await.is_err() {
            warn!("the management API did not stop in time and was aborted");
            task.abort();
        }
    }
}

/// What the management API serves: the supervisor's view of the node and the adapters, the
/// configuration the service runs with (the reloader keeps it current), and the configuration
/// file.
struct ServiceSource {
    supervisor: Supervisor,
    reloader: Reloader,
    path: PathBuf,
    /// The controller; `None` in bridge mode.
    #[cfg(feature = "role-controller")]
    controller: Option<crate::controller::ControllerService>,
}

/// A reload report as the management API carries it.
fn reload_report(report: Report) -> ReloadReport {
    ReloadReport {
        time: report.time,
        trigger: String::from(report.trigger.name()),
        result: match report.outcome {
            Outcome::Applied => ReloadResult::Applied,
            Outcome::Partial => ReloadResult::Partial,
            Outcome::Invalid => ReloadResult::Invalid,
            Outcome::Refused => ReloadResult::Refused,
            Outcome::Failed => ReloadResult::Failed,
        },
        message: report.message,
        restart_required: report
            .restart_required
            .into_iter()
            .map(String::from)
            .collect(),
        adapters_added: report.adapters_added,
        adapters_removed: report.adapters_removed,
        adapters_restarted: report.adapters_restarted,
        devices_added: report.devices_added,
        devices_removed: report.devices_removed,
        devices_replaced: report.devices_replaced,
        failed: report
            .failed
            .into_iter()
            .map(|failure| ReloadFailure {
                subject: failure.subject,
                message: failure.message,
            })
            .collect(),
        diagnostics: report.diagnostics,
    }
}

/// Whether the service itself put this adapter under the supervisor.
#[cfg(feature = "role-controller")]
fn built_in(id: &matter_rs_adapter_api::AdapterId) -> bool {
    *id == crate::controller::bridged::adapter_id()
}

#[cfg(not(feature = "role-controller"))]
fn built_in(_id: &matter_rs_adapter_api::AdapterId) -> bool {
    false
}

impl ManagementSource for ServiceSource {
    fn status(&self) -> BoxFuture<'_, Status> {
        Box::pin(async move {
            Status {
                version: String::from(env!("CARGO_PKG_VERSION")),
                node: self.supervisor.node().state().current(),
                adapters: self
                    .supervisor
                    .health()
                    .into_iter()
                    // The adapters of the configuration. What the service runs under the
                    // supervisor for itself is no adapter the operator set up.
                    .filter(|(id, _)| !built_in(id))
                    .map(|(id, health)| AdapterStatus { id, health })
                    .collect(),
                reload: self.reloader.last().map(reload_report),
            }
        })
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        Box::pin(async move {
            let config: Arc<Config> = self.reloader.config();
            config
                .devices
                .iter()
                .map(|(id, device)| Device {
                    key: id.clone(),
                    name: device.name.clone(),
                    parts: device_parts(id, device),
                    layout: device.layout.name(),
                    adapter: device.adapter.clone(),
                    // A device is on the bridge once its adapter has added it; until then
                    // nothing is known about its reachability.
                    reachable: DeviceKey::new(id.as_str())
                        .ok()
                        .and_then(|key| self.supervisor.bridge().device(&key))
                        .map(|handle| handle.is_reachable()),
                })
                .collect()
        })
    }

    fn pairing(&self) -> BoxFuture<'_, Pairing> {
        Box::pin(async move {
            // The node's identity is fixed at start: a reload never changes it.
            let config = self.reloader.config();
            Pairing {
                discriminator: config.node.discriminator,
                vendor_id: config.node.vendor_id,
                product_id: config.node.product_id,
                state: self.supervisor.node().state().current(),
            }
        })
    }

    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
        Box::pin(async move {
            self.supervisor
                .bridge()
                .pairing_info()
                .await
                .map(|info| PairingCode {
                    qr_payload: info.qr_text,
                    manual_code: info.manual_code,
                })
                .map_err(|error| Unavailable(error_chain(&error)))
        })
    }

    fn config_path(&self) -> &Path {
        &self.path
    }

    #[cfg(feature = "role-controller")]
    fn controller_summary(&self) -> Option<matter_rs_mgmt_api::ControllerSummary> {
        self.controller.as_ref().map(|controller| {
            let (state, reason) = controller.summary();
            matter_rs_mgmt_api::ControllerSummary {
                state: String::from(state),
                reason,
            }
        })
    }

    /// The controller's operations are those of the control socket: the same requests, read
    /// by the same code and served by the same service.
    #[cfg(feature = "role-controller")]
    fn controller(
        &self,
        op: &'static str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> BoxFuture<'_, Result<serde_json::Value, matter_rs_mgmt_api::ControllerFailure>> {
        use crate::control::protocol::{ErrorCode, Failure, request_from};
        Box::pin(async move {
            let result = match &self.controller {
                None => Err(Failure::new(
                    ErrorCode::NotControllerMode,
                    "the service runs in bridge mode: set `mode = \"controller\"` in the \
                     configuration and restart it to run the controller",
                )),
                Some(controller) => match request_from(op, &arguments) {
                    Ok(request) => controller.call(request).await,
                    Err(failure) => Err(failure),
                },
            };
            result.map_err(|failure| matter_rs_mgmt_api::ControllerFailure {
                code: String::from(failure.code.name()),
                message: failure.message,
                details: failure.details,
            })
        })
    }

    fn reload(&self) -> BoxFuture<'_, Result<ReloadReport, Unavailable>> {
        Box::pin(async move {
            self.reloader
                .reload(Trigger::Api)
                .await
                .map(reload_report)
                .ok_or_else(|| Unavailable(String::from("the service is stopping")))
        })
    }
}
