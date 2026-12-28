//! The bridge: one aggregator with bridged devices on the engine facade.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Poll, Waker};
use core::time::Duration;

use matter_rs_engine::{
    Attestation, AttributeId, AttributeValue, BoxFuture, Capabilities, ClusterId,
    CommissioningState, Correlation, EndpointId, Engine, Event, FabricIndex, FabricInfo,
    NetworkConfig, NodeIdentity, NodeRole, PairingInfo, Response, Running, Status, Storage, Value,
    Window, bridged_device,
};

use crate::command::{BridgeEvent, CommandEvent, DeviceCommand};
use crate::encoding;
use crate::error::Error;
use crate::events::translate_event;
use crate::ids::{
    boolean_state, bridged_device_basic_information as bdbi, color_control, level_control, on_off,
    window_covering,
};
use crate::model::{
    Attribute, DEFAULT_TRAVEL_TIMEOUT, DeviceEvent, DeviceKey, DeviceSpec, InitialValues, Layout,
    PartIndex,
};
use crate::numbering::{AGGREGATOR, MAP_KEY, NEXT_KEY, Numbering, Slot};
use crate::plan::{
    DevicePlan, EndpointPlan, Numbers, PlannedEndpoint, SharedSpecs, Stored, canonical, check_name,
    plan_device_with, top_name,
};
use crate::remembered::{self, REMEMBER_INTERVAL, REMEMBERED_KEY, Remembered};
use crate::semantics::{
    CommandOutcome, WriteOutcome, check_report, derived_movement_runs, end_derived_movement,
    follow_report, translate_command, translate_write,
};
use crate::sync::Lock;
use crate::timer::Timer;

/// The prefix of the storage keys under which the bridge persists written attribute values, one
/// entry per device: `bridge/attributes/<device key>`.
pub const ATTRIBUTES_KEY_PREFIX: &str = "bridge/attributes/";

/// The default time an adapter has to answer a raw command or write before the bridge answers
/// `Failure`; shorter than the engines' own timeouts, so that the bridge's answer wins.
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

/// The version byte of a persisted attribute entry.
const ATTRIBUTES_VERSION: u8 = 1;

/// Settings of a bridge beyond what [`Bridge::start`] takes.
pub struct Options {
    /// How long an adapter has to answer a raw command or write.
    pub response_timeout: Duration,
    /// The timer that measures the response timeout; without one the bridge never times out
    /// on its own and the engine's timeout is the only one. Under `std` the default is
    /// [`ThreadTimer`](crate::ThreadTimer).
    pub timer: Option<Arc<dyn Timer>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
            #[cfg(feature = "std")]
            timer: Some(Arc::new(crate::timer::ThreadTimer)),
            #[cfg(not(feature = "std"))]
            timer: None,
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("response_timeout", &self.response_timeout)
            .field("timer", &self.timer.is_some())
            .finish()
    }
}

/// How the bridge treats one device, beyond its specification; given to
/// [`Bridge::add_device_with`]. Start from [`Default`] and switch on what differs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceOptions {
    /// Answer the typed commands of the device only after the adapter confirmed them.
    ///
    /// Off (the default), the bridge answers a typed command at once with `Success`, sets the
    /// target values it defines and tells the adapter afterwards. On, every typed command that
    /// asks the device to do something ([`DeviceCommand::confirmable`]) reaches the adapter
    /// with a [`Confirmation`]: the bridge sets the target values and answers `Success` only
    /// when the adapter confirms, and answers `Failure` without any change when the adapter
    /// fails it, drops it or lets the response timeout pass. The Matter client waits that long,
    /// so every command takes as long as the device needs to show it took it.
    pub confirm_commands: bool,
}

impl DeviceOptions {
    /// The default options: commands are answered at once.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            confirm_commands: false,
        }
    }

    /// The options with [`confirm_commands`](Self::confirm_commands) set to `confirm`.
    #[must_use]
    pub const fn with_confirm_commands(mut self, confirm: bool) -> Self {
        self.confirm_commands = confirm;
        self
    }
}

/// A running bridge.
///
/// Created by [`Bridge::start`]; adapters add devices with [`Bridge::add_device`] and receive
/// commands from [`Bridge::next_command`]. The bridge is shared between tasks through its
/// device handles and may itself be wrapped in an `Arc`; its futures are `Send`.
pub struct Bridge {
    inner: Arc<Inner>,
}

impl fmt::Debug for Bridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bridge")
            .field("devices", &self.devices())
            .finish_non_exhaustive()
    }
}

struct Inner {
    node: Arc<dyn Running>,
    /// The engine the node was started on. Some engines stop their node when they are dropped,
    /// so it lives as long as the bridge. Declared after `node`, so that the node's handle goes
    /// first.
    _engine: Box<dyn Engine>,
    storage: Arc<dyn Storage>,
    state: Lock<State>,
    /// The cluster specifications the endpoints share. A lock of its own, so that planning a
    /// device does not hold up the tasks that report values.
    specs: Lock<SharedSpecs>,
    response_timeout: Duration,
    timer: Option<Arc<dyn Timer>>,
}

struct State {
    devices: BTreeMap<DeviceKey, Device>,
    by_endpoint: BTreeMap<EndpointId, DeviceKey>,
    numbering: Numbering,
    /// Whether `numbering` has slots the storage does not have yet. Every path that serves an
    /// endpoint writes the numbering first when this is set.
    numbering_unsaved: bool,
    pending: Vec<Pending>,
    /// The movements of window coverings that the bridge derived and that end when the source
    /// stays silent, one per endpoint.
    travel: Vec<Travel>,
    queued: VecDeque<CommandEvent>,
    waker: Option<Waker>,
    /// The values the adapters reported last for the attributes they add as unknown.
    remembered: Remembered,
    /// When the remembered values are written next: armed by the first change after a write.
    remember_deadline: Option<BoxFuture<'static, ()>>,
    /// Whether that time has come.
    remember_due: bool,
}

struct Device {
    /// The specification, shared with the adapter that added the device.
    spec: Arc<DeviceSpec>,
    endpoints: Vec<PlannedEndpoint>,
    /// The written values the device keeps across restarts, by slot part, cluster and attribute.
    persisted: BTreeMap<(u16, ClusterId, AttributeId), Value>,
    /// The attributes whose reports the bridge remembers, each with whether it has a value
    /// yet (a remembered or a reported one) or still the adapter's stand-in. Empty for most
    /// adapters' devices: only an adapter that adds values as unknown has any.
    unknown: Vec<(PartIndex, Attribute, bool)>,
    /// The layout the remembered values belong to; empty when nothing is remembered.
    layout: Vec<u8>,
    /// Whether the device's typed commands wait for the adapter's confirmation.
    confirm: bool,
}

impl Device {
    fn endpoint(&self, part: Option<PartIndex>) -> Option<&PlannedEndpoint> {
        self.endpoints.iter().find(|e| e.plan.part == part)
    }

    fn endpoint_mut(&mut self, id: EndpointId) -> Option<&mut PlannedEndpoint> {
        self.endpoints.iter_mut().find(|e| e.plan.endpoint == id)
    }

    /// The endpoints that carry the Bridged Device Basic Information cluster and have no
    /// parent: the parent of a composed device, the one endpoint of a single device, every
    /// part's endpoint of a split device.
    fn tops(&self) -> impl Iterator<Item = &PlannedEndpoint> {
        let composed = self.spec.is_composed();
        self.endpoints
            .iter()
            .filter(move |e| !composed || e.plan.part.is_none())
    }

    /// The name the device has on a top endpoint: what a controller wrote there, else what the
    /// specification says.
    fn name_on(&self, top: &PlannedEndpoint) -> Option<Value> {
        self.persisted
            .get(&(top.slot_part, bdbi::CLUSTER, bdbi::NODE_LABEL))
            .cloned()
            .or_else(|| top_name(&self.spec, top.plan.part))
    }

    /// Whether the device is marked reachable. Every top endpoint carries the same flag.
    fn is_reachable(&self) -> bool {
        self.tops().next().is_some_and(|top| {
            top.values
                .get(&(bridged_device::CLUSTER, bridged_device::REACHABLE))
                .is_some_and(|value| *value == Value::Bool(true))
        })
    }
}

/// A raw command or write that waits for the adapter's answer.
struct Pending {
    correlation: Correlation,
    shared: Arc<PendingShared>,
    deadline: Option<BoxFuture<'static, ()>>,
    timed_out: bool,
}

/// The timeout of a movement the bridge derived for a window covering.
struct Travel {
    endpoint: EndpointId,
    deadline: BoxFuture<'static, ()>,
    expired: bool,
    /// Whether the source reported a position since the command that started the movement.
    positions_reported: bool,
}

struct PendingShared {
    answered: AtomicBool,
    dropped: AtomicBool,
}

