//! `matter-rs run`: the service itself.
//!
//! The service loads the configuration, installs the log, and then, on a tokio runtime:
//!
//! 1. installs the stop signal handlers ([`StopSignals`]);
//! 2. opens the state directory and builds the node identity, the network settings and the
//!    attestation (the test credentials) from the configuration;
//! 3. starts the rs-matter engine (on its own thread) with the bridge role on it;
//! 4. starts the adapters on the bridge under the adapter supervisor ([`start_adapters`], the
//!    wiring point of the adapters: one instance per `[adapters.<id>]` table, each with the
//!    `[devices.<id>]` tables that name it; the supervisor tells every adapter the node's
//!    identity and commissioning state);
//! 5. pulls the node's events from the supervisor in one task and logs the node's lifecycle;
//! 6. serves the management API, if the build has it (Cargo feature `mgmt-api`) and the
//!    configuration enables it; its address is bound before the node starts, so that an
//!    address in use is a start-up error;
//! 7. reloads the configuration file on the reload signal (`SIGHUP` on Unix) and, through the
//!    management API, on request (see the `reload` module): adapters and devices that were
//!    added, removed or changed are applied to the running node, everything else waits for a
//!    restart;
//! 8. opens and closes the commissioning window of the node on `SIGUSR1` and `SIGUSR2` (Unix)
//!    and on the request of an adapter (see the `commissioning` module); on Unix it writes
//!    its process id to `matter-rs.pid` in the state directory, where `matter-rs
//!    commissioning` finds it, and removes the file at a clean stop;
//! 9. waits for a stop signal, then stops the management API, the adapters and the bridge, in
//!    that order, and drops the supervisor, which owns the bridge and so the engine. The engine flushes its deferred
//!    persistence before its thread ends, and the drop waits for that thread, so the state
//!    directory is complete when the process exits.
//!
//! A second stop signal during the shutdown ends the process at once with exit code 1, as does a
//! shutdown that takes longer than [`SHUTDOWN_TIMEOUT`].

use std::fmt;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_config::{Config, Error as ConfigError, load};
use matter_rs_engine::{
    Attestation, DirectoryStorage, NetworkConfig, NodeIdentity, PairingInfo, StopReason, Storage,
};
use matter_rs_engine_rsmatter::RsMatterEngine;
use tracing::{debug, error, info, warn};

use crate::identity::{ServiceEnvironment, node_identity};
use crate::logging::{self, LogHandle, Output};
#[cfg(feature = "role-bridge")]
use crate::reload::{Reloader, Trigger};
use crate::signals::{FabricSignal, ReloadSignal, StopSignals, WindowSignals};
use crate::{EXIT_FAILURE, error_chain};

#[cfg(all(
    feature = "role-bridge",
    any(feature = "adapter-mqtt", feature = "adapter-process")
))]
use matter_rs_adapter_api::AdapterFactory;
#[cfg(feature = "role-bridge")]
use matter_rs_adapter_api::{
    AdapterId, DeviceDefinition, Supervisor, SupervisorOptions, TokioTimer,
};
#[cfg(all(feature = "role-bridge", feature = "adapter-mqtt"))]
use matter_rs_adapter_mqtt::{MqttAdapter, resolve_devices};
#[cfg(feature = "adapter-process")]
use matter_rs_adapter_process::ProcessAdapter;
#[cfg(feature = "role-bridge")]
use matter_rs_bridge::{Bridge, BridgeEvent, Options};
#[cfg(feature = "role-bridge")]
use matter_rs_config::AdapterConfig;
#[cfg(feature = "role-bridge")]
use tokio::task::JoinHandle;

/// How long the shutdown may take before the process gives up and exits with code 1. Shorter
/// than the stop timeout of the systemd unit (20 seconds), so that the service reports the
/// failure itself instead of being killed.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

/// The storage key of the node's unique id, which the service generates once and keeps in the
/// state directory.
const UNIQUE_ID_KEY: &str = "service/unique-id";

/// A start-up error: the reason the service could not start, without any secret.
#[derive(Debug)]
pub(crate) struct StartError(String);

impl StartError {
    pub(crate) fn new(context: &str, error: &dyn std::error::Error) -> Self {
        Self(format!("{context}: {}", error_chain(error)))
    }

    /// The reason without its context: what went wrong below the first colon-separated part.
    #[cfg(feature = "role-bridge")]
    pub(crate) fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Runs the service with the configuration at `path` until a stop signal; the exit code is 0
/// after a clean stop and 1 when the service could not start or stop cleanly.
pub(crate) fn run(path: &Path) -> ExitCode {
    let loaded = match load(path, &ServiceEnvironment) {
        Ok(loaded) => loaded,
        Err(ConfigError::Invalid(report)) => {
            eprint!("{report}");
            return fail_early(&format!("{} is not valid", path.display()));
        }
        Err(error) => return fail_early(&error_chain(&error)),
    };
    let (output, log) = match logging::init(&loaded.config.log) {
        Ok(initialised) => initialised,
        Err(message) => return fail_early(&message),
    };
    for warning in loaded.report.warnings() {
        warn!("{warning}");
    }
    info!(
        version = env!("CARGO_PKG_VERSION"),
        config = %path.display(),
        "matter-rs starting"
    );

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_thread_count(std::thread::available_parallelism()))
        .enable_all()
        .thread_name("matter-rs")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return fail(
                output,
                &StartError::new("cannot start the async runtime", &error),
            );
        }
    };
    let outcome = runtime.block_on(serve(loaded.config, path, log));
    // The engine thread has been joined inside `serve` (through the supervisor's drop); nothing
    // that still runs on the runtime holds state that must reach the disk.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match outcome {
        Ok(()) => {
            info!("matter-rs stopped");
            ExitCode::SUCCESS
        }
        Err(error) => fail(output, &error),
    }
}

