//! Values an adapter does not know when it adds a device: null where the attribute allows it,
//! otherwise what the adapter reported last, remembered across restarts in one record that is
//! written rarely.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use matter_rs_bridge::{
    Attribute, Bridge, DeviceHandle, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Options,
    PartFeature, PartSpec, REMEMBER_INTERVAL, REMEMBERED_KEY, Timer,
};
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, BoxFuture, EndpointId, MemoryStorage, NetworkConfig, NodeIdentity, ProductId,
    Secret, Storage, StorageError, Value, VendorId,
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
        unique_id: "bridge-test".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

fn key(name: &str) -> DeviceKey {
    DeviceKey::new(name).unwrap()
}

/// A storage that counts the writes of the remembered values and can refuse them.
#[derive(Default)]
struct CountingStorage {
    inner: MemoryStorage,
    writes: AtomicUsize,
    refuse: Mutex<bool>,
}

impl CountingStorage {
    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl Storage for CountingStorage {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if key == REMEMBERED_KEY {
            if *self.refuse.lock().unwrap() {
                return Err(StorageError::Backend {
                    message: "refused by the test".into(),
                });
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.inner.remove(key)
    }
}

/// One sleep: whether it has ended, and who waits for it.
type SleepState = Mutex<(bool, Option<Waker>)>;
type Sleep = Arc<SleepState>;
/// A sleep the bridge started: its duration and the sleep, for as long as the bridge keeps it.
type Started = (Duration, Weak<SleepState>);

/// A timer whose sleeps the test ends by hand.
#[derive(Clone, Default)]
struct Clock {
    sleeps: Arc<Mutex<Vec<Started>>>,
}

impl Clock {
    /// The sleeps of the remember interval that somebody still waits for.
    fn waiting(&self) -> usize {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .filter(|(duration, _)| *duration == REMEMBER_INTERVAL)
            .filter_map(|(_, shared)| shared.upgrade())
            .filter(|shared| !shared.lock().unwrap().0)
            .count()
    }

    /// How many sleeps of the remember interval were ever started.
    fn started(&self) -> usize {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .filter(|(duration, _)| *duration == REMEMBER_INTERVAL)
            .count()
    }

    /// Lets the remember interval pass.
    fn pass_interval(&self) {
        let waker = {
            let sleeps = self.sleeps.lock().unwrap();
            let shared: Sleep = sleeps
                .iter()
                .filter(|(duration, _)| *duration == REMEMBER_INTERVAL)
                .filter_map(|(_, shared)| shared.upgrade())
                .find(|shared| !shared.lock().unwrap().0)
                .expect("the bridge waits for the remember interval");
            let mut state = shared.lock().unwrap();
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Timer for Clock {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let shared: Sleep = Arc::new(Mutex::new((false, None)));
        self.sleeps
            .lock()
            .unwrap()
            .push((duration, Arc::downgrade(&shared)));
        Box::pin(core::future::poll_fn(move |cx| {
            let mut state = shared.lock().unwrap();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }))
    }
}

/// Waits until the condition holds; the product thread works on its own.
fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// A bridge on a fake engine with a product thread that pulls its events.
struct Run {
    fake: FakeEngine,
    bridge: Arc<Bridge>,
    clock: Clock,
    product: Option<JoinHandle<()>>,
}

impl Run {
    fn start(storage: &Arc<CountingStorage>) -> Self {
        let clock = Clock::default();
        let fake = FakeEngine::new();
        let bridge = block_on(Bridge::start_with(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            Arc::clone(storage) as Arc<dyn Storage>,
            Options {
                response_timeout: Duration::from_secs(3600),
                timer: Some(Arc::new(clock.clone())),
            },
        ))
        .expect("the bridge starts");
        let bridge = Arc::new(bridge);
        let product = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || while block_on(bridge.next_command()).is_ok() {})
        };
        Self {
            fake,
            bridge,
            clock,
            product: Some(product),
        }
    }

    fn add(&self, spec: DeviceSpec, initial: InitialValues) -> DeviceHandle {
        block_on(self.bridge.add_device(spec, initial)).expect("the device is added")
    }

    /// A plug whose adapter does not know whether it is on; `false` is its stand-in.
    fn plug(&self, name: &str) -> DeviceHandle {
        self.add(
            DeviceSpec::single(key(name), name, DeviceKind::OnOffPlugInUnit),
            InitialValues::new()
                .unknown(0, Attribute::OnOff, false)
                .reachable(false),
        )
    }

    fn read(&self, endpoint: u16, attribute: Attribute) -> Option<Value> {
        let (cluster, id) = attribute.path();
        self.fake.read(EndpointId::new(endpoint), cluster, id)
    }

    fn stop(mut self) {
        block_on(self.bridge.stop()).unwrap();
        if let Some(product) = self.product.take() {
            product.join().unwrap();
        }
    }
}

#[test]
fn an_unknown_nullable_value_is_null_and_nothing_is_awaited_or_stored() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let sensor = run.add(
        DeviceSpec::single(key("sensor"), "Sensor", DeviceKind::TemperatureSensor),
        // The stand-in is not used: the attribute may be null.
        InitialValues::new().unknown(0, Attribute::Temperature, Value::I16(-27315)),
    );
    assert_eq!(run.read(2, Attribute::Temperature), Some(Value::Null));
    assert!(sensor.awaited().is_empty());

    block_on(sensor.set(0, Attribute::Temperature, Value::I16(2150))).unwrap();
    assert_eq!(run.read(2, Attribute::Temperature), Some(Value::I16(2150)));
    assert_eq!(run.clock.started(), 0, "a nullable value is not remembered");
    run.stop();
    assert_eq!(storage.writes(), 0);
    assert_eq!(storage.load(REMEMBERED_KEY).unwrap(), None);

    // After a restart the value is unknown again, and null.
    let second = Run::start(&storage);
    let sensor = second.add(
        DeviceSpec::single(key("sensor"), "Sensor", DeviceKind::TemperatureSensor),
        InitialValues::new().unknown(0, Attribute::Temperature, Value::I16(0)),
    );
    assert_eq!(second.read(2, Attribute::Temperature), Some(Value::Null));
    assert!(sensor.awaited().is_empty());
    second.stop();
}

#[test]
fn a_reported_value_is_served_again_after_a_restart() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    // Never seen: the stand-in is served and the value is awaited.
    assert_eq!(plug.awaited(), [(0, Attribute::OnOff)]);
    assert_eq!(run.read(2, Attribute::OnOff), Some(Value::Bool(false)));

    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    assert!(plug.awaited().is_empty());
    run.stop();