/// The commands of one Matter request that wait for the adapter's confirmation, and what the
/// bridge does once all of them are confirmed.
struct Group {
    /// How many of the commands are not confirmed yet.
    remaining: AtomicUsize,
    /// What the request changes; taken by the last confirmation.
    deferred: Lock<Option<Deferred>>,
}

/// What a confirmed request changes: the attribute values its translation produced, and for a
/// write the written value.
struct Deferred {
    endpoint: EndpointId,
    changes: Vec<(ClusterId, AttributeId, Value)>,
    /// Whether the request moves a window covering, whose movement the bridge then tracks.
    covering: bool,
    write: Option<DeferredWrite>,
}

/// A write that waits for the confirmation of its commands.
struct DeferredWrite {
    key: DeviceKey,
    slot_part: u16,
    cluster: ClusterId,
    attribute: AttributeId,
    stored: Value,
    persist: bool,
}

impl State {
    /// The number of a slot, see [`Numbering::assign`]; a new number marks the numbering as
    /// unsaved.
    fn assign(&mut self, slot: Slot) -> Result<EndpointId, Error> {
        let known = self.numbering.is_assigned(&slot);
        let number = self.numbering.assign(slot)?;
        if !known {
            self.numbering_unsaved = true;
        }
        Ok(number)
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    fn device_of(&self, endpoint: EndpointId) -> Option<(&DeviceKey, &Device, &PlannedEndpoint)> {
        let key = self.by_endpoint.get(&endpoint)?;
        let device = self.devices.get(key)?;
        let planned = device
            .endpoints
            .iter()
            .find(|e| e.plan.endpoint == endpoint)?;
        Some((key, device, planned))
    }

    fn store_value(
        &mut self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) {
        if let Some(key) = self.by_endpoint.get(&endpoint).cloned()
            && let Some(device) = self.devices.get_mut(&key)
            && let Some(planned) = device.endpoint_mut(endpoint)
        {
            planned.values.insert((cluster, attribute), value);
        }
    }
}

impl Bridge {
    /// Starts a bridge node on `engine` with default [`Options`].
    ///
    /// The node has the root endpoint and the aggregator endpoint; devices are added afterwards.
    /// The engine's state and the bridge's own (endpoint numbers under `bridge/endpoints/`,
    /// written attribute values under `bridge/attributes/`, the values remembered from the
    /// sources under [`REMEMBERED_KEY`]) live in `storage`.
    ///
    /// # Errors
    ///
    /// The errors of [`Engine::start`], wrapped; [`Error::CorruptState`] when the persisted
    /// numbering cannot be read; [`Error::Storage`] when the storage fails. Remembered values
    /// that cannot be read are dropped, not an error: the devices wait for their sources.
    pub async fn start(
        engine: Box<dyn Engine>,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        storage: Arc<dyn Storage>,
    ) -> Result<Self, Error> {
        Self::start_with(
            engine,
            identity,
            network,
            attestation,
            storage,
            Options::default(),
        )
        .await
    }

    /// Starts a bridge node with the given options.
    ///
    /// # Errors
    ///
    /// As [`Bridge::start`].
    pub async fn start_with(
        engine: Box<dyn Engine>,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        storage: Arc<dyn Storage>,
        options: Options,
    ) -> Result<Self, Error> {
        let map = storage.load(MAP_KEY)?;
        let next = storage.load(NEXT_KEY)?;
        let numbering = Numbering::decode(map.as_deref(), next.as_deref())?;
        let remembered = Remembered::decode(storage.load(REMEMBERED_KEY)?.as_deref());
        let node = engine
            .start(
                identity,
                network,
                attestation,
                NodeRole::Bridge {
                    aggregator: AGGREGATOR,
                },
                Arc::clone(&storage),
            )
            .await?;
        // The lights and plugs serve the Groups cluster where the engine has groups.
        let groups = node.capabilities().groups.is_some();
        Ok(Self {
            inner: Arc::new(Inner {
                node: Arc::from(node),
                _engine: engine,
                storage,
                state: Lock::new(State {
                    devices: BTreeMap::new(),
                    by_endpoint: BTreeMap::new(),
                    numbering,
                    numbering_unsaved: false,
                    pending: Vec::new(),
                    travel: Vec::new(),
                    queued: VecDeque::new(),
                    waker: None,
                    remembered,
                    remember_deadline: None,
                    remember_due: false,
                }),
                specs: Lock::new(SharedSpecs::new().with_groups(groups)),
                response_timeout: options.response_timeout,
                timer: options.timer,
            }),
        })
    }

    /// Adds a device: plans its endpoints, gives them their stable numbers, applies persisted
    /// start-up values and adds the endpoints to the node.
    ///
    /// The returned handle is how the adapter reports values and events for the device. A
    /// device whose key was numbered before gets its old endpoint numbers back.
    ///
    /// The bridge keeps the specification for [`DeviceHandle::spec`]. An adapter that keeps it
    /// as well passes an `Arc<DeviceSpec>` and shares it with the bridge instead of handing
    /// over a copy; a plain [`DeviceSpec`] is taken as it is.
    ///
    /// # Errors
    ///
    /// [`Error::DuplicateDevice`] when the key is added already, [`Error::InvalidSpec`] for an
    /// inconsistent specification, [`Error::MissingInitialValue`], [`Error::InvalidValue`],
    /// [`Error::UnknownPart`] and [`Error::UnknownAttribute`] for the initial values,
    /// [`Error::EndpointsExhausted`] when no number is free, [`Error::Storage`] when the
    /// numbering cannot be persisted, and the engine's errors for the endpoints, wrapped.
    /// Nothing of the device is left on the node after an error.
    pub async fn add_device(
        &self,
        spec: impl Into<Arc<DeviceSpec>>,
        initial: InitialValues,
    ) -> Result<DeviceHandle, Error> {
        self.add_device_with(spec, initial, DeviceOptions::default())
            .await
    }

    /// Adds a device with options; [`add_device`](Self::add_device) is this with the default
    /// [`DeviceOptions`].
    ///
    /// # Errors
    ///
    /// As [`add_device`](Self::add_device).
    pub async fn add_device_with(
        &self,
        spec: impl Into<Arc<DeviceSpec>>,
        initial: InitialValues,
        options: DeviceOptions,
    ) -> Result<DeviceHandle, Error> {
        let spec: Arc<DeviceSpec> = spec.into();
        let inner = &self.inner;
        let key = spec.key.clone();
        let numbers = inner.state.with(|state| {
            if state.devices.contains_key(&key) {
                return Err(Error::DuplicateDevice(key.clone()));
            }
            let parent = if spec.is_composed() {
                Some(state.assign(Slot::parent(&key))?)
            } else {
                None
            };
            let mut parts = Vec::with_capacity(spec.parts.len());
            for index in 0..spec.parts.len() {
                let part = PartIndex::try_from(index).map_err(|_| Error::InvalidSpec {
                    key: key.clone(),
                    reason: String::from("too many parts"),
                })?;
                parts.push(state.assign(Slot::part(&key, part))?);
            }
            // Before any endpoint is served: a number a controller has seen must survive a
            // crash. Numbers reserved for a batch are written already.
            inner.persist_unsaved_numbering(state)?;
            Ok(Numbers { parent, parts })
        })?;

        let persisted = load_persisted(&*inner.storage, &key)?;
        let lookup = |slot: u16, attribute: Attribute| {
            let (cluster, id) = attribute.path();
            persisted.get(&(slot, cluster, id)).cloned()
        };
        // Only a device with unknown values has anything remembered, or to remember.
        let layout = if initial.has_unknown() {
            remembered::layout(&spec)
        } else {
            Vec::new()
        };
        let last_reported = if layout.is_empty() {
            BTreeMap::new()
        } else {
            inner.state.with(|state| {
                let values = state.remembered.of(&key, &layout);
                // Values of another layout were dropped: that is to be written.
                inner.arm_remember(state);
                values
            })
        };
        let last = |slot: u16, attribute: Attribute| {
            let (cluster, id) = attribute.path();
            last_reported.get(&(slot, cluster, id)).cloned()
        };
        let DevicePlan {
            endpoints,
            descriptions,
            unknown,
        } = inner.specs.with(|specs| {
            let stored = Stored {
                persisted: &lookup,
                remembered: &last,
            };
            plan_device_with(&spec, &initial, &numbers, stored, specs)
        })?;
        let (start_up_changes, start_up_commands) = start_up(&key, &endpoints);

        // The engine gets each description for good; the bridge keeps no copy of it.
        let mut added = Vec::with_capacity(descriptions.len());
        for description in descriptions {
            let id = description.id;
            if let Err(error) = inner.node.add_endpoint(description).await {
                // Roll back: removing a parent removes its children; remove whatever is left.
                for id in added.iter().rev() {
                    let _ = inner.node.remove_endpoint(*id).await;
                }
                return Err(error.into());
            }
            added.push(id);
        }
        if !start_up_changes.is_empty() {
            inner.node.set_attributes(start_up_changes.clone()).await?;
        }

        inner.state.with(|state| {
            let mut device = Device {
                spec,
                endpoints,
                persisted,
                unknown,
                layout,
                confirm: options.confirm_commands,
            };
            for change in start_up_changes {
                if let Some(planned) = device.endpoint_mut(change.endpoint) {
                    planned
                        .values
                        .insert((change.cluster, change.attribute), change.value);
                }
            }
            for endpoint in &device.endpoints {
                state
                    .by_endpoint
                    .insert(endpoint.plan.endpoint, key.clone());
            }
            state.devices.insert(key.clone(), device);
            let had_commands = !start_up_commands.is_empty();
            state.queued.extend(start_up_commands);
            if had_commands {
                state.wake();
            }
        });
        Ok(DeviceHandle {
            inner: Arc::clone(inner),
            key,
        })
    }

