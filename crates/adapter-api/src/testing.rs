//! A mock adapter driven by the test.
//!
//! [`MockControl`] is the test's side: it builds [`MockAdapter`] instances for the supervisor
//! (as many as the supervisor restarts), tells the running instance what to do (add a device,
//! set a value, report health, fail, panic, hang, stop) and receives the commands the instance
//! was given. Every action is executed by the adapter's own task, so a test that gets an answer
//! has proven that the task is alive and unblocked. The instance also follows the node's state
//! through its context ([`MockControl::wait_node_state`]) and, on request, checks the settings
//! of its device definitions at start ([`MockControl::require_settings`]). On request it takes
//! changes of its device definitions while it runs ([`MockControl::watch_definitions`]) and
//! passes them on to the test ([`MockControl::next_device_change`]).
//!
//! [`RecordingCommissioning`] is a commissioning host that records what adapters ask of it
//! and refuses on request, for tests of adapters that pass on requests to open or close the
//! node's commissioning window.
//!
//! This is how the supervisor is tested, and how adapter wiring (a config kind, a service) can be
//! tested before a real adapter exists.

use std::any::Any;
use std::boxed::Box;
use std::collections::VecDeque;
use std::string::String;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use matter_rs_bridge::{
    Attribute, CommandEvent, DeviceHandle, DeviceKey, DeviceOptions, DeviceSpec, InitialValues,
    PartIndex,
};
use matter_rs_engine::{BoxFuture, Value};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::adapter::Adapter;
use crate::commissioning::{CommissioningHost, WindowDuration};
use crate::context::AdapterContext;
use crate::definition::{DeviceChange, DeviceDefinition};
use crate::error::Error;
use crate::health::Health;
use crate::id::AdapterId;
use crate::node::NodeState;

/// The test's handle on a mock adapter; see the [module](self) documentation.
#[derive(Clone)]
pub struct MockControl {
    shared: Arc<Shared>,
}

/// What the test can observe about the runs of a mock adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MockStatus {
    /// How many runs started.
    pub runs: usize,
    /// How many runs ended: returned, failed, panicked or were aborted.
    pub ended: usize,
    /// How many runs saw the shutdown signal and returned because of it.
    pub shutdowns: usize,
}

impl MockStatus {
    /// Whether a run is active.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.runs > self.ended
    }
}

struct Shared {
    actions: Mutex<VecDeque<Action>>,
    wake: Notify,
    status: watch::Sender<MockStatus>,
    commands_tx: mpsc::UnboundedSender<CommandEvent>,
    commands_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<CommandEvent>>,
    context: Mutex<Option<AdapterContext>>,
    /// The node state the running instance saw last through its context.
    node_state: watch::Sender<Option<NodeState>>,
    settings_check: Mutex<Option<SettingsCheck>>,
    /// Whether later runs take changes of their device definitions.
    watch_definitions: AtomicBool,
    changes_tx: mpsc::UnboundedSender<DeviceChange>,
    changes_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<DeviceChange>>,
}

/// Checks the settings of one device definition at the start of a run.
type SettingsCheck = Box<dyn Fn(&DeviceDefinition) -> Result<(), Error> + Send + Sync>;

