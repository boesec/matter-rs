//! The supervisor: runs adapter instances in isolation on tokio.
//!
//! The supervisor owns the bridge and every adapter instance of the product. Each adapter runs in
//! its own tokio task, so a panic, an error or a hang in one adapter never reaches another: a
//! failed adapter's devices are marked unreachable at once, the failure is logged, and the
//! adapter is rebuilt through its factory and restarted with exponential backoff. One task pumps
//! the bridge's events: commands are routed to the adapter that owns the device, everything else
//! (commissioning, fabrics, the stop) is published on [`Supervisor::events`].
//!
//! A device an adapter added in confirm mode
//! ([`DeviceOptions::confirm_commands`](matter_rs_bridge::DeviceOptions::confirm_commands))
//! waits for its adapter's confirmation of every typed command. The supervisor answers such a
//! command `Failure` at once, with a log line, when the device is unreachable or its adapter does
//! not run, so that the client does not wait for the response timeout of a command nobody can
//! confirm.
//!
//! The supervisor also keeps the adapters informed about the node: every context offers the
//! node's identity (set by the host with [`Supervisor::set_node_identity`]) and its
//! commissioning state, which the supervisor reads from the bridge when the run starts and again
//! after every commissioning or fabric event; and every context of an instance offers the device
//! definitions the instance was added with ([`Supervisor::add_with_devices`]). A host that lets
//! adapters open and close the node's commissioning window says so with
//! [`Supervisor::set_commissioning_host`].
//!
//! The set of adapters can change while the supervisor runs, which is how a host applies a
//! reloaded configuration: [`Supervisor::start_adapter`] adds and starts an instance,
//! [`Supervisor::stop_adapter`] stops one and forgets its devices,
//! [`Supervisor::restart_adapter`] starts one again from a new factory, and
//! [`Supervisor::update_devices`] changes the devices of one. None of them touches another
//! instance or its devices.
//!
//! The devices of a run, and the added and changed devices of a change handed to a running
//! adapter, are each one batch: the supervisor reserves their endpoint numbers on the bridge
//! ([`Bridge::reserve_numbers`]) before the adapter sees them, so that the numbering is written
//! once per batch instead of once per added device.
//!
//! A commissioned node that starts is silent until the bridge is told that its devices are
//! there ([`Bridge::devices_ready`]): a controller that is shown only some of them may take the
//! others for removed. The supervisor tells it as soon as every adapter with device definitions
//! (or with devices of its own, [`Supervisor::add_with_own_devices`]) has either said that it is
//! through with them
//! ([`DeviceRegistrar::all_added`](crate::DeviceRegistrar::all_added)) or ended for good (an
//! unusable configuration, or a run that returned). An adapter that failed and is started again
//! is still waited for, because its devices are still missing. None of this holds the node back
//! for longer than [`SupervisorOptions::devices_timeout`]: then the log says what is missing,
//! and the node answers with the devices there are.
//!
//! This is the one library crate on the product side that spawns tasks; the contract itself
//! stays runtime-neutral.

use std::any::Any;
use std::boxed::Box;
use std::future::Future;
use std::pin::Pin;
use std::string::{String, ToString};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use std::vec::Vec;

use matter_rs_bridge::{Bridge, BridgeEvent, CommandEvent, DeviceCommand, DeviceKey, Timer};
use matter_rs_engine::{BoxFuture, Status};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, sleep, timeout};

use crate::adapter::Adapter;
use crate::commissioning::{CommissioningHost, HostCell};
use crate::context::{AdapterContext, Devices, FirstPass, Ownership, Placement, Push, RunState};
use crate::definition::{DeviceChange, DeviceDefinition};
use crate::error::Error;
use crate::health::Health;
use crate::id::AdapterId;
use crate::node::{NodeCell, NodeIdentity, NodeInfo, NodeState};
use crate::service_update::{ServiceUpdateCell, ServiceUpdateHub};
use crate::statistics::{AdapterCounts, NodeCounts, ServiceStatistics};

/// How long a commissioned node that starts may stay silent, by default, because its configured
/// devices are not all added yet.
///
/// Adding takes milliseconds per device, so this is reached only when an adapter hangs or keeps
/// failing before it has added its devices. It is long enough for a slow board with hundreds of
/// devices and for four restarts of a failing adapter.
pub const DEFAULT_DEVICES_TIMEOUT: Duration = Duration::from_secs(30);

/// How many missing devices the log names per adapter when the node starts without them.
const NAMED_MISSING: usize = 10;

/// How the supervisor restarts, stops and buffers. Start from [`Default`] and override what
/// differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorOptions {
    /// The delay before the first restart of a failed adapter; every further failure doubles it.
    pub initial_backoff: Duration,
    /// The longest delay between restarts.
    pub max_backoff: Duration,
    /// How long an adapter must have run for its next failure to count as the first again.
    pub healthy_after: Duration,
    /// How long an adapter has to return after it was asked to stop before it is aborted.
    pub stop_timeout: Duration,
    /// How many commands may wait for one adapter; further commands are answered `Busy`.
    pub command_capacity: usize,
    /// How many node events may wait on [`Supervisor::events`]; further events are dropped with
    /// a log line.
    pub event_capacity: usize,
    /// How long after the start of [`Supervisor::run`] a commissioned node may stay silent
    /// because adapters have not added their configured devices yet
    /// ([`DEFAULT_DEVICES_TIMEOUT`]).
    pub devices_timeout: Duration,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(5 * 60),
            healthy_after: Duration::from_secs(10 * 60),
            stop_timeout: Duration::from_secs(10),
            command_capacity: 256,
            event_capacity: 64,
            devices_timeout: DEFAULT_DEVICES_TIMEOUT,
        }
    }
}

/// Builds a fresh instance of an adapter; called before every start.
pub type Factory = Box<dyn Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync>;