    /// Says that the devices are added that the node had before it was restarted, as far as
    /// they will be: from now on the node reports to its subscribers and answers controllers.
    ///
    /// A node that starts commissioned is silent until this call, because a controller that
    /// is shown only some of its devices may take the others for removed. Every host makes
    /// it once after the start, also when a device could not be added; the supervisor of
    /// `matter-rs-adapter-api` does it for its adapters. On a node that is not commissioned,
    /// and when it is made again, it changes nothing.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn devices_ready(&self) -> Result<(), Error> {
        Ok(self.inner.node.endpoints_ready().await?)
    }

    /// Numbers the endpoints of a batch of devices before they are added, and writes the
    /// numbering once for the whole batch.
    ///
    /// Each item is a device key, the number of parts of its specification and its layout; a
    /// composed device with more than one part gets a parent endpoint as well, as
    /// [`add_device`](Self::add_device) gives it. A slot numbered before keeps its number.
    /// Nothing is added to the node: a later `add_device` of these devices takes the reserved
    /// numbers without writing the numbering again. Adding the devices one by one without this writes the whole numbering once per
    /// device, which grows with the square of the number of devices.
    ///
    /// The numbers stay reserved like those of a removed device until the device is forgotten.
    /// Items without parts are skipped; `add_device` refuses such a specification anyway.
    ///
    /// # Errors
    ///
    /// [`Error::EndpointsExhausted`] when no number is free, [`Error::Storage`] when the
    /// numbering cannot be written. The numbers assigned before the error stay reserved; the
    /// next `add_device` writes them before it serves an endpoint.
    pub fn reserve_numbers<'k>(
        &self,
        devices: impl IntoIterator<Item = (&'k DeviceKey, usize, Layout)>,
    ) -> Result<(), Error> {
        self.inner.state.with(|state| {
            let assigned = devices.into_iter().try_for_each(|(key, parts, layout)| {
                if parts > 1 && layout == Layout::Composed {
                    state.assign(Slot::parent(key))?;
                }
                for index in 0..parts {
                    let Ok(part) = PartIndex::try_from(index) else {
                        break;
                    };
                    state.assign(Slot::part(key, part))?;
                }
                Ok::<_, Error>(())
            });
            // What was assigned is written even when the batch stopped early.
            let persisted = self.inner.persist_unsaved_numbering(state);
            assigned.and(persisted)
        })
    }

    /// Removes a device from the node. Its endpoint numbers stay reserved, so that the same key
    /// gets them back when it is added again; its persisted and its remembered values stay as
    /// well.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`] when no device has this key; the engine's errors, wrapped.
    pub async fn remove_device(&self, key: &DeviceKey) -> Result<(), Error> {
        let device = self.inner.state.with(|state| {
            let device = state
                .devices
                .remove(key)
                .ok_or_else(|| Error::UnknownDevice(key.clone()))?;
            for endpoint in &device.endpoints {
                state.by_endpoint.remove(&endpoint.plan.endpoint);
            }
            Ok::<_, Error>(device)
        })?;
        // A top endpoint takes its children with it.
        let tops: Vec<EndpointId> = device.tops().map(|top| top.plan.endpoint).collect();
        for top in tops {
            self.inner.node.remove_endpoint(top).await?;
        }
        Ok(())
    }

    /// Forgets a device: removes it if it is added, releases its endpoint numbers and deletes
    /// its persisted and its remembered values. A device added later under the same key is a
    /// new device.
    ///
    /// # Errors
    ///
    /// The engine's errors when the device was added and cannot be removed, wrapped;
    /// [`Error::Storage`] when the storage fails.
    pub async fn forget_device(&self, key: &DeviceKey) -> Result<(), Error> {
        match self.remove_device(key).await {
            Ok(()) | Err(Error::UnknownDevice(_)) => {}
            Err(error) => return Err(error),
        }
        self.inner.state.with(|state| {
            state.numbering.forget(key);
            state.remembered.forget(key);
            // With the next write of the remembered values; until then a device of this key
            // finds nothing, because the bridge reads the record only when it starts.
            self.inner.arm_remember(state);
            self.inner.persist_numbering(state)?;
            self.inner.storage.remove(&attributes_key(key))?;
            Ok(())
        })
    }

    /// A handle for an added device.
    #[must_use]
    pub fn device(&self, key: &DeviceKey) -> Option<DeviceHandle> {
        self.inner.state.with(|state| {
            state.devices.contains_key(key).then(|| DeviceHandle {
                inner: Arc::clone(&self.inner),
                key: key.clone(),
            })
        })
    }

    /// The keys of the added devices, in order.
    #[must_use]
    pub fn devices(&self) -> Vec<DeviceKey> {
        self.inner
            .state
            .with(|state| state.devices.keys().cloned().collect())
    }

    /// The endpoint numbers currently reserved, added devices and removed ones alike.
    #[must_use]
    pub fn reserved_endpoints(&self) -> Vec<EndpointId> {
        self.inner
            .state
            .with(|state| state.numbering.reserved().collect())
    }

    /// Waits for the next command for a device, skipping the node's lifecycle events.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with [`matter_rs_engine::Error::NotRunning`] once the node has stopped.
    pub async fn next_command(&self) -> Result<CommandEvent, Error> {
        loop {
            if let BridgeEvent::Command(command) = self.next_event().await? {
                return Ok(command);
            }
        }
    }

    /// Waits for the next event: a device command or a change of the node.
    ///
    /// One task pulls events; it is the task that applies the cluster semantics, answers the
    /// Matter clients and sweeps the raw responses that timed out.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with [`matter_rs_engine::Error::NotRunning`] once the node has stopped.
    pub async fn next_event(&self) -> Result<BridgeEvent, Error> {
        loop {
            if let Some(command) = self.inner.state.with(|state| state.queued.pop_front()) {
                return Ok(BridgeEvent::Command(command));
            }
            for correlation in self.inner.expired() {
                let _ = self
                    .inner
                    .node
                    .respond(correlation, Response::status(Status::Failure))
                    .await;
            }
            for (endpoint, positions_reported) in self.inner.expired_travel() {
                self.inner.end_movement(endpoint, positions_reported).await;
            }
            self.inner.save_remembered_when_due();
            let Some(event) = self.wait_engine().await? else {
                continue;
            };
            let outcome = match event {
                Event::CommandInvoked {
                    correlation,
                    endpoint,
                    cluster,
                    command,
                    payload,
                    ..
                } => {
                    self.inner
                        .handle_command(correlation, endpoint, cluster, command, &payload)
                        .await
                }
                Event::WriteRequested {
                    correlation,
                    endpoint,
                    cluster,
                    attribute,
                    value,
                    ..
                } => {
                    self.inner
                        .handle_write(correlation, endpoint, cluster, attribute, value)
                        .await
                }
                Event::CommissioningChanged(state) => {
                    return Ok(BridgeEvent::CommissioningChanged(state));
                }
                Event::FabricAdded(fabric) => return Ok(BridgeEvent::FabricAdded(fabric)),
                Event::FabricRemoved(index) => return Ok(BridgeEvent::FabricRemoved(index)),
                Event::Stopped(reason) => return Ok(BridgeEvent::Stopped(reason)),
                _ => continue,
            };
            if let Some(command) = outcome {
                return Ok(BridgeEvent::Command(command));
            }
        }
    }

