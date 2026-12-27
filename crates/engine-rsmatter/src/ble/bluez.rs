//! The Bluetooth radio of this machine: `BlueZ`, the Bluetooth service of Linux, over D-Bus.
//!
//! `BlueZ` does the radio work. This module asks it for four things, each through the D-Bus
//! interface `BlueZ` documents for it
//! (<https://git.kernel.org/pub/scm/bluetooth/bluez.git/tree/doc>):
//!
//! - **the adapter** (`org.bluez.Adapter1`): the first one, or the one named, is told to
//!   look for Bluetooth LE devices and to stop again;
//! - **the devices it sees** (`org.bluez.Device1`): `BlueZ` keeps an object for every device
//!   and puts the service data of its advertisement into the property `ServiceData`. The
//!   objects it has are read when a scan begins, and from then on it says itself what is new:
//!   `InterfacesAdded` for a device it did not know, `PropertiesChanged` for one it did. A
//!   search ends at a given time, and a device may be heard just before that, so what `BlueZ`
//!   heard is taken when it is heard. The objects are still read once a second as well: that
//!   is how the end of `BlueZ` in the middle of a scan is noticed;
//! - **the connection** (`Device1.Connect`), after which `BlueZ` discovers the services of the
//!   device and publishes an object for each characteristic;
//! - **the two characteristics** (`org.bluez.GattCharacteristic1`): `WriteValue` with the
//!   type `request` is a write the device confirms, `StartNotify` subscribes, and `BlueZ`
//!   reports every indication as a change of the property `Value`.
//!
//! What was learned from rs-matter's own `BlueZ` central
//! (<https://github.com/project-chip/rs-matter/blob/main/rs-matter-transport/src/network/btp/gatt/bluez.rs>):
//! a discovery filter with the UUID of the Matter service keeps `BlueZ` from scanning at all,
//! so the filter names the transport only and the service is looked for in what is seen;
//! `BlueZ` fails a connect that races the end of a discovery (`le-connection-abort-by-local`),
//! so a connect is tried a few times.
//!
//! The process needs the right to talk to `org.bluez` on the system bus, which the D-Bus
//! policy of a distribution gives to root and usually to the group `bluetooth`. Nothing here
//! needs more than that.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use futures_lite::StreamExt as _;
use matter_rs_engine::BluetoothFault;
use rs_matter::utils::zbus::fdo::{
    ManagedObjects, ObjectManagerProxy, PropertiesChanged, PropertiesProxy,
};
use rs_matter::utils::zbus::message::{Message, Type};
use rs_matter::utils::zbus::{
    self, Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant,
};
use rs_matter::utils::zbus_proxies::bluez::adapter::AdapterProxy;
use rs_matter::utils::zbus_proxies::bluez::device::DeviceProxy;
use rs_matter::utils::zbus_proxies::bluez::gatt_characteristic::GattCharacteristicProxy;
use zruntime::{Shared, SharedRuntime, Task};

use super::{
    C1_UUID, C2_UUID, MATTER_SERVICE_UUID, Radio, RadioError, RadioFuture, RadioLink, RadioScan,
    Sighting,
};

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";

/// How often the devices `BlueZ` knows are read while a scan runs, besides what it announces.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// How many times a connect is tried, and how long is waited between two.
const CONNECT_ATTEMPTS: usize = 4;
const CONNECT_PAUSE: Duration = Duration::from_millis(500);

/// How long `BlueZ` gets to discover the services of a device it connected to.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(20);
const SERVICES_INTERVAL: Duration = Duration::from_millis(100);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `future` in the background, on the runtime the connections of zbus run on: outside
/// zbus's own `block_on` that is one runtime for the whole process, driven by a thread of its own
/// while it has work. Dropping the task cancels it. `None` when the system has no resources
/// for that runtime, which cannot be while a connection keeps it.
fn spawn(
    name: &'static str,
    future: impl Future<Output = ()> + Send + 'static,
) -> Option<Task<(), Shared>> {
    match SharedRuntime::current() {
        Ok(runtime) => Some(runtime.spawn(name, future)),
        Err(error) => {
            log::warn!("cannot run a task of the Bluetooth radio ({name}): {error}");
            None
        }
    }
}

