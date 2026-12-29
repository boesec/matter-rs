//! The second direction of the contract: the devices the product controls itself.
//!
//! In controller mode the product commissions Matter devices into a fabric of its own. An
//! adapter can show these devices to its side as well (state and `set` topics on a broker,
//! say), and the product's own node can bridge them on. Both use what is here and nothing
//! else: [`AdapterContext::controlled`](crate::AdapterContext::controlled) hands an adapter
//! the [`ControlledDevices`], which offer
//!
//! - a **snapshot** of every controlled device ([`ControlledDevices::snapshot`]): its
//!   [parts](ControlledPart) in the terms of the bridge (device kind, features, typed
//!   attributes), the endpoints that are no part, the operator's settings for it, whether
//!   it is reachable, the last value of every attribute, and what the device measures
//!   of the electricity that flows through it ([`readings`]), for a part also as the
//!   clusters the bridge passes on ([`electrical`]), and its firmware with the update found
//!   for it ([`update`]);
//! - a **watch** on what changes ([`ControlledDevices::watch`]): a device came, changed
//!   or left, values, readings, events, reachability ([`ControlledChange`]);
//! - **set** ([`ControlledDevices::set`]) for a value that comes from the adapter's side,
//!   **command** ([`ControlledDevices::command`]) for a command of a Matter controller
//!   to a part that is bridged on, and **an update**
//!   ([`ControlledDevices::install_update`]) for one version on one device.
//!
//! Without a controller (bridge mode) the context has no controlled devices and
//! [`AdapterContext::controlled`](crate::AdapterContext::controlled) is `None`. An adapter
//! that never asks is not concerned by any of this.
//!
//! # Whose terms
//!
//! The host keeps the registry of the controller. What it hands out is phrased in the
//! bridge's terms ([`reverse`]): a consumer never sees a cluster id unless it asks the
//! part for the requests of a command. Values are in the units of the bridge's attributes.
//!
//! # The host side
//!
//! The host creates one [`ControlledHub`], gives it to the supervisor
//! (`Supervisor::set_controlled`) and feeds it: [`ControlledHub::put`] for a device that
//! came or changed, [`ControlledHub::values`], [`ControlledHub::readings`],
//! [`ControlledHub::event`],
//! [`ControlledHub::reachable`], [`ControlledHub::update`], [`ControlledHub::remove`]. It carries out what consumers
//! ask for through its [`ControlledHost`]. The hub holds the picture the consumers read,
//! so a consumer that starts late or is restarted gets everything from the snapshot.
//!
//! # Waiting and bounds
//!
//! Nothing here waits for a device while it holds a lock. A watcher that does not keep up
//! loses nothing silently: when its queue of [`WATCH_CAPACITY`] changes is full, the queue
//! is dropped and the watcher gets [`ControlledChange::Lagged`], after which it takes a new
//! snapshot.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::fmt;
use core::task::{Poll, Waker};

use matter_rs_bridge::{Attribute, DeviceCommand, DeviceEvent};
use matter_rs_engine::{AttributeId, BoxFuture, ClusterId, CommandId, EndpointId, NodeId, Value};

use crate::sync::Lock;

pub mod electrical;
pub mod readings;
pub mod reverse;
#[cfg(all(test, feature = "std"))]
mod tests;
pub mod update;

pub use electrical::{Electrical, ElectricalSensor, SensorCluster};
pub use readings::{Measured, Meter, Reading};
pub use reverse::{
    ControlledPart, NotExposed, NotExposedReason, PartAttribute, Source, SwitchAction,
};
pub use update::{
    EndedUpdate, FirmwareUpdate, FirmwareVersion, FoundUpdate, RunningUpdate, UpdateAvailability,
    UpdateSource,
};

/// How many changes a watcher may have waiting before it is told that it lagged.
pub const WATCH_CAPACITY: usize = 4096;