    /// Waits for the engine's next event, or returns `None` when the bridge has something to
    /// do of its own (a queued command, a dropped or timed-out response).
    fn wait_engine(&self) -> impl Future<Output = Result<Option<Event>, Error>> + Send + '_ {
        let inner = Arc::clone(&self.inner);
        let mut engine_event = self.inner.node.next_event();
        core::future::poll_fn(move |cx| {
            let own_work = inner.state.with(|state| {
                state.waker = Some(cx.waker().clone());
                let mut own_work = !state.queued.is_empty();
                for pending in &mut state.pending {
                    if let Some(deadline) = &mut pending.deadline
                        && deadline.as_mut().poll(cx).is_ready()
                    {
                        pending.deadline = None;
                        pending.timed_out = true;
                    }
                    if pending.timed_out || pending.shared.dropped.load(Ordering::Acquire) {
                        own_work = true;
                    }
                }
                for travel in &mut state.travel {
                    if !travel.expired && travel.deadline.as_mut().poll(cx).is_ready() {
                        travel.expired = true;
                    }
                    own_work |= travel.expired;
                }
                if let Some(deadline) = &mut state.remember_deadline
                    && deadline.as_mut().poll(cx).is_ready()
                {
                    state.remember_deadline = None;
                    state.remember_due = true;
                }
                own_work |= state.remember_due;
                own_work
            });
            if own_work {
                return Poll::Ready(Ok(None));
            }
            engine_event
                .as_mut()
                .poll(cx)
                .map(|result| result.map(Some).map_err(Error::from))
        })
    }

    /// The current commissioning state of the node.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn commissioning_state(&self) -> Result<CommissioningState, Error> {
        Ok(self.inner.node.commissioning_state().await?)
    }

    /// The pairing information a commissioner needs; both codes are secrets.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn pairing_info(&self) -> Result<PairingInfo, Error> {
        Ok(self.inner.node.pairing_info().await?)
    }

    /// What the node does about advertising over Bluetooth right now.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn bluetooth_advertising(
        &self,
    ) -> Result<matter_rs_engine::BluetoothAdvertising, Error> {
        Ok(self.inner.node.bluetooth_advertising().await?)
    }

    /// Where the node stands with the Wi-Fi of its host.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn host_wifi(&self) -> Result<matter_rs_engine::HostWifiState, Error> {
        Ok(self.inner.node.host_wifi().await?)
    }

    /// Opens a commissioning window.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn open_commissioning_window(
        &self,
        window: Window,
        timeout: Duration,
    ) -> Result<(), Error> {
        Ok(self
            .inner
            .node
            .open_commissioning_window(window, timeout)
            .await?)
    }

    /// Closes the commissioning window.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn close_commissioning_window(&self) -> Result<(), Error> {
        Ok(self.inner.node.close_commissioning_window().await?)
    }

    /// The fabrics the node is part of.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn fabrics(&self) -> Result<Vec<FabricInfo>, Error> {
        Ok(self.inner.node.fabrics().await?)
    }

    /// Removes the node from a fabric.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped.
    pub async fn remove_fabric(&self, fabric: FabricIndex) -> Result<(), Error> {
        Ok(self.inner.node.remove_fabric(fabric).await?)
    }

    /// Resets the node to factory state: the engine forgets its fabrics, the bridge forgets the
    /// endpoint numbers of every device that is not added right now, every persisted
    /// attribute value and the remembered values of the devices that are not added. The added
    /// devices keep their endpoints, their numbers and what their sources reported last.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped; [`Error::Storage`] when the storage fails.
    pub async fn factory_reset(&self) -> Result<(), Error> {
        self.inner.node.factory_reset().await?;
        self.inner.state.with(|state| {
            let live: Vec<DeviceKey> = state.devices.keys().cloned().collect();
            let forgotten = state.numbering.retain(&live);
            state.remembered.retain(&live);
            self.inner.arm_remember(state);
            for device in state.devices.values_mut() {
                device.persisted.clear();
            }
            self.inner.persist_numbering(state)?;
            for key in live.iter().chain(&forgotten) {
                self.inner.storage.remove(&attributes_key(key))?;
            }
            Ok(())
        })
    }

    /// The limits of the engine.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.inner.node.capabilities()
    }

    /// Stops the node. The last event is [`BridgeEvent::Stopped`]. The values remembered from
    /// the sources are written first when they changed since the last write.
    ///
    /// # Errors
    ///
    /// The engine's errors, wrapped; [`Error::Storage`] when the remembered values cannot be
    /// written (the node is stopped all the same).
    pub async fn stop(&self) -> Result<(), Error> {
        let saved = self
            .inner
            .state
            .with(|state| self.inner.save_remembered(state));
        self.inner.node.stop().await?;
        saved
    }
}

impl Inner {
    /// The pending responses that are dropped or timed out, marked answered so that nobody
    /// answers them twice, and removed from the list.
    fn expired(&self) -> Vec<Correlation> {
        self.state.with(|state| {
            let mut expired = Vec::new();
            state.pending.retain(|pending| {
                if pending.shared.answered.load(Ordering::Acquire) {
                    return false;
                }
                if pending.timed_out || pending.shared.dropped.load(Ordering::Acquire) {
                    pending.shared.answered.store(true, Ordering::Release);
                    expired.push(pending.correlation);
                    return false;
                }
                true
            });
            expired
        })
    }

    /// Starts the timeout of the movement a covering has right now, or ends the timeout when it
    /// does not move: a command restarts it, a position report that leaves the covering moving
    /// restarts it, one that stops it cancels it. Nothing for coverings whose adapter reports
    /// the movement, and without a timer the movement never times out. `position_report` says
    /// that a reported position, not a command, is the reason.
    fn track_travel(&self, endpoint: EndpointId, position_report: bool) {
        self.state.with(|state| {
            let reported_before = state
                .travel
                .iter()
                .any(|travel| travel.endpoint == endpoint && travel.positions_reported);
            state.travel.retain(|travel| travel.endpoint != endpoint);
            let Some((_, device, planned)) = state.device_of(endpoint) else {
                return;
            };
            if !derived_movement_runs(planned) {
                return;
            }
            let timeout = planned
                .plan
                .part
                .and_then(|part| device.spec.parts.get(usize::from(part)))
                .and_then(|part| part.travel_timeout)
                .unwrap_or(DEFAULT_TRAVEL_TIMEOUT);
            if let Some(timer) = &self.timer {
                let deadline = timer.sleep(timeout);
                state.travel.push(Travel {
                    endpoint,
                    deadline,
                    expired: false,
                    positions_reported: position_report || reported_before,
                });
                // The product loop polls the deadline; a report comes from another task, which
                // must have it polled for the timeout to wake the loop at all.
                state.wake();
            }
        });
    }

    /// The endpoints whose movement timed out, removed from the list, each with whether its
    /// source reported a position during the movement.
    fn expired_travel(&self) -> Vec<(EndpointId, bool)> {
        self.state.with(|state| {
            let mut expired = Vec::new();
            state.travel.retain(|travel| {
                if travel.expired {
                    expired.push((travel.endpoint, travel.positions_reported));
                }
                !travel.expired
            });
            expired
        })
    }

    /// Ends the movement of a covering whose source stayed silent. The targets follow the
    /// positions when the source reported any during the movement, and stay otherwise.
    async fn end_movement(&self, endpoint: EndpointId, positions_reported: bool) {
        let changes = self.state.with(|state| {
            let (_, _, planned) = state.device_of(endpoint)?;
            Some(end_derived_movement(planned, positions_reported))
        });
        if let Some(changes) = changes.filter(|changes| !changes.is_empty()) {
            let _ = self.apply(endpoint, changes, Status::Success).await;
        }
    }

    /// Registers a request that waits for the adapter's answer, under the response timeout.
    fn register(&self, correlation: Correlation) -> Arc<PendingShared> {
        let shared = Arc::new(PendingShared {
            answered: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
        });
        let deadline = self
            .timer
            .as_ref()
            .map(|timer| timer.sleep(self.response_timeout));
        self.state.with(|state| {
            state.pending.push(Pending {
                correlation,
                shared: Arc::clone(&shared),
                deadline,
                timed_out: false,
            });
        });
        shared
    }

    fn register_pending(self: &Arc<Self>, correlation: Correlation) -> ResponseHandle {
        ResponseHandle {
            inner: Arc::clone(self),
            correlation,
            shared: self.register(correlation),
            write: None,
        }
    }

    /// Registers a request whose commands wait for the adapter's confirmation and hands the
    /// commands out, each with its confirmation: the first back, the rest queued. Nothing of
    /// `deferred` happens before the last of them is confirmed.
    fn defer(
        self: &Arc<Self>,
        correlation: Correlation,
        key: DeviceKey,
        part: Option<PartIndex>,
        commands: Vec<DeviceCommand>,
        deferred: Deferred,
    ) -> Option<CommandEvent> {
        let shared = self.register(correlation);
        let group = Arc::new(Group {
            remaining: AtomicUsize::new(commands.len()),
            deferred: Lock::new(Some(deferred)),
        });
        let mut events = commands.into_iter().map(|command| CommandEvent {
            key: key.clone(),
            part,
            command,
            confirmation: Some(Confirmation {
                inner: Arc::clone(self),
                correlation,
                shared: Arc::clone(&shared),
                group: Arc::clone(&group),
                settled: false,
            }),
        });
        let first = events.next()?;
        // Called by the task that pulls events, which takes the queued ones before it waits.
        self.state.with(|state| state.queued.extend(events));
        Some(first)
    }