enum Action {
    AddDevice {
        spec: DeviceSpec,
        initial: InitialValues,
        options: DeviceOptions,
        reply: oneshot::Sender<Result<DeviceHandle, Error>>,
    },
    RemoveDevice {
        key: DeviceKey,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Set {
        key: DeviceKey,
        part: PartIndex,
        attribute: Attribute,
        value: Value,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Health(Health),
    Fail(Error),
    Panic(String),
    Hang,
    Stop,
}

impl Default for MockControl {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for MockControl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MockControl")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl MockControl {
    /// A control without a running adapter.
    #[must_use]
    pub fn new() -> Self {
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (status, _) = watch::channel(MockStatus::default());
        let (node_state, _) = watch::channel(None);
        let (changes_tx, changes_rx) = mpsc::unbounded_channel();
        Self {
            shared: Arc::new(Shared {
                actions: Mutex::new(VecDeque::new()),
                wake: Notify::new(),
                status,
                commands_tx,
                commands_rx: tokio::sync::Mutex::new(commands_rx),
                context: Mutex::new(None),
                node_state,
                settings_check: Mutex::new(None),
                watch_definitions: AtomicBool::new(false),
                changes_tx,
                changes_rx: tokio::sync::Mutex::new(changes_rx),
            }),
        }
    }

    /// A new adapter instance bound to this control.
    #[must_use]
    pub fn adapter(&self) -> Box<dyn Adapter> {
        Box::new(MockAdapter {
            shared: Arc::clone(&self.shared),
        })
    }

    /// A factory for the supervisor that builds [`adapter`](Self::adapter) on every start.
    pub fn factory(&self) -> impl Fn() -> Result<Box<dyn Adapter>, Error> + Send + Sync + 'static {
        let control = self.clone();
        move || Ok(control.adapter())
    }

    /// The runs so far.
    #[must_use]
    pub fn status(&self) -> MockStatus {
        *self.shared.status.borrow()
    }

    /// Waits until the status satisfies `condition` and returns it.
    pub async fn wait_for(&self, mut condition: impl FnMut(&MockStatus) -> bool) -> MockStatus {
        let mut receiver = self.shared.status.subscribe();
        match receiver.wait_for(|status| condition(status)).await {
            Ok(status) => *status,
            // The control holds the sender, so the channel never closes.
            Err(_) => self.status(),
        }
    }

    /// Waits until a run is active.
    pub async fn wait_until_running(&self) {
        self.wait_for(MockStatus::is_running).await;
    }

    /// Waits until `runs` runs have started.
    pub async fn wait_for_runs(&self, runs: usize) {
        self.wait_for(|status| status.runs >= runs).await;
    }

    /// Waits until `ended` runs have ended.
    pub async fn wait_for_ended(&self, ended: usize) {
        self.wait_for(|status| status.ended >= ended).await;
    }

    /// Makes every later run check, before anything else, that each of its device definitions
    /// carries settings of type `T`; a run whose check fails returns the error of
    /// [`DeviceSettings::require`](crate::DeviceSettings::require), a configuration error.
    pub fn require_settings<T: Any>(&self) {
        *lock(&self.shared.settings_check) = Some(Box::new(|definition| {
            definition
                .settings
                .require::<T>(&definition.key)
                .map(|_| ())
        }));
    }

    /// Makes every later run take changes of its device definitions while it runs
    /// ([`DeviceRegistrar::watch_definitions`](crate::DeviceRegistrar::watch_definitions)); the
    /// test receives them with [`next_device_change`](Self::next_device_change) and applies
    /// them with [`add_device`](Self::add_device) as it sees fit.
    pub fn watch_definitions(&self) {
        self.shared.watch_definitions.store(true, Ordering::SeqCst);
    }

    /// Waits for the next change of the device definitions a run received.
    pub async fn next_device_change(&self) -> Option<DeviceChange> {
        self.shared.changes_rx.lock().await.recv().await
    }

    /// Waits until the node state the running instance saw through its context satisfies
    /// `condition`, and returns it.
    pub async fn wait_node_state(
        &self,
        mut condition: impl FnMut(&Option<NodeState>) -> bool,
    ) -> Option<NodeState> {
        let mut receiver = self.shared.node_state.subscribe();
        match receiver.wait_for(|state| condition(state)).await {
            Ok(state) => *state,
            // The control holds the sender, so the channel never closes.
            Err(_) => *self.shared.node_state.borrow(),
        }
    }

    /// The context of the current or last run.
    #[must_use]
    pub fn context(&self) -> Option<AdapterContext> {
        lock(&self.shared.context).clone()
    }

    /// Makes the running adapter add a device through its context.
    ///
    /// # Errors
    ///
    /// The registrar's error; [`Error::Internal`] when no run is active to execute the action.
    pub async fn add_device(
        &self,
        spec: DeviceSpec,
        initial: InitialValues,
    ) -> Result<DeviceHandle, Error> {
        self.add_device_with(spec, initial, DeviceOptions::default())
            .await
    }

    /// Makes the running adapter add a device with options through its context.
    ///
    /// # Errors
    ///
    /// The registrar's error; [`Error::Internal`] when no run is active to execute the action.
    pub async fn add_device_with(
        &self,
        spec: DeviceSpec,
        initial: InitialValues,
        options: DeviceOptions,
    ) -> Result<DeviceHandle, Error> {
        let (reply, answer) = oneshot::channel();
        self.push(Action::AddDevice {
            spec,
            initial,
            options,
            reply,
        });
        answer.await.unwrap_or_else(|_| Err(not_running()))
    }

    /// Makes the running adapter remove a device through its context.
    ///
    /// # Errors
    ///
    /// The registrar's error; [`Error::Internal`] when no run is active to execute the action.
    pub async fn remove_device(&self, key: &DeviceKey) -> Result<(), Error> {
        let (reply, answer) = oneshot::channel();
        self.push(Action::RemoveDevice {
            key: key.clone(),
            reply,
        });
        answer.await.unwrap_or_else(|_| Err(not_running()))
    }

    /// Makes the running adapter report a value of one of its devices.
    ///
    /// # Errors
    ///
    /// The device handle's error; `UnknownDevice` when the adapter does not own the device;
    /// [`Error::Internal`] when no run is active to execute the action.
    pub async fn set(
        &self,
        key: &DeviceKey,
        part: PartIndex,
        attribute: Attribute,
        value: impl Into<Value>,
    ) -> Result<(), Error> {
        let (reply, answer) = oneshot::channel();
        self.push(Action::Set {
            key: key.clone(),
            part,
            attribute,
            value: value.into(),
            reply,
        });
        answer.await.unwrap_or_else(|_| Err(not_running()))
    }

    /// Makes the running adapter report its health.
    pub fn report(&self, health: Health) {
        self.push(Action::Health(health));
    }

    /// Makes the running adapter return `error`.
    pub fn fail(&self, error: Error) {
        self.push(Action::Fail(error));
    }

    /// Makes the running adapter panic with `message`.
    pub fn panic(&self, message: impl Into<String>) {
        self.push(Action::Panic(message.into()));
    }

    /// Makes the running adapter hang: it stops processing anything, including shutdown.
    pub fn hang(&self) {
        self.push(Action::Hang);
    }

    /// Makes the running adapter return `Ok(())`.
    pub fn stop(&self) {
        self.push(Action::Stop);
    }

    /// Waits for the next command the running adapter received.
    pub async fn next_command(&self) -> Option<CommandEvent> {
        self.shared.commands_rx.lock().await.recv().await
    }

    fn push(&self, action: Action) {
        lock(&self.shared.actions).push_back(action);
        self.shared.wake.notify_one();
    }
}

impl Shared {
    /// Takes the next action; the guard is released before the action is executed.
    fn pop_action(&self) -> Option<Action> {
        lock(&self.actions).pop_front()
    }