/// A device the product controls, as the adapters see it: what is fixed about it until its
/// structure or its settings change.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlledDevice {
    /// The node id of the device on the controller's fabric.
    pub node: NodeId,
    /// The name of the device: the label the operator gave it, else what the device calls
    /// its product.
    pub name: String,
    /// The name of the device on the adapters: one topic level, unique among the
    /// controlled devices. It changes only when the operator changes it.
    pub topic: String,
    /// Whether the adapters show the device at all.
    pub mirrored: bool,
    /// Whether the adapters may control the device ([`ControlledDevices::set`]).
    pub set_allowed: bool,
    /// The parts of the device, in ascending order of their endpoints.
    pub parts: Vec<ControlledPart>,
    /// The endpoints that are no part.
    pub not_exposed: Vec<NotExposed>,
    /// The endpoints that measure electricity, in ascending order; see [`readings`]. Such
    /// an endpoint may be one of the parts, or one of those that are no part.
    pub meters: Vec<Meter>,
}

impl ControlledDevice {
    /// The part on `endpoint`.
    #[must_use]
    pub fn part(&self, endpoint: EndpointId) -> Option<&ControlledPart> {
        self.parts.iter().find(|part| part.endpoint == endpoint)
    }

    /// The meter on `endpoint`.
    #[must_use]
    pub fn meter(&self, endpoint: EndpointId) -> Option<&Meter> {
        self.meters.iter().find(|meter| meter.endpoint == endpoint)
    }
}

/// A controlled device with what is known about it right now.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlledState {
    /// The device.
    pub device: Arc<ControlledDevice>,
    /// Whether the device answers: from the first time its subscription stood until the
    /// controller gives it up as unreachable. While it is not, the values are the last
    /// ones known.
    pub reachable: bool,
    /// The value of every attribute of every part that is known, by endpoint and
    /// attribute. An attribute the device never reported is not in it. The attributes of
    /// the [Electrical Sensor](electrical) of a part are among them, as
    /// [raw attributes](Attribute::Raw) with the values exactly as the device reported
    /// them.
    pub values: BTreeMap<(EndpointId, Attribute), Value>,
    /// Every reading of every meter that is known, by endpoint and reading. A reading the
    /// device never reported, or reported as something that is no value of it, is not in
    /// it; one it reported as null is, as `None`.
    pub readings: BTreeMap<(EndpointId, Reading), Measured>,
    /// The firmware of the device and what is known of updates for it; `None` for a device
    /// that takes no updates over Matter, or whose structure is not known yet.
    pub update: Option<Arc<FirmwareUpdate>>,
}

/// One value of a part that changed.
#[derive(Debug, Clone, PartialEq)]
pub struct ValueChange {
    /// The endpoint of the part.
    pub endpoint: EndpointId,
    /// The attribute.
    pub attribute: Attribute,
    /// The new value; `None` when the value is not known any more.
    pub value: Option<Value>,
}

/// One reading of a meter that changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingChange {
    /// The endpoint of the meter.
    pub endpoint: EndpointId,
    /// The reading.
    pub reading: Reading,
    /// What the device reports now: a number or null. `None` when the reading is not
    /// known any more.
    pub value: Option<Measured>,
}