    /// Carries out a request whose commands were all confirmed and answers it.
    async fn complete(&self, correlation: Correlation, deferred: Deferred) -> Status {
        let Deferred {
            endpoint,
            changes,
            covering,
            write,
        } = deferred;
        let status = match write {
            Some(write) => {
                let persisted = !write.persist
                    || self
                        .persist(
                            &write.key,
                            write.slot_part,
                            write.cluster,
                            write.attribute,
                            &write.stored,
                        )
                        .is_ok();
                let status = if persisted {
                    Status::Success
                } else {
                    Status::Failure
                };
                let _ = self
                    .node
                    .respond(correlation, Response::status(status))
                    .await;
                if status.is_success() {
                    self.state.with(|state| {
                        state.store_value(endpoint, write.cluster, write.attribute, write.stored);
                    });
                    // As for a write answered at once: a value the engine refuses now is the
                    // adapter's to correct with its next report.
                    let _ = self.apply(endpoint, changes, Status::Success).await;
                }
                status
            }
            None => {
                let status = self.apply(endpoint, changes, Status::Success).await;
                let _ = self
                    .node
                    .respond(correlation, Response::status(status))
                    .await;
                status
            }
        };
        if status.is_success() && covering {
            self.track_travel(endpoint, false);
        }
        status
    }

    async fn handle_command(
        self: &Arc<Self>,
        correlation: Correlation,
        endpoint: EndpointId,
        cluster: ClusterId,
        command: matter_rs_engine::CommandId,
        payload: &Value,
    ) -> Option<CommandEvent> {
        let translated = self.state.with(|state| {
            let (key, device, planned) = state.device_of(endpoint)?;
            Some((
                key.clone(),
                planned.plan.part,
                device.confirm,
                translate_command(planned, cluster, command, payload),
            ))
        });
        let Some((key, part, confirm, outcome)) = translated else {
            let _ = self
                .node
                .respond(correlation, Response::status(Status::UnsupportedEndpoint))
                .await;
            return None;
        };
        match outcome {
            CommandOutcome::Handled(translation)
                if confirm
                    && translation.status.is_success()
                    && translation.commands.iter().any(DeviceCommand::confirmable) =>
            {
                let deferred = Deferred {
                    endpoint,
                    changes: translation.changes,
                    covering: cluster == window_covering::CLUSTER,
                    write: None,
                };
                self.defer(correlation, key, part, translation.commands, deferred)
            }
            CommandOutcome::Handled(translation) => {
                let status = self
                    .apply(endpoint, translation.changes, translation.status)
                    .await;
                let _ = self
                    .node
                    .respond(correlation, Response::status(status))
                    .await;
                if status.is_success() && cluster == window_covering::CLUSTER {
                    self.track_travel(endpoint, false);
                }
                if status.is_success() {
                    self.queue(key, part, translation.commands)
                } else {
                    None
                }
            }
            CommandOutcome::Forward => {
                let response = self.register_pending(correlation);
                Some(CommandEvent {
                    key,
                    part,
                    command: DeviceCommand::Raw {
                        cluster,
                        command,
                        payload: payload.clone(),
                        response,
                    },
                    confirmation: None,
                })
            }
        }
    }