/// An error before the log is installed: standard error only.
/// The most tokio workers the service starts. The work is I/O bound and every worker costs heap,
/// resident memory and a malloc arena of its own, so more than a few only waste memory.
const MAX_WORKER_THREADS: usize = 4;

/// Worker threads for the runtime: the available parallelism, capped, at least one. When the
/// parallelism cannot be determined a single worker is used, the cheapest safe choice.
fn worker_thread_count(parallelism: std::io::Result<std::num::NonZeroUsize>) -> usize {
    parallelism.map_or(1, |cpus| cpus.get().min(MAX_WORKER_THREADS))
}

fn fail_early(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::from(EXIT_FAILURE)
}

/// An error after the log is installed: always in the log, and on standard error as well when
/// the log goes elsewhere.
fn fail(output: Output, error: &StartError) -> ExitCode {
    error!("{error}");
    if !output.is_stderr() {
        eprintln!("error: {error}");
    }
    ExitCode::from(EXIT_FAILURE)
}

/// The node identity of the configuration. The unique id comes from the state directory.
pub(crate) fn identity(config: &Config, unique_id: String) -> NodeIdentity {
    node_identity(&config.node, unique_id)
}

/// The network settings of the configuration.
pub(crate) fn network(config: &Config) -> NetworkConfig {
    NetworkConfig {
        interface: config.network.interface.clone(),
        ipv4: config.network.ipv4,
        ipv6: config.network.ipv6,
        port: config.network.port,
    }
}

/// Whether the node of this configuration advertises over Bluetooth, in a build that has a
/// radio to do it with. What the engine is given decides what its pairing codes name, and
/// `pairing-info`, which starts no node, goes by the same answer.
#[cfg(all(feature = "ble", target_os = "linux"))]
fn node_advertises(config: &Config) -> bool {
    config
        .bluetooth
        .as_ref()
        .is_some_and(|bluetooth| bluetooth.enabled && bluetooth.advertise)
}

/// The pairing codes of the configured node, without a running one: the QR code text names
/// Bluetooth where the node would advertise there. A running node names it only while its
/// machine has no network. This goes by the configuration alone, because the code is read
/// ahead of the time it is used, on a machine that still has its cable; a code that names
/// Bluetooth pairs over the network as well.
#[cfg(all(feature = "ble", target_os = "linux"))]
pub(crate) fn pairing_codes(
    config: &Config,
    identity: &NodeIdentity,
) -> Result<PairingInfo, matter_rs_engine_rsmatter::Error> {
    if node_advertises(config) {
        matter_rs_engine_rsmatter::pairing_info_with_bluetooth(identity)
    } else {
        matter_rs_engine_rsmatter::pairing_info_for(identity)
    }
}

/// The pairing codes of the configured node, without a running one. This build cannot
/// advertise over Bluetooth, so the QR code text names the network alone.
#[cfg(not(all(feature = "ble", target_os = "linux")))]
pub(crate) fn pairing_codes(
    _config: &Config,
    identity: &NodeIdentity,
) -> Result<PairingInfo, matter_rs_engine_rsmatter::Error> {
    matter_rs_engine_rsmatter::pairing_info_for(identity)
}

/// The engine for the configuration: sized for the endpoints the configuration allows. The
/// limit of the configuration counts endpoint 0 and the aggregator; the engine's capacity is
/// what the bridged devices may take besides the two.
pub(crate) fn engine(
    config: &Config,
    #[cfg(feature = "ble-proxy")] lent: Option<&crate::lent_radio::LentRadios>,
) -> RsMatterEngine {
    let engine = RsMatterEngine::new().with_endpoint_capacity(config.node.endpoints.bridged());
    // In controller mode the engine holds one subscription per node of the controller.
    #[cfg(feature = "role-controller")]
    let engine = if config.mode == matter_rs_config::Mode::Controller {
        engine.with_controller_subscriptions(config.controller.as_ref().map_or(
            usize::from(matter_rs_config::DEFAULT_MAX_NODES),
            |controller| controller.max_nodes,
        ))
    } else {
        engine
    };
    // The radio of this machine, where the configuration switches Bluetooth on. Giving it to
    // the engine touches nothing: the Bluetooth service is asked when a radio is needed, so
    // a machine without one starts as any other.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    let bluez = config
        .bluetooth
        .as_ref()
        .filter(|bluetooth| bluetooth.enabled)
        .map(|bluetooth| {
            let radio = matter_rs_engine_rsmatter::ble::BluezRadio::new();
            Arc::new(match &bluetooth.adapter {
                Some(adapter) => radio.with_adapter(adapter.as_str()),
                None => radio,
            })
        });
    #[cfg(all(feature = "ble", target_os = "linux"))]
    let own: Option<Arc<dyn matter_rs_engine_rsmatter::ble::Radio>> = bluez
        .clone()
        .filter(|_| config.mode == matter_rs_config::Mode::Controller)
        .map(|radio| radio as Arc<dyn matter_rs_engine_rsmatter::ble::Radio>);
    // The node itself on the air, where the configuration says so: through the same radio,
    // while its commissioning window is open and the machine has no network.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    let engine = match (&config.bluetooth, bluez) {
        (Some(bluetooth), Some(radio)) if node_advertises(config) => {
            let engine = engine.with_beacon(radio);
            // And the Wi-Fi of the machine in the hands of the commissioner that pairs
            // the node there.
            #[cfg(feature = "host-wifi")]
            let engine = match crate::host_wifi::backend(bluetooth.host_wifi) {
                Some(backend) => engine.with_host_wifi(backend),
                None => engine,
            };
            engine
        }
        _ => engine,
    };
    #[cfg(all(feature = "ble", not(target_os = "linux")))]
    let engine = match &config.bluetooth {
        Some(bluetooth) if bluetooth.advertise => {
            engine.without_beacon(matter_rs_engine::BluetoothFault::NotSupported)
        }
        _ => engine,
    };
    #[cfg(all(feature = "ble-proxy", not(all(feature = "ble", target_os = "linux"))))]
    let own: Option<Arc<dyn matter_rs_engine_rsmatter::ble::Radio>> = None;
    // The radios other machines lend, where the configuration accepts them. With a radio of
    // its own as well the controller uses both: a device is connected to through the one
    // that heard it.
    #[cfg(feature = "ble-proxy")]
    let radio = match (own, lent.map(crate::lent_radio::LentRadios::radio)) {
        (Some(own), Some(lent)) => Some(Arc::new(matter_rs_engine_rsmatter::ble::Both::new(
            own, lent,
        ))
            as Arc<dyn matter_rs_engine_rsmatter::ble::Radio>),
        (own, lent) => own.or(lent),
    };
    #[cfg(all(feature = "ble", target_os = "linux", not(feature = "ble-proxy")))]
    let radio = own;
    #[cfg(any(feature = "ble-proxy", all(feature = "ble", target_os = "linux")))]
    let engine = match radio {
        Some(radio) => engine.with_radio(radio),
        None => engine,
    };
    engine
}