/// How [`Supervisor::update_devices`] brought a changed device list to an adapter instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceUpdate {
    /// The running adapter takes device changes
    /// ([`DeviceRegistrar::watch_definitions`](crate::DeviceRegistrar::watch_definitions)) and
    /// was handed the change: the devices the change does not name were not touched.
    Live,
    /// The adapter does not take device changes while it runs, or did not run: it was stopped
    /// and starts again with the new list. Every device of the instance is unreachable until
    /// the new run has added it again. Before the supervisor runs, nothing is restarted: the
    /// first start uses the new list.
    Restarted,
}

/// Runs adapters on a bridge; see the module documentation.
///
/// Cloning gives another handle on the same supervisor, so that one task can
/// [`run`](Self::run) it while another asks for [`health`](Self::health) or calls
/// [`shutdown`](Self::shutdown).
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    bridge: Arc<Bridge>,
    /// When the supervisor was made, which the host does once its node runs.
    started: std::time::Instant,
    options: SupervisorOptions,
    ownership: Arc<Ownership>,
    /// Which adapters are through with adding their configured devices.
    first_pass: Arc<FirstPass>,
    /// The adapter instances, in the order they were added.
    slots: Mutex<Vec<Arc<Slot>>>,
    /// The number of the next slot. Numbers are never reused: the ownership table names an
    /// adapter by its number.
    next_slot: AtomicUsize,
    /// Held while the set of adapters or the devices of one change at run time, so that two
    /// such changes never interleave.
    changing: tokio::sync::Mutex<()>,
    shutdown: watch::Sender<bool>,
    events_tx: mpsc::Sender<BridgeEvent>,
    events_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<BridgeEvent>>>,
    running: AtomicBool,
    node: Arc<NodeCell>,
    /// The host's control of the commissioning window, for the adapters.
    commissioning: Arc<HostCell>,
    /// What the host says about updates of the service, for the adapters.
    service_updates: Arc<ServiceUpdateCell>,
    /// The devices the product controls itself, for the adapters; empty without a controller.
    #[cfg(feature = "role-controller")]
    controlled: Arc<crate::controlled::HubCell>,
    /// Raised by the event pump when the node's commissioning state may have changed.
    node_changed: Notify,
}

/// Where the devices of an adapter instance come from, and whether the operator knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// An instance of the configuration; its definitions name its devices.
    Configured,
    /// An instance of the configuration that has devices from before a restart which no
    /// definition names.
    OwnDevices,
    /// A part of the service itself, with devices of its own like
    /// [`OwnDevices`](Self::OwnDevices).
    BuiltIn,
}

struct Slot {
    index: usize,
    id: AdapterId,
    origin: Origin,
    setup: Mutex<Setup>,
    state: Mutex<SlotState>,
    /// Asks the supervising task of this slot to stop its adapter and end.
    stop: watch::Sender<bool>,
    /// The supervising task, while one exists.
    task: Mutex<Option<JoinHandle<()>>>,
}

/// What the next start of an adapter uses.
#[derive(Clone)]
struct Setup {
    factory: Arc<dyn Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync>,
    definitions: Arc<[DeviceDefinition]>,
}

enum SlotState {
    /// Not started yet.
    Idle,
    /// A run is active; the adapter reports its health through the run state.
    Running(Arc<RunState>),
    /// Failed; waiting for the next attempt.
    Restarting { attempt: u32, next_in: Duration },
    /// Given up: the configuration is unusable.
    Failed(String),
    /// Ended, by shutdown or on its own.
    Stopped,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Slot {
    fn set_state(&self, state: SlotState) {
        *lock(&self.state) = state;
    }

    fn setup(&self) -> Setup {
        lock(&self.setup).clone()
    }

    fn running(&self) -> Option<Arc<RunState>> {
        match &*lock(&self.state) {
            SlotState::Running(run) => Some(Arc::clone(run)),
            _ => None,
        }
    }

    fn health(&self) -> Health {
        match &*lock(&self.state) {
            SlotState::Idle => Health::Starting,
            SlotState::Running(run) => run.health(),
            SlotState::Restarting { attempt, next_in } => Health::Restarting {
                attempt: *attempt,
                next_in: *next_in,
            },
            SlotState::Failed(reason) => Health::Failed(reason.clone()),
            SlotState::Stopped => Health::Stopped,
        }
    }
}

impl core::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Supervisor")
            .field("options", &self.inner.options)
            .field("adapters", &self.health())
            .finish_non_exhaustive()
    }
}

impl Supervisor {
    /// A supervisor for `bridge`. Adapters are added with [`add`](Self::add), then
    /// [`run`](Self::run) starts them.
    #[must_use]
    pub fn new(bridge: Bridge, options: SupervisorOptions) -> Self {
        let (shutdown, _) = watch::channel(false);
        let (events_tx, events_rx) = mpsc::channel(options.event_capacity.max(1));
        Self {
            inner: Arc::new(Inner {
                bridge: Arc::new(bridge),
                started: std::time::Instant::now(),
                options,
                ownership: Ownership::new(),
                first_pass: FirstPass::new(),
                slots: Mutex::new(Vec::new()),
                next_slot: AtomicUsize::new(0),
                changing: tokio::sync::Mutex::new(()),
                shutdown,
                events_tx,
                events_rx: Arc::new(tokio::sync::Mutex::new(events_rx)),
                running: AtomicBool::new(false),
                node: NodeCell::new(),
                commissioning: HostCell::new(),
                service_updates: ServiceUpdateCell::new(),
                #[cfg(feature = "role-controller")]
                controlled: crate::controlled::HubCell::new(),
                node_changed: Notify::new(),
            }),
        }
    }

    /// The bridge the adapters feed.
    #[must_use]
    pub fn bridge(&self) -> &Bridge {
        &self.inner.bridge
    }