    async fn handle_write(
        self: &Arc<Self>,
        correlation: Correlation,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> Option<CommandEvent> {
        let translated = self.state.with(|state| {
            let (key, device, planned) = state.device_of(endpoint)?;
            Some((
                key.clone(),
                planned.plan.part,
                planned.slot_part,
                device.confirm,
                device.spec.is_split(),
                translate_write(planned, cluster, attribute, &value),
            ))
        });
        let Some((key, part, slot_part, confirm, split, outcome)) = translated else {
            let _ = self
                .node
                .respond(correlation, Response::status(Status::UnsupportedEndpoint))
                .await;
            return None;
        };
        match outcome {
            WriteOutcome::Accepted {
                stored,
                persist,
                changes,
                commands,
            } if confirm && commands.iter().any(DeviceCommand::confirmable) => {
                let deferred = Deferred {
                    endpoint,
                    changes,
                    covering: false,
                    write: Some(DeferredWrite {
                        key: key.clone(),
                        slot_part,
                        cluster,
                        attribute,
                        stored,
                        persist,
                    }),
                };
                self.defer(correlation, key, part, commands, deferred)
            }
            WriteOutcome::Accepted {
                stored,
                persist,
                changes,
                commands,
            } => {
                let mut status = Status::Success;
                if persist
                    && let Err(error) = self.persist(&key, slot_part, cluster, attribute, &stored)
                {
                    let _ = error;
                    status = Status::Failure;
                }
                let _ = self
                    .node
                    .respond(correlation, Response::status(status))
                    .await;
                if !status.is_success() {
                    return None;
                }
                self.state
                    .with(|state| state.store_value(endpoint, cluster, attribute, stored));
                // What changes with the written value. The write is answered already; a
                // value the engine refuses now is the adapter's to correct with its next
                // report.
                let _ = self.apply(endpoint, changes, Status::Success).await;
                // A rename belongs to the device, not to a part; in the split layout each part
                // is a device of its own, and the rename names the part.
                let part = if (cluster, attribute) == (bdbi::CLUSTER, bdbi::NODE_LABEL) && !split {
                    None
                } else {
                    part
                };
                self.queue(key, part, commands)
            }
            WriteOutcome::Rejected(status) => {
                let _ = self
                    .node
                    .respond(correlation, Response::status(status))
                    .await;
                None
            }
            WriteOutcome::Forward => {
                let mut response = self.register_pending(correlation);
                response.write = Some((endpoint, cluster, attribute, value.clone()));
                Some(CommandEvent {
                    key,
                    part,
                    command: DeviceCommand::Write {
                        attribute: Attribute::from_path(cluster, attribute),
                        value,
                        response,
                    },
                    confirmation: None,
                })
            }
        }
    }

    /// Sets the changes a translation produced and returns the status to answer: the
    /// translation's own, or `Failure` when the engine refused the values.
    async fn apply(
        &self,
        endpoint: EndpointId,
        changes: Vec<(ClusterId, AttributeId, Value)>,
        status: Status,
    ) -> Status {
        if !status.is_success() || changes.is_empty() {
            return status;
        }
        let values: Vec<AttributeValue> = changes
            .into_iter()
            .map(|(cluster, attribute, value)| AttributeValue {
                endpoint,
                cluster,
                attribute,
                value,
            })
            .collect();
        if self.node.set_attributes(values.clone()).await.is_err() {
            return Status::Failure;
        }
        self.state.with(|state| {
            for value in values {
                state.store_value(value.endpoint, value.cluster, value.attribute, value.value);
            }
        });
        Status::Success
    }

    /// Hands the first command back and queues the rest.
    fn queue(
        &self,
        key: DeviceKey,
        part: Option<PartIndex>,
        commands: Vec<DeviceCommand>,
    ) -> Option<CommandEvent> {
        let mut commands = commands.into_iter();
        let first = commands.next()?;
        self.state.with(|state| {
            for command in commands {
                state.queued.push_back(CommandEvent {
                    key: key.clone(),
                    part,
                    command,
                    confirmation: None,
                });
            }
        });
        Some(CommandEvent {
            key,
            part,
            command: first,
            confirmation: None,
        })
    }

    /// Writes the numbering to the storage. Called with the state locked, so that two changes
    /// cannot overwrite each other's entries. Until the write succeeds the numbering counts as
    /// unsaved, so that the next add writes it before it serves an endpoint.
    fn persist_numbering(&self, state: &mut State) -> Result<(), Error> {
        state.numbering_unsaved = true;
        self.storage.store(MAP_KEY, &state.numbering.encode_map())?;
        self.storage
            .store(NEXT_KEY, &state.numbering.encode_next())?;
        state.numbering_unsaved = false;
        Ok(())
    }

    /// Writes the numbering when it has slots the storage does not have yet.
    fn persist_unsaved_numbering(&self, state: &mut State) -> Result<(), Error> {
        if state.numbering_unsaved {
            self.persist_numbering(state)
        } else {
            Ok(())
        }
    }

    /// Starts the wait for the next write of the remembered values, when they changed and no
    /// wait runs. Without a timer they are written when the bridge stops, and only then.
    fn arm_remember(&self, state: &mut State) {
        if !state.remembered.is_unsaved() || state.remember_due || state.remember_deadline.is_some()
        {
            return;
        }
        if let Some(timer) = &self.timer {
            state.remember_deadline = Some(timer.sleep(REMEMBER_INTERVAL));
            // The product loop polls the deadline; it must see it to be woken by it.
            state.wake();
        }
    }

    /// Writes the remembered values when they changed since the last write.
    fn save_remembered(&self, state: &mut State) -> Result<(), Error> {
        state.remember_due = false;
        state.remember_deadline = None;
        if !state.remembered.is_unsaved() {
            return Ok(());
        }
        self.storage
            .store(REMEMBERED_KEY, &state.remembered.encode())?;
        state.remembered.saved();
        Ok(())
    }

    /// Writes the remembered values when their interval has passed. A write that fails is
    /// tried again after the next interval: the values are a cache, and the sources stand in
    /// for what is lost.
    fn save_remembered_when_due(&self) {
        self.state.with(|state| {
            if state.remember_due && self.save_remembered(state).is_err() {
                self.arm_remember(state);
            }
        });
    }

    /// Takes a value the adapter reported for an attribute it added as unknown: the attribute
    /// has a value from now on, and the value is remembered for the next start.
    fn remember(&self, key: &DeviceKey, part: PartIndex, attribute: Attribute, value: &Value) {
        self.state.with(|state| {
            let Some(device) = state.devices.get_mut(key) else {
                return;
            };
            let Some(entry) = device
                .unknown
                .iter_mut()
                .find(|(p, a, _)| *p == part && *a == attribute)
            else {
                return;
            };
            entry.2 = true;
            let (cluster, id) = attribute.path();
            let path = (part, cluster, id);
            if state.remembered.record(key, &device.layout, path, value) {
                self.arm_remember(state);
            }
        });
    }

    /// Persists a written value in the device's entry.
    fn persist(
        &self,
        key: &DeviceKey,
        slot_part: u16,
        cluster: ClusterId,
        attribute: AttributeId,
        value: &Value,
    ) -> Result<(), Error> {
        self.state.with(|state| {
            let Some(device) = state.devices.get_mut(key) else {
                return Ok(());
            };
            let path = (slot_part, cluster, attribute);
            let before = device.persisted.insert(path, value.clone());
            let encoded = encode_persisted(&device.persisted);
            let stored = self.storage.store(&attributes_key(key), &encoded);
            if stored.is_err() {
                // The write is refused: what was written before still holds.
                match before {
                    Some(before) => device.persisted.insert(path, before),
                    None => device.persisted.remove(&path),
                };
            }
            Ok(stored?)
        })
    }
}

/// The storage key of a device's persisted values.
fn attributes_key(key: &DeviceKey) -> String {
    alloc::format!("{ATTRIBUTES_KEY_PREFIX}{key}")
}

/// Encodes the persisted values of a device: a version byte `1`, then per value the slot part
/// (`u16`), the cluster (`u32`), the attribute (`u32`), the length of the encoded value (`u16`)
/// and the value in the encoding of the `encoding` module, all big-endian.
pub(crate) fn encode_persisted(values: &BTreeMap<(u16, ClusterId, AttributeId), Value>) -> Vec<u8> {
    let mut out = alloc::vec![ATTRIBUTES_VERSION];
    for ((slot, cluster, attribute), value) in values {
        let Some(encoded) = encoding::encode(value) else {
            continue;
        };
        out.extend(slot.to_be_bytes());
        out.extend(cluster.raw().to_be_bytes());
        out.extend(attribute.raw().to_be_bytes());
        out.extend(
            u16::try_from(encoded.len())
                .unwrap_or(u16::MAX)
                .to_be_bytes(),
        );
        out.extend(encoded);
    }
    out
}

pub(crate) fn decode_persisted(
    bytes: &[u8],
) -> Result<BTreeMap<(u16, ClusterId, AttributeId), Value>, String> {
    let Some((&version, mut rest)) = bytes.split_first() else {
        return Err(String::from("the entry is empty"));
    };
    if version != ATTRIBUTES_VERSION {
        return Err(alloc::format!("unknown entry version {version}"));
    }
    let mut values = BTreeMap::new();
    while !rest.is_empty() {
        if rest.len() < 12 {
            return Err(String::from("truncated entry"));
        }
        let slot = u16::from_be_bytes([rest[0], rest[1]]);
        let cluster = u32::from_be_bytes([rest[2], rest[3], rest[4], rest[5]]);
        let attribute = u32::from_be_bytes([rest[6], rest[7], rest[8], rest[9]]);
        let length = usize::from(u16::from_be_bytes([rest[10], rest[11]]));
        rest = &rest[12..];
        if rest.len() < length {
            return Err(String::from("truncated value"));
        }
        let value = encoding::decode(&rest[..length])?;
        rest = &rest[length..];
        values.insert(
            (slot, ClusterId::new(cluster), AttributeId::new(attribute)),
            value,
        );
    }
    Ok(values)
}

fn load_persisted(
    storage: &dyn Storage,
    key: &DeviceKey,
) -> Result<BTreeMap<(u16, ClusterId, AttributeId), Value>, Error> {
    let storage_key = attributes_key(key);
    match storage.load(&storage_key)? {
        None => Ok(BTreeMap::new()),
        Some(bytes) => decode_persisted(&bytes).map_err(|reason| Error::CorruptState {
            key: storage_key,
            reason,
        }),
    }
}

/// The start-up attributes of a freshly planned device: the values to set and the commands for
/// the adapter. Only persisted start-up attributes have an effect; without one the adapter's
/// initial value stands.
fn start_up(
    key: &DeviceKey,
    endpoints: &[PlannedEndpoint],
) -> (Vec<AttributeValue>, Vec<CommandEvent>) {
    let mut changes = Vec::new();
    let mut commands = Vec::new();
    for endpoint in endpoints {
        let id = endpoint.plan.endpoint;
        let get = |attribute: Attribute| endpoint.values.get(&attribute.path()).cloned();
        let mut change = |attribute: Attribute, value: Value| {
            let (cluster, attribute) = attribute.path();
            changes.push(AttributeValue {
                endpoint: id,
                cluster,
                attribute,
                value,
            });
        };
        let mut command = |command: DeviceCommand| {
            commands.push(CommandEvent {
                key: key.clone(),
                part: endpoint.plan.part,
                command,
                confirmation: None,
            });
        };
        if let Some(Value::U8(start_up)) = get(Attribute::StartUpOnOff)
            && let Some(Value::Bool(on)) = get(Attribute::OnOff)
        {
            let target = match start_up {
                on_off::START_UP_OFF => Some(false),
                on_off::START_UP_ON => Some(true),
                on_off::START_UP_TOGGLE => Some(!on),
                _ => None,
            };
            if let Some(target) = target
                && target != on
            {
                change(Attribute::OnOff, Value::Bool(target));
                command(DeviceCommand::SetOnOff { on: target });
            }
        }
        if let Some(Value::U8(start_up)) = get(Attribute::StartUpCurrentLevel) {
            let min = get(Attribute::Raw(
                level_control::CLUSTER,
                level_control::MIN_LEVEL,
            ))
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(level_control::LIGHTING_MIN_LEVEL);
            let max = get(Attribute::Raw(
                level_control::CLUSTER,
                level_control::MAX_LEVEL,
            ))
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(level_control::LIGHTING_MAX_LEVEL);
            let target = match start_up {
                level_control::START_UP_LEVEL_MINIMUM => Some(min),
                level_control::START_UP_LEVEL_PREVIOUS => None,
                level => Some(level.clamp(min, max)),
            };
            if let Some(target) = target
                && get(Attribute::CurrentLevel) != Some(Value::U8(target))
            {
                change(Attribute::CurrentLevel, Value::U8(target));
                command(DeviceCommand::SetLevel {
                    level: target,
                    transition: None,
                    on_off: None,
                });
            }
        }
        if let Some(Value::U16(start_up)) = get(Attribute::StartUpColorTemperatureMireds) {
            let min = get(Attribute::ColorTempPhysicalMinMireds)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0);
            let max = get(Attribute::ColorTempPhysicalMaxMireds)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(color_control::MAX_COLOR_COORDINATE);
            let target = start_up.clamp(min, max.max(min));
            if get(Attribute::ColorTemperatureMireds) != Some(Value::U16(target)) {
                change(Attribute::ColorTemperatureMireds, Value::U16(target));
                change(
                    Attribute::ColorMode,
                    Value::U8(color_control::MODE_COLOR_TEMPERATURE),
                );
                change(
                    Attribute::Raw(color_control::CLUSTER, color_control::ENHANCED_COLOR_MODE),
                    Value::U8(color_control::MODE_COLOR_TEMPERATURE),
                );
                command(DeviceCommand::SetColorTemperature {
                    mireds: target,
                    transition: None,
                });
            }
        }
    }
    (changes, commands)
}

/// The adapter's handle on an added device.
///
/// Cloning the handle gives another handle on the same device. A handle of a removed device
/// fails every operation with [`Error::UnknownDevice`].
#[derive(Clone)]
pub struct DeviceHandle {
    inner: Arc<Inner>,
    key: DeviceKey,
}