/// The unique id of the node: generated once (16 random bytes in hexadecimal) and kept in the
/// state directory, so that it is stable across restarts and distinct between installations.
/// The engine derives the node's mDNS host name from it.
pub(crate) fn unique_id(storage: &dyn Storage) -> Result<String, StartError> {
    if let Some(bytes) = storage
        .load(UNIQUE_ID_KEY)
        .map_err(|error| StartError::new("cannot read the unique id", &error))?
    {
        return String::from_utf8(bytes)
            .ok()
            .filter(|id| !id.is_empty() && id.len() <= 32 && id.is_ascii())
            .ok_or_else(|| {
                StartError(format!(
                    "the stored unique id `{UNIQUE_ID_KEY}` is corrupt; remove it to get a new one"
                ))
            });
    }
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| StartError(format!("cannot generate a unique id: {error}")))?;
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    storage
        .store(UNIQUE_ID_KEY, id.as_bytes())
        .map_err(|error| StartError::new("cannot store the unique id", &error))?;
    Ok(id)
}

/// The adapters running on the bridge, under the supervisor.
///
/// This is the wiring point of the adapters: [`start_adapters`] adds one adapter instance per
/// `[adapters.<id>]` table to the supervisor through the adapter's factory, with the
/// `[devices.<id>]` tables that name the instance as its device definitions, and gives the
/// supervisor the node's identity; [`Adapters::run`] runs the supervisor, which also keeps the
/// adapters informed about the node's commissioning state, and [`Adapters::stop`] stops the
/// adapters and the bridge.
#[cfg(feature = "role-bridge")]
pub(crate) struct Adapters {
    supervisor: Supervisor,
    run: Option<JoinHandle<Result<(), matter_rs_adapter_api::Error>>>,
}

#[cfg(feature = "role-bridge")]
impl Adapters {
    /// Runs the supervisor: every adapter starts, the bridge's events are pumped.
    fn run(&mut self) {
        let supervisor = self.supervisor.clone();
        self.run = Some(tokio::spawn(async move { supervisor.run().await }));
        for (id, health) in self.supervisor.health() {
            debug!(adapter = %id, health = %health, "adapter added");
        }
    }

    /// Stops every adapter, then the bridge; the supervisor's run ends.
    async fn stop(&mut self) {
        self.supervisor.shutdown();
        match self.run.take() {
            Some(run) => match run.await {
                Ok(Ok(())) => debug!("adapters and bridge stopped"),
                Ok(Err(error)) => {
                    warn!(error = %error_chain(&error), "the supervisor did not stop cleanly");
                }
                Err(error) => warn!(%error, "the supervisor task failed"),
            },
            None => {
                if let Err(error) = self.supervisor.bridge().stop().await {
                    warn!(error = %error_chain(&error), "the bridge did not stop cleanly");
                }
            }
        }
    }
}

/// Builds a fresh adapter of one instance; the supervisor calls it before every start.
#[cfg(feature = "role-bridge")]
pub(crate) type SharedFactory = Arc<
    dyn Fn() -> Result<Box<dyn matter_rs_adapter_api::Adapter>, matter_rs_adapter_api::Error>
        + Send
        + Sync,
>;

/// One adapter instance of the configuration, checked and ready for the supervisor.
#[cfg(feature = "role-bridge")]
pub(crate) struct Prepared {
    pub(crate) id: AdapterId,
    pub(crate) definitions: Vec<DeviceDefinition>,
    /// Whether the devices of the instance come from a source of its own instead of from
    /// the configuration: a node that starts waits for them all the same.
    pub(crate) own_devices: bool,
    pub(crate) factory: SharedFactory,
}