/// What changed about the controlled devices.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ControlledChange {
    /// A device came, or what is fixed about it changed: its parts, its name, the
    /// operator's settings. The state is complete and replaces what was known.
    Device(ControlledState),
    /// A device left: it was removed from the controller.
    Removed(NodeId),
    /// Values of a device changed.
    Values {
        /// The device.
        node: NodeId,
        /// The values, each attribute once.
        values: Vec<ValueChange>,
    },
    /// Readings of a device changed.
    Readings {
        /// The device.
        node: NodeId,
        /// The readings, each once.
        readings: Vec<ReadingChange>,
    },
    /// A part reported an event: a press of a button, or an event of its
    /// [Electrical Sensor](electrical) as a [raw event](DeviceEvent::Raw).
    Event {
        /// The device.
        node: NodeId,
        /// The endpoint of the part.
        endpoint: EndpointId,
        /// The event.
        event: DeviceEvent,
    },
    /// A device became reachable or unreachable.
    Reachable {
        /// The device.
        node: NodeId,
        /// Whether it is reachable now.
        reachable: bool,
    },
    /// The firmware of a device changed, or what is known of updates for it: an update was
    /// found, began, went on or ended.
    Update {
        /// The device.
        node: NodeId,
        /// Everything about its firmware as it is now; `None` when the device takes no
        /// updates any more.
        update: Option<Arc<FirmwareUpdate>>,
    },
    /// The host has loaded its devices: from now on a snapshot is the whole picture, and a
    /// device that is not in it does not exist.
    Ready,
    /// The watcher did not keep up and changes were dropped. It takes a new snapshot
    /// ([`ControlledDevices::snapshot`]); the changes that follow are in order again.
    Lagged,
}

/// Something to set on a part from an adapter's side.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlledSet {
    /// A value for an attribute of the part, in the unit of the attribute.
    Value {
        /// The attribute.
        attribute: Attribute,
        /// The value.
        value: Value,
    },
    /// Open a window covering.
    Open,
    /// Close a window covering.
    Close,
    /// Stop a window covering.
    Stop,
}

/// What the host asks a device for, in the terms of the device: a command of a cluster to
/// invoke or an attribute to write.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlRequest {
    /// Invoke a command.
    Invoke {
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster.
        cluster: ClusterId,
        /// The command.
        command: CommandId,
        /// The command fields; [`Value::Null`] when there are none.
        fields: Value,
    },
    /// Write an attribute.
    Write {
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster.
        cluster: ClusterId,
        /// The attribute.
        attribute: AttributeId,
        /// The value.
        value: Value,
    },
}

/// Why something could not be set on a controlled device. Nothing in it is a value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SetError {
    /// No controller runs: it did not start, or it stopped.
    #[error("the controller is not running")]
    NotRunning,
    /// The controller has no such device.
    #[error("there is no such device")]
    UnknownDevice,
    /// The device has no part on that endpoint.
    #[error("the device has no part on endpoint {0}")]
    UnknownPart(EndpointId),
    /// The controller has no group with that topic name.
    #[error("there is no such group")]
    UnknownGroup,
    /// The operator has switched control from the adapters off for this device.
    #[error("the device is read-only")]
    ReadOnly,
    /// A command for a bridged part reached a part that is not bridged on.
    #[error("the part is not bridged on")]
    NotBridged,
    /// The part cannot be told that.
    #[error("not supported: {0}")]
    Unsupported(&'static str),
    /// The value is none the item takes.
    #[error("invalid value: {0}")]
    Invalid(String),
    /// Too many requests for the device are waiting already.
    #[error("too many requests for the device are waiting")]
    Busy,
    /// The device did not answer.
    #[error("the device cannot be reached")]
    Unreachable,
    /// The device answered and refused, with this Interaction Model status code.
    #[error("the device refused with status 0x{0:02x}")]
    Refused(u8),
    /// Anything else that went wrong on the way to the device.
    #[error("{0}")]
    Failed(String),
}

/// What a group of controlled devices is told from the adapter's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSet {
    /// Switch every member on (`true`) or off.
    OnOff(bool),
    /// Switch every member to the other state.
    Toggle,
    /// Every member goes to this level, 1 to 254; a member that is off switches on.
    Level(u8),
}