impl fmt::Debug for DeviceHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceHandle")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl DeviceHandle {
    /// The key of the device.
    #[must_use]
    pub fn key(&self) -> &DeviceKey {
        &self.key
    }

    /// The specification the device was added with, with the name
    /// [`set_name`](Self::set_name) gave it since; the bridge's own reference, not a copy.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`] when the device was removed.
    pub fn spec(&self) -> Result<Arc<DeviceSpec>, Error> {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)
                .map(|device| Arc::clone(&device.spec))
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))
        })
    }

    /// The endpoints of the device, the parent of a composed device first: their numbers, the
    /// parts they serve and their semantic tags. The descriptions themselves are with the
    /// engine.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`] when the device was removed.
    pub fn endpoints(&self) -> Result<Vec<EndpointPlan>, Error> {
        self.inner.state.with(|state| {
            let device = state
                .devices
                .get(&self.key)
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))?;
            Ok(device.endpoints.iter().map(|e| e.plan.clone()).collect())
        })
    }

    /// The value the device currently reports for an attribute of a part.
    #[must_use]
    pub fn value(&self, part: PartIndex, attribute: Attribute) -> Option<Value> {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)?
                .endpoint(Some(part))?
                .values
                .get(&canonical(attribute).path())
                .cloned()
        })
    }

    /// The attributes the adapter added as unknown
    /// ([`InitialValues::unknown`](crate::InitialValues::unknown)) that have no value yet:
    /// required from the adapter, not nullable, never reported in this run and not remembered
    /// from an earlier one. What the node serves for them is the adapter's stand-in, so the
    /// adapter keeps the device unreachable while the list is not empty. Empty for a removed
    /// device.
    #[must_use]
    pub fn awaited(&self) -> Vec<(PartIndex, Attribute)> {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)
                .map_or_else(Vec::new, |device| {
                    device
                        .unknown
                        .iter()
                        .filter(|(_, _, known)| !known)
                        .map(|(part, attribute, _)| (*part, *attribute))
                        .collect()
                })
        })
    }

    /// Reports a new value of an attribute of a part; subscribers of the node are told.
    ///
    /// A value of an attribute the adapter added as unknown is remembered for the next start,
    /// see [`REMEMBER_INTERVAL`].
    ///
    /// The value is checked against the attribute's type and range. A change of a contact
    /// sensor's `StateValue` also emits the Boolean State `StateChange` event. A position a
    /// window covering reports ends the movement the bridge derived from the last command when
    /// it arrives at the target, passes it or turns away from it; a position on the way leaves
    /// the commanded target. The target position follows a covering that has stopped. A setpoint limit a
    /// thermostat reports is served as the absolute and as the current limit, and a system
    /// mode its features do not have is refused.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`], [`Error::UnknownPart`], [`Error::UnknownAttribute`],
    /// [`Error::InvalidValue`]; the engine's errors, wrapped.
    pub async fn set(
        &self,
        part: PartIndex,
        attribute: Attribute,
        value: impl Into<Value>,
    ) -> Result<(), Error> {
        let value = value.into();
        let attribute = canonical(attribute);
        let (endpoint, cluster, id, value, state_change, followers) =
            self.inner.state.with(|state| {
                let device = state
                    .devices
                    .get(&self.key)
                    .ok_or_else(|| Error::UnknownDevice(self.key.clone()))?;
                let planned = device
                    .endpoint(Some(part))
                    .ok_or_else(|| Error::UnknownPart {
                        key: self.key.clone(),
                        part,
                    })?;
                let spec = planned
                    .attribute(attribute)
                    .ok_or_else(|| Error::UnknownAttribute {
                        key: self.key.clone(),
                        part,
                        attribute,
                    })?;
                let value = spec.check(&value).map_err(|reason| Error::InvalidValue {
                    key: self.key.clone(),
                    part,
                    attribute,
                    reason,
                })?;
                check_report(planned, attribute, &value).map_err(|reason| Error::InvalidValue {
                    key: self.key.clone(),
                    part,
                    attribute,
                    reason,
                })?;
                let (cluster, id) = attribute.path();
                let state_change = attribute == Attribute::StateValue
                    && planned.values.get(&(cluster, id)) != Some(&value)
                    && planned
                        .cluster(cluster)
                        .is_some_and(|c| c.events.contains(&boolean_state::STATE_CHANGE));
                let followers = follow_report(planned, attribute, &value);
                Ok::<_, Error>((
                    planned.plan.endpoint,
                    cluster,
                    id,
                    value,
                    state_change,
                    followers,
                ))
            })?;
        if followers.is_empty() {
            self.inner
                .node
                .set_attribute(endpoint, cluster, id, value.clone())
                .await?;
            self.inner
                .state
                .with(|state| state.store_value(endpoint, cluster, id, value.clone()));
        } else {
            // The reported value and what follows from it, in one step.
            let mut values = Vec::with_capacity(followers.len() + 1);
            values.push(AttributeValue {
                endpoint,
                cluster,
                attribute: id,
                value: value.clone(),
            });
            values.extend(followers.into_iter().map(|(cluster, attribute, value)| {
                AttributeValue {
                    endpoint,
                    cluster,
                    attribute,
                    value,
                }
            }));
            self.inner.node.set_attributes(values.clone()).await?;
            self.inner.state.with(|state| {
                for value in values {
                    state.store_value(value.endpoint, value.cluster, value.attribute, value.value);
                }
            });
        }
        self.inner.remember(&self.key, part, attribute, &value);
        if matches!(attribute, Attribute::LiftPosition | Attribute::TiltPosition) {
            self.inner.track_travel(endpoint, true);
        }
        if state_change {
            self.inner
                .node
                .emit_event(
                    endpoint,
                    cluster,
                    boolean_state::STATE_CHANGE,
                    Value::Struct(alloc::vec![(0, value)]),
                )
                .await?;
        }
        Ok(())
    }

    /// Gives the device another name while it stays on the node: `NodeLabel` changes in place
    /// and subscribers of the node are told. No endpoint, value or number changes.
    ///
    /// The name replaces the one of the [specification](DeviceSpec::name) and is treated like
    /// it in every respect. It has at most 32 characters. In the split layout it is the name
    /// the parts without a name of their own are called after ([`DeviceSpec::part_name`]).
    ///
    /// A name a controller wrote ([`DeviceCommand::Rename`]) goes before it, exactly as when a
    /// device is added again with another name: the controller's name stays served, over
    /// restarts too, until the device is forgotten ([`Bridge::forget_device`]) or the node is
    /// reset, and nothing is reported. In the split layout that holds for each part on its own.
    ///
    /// The bridge does not store the name: after a restart it is the one the adapter adds the
    /// device with.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`]; [`Error::InvalidSpec`] for a name that is too long, which
    /// changes nothing; the engine's errors, wrapped. After one of those the call may be
    /// repeated.
    pub async fn set_name(&self, name: impl Into<String>) -> Result<(), Error> {
        let name = name.into();
        check_name(&self.key, &name)?;
        self.inner.state.with(|state| {
            let device = state
                .devices
                .get_mut(&self.key)
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))?;
            if device.spec.name != name {
                Arc::make_mut(&mut device.spec).name = name;
            }
            Ok::<_, Error>(())
        })?;
        for endpoint in self.top_endpoints()? {
            // Asked again after every change of the engine: a controller may write a name, or
            // another task set one, while the engine takes this one, and an older name must not
            // have the last word.
            let mut sent = None;
            while let Some(name) = self.name_to_send(endpoint, sent.as_ref())? {
                self.inner
                    .node
                    .set_attribute(endpoint, bdbi::CLUSTER, bdbi::NODE_LABEL, name.clone())
                    .await?;
                self.inner.state.with(|state| {
                    state.store_value(endpoint, bdbi::CLUSTER, bdbi::NODE_LABEL, name.clone());
                });
                sent = Some(name);
            }
        }
        Ok(())
    }

    /// The name a top endpoint is to serve, unless it is the one `sent` to the engine last or,
    /// when none was sent yet, the one it serves.
    fn name_to_send(
        &self,
        endpoint: EndpointId,
        sent: Option<&Value>,
    ) -> Result<Option<Value>, Error> {
        self.inner.state.with(|state| {
            let device = state
                .devices
                .get(&self.key)
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))?;
            Ok(device
                .tops()
                .find(|top| top.plan.endpoint == endpoint)
                .and_then(|top| {
                    let name = device.name_on(top)?;
                    let served = top.values.get(&(bdbi::CLUSTER, bdbi::NODE_LABEL));
                    (sent.or(served) != Some(&name)).then_some(name)
                }))
        })
    }

    /// Marks the device reachable or unreachable: sets `Reachable` and emits `ReachableChanged`
    /// on the device's top endpoint, and on the endpoint of every part of a split device.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`]; the engine's errors, wrapped.
    pub async fn set_reachable(&self, reachable: bool) -> Result<(), Error> {
        for endpoint in self.top_endpoints()? {
            self.inner.node.set_reachable(endpoint, reachable).await?;
            self.inner.state.with(|state| {
                state.store_value(
                    endpoint,
                    bridged_device::CLUSTER,
                    bridged_device::REACHABLE,
                    Value::Bool(reachable),
                );
            });
        }
        Ok(())
    }

    /// Whether the device is currently marked reachable.
    #[must_use]
    pub fn is_reachable(&self) -> bool {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)
                .is_some_and(Device::is_reachable)
        })
    }

    /// Whether the device's typed commands wait for the adapter's confirmation
    /// ([`DeviceOptions::confirm_commands`]); `false` for a removed device.
    #[must_use]
    pub fn confirms_commands(&self) -> bool {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)
                .is_some_and(|device| device.confirm)
        })
    }

    /// Reports an event of a part: switch input for a generic switch, or a raw event of an
    /// extra cluster.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`], [`Error::UnknownPart`], [`Error::UnsupportedEvent`] when the
    /// part does not produce the event; the engine's errors, wrapped.
    pub async fn emit(&self, part: PartIndex, event: DeviceEvent) -> Result<(), Error> {
        let (endpoint, cluster, id, payload, position) = self.inner.state.with(|state| {
            let device = state
                .devices
                .get(&self.key)
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))?;
            let planned = device
                .endpoint(Some(part))
                .ok_or_else(|| Error::UnknownPart {
                    key: self.key.clone(),
                    part,
                })?;
            let unsupported = || Error::UnsupportedEvent {
                key: self.key.clone(),
                part,
            };
            let (cluster, id, payload, position) = match event {
                DeviceEvent::Raw {
                    cluster,
                    event,
                    payload,
                } => (cluster, event, payload, None),
                other => translate_event(&other).ok_or_else(unsupported)?,
            };
            let listed = planned
                .cluster(cluster)
                .is_some_and(|c| c.events.contains(&id));
            if !listed {
                return Err(unsupported());
            }
            Ok::<_, Error>((planned.plan.endpoint, cluster, id, payload, position))
        })?;
        if let Some(position) = position {
            let (cluster, attribute) = Attribute::CurrentPosition.path();
            self.inner
                .node
                .set_attribute(endpoint, cluster, attribute, Value::U8(position))
                .await?;
            self.inner.state.with(|state| {
                state.store_value(endpoint, cluster, attribute, Value::U8(position));
            });
        }
        self.inner
            .node
            .emit_event(endpoint, cluster, id, payload)
            .await?;
        Ok(())
    }

    fn top_endpoints(&self) -> Result<Vec<EndpointId>, Error> {
        self.inner.state.with(|state| {
            state
                .devices
                .get(&self.key)
                .map(|device| device.tops().map(|top| top.plan.endpoint).collect())
                .ok_or_else(|| Error::UnknownDevice(self.key.clone()))
        })
    }
}