/// Runs `future` in the background to its end.
fn spawn_detached(name: &'static str, future: impl Future<Output = ()> + Send + 'static) {
    if let Some(task) = spawn(name, future) {
        task.detach();
    }
}

/// What went wrong on the bus, as the seam names it.
fn bus_error(error: &zbus::Error) -> RadioError {
    let text = error.to_string();
    // A bus that starts services on demand answers for a `BlueZ` that is stopped and cannot
    // be started with the error of that attempt: one of systemd (the unit is disabled or
    // masked) or of the bus's own launcher.
    let not_started = text.contains("org.freedesktop.systemd1.")
        || text.contains("org.freedesktop.DBus.Error.Spawn.")
        || text.contains("dbus-org.bluez.service");
    if text.contains("ServiceUnknown") || text.contains("NameHasNoOwner") || not_started {
        RadioError::Unavailable(BluetoothFault::ServiceUnreachable)
    } else if text.contains("AccessDenied") || text.contains("NotAuthorized") {
        RadioError::Unavailable(BluetoothFault::AccessDenied)
    } else if text.contains("UnknownObject") || text.contains("UnknownMethod") {
        // The object is gone: the adapter was pulled or the device forgotten.
        RadioError::Disconnected
    } else {
        RadioError::Failed(text)
    }
}

fn fdo_error(error: &zbus::fdo::Error) -> RadioError {
    bus_error(&zbus::Error::from(error.clone()))
}

/// The Bluetooth radio of this machine, through `BlueZ`.
pub struct BluezRadio {
    /// The name of the adapter, such as `hci0`; the first one when none is named.
    adapter: Option<String>,
    /// The address of the bus `BlueZ` is on; the system bus when none is given.
    bus: Option<String>,
    connection: Mutex<Option<Connection>>,
}

impl Default for BluezRadio {
    fn default() -> Self {
        Self::new()
    }
}

impl BluezRadio {
    /// The first Bluetooth adapter `BlueZ` has, on the system bus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            adapter: None,
            bus: None,
            connection: Mutex::new(None),
        }
    }

    /// Uses the adapter called `name`, such as `hci1`.
    #[must_use]
    pub fn with_adapter(mut self, name: impl Into<String>) -> Self {
        self.adapter = Some(name.into());
        self
    }

    /// Talks to the `BlueZ` on the bus at `address` instead of the system bus: a bus of its
    /// own with virtual adapters, for tests without a radio.
    #[must_use]
    pub fn on_bus(mut self, address: impl Into<String>) -> Self {
        self.bus = Some(address.into());
        self
    }

    /// The connection to the bus, made when it is first needed and again when the bus closed
    /// it: a bus that was restarted is used without a restart of the program.
    async fn connection(&self) -> Result<Connection, RadioError> {
        if let Some(connection) = lock(&self.connection).clone()
            && !connection.is_closed()
        {
            return Ok(connection);
        }
        let unreachable = |error: zbus::Error| {
            log::debug!("no connection to the bus of the Bluetooth service: {error}");
            RadioError::Unavailable(BluetoothFault::ServiceUnreachable)
        };
        let connection = match &self.bus {
            None => Connection::system().await.map_err(unreachable)?,
            Some(address) => zbus::connection::Builder::address(address.as_str())
                .build()
                .await
                .map_err(unreachable)?,
        };
        *lock(&self.connection) = Some(connection.clone());
        Ok(connection)
    }

    /// The object path of the adapter to use.
    async fn adapter_path(&self, connection: &Connection) -> Result<OwnedObjectPath, RadioError> {
        let objects = managed_objects(connection).await?;
        let mut adapters: Vec<&OwnedObjectPath> = objects
            .iter()
            .filter(|(_, interfaces)| interfaces.keys().any(|name| name.as_str() == ADAPTER))
            .map(|(path, _)| path)
            .filter(|path| match &self.adapter {
                Some(name) => path.as_str().rsplit('/').next() == Some(name.as_str()),
                None => true,
            })
            .collect();
        adapters.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        adapters
            .first()
            .map(|path| (*path).clone())
            .ok_or(RadioError::Unavailable(BluetoothFault::NoAdapter))
    }

    async fn adapter(
        &self,
        connection: &Connection,
    ) -> Result<(AdapterProxy<'static>, OwnedObjectPath), RadioError> {
        let path = self.adapter_path(connection).await?;
        let adapter = AdapterProxy::builder(connection)
            .destination(BLUEZ)
            .path(path.clone())
            .build()
            .await
            .map_err(|error| bus_error(&error))?;
        Ok((adapter, path))
    }
}

