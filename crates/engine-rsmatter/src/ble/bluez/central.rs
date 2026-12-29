//! The central side of the radio: looking for devices, connecting to one and talking to its
//! two characteristics. See the module above for what `BlueZ` is asked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_lite::StreamExt as _;
use rs_matter::utils::zbus::fdo::{PropertiesChanged, PropertiesProxy};
use rs_matter::utils::zbus::message::{Message, Type};
use rs_matter::utils::zbus::names::InterfaceName;
use rs_matter::utils::zbus::{
    self, Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant,
};
use rs_matter::utils::zbus_proxies::bluez::adapter::AdapterProxy;
use rs_matter::utils::zbus_proxies::bluez::device::DeviceProxy;
use rs_matter::utils::zbus_proxies::bluez::gatt_characteristic::GattCharacteristicProxy;
use zruntime::{Shared, Task};

use super::{
    BLUEZ, BluezRadio, CHARACTERISTIC, DEVICE, Queue, bus_error, managed_objects, spawn,
    spawn_detached,
};
use crate::ble::{
    C1_UUID, C2_UUID, MATTER_SERVICE_UUID, Radio, RadioError, RadioFuture, RadioLink, RadioScan,
    Sighting,
};

/// How often the devices `BlueZ` knows are read while a scan runs, besides what it announces.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// How long a device is connected to, over and over, until it holds with its services known.
/// A weak link takes several attempts: a connect finds no advertisement in time, or succeeds
/// and drops a moment later.
pub(super) const CONNECT_TIME: Duration = Duration::from_secs(60);

/// How long is waited between two attempts.
const CONNECT_PAUSE: Duration = Duration::from_millis(500);

/// How many connects in a row may fail at once, and what that is. `BlueZ` takes seconds to
/// find out that a device does not answer; an answer that comes at once says that it did not
/// try. That passes after a scan or a dropped link that is still being cleared away, or it
/// does not pass at all.
const REFUSED_ATTEMPTS: usize = 4;
const AT_ONCE: Duration = Duration::from_secs(1);

/// How long `BlueZ` gets to discover the services of a device it connected to.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(20);
const SERVICES_INTERVAL: Duration = Duration::from_millis(100);

/// How long after a connect that succeeded `BlueZ` may still say that the device is not
/// connected: the two come to it from the system in no fixed order.
const CONNECTED_GRACE: Duration = Duration::from_secs(1);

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

impl BluezRadio {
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
            link.establish(&path, self.connect_time).await?;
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

/// Why an attempt to connect to a device came to nothing.
enum Setback {
    /// The device did not let itself be connected to.
    Refused(RadioError),
    /// The connection was there and dropped.
    Dropped(RadioError),
    /// Another attempt would end the same way.
    Final(RadioError),
}

fn dropped() -> Setback {
    Setback::Dropped(RadioError::NotConnected(String::from(
        "the connection dropped before the services of the device were known",
    )))
}

/// The connection of a device as `BlueZ` sees it.
struct DeviceState {
    connected: bool,
    services_resolved: bool,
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

    /// Connects, waits for the services and finds the two characteristics, again and again
    /// for up to `limit` as long as it is the connection that fails.
    async fn establish(
        &mut self,
        path: &OwnedObjectPath,
        limit: Duration,
    ) -> Result<(), RadioError> {
        let end = Instant::now() + limit;
        let mut refused = 0;
        let mut was_connected = false;
        loop {
            let began = Instant::now();
            // An attempt that is given up leaves a connect with `BlueZ` that the end of this
            // link takes back.
            let setback =
                futures_lite::future::or(async { Some(self.attempt(path).await) }, async {
                    async_io::Timer::at(end).await;
                    None
                })
                .await;
            let error = match setback {
                None => {
                    return Err(RadioError::NotConnected(String::from(
                        "no connection that holds came about in time",
                    )));
                }
                Some(Ok(())) => return Ok(()),
                Some(Err(Setback::Final(error))) => return Err(error),
                Some(Err(Setback::Dropped(error))) => {
                    was_connected = true;
                    error
                }
                // Counted only until a connection was there: from then on it is known that
                // the adapter can and the device answers.
                Some(Err(Setback::Refused(error)))
                    if !was_connected && began.elapsed() < AT_ONCE =>
                {
                    refused += 1;
                    if refused >= REFUSED_ATTEMPTS {
                        return Err(error);
                    }
                    error
                }
                Some(Err(Setback::Refused(error))) => {
                    refused = 0;
                    error
                }
            };
            log::debug!("no Bluetooth connection that holds yet: {error}");
            if Instant::now() + CONNECT_PAUSE >= end {
                return Err(error);
            }
            async_io::Timer::after(CONNECT_PAUSE).await;
        }
    }