/// The adapter's way to answer a raw command or write.
///
/// Exactly one answer reaches the Matter client: the adapter's through [`respond`](Self::respond),
/// or the bridge's `Failure` when the handle is dropped unanswered or the response timeout
/// passes first.
pub struct ResponseHandle {
    inner: Arc<Inner>,
    correlation: Correlation,
    shared: Arc<PendingShared>,
    write: Option<(EndpointId, ClusterId, AttributeId, Value)>,
}

impl fmt::Debug for ResponseHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseHandle")
            .field("correlation", &self.correlation)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ResponseHandle {
    fn eq(&self, other: &Self) -> bool {
        self.correlation == other.correlation
    }
}

impl ResponseHandle {
    /// The correlation of the request, for diagnostics.
    #[must_use]
    pub fn correlation(&self) -> Correlation {
        self.correlation
    }

    /// Answers the request. For a write, a successful answer makes the engine store the value.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with [`matter_rs_engine::Error::UnknownCorrelation`] when the bridge
    /// answered `Failure` already because the timeout passed; the engine's other errors,
    /// wrapped.
    pub async fn respond(self, response: Response) -> Result<(), Error> {
        if self.shared.answered.swap(true, Ordering::AcqRel) {
            return Err(Error::Engine(matter_rs_engine::Error::UnknownCorrelation(
                self.correlation,
            )));
        }
        let result = self
            .inner
            .node
            .respond(self.correlation, response.clone())
            .await;
        self.inner.state.with(|state| {
            state.pending.retain(|p| p.correlation != self.correlation);
            if result.is_ok()
                && response.status.is_success()
                && let Some((endpoint, cluster, attribute, value)) = &self.write
            {
                state.store_value(*endpoint, *cluster, *attribute, value.clone());
            }
        });
        Ok(result?)
    }

    /// Answers with [`Status::Success`] and no payload.
    ///
    /// # Errors
    ///
    /// As [`respond`](Self::respond).
    pub async fn succeed(self) -> Result<(), Error> {
        self.respond(Response::success()).await
    }

    /// Answers with a status and no payload.
    ///
    /// # Errors
    ///
    /// As [`respond`](Self::respond).
    pub async fn fail(self, status: Status) -> Result<(), Error> {
        self.respond(Response::status(status)).await
    }
}

impl Drop for ResponseHandle {
    fn drop(&mut self) {
        if !self.shared.answered.load(Ordering::Acquire) {
            self.shared.dropped.store(true, Ordering::Release);
            self.inner.state.with(State::wake);
        }
    }
}

/// The adapter's way to confirm a typed command of a device in confirm mode
/// ([`DeviceOptions::confirm_commands`]).
///
/// The Matter client waits until the request is answered. A request that became several
/// commands (a setpoint that moves the other one with it) hands each its own confirmation, and
/// the request succeeds when all of them are confirmed. Then the bridge sets the target values
/// and answers `Success`. The first [`fail`](Self::fail) answers the request with its status; a
/// confirmation dropped unanswered or the response timeout answers `Failure`. Nothing of the
/// request is set unless it succeeds.
pub struct Confirmation {
    inner: Arc<Inner>,
    correlation: Correlation,
    shared: Arc<PendingShared>,
    group: Arc<Group>,
    /// Whether this handle has confirmed or failed; a handle dropped before counts as a failure.
    settled: bool,
}

impl fmt::Debug for Confirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Confirmation")
            .field("correlation", &self.correlation)
            .field("answered", &self.is_answered())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Confirmation {
    fn eq(&self, other: &Self) -> bool {
        self.correlation == other.correlation
    }
}

impl Confirmation {
    /// The correlation of the request, for diagnostics.
    #[must_use]
    pub fn correlation(&self) -> Correlation {
        self.correlation
    }

    /// How long the bridge waits for the confirmation, counted from the moment the request
    /// arrived; past that it answers `Failure`. An adapter that waits for an echo of the device
    /// can give up at the same time.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.inner.response_timeout
    }

    /// Whether the request is answered already: confirmed, failed, or timed out.
    #[must_use]
    pub fn is_answered(&self) -> bool {
        self.shared.answered.load(Ordering::Acquire)
    }

    /// Confirms the command: the device took it. The last confirmation of a request sets its
    /// target values and answers the client with `Success`, or `Failure` when the engine or
    /// the storage refuses them. Returns the status the client got, or `None` while other
    /// commands of the request still wait for theirs.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with [`matter_rs_engine::Error::UnknownCorrelation`] when the request
    /// was answered already: failed, or timed out.
    pub async fn confirm(mut self) -> Result<Option<Status>, Error> {
        self.settled = true;
        if self.is_answered() {
            return Err(self.answered_already());
        }
        if self.group.remaining.fetch_sub(1, Ordering::AcqRel) > 1 {
            return Ok(None);
        }
        if self.shared.answered.swap(true, Ordering::AcqRel) {
            return Err(self.answered_already());
        }
        self.forget_pending();
        let Some(deferred) = self.group.deferred.with(Option::take) else {
            return Err(self.answered_already());
        };
        Ok(Some(self.inner.complete(self.correlation, deferred).await))
    }

    /// Fails the command with a status: the device did not take it. The request is answered
    /// with `status` and nothing of it is set.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with [`matter_rs_engine::Error::UnknownCorrelation`] when the request
    /// was answered already; the engine's other errors, wrapped.
    pub async fn fail(mut self, status: Status) -> Result<(), Error> {
        self.settled = true;
        if self.shared.answered.swap(true, Ordering::AcqRel) {
            return Err(self.answered_already());
        }
        self.forget_pending();
        self.group.deferred.with(Option::take);
        Ok(self
            .inner
            .node
            .respond(self.correlation, Response::status(status))
            .await?)
    }

    fn answered_already(&self) -> Error {
        Error::Engine(matter_rs_engine::Error::UnknownCorrelation(
            self.correlation,
        ))
    }

    fn forget_pending(&self) {
        self.inner.state.with(|state| {
            state.pending.retain(|p| p.correlation != self.correlation);
        });
    }
}

impl Drop for Confirmation {
    fn drop(&mut self) {
        if !self.settled && !self.shared.answered.load(Ordering::Acquire) {
            self.shared.dropped.store(true, Ordering::Release);
            self.inner.state.with(State::wake);
        }
    }
}