/// The host of the controlled devices: it carries out what the consumers ask for.
pub trait ControlledHost: Send + Sync {
    /// Sends `set` to the group with the topic name `group`: one message for all its
    /// members, which nobody answers. `Ok` says that it was sent; what the members did
    /// arrives as the values they report. A host without groups refuses.
    fn group_set(&self, group: &str, set: GroupSet) -> BoxFuture<'static, Result<(), SetError>> {
        let _ = (group, set);
        Box::pin(core::future::ready(Err(SetError::Unsupported("groups"))))
    }

    /// Installs `version` on `node`, if that is the update found for it now. The future
    /// resolves when the update has ended: `Ok` when the device runs the version, else why
    /// it was refused or how it ended. A host without firmware updates refuses.
    fn install_update(
        &self,
        node: NodeId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        let _ = (node, version);
        Box::pin(core::future::ready(Err(SetError::Unsupported(
            "firmware updates",
        ))))
    }

    /// Asks the device of `node` for `requests`, in order; the first one that fails ends
    /// it. The requests of one device are carried out one after the other in the order of
    /// the calls, so the call itself queues them, before the returned future is polled.
    /// Devices do not wait for each other.
    fn request(
        &self,
        node: NodeId,
        requests: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>>;
}

struct Entry {
    device: Arc<ControlledDevice>,
    reachable: bool,
    values: BTreeMap<(EndpointId, Attribute), Value>,
    readings: BTreeMap<(EndpointId, Reading), Measured>,
    update: Option<Arc<FirmwareUpdate>>,
}

impl Entry {
    fn state(&self) -> ControlledState {
        ControlledState {
            device: Arc::clone(&self.device),
            reachable: self.reachable,
            values: self.values.clone(),
            readings: self.readings.clone(),
            update: self.update.clone(),
        }
    }
}

struct Queue {
    changes: VecDeque<ControlledChange>,
    lagged: bool,
    closed: bool,
    waker: Option<Waker>,
}

struct State {
    ready: bool,
    /// The host stopped, or will never show anything: a watch begun now ends at once.
    closed: bool,
    devices: BTreeMap<NodeId, Entry>,
    watchers: Vec<Weak<Lock<Queue>>>,
    host: Option<Arc<dyn ControlledHost>>,
}

/// The picture of the controlled devices that the host keeps for the consumers; see the
/// [module documentation](self).
pub struct ControlledHub {
    state: Lock<State>,
}

impl fmt::Debug for ControlledHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (ready, devices) = self.state.with(|state| (state.ready, state.devices.len()));
        f.debug_struct("ControlledHub")
            .field("ready", &ready)
            .field("devices", &devices)
            .finish()
    }
}

