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

use matter_rs_adapter_api::{NodeState, Supervisor, WindowDuration};
use matter_rs_bridge::{Bridge, DeviceKey, DeviceSpec, PartSpec};
use matter_rs_config::{Config, DeviceConfig, Environment};
use matter_rs_engine::BoxFuture;
use matter_rs_mgmt_api::{
    AdapterStatus, Device, DevicePart, FabricConfirmation, FabricRefusal, FabricRefusalKind,
    ManagementSource, Pairing, PairingCode, ReloadFailure, ReloadReport, ReloadResult, Server,
    Status, Unavailable, WindowRefusal,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::commissioning::{Action, Host, Outcome as WindowOutcome, Route, WindowEnd, max_fabrics};
use crate::error_chain;
use crate::fabrics::NodeFabrics;
use crate::identity::ServiceEnvironment;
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

/// The commissioning window of the node: how it is asked for, and until when it is open.
pub(crate) struct NodeWindow {
    pub(crate) host: Arc<Host>,
    pub(crate) end: WindowEnd,
}

impl NodeWindow {
    /// Opens the window of the node behind `bridge`; whether it replaced one. The request is
    /// the one of the adapters and goes the same way. A node without a free place for a
    /// fabric is not asked: nobody could join through its window.
    async fn open(&self, bridge: &Bridge, duration: WindowDuration) -> Result<bool, WindowRefusal> {
        if let (Some(look), Some(max_fabrics)) = (self.end.look(bridge).await, max_fabrics(bridge))
            && look.fabrics >= max_fabrics
        {
            info!(
                route = "api",
                fabrics = look.fabrics,
                max_fabrics,
                "the commissioning window was not opened: no place for a further fabric"
            );
            return Err(WindowRefusal::NoFreePlace {
                fabrics: look.fabrics,
                max_fabrics,
            });
        }
        self.host
            .request(Route::Api, Action::Open(duration))
            .await
            .map(|outcome| matches!(outcome, WindowOutcome::Opened { replaced: true, .. }))
            .map_err(WindowRefusal::Unavailable)
    }

    /// Closes the window; whether one was open.
    async fn close(&self) -> Result<bool, Unavailable> {
        self.host
            .request(Route::Api, Action::Close)
            .await
            .map(|outcome| outcome == WindowOutcome::Closed)
            .map_err(Unavailable)
    }
}

/// Serves the management API over the running node.
#[allow(clippy::too_many_arguments)] // The parts of the service, each of which the API shows.
pub(crate) fn start(
    server: Server,
    supervisor: Supervisor,
    reloader: Reloader,
    path: &Path,
    window: NodeWindow,
    fabrics: Arc<NodeFabrics>,
    #[cfg(feature = "role-controller")] controller: Option<crate::controller::ControllerService>,
    #[cfg(feature = "ble-proxy")] lent: Option<crate::lent_radio::LentRadios>,
    #[cfg(feature = "self-update")] self_updates: Arc<crate::self_update::SelfUpdates>,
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
            "the management API has no token: local clients can read; the pairing codes, the \
             commissioning window, writing the configuration and reloading it are closed"
        );
    }
    let source = Arc::new(ServiceSource {
        supervisor,
        reloader,
        path: path.to_owned(),
        window,
        fabrics,
        #[cfg(feature = "role-controller")]
        controller,
        #[cfg(feature = "ble-proxy")]
        lent,
        #[cfg(feature = "self-update")]
        self_updates,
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
    window: NodeWindow,
    fabrics: Arc<NodeFabrics>,
    /// The controller; `None` in bridge mode.
    #[cfg(feature = "role-controller")]
    controller: Option<crate::controller::ControllerService>,
    /// The radios other machines lend; `None` where the configuration accepts none.
    #[cfg(feature = "ble-proxy")]
    lent: Option<crate::lent_radio::LentRadios>,
    /// The updates of the service itself.
    #[cfg(feature = "self-update")]
    self_updates: Arc<crate::self_update::SelfUpdates>,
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

/// A fabric of the node as the management API carries it.
fn node_fabric(entry: crate::fabrics::Entry) -> matter_rs_mgmt_api::NodeFabric {
    matter_rs_mgmt_api::NodeFabric {
        fabric_index: entry.fabric_index,
        vendor_id: entry.vendor_id,
        vendor_name: crate::fabrics::vendor_name(entry.vendor_id),
        fabric_id: entry.fabric_id,
        label: entry.label,
        ours: entry.ours,
    }
}

/// A refusal about the fabrics as the management API carries it.
fn fabric_refusal(refusal: crate::fabrics::Refusal) -> FabricRefusal {
    use crate::fabrics::RefusalKind;
    FabricRefusal {
        kind: match refusal.kind {
            RefusalKind::NotConfirmed => FabricRefusalKind::NotConfirmed,
            RefusalKind::Unknown => FabricRefusalKind::Unknown,
            RefusalKind::Changed => FabricRefusalKind::Changed,
            RefusalKind::Own => FabricRefusalKind::Own,
            RefusalKind::Unavailable => FabricRefusalKind::Unavailable,
        },
        message: refusal.message,
    }
}

impl ManagementSource for ServiceSource {
    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<matter_rs_mgmt_api::NodeFabric>, FabricRefusal>> {
        Box::pin(async move {
            self.fabrics
                .list(self.supervisor.bridge())
                .await
                .map(|entries| entries.into_iter().map(node_fabric).collect())
                .map_err(fabric_refusal)
        })
    }

    fn remove_fabric(
        &self,
        fabric_index: u8,
        confirmation: Option<FabricConfirmation>,
    ) -> BoxFuture<'_, Result<matter_rs_mgmt_api::NodeFabric, FabricRefusal>> {
        Box::pin(async move {
            let confirmation = confirmation.map(|ids| crate::fabrics::Confirmation {
                vendor_id: ids.vendor_id,
                fabric_id: ids.fabric_id,
            });
            self.fabrics
                .remove(
                    self.supervisor.bridge(),
                    fabric_index,
                    confirmation,
                    crate::fabrics::Route::Api,
                )
                .await
                .map(node_fabric)
                .map_err(fabric_refusal)
        })
    }

    #[cfg(feature = "ble")]
    fn bluetooth_pairing(&self) -> BoxFuture<'_, Option<matter_rs_mgmt_api::BluetoothPairing>> {
        Box::pin(async move {
            let probe =
                crate::pairing_state::Probe::configured(&self.reloader.config(), &self.supervisor)?;
            probe
                .read()
                .await
                .map(|state| matter_rs_mgmt_api::BluetoothPairing {
                    advertising: state.advertising,
                    advertising_reason: state.advertising_reason,
                    host_wifi: state.host_wifi,
                    host_wifi_fault: state.host_wifi_fault,
                    host_wifi_message: state.host_wifi_message,
                    missing_rights: state.missing_rights,
                })
        })
    }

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
            let bridge = self.supervisor.bridge();
            // Read from the node itself, so that an answer that follows a request for the
            // window shows what the request did.
            let look = self.window.end.look(bridge).await;
            Pairing {
                discriminator: config.node.discriminator,
                vendor_id: config.node.vendor_id,
                product_id: config.node.product_id,
                state: look.map(|look| NodeState {
                    commissioned: look.commissioned,
                    window_open: look.window.is_some(),
                    fabric_count: look.fabrics,
                }),
                window: look.and_then(|look| look.window),
                window_seconds_left: look.and_then(|look| look.seconds_left),
                max_fabrics: max_fabrics(bridge),
                code_known: config.node.setup.passcode().is_some(),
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

    fn open_window(&self, duration: WindowDuration) -> BoxFuture<'_, Result<bool, WindowRefusal>> {
        Box::pin(self.window.open(self.supervisor.bridge(), duration))
    }

    fn close_window(&self) -> BoxFuture<'_, Result<bool, Unavailable>> {
        Box::pin(self.window.close())
    }

    /// A configuration is checked with the engine the service runs on, as at a start.
    fn environment(&self) -> &dyn Environment {
        &ServiceEnvironment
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

    #[cfg(feature = "ble-proxy")]
    fn lent_radios(&self) -> Option<matter_rs_ble_proxy::Hub> {
        self.lent.as_ref().map(|lent| lent.hub().clone())
    }

    /// The operations are those of `matter-rs self-update`: the same requests, served by
    /// the same part of the service.
    #[cfg(feature = "self-update")]
    fn self_update(
        &self,
        op: &'static str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> BoxFuture<'_, Result<serde_json::Value, matter_rs_mgmt_api::SelfUpdateFailure>> {
        Box::pin(async move {
            let result = match crate::self_update::request_from(op, &arguments) {
                Ok(request) => self.self_updates.call(request).await,
                Err(refusal) => Err(refusal),
            };
            result.map_err(|refusal| matter_rs_mgmt_api::SelfUpdateFailure {
                code: String::from(refusal.kind.code()),
                message: refusal.message,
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

#[cfg(test)]
mod tests {
    use matter_rs_adapter_api::WindowDuration;
    use matter_rs_engine::testing::FakeEngine;
    use matter_rs_engine::{
        Capabilities, CommissioningState, FabricIndex, FabricInfo, VendorId, Window,
    };
    use matter_rs_mgmt_api::{Unavailable, WindowRefusal};

    use super::NodeWindow;
    use crate::commissioning::tests::bridge;
    use crate::commissioning::{WindowEnd, channel};

    fn fabric(index: u8) -> FabricInfo {
        FabricInfo {
            index: FabricIndex::new(index),
            vendor_id: VendorId::new(0xFFF1),
            fabric_id: u64::from(index),
            node_id: 1,
            label: String::from("Home"),
        }
    }

    /// The API opens and closes the window through the loop of the service, up to the last
    /// place the engine has, and is refused with that reason after it. A window that is open
    /// then stays as it is.
    #[tokio::test]
    async fn the_window_opens_while_the_node_has_a_free_place() {
        let fake = FakeEngine::with_capabilities(Capabilities {
            max_fabrics: Some(2),
            ..Capabilities::unbounded()
        });
        let bridge = bridge(&fake).await;
        let (host, mut requests) = channel();
        let end = WindowEnd::default();
        let window = NodeWindow {
            host,
            end: end.clone(),
        };
        let asked = async {
            assert_eq!(window.close().await, Ok(true));
            fake.add_fabric(fabric(1)).unwrap();
            assert_eq!(window.close().await, Ok(false));
            let duration = WindowDuration::from_seconds(300).unwrap();
            assert_eq!(window.open(&bridge, duration).await, Ok(false));
            assert_eq!(window.open(&bridge, duration).await, Ok(true));

            // The commissioning closed the window, and a controller opened one again.
            fake.add_fabric(fabric(2)).unwrap();
            fake.set_commissioning_state(CommissioningState {
                commissioned: true,
                window: Some(Window::Enhanced),
            })
            .unwrap();
            assert_eq!(
                window.open(&bridge, duration).await,
                Err(WindowRefusal::NoFreePlace {
                    fabrics: 2,
                    max_fabrics: 2
                })
            );
            let look = end.look(&bridge).await.expect("the node runs");
            assert_eq!(look.window, Some(Window::Enhanced));
            assert_eq!(window.close().await, Ok(true));
        };
        tokio::select! {
            () = asked => {}
            () = async {
                while let Some(request) = requests.recv().await {
                    request.serve(&bridge, &end).await;
                }
            } => unreachable!("the host keeps the channel open"),
        }

        // The service left its loop.
        drop(requests);
        assert_eq!(
            window.close().await,
            Err(Unavailable(String::from("the service is stopping")))
        );
        bridge.stop().await.unwrap();
    }
}