    /// Adds an adapter instance without device definitions; see
    /// [`add_with_devices`](Self::add_with_devices).
    ///
    /// # Errors
    ///
    /// As [`add_with_devices`](Self::add_with_devices).
    pub fn add<F>(&self, id: AdapterId, factory: F) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        self.add_with_devices(id, Vec::new(), factory)
    }

    /// Adds an adapter instance with the devices the configuration defines for it. `factory`
    /// builds the instance before every start, so that a restart begins from a fresh instance;
    /// for an adapter crate that is a call of its
    /// [`AdapterFactory::build`](crate::AdapterFactory::build) with the instance's config.
    /// Every run gets the same `definitions` through
    /// [`DeviceRegistrar::definitions`](crate::DeviceRegistrar::definitions).
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when an adapter with this id is added already; [`Error::Internal`]
    /// when the supervisor runs already ([`start_adapter`](Self::start_adapter) adds an
    /// instance to a running supervisor).
    pub fn add_with_devices<F>(
        &self,
        id: AdapterId,
        definitions: Vec<DeviceDefinition>,
        factory: F,
    ) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        if self.inner.running.load(Ordering::SeqCst) {
            return Err(Error::Internal(String::from(
                "adapters are added before the supervisor runs",
            )));
        }
        self.inner
            .add_slot(id, definitions, Origin::Configured, Arc::new(factory))
            .map(|_| ())
    }

    /// Adds an adapter instance that knows devices from before a restart from a source of its
    /// own instead of from definitions, such as the one that bridges on what a controller
    /// holds. A commissioned node that starts waits for its
    /// [`all_added`](crate::DeviceRegistrar::all_added) as it does for an adapter with
    /// definitions; an adapter added with [`add`](Self::add) is not waited for.
    ///
    /// # Errors
    ///
    /// As [`add_with_devices`](Self::add_with_devices).
    pub fn add_with_own_devices<F>(&self, id: AdapterId, factory: F) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        self.add_undefined(id, Origin::OwnDevices, Arc::new(factory))
    }

    /// Adds a part of the service itself that is an adapter to the supervisor, but none the
    /// operator set up: as [`add_with_own_devices`](Self::add_with_own_devices), and not
    /// counted among the adapters of [`statistics`](Self::statistics).
    ///
    /// # Errors
    ///
    /// As [`add_with_devices`](Self::add_with_devices).
    pub fn add_built_in<F>(&self, id: AdapterId, factory: F) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        self.add_undefined(id, Origin::BuiltIn, Arc::new(factory))
    }

    /// Adds an instance that has no definitions and devices of its own.
    fn add_undefined(
        &self,
        id: AdapterId,
        origin: Origin,
        factory: Arc<dyn Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync>,
    ) -> Result<(), Error> {
        if self.inner.running.load(Ordering::SeqCst) {
            return Err(Error::Internal(String::from(
                "adapters are added before the supervisor runs",
            )));
        }
        self.inner
            .add_slot(id, Vec::new(), origin, factory)
            .map(|_| ())
    }

    /// Adds an adapter instance while the supervisor runs, and starts it. Before
    /// [`run`](Self::run) this is [`add_with_devices`](Self::add_with_devices).
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when an adapter with this id is added already; [`Error::Internal`]
    /// when the supervisor is shutting down.
    pub async fn start_adapter<F>(
        &self,
        id: AdapterId,
        definitions: Vec<DeviceDefinition>,
        factory: F,
    ) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        let inner = &self.inner;
        let _changing = inner.changing.lock().await;
        let slot = inner.add_slot(id, definitions, Origin::Configured, Arc::new(factory))?;
        if !inner.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        let launched = inner.launch(&slot);
        if launched.is_err() {
            inner.drop_slot(&slot);
        }
        launched
    }

    /// Stops an adapter instance and takes it out of the supervisor: the adapter is asked to
    /// stop and aborted after the stop timeout, then every device it owns is forgotten (its
    /// endpoints are removed, its endpoint numbers released, its persisted values deleted). The
    /// instance no longer shows in [`health`](Self::health). Other instances and their devices
    /// are not touched.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when no adapter has this id. The first error of the bridge when a
    /// device cannot be forgotten; the adapter is stopped and removed all the same, and the
    /// other devices are forgotten.
    pub async fn stop_adapter(&self, id: &AdapterId) -> Result<(), Error> {
        let inner = &self.inner;
        let _changing = inner.changing.lock().await;
        let slot = inner.find(id)?;
        inner.halt(&slot).await;
        let keys = inner.ownership.keys_of(slot.index);
        let forgotten = inner.forget(&slot, &keys).await;
        inner.drop_slot(&slot);
        log::info!("adapter {id} removed");
        forgotten
    }

    /// Starts an adapter instance again from a new factory and with new device definitions:
    /// the configuration of the instance changed. The running adapter is asked to stop and
    /// aborted after the stop timeout, its devices are marked unreachable, the devices in
    /// `removed` are forgotten, and a fresh adapter starts. A device that stays keeps its
    /// endpoint numbers when the new run adds it again. Other instances and their devices are
    /// not touched.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when no adapter has this id; [`Error::Internal`] when the supervisor
    /// is shutting down. The first error of the bridge when a device cannot be forgotten; the
    /// adapter is restarted all the same.
    pub async fn restart_adapter<F>(
        &self,
        id: &AdapterId,
        definitions: Vec<DeviceDefinition>,
        removed: &[DeviceKey],
        factory: F,
    ) -> Result<(), Error>
    where
        F: Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static,
    {
        let inner = &self.inner;
        let _changing = inner.changing.lock().await;
        let slot = inner.find(id)?;
        *lock(&slot.setup) = Setup {
            factory: Arc::new(factory),
            definitions: Arc::from(definitions),
        };
        inner.restart(&slot, removed).await
    }

    /// Changes the devices of an adapter instance whose own configuration stays as it is.
    /// `definitions` is the new list for the instance and `change` what differs from the list
    /// the instance has.
    ///
    /// The devices in `change.removed` are forgotten. An adapter that takes device changes
    /// while it runs
    /// ([`DeviceRegistrar::watch_definitions`](crate::DeviceRegistrar::watch_definitions)) is
    /// then handed the change, and its other devices are not touched
    /// ([`DeviceUpdate::Live`]). Any other adapter is stopped and started again with the new
    /// list ([`DeviceUpdate::Restarted`]). Other instances and their devices are not touched
    /// either way.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when no adapter has this id; [`Error::Internal`] when the supervisor
    /// is shutting down. The first error of the bridge when a device cannot be forgotten; the
    /// change is applied all the same.
    pub async fn update_devices(
        &self,
        id: &AdapterId,
        definitions: Vec<DeviceDefinition>,
        change: DeviceChange,
    ) -> Result<DeviceUpdate, Error> {
        let inner = &self.inner;
        let _changing = inner.changing.lock().await;
        let slot = inner.find(id)?;
        let definitions: Arc<[DeviceDefinition]> = Arc::from(definitions);
        // The list of the next start first: a run that begins from here on has it. Should the
        // adapter fail and start again right now, the new run may see the change a second
        // time; adding a device again replaces it, so that costs a report and nothing else.
        lock(&slot.setup).definitions = Arc::clone(&definitions);
        let removed = change.removed.clone();
        let live = match slot.running() {
            Some(run) => {
                let forgotten = inner.forget(&slot, &removed).await;
                inner.reserve_numbers(&slot, change.added.iter().chain(&change.changed));
                match run.push_device_change(definitions, change) {
                    Ok(()) => Some(forgotten),
                    Err(_) => None,
                }
            }
            None => None,
        };
        match live {
            Some(forgotten) => {
                log::info!("adapter {id} takes its changed devices while it runs");
                forgotten.map(|()| DeviceUpdate::Live)
            }
            None => inner
                .restart(&slot, &removed)
                .await
                .map(|()| DeviceUpdate::Restarted),
        }
    }

    /// Sets the identity the node announces; every adapter context reports it through
    /// [`NodeInfo::identity`].
    pub fn set_node_identity(&self, identity: NodeIdentity) {
        self.inner.node.set_identity(identity);
    }

    /// Lets the adapters open and close the node's commissioning window through `host`; every
    /// adapter context then offers it as
    /// [`AdapterContext::commissioning`](crate::AdapterContext::commissioning), also the
    /// contexts of adapters that run already. Without a host the adapters' requests are
    /// refused.
    ///
    /// The supervisor keeps `host` for as long as it lives. A host that holds a handle on the
    /// supervisor in turn would keep it, and with it the bridge and the engine, alive for
    /// ever; a host passes the requests to whoever owns the supervisor instead (a channel).
    pub fn set_commissioning_host(&self, host: Arc<dyn CommissioningHost>) {
        self.inner.commissioning.set(Some(host));
    }

    /// Shows the adapters the updates of the service itself: every adapter context that is
    /// made from now on has them as
    /// [`AdapterContext::service_updates`](crate::AdapterContext::service_updates). The host
    /// feeds `hub`; without one the contexts have none.
    pub fn set_service_updates(&self, hub: Arc<ServiceUpdateHub>) {
        self.inner.service_updates.set(hub);
    }

    /// Offers the adapters the devices the product controls itself: every adapter context
    /// then has them as [`AdapterContext::controlled`](crate::AdapterContext::controlled),
    /// also the contexts of adapters that run already. The host feeds `hub`; without one the
    /// contexts have no controlled devices.
    #[cfg(feature = "role-controller")]
    pub fn set_controlled(&self, hub: Arc<crate::controlled::ControlledHub>) {
        self.inner.controlled.set(Some(hub));
    }

    /// The node as the adapters see it: its identity and its commissioning state.
    #[must_use]
    pub fn node(&self) -> NodeInfo {
        NodeInfo::new(Arc::clone(&self.inner.node))
    }

    /// The node's events that are not commands: commissioning changes, fabrics, the stop.
    ///
    /// Every call returns a handle on the same stream; an event is delivered to one reader.
    #[must_use]
    pub fn events(&self) -> EventStream {
        EventStream {
            receiver: Arc::clone(&self.inner.events_rx),
        }
    }

    /// The health of every adapter, in the order they were added: what the adapter reports
    /// while it runs, what the supervisor observes otherwise.
    #[must_use]
    pub fn health(&self) -> Vec<(AdapterId, Health)> {
        lock(&self.inner.slots)
            .iter()
            .map(|slot| (slot.id.clone(), slot.health()))
            .collect()
    }

    /// What the service counts about itself right now; the adapters get the same through
    /// [`AdapterContext::statistics`](crate::AdapterContext::statistics).
    #[must_use]
    pub fn statistics(&self) -> ServiceStatistics {
        self.inner.statistics()
    }

    /// Asks the supervisor to stop: [`run`](Self::run) then shuts the adapters down, aborts
    /// those that do not return within the stop timeout, and stops the bridge.
    pub fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }

    /// Runs the adapters and the bridge's event pump until [`shutdown`](Self::shutdown) is
    /// called or the bridge stops on its own.
    ///
    /// Shutdown is orderly: every adapter's context signals shutdown, each adapter gets the stop
    /// timeout to return and is aborted otherwise, then the bridge is stopped; its stop event is
    /// the last one on [`events`](Self::events).
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when the supervisor runs already or ran before; the bridge's error
    /// when it cannot be stopped.
    pub async fn run(&self) -> Result<(), Error> {
        if self.inner.running.swap(true, Ordering::SeqCst) {
            return Err(Error::Internal(String::from("the supervisor runs already")));
        }
        let inner = &self.inner;
        // The adapters start with the node's state known.
        inner.refresh_node_state().await;
        let _node_feed = AbortOnDrop(tokio::spawn(feed_node_state(Arc::clone(inner))));
        let slots: Vec<Arc<Slot>> = lock(&inner.slots).clone();
        for slot in &slots {
            // Refused only when shutdown was requested before the run began.
            let _ = inner.launch(slot);
        }
        let _release = AbortOnDrop(tokio::spawn(release_node(Arc::clone(inner))));
        let mut pump = AbortOnDrop(tokio::spawn(pump(Arc::clone(inner))));
        let mut shutdown = inner.shutdown.subscribe();
        let bridge_stopped = tokio::select! {
            _ = wait_shutdown(&mut shutdown) => false,
            _ = &mut pump => true,
        };
        log::info!("supervisor stops the adapters");
        inner.shutdown.send_replace(true);
        // From here on no adapter is started any more. Every supervising task stops or aborts
        // its own adapter within the stop timeout; the margin covers the task itself.
        let mut tasks: Vec<Option<JoinHandle<()>>> = lock(&inner.slots)
            .iter()
            .map(|slot| {
                slot.stop.send_replace(true);
                lock(&slot.task).take()
            })
            .collect();
        let grace = inner.options.stop_timeout + Duration::from_secs(1);
        let all_done = async {
            for task in &mut tasks {
                if let Some(handle) = task {
                    let _ = handle.await;
                    *task = None;
                }
            }
        };
        if timeout(grace, all_done).await.is_err() {
            for handle in tasks.iter().flatten() {
                handle.abort();
            }
            for handle in tasks.into_iter().flatten() {
                let _ = handle.await;
            }
        }
        if bridge_stopped {
            return Ok(());
        }
        inner.bridge.stop().await?;
        // The pump ends with the bridge's stop event.
        let _ = timeout(inner.options.stop_timeout, &mut pump).await;
        Ok(())
    }
}

