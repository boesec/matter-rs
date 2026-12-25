//! The bench of the registry tests: the fake controller engine with its clock as the
//! registry's timer, a storage that counts what is written, and bridges to commission.
//!
//! The bench polls the registry by hand. Time moves only in [`World::advance`], which stops
//! at every moment the registry waits for.

#![allow(dead_code, reason = "every test file uses its own part of the bench")]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_controller::backoff::RandomSource;
use matter_rs_controller::registry::RecordProblem;
use matter_rs_controller::{Error, Registry, RegistryConfig, RegistryEvent, Timer};
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeControllerEngine, FakeDevice, FakeDeviceConfig, FakeEndpoint,
    block_on,
};
use matter_rs_engine::{
    AttestationPolicy, AttestationTrust, AttributeId, BoxFuture, ClusterId, ConcreteAttributePath,
    ControllerEngine, ControllerIdentity, ControllerRunning, EndpointId, EventId, MemoryStorage,
    NodeId, PairingTarget, Storage, StorageError, Value, VendorId,
};

pub const OWN: NodeId = NodeId::new(0x0001_B669);
pub const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
pub const PARTS_LIST: AttributeId = AttributeId::new(3);
pub const SERVER_LIST: AttributeId = AttributeId::new(1);
pub const ATTRIBUTE_LIST: AttributeId = AttributeId::new(0xFFFB);
pub const BASIC: ClusterId = ClusterId::new(0x0028);
pub const NODE_LABEL: AttributeId = AttributeId::new(5);
pub const ON_OFF: ClusterId = ClusterId::new(0x0006);
pub const ON: AttributeId = AttributeId::new(0);
pub const SWITCH: ClusterId = ClusterId::new(0x003B);
pub const PRESSED: EventId = EventId::new(1);
pub const ROOT_PARTS: ConcreteAttributePath =
    ConcreteAttributePath::new(EndpointId::new(0), DESCRIPTOR, PARTS_LIST);
pub const SECOND: Duration = Duration::from_secs(1);
/// The maximum interval the registry of these tests asks for.
pub const MAX_INTERVAL: Duration = Duration::from_secs(60);

pub fn on_off(endpoint: u16) -> ConcreteAttributePath {
    ConcreteAttributePath::new(EndpointId::new(endpoint), ON_OFF, ON)
}

/// A storage that counts the writes per key and can be made to fail them.
#[derive(Default)]
pub struct Counting {
    pub inner: MemoryStorage,
    pub stores: Mutex<BTreeMap<String, usize>>,
    pub failing: AtomicBool,
}

impl Counting {
    pub fn stores(&self, key: &str) -> usize {
        let stores = self.stores.lock().unwrap_or_else(PoisonError::into_inner);
        stores.get(key).copied().unwrap_or(0)
    }

    /// The keys of the registry's node `node`.
    pub fn keys_of(&self, node: NodeId) -> Vec<String> {
        let prefix = format!("controller/nodes/{:016x}/", node.raw());
        self.inner
            .keys()
            .into_iter()
            .filter(|key| key.starts_with(&prefix))
            .collect()
    }
}

impl Storage for Counting {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(StorageError::Backend {
                message: String::from("disk full"),
            });
        }
        *self
            .stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key.to_owned())
            .or_default() += 1;
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.inner.remove(key)
    }
}

#[derive(Debug, Clone)]
pub struct Sequence(pub u32);

impl RandomSource for Sequence {
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }
}

/// The fake engine's clock as the registry's timer.
pub struct Clock {
    pub fake: FakeControllerEngine,
    pub sleepers: Mutex<Vec<Waker>>,
}

impl Clock {
    pub fn wake(&self) {
        let sleepers =
            std::mem::take(&mut *self.sleepers.lock().unwrap_or_else(PoisonError::into_inner));
        for sleeper in sleepers {
            sleeper.wake();
        }
    }
}

impl Timer for Clock {
    fn now(&self) -> Duration {
        self.fake.now()
    }

    fn sleep_until(&self, moment: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::poll_fn(move |cx| {
            // Registered before the clock is read, so a move of the clock in between wakes.
            self.sleepers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(cx.waker().clone());
            if self.fake.now() >= moment {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }))
    }
}

pub type Reg<'a> = Registry<'a, Sequence>;

/// A fake engine, the storage its node and the registry share, and the clock.
pub struct World {
    pub fake: FakeControllerEngine,
    pub storage: Arc<Counting>,
    pub clock: Clock,
}

pub fn ids(ids: &[u32]) -> Value {
    Value::List(ids.iter().map(|id| Value::U32(*id)).collect())
}

pub fn descriptor(parts: &[u32], servers: &[u32]) -> FakeCluster {
    FakeCluster {
        id: DESCRIPTOR,
        attributes: vec![
            FakeAttribute::read_only(
                AttributeId::new(0),
                Value::List(vec![Value::Struct(vec![
                    (0, Value::U16(0x0100)),
                    (1, Value::U8(3)),
                ])]),
            ),
            FakeAttribute::read_only(SERVER_LIST, ids(servers)),
            FakeAttribute::read_only(AttributeId::new(2), ids(&[])),
            FakeAttribute::read_only(PARTS_LIST, ids(parts)),
            FakeAttribute::read_only(ATTRIBUTE_LIST, ids(&[0, 1, 2, 3, 0xFFFB])),
        ],
        commands: Vec::new(),
        events: Vec::new(),
    }
}