impl ControlledHub {
    /// An empty hub without a host: it is not ready, and everything set through it fails
    /// with [`SetError::NotRunning`].
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Lock::new(State {
                ready: false,
                closed: false,
                devices: BTreeMap::new(),
                watchers: Vec::new(),
                host: None,
            }),
        })
    }

    /// What consumers get: the handle on the controlled devices.
    #[must_use]
    pub fn devices(self: &Arc<Self>) -> ControlledDevices {
        ControlledDevices {
            hub: Arc::clone(self),
        }
    }

    /// Sets or clears the host that carries out what consumers ask for.
    pub fn set_host(&self, host: Option<Arc<dyn ControlledHost>>) {
        self.state.with(|state| state.host = host);
    }

    /// Hands `change` to every watcher and wakes them.
    fn publish(state: &mut State, change: &ControlledChange) -> Vec<Waker> {
        let mut wakers = Vec::new();
        state.watchers.retain(|watcher| {
            let Some(queue) = watcher.upgrade() else {
                return false;
            };
            queue.with(|queue| {
                if queue.changes.len() >= WATCH_CAPACITY {
                    queue.changes.clear();
                    queue.lagged = true;
                }
                if !queue.lagged {
                    queue.changes.push_back(change.clone());
                }
                if let Some(waker) = queue.waker.take() {
                    wakers.push(waker);
                }
            });
            true
        });
        wakers
    }

    fn change(&self, apply: impl FnOnce(&mut State) -> Option<ControlledChange>) {
        let wakers = self.state.with(|state| match apply(state) {
            Some(change) => Self::publish(state, &change),
            None => Vec::new(),
        });
        for waker in wakers {
            waker.wake();
        }
    }

    /// Says that the host has loaded its devices: every device it has was [`put`](Self::put).
    pub fn set_ready(&self) {
        self.change(|state| {
            if state.ready {
                return None;
            }
            state.ready = true;
            Some(ControlledChange::Ready)
        });
    }

    /// Adds a device or replaces what is fixed about one, with all its values. Nothing is
    /// reported when nothing differs.
    ///
    /// The device has no readings afterwards: a host whose devices measure uses
    /// [`put_measured`](Self::put_measured).
    pub fn put(
        &self,
        device: ControlledDevice,
        reachable: bool,
        values: BTreeMap<(EndpointId, Attribute), Value>,
    ) {
        self.put_measured(device, reachable, values, BTreeMap::new());
    }

    /// As [`put`](Self::put), with all the readings of the device's meters. A reading of
    /// an endpoint that is no meter of the device, or that the meter does not have, is
    /// dropped. What is known of the device's firmware stays ([`update`](Self::update)).
    pub fn put_measured(
        &self,
        device: ControlledDevice,
        reachable: bool,
        values: BTreeMap<(EndpointId, Attribute), Value>,
        mut readings: BTreeMap<(EndpointId, Reading), Measured>,
    ) {
        readings.retain(|(endpoint, reading), _| {
            device
                .meter(*endpoint)
                .is_some_and(|meter| meter.has(*reading))
        });
        self.change(|state| {
            if let Some(known) = state.devices.get(&device.node)
                && *known.device == device
                && known.reachable == reachable
                && known.values == values
                && known.readings == readings
            {
                return None;
            }
            let update = state
                .devices
                .get(&device.node)
                .and_then(|known| known.update.clone());
            let entry = Entry {
                device: Arc::new(device),
                reachable,
                values,
                readings,
                update,
            };
            let change = ControlledChange::Device(entry.state());
            state.devices.insert(entry.device.node, entry);
            Some(change)
        });
    }

    /// What is fixed about a device, without its state: for a host that takes in a report
    /// and needs to know what the reported attributes are. Nothing is copied.
    #[must_use]
    pub fn described(&self, node: NodeId) -> Option<Arc<ControlledDevice>> {
        self.state.with(|state| {
            state
                .devices
                .get(&node)
                .map(|entry| Arc::clone(&entry.device))
        })
    }

    /// Removes a device.
    pub fn remove(&self, node: NodeId) {
        self.change(|state| {
            state
                .devices
                .remove(&node)
                .map(|_| ControlledChange::Removed(node))
        });
    }

    /// Takes in values of a device. Only what differs from what was known is reported; a
    /// value of a device or a part the hub does not have is dropped.
    pub fn values(&self, node: NodeId, values: Vec<ValueChange>) {
        self.change(|state| {
            let entry = state.devices.get_mut(&node)?;
            let mut changed = Vec::new();
            for change in values {
                let key = (change.endpoint, change.attribute);
                let differs = match &change.value {
                    Some(value) => {
                        entry.device.part(change.endpoint).is_some()
                            && entry.values.insert(key, value.clone()).as_ref() != Some(value)
                    }
                    None => entry.values.remove(&key).is_some(),
                };
                if differs {
                    changed.retain(|earlier: &ValueChange| {
                        (earlier.endpoint, earlier.attribute) != key
                    });
                    changed.push(change);
                }
            }
            (!changed.is_empty()).then_some(ControlledChange::Values {
                node,
                values: changed,
            })
        });
    }

    /// Takes in readings of a device. Only what differs from what was known is reported:
    /// a device that repeats a reading says nothing new. A reading of a device or a meter
    /// the hub does not have is dropped.
    pub fn readings(&self, node: NodeId, readings: Vec<ReadingChange>) {
        self.change(|state| {
            let entry = state.devices.get_mut(&node)?;
            let mut changed = Vec::new();
            for change in readings {
                let key = (change.endpoint, change.reading);
                let differs = match change.value {
                    Some(value) => {
                        entry
                            .device
                            .meter(change.endpoint)
                            .is_some_and(|meter| meter.has(change.reading))
                            && entry.readings.insert(key, value) != Some(value)
                    }
                    None => entry.readings.remove(&key).is_some(),
                };
                if differs {
                    changed.retain(|earlier: &ReadingChange| {
                        (earlier.endpoint, earlier.reading) != key
                    });
                    changed.push(change);
                }
            }
            (!changed.is_empty()).then_some(ControlledChange::Readings {
                node,
                readings: changed,
            })
        });
    }

    /// Passes an event of a part on. Events are not kept.
    pub fn event(&self, node: NodeId, endpoint: EndpointId, event: DeviceEvent) {
        self.change(|state| {
            state
                .devices
                .get(&node)?
                .device
                .part(endpoint)
                .map(|_| ControlledChange::Event {
                    node,
                    endpoint,
                    event,
                })
        });
    }

    /// Says whether a device is reachable.
    pub fn reachable(&self, node: NodeId, reachable: bool) {
        self.change(|state| {
            let entry = state.devices.get_mut(&node)?;
            if entry.reachable == reachable {
                return None;
            }
            entry.reachable = reachable;
            Some(ControlledChange::Reachable { node, reachable })
        });
    }

    /// Says what is known of the firmware of a device; `None` for one that takes no
    /// updates. Only a difference is reported, and nothing for a device the hub does not
    /// have.
    pub fn update(&self, node: NodeId, update: Option<FirmwareUpdate>) {
        self.change(|state| {
            let entry = state.devices.get_mut(&node)?;
            if entry.update.as_deref() == update.as_ref() {
                return None;
            }
            entry.update = update.map(Arc::new);
            Some(ControlledChange::Update {
                node,
                update: entry.update.clone(),
            })
        });
    }

    /// Marks every device as unreachable: the controller stopped.
    pub fn all_unreachable(&self) {
        let nodes: Vec<NodeId> = self
            .state
            .with(|state| state.devices.keys().copied().collect());
        for node in nodes {
            self.reachable(node, false);
        }
    }

    /// Ends every watch once it is drained, and every watch begun later at once: the host
    /// stops, or does not start.
    pub fn close(&self) {
        let wakers: Vec<Waker> = self.state.with(|state| {
            state.closed = true;
            state
                .watchers
                .drain(..)
                .filter_map(|watcher| watcher.upgrade())
                .filter_map(|queue| {
                    queue.with(|queue| {
                        queue.closed = true;
                        queue.waker.take()
                    })
                })
                .collect()
        });
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Where the supervisor keeps the hub for the contexts of its adapters: empty until the host
/// says that it controls devices.
pub(crate) struct HubCell(Lock<Option<Arc<ControlledHub>>>);

impl HubCell {
    #[cfg(any(feature = "std", test))]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Lock::new(None)))
    }

    #[cfg(feature = "std")]
    pub(crate) fn set(&self, hub: Option<Arc<ControlledHub>>) {
        self.0.with(|cell| *cell = hub);
    }

    pub(crate) fn get(&self) -> Option<ControlledDevices> {
        self.0
            .with(|cell| cell.as_ref().map(ControlledHub::devices))
    }
}