impl Inner {
    /// Counts what [`Supervisor::statistics`] reports.
    pub(crate) fn statistics(&self) -> ServiceStatistics {
        let endpoints = self
            .bridge
            .devices()
            .iter()
            .filter_map(|key| self.bridge.device(key))
            // A device that was removed meanwhile takes no endpoint.
            .filter_map(|device| device.endpoints().ok())
            .map(|endpoints| endpoints.len())
            .sum();
        #[cfg(feature = "role-controller")]
        let nodes: Option<NodeCounts> = self
            .controlled
            .get()
            .and_then(|controlled| controlled.counts());
        #[cfg(not(feature = "role-controller"))]
        let nodes: Option<NodeCounts> = None;
        let mut adapters = AdapterCounts {
            total: 0,
            healthy: 0,
        };
        for slot in lock(&self.slots)
            .iter()
            .filter(|slot| slot.origin != Origin::BuiltIn)
        {
            adapters.total += 1;
            adapters.healthy += usize::from(slot.health() == Health::Healthy);
        }
        ServiceStatistics {
            uptime: self.started.elapsed(),
            fabrics: self.node.state().map(|state| state.fabric_count),
            endpoints,
            max_endpoints: self.bridge.capabilities().max_endpoints,
            nodes,
            adapters,
        }
    }

