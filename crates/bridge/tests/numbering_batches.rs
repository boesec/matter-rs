//! Endpoint numbers of a batch of devices: one write of the numbering for the whole batch, and
//! numbers that survive a crash at any point of the batch.
//!
//! A crash is imitated by copying the storage as it is at that moment and starting a new bridge
//! on the copy; the old bridge never gets the chance to write anything more.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use matter_rs_bridge::numbering::{MAP_KEY, NEXT_KEY};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, Error, InitialValues, PartSpec,
};
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, EndpointId, MemoryStorage, NetworkConfig, NodeIdentity, ProductId, Secret,
    Storage, StorageError, Value, VendorId,
};

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: "numbering-batches-test".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

/// A storage that counts the writes of the slot map, can refuse them, and can be copied as it
/// is right now.
#[derive(Default)]
struct WatchedStorage {
    inner: MemoryStorage,
    map_writes: AtomicUsize,
    refuse_map_writes: AtomicBool,
}

impl WatchedStorage {
    fn map_writes(&self) -> usize {
        self.map_writes.load(Ordering::SeqCst)
    }

    /// What a crash right now would leave behind.
    fn crash_copy(&self) -> Arc<WatchedStorage> {
        let copy = WatchedStorage::default();
        for stored in self.inner.keys() {
            let value = self.inner.load(&stored).unwrap().unwrap();
            copy.inner.store(&stored, &value).unwrap();
        }
        Arc::new(copy)
    }
}

impl Storage for WatchedStorage {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if key == MAP_KEY {
            if self.refuse_map_writes.load(Ordering::SeqCst) {
                return Err(StorageError::Backend {
                    message: "refused by the test".into(),
                });
            }
            self.map_writes.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.inner.remove(key)
    }
}

struct Node {
    fake: FakeEngine,
    bridge: Bridge,
}

impl Node {
    fn start(storage: &Arc<WatchedStorage>) -> Self {
        let fake = FakeEngine::new();
        let bridge = block_on(Bridge::start(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            Arc::clone(storage) as Arc<dyn Storage>,
        ))
        .expect("the bridge starts");
        Self { fake, bridge }
    }

    fn add(&self, device: &TestDevice) -> Vec<EndpointId> {
        self.try_add(device).expect("the device is added")
    }

    fn try_add(&self, device: &TestDevice) -> Result<Vec<EndpointId>, Error> {
        let handle = block_on(self.bridge.add_device(device.spec(), device.initial()))?;
        Ok(handle
            .endpoints()
            .unwrap()
            .iter()
            .map(|e| e.endpoint)
            .collect())
    }

    fn reserve(&self, devices: &[TestDevice]) -> Result<(), Error> {
        let specs: Vec<DeviceSpec> = devices.iter().map(TestDevice::spec).collect();
        self.bridge.reserve_numbers(
            specs
                .iter()
                .map(|spec| (&spec.key, spec.parts.len(), spec.layout)),
        )
    }

    /// The endpoints the node serves right now.
    fn served(&self) -> BTreeSet<EndpointId> {
        self.fake.endpoints().iter().map(|e| e.id).collect()
    }

    fn reserved(&self) -> BTreeSet<EndpointId> {
        self.bridge.reserved_endpoints().into_iter().collect()
    }

    fn stop(self) {
        block_on(self.bridge.stop()).unwrap();
    }
}

/// A light, or a power strip of two plugs when `composed`.
struct TestDevice {
    name: String,
    composed: bool,
}

impl TestDevice {
    fn new(name: &str, composed: bool) -> Self {
        Self {
            name: name.into(),
            composed,
        }
    }

    fn spec(&self) -> DeviceSpec {
        if self.composed {
            DeviceSpec {
                layout: matter_rs_bridge::Layout::Composed,
                key: key(&self.name),
                name: self.name.clone(),
                parts: vec![
                    PartSpec::new(DeviceKind::OnOffPlugInUnit),
                    PartSpec::new(DeviceKind::OnOffPlugInUnit).with_label("Second"),
                ],
            }
        } else {
            DeviceSpec::single(key(&self.name), &self.name, DeviceKind::OnOffLight)
        }
    }

    fn initial(&self) -> InitialValues {
        if self.composed {
            InitialValues::new().with(0, Attribute::OnOff, false).with(
                1,
                Attribute::OnOff,
                Value::Bool(true),
            )
        } else {
            InitialValues::new().value(Attribute::OnOff, false)
        }
    }
}

/// Twenty devices, every fifth one composed.
fn batch() -> Vec<TestDevice> {
    (0..20)
        .map(|i| TestDevice::new(&format!("device-{i:02}"), i % 5 == 4))
        .collect()
}