/// Every object `BlueZ` has, with its interfaces and their properties.
async fn managed_objects(connection: &Connection) -> Result<ManagedObjects, RadioError> {
    let manager = ObjectManagerProxy::new(connection, BLUEZ, "/")
        .await
        .map_err(|error| bus_error(&error))?;
    manager
        .get_managed_objects()
        .await
        .map_err(|error| fdo_error(&error))
}

/// The service data a device advertises for the Matter service, from the properties of its
/// `Device1` interface.
fn matter_service_data(properties: &HashMap<String, OwnedVariant>) -> Option<Vec<u8>> {
    let service_data = properties.get("ServiceData")?;
    let service_data =
        <HashMap<String, OwnedVariant>>::try_from(service_data.try_clone().ok()?).ok()?;
    let data = service_data
        .iter()
        .find(|(uuid, _)| uuid.eq_ignore_ascii_case(MATTER_SERVICE_UUID))
        .map(|(_, data)| data)?;
    <Vec<u8>>::try_from(data.try_clone().ok()?).ok()
}

/// The path of a device and the service data it advertises for the Matter service.
type Seen = (String, Vec<u8>);

/// What `BlueZ` announces about one device while it scans: the device is new, or something
/// about it changed. `None` when that is not the service data of a Matter device below
/// `prefix`.
fn announced(message: &Message, prefix: &str) -> Option<Seen> {
    let header = message.header();
    let (path, properties) = match header.member()?.as_str() {
        "InterfacesAdded" => {
            let (path, mut interfaces): (
                OwnedObjectPath,
                HashMap<String, HashMap<String, OwnedVariant>>,
            ) = message.body().deserialize().ok()?;
            (path.as_str().to_owned(), interfaces.remove(DEVICE)?)
        }
        "PropertiesChanged" => {
            let (interface, changed, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                message.body().deserialize().ok()?;
            if interface != DEVICE {
                return None;
            }
            (header.path()?.as_str().to_owned(), changed)
        }
        _ => return None,
    };
    if !path.starts_with(prefix) {
        return None;
    }
    matter_service_data(&properties).map(|data| (path, data))
}

/// Puts what `BlueZ` announces about the devices below `prefix` into `sightings` until the
/// task is dropped or the bus is gone. A task of its own takes the signals from the
/// connection: signals nobody takes would hold up the answers behind them.
async fn listen(
    connection: &Connection,
    prefix: String,
    sightings: Arc<Queue<Seen>>,
) -> Result<Option<Task<(), Shared>>, zbus::Error> {
    let added = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ)
        .path("/")
        .interface("org.freedesktop.DBus.ObjectManager")
        .member("InterfacesAdded")
        .build()?;
    let changed = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ)
        .path_namespace(prefix.trim_end_matches('/'))
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .arg(0, DEVICE)
        .build()?;
    let added = MessageStream::for_match_rule(added, connection, None).await?;
    let changed = MessageStream::for_match_rule(changed, connection, None).await?;
    let mut signals = futures_lite::stream::race(added, changed);
    Ok(spawn("Bluetooth sightings", async move {
        while let Some(signal) = signals.next().await {
            if let Some(seen) = signal.ok().and_then(|signal| announced(&signal, &prefix)) {
                sightings.push(seen);
            }
        }
    }))
}