    /// Runs the check of [`MockControl::require_settings`] on every device definition.
    fn check_settings(&self, ctx: &AdapterContext) -> Result<(), Error> {
        if let Some(check) = &*lock(&self.settings_check) {
            for definition in ctx.devices().definitions().iter() {
                check(definition)?;
            }
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn not_running() -> Error {
    Error::Internal(String::from("the mock adapter is not running"))
}

/// An adapter instance of a [`MockControl`]; built by [`MockControl::adapter`].
pub struct MockAdapter {
    shared: Arc<Shared>,
}

impl core::fmt::Debug for MockAdapter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MockAdapter")
    }
}

/// Counts the end of a run, however it ends.
struct EndGuard(Arc<Shared>);

impl Drop for EndGuard {
    fn drop(&mut self) {
        self.0.status.send_modify(|status| status.ended += 1);
    }
}

impl Adapter for MockAdapter {
    /// Runs until the control says stop, fail or panic, or until shutdown.
    ///
    /// # Panics
    ///
    /// When the control asked for it with [`MockControl::panic`].
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let shared = self.shared;
            *lock(&shared.context) = Some(ctx.clone());
            let checked = shared.check_settings(&ctx);
            // Counting the run is what a waiting test sees, so what the run takes from the
            // host is taken before that: a test may change the devices right away.
            let mut node = ctx.node().state();
            shared.node_state.send_replace(node.current());
            let mut changes = (checked.is_ok() && shared.watch_definitions.load(Ordering::SeqCst))
                .then(|| ctx.devices().watch_definitions().1);
            shared.status.send_modify(|status| status.runs += 1);
            let _guard = EndGuard(Arc::clone(&shared));
            checked?;
            let mut commands = ctx.commands();
            let mut shutdown = ctx.shutdown();
            loop {
                while let Some(action) = shared.pop_action() {
                    match action {
                        Action::AddDevice {
                            spec,
                            initial,
                            options,
                            reply,
                        } => {
                            let _ =
                                reply.send(ctx.devices().add_with(spec, initial, options).await);
                        }
                        Action::RemoveDevice { key, reply } => {
                            let _ = reply.send(ctx.devices().remove(&key).await);
                        }
                        Action::Set {
                            key,
                            part,
                            attribute,
                            value,
                            reply,
                        } => {
                            let result = match ctx.devices().get(&key) {
                                Some(device) => device
                                    .set(part, attribute, value)
                                    .await
                                    .map_err(Error::from),
                                None => {
                                    Err(Error::Bridge(matter_rs_bridge::Error::UnknownDevice(key)))
                                }
                            };
                            let _ = reply.send(result);
                        }
                        Action::Health(health) => ctx.set_health(health),
                        Action::Fail(error) => return Err(error),
                        Action::Panic(message) => panic!("{message}"),
                        Action::Hang => std::future::pending::<()>().await,
                        Action::Stop => return Ok(()),
                    }
                }
                // The shutdown signal and the end of the command stream come together; the
                // signal is checked first, and the stream's end counts as the signal too.
                tokio::select! {
                    biased;
                    () = &mut shutdown => {
                        shared.status.send_modify(|status| status.shutdowns += 1);
                        return Ok(());
                    }
                    command = commands.next() => match command {
                        Some(command) => {
                            let _ = shared.commands_tx.send(command);
                        }
                        None => {
                            shared.status.send_modify(|status| status.shutdowns += 1);
                            return Ok(());
                        }
                    },
                    state = node.changed() => {
                        shared.node_state.send_replace(state);
                    }
                    change = async {
                        match changes.as_mut() {
                            Some(changes) => changes.next().await,
                            None => std::future::pending().await,
                        }
                    } => match change {
                        Some(change) => {
                            let _ = shared.changes_tx.send(change);
                        }
                        // The stream ends with the shutdown signal, which the next turn sees.
                        None => changes = None,
                    },
                    () = shared.wake.notified() => {}
                }
            }
        })
    }
}

