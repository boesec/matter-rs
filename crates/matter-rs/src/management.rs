//! The management API of the running service (Cargo feature `mgmt-api`).
//!
//! The service binds the API's address before the node starts, so that an address in use is a
//! start-up error, and serves it once the adapters run: the API reads the node's state and the
//! adapters' health from the supervisor, the devices from the loaded configuration and the
//! bridge, and the configuration file from the path the service was started with. It runs as
//! one task on the service's runtime and is stopped before the adapters and the bridge.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::Supervisor;
use matter_rs_bridge::DeviceKey;
use matter_rs_config::Config;
use matter_rs_engine::BoxFuture;
use matter_rs_mgmt_api::{
    AdapterStatus, Device, DevicePart, ManagementSource, Pairing, PairingCode, Server, Status,
    Unavailable,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::error_chain;
use crate::service::StartError;

/// How long the API gets to finish the requests in flight when the service stops.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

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
    config: Arc<Config>,
    path: &Path,
) -> Running {
    info!(
        address = %server.local_addr(),
        token = server.has_token(),
        "management API listening"
    );
    if !server.has_token() {
        info!(
            "the management API has no token: local clients can read, the pairing codes and \
             writing the configuration are closed"
        );
    }
    let source = Arc::new(ServiceSource {
        supervisor,
        config,
        path: path.to_owned(),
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
/// configuration the service runs with, and the configuration file.
struct ServiceSource {
    supervisor: Supervisor,
    config: Arc<Config>,
    path: PathBuf,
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
                    .map(|(id, health)| AdapterStatus { id, health })
                    .collect(),
                reload: None,
            }
        })
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        Box::pin(async move {
            self.config
                .devices
                .iter()
                .map(|(id, device)| Device {
                    key: id.clone(),
                    name: device.name.clone(),
                    parts: device
                        .parts
                        .iter()
                        .map(|part| DevicePart {
                            kind: String::from(part.kind.name()),
                            label: part.label.clone(),
                        })
                        .collect(),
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
            Pairing {
                discriminator: self.config.node.discriminator,
                vendor_id: self.config.node.vendor_id,
                product_id: self.config.node.product_id,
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
}