    let second = Run::start(&storage);
    let plug = second.plug("plug");
    assert!(plug.awaited().is_empty(), "the value is remembered");
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    // A report replaces the remembered value.
    block_on(plug.set(0, Attribute::OnOff, false)).unwrap();
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    second.stop();

    let third = Run::start(&storage);
    let plug = third.plug("plug");
    assert!(plug.awaited().is_empty());
    assert_eq!(third.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    third.stop();
}

#[test]
fn a_value_that_was_never_reported_stays_awaited_across_restarts() {
    let storage = Arc::new(CountingStorage::default());
    for _ in 0..2 {
        let run = Run::start(&storage);
        let plug = run.plug("plug");
        assert_eq!(plug.awaited(), [(0, Attribute::OnOff)]);
        run.stop();
    }
    assert_eq!(
        storage.writes(),
        0,
        "nothing was reported, nothing is written"
    );
}

#[test]
fn only_the_awaited_attributes_of_a_device_hold_it_back() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let mut part = PartSpec::new(DeviceKind::Thermostat);
    part.features = vec![PartFeature::Heating];
    let spec = DeviceSpec {
        layout: matter_rs_bridge::Layout::Composed,
        key: key("thermostat"),
        name: "Thermostat".into(),
        parts: vec![part],
    };
    let initial = InitialValues::new()
        .unknown(0, Attribute::LocalTemperature, Value::I16(0))
        .unknown(0, Attribute::SystemMode, Value::U8(0))
        .unknown(0, Attribute::OccupiedHeatingSetpoint, Value::I16(700))
        // Known: fixed in the adapter's configuration.
        .with(0, Attribute::AbsMinHeatSetpointLimit, Value::I16(700))
        .with(0, Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000));
    let thermostat = run.add(spec, initial);
    assert_eq!(run.read(2, Attribute::LocalTemperature), Some(Value::Null));
    assert_eq!(
        thermostat.awaited(),
        [
            (0, Attribute::OccupiedHeatingSetpoint),
            (0, Attribute::SystemMode)
        ]
    );
    block_on(thermostat.set(0, Attribute::SystemMode, Value::U8(4))).unwrap();
    assert_eq!(
        thermostat.awaited(),
        [(0, Attribute::OccupiedHeatingSetpoint)]
    );
    block_on(thermostat.set(0, Attribute::OccupiedHeatingSetpoint, Value::I16(2100))).unwrap();
    assert!(thermostat.awaited().is_empty());
    run.stop();
}