    /// Adds a slot for an adapter instance.
    fn add_slot(
        &self,
        id: AdapterId,
        definitions: Vec<DeviceDefinition>,
        origin: Origin,
        factory: Arc<dyn Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync>,
    ) -> Result<Arc<Slot>, Error> {
        let mut slots = lock(&self.slots);
        if slots.iter().any(|slot| slot.id == id) {
            return Err(Error::Config(std::format!(
                "adapter {id} is configured twice"
            )));
        }
        let (stop, _) = watch::channel(false);
        let slot = Arc::new(Slot {
            index: self.next_slot.fetch_add(1, Ordering::SeqCst),
            id,
            origin,
            setup: Mutex::new(Setup {
                factory,
                definitions: Arc::from(definitions),
            }),
            state: Mutex::new(SlotState::Idle),
            stop,
            task: Mutex::new(None),
        });
        slots.push(Arc::clone(&slot));
        Ok(slot)
    }

    /// The slot of the adapter `id`.
    fn find(&self, id: &AdapterId) -> Result<Arc<Slot>, Error> {
        lock(&self.slots)
            .iter()
            .find(|slot| slot.id == *id)
            .cloned()
            .ok_or_else(|| Error::Config(std::format!("adapter {id} is not known")))
    }

    /// Takes a slot out of the list of adapters.
    fn drop_slot(&self, slot: &Arc<Slot>) {
        lock(&self.slots).retain(|other| !Arc::ptr_eq(other, slot));
        self.first_pass.end(slot.index);
    }

    /// The adapters that have configured devices to add, and are not through with them.
    fn adding(&self) -> Vec<Arc<Slot>> {
        lock(&self.slots)
            .iter()
            .filter(|slot| {
                !self.first_pass.has_ended(slot.index)
                    && (slot.origin != Origin::Configured || !slot.setup().definitions.is_empty())
            })
            .cloned()
            .collect()
    }

    /// What of the devices of `slot` is not on the bridge, for the log.
    fn missing_devices(&self, slot: &Slot) -> String {
        let definitions = slot.setup().definitions;
        if definitions.is_empty() {
            return String::from("it has not said which of its own devices are there");
        }
        let missing: Vec<&str> = definitions
            .iter()
            .filter(|definition| self.bridge.device(&definition.key).is_none())
            .map(|definition| definition.key.as_str())
            .collect();
        let named = missing[..missing.len().min(NAMED_MISSING)].join(", ");
        let more = match missing.len().saturating_sub(NAMED_MISSING) {
            0 => String::new(),
            more => std::format!(" and {more} more"),
        };
        std::format!(
            "{} of {} missing: {named}{more}",
            missing.len(),
            definitions.len()
        )
    }