impl Radio for BluezRadio {
    fn probe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async {
            let connection = self.connection().await?;
            self.adapter_path(&connection).await.map(|_| ())
        })
    }

    fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>> {
        Box::pin(async {
            let connection = self.connection().await?;
            let (adapter, path) = self.adapter(&connection).await?;
            adapter
                .set_powered(true)
                .await
                .map_err(|error| bus_error(&error))?;
            // Bluetooth LE only, so that BlueZ reports the service data of advertisements.
            let transport = Variant::from("le");
            let mut filter = HashMap::new();
            filter.insert("Transport", &transport);
            adapter
                .set_discovery_filter(filter)
                .await
                .map_err(|error| bus_error(&error))?;
            // Heard from before the discovery begins, so that no device is missed.
            let prefix = format!("{}/", path.as_str());
            let sightings = Arc::new(Queue::default());
            let listener = listen(&connection, prefix.clone(), Arc::clone(&sightings))
                .await
                .map_err(|error| bus_error(&error))?;
            // The scan exists before the discovery is asked for: dropped at any point from
            // here on, it stops the discovery, also one that was asked for and not yet answered.
            let scan = BluezScan {
                connection,
                adapter: Some(adapter),
                prefix,
                reported: HashSet::new(),
                sightings,
                _listener: listener,
                next_read: Instant::now(),
            };
            if let Some(adapter) = &scan.adapter {
                adapter
                    .start_discovery()
                    .await
                    .map_err(|error| bus_error(&error))?;
            }
            let scan: Box<dyn RadioScan> = Box::new(scan);
            Ok(scan)
        })
    }

    fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>> {
        let peripheral = peripheral.to_owned();
        Box::pin(async move {
            let connection = self.connection().await?;
            let path = OwnedObjectPath::try_from(peripheral)
                .map_err(|_| RadioError::NotConnected(String::from("no such device")))?;
            let device = DeviceProxy::builder(&connection)
                .destination(BLUEZ)
                .path(path.clone())
                .build()
                .await
                .map_err(|error| bus_error(&error))?;
            // From here on the device is let go of whenever this future is dropped or fails.
            let mut link = BluezLink {
                connection: connection.clone(),
                device: Some(device),
                c1: None,
                c2: None,
                mtu: None,
                indications: Arc::new(Queue::default()),
                listener: None,
            };
            link.establish(&path).await?;
            let link: Box<dyn RadioLink> = Box::new(link);
            Ok(link)
        })
    }
}

struct BluezScan {
    connection: Connection,
    /// The adapter while it discovers.
    adapter: Option<AdapterProxy<'static>>,
    /// The beginning of the object path of every device of the adapter.
    prefix: String,
    /// What was reported: a device is reported again when it advertises something else.
    reported: HashSet<Seen>,
    /// What was seen and not looked at yet.
    sightings: Arc<Queue<Seen>>,
    /// The task that hears what `BlueZ` announces.
    _listener: Option<Task<(), Shared>>,
    /// When the devices `BlueZ` knows are read again.
    next_read: Instant,
}

impl BluezScan {
    /// Reads the Matter devices `BlueZ` knows.
    async fn read(&self) -> Result<(), RadioError> {
        for (path, interfaces) in &managed_objects(&self.connection).await? {
            if !path.as_str().starts_with(&self.prefix) {
                continue;
            }
            if let Some(service_data) = interfaces
                .iter()
                .find(|(name, _)| name.as_str() == DEVICE)
                .and_then(|(_, properties)| matter_service_data(properties))
            {
                self.sightings
                    .push((path.as_str().to_owned(), service_data));
            }
        }
        Ok(())
    }
}

impl RadioScan for BluezScan {
    fn next(&mut self) -> RadioFuture<'_, Sighting> {
        Box::pin(async {
            loop {
                if self.next_read <= Instant::now() {
                    self.read().await?;
                    self.next_read = Instant::now() + SCAN_INTERVAL;
                }
                let seen = futures_lite::future::or(self.sightings.next(), async {
                    async_io::Timer::at(self.next_read).await;
                    None
                })
                .await;
                if let Some(seen) = seen
                    && self.reported.insert(seen.clone())
                {
                    return Ok(Sighting {
                        peripheral: seen.0,
                        service_data: seen.1,
                    });
                }
            }
        })
    }

    fn stop(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            match self.adapter.take() {
                Some(adapter) => adapter
                    .stop_discovery()
                    .await
                    .map_err(|error| bus_error(&error)),
                None => Ok(()),
            }
        })
    }
}

impl Drop for BluezScan {
    fn drop(&mut self) {
        // Dropped in the middle of a scan: BlueZ is told to stop all the same. A discovery
        // left running costs power, and fails the next connect.
        if let Some(adapter) = self.adapter.take() {
            spawn_detached("stop Bluetooth discovery", async move {
                let _ = adapter.stop_discovery().await;
            });
        }
    }
}

/// What a task hears from `BlueZ`, on its way to the engine: the indications of a link or the
/// sightings of a scan.
struct Queue<T> {
    state: Mutex<QueueState<T>>,
}