#[test]
fn a_value_the_adapter_knows_is_not_remembered() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let light = run.add(
        DeviceSpec::single(key("light"), "Light", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    assert!(light.awaited().is_empty());
    block_on(light.set(0, Attribute::OnOff, true)).unwrap();
    assert_eq!(run.clock.started(), 0);
    run.stop();
    assert_eq!(storage.writes(), 0);

    // The adapter's own value stands at the next start, not the last report.
    let second = Run::start(&storage);
    second.add(
        DeviceSpec::single(key("light"), "Light", DeviceKind::OnOffLight),
        InitialValues::new().value(Attribute::OnOff, false),
    );
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    second.stop();
}

#[test]
fn reports_are_written_after_the_interval_and_at_the_stop_not_one_by_one() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    let other = run.plug("other");
    for on in [true, false, true, false, true] {
        block_on(plug.set(0, Attribute::OnOff, on)).unwrap();
        block_on(other.set(0, Attribute::OnOff, !on)).unwrap();
    }
    assert_eq!(storage.writes(), 0, "a report does not write");
    // One wait for all of them, started by the first change.
    eventually("the bridge waits for the interval", || {
        run.clock.waiting() == 1
    });
    assert_eq!(run.clock.started(), 1);

    run.clock.pass_interval();
    eventually("the interval's write", || storage.writes() == 1);
    assert_eq!(run.clock.waiting(), 0);

    // The same values again: nothing changed, nothing to wait for or to write.
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    block_on(other.set(0, Attribute::OnOff, false)).unwrap();
    assert_eq!(run.clock.started(), 1);

    // A change starts the next wait; the stop writes without waiting for it.
    block_on(plug.set(0, Attribute::OnOff, false)).unwrap();
    eventually("the bridge waits again", || run.clock.waiting() == 1);
    assert_eq!(storage.writes(), 1);
    run.stop();
    assert_eq!(storage.writes(), 2);

    // A run without changes writes nothing at all.
    let second = Run::start(&storage);
    let plug = second.plug("plug");
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    block_on(plug.set(0, Attribute::OnOff, false)).unwrap();
    second.stop();
    assert_eq!(storage.writes(), 2);
}

#[test]
fn a_write_that_fails_is_tried_again_after_the_next_interval() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    eventually("the bridge waits for the interval", || {
        run.clock.waiting() == 1
    });
    *storage.refuse.lock().unwrap() = true;
    run.clock.pass_interval();
    eventually("the bridge waits again after the failure", || {
        run.clock.started() == 2 && run.clock.waiting() == 1
    });
    assert_eq!(storage.writes(), 0);
    *storage.refuse.lock().unwrap() = false;
    run.clock.pass_interval();
    eventually("the second attempt writes", || storage.writes() == 1);
    run.stop();
    assert_eq!(storage.writes(), 1);
}

#[test]
fn a_forgotten_device_starts_without_remembered_values() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    let kept = run.plug("kept");
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    block_on(kept.set(0, Attribute::OnOff, true)).unwrap();
    block_on(run.bridge.forget_device(&key("plug"))).unwrap();
    // In the same run already.
    assert_eq!(run.plug("plug").awaited(), [(0, Attribute::OnOff)]);
    run.stop();

    let second = Run::start(&storage);
    assert_eq!(second.plug("plug").awaited(), [(0, Attribute::OnOff)]);
    assert!(second.plug("kept").awaited().is_empty());
    second.stop();
}

#[test]
fn a_removed_device_keeps_its_remembered_values_when_it_comes_back_unchanged() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    block_on(run.bridge.remove_device(&key("plug"))).unwrap();
    let plug = run.plug("plug");
    assert!(plug.awaited().is_empty());
    assert_eq!(run.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    run.stop();
}