    /// Starts the supervising task of a slot that has none.
    fn launch(self: &Arc<Self>, slot: &Arc<Slot>) -> Result<(), Error> {
        // Under the lock of the slots, which the shutdown takes to stop every slot: a task
        // started here is either refused or seen by the shutdown.
        let _slots = lock(&self.slots);
        if *self.shutdown.borrow() {
            return Err(Error::Internal(String::from(
                "the supervisor is shutting down",
            )));
        }
        slot.stop.send_replace(false);
        slot.set_state(SlotState::Idle);
        let task = tokio::spawn(supervise(Arc::clone(self), Arc::clone(slot)));
        *lock(&slot.task) = Some(task);
        Ok(())
    }

    /// Stops the adapter of a slot and waits until its supervising task has ended. The task
    /// stops or aborts the adapter within the stop timeout; the margin covers the task itself.
    async fn halt(&self, slot: &Slot) {
        slot.stop.send_replace(true);
        let task = lock(&slot.task).take();
        if let Some(mut task) = task {
            let grace = self.options.stop_timeout + Duration::from_secs(1);
            if timeout(grace, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        slot.set_state(SlotState::Stopped);
    }

    /// Stops the adapter of a slot, forgets the devices in `removed` and starts the adapter
    /// again from the slot's setup. Before the supervisor runs there is nothing to restart.
    async fn restart(
        self: &Arc<Self>,
        slot: &Arc<Slot>,
        removed: &[DeviceKey],
    ) -> Result<(), Error> {
        if !self.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.halt(slot).await;
        self.set_unreachable(slot.index).await;
        let forgotten = self.forget(slot, removed).await;
        log::info!("adapter {} starts again with its new setup", slot.id);
        self.launch(slot)?;
        forgotten
    }

    /// Forgets those of `keys` the adapter of `slot` owns: the device leaves the bridge with
    /// its endpoint numbers and persisted values, and the adapter's ownership ends. Every key
    /// is tried; the first error is returned.
    async fn forget(&self, slot: &Slot, keys: &[DeviceKey]) -> Result<(), Error> {
        let mut first = Ok(());
        for key in keys {
            if self
                .ownership
                .owner_of(key)
                .is_none_or(|owner| owner.slot != slot.index)
            {
                continue;
            }
            match self.bridge.forget_device(key).await {
                Ok(()) => self.ownership.release(key, slot.index),
                Err(error) => {
                    log::warn!(
                        "device {key} of adapter {} is not forgotten: {error}",
                        slot.id
                    );
                    if first.is_ok() {
                        first = Err(Error::from(error));
                    }
                }
            }
        }
        first
    }

    /// Numbers the endpoints of a batch of devices before the adapter adds them, so that the
    /// bridge writes its numbering once for the batch instead of once per device. A failure
    /// only costs that saving: each add then writes the numbers it needs before it serves them.
    fn reserve_numbers<'d>(
        &self,
        slot: &Slot,
        definitions: impl IntoIterator<Item = &'d DeviceDefinition>,
    ) {
        let batch = definitions
            .into_iter()
            .map(|definition| (&definition.key, definition.parts.len(), definition.layout));
        if let Err(error) = self.bridge.reserve_numbers(batch) {
            log::warn!(
                "the endpoint numbers of adapter {}'s devices are not reserved ahead: {error}",
                slot.id
            );
        }
    }

    /// Hands a command to the adapter that owns the device, or answers it when it cannot.
    ///
    /// A command that waits for its confirmation is answered `Failure` at once when its device
    /// is unreachable: nobody can confirm it, and the client should not wait for the timeout.
    async fn route(&self, command: CommandEvent) {
        if command.confirmation.is_some()
            && self
                .bridge
                .device(&command.key)
                .is_some_and(|device| !device.is_reachable())
        {
            log::info!(
                "command for device {} not confirmed: the device is unreachable; answered \
                 Failure",
                command.key
            );
            fail(command, Status::Failure).await;
            return;
        }
        let owner = self.ownership.owner_of(&command.key);
        let run = owner.as_ref().and_then(|owner| {
            lock(&self.slots)
                .iter()
                .find(|slot| slot.index == owner.slot)
                .and_then(|slot| slot.running())
        });
        let (command, status) = match run {
            Some(run) => match run.push_command(command) {
                Push::Queued => return,
                Push::Full(command) => (command, Status::Busy),
                Push::Closed(command) => (command, Status::Failure),
            },
            None => (command, Status::Failure),
        };
        if command.confirmation.is_some() {
            log::info!(
                "command for device {} not confirmed: its adapter {} does not run; answered \
                 {status:?}",
                command.key,
                owner.map_or_else(|| String::from("(none)"), |owner| owner.id.to_string())
            );
        } else {
            log::debug!(
                "command for device {} is not delivered (owner {:?}): answered {status:?}",
                command.key,
                owner.map(|owner| owner.id.to_string())
            );
        }
        fail(command, status).await;
    }

    /// Publishes a node event; a full queue drops it with a log line.
    fn publish(&self, event: BridgeEvent) {
        if let Err(mpsc::error::TrySendError::Full(event)) = self.events_tx.try_send(event) {
            log::warn!("node event dropped, nobody reads the event stream: {event:?}");
        }
    }

    /// Reads the node's commissioning state and fabrics from the bridge and passes them to the
    /// adapters. A failed read leaves the last state standing.
    async fn refresh_node_state(&self) {
        let (commissioning, fabrics) =
            tokio::join!(self.bridge.commissioning_state(), self.bridge.fabrics());
        match (commissioning, fabrics) {
            (Ok(state), Ok(fabrics)) => self.node.set_state(Some(NodeState {
                commissioned: state.commissioned,
                window_open: state.window.is_some(),
                fabric_count: u32::try_from(fabrics.len()).unwrap_or(u32::MAX),
            })),
            (Err(error), _) | (_, Err(error)) => {
                log::warn!("node state unknown: {error}");
            }
        }
    }

    /// Marks every device of the adapter in `slot` unreachable.
    async fn set_unreachable(&self, slot: usize) {
        for key in self.ownership.keys_of(slot) {
            if let Some(device) = self.bridge.device(&key) {
                let _ = device.set_reachable(false).await;
            }
        }
    }

    /// Logs a failure, shows the restart and waits for its delay. `false` when shutdown came
    /// first.
    async fn wait_backoff(
        &self,
        slot: &Slot,
        attempt: u32,
        shutdown: &mut watch::Receiver<bool>,
        failure: &str,
    ) -> bool {
        let next_in = backoff_delay(
            attempt,
            self.options.initial_backoff,
            self.options.max_backoff,
        );
        log::warn!(
            "adapter {} failed: {failure}; restart {attempt} in {next_in:?}",
            slot.id
        );
        slot.set_state(SlotState::Restarting { attempt, next_in });
        tokio::select! {
            () = sleep(next_in) => true,
            _ = wait_shutdown(shutdown) => {
                slot.set_state(SlotState::Stopped);
                false
            }
        }
    }
}

/// Answers a command the adapter will not see: a raw command or write still waits for its
/// answer, and so does a typed command of a device in confirm mode; any other typed command was
/// answered by the bridge already and is dropped.
async fn fail(command: CommandEvent, status: Status) {
    if let Some(confirmation) = command.confirmation {
        let _ = confirmation.fail(status).await;
    }
    match command.command {
        DeviceCommand::Raw { response, .. } | DeviceCommand::Write { response, .. } => {
            let _ = response.fail(status).await;
        }
        _ => {}
    }
}

/// Waits until shutdown is requested. The watch guard is dropped here, so that the callers'
/// futures stay `Send`.
async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|requested| *requested).await;
}