/// Prepares the adapter instance `id` of `config` with the devices of `config` that name it
/// and `wanted` accepts: builds the adapter once and resolves its devices, so that a
/// configuration or a mapping the adapter cannot use is known before anything starts.
///
/// # Errors
///
/// The reason the instance cannot be started, without any secret.
#[cfg(feature = "role-bridge")]
#[cfg_attr(not(feature = "adapter-mqtt"), allow(unused_variables))]
pub(crate) fn prepare(
    id: &str,
    instance: &AdapterConfig,
    config: &Config,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Prepared, StartError> {
    let adapter_id = AdapterId::new(instance.kind(), id);
    match instance {
        #[cfg(feature = "adapter-mqtt")]
        AdapterConfig::Mqtt(mqtt) => {
            let definitions: Vec<DeviceDefinition> = config
                .mqtt_devices(id)
                .into_iter()
                .filter(|device| wanted(device.key.as_str()))
                .map(Into::into)
                .collect();
            MqttAdapter::build(adapter_id.clone(), mqtt.clone())
                .and_then(|_| resolve_devices(mqtt, &definitions))
                .map_err(|error| {
                    StartError::new(&format!("adapter `{id}` cannot start"), &error)
                })?;
            let (mqtt, factory_id) = (mqtt.clone(), adapter_id.clone());
            Ok(Prepared {
                id: adapter_id,
                definitions,
                own_devices: false,
                factory: Arc::new(move || MqttAdapter::build(factory_id.clone(), mqtt.clone())),
            })
        }
        #[cfg(feature = "adapter-process")]
        AdapterConfig::Process(process) => {
            // The program is not started here: whether it exists is seen when it is, and
            // then it is the health of the instance, which is tried again.
            ProcessAdapter::build(adapter_id.clone(), process.clone()).map_err(|error| {
                StartError::new(&format!("adapter `{id}` cannot start"), &error)
            })?;
            let (process, factory_id) = (process.clone(), adapter_id.clone());
            Ok(Prepared {
                id: adapter_id,
                definitions: Vec::new(),
                own_devices: true,
                factory: Arc::new(move || {
                    ProcessAdapter::build(factory_id.clone(), process.clone())
                }),
            })
        }
        #[allow(unreachable_patterns)]
        other => {
            let _ = adapter_id;
            Err(StartError(format!(
                "adapter `{id}` is of kind `{}`, which this build cannot start",
                other.kind()
            )))
        }
    }
}

/// Adds the configured adapter instances to the supervisor, each with its devices, and gives
/// the supervisor the node's identity for the adapters.
///
/// # Errors
///
/// A start-up error when an instance cannot be built: its configuration or one of its device
/// mappings is not usable. A bad configuration or mapping is a start-up error, not a failed
/// instance in the health report.
#[cfg(feature = "role-bridge")]
pub(crate) fn start_adapters(supervisor: &Supervisor, config: &Config) -> Result<(), StartError> {
    supervisor.set_node_identity(matter_rs_adapter_api::NodeIdentity {
        vendor_id: config.node.vendor_id,
        product_id: config.node.product_id,
    });
    for (id, instance) in &config.adapters {
        let prepared = prepare(id, instance, config, &|_| true)?;
        let device_count = prepared.definitions.len();
        let factory = prepared.factory;
        if prepared.own_devices {
            supervisor.add_with_own_devices(prepared.id, move || factory())
        } else {
            supervisor.add_with_devices(prepared.id, prepared.definitions, move || factory())
        }
        .map_err(|error| StartError::new(&format!("adapter `{id}` cannot be added"), &error))?;
        info!(
            adapter = id.as_str(),
            kind = instance.kind(),
            devices = device_count,
            "adapter instance added"
        );
    }
    Ok(())
}

/// The engine the bridge owns, shared with the service just long enough to read the port the
/// node bound.
#[cfg(feature = "role-bridge")]
struct SharedEngine(Arc<RsMatterEngine>);

#[cfg(feature = "role-bridge")]
impl matter_rs_engine::Engine for SharedEngine {
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: matter_rs_engine::NodeRole,
        storage: Arc<dyn Storage>,
    ) -> matter_rs_engine::BoxFuture<
        '_,
        Result<Box<dyn matter_rs_engine::Running>, matter_rs_engine::Error>,
    > {
        self.0.start(identity, network, attestation, role, storage)
    }

    fn capabilities(&self) -> matter_rs_engine::Capabilities {
        matter_rs_engine::Engine::capabilities(&*self.0)
    }
}

/// What the log says, once, when a bridge starts that nothing can put a device on.
#[cfg(feature = "role-bridge")]
const NO_DEVICE_SOURCE: &str = if cfg!(any(feature = "adapter-mqtt", feature = "adapter-process")) {
    "the bridge has no source of devices: no adapter is configured, so it has nothing to \
     bridge (configure one in an `[adapters.<id>]` section)"
} else {
    "the bridge has no source of devices: this build contains no adapter, so it has nothing \
     to bridge (build it with an adapter feature such as `adapter-mqtt`)"
};

/// Whether the node is a bridge that no device can ever appear on: no adapter is configured
/// (a build without any adapter cannot have one) and it is not in controller mode, where the
/// devices of the controller are a source of their own.
#[cfg(feature = "role-bridge")]
fn has_no_device_source(config: &Config) -> bool {
    #[cfg(feature = "role-controller")]
    if config.mode == matter_rs_config::Mode::Controller {
        return false;
    }
    config.adapters.is_empty()
}

/// Starts the node and runs it until a stop signal. `path` is the configuration file the
/// configuration was loaded from; the management API shows and writes it.
#[cfg_attr(not(feature = "mgmt-api"), allow(unused_variables))]
async fn serve(config: Config, path: &Path, log: LogHandle) -> Result<(), StartError> {
    let signals = StopSignals::install()
        .map_err(|error| StartError::new("cannot install the signal handlers", &error))?;
    // The reload signal is handled from here on as well: by default it would end the process.
    let reload = ReloadSignal::install()
        .map_err(|error| StartError::new("cannot install the signal handlers", &error))?;
    // So are the signals of the commissioning window, which would end the process as well.
    let window = WindowSignals::install()
        .map_err(|error| StartError::new("cannot install the signal handlers", &error))?;

    // Asks for the fabrics of the node. By default it does nothing, so it only has to be
    // installed before the PID file lets a command find the service.
    let fabrics = FabricSignal::install()
        .map_err(|error| StartError::new("cannot install the signal handlers", &error))?;

    #[cfg(feature = "role-bridge")]
    {
        if config.bridge.as_ref().is_some_and(|bridge| bridge.enabled) {
            let signals = Signals {
                stop: signals,
                reload,
                window,
                fabrics,
            };
            return serve_bridge(config, path, log, signals).await;
        }
        Err(StartError(String::from(
            "no role is enabled: add a `[bridge]` section to the configuration (or set \
             `bridge.enabled = true`)",
        )))
    }
    #[cfg(not(feature = "role-bridge"))]
    {
        let _ = (config, log, signals, reload, window, fabrics);
        Err(StartError(String::from(
            "this binary contains no role; build it with the Cargo feature `role-bridge`",
        )))
    }
}