#[test]
fn a_device_with_other_parts_drops_its_remembered_values() {
    let storage = Arc::new(CountingStorage::default());
    let strip = |kinds: [DeviceKind; 2]| DeviceSpec {
        layout: matter_rs_bridge::Layout::Composed,
        key: key("strip"),
        name: "Strip".into(),
        parts: kinds.into_iter().map(PartSpec::new).collect(),
    };
    let unknown = || {
        InitialValues::new()
            .unknown(0, Attribute::OnOff, false)
            .unknown(1, Attribute::OnOff, false)
            .reachable(false)
    };
    let both = [(0, Attribute::OnOff), (1, Attribute::OnOff)];
    let kinds = [DeviceKind::OnOffPlugInUnit, DeviceKind::OnOffLight];

    let run = Run::start(&storage);
    let device = run.add(strip(kinds), unknown());
    assert_eq!(device.awaited(), both);
    block_on(device.set(0, Attribute::OnOff, true)).unwrap();
    block_on(device.set(1, Attribute::OnOff, true)).unwrap();
    run.stop();

    // The same parts: remembered.
    let second = Run::start(&storage);
    assert!(second.add(strip(kinds), unknown()).awaited().is_empty());
    second.stop();

    // The parts swapped: the same attributes in the same places, but of other parts. Nothing
    // is inherited, in this run or a later one.
    let swapped = [DeviceKind::OnOffLight, DeviceKind::OnOffPlugInUnit];
    let third = Run::start(&storage);
    assert_eq!(third.add(strip(swapped), unknown()).awaited(), both);
    third.stop();
    let fourth = Run::start(&storage);
    assert_eq!(fourth.add(strip(kinds), unknown()).awaited(), both);
    fourth.stop();
}

#[test]
fn another_kind_under_the_same_key_inherits_nothing() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let plug = run.plug("device");
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    run.stop();

    let second = Run::start(&storage);
    let light = second.add(
        DeviceSpec::single(key("device"), "Device", DeviceKind::OnOffLight),
        InitialValues::new().unknown(0, Attribute::OnOff, false),
    );
    assert_eq!(light.awaited(), [(0, Attribute::OnOff)]);
    assert_eq!(second.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    second.stop();
}

/// The record of one plug `plug` whose `OnOff` is `value` in the bridge's value encoding.
fn record(value: &[u8]) -> Vec<u8> {
    let mut values = vec![1];
    values.extend(0u16.to_be_bytes());
    values.extend(0x0006u32.to_be_bytes());
    values.extend(0u32.to_be_bytes());
    values.extend(u16::try_from(value.len()).unwrap().to_be_bytes());
    values.extend(value);
    let mut record = vec![1, 4];
    record.extend(b"plug");
    record.push(6);
    record.extend(0x010Au32.to_be_bytes());
    record.extend(0u16.to_be_bytes());
    record.extend(u32::try_from(values.len()).unwrap().to_be_bytes());
    record.extend(values);
    record
}

#[test]
fn a_remembered_value_that_does_not_fit_or_cannot_be_read_is_not_served() {
    // The record as the bridge writes it is read.
    let storage = Arc::new(CountingStorage::default());
    storage.store(REMEMBERED_KEY, &record(&[0x01, 1])).unwrap();
    let run = Run::start(&storage);
    assert!(run.plug("plug").awaited().is_empty());
    assert_eq!(run.read(2, Attribute::OnOff), Some(Value::Bool(true)));
    run.stop();

    // A value of another type (`u8` 7) is not a value of `OnOff`.
    let storage = Arc::new(CountingStorage::default());
    storage.store(REMEMBERED_KEY, &record(&[0x02, 7])).unwrap();
    let run = Run::start(&storage);
    assert_eq!(run.plug("plug").awaited(), [(0, Attribute::OnOff)]);
    assert_eq!(run.read(2, Attribute::OnOff), Some(Value::Bool(false)));
    run.stop();

    // A record that cannot be read does not stop the bridge; the devices wait.
    let storage = Arc::new(CountingStorage::default());
    storage.store(REMEMBERED_KEY, &[0xFF, 1, 2, 3]).unwrap();
    let run = Run::start(&storage);
    let plug = run.plug("plug");
    assert_eq!(plug.awaited(), [(0, Attribute::OnOff)]);
    block_on(plug.set(0, Attribute::OnOff, true)).unwrap();
    run.stop();
    let second = Run::start(&storage);
    assert!(second.plug("plug").awaited().is_empty());
    second.stop();
}

#[test]
fn a_factory_reset_keeps_what_the_added_devices_reported() {
    let storage = Arc::new(CountingStorage::default());
    let run = Run::start(&storage);
    let live = run.plug("live");
    let gone = run.plug("gone");
    block_on(live.set(0, Attribute::OnOff, true)).unwrap();
    block_on(gone.set(0, Attribute::OnOff, true)).unwrap();
    block_on(run.bridge.remove_device(&key("gone"))).unwrap();
    block_on(run.bridge.factory_reset()).unwrap();
    run.stop();

    let second = Run::start(&storage);
    assert!(second.plug("live").awaited().is_empty());
    assert_eq!(second.plug("gone").awaited(), [(0, Attribute::OnOff)]);
    second.stop();
}