/// The controlled devices as a consumer sees them; see the [module documentation](self).
/// Cheap to clone.
#[derive(Clone)]
pub struct ControlledDevices {
    hub: Arc<ControlledHub>,
}

impl fmt::Debug for ControlledDevices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlledDevices")
            .field("hub", &self.hub)
            .finish()
    }
}

/// What a consumer wants done, checked against the picture: the node's requests.
type Checked = Result<(Arc<dyn ControlledHost>, Vec<ControlRequest>), SetError>;

impl ControlledDevices {
    /// Whether the host has loaded its devices. Until then a snapshot may lack devices
    /// that exist.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.hub.state.with(|state| state.ready)
    }

    /// Every controlled device with its state, in ascending order of the node ids.
    #[must_use]
    pub fn snapshot(&self) -> Vec<ControlledState> {
        self.hub
            .state
            .with(|state| state.devices.values().map(Entry::state).collect())
    }

    /// How many devices there are and how many of them answer; `None` until the host has
    /// loaded its devices, because until then a count is too low.
    #[cfg(feature = "std")]
    pub(crate) fn counts(&self) -> Option<crate::statistics::NodeCounts> {
        self.hub.state.with(|state| {
            let reachable = state.devices.values().filter(|entry| entry.reachable);
            state
                .ready
                .then(|| crate::statistics::NodeCounts::new(state.devices.len(), reachable.count()))
        })
    }

    /// One controlled device with its state.
    #[must_use]
    pub fn device(&self, node: NodeId) -> Option<ControlledState> {
        self.hub
            .state
            .with(|state| state.devices.get(&node).map(Entry::state))
    }

    /// The snapshot, and from now on every change: taken in one step, so that no change
    /// is lost between them and none is delivered twice.
    #[must_use]
    pub fn watch(&self) -> (Vec<ControlledState>, ControlledChanges) {
        let queue = Arc::new(Lock::new(Queue {
            changes: VecDeque::new(),
            lagged: false,
            closed: false,
            waker: None,
        }));
        let snapshot = self.hub.state.with(|state| {
            if state.closed {
                queue.with(|queue| queue.closed = true);
            } else {
                state.watchers.push(Arc::downgrade(&queue));
            }
            state.devices.values().map(Entry::state).collect()
        });
        (snapshot, ControlledChanges { queue })
    }

    fn checked(
        &self,
        node: NodeId,
        endpoint: EndpointId,
        requests: impl FnOnce(&Entry, &ControlledPart) -> Result<Vec<ControlRequest>, SetError>,
    ) -> Checked {
        self.hub.state.with(|state| {
            let host = state.host.clone().ok_or(SetError::NotRunning)?;
            let entry = state.devices.get(&node).ok_or(SetError::UnknownDevice)?;
            let part = entry
                .device
                .part(endpoint)
                .ok_or(SetError::UnknownPart(endpoint))?;
            Ok((host, requests(entry, part)?))
        })
    }

    fn send(node: NodeId, checked: Checked) -> BoxFuture<'static, Result<(), SetError>> {
        match checked {
            // The host queues the requests in this call, in the order of the calls.
            Ok((host, requests)) => host.request(node, requests),
            Err(error) => Box::pin(core::future::ready(Err(error))),
        }
    }

    /// Tells the group with the topic name `group` something from the adapter's side. The
    /// future resolves when the message for the group was sent, or with why it was not;
    /// nobody answers such a message, so what the members did arrives as
    /// [`ControlledChange::Values`] of each of them.
    ///
    /// The future's errors: [`SetError::NotRunning`], [`SetError::UnknownGroup`],
    /// [`SetError::ReadOnly`] when the operator does not let the adapters switch the
    /// group, [`SetError::Unsupported`] by a host without groups, [`SetError::Failed`].
    pub fn group_set(
        &self,
        group: &str,
        set: GroupSet,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        match self.hub.state.with(|state| state.host.clone()) {
            Some(host) => host.group_set(group, set),
            None => Box::pin(core::future::ready(Err(SetError::NotRunning))),
        }
    }

    /// Sets something on a part from the adapter's side. The future resolves when the
    /// device took it, or with why it did not. The new value is not served by anybody
    /// before the device reports it: it arrives as a [`ControlledChange::Values`].
    ///
    /// The requests of one device go out in the order of the calls (the call queues
    /// them), one at a time; devices do not wait for each other.
    ///
    /// The future's errors: [`SetError::ReadOnly`] when the operator does not let the
    /// adapters control the device, [`SetError::Unsupported`] and [`SetError::Invalid`]
    /// for what the part cannot be told, [`SetError::Busy`] when too much is waiting for
    /// the device, [`SetError::Unreachable`] and [`SetError::Refused`] from the device.
    pub fn set(
        &self,
        node: NodeId,
        endpoint: EndpointId,
        set: &ControlledSet,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        let checked = self.checked(node, endpoint, |entry, part| {
            if !entry.device.set_allowed {
                return Err(SetError::ReadOnly);
            }
            let command = part.command_for(set, |attribute| {
                entry.values.get(&(endpoint, attribute)).cloned()
            })?;
            part.requests(&command)
        });
        Self::send(node, checked)
    }

    /// Asks for the installation of `version` on a device from the adapter's side. The
    /// future resolves when the update has ended, which takes minutes: with success when
    /// the device runs the version, else with why it was refused or how it ended. What
    /// happens in between arrives as [`ControlledChange::Update`].
    ///
    /// Only the version the host found for the device can be installed, so a consumer
    /// passes on the version it was asked for and never "the newest": a request that comes
    /// late then installs nothing else.
    ///
    /// The future's errors: [`SetError::NotRunning`], [`SetError::UnknownDevice`],
    /// [`SetError::ReadOnly`] when the operator does not let the adapters control the
    /// device, [`SetError::Unsupported`] by a host without firmware updates and for a
    /// device that takes none, [`SetError::Failed`] with the host's reason.
    pub fn install_update(
        &self,
        node: NodeId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        let host = self.hub.state.with(|state| {
            let host = state.host.clone().ok_or(SetError::NotRunning)?;
            let entry = state.devices.get(&node).ok_or(SetError::UnknownDevice)?;
            if !entry.device.set_allowed {
                return Err(SetError::ReadOnly);
            }
            if entry.update.is_none() {
                return Err(SetError::Unsupported(
                    "the device takes no firmware updates over Matter",
                ));
            }
            Ok(host)
        });
        match host {
            Ok(host) => host.install_update(node, version),
            Err(error) => Box::pin(core::future::ready(Err(error))),
        }
    }

    /// Passes a command of a Matter controller on to a part that is bridged on: what the
    /// bridge hands the owner of the bridged device. It does not depend on whether the
    /// adapters may control the device.
    ///
    /// The future's errors: as [`set`](Self::set) without [`SetError::ReadOnly`], and
    /// [`SetError::NotBridged`] for a part that is not bridged on.
    pub fn command(
        &self,
        node: NodeId,
        endpoint: EndpointId,
        command: &DeviceCommand,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        let checked = self.checked(node, endpoint, |_, part| {
            if !part.bridged {
                return Err(SetError::NotBridged);
            }
            part.requests(command)
        });
        Self::send(node, checked)
    }
}

/// The changes of the controlled devices; see [`ControlledDevices::watch`].
pub struct ControlledChanges {
    queue: Arc<Lock<Queue>>,
}

impl fmt::Debug for ControlledChanges {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlledChanges")
            .field("queued", &self.queue.with(|queue| queue.changes.len()))
            .finish()
    }
}

impl ControlledChanges {
    /// Waits for the next change. `None` once the host has stopped and the queue is
    /// drained; the stream then stays ended.
    pub async fn next(&mut self) -> Option<ControlledChange> {
        core::future::poll_fn(|cx| {
            self.queue.with(|queue| {
                if queue.lagged {
                    queue.lagged = false;
                    return Poll::Ready(Some(ControlledChange::Lagged));
                }
                if let Some(change) = queue.changes.pop_front() {
                    return Poll::Ready(Some(change));
                }
                if queue.closed {
                    return Poll::Ready(None);
                }
                queue.waker = Some(cx.waker().clone());
                Poll::Pending
            })
        })
        .await
    }
}