/// The signal handlers of the service.
#[cfg(feature = "role-bridge")]
struct Signals {
    stop: StopSignals,
    reload: ReloadSignal,
    window: WindowSignals,
    fabrics: FabricSignal,
}

#[cfg(feature = "role-bridge")]
#[cfg_attr(not(feature = "mgmt-api"), allow(unused_variables))]
async fn serve_bridge(
    config: Config,
    path: &Path,
    log: LogHandle,
    signals: Signals,
) -> Result<(), StartError> {
    let Signals {
        stop: mut signals,
        mut reload,
        mut window,
        fabrics: mut fabrics_asked,
    } = signals;
    // The management API's address is bound first: an address in use stops the start before
    // the node exists.
    #[cfg(feature = "mgmt-api")]
    let management = crate::management::bind(&config).await?;

    let no_device_source = has_no_device_source(&config);
    let state_dir = config.state.dir.clone();
    let storage: Arc<dyn Storage> =
        Arc::new(DirectoryStorage::open(&state_dir).map_err(|error| {
            StartError::new(
                &format!("cannot open the state directory {}", state_dir.display()),
                &error,
            )
        })?);
    let identity = identity(&config, unique_id(&*storage)?);
    #[cfg(feature = "role-controller")]
    let own_unique_id = identity.unique_id.clone();
    let network = network(&config);
    // The radios other machines lend: one hub for the engine, which uses it as its radio,
    // the management API, where the machines connect, and the controller, which lets them
    // in.
    #[cfg(feature = "ble-proxy")]
    let lent = crate::lent_radio::LentRadios::configured(&config);
    let engine = engine(
        &config,
        #[cfg(feature = "ble-proxy")]
        lent.as_ref(),
    );
    // Updates of the service itself: the node is an OTA requestor only when the
    // configuration asks for it and the update helper is switched on. Otherwise the node
    // is what it always was.
    #[cfg(feature = "self-update")]
    let self_update_plan = crate::self_update::Plan::at_start(&config.self_update, &state_dir);
    #[cfg(feature = "self-update")]
    let engine = if self_update_plan.takes_updates() {
        engine.taking_updates()
    } else {
        engine
    };
    let engine = Arc::new(engine);
    let endpoints = config.node.endpoints;
    info!(
        needed = endpoints.needed,
        limit = endpoints.limit,
        headroom = endpoints.headroom(),
        source = if endpoints.configured {
            "node.max_endpoints"
        } else {
            "derived from the configured devices"
        },
        "endpoint capacity"
    );
    let bridge = Bridge::start_with(
        Box::new(SharedEngine(Arc::clone(&engine))),
        identity,
        network,
        config.node.attestation.clone(),
        Arc::clone(&storage),
        Options {
            timer: Some(Arc::new(TokioTimer)),
            ..Options::default()
        },
    )
    .await
    .map_err(|error| StartError::new("the node did not start", &error))?;
    // The port the node bound: the configured one, or the one the system assigned for port 0.
    // The handle is released at once, so that the bridge owns the engine alone again and its
    // drop joins the engine thread where the shutdown expects it.
    let port = engine.local_port();
    // The running node as one that takes updates: not a handle to the engine, so the
    // bridge still owns it alone.
    #[cfg(feature = "self-update")]
    let own_updates = engine.own_updates();
    // In controller mode the engine is needed once more, to start the controller on the
    // node; that handle is released before the bridge is dropped, too.
    #[cfg(feature = "role-controller")]
    let controller_engine =
        (config.mode == matter_rs_config::Mode::Controller).then(|| Arc::clone(&engine));
    drop(engine);
    // From here on the service can be found and asked for a commissioning window. The file
    // is removed when this function returns, however it does.
    #[cfg(unix)]
    let _pid_file = match crate::commissioning::files::PidFile::create(&state_dir) {
        Ok((pid_file, note)) => {
            if let Some(note) = note {
                warn!("{note}");
            }
            Some(pid_file)
        }
        Err(error) => {
            warn!(
                %error,
                state_dir = %state_dir.display(),
                "the PID file cannot be written; `matter-rs commissioning` will not find the \
                 service (the signals still work)"
            );
            None
        }
    };

    let mut adapters = Adapters {
        supervisor: Supervisor::new(bridge, SupervisorOptions::default()),
        run: None,
    };
    // The adapters ask for a commissioning window through this host; their requests are
    // served by the loop below, one at a time, next to the ones that come by signal.
    let (commissioning_host, mut window_requests) = crate::commissioning::channel();
    adapters
        .supervisor
        .set_commissioning_host(Arc::<crate::commissioning::Host>::clone(
            &commissioning_host,
        ));
    let window_end = crate::commissioning::WindowEnd::default();
    // In controller mode the adapters also see the devices the node controls: the picture
    // is there before the first adapter starts and is filled by the controller. The parts
    // the operator switched on are bridged on by a built-in adapter, a consumer of the same
    // picture.
    #[cfg(feature = "role-controller")]
    let outcomes = Arc::new(crate::controller::outcome::Outcomes::with_limit(
        config.node.endpoints.limit,
    ));
    #[cfg(feature = "role-controller")]
    let controlled = controller_engine.as_ref().map(|_| {
        let hub = matter_rs_adapter_api::controlled::ControlledHub::new();
        adapters.supervisor.set_controlled(Arc::clone(&hub));
        if let Err(error) =
            adapters
                .supervisor
                .add_built_in(crate::controller::bridged::adapter_id(), {
                    let outcomes = Arc::clone(&outcomes);
                    move || {
                        Ok(Box::new(crate::controller::bridged::BridgedNodes {
                            outcomes: Arc::clone(&outcomes),
                        }))
                    }
                })
        {
            warn!(
                error = %error_chain(&error),
                "the parts of controlled devices cannot be bridged on"
            );
        }
        hub
    });
    // The update of a device and the update of the service itself take turns.
    #[cfg(any(feature = "self-update", feature = "role-controller"))]
    let update_turn = crate::update_turn::Turn::default();
    // The adapters show the updates of the service where the configuration asks for them, and
    // may start one where it says so. What there is to show is known once the node runs.
    #[cfg(feature = "self-update")]
    let update_hub = config.self_update.enabled.then(|| {
        let hub = matter_rs_adapter_api::ServiceUpdateHub::new(config.self_update.mqtt_start);
        adapters.supervisor.set_service_updates(Arc::clone(&hub));
        hub
    });
    if let Err(error) = start_adapters(&adapters.supervisor, &config) {
        let _ = adapters.supervisor.bridge().stop().await;
        #[cfg(feature = "role-controller")]
        drop(controller_engine);
        drop_adapters(adapters).await;
        return Err(error);
    }
    adapters.run();
    let mut events = tokio::spawn(pump_events(adapters.supervisor.clone(), window_end.clone()));
    // The controller starts on the running node. It cannot stop the start: one that fails
    // says why to whoever asks, and the bridge runs.
    #[cfg(feature = "role-controller")]
    let controller = match controller_engine {
        Some(engine) => {
            let outward = crate::controller::Outward {
                hub: controlled
                    .unwrap_or_else(matter_rs_adapter_api::controlled::ControlledHub::new),
                own_unique_id: own_unique_id.clone(),
                outcomes: Arc::clone(&outcomes),
            };
            Some(
                crate::controller::start(
                    engine,
                    &config,
                    Arc::clone(&storage),
                    &state_dir,
                    outward,
                    #[cfg(feature = "ble-proxy")]
                    lent.clone(),
                    update_turn.clone(),
                )
                .await,
            )
        }
        None => None,
    };
    // The node runs and its state is loaded: a helper that watches this version is told so,
    // and the updates of the service begin where the node takes them.
    #[cfg(feature = "self-update")]
    let self_updates = Arc::new(self_update_plan.begin(
        &config.self_update,
        &state_dir,
        own_updates.map(|own| {
            Arc::new(OwnNode {
                own,
                supervisor: adapters.supervisor.clone(),
            }) as Arc<dyn crate::self_update::Node>
        }),
        update_turn,
        update_hub.clone(),
    ));
    #[cfg(feature = "self-update")]
    if let Some(hub) = update_hub {
        crate::self_update::outward::serve(&self_updates, &hub);
    }
    #[cfg(all(feature = "role-controller", unix))]
    let control_socket = controller.as_ref().and_then(|controller| {
        match crate::control::socket::Socket::bind(&state_dir, controller.service()) {
            Ok(socket) => {
                info!(
                    path = %crate::control::socket::path_in(&state_dir).display(),
                    "control socket listening"
                );
                Some(socket)
            }
            Err(error) => {
                warn!(
                    %error,
                    state_dir = %state_dir.display(),
                    "the control socket cannot be created; `matter-rs nodes` will not reach \
                     the controller"
                );
                None
            }
        }
    });
    // What the node does about being paired over Bluetooth, for whoever asks the
    // controller for its state; and said once when the Wi-Fi of the machine was asked for
    // and cannot be set up.
    #[cfg(feature = "ble")]
    if let Some(probe) = crate::pairing_state::Probe::configured(&config, &adapters.supervisor) {
        #[cfg(feature = "host-wifi")]
        probe.warn_at_start();
        if let Some(controller) = &controller {
            controller.service().report_pairing(probe);
        }
    }
    let fabrics = Arc::new(crate::fabrics::NodeFabrics::new(
        storage,
        #[cfg(feature = "role-controller")]
        controller.as_ref().map(crate::controller::Started::service),
    ));
    let knows_code = config.node.setup.passcode().is_some();
    let reloader = Reloader::new(adapters.supervisor.clone(), config, path, Some(log));
    #[cfg(feature = "mgmt-api")]
    let management = management.map(|server| {
        crate::management::start(
            server,
            adapters.supervisor.clone(),
            reloader.clone(),
            path,
            crate::management::NodeWindow {
                host: commissioning_host,
                end: window_end.clone(),
            },
            Arc::clone(&fabrics),
            #[cfg(feature = "role-controller")]
            controller.as_ref().map(crate::controller::Started::service),
            #[cfg(feature = "ble-proxy")]
            lent.clone(),
            #[cfg(feature = "self-update")]
            Arc::clone(&self_updates),
        )
    });

    // Said before the ready line, once: the node runs, but nothing will appear on it.
    if no_device_source {
        warn!("{NO_DEVICE_SOURCE}");
    }
    match adapters.supervisor.bridge().commissioning_state().await {
        Ok(state) => {
            info!(
                port,
                state_dir = %state_dir.display(),
                commissioned = state.commissioned,
                window = ?state.window,
                "node is running"
            );
            if !state.commissioned {
                if knows_code {
                    info!(
                        "the node is not commissioned yet; `matter-rs pairing-info` prints the \
                         pairing codes"
                    );
                } else {
                    info!(
                        "the node is not commissioned yet; it has the verifier of its passcode \
                         and cannot show the pairing codes, which are where the passcode was made"
                    );
                }
            }
        }
        Err(error) => warn!(error = %error_chain(&error), "commissioning state unknown"),
    }

    let signal = loop {
        tokio::select! {
            signal = signals.next() => break signal,
            () = reload.next() => {
                // A task of its own, so that a stop signal is not held up by a reload.
                let reloader = reloader.clone();
                tokio::spawn(async move { reloader.reload(Trigger::Signal).await });
            }
            signal = window.next() => {
                #[cfg(unix)]
                crate::commissioning::on_signal(
                    adapters.supervisor.bridge(),
                    &state_dir,
                    signal,
                    &window_end,
                )
                .await;
                #[cfg(not(unix))]
                let _ = signal;
            }
            () = fabrics_asked.next() => {
                #[cfg(unix)]
                crate::fabrics::files::on_signal(
                    &fabrics,
                    adapters.supervisor.bridge(),
                    &state_dir,
                )
                .await;
                // The same signal announces a request of `matter-rs self-update`.
                #[cfg(all(feature = "self-update", unix))]
                crate::self_update::request::on_signal(&self_updates, &state_dir).await;
            }
            Some(request) = window_requests.recv() => {
                request.serve(adapters.supervisor.bridge(), &window_end).await;
            }
            ended = &mut events => {
                // The node stopped on its own: the engine failed.
                let reason = match ended {
                    Ok(StopReason::Failed(reason)) => reason,
                    Ok(other) => format!("{other:?}"),
                    Err(error) => format!("the event task ended: {error}"),
                };
                #[cfg(feature = "ble-proxy")]
                if let Some(lent) = &lent {
                    lent.shut_down();
                }
                #[cfg(feature = "mgmt-api")]
                if let Some(management) = management {
                    management.stop().await;
                }
                #[cfg(feature = "self-update")]
                self_updates.stop().await;
                #[cfg(feature = "role-controller")]
                if let Some(controller) = controller {
                    controller.stop().await;
                }
                #[cfg(all(feature = "role-controller", unix))]
                if let Some(socket) = control_socket {
                    socket.stop().await;
                }
                reloader.close().await;
                drop(reloader);
                adapters.stop().await;
                drop_adapters(adapters).await;
                return Err(StartError(format!("the node stopped unexpectedly: {reason}")));
            }
        }
    };
    // No commissioning request is served from here on; an adapter that still asks is refused
    // instead of left waiting.
    drop(window_requests);
    // A second signal ends the process at once. The handlers stay installed, so a signal that
    // arrives before this task first runs is not lost.
    tokio::spawn(async move {
        let second = signals.next().await;
        error!(
            signal = second,
            "second stop signal during the shutdown, exiting without a clean stop"
        );
        std::process::exit(i32::from(EXIT_FAILURE));
    });
    info!(signal, "stop signal received, shutting down");

    let shutdown = async move {
        // The machines that lend their radio are let go first: their connections are the
        // one thing the management API would wait for, and a commissioning that runs over
        // one of them ends with a named error instead of a timeout.
        #[cfg(feature = "ble-proxy")]
        if let Some(lent) = &lent {
            lent.shut_down();
        }
        // The API reads from the supervisor and the bridge, so it stops before them.
        #[cfg(feature = "mgmt-api")]
        if let Some(management) = management {
            management.stop().await;
        }
        // The updates of the service itself end what they ask or fetch and let go of the
        // node; an image that is with the update helper stays there.
        #[cfg(feature = "self-update")]
        self_updates.stop().await;
        // The controller stops while the node still runs: a commissioning in progress is
        // cancelled, removals in flight are ended and the registry is written before the
        // engine goes. Whoever asks it meanwhile is told that the service is stopping. The
        // control socket stops after it, so that a command line that follows a commissioning
        // is told how it ended before its connection is closed.
        #[cfg(feature = "role-controller")]
        if let Some(controller) = controller {
            controller.stop().await;
        }
        #[cfg(all(feature = "role-controller", unix))]
        if let Some(socket) = control_socket {
            socket.stop().await;
        }
        // The adapters are asked to stop first, so that a reload that is under way ends
        // quickly; it is waited for, and no further one begins.
        adapters.supervisor.shutdown();
        reloader.close().await;
        drop(reloader);
        adapters.stop().await;
        match events.await {
            Ok(reason) => debug!(?reason, "event stream ended"),
            Err(error) => warn!(%error, "the event task failed"),
        }
        drop_adapters(adapters).await;
    };
    tokio::time::timeout(SHUTDOWN_TIMEOUT, shutdown)
        .await
        .map_err(|_| {
            StartError(format!(
                "the shutdown did not finish within {} seconds",
                SHUTDOWN_TIMEOUT.as_secs()
            ))
        })
}