/// The delay before restart `attempt` (1 for the first): `initial` doubled per attempt, capped
/// at `max`.
fn backoff_delay(attempt: u32, initial: Duration, max: Duration) -> Duration {
    let factor = 2_u32.saturating_pow(attempt.saturating_sub(1));
    initial.saturating_mul(factor).min(max)
}

/// Refreshes the node's state whenever the event pump says it may have changed. A task of its
/// own, so that reading the bridge never holds up the routing of commands.
async fn feed_node_state(inner: Arc<Inner>) {
    loop {
        inner.node_changed.notified().await;
        inner.refresh_node_state().await;
    }
}

/// Tells the bridge that its devices are there, once every adapter is through with adding its
/// configured ones or the time limit has passed.
async fn release_node(inner: Arc<Inner>) {
    let limit = inner.options.devices_timeout;
    let all_added = inner.first_pass.ended(|| !inner.adding().is_empty());
    if timeout(limit, all_added).await.is_err() {
        for slot in inner.adding() {
            log::warn!(
                "adapter {} ({}) is not through with adding its devices after {limit:?}, {}; \
                 the node no longer waits for them",
                slot.id,
                slot.health(),
                inner.missing_devices(&slot)
            );
        }
    }
    if let Err(error) = inner.bridge.devices_ready().await {
        log::warn!("the node cannot be told that its devices are there: {error}");
    }
}