    /// One connection, until its characteristics are known and listened to.
    async fn attempt(&mut self, path: &OwnedObjectPath) -> Result<(), Setback> {
        let device = self.device().map_err(Setback::Final)?.clone();
        device
            .connect()
            .await
            .map_err(|error| match bus_error(&error) {
                gone @ RadioError::Unavailable(_) => Setback::Final(gone),
                // `BlueZ` forgot the device: only a scan brings it back.
                RadioError::Disconnected => {
                    Setback::Final(RadioError::NotConnected(error.to_string()))
                }
                _ => Setback::Refused(RadioError::NotConnected(error.to_string())),
            })?;
        self.await_services(path).await?;
        if let Err(error) = self.find_characteristics(path, &device).await {
            // `BlueZ` takes the characteristics away with the connection: that one is
            // missing means something only while the device is connected.
            return Err(match self.state(path).await {
                Ok(state) if state.connected => Setback::Final(error),
                _ => dropped(),
            });
        }
        // The end of the connection is heard from here on; one that came before is not.
        if self.state(path).await?.connected {
            Ok(())
        } else {
            Err(dropped())
        }
    }

    /// What `BlueZ` says about the connection right now. It is asked, not remembered: what
    /// is remembered may still be about the connection before.
    async fn state(&self, path: &OwnedObjectPath) -> Result<DeviceState, Setback> {
        let known = async {
            PropertiesProxy::builder(&self.connection)
                .destination(BLUEZ)
                .path(path.clone())
                .build()
                .await?
                .get_all(InterfaceName::try_from(DEVICE)?.into())
                .await
                .map_err(zbus::Error::from)
        }
        .await
        .map_err(|error| Setback::Final(bus_error(&error)))?;
        let is = |name: &str| {
            known
                .get(name)
                .and_then(|value| bool::try_from(value).ok())
                .unwrap_or(false)
        };
        Ok(DeviceState {
            connected: is("Connected"),
            services_resolved: is("ServicesResolved"),
        })
    }

    /// Waits until `BlueZ` knows the services of the device, or the connection is gone.
    async fn await_services(&self, path: &OwnedObjectPath) -> Result<(), Setback> {
        let began = Instant::now();
        let mut was_connected = false;
        loop {
            let state = self.state(path).await?;
            was_connected |= state.connected;
            if state.connected && state.services_resolved {
                return Ok(());
            }
            if !state.connected && (was_connected || began.elapsed() >= CONNECTED_GRACE) {
                return Err(dropped());
            }
            if began.elapsed() >= SERVICES_TIMEOUT {
                return Err(Setback::Final(RadioError::NotConnected(String::from(
                    "the services of the device were not discovered in time",
                ))));
            }
            async_io::Timer::after(SERVICES_INTERVAL).await;
        }
    }

    /// Finds the two characteristics among the objects of `BlueZ` and listens to C2 and to
    /// the end of the connection.
    async fn find_characteristics(
        &mut self,
        path: &OwnedObjectPath,
        device: &DeviceProxy<'static>,
    ) -> Result<(), RadioError> {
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
        // A queue of its own for every connection: the one before ended its queue.
        self.listener = None;
        self.indications = Arc::new(Queue::default());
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
mod tests {
    use std::collections::HashMap;

    use matter_rs_engine::BluetoothFault;
    use rs_matter::utils::zbus::{OwnedVariant, Variant};

    use super::matter_service_data;
    use crate::ble::bluez::BluezRadio;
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