/// The running node for the updates of the service itself: the side of the engine that takes
/// updates, and the fabrics as the bridge reads them.
#[cfg(feature = "self-update")]
struct OwnNode {
    own: matter_rs_engine_rsmatter::OwnUpdates,
    supervisor: Supervisor,
}

#[cfg(feature = "self-update")]
impl crate::self_update::Node for OwnNode {
    fn side(&self) -> &dyn matter_rs_engine::SelfUpdate {
        self.own.side()
    }

    fn next_signal(
        &self,
    ) -> matter_rs_engine::BoxFuture<'_, Result<matter_rs_engine::Event, matter_rs_engine::Error>>
    {
        self.own.next_signal()
    }

    fn fabrics(
        &self,
    ) -> matter_rs_engine::BoxFuture<
        '_,
        Result<Vec<matter_rs_engine::FabricInfo>, matter_rs_engine::Error>,
    > {
        Box::pin(async move {
            self.supervisor
                .bridge()
                .fabrics()
                .await
                .map_err(|error| match error {
                    matter_rs_bridge::Error::Engine(error) => error,
                    // Reading the fabrics fails in no other way; a bridge that cannot
                    // answer is as good as one that stopped.
                    _ => matter_rs_engine::Error::NotRunning,
                })
        })
    }
}