struct QueueState<T> {
    queue: VecDeque<T>,
    ended: bool,
    waiter: Option<Waker>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(QueueState {
                queue: VecDeque::new(),
                ended: false,
                waiter: None,
            }),
        }
    }
}

impl<T> Queue<T> {
    fn push(&self, data: T) {
        let mut state = lock(&self.state);
        state.queue.push_back(data);
        let waiter = state.waiter.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn end(&self) {
        let mut state = lock(&self.state);
        state.ended = true;
        let waiter = state.waiter.take();
        drop(state);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    /// The next one; `None` once the task ended the queue and everything it brought was taken.
    async fn next(&self) -> Option<T> {
        poll_fn(|cx| {
            let mut state = lock(&self.state);
            if let Some(data) = state.queue.pop_front() {
                return Poll::Ready(Some(data));
            }
            if state.ended {
                return Poll::Ready(None);
            }
            state.waiter = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// The value of the indication a change of properties of the characteristic carries, if it
/// is one: `BlueZ` reports each indication as a change of the property `Value`.
fn indicated_value(signal: &PropertiesChanged) -> Option<Vec<u8>> {
    let args = signal.args().ok()?;
    if args.interface_name().as_str() != CHARACTERISTIC {
        return None;
    }
    let value = args.changed_properties().get("Value")?;
    // An empty value is no indication: no segment is empty.
    Vec::<u8>::try_from(value.try_clone().ok()?)
        .ok()
        .filter(|value| !value.is_empty())
}

struct BluezLink {
    connection: Connection,
    /// The device while it is connected, or being connected to.
    device: Option<DeviceProxy<'static>>,
    c1: Option<GattCharacteristicProxy<'static>>,
    c2: Option<GattCharacteristicProxy<'static>>,
    mtu: Option<u16>,
    indications: Arc<Queue<Vec<u8>>>,
    /// The task that hears the indications and the end of the connection.
    listener: Option<Task<(), Shared>>,
}

impl BluezLink {
    fn device(&self) -> Result<&DeviceProxy<'static>, RadioError> {
        self.device.as_ref().ok_or(RadioError::Disconnected)
    }

    /// Connects, waits for the services and finds the two characteristics.
    async fn establish(&mut self, path: &OwnedObjectPath) -> Result<(), RadioError> {
        let device = self.device()?.clone();
        let mut attempt = 0;
        loop {
            attempt += 1;
            match device.connect().await {
                Ok(()) => break,
                Err(error) if attempt < CONNECT_ATTEMPTS => {
                    log::debug!("Bluetooth connect attempt {attempt} failed: {error}");
                    async_io::Timer::after(CONNECT_PAUSE).await;
                }
                Err(error) => return Err(RadioError::NotConnected(error.to_string())),
            }
        }

        let mut waited = Duration::ZERO;
        while !device.services_resolved().await.unwrap_or(false) {
            if waited >= SERVICES_TIMEOUT {
                return Err(RadioError::NotConnected(String::from(
                    "the services of the device were not discovered in time",
                )));
            }
            async_io::Timer::after(SERVICES_INTERVAL).await;
            waited += SERVICES_INTERVAL;
        }

        let objects = managed_objects(&self.connection).await?;
        let prefix = format!("{}/", path.as_str());
        let mut found: [Option<OwnedObjectPath>; 2] = [None, None];
        for (path, interfaces) in &objects {
            if !path.as_str().starts_with(&prefix) {
                continue;
            }
            let uuid = interfaces
                .iter()
                .find(|(name, _)| name.as_str() == CHARACTERISTIC)
                .and_then(|(_, properties)| properties.get("UUID"))
                .and_then(|uuid| uuid.try_clone().ok())
                .and_then(|uuid| String::try_from(uuid).ok());
            let Some(uuid) = uuid else {
                continue;
            };
            if uuid.eq_ignore_ascii_case(C1_UUID) {
                found[0] = Some(path.clone());
            } else if uuid.eq_ignore_ascii_case(C2_UUID) {
                found[1] = Some(path.clone());
            }
        }
        let [Some(c1), Some(c2)] = found else {
            return Err(RadioError::NoMatterService);
        };
        let c1 = self.characteristic(c1).await?;
        let c2 = self.characteristic(c2).await?;
        // BlueZ knows the size of a packet once the characteristic was used; before that it
        // says nothing or zero.
        self.mtu = c1.mtu().await.ok().filter(|mtu| *mtu > 0);

        // The listener exists before the engine subscribes, so that the first indication,
        // the answer to the handshake, is not missed. It hears the signals themselves: each
        // carries the value of one indication. The proxy's view of the property would only
        // know the latest value, and of two segments that arrive together one would be
        // heard twice and the other never.
        let properties = PropertiesProxy::builder(&self.connection)
            .destination(BLUEZ)
            .path(c2.inner().path().to_owned())
            .build()
            .await
            .map_err(|error| bus_error(&error))?;
        let mut values = properties
            .receive_properties_changed()
            .await
            .map_err(|error| bus_error(&error))?;
        let mut connected = device.receive_connected_changed().await;
        let indications = Arc::clone(&self.indications);
        let listener = spawn("Bluetooth indications", async move {
            let hear = async {
                while let Some(signal) = values.next().await {
                    if let Some(value) = indicated_value(&signal) {
                        indications.push(value);
                    }
                }
            };
            let gone = async {
                while let Some(change) = connected.next().await {
                    if matches!(change.get().await, Ok(false)) {
                        return;
                    }
                }
            };
            futures_lite::future::or(hear, gone).await;
            indications.end();
        });
        // Without it the link would never hear the device.
        self.listener = Some(listener.ok_or_else(|| {
            RadioError::NotConnected(String::from("the indications cannot be listened to"))
        })?);
        self.c1 = Some(c1);
        self.c2 = Some(c2);
        Ok(())
    }

    async fn characteristic(
        &self,
        path: OwnedObjectPath,
    ) -> Result<GattCharacteristicProxy<'static>, RadioError> {
        GattCharacteristicProxy::builder(&self.connection)
            .destination(BLUEZ)
            .path(path)
            .build()
            .await
            .map_err(|error| bus_error(&error))
    }
}

impl RadioLink for BluezLink {
    fn mtu(&self) -> Option<u16> {
        self.mtu
    }

    fn write(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            let c1 = self.c1.as_ref().ok_or(RadioError::Disconnected)?;
            // A write the device confirms: that is what paces the segments.
            let kind = Variant::from("request");
            let mut options = HashMap::new();
            options.insert("type", &kind);
            c1.write_value(&data, options)
                .await
                .map_err(|error| bus_error(&error))
        })
    }

    fn subscribe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async {
            let c2 = self.c2.as_ref().ok_or(RadioError::Disconnected)?;
            c2.start_notify().await.map_err(|error| bus_error(&error))
        })
    }