/// A light on `endpoint`, with a switch cluster that has an event.
pub fn light(endpoint: u16, on: bool) -> FakeEndpoint {
    FakeEndpoint {
        id: EndpointId::new(endpoint),
        clusters: vec![
            descriptor(&[], &[DESCRIPTOR.raw(), ON_OFF.raw(), SWITCH.raw()]),
            FakeCluster {
                id: ON_OFF,
                attributes: vec![
                    FakeAttribute::read_only(ON, Value::Bool(on)),
                    FakeAttribute::read_only(ATTRIBUTE_LIST, ids(&[0, 0xFFFB])),
                ],
                commands: Vec::new(),
                events: Vec::new(),
            },
            FakeCluster {
                id: SWITCH,
                attributes: Vec::new(),
                commands: Vec::new(),
                events: vec![PRESSED],
            },
        ],
    }
}

/// A bridge with a light on each of `lights`.
pub fn bridge(discriminator: u16, lights: &[u16]) -> FakeDeviceConfig {
    let parts: Vec<u32> = lights.iter().map(|id| u32::from(*id)).collect();
    let mut config = FakeDeviceConfig::new(discriminator);
    config.endpoints.push(FakeEndpoint {
        id: EndpointId::new(0),
        clusters: vec![
            descriptor(&parts, &[DESCRIPTOR.raw(), BASIC.raw()]),
            FakeCluster {
                id: BASIC,
                attributes: vec![
                    FakeAttribute::writable(NODE_LABEL, Value::Utf8(String::from("hall"))),
                    FakeAttribute::read_only(ATTRIBUTE_LIST, ids(&[NODE_LABEL.raw(), 0xFFFB])),
                ],
                commands: Vec::new(),
                events: Vec::new(),
            },
        ],
    });
    config
        .endpoints
        .extend(lights.iter().map(|id| light(*id, false)));
    config
}

impl World {
    pub fn new() -> Self {
        Self::with(FakeControllerEngine::new())
    }

    pub fn with(fake: FakeControllerEngine) -> Self {
        let clock = Clock {
            fake: fake.clone(),
            sleepers: Mutex::new(Vec::new()),
        };
        Self {
            fake,
            storage: Arc::new(Counting::default()),
            clock,
        }
    }

    /// Starts the node and the controller on the world's storage, after stopping the ones
    /// that ran: the controller the devices know, started again.
    pub fn start(&self) -> Box<dyn ControllerRunning> {
        if self.fake.node_is_running() {
            self.fake.stop_node().expect("the node stops");
        }
        self.fake
            .start_node(Arc::clone(&self.storage) as Arc<dyn Storage>)
            .expect("the node starts");
        block_on(self.fake.start_controller(
            ControllerIdentity {
                fabric_id: 1,
                node_id: OWN,
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("test"),
            },
            AttestationTrust::default(),
        ))
        .expect("the controller starts")
    }

    pub fn load<'a>(&'a self, controller: &'a dyn ControllerRunning) -> Result<Reg<'a>, Error> {
        Registry::load(
            controller,
            &self.clock,
            Sequence(0x5EED),
            Arc::clone(&self.storage) as Arc<dyn Storage>,
            OWN,
            RegistryConfig {
                min_interval: Duration::ZERO,
                max_interval: MAX_INTERVAL,
            },
        )
    }

    pub fn registry<'a>(&'a self, controller: &'a dyn ControllerRunning) -> Reg<'a> {
        let registry = self.load(controller).expect("the registry loads");
        assert_eq!(registry.load_problems(), [] as [RecordProblem; 0]);
        registry
    }

    /// Adds a device to the world, commissions it under the registry's next node id and
    /// adds it to the registry.
    pub fn commission(
        &self,
        controller: &dyn ControllerRunning,
        registry: &mut Reg<'_>,
        config: FakeDeviceConfig,
    ) -> (NodeId, FakeDevice) {
        let device = self.fake.add_device(config);
        let node = registry.allocate_node_id().expect("an id is left");
        block_on(controller.commission(
            PairingTarget::Code(device.manual_code()),
            node,
            AttestationPolicy::strict(),
        ))
        .expect("the device is commissioned");
        registry.add(node, None).expect("the node is added");
        (node, device)
    }

    pub fn now(&self) -> Duration {
        self.fake.now()
    }

    /// Every event the registry has right now, without moving the clock.
    pub fn drain(&self, registry: &mut Reg<'_>) -> Vec<RegistryEvent> {
        let mut events = Vec::new();
        let mut context = Context::from_waker(Waker::noop());
        while let Poll::Ready(event) = registry.poll_next(&mut context) {
            events.push(event.expect("the registry runs"));
        }
        events
    }

    /// Moves the clock forward by `duration`, in steps of at most a second that stop at
    /// every moment the registry waits for, and returns what the registry handed out.
    pub fn advance(&self, registry: &mut Reg<'_>, duration: Duration) -> Vec<RegistryEvent> {
        let target = self.now() + duration;
        let mut events = self.drain(registry);
        while self.now() < target {
            let now = self.now();
            let mut step = target.min(now + SECOND);
            if let Some(deadline) = registry.next_deadline()
                && deadline > now
            {
                step = step.min(deadline);
            }
            self.fake.advance(step - now);
            self.clock.wake();
            events.extend(self.drain(registry));
        }
        events
    }
}