/// Pumps the bridge's events until the bridge stops.
async fn pump(inner: Arc<Inner>) {
    loop {
        match inner.bridge.next_event().await {
            Ok(BridgeEvent::Command(command)) => inner.route(command).await,
            Ok(event) => {
                if matches!(
                    event,
                    BridgeEvent::CommissioningChanged(_)
                        | BridgeEvent::FabricAdded(_)
                        | BridgeEvent::FabricRemoved(_)
                ) {
                    inner.node_changed.notify_one();
                }
                let stopped = matches!(event, BridgeEvent::Stopped(_));
                inner.publish(event);
                if stopped {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// How a run of an adapter ended.
enum Outcome {
    Finished(Result<(), Error>),
    Panicked(String),
    Cancelled,
}

impl From<Result<Result<(), Error>, JoinError>> for Outcome {
    fn from(result: Result<Result<(), Error>, JoinError>) -> Self {
        match result {
            Ok(result) => Self::Finished(result),
            Err(error) if error.is_cancelled() => Self::Cancelled,
            Err(error) => Self::Panicked(panic_message(&error.into_panic())),
        }
    }
}

/// The text of a panic payload, for the log.
fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        String::from("panic without message")
    }
}

/// Runs, watches and restarts the adapter of one slot until the slot is asked to stop: at the
/// shutdown of the supervisor, or when the adapter is stopped or restarted at run time.
async fn supervise(inner: Arc<Inner>, slot: Arc<Slot>) {
    let options = &inner.options;
    let mut shutdown = slot.stop.subscribe();
    let mut attempt: u32 = 0;
    loop {
        if *shutdown.borrow() {
            slot.set_state(SlotState::Stopped);
            return;
        }
        let setup = slot.setup();
        let adapter = match (setup.factory)() {
            Ok(adapter) => adapter,
            Err(Error::Config(reason)) => {
                log::error!("adapter {} cannot be built: {reason}", slot.id);
                slot.set_state(SlotState::Failed(reason));
                inner.first_pass.end(slot.index);
                return;
            }
            Err(error) => {
                attempt += 1;
                if !inner
                    .wait_backoff(&slot, attempt, &mut shutdown, &error.to_string())
                    .await
                {
                    return;
                }
                continue;
            }
        };
        // The devices of a run are one batch: numbered and written once, before the adapter
        // adds them.
        inner.reserve_numbers(&slot, setup.definitions.iter());
        let run = RunState::new(options.command_capacity);
        let ctx = AdapterContext::new(
            slot.id.clone(),
            Arc::clone(&run),
            Placement {
                node: Arc::clone(&inner.node),
                commissioning: Arc::clone(&inner.commissioning),
                service_updates: Arc::clone(&inner.service_updates),
                #[cfg(feature = "role-controller")]
                controlled: Arc::clone(&inner.controlled),
                supervisor: Arc::downgrade(&inner),
                devices: Devices {
                    bridge: Arc::clone(&inner.bridge),
                    ownership: Arc::clone(&inner.ownership),
                    slot: slot.index,
                    definitions: setup.definitions,
                    first_pass: Arc::clone(&inner.first_pass),
                },
            },
        );
        slot.set_state(SlotState::Running(Arc::clone(&run)));
        let started = Instant::now();
        log::info!("adapter {} starts", slot.id);
        let mut task = AbortOnDrop(tokio::spawn(adapter.run(ctx)));
        let outcome = tokio::select! {
            result = &mut task => Outcome::from(result),
            _ = wait_shutdown(&mut shutdown) => {
                run.request_shutdown();
                match timeout(options.stop_timeout, &mut task).await {
                    Ok(Ok(Err(error))) => {
                        log::warn!("adapter {} failed while stopping: {error}", slot.id);
                    }
                    Ok(Err(error)) if !error.is_cancelled() => {
                        log::warn!(
                            "adapter {} panicked while stopping: {}",
                            slot.id,
                            panic_message(&error.into_panic())
                        );
                    }
                    Ok(_) => log::info!("adapter {} stopped", slot.id),
                    Err(_) => {
                        task.abort();
                        let _ = (&mut task).await;
                        log::warn!(
                            "adapter {} did not stop within {:?} and was aborted",
                            slot.id,
                            options.stop_timeout
                        );
                    }
                }
                slot.set_state(SlotState::Stopped);
                return;
            }
        };
        let failure = match outcome {
            Outcome::Finished(Ok(())) => {
                log::info!("adapter {} stopped on its own", slot.id);
                inner.set_unreachable(slot.index).await;
                slot.set_state(SlotState::Stopped);
                inner.first_pass.end(slot.index);
                return;
            }
            Outcome::Finished(Err(Error::Config(reason))) => {
                log::error!(
                    "adapter {} stopped: invalid configuration: {reason}",
                    slot.id
                );
                inner.set_unreachable(slot.index).await;
                slot.set_state(SlotState::Failed(reason));
                inner.first_pass.end(slot.index);
                return;
            }
            Outcome::Finished(Err(error)) => error.to_string(),
            Outcome::Panicked(message) => std::format!("panicked: {message}"),
            Outcome::Cancelled => {
                slot.set_state(SlotState::Stopped);
                return;
            }
        };
        inner.set_unreachable(slot.index).await;
        if started.elapsed() >= options.healthy_after {
            attempt = 0;
        }
        attempt += 1;
        if !inner
            .wait_backoff(&slot, attempt, &mut shutdown, &failure)
            .await
        {
            return;
        }
    }
}

/// A task handle that aborts its task when dropped, so that a supervising task that ends takes
/// its adapter with it.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    fn abort(&self) {
        self.0.abort();
    }
}

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The node's events that are not commands; see [`Supervisor::events`].
#[derive(Clone)]
pub struct EventStream {
    receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<BridgeEvent>>>,
}

impl core::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("EventStream")
    }
}

impl EventStream {
    /// Waits for the next event. `None` once the supervisor is gone; the last event of a
    /// running supervisor is [`BridgeEvent::Stopped`].
    pub async fn next(&self) -> Option<BridgeEvent> {
        self.receiver.lock().await.recv().await
    }
}

/// The bridge's response timer on tokio: the product passes it in the bridge's options so that
/// raw commands an adapter does not answer time out on the runtime's clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioTimer;

impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(sleep(duration))
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::boxed::Box;
    use std::string::String;
    use std::time::Duration;

    use super::{SupervisorOptions, backoff_delay, panic_message};

    #[test]
    fn backoff_doubles_from_one_second_to_the_cap() {
        let options = SupervisorOptions::default();
        let delay = |attempt| backoff_delay(attempt, options.initial_backoff, options.max_backoff);
        assert_eq!(delay(0), Duration::from_secs(1));
        assert_eq!(delay(1), Duration::from_secs(1));
        assert_eq!(delay(2), Duration::from_secs(2));
        assert_eq!(delay(3), Duration::from_secs(4));
        assert_eq!(delay(9), Duration::from_secs(256));
        assert_eq!(delay(10), Duration::from_secs(300));
        assert_eq!(delay(40), Duration::from_secs(300));
        assert_eq!(delay(u32::MAX), Duration::from_secs(300));
    }

    #[test]
    fn options_default_to_the_decided_values() {
        let options = SupervisorOptions::default();
        assert_eq!(options.initial_backoff, Duration::from_secs(1));
        assert_eq!(options.max_backoff, Duration::from_secs(300));
        assert_eq!(options.healthy_after, Duration::from_secs(600));
        assert_eq!(options.stop_timeout, Duration::from_secs(10));
        assert_eq!(options.command_capacity, 256);
        assert_eq!(options.event_capacity, 64);
        assert_eq!(options.devices_timeout, Duration::from_secs(30));
    }

    #[test]
    fn panic_messages_are_extracted_from_str_and_string() {
        fn payload(value: impl Any + Send) -> Box<dyn Any + Send> {
            Box::new(value)
        }
        assert_eq!(panic_message(&payload("boom")), "boom");
        assert_eq!(panic_message(&payload(String::from("bang"))), "bang");
        assert_eq!(panic_message(&payload(42_u8)), "panic without message");
    }
}