/// Drops the last reference to the supervisor, and with it the bridge, on a blocking thread.
/// The bridge owns the engine, and dropping the rs-matter engine stops a node that still runs
/// and joins the engine thread after its persistence has flushed; the service waits for that
/// before it exits.
#[cfg(feature = "role-bridge")]
async fn drop_adapters(adapters: Adapters) {
    if let Err(error) = tokio::task::spawn_blocking(move || drop(adapters)).await {
        warn!(%error, "joining the engine thread failed");
    }
}

/// Pulls the node's events from the supervisor until the node stops and returns why it stopped.
/// Device commands never arrive here: the supervisor routes them to the adapters, and it passes
/// every change of the commissioning state or the fabrics on to them itself.
#[cfg(feature = "role-bridge")]
async fn pump_events(
    supervisor: Supervisor,
    window_end: crate::commissioning::WindowEnd,
) -> StopReason {
    let events = supervisor.events();
    loop {
        match events.next().await {
            Some(BridgeEvent::CommissioningChanged(state)) => {
                info!(
                    commissioned = state.commissioned,
                    window = ?state.window,
                    "commissioning state changed"
                );
                window_end.settle(supervisor.bridge()).await;
            }
            Some(BridgeEvent::FabricAdded(fabric)) => {
                info!(
                    fabric = fabric.index.raw(),
                    vendor_id = fabric.vendor_id.raw(),
                    label = fabric.label.as_str(),
                    "joined a fabric"
                );
            }
            Some(BridgeEvent::FabricRemoved(index)) => {
                info!(fabric = index.raw(), "left a fabric");
            }
            Some(BridgeEvent::Stopped(reason)) => {
                info!(?reason, "node stopped");
                return reason;
            }
            Some(other) => debug!(?other, "bridge event"),
            None => return StopReason::Failed(String::from("the event stream ended")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::worker_thread_count;
    use std::num::NonZeroUsize;

    #[test]
    fn worker_thread_count_is_capped_and_never_zero() {
        let cpus = |n| Ok(NonZeroUsize::new(n).expect("non-zero"));
        assert_eq!(worker_thread_count(cpus(1)), 1);
        assert_eq!(worker_thread_count(cpus(2)), 2);
        assert_eq!(worker_thread_count(cpus(4)), 4);
        assert_eq!(worker_thread_count(cpus(24)), 4);
        let failed = Err(std::io::Error::other("unknown"));
        assert_eq!(worker_thread_count(failed), 1);
    }

    use matter_rs_config::{ConfigSource, SystemEnvironment, load_source};
    use matter_rs_engine::{Engine, MemoryStorage, Storage};

    use super::{UNIQUE_ID_KEY, engine, unique_id};

    /// The endpoint capacity the engine reports for a configuration text.
    fn engine_capacity(text: &str) -> Option<usize> {
        let source = ConfigSource {
            name: "config.toml",
            text,
            directory: None,
            mode: None,
        };
        let loaded = load_source(&source, &SystemEnvironment).expect("the configuration loads");
        engine(
            &loaded.config,
            #[cfg(feature = "ble-proxy")]
            None,
        )
        .capabilities()
        .max_endpoints
    }

    const NODE: &str =
        "[node]\npasscode = 73914826\ndiscriminator = 2049\n[state]\ndir = \"state\"\n";

    #[test]
    fn engine_capacity_follows_the_configuration() {
        // No devices: the minimum headroom of 16 endpoints for devices added later.
        assert_eq!(engine_capacity(NODE), Some(16));
        // `max_endpoints` counts endpoint 0 and the aggregator, the engine's capacity does not.
        let limited = NODE.replace(
            "discriminator = 2049",
            "discriminator = 2049\nmax_endpoints = 300",
        );
        assert_eq!(engine_capacity(&limited), Some(298));
    }

    /// In controller mode the engine has room for the parts that are bridged on as well.
    #[cfg(feature = "role-controller")]
    #[test]
    fn engine_capacity_in_controller_mode_has_room_for_bridged_on_parts() {
        let controller = format!("mode = \"controller\"\n{NODE}[bridge]\n");
        assert_eq!(engine_capacity(&controller), Some(16 + 32));
    }

    /// A single device and a composed one with two parts need four endpoints besides the two
    /// fixed ones; the derived limit adds the minimum headroom.
    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn engine_capacity_counts_the_configured_devices_and_parts() {
        let text = format!(
            "{NODE}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"x/lamp\" }}\n\n\
             [devices.strip]\nadapter = \"home\"\n\
             parts = [{{ kind = \"on-off-plug-in-unit\" }}, {{ kind = \"on-off-plug-in-unit\" }}]\n\
             mapping = {{ source = \"x/strip\", parts = [{{ prefix = \"left\" }}, {{ prefix = \"right\" }}] }}\n"
        );
        assert_eq!(engine_capacity(&text), Some(4 + 16));
    }

    #[test]
    fn unique_id_is_generated_once_and_kept() {
        let storage = MemoryStorage::new();
        let first = unique_id(&storage).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(unique_id(&storage).unwrap(), first);
        assert_ne!(unique_id(&MemoryStorage::new()).unwrap(), first);
    }

    #[test]
    fn corrupt_unique_id_is_a_start_up_error() {
        let storage = MemoryStorage::new();
        storage.store(UNIQUE_ID_KEY, &[0xFF, 0xFE]).unwrap();
        let error = unique_id(&storage).unwrap_err();
        assert!(error.to_string().contains("corrupt"), "{error}");
    }
}