/// What an adapter asked of a [`RecordingCommissioning`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommissioningRequest {
    /// Open the window.
    Open {
        /// The adapter that asked.
        requester: AdapterId,
        /// For how long.
        duration: WindowDuration,
    },
    /// Close the window.
    Close {
        /// The adapter that asked.
        requester: AdapterId,
    },
}

/// A commissioning host that only records the requests of the adapters; give it to the
/// supervisor with
/// [`Supervisor::set_commissioning_host`](crate::Supervisor::set_commissioning_host). Cloning
/// gives another handle on the same record.
#[derive(Debug, Clone)]
pub struct RecordingCommissioning {
    requests: watch::Sender<Vec<CommissioningRequest>>,
    refuse: Arc<AtomicBool>,
}

impl Default for RecordingCommissioning {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingCommissioning {
    /// A host without requests so far.
    #[must_use]
    pub fn new() -> Self {
        Self {
            requests: watch::Sender::new(Vec::new()),
            refuse: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The requests so far, in their order.
    #[must_use]
    pub fn requests(&self) -> Vec<CommissioningRequest> {
        self.requests.borrow().clone()
    }

    /// Waits until `count` requests have arrived and returns them all.
    pub async fn wait_for(&self, count: usize) -> Vec<CommissioningRequest> {
        let mut receiver = self.requests.subscribe();
        match receiver.wait_for(|requests| requests.len() >= count).await {
            Ok(requests) => requests.clone(),
            // This handle holds the sender, so the channel never closes.
            Err(_) => self.requests(),
        }
    }

    /// Makes every later request fail (it is still recorded), or succeed again.
    pub fn refuse(&self, refuse: bool) {
        self.refuse.store(refuse, Ordering::SeqCst);
    }

    fn record(&self, request: CommissioningRequest) -> Result<(), Error> {
        // Decided before the request shows: a test that waits for it may change `refuse`.
        let refuse = self.refuse.load(Ordering::SeqCst);
        self.requests.send_modify(|requests| requests.push(request));
        if refuse {
            return Err(Error::Internal(String::from("the test host refuses")));
        }
        Ok(())
    }
}

impl CommissioningHost for RecordingCommissioning {
    fn open<'a>(
        &'a self,
        requester: &AdapterId,
        duration: WindowDuration,
    ) -> BoxFuture<'a, Result<(), Error>> {
        let result = self.record(CommissioningRequest::Open {
            requester: requester.clone(),
            duration,
        });
        Box::pin(async move { result })
    }

    fn close<'a>(&'a self, requester: &AdapterId) -> BoxFuture<'a, Result<(), Error>> {
        let result = self.record(CommissioningRequest::Close {
            requester: requester.clone(),
        });
        Box::pin(async move { result })
    }
}