#[test]
fn a_batch_of_adds_writes_the_numbering_once() {
    let devices = batch();

    // The reference: the same devices added one by one, as without a batch. Every add of a
    // new device writes the whole numbering.
    let single = Arc::new(WatchedStorage::default());
    let one_by_one = Node::start(&single);
    let expected: Vec<Vec<EndpointId>> = devices.iter().map(|d| one_by_one.add(d)).collect();
    assert_eq!(single.map_writes(), devices.len());
    one_by_one.stop();

    // The batch: one write when it is reserved, none for its adds, and the same numbers.
    let storage = Arc::new(WatchedStorage::default());
    let node = Node::start(&storage);
    node.reserve(&devices).unwrap();
    assert_eq!(storage.map_writes(), 1);
    let numbers: Vec<Vec<EndpointId>> = devices.iter().map(|d| node.add(d)).collect();
    assert_eq!(numbers, expected);
    assert_eq!(storage.map_writes(), 1);

    // Reserving a batch whose devices are all numbered writes nothing.
    node.reserve(&devices).unwrap();
    assert_eq!(storage.map_writes(), 1);

    // A single add outside a batch writes at once, as before.
    let extra = TestDevice::new("extra", false);
    node.add(&extra);
    assert_eq!(storage.map_writes(), 2);
    // A device that comes back with its old numbers writes nothing.
    block_on(node.bridge.remove_device(&key("extra"))).unwrap();
    node.add(&extra);
    assert_eq!(storage.map_writes(), 2);
    node.stop();

    // A restart with the same devices writes nothing: every number is known.
    let again = Node::start(&storage);
    again.reserve(&devices).unwrap();
    for (device, numbers) in devices.iter().zip(&expected) {
        assert_eq!(&again.add(device), numbers);
    }
    assert_eq!(storage.map_writes(), 2);
    again.stop();
}

#[test]
fn numbers_survive_a_crash_at_any_point_of_a_batch() {
    // The batch, then two devices added one by one outside it.
    let mut devices = batch();
    let batch_len = devices.len();
    devices.push(TestDevice::new("late-light", false));
    devices.push(TestDevice::new("late-strip", true));
    let storage = Arc::new(WatchedStorage::default());
    let node = Node::start(&storage);

    // The state at every point: before the reservation, after it, and after each add. No
    // endpoint is ever served with a number the storage does not have.
    let mut crashes = vec![(storage.crash_copy(), false, 0)];
    node.reserve(&devices[..batch_len]).unwrap();
    crashes.push((storage.crash_copy(), true, 0));
    let mut numbers = Vec::new();
    for (added, device) in devices.iter().enumerate() {
        numbers.push(node.add(device));
        let copy = storage.crash_copy();
        let probe = Node::start(&copy);
        let persisted = probe.reserved();
        probe.stop();
        assert!(
            node.served().is_subset(&persisted),
            "after {} adds the node serves {:?}, the storage has {:?}",
            added + 1,
            node.served(),
            persisted
        );
        crashes.push((copy, true, added + 1));
    }
    node.stop();

    for (copy, reserved, added) in crashes {
        // After the crash the devices come back in another order: every device that was served
        // gets its numbers back, and so does every device of the batch once the batch was
        // reserved.
        let restarted = Node::start(&copy);
        for (device, before) in devices.iter().zip(&numbers).take(added).rev() {
            assert_eq!(&restarted.add(device), before, "crash after {added} adds");
        }
        if reserved {
            let reserved_rest = devices.iter().zip(&numbers).take(batch_len).skip(added);
            for (device, before) in reserved_rest.rev() {
                assert_eq!(&restarted.add(device), before, "crash after {added} adds");
            }
        }
        restarted.stop();
    }
}

#[test]
fn a_reservation_that_cannot_be_written_is_written_before_the_first_endpoint() {
    let devices = batch();
    let storage = Arc::new(WatchedStorage::default());
    let node = Node::start(&storage);

    storage.refuse_map_writes.store(true, Ordering::SeqCst);
    assert!(matches!(node.reserve(&devices), Err(Error::Storage(_))));
    // The numbers are reserved in memory only; nothing is served.
    assert!(node.served().is_empty());
    // An add while the storage still refuses fails and serves nothing.
    assert!(matches!(node.try_add(&devices[0]), Err(Error::Storage(_))));
    assert!(node.served().is_empty());

    // The storage recovers: the next add writes the numbering before it serves its endpoint,
    // and only that one add writes.
    storage.refuse_map_writes.store(false, Ordering::SeqCst);
    let first = node.add(&devices[0]);
    assert_eq!(storage.map_writes(), 1);
    let rest: Vec<Vec<EndpointId>> = devices[1..].iter().map(|d| node.add(d)).collect();
    assert_eq!(storage.map_writes(), 1);
    node.stop();

    let restarted = Node::start(&storage.crash_copy());
    for (device, before) in devices[1..].iter().zip(&rest).rev() {
        assert_eq!(&restarted.add(device), before);
    }
    assert_eq!(restarted.add(&devices[0]), first);
    restarted.stop();
    // The counter was written with the map.
    assert!(storage.inner.keys().contains(&NEXT_KEY.to_owned()));
}

/// A split device has no parent endpoint, so a batch reserves no number for one: the batch and
/// the add of the device agree.
#[test]
fn a_batch_reserves_no_parent_for_a_split_device() {
    let storage = Arc::new(WatchedStorage::default());
    let node = Node::start(&storage);
    let strip = DeviceSpec {
        layout: matter_rs_bridge::Layout::Split,
        ..TestDevice::new("strip", true).spec()
    };
    node.bridge
        .reserve_numbers([(&strip.key, strip.parts.len(), strip.layout)])
        .unwrap();
    assert_eq!(
        node.reserved(),
        BTreeSet::from([EndpointId::new(2), EndpointId::new(3)])
    );
    assert_eq!(storage.map_writes(), 1);
    let handle = block_on(
        node.bridge
            .add_device(strip, TestDevice::new("strip", true).initial()),
    )
    .unwrap();
    let numbers: Vec<EndpointId> = handle
        .endpoints()
        .unwrap()
        .iter()
        .map(|e| e.endpoint)
        .collect();
    assert_eq!(numbers, vec![EndpointId::new(2), EndpointId::new(3)]);
    assert_eq!(storage.map_writes(), 1);
    node.stop();
}