    fn indication(&self) -> RadioFuture<'_, Vec<u8>> {
        Box::pin(async {
            self.indications
                .next()
                .await
                .ok_or(RadioError::Disconnected)
        })
    }

    fn disconnect(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.listener = None;
            if let Some(c2) = self.c2.take() {
                // Refused when the device is gone already, which is as good.
                let _ = c2.stop_notify().await;
            }
            match self.device.take() {
                Some(device) => device.disconnect().await.map_err(|error| bus_error(&error)),
                None => Ok(()),
            }
        })
    }
}

impl Drop for BluezLink {
    fn drop(&mut self) {
        // Dropped while connected, or while connecting: BlueZ is told to let go.
        if let Some(device) = self.device.take() {
            spawn_detached("disconnect a Bluetooth device", async move {
                let _ = device.disconnect().await;
            });
        }
    }
}

#[cfg(test)]
mod bus_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use matter_rs_engine::BluetoothFault;
    use rs_matter::utils::zbus::{self, OwnedVariant, Variant};

    use super::{BluezRadio, Queue, bus_error, matter_service_data};
    use crate::ble::{Radio, RadioError};
    use crate::node::block_on;

    fn owned(value: Variant<'_>) -> OwnedVariant {
        OwnedVariant::try_from(value).expect("an owned value")
    }

    #[test]
    fn the_matter_service_data_is_found_among_what_a_device_advertises() {
        let mut advertised = HashMap::new();
        advertised.insert(
            String::from("0000FFF6-0000-1000-8000-00805F9B34FB"),
            Variant::from(vec![0_u8, 0x00, 0x0f, 0xf1, 0xff, 0x01, 0x80, 0x00]),
        );
        advertised.insert(
            String::from("0000180f-0000-1000-8000-00805f9b34fb"),
            Variant::from(vec![0x64_u8]),
        );
        let mut properties = HashMap::new();
        properties.insert(
            String::from("ServiceData"),
            owned(Variant::from(advertised)),
        );
        assert_eq!(
            matter_service_data(&properties),
            Some(vec![0, 0x00, 0x0f, 0xf1, 0xff, 0x01, 0x80, 0x00])
        );

        // A device that advertises something else, nothing, or data of another shape.
        let mut other = HashMap::new();
        other.insert(
            String::from("0000180f-0000-1000-8000-00805f9b34fb"),
            Variant::from(vec![0x64_u8]),
        );
        let mut properties = HashMap::new();
        properties.insert(String::from("ServiceData"), owned(Variant::from(other)));
        assert_eq!(matter_service_data(&properties), None);
        assert_eq!(matter_service_data(&HashMap::new()), None);
        let mut properties = HashMap::new();
        properties.insert(String::from("ServiceData"), owned(Variant::from("text")));
        assert_eq!(matter_service_data(&properties), None);
    }

    #[test]
    fn bus_errors_say_why_bluetooth_cannot_be_used() {
        let named = |name: &str| zbus::Error::Failure(String::from(name));
        assert_eq!(
            bus_error(&named(
                "org.freedesktop.DBus.Error.ServiceUnknown: no org.bluez"
            )),
            RadioError::Unavailable(BluetoothFault::ServiceUnreachable)
        );
        // What a system bus answered for a `BlueZ` that was stopped and disabled, stopped
        // and masked, and what a bus without systemd answers for a service it cannot start.
        for not_started in [
            "org.freedesktop.systemd1.NoSuchUnit: Unit dbus-org.bluez.service not found.",
            "org.freedesktop.DBus.Error.FileExists: Unit dbus-org.bluez.service failed to load \
             properly, please adjust/correct and reload service manager: File exists",
            "org.freedesktop.DBus.Error.Spawn.ChildExited: Launch helper exited with unknown \
             return code 1",
        ] {
            assert_eq!(
                bus_error(&named(not_started)),
                RadioError::Unavailable(BluetoothFault::ServiceUnreachable),
                "{not_started}"
            );
        }
        assert_eq!(
            bus_error(&named("org.freedesktop.DBus.Error.AccessDenied: rejected")),
            RadioError::Unavailable(BluetoothFault::AccessDenied)
        );
        assert_eq!(
            bus_error(&named("org.freedesktop.DBus.Error.UnknownObject: gone")),
            RadioError::Disconnected
        );
        assert!(matches!(
            bus_error(&named(
                "org.bluez.Error.Failed: le-connection-abort-by-local"
            )),
            RadioError::Failed(_)
        ));
    }

    #[test]
    fn indications_are_kept_in_order_until_the_link_ends() {
        let indications = Queue::default();
        indications.push(vec![1]);
        indications.push(vec![2]);
        indications.end();
        // What arrived before the end is still handed out.
        assert_eq!(block_on(indications.next()), Some(vec![1]));
        assert_eq!(block_on(indications.next()), Some(vec![2]));
        assert_eq!(block_on(indications.next()), None);
        assert_eq!(block_on(indications.next()), None);
    }

    /// A bus nobody listens on stands for a machine without the Bluetooth service. The
    /// machine's own bus and adapter are never touched by a test.
    #[test]
    fn a_bus_that_is_not_there_is_named() {
        let radio = BluezRadio::new()
            .with_adapter("hci9")
            .on_bus("unix:path=/nonexistent/matter-rs-test-bus");
        assert_eq!(
            block_on(radio.probe()),
            Err(RadioError::Unavailable(BluetoothFault::ServiceUnreachable))
        );
        assert!(matches!(
            block_on(radio.scan()),
            Err(RadioError::Unavailable(BluetoothFault::ServiceUnreachable))
        ));
        assert!(matches!(
            block_on(radio.connect("/org/bluez/hci9/dev_00_00_00_00_00_00")),
            Err(RadioError::Unavailable(BluetoothFault::ServiceUnreachable))
        ));
    }
}
