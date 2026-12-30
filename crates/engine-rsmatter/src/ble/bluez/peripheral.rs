//! The peripheral side of the radio: the node advertises the Matter service and serves its
//! two characteristics to the commissioner that connects.
//!
//! `BlueZ` is asked for three things, each through the D-Bus interface it documents for it
//! (<https://git.kernel.org/pub/scm/bluetooth/bluez.git/tree/doc>):
//!
//! - **a GATT application** (`org.bluez.GattManager1.RegisterApplication`): this process
//!   publishes the Matter service with C1 and C2 as objects on the bus, and `BlueZ` puts them
//!   into the attribute table of the adapter. What a commissioner writes to C1 arrives as the
//!   call `WriteValue`; when it subscribes to C2, `BlueZ` calls `AcquireNotify` and gets one
//!   end of a socket pair, on which every packet written is one indication. `BlueZ` closes
//!   its end when the commissioner unsubscribes or disconnects;
//! - **an advertisement** (`org.bluez.LEAdvertisingManager1.RegisterAdvertisement`), an
//!   object of this process that says what is advertised and how often. It is taken back
//!   while a commissioner is subscribed and registered again when it is gone;
//! - **the end of a connection** (`org.bluez.Device1.Disconnect`) for a commissioner that
//!   does nothing.
//!
//! What was learned from rs-matter's own `BlueZ` peripheral
//! (<https://github.com/project-chip/rs-matter/blob/main/rs-matter-transport/src/network/btp/gatt/bluez.rs>):
//! the objects and properties `BlueZ` wants to see, that C2 has to show the property
//! `NotifyAcquired` for `AcquireNotify` to be called, and that the socket pair has to be of
//! the type `SOCK_SEQPACKET`.
//!
//! **Nothing of the adapter is changed.** It is not switched on, not made discoverable or
//! pairable, and gets no other name: an adapter that is switched off is named as that, and
//! is the business of whoever switched it off. The advertisement and the application are
//! this process's own, and `BlueZ` removes both when the process leaves the bus.
//!
//! **What is registered has an owner from the first object on.** Putting the node on the air
//! takes several calls, and the one who asked may give up at any of them: the window closed,
//! the node ends. Taking it off the air takes several calls as well. Both are owned by an
//! [`Owner`], which takes everything down in a task of its own as soon as it is asked to or
//! dropped, whichever call was under way; a call whose answer nobody waited for counts as
//! made.
//!
//! **`BlueZ` is a client of the commissioner as well.** It reads the services of whoever
//! connects, for its own ends: the battery level among them. An iPhone or iPad gives that
//! only to what is paired with it over Bluetooth, `BlueZ` asks for the pairing, the phone
//! refuses, and the kernel ends the connection about a second after the commissioner
//! subscribed
//! (<https://github.com/bluez/bluez/blob/5.82/profiles/battery/battery.c>, `change_security`
//! in <https://github.com/bluez/bluez/blob/5.82/src/shared/att.c>, `smp_recv_cb` in
//! <https://github.com/torvalds/linux/blob/v6.12/net/bluetooth/smp.c>). No call and no
//! property of the bus keeps `BlueZ` from it: with an agent of our own, on an adapter that is
//! not pairable, with the device trusted or its profile disconnected it goes the same way.
//! Only its configuration file does, which is not ours; what is left to this module is to
//! say that it happened ([`Announced::read_battery_of`]).
//!
//! **Nothing here waits or fails for a commissioner.** The calls of `BlueZ` are answered at
//! once from a queue of fixed size: a commissioner that writes faster than the node reads is
//! told that the write failed. A second one that subscribes is refused.
//!
//! **A radio that goes away is noticed.** Once a second the adapter is looked at: an adapter
//! that is gone or switched off, and a `BlueZ` that is another process than the one the
//! advertisement was registered with, end what is on the air with the reason.

use std::collections::HashMap;
use std::future::Future;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::net::UnixDatagram;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use matter_rs_engine::BluetoothFault;
use rs_matter::utils::zbus::fdo::{DBusProxy, ObjectManager};
use rs_matter::utils::zbus::names::BusName;
use rs_matter::utils::zbus::{
    self, Connection, ObjectPath, OwnedFd, OwnedObjectPath, OwnedVariant, Variant, interface,
};
use rs_matter::utils::zbus_proxies::bluez::adapter::AdapterProxy;
use rs_matter::utils::zbus_proxies::bluez::device::DeviceProxy;
use rs_matter::utils::zbus_proxies::bluez::gatt_manager::GattManagerProxy;
use rs_matter::utils::zbus_proxies::bluez::le_advertising_manager::LEAdvertisingManagerProxy;
use socket2::{Domain, Socket, Type};
use zruntime::{Shared, Task};

use super::{ADAPTER, BLUEZ, BluezRadio, Queue, bus_error, lock, managed_objects, spawn};
use crate::ble::{
    Advertisement, Announced, Beacon, C1_UUID, C2_UUID, CentralEvent, MATTER_SERVICE_UUID,
    RadioError, RadioFuture,
};

const GATT_MANAGER: &str = "org.bluez.GattManager1";
const ADVERTISING_MANAGER: &str = "org.bluez.LEAdvertisingManager1";

/// The service with the battery level, as `BlueZ` writes its UUID.
const BATTERY_SERVICE_UUID: &str = "0000180f-0000-1000-8000-00805f9b34fb";

/// How often the adapter is looked at while the node is on the air.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// How often the node is advertised, in milliseconds: the least and the most between two
/// advertisements, of which the adapter picks one.
type Interval = (u32, u32);

/// How often the node is advertised for the first [`EAGER_TIME`], and how often from then on.
/// The Matter Core Specification ("Advertising Interval") has a device advertise every 20 to
/// 60 ms for 30 seconds and every 150 to 1200 ms after that, which are also the numbers of
/// the reference SDK
/// (<https://github.com/project-chip/connectedhomeip/blob/master/src/include/platform/CHIPDeviceConfig.h>).
/// The second one stays at the quick end of that: a node on a machine saves nothing worth
/// having by being heard of later, and a connect waits for an advertisement too.
///
/// Without these the kernel advertises every 1280 ms. `BlueZ` documents the properties
/// `MinInterval` and `MaxInterval`, and applies them without its experimental mode
/// (<https://github.com/bluez/bluez/blob/5.82/src/advertising.c>, the table `parsers`); it
/// looks for the properties it knows and never sees others, so a `BlueZ` from before them
/// advertises as it did.
const EAGER: Interval = (20, 60);
const STEADY: Interval = (150, 210);
pub(super) const EAGER_TIME: Duration = Duration::from_secs(30);

/// How many writes of a commissioner wait for the node at most.
const EVENT_LIMIT: usize = 64;

/// The largest packet read from the socket of the indications; `BlueZ` writes a byte there
/// for every indication the commissioner confirmed.
const CONFIRMATION_BUFFER: usize = 16;

/// Numbers the objects of this process, so that two nodes in one process, and one node
/// after the other, never share a path.
static BEACONS: AtomicU32 = AtomicU32::new(0);

/// What the task that keeps the advertisement is told.
enum Command {
    /// A commissioner subscribed: nothing is advertised while it is served.
    Subscribed,
    /// The commissioner is gone: the node is advertised again.
    Unsubscribed,
    /// `BlueZ` took the advertisement back itself.
    Released,
}

/// The commissioner that is subscribed, and the socket its indications are written to.
struct Subscription {
    /// The name `BlueZ` has for the commissioner.
    central: String,
    socket: Arc<Async<UnixDatagram>>,
    /// Hears the end of the subscription; dropped with it.
    reader: Option<Task<(), Shared>>,
}

/// What the objects on the bus, the tasks and the node share.
struct State {
    events: Queue<Result<CentralEvent, RadioError>>,
    /// How many events wait in the queue.
    waiting: AtomicUsize,
    /// Why the radio is gone, once it is.
    lost: Mutex<Option<RadioError>>,
    subscription: Mutex<Option<Subscription>>,
    commands: Queue<Command>,
    /// Whether the advertisement may be registered with `BlueZ` right now: set before
    /// `BlueZ` is asked to register it, cleared after it was asked to forget it.
    advertised: AtomicBool,
    /// The same for the application with the Matter service.
    application: AtomicBool,
    /// Whether the node is advertised at the interval of the beginning.
    eager: AtomicBool,
}

impl State {
    /// How often the node is advertised right now.
    fn interval(&self) -> Interval {
        if self.eager.load(Ordering::SeqCst) {
            EAGER
        } else {
            STEADY
        }
    }

    fn event(&self, event: CentralEvent) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.events.push(Ok(event));
    }

    /// Ends everything with `error`: the node is told once it has read what came before.
    fn lose(&self, error: RadioError) {
        let mut lost = lock(&self.lost);
        if lost.is_none() {
            *lost = Some(error.clone());
            drop(lost);
            self.events.push(Err(error));
            self.events.end();
        }
    }

    /// Forgets the subscription that uses `socket`, if it is still the one, and says so.
    fn unsubscribed(&self, socket: &Arc<Async<UnixDatagram>>) {
        let ended = {
            let mut subscription = lock(&self.subscription);
            if subscription
                .as_ref()
                .is_some_and(|known| Arc::ptr_eq(&known.socket, socket))
            {
                subscription.take()
            } else {
                None
            }
        };
        if let Some(mut ended) = ended {
            // Called by the reader itself: it runs to its end, which is now.
            if let Some(reader) = ended.reader.take() {
                reader.detach();
            }
            self.event(CentralEvent::Unsubscribed {
                central: core::mem::take(&mut ended.central),
            });
            self.commands.push(Command::Unsubscribed);
        }
    }
}

fn failed(text: &str) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(String::from(text))
}

/// The commissioner a call of `BlueZ` is about, and the size of a packet on its link.
fn caller(options: &HashMap<String, OwnedVariant>) -> zbus::fdo::Result<(String, Option<u16>)> {
    let device = options
        .get("device")
        .and_then(|device| ObjectPath::try_from(&**device).ok())
        .ok_or_else(|| zbus::fdo::Error::InvalidArgs(String::from("no device")))?;
    let mtu = options
        .get("mtu")
        .and_then(|mtu| u16::try_from(&**mtu).ok());
    Ok((device.as_str().to_owned(), mtu))
}

/// The Matter service.
struct Service;

#[interface(name = "org.bluez.GattService1", crate = "rs_matter::utils::zbus")]
impl Service {
    #[zbus(property, name = "UUID")]
    #[allow(clippy::unused_self)]
    fn uuid(&self) -> String {
        String::from(MATTER_SERVICE_UUID)
    }

    #[zbus(property)]
    #[allow(clippy::unused_self)]
    fn primary(&self) -> bool {
        true
    }
}

/// C1, which the commissioner writes to.
struct Written {
    service: OwnedObjectPath,
    state: Arc<State>,
}

#[interface(
    name = "org.bluez.GattCharacteristic1",
    crate = "rs_matter::utils::zbus"
)]
impl Written {
    #[zbus(property, name = "UUID")]
    #[allow(clippy::unused_self)]
    fn uuid(&self) -> String {
        String::from(C1_UUID)
    }

    #[zbus(property)]
    #[allow(clippy::unused_self)]
    fn flags(&self) -> Vec<String> {
        vec![String::from("write")]
    }

    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        self.service.clone()
    }

    #[allow(clippy::needless_pass_by_value)]
    fn write_value(
        &self,
        value: Vec<u8>,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let (central, mtu) = caller(&options)?;
        if self.state.waiting.load(Ordering::SeqCst) >= EVENT_LIMIT {
            return Err(failed("too many writes are waiting"));
        }
        self.state.event(CentralEvent::Written {
            central,
            mtu,
            data: value,
        });
        Ok(())
    }
}

/// C2, which the node indicates on.
struct Indicated {
    service: OwnedObjectPath,
    state: Arc<State>,
}

#[interface(
    name = "org.bluez.GattCharacteristic1",
    crate = "rs_matter::utils::zbus"
)]
impl Indicated {
    #[zbus(property, name = "UUID")]
    #[allow(clippy::unused_self)]
    fn uuid(&self) -> String {
        String::from(C2_UUID)
    }

    #[zbus(property)]
    #[allow(clippy::unused_self)]
    fn flags(&self) -> Vec<String> {
        vec![String::from("indicate")]
    }

    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        self.service.clone()
    }

    /// `BlueZ` asks for the socket only where it sees this property.
    #[zbus(property)]
    fn notify_acquired(&self) -> bool {
        lock(&self.state.subscription).is_some()
    }

    #[allow(clippy::needless_pass_by_value)]
    fn acquire_notify(
        &self,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<(OwnedFd, u16)> {
        let (central, mtu) = caller(&options)?;
        let mut subscription = lock(&self.state.subscription);
        if subscription.is_some() {
            return Err(failed("another commissioner is subscribed"));
        }
        let (ours, theirs) = Socket::pair(Domain::UNIX, Type::SEQPACKET, None)
            .map_err(|error| failed(&format!("no socket pair: {error}")))?;
        let ours = Async::new(UnixDatagram::from(StdOwnedFd::from(ours)))
            .map_err(|error| failed(&format!("no socket: {error}")))?;
        let socket = Arc::new(ours);
        let reader = spawn("matter-rs-ble-subscription", {
            let socket = socket.clone();
            let state = self.state.clone();
            async move {
                let mut buffer = [0_u8; CONFIRMATION_BUFFER];
                // The end of the other side, or an error, is the end of the subscription.
                while matches!(socket.recv(&mut buffer).await, Ok(read) if read > 0) {}
                state.unsubscribed(&socket);
            }
        })
        .ok_or_else(|| failed("no task"))?;
        *subscription = Some(Subscription {
            central: central.clone(),
            socket,
            reader: Some(reader),
        });
        drop(subscription);
        self.state.event(CentralEvent::Subscribed { central, mtu });
        self.state.commands.push(Command::Subscribed);
        // The size `BlueZ` named is the one of the link; a commissioner it names none for
        // gets the smallest one of Bluetooth LE.
        Ok((OwnedFd::from(StdOwnedFd::from(theirs)), mtu.unwrap_or(23)))
    }

    /// What a `BlueZ` before 5.80 calls when the commissioner confirmed an indication;
    /// later ones write a byte to the socket. The transport protocol has acknowledgements
    /// of its own, so neither is waited for.
    #[allow(clippy::unused_self)]
    fn confirm(&self) {}
}

/// What the node advertises.
struct Advertised {
    data: Vec<u8>,
    state: Arc<State>,
}

#[interface(name = "org.bluez.LEAdvertisement1", crate = "rs_matter::utils::zbus")]
impl Advertised {
    #[zbus(property, name = "Type")]
    #[allow(clippy::unused_self)]
    fn kind(&self) -> String {
        String::from("peripheral")
    }

    #[zbus(property, name = "ServiceUUIDs")]
    #[allow(clippy::unused_self)]
    fn service_uuids(&self) -> Vec<String> {
        vec![String::from(MATTER_SERVICE_UUID)]
    }

    #[zbus(property)]
    fn service_data(&self) -> HashMap<String, OwnedVariant> {
        OwnedVariant::try_from(Variant::from(self.data.clone()))
            .map(|data| HashMap::from([(String::from(MATTER_SERVICE_UUID), data)]))
            .unwrap_or_default()
    }

    #[zbus(property)]
    #[allow(clippy::unused_self)]
    fn discoverable(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn min_interval(&self) -> u32 {
        self.state.interval().0
    }

    #[zbus(property)]
    fn max_interval(&self) -> u32 {
        self.state.interval().1
    }

    /// `BlueZ` took the advertisement back: the adapter was switched off or removed.
    fn release(&self) {
        self.state.advertised.store(false, Ordering::SeqCst);
        self.state.commands.push(Command::Released);
    }
}

/// The paths of the objects of one node on the air.
struct Paths {
    application: OwnedObjectPath,
    service: OwnedObjectPath,
    written: OwnedObjectPath,
    indicated: OwnedObjectPath,
    advertisement: OwnedObjectPath,
}

impl Paths {
    fn new() -> Result<Self, RadioError> {
        let number = BEACONS.fetch_add(1, Ordering::SeqCst);
        let root = format!("/matter_rs/node{}_{number}", std::process::id());
        let path = |text: String| {
            OwnedObjectPath::try_from(text).map_err(|error| RadioError::Failed(error.to_string()))
        };
        Ok(Self {
            application: path(root.clone())?,
            service: path(format!("{root}/service"))?,
            written: path(format!("{root}/service/c1"))?,
            indicated: path(format!("{root}/service/c2"))?,
            advertisement: path(format!("{root}_advertisement"))?,
        })
    }
}

/// What `BlueZ` answered when it refused to register something, as the seam names it.
fn refusal(error: &zbus::Error) -> RadioError {
    let text = error.to_string();
    if text.contains("NotPermitted")
        || text.contains("Maximum advertisements")
        || text.contains("InProgress")
    {
        // The adapter advertises as much as it can already, or is busy otherwise.
        RadioError::Unavailable(BluetoothFault::AdapterBusy)
    } else if text.contains("NotReady") {
        RadioError::Unavailable(BluetoothFault::AdapterOff)
    } else if text.contains("NotSupported") {
        RadioError::Unavailable(BluetoothFault::NotSupported)
    } else {
        match bus_error(error) {
            // The adapter went away between the look at it and the call.
            RadioError::Disconnected => RadioError::Unavailable(BluetoothFault::NoAdapter),
            other => other,
        }
    }
}

/// The node on the air through `BlueZ`.
struct OnAir {
    connection: Connection,
    adapter: OwnedObjectPath,
    state: Arc<State>,
    /// Takes the node off the air when this is stopped or dropped.
    owner: Owner,
}

async fn advertising_manager(
    connection: &Connection,
    adapter: &OwnedObjectPath,
) -> Result<LEAdvertisingManagerProxy<'static>, RadioError> {
    LEAdvertisingManagerProxy::builder(connection)
        .destination(BLUEZ)
        .path(adapter.clone())
        .build()
        .await
        .map_err(|error| bus_error(&error))
}

/// Makes the call that registers something with `BlueZ`. `registered` says so from before
/// the call on: whoever gives up waiting for the answer, or gets none, cannot know whether
/// `BlueZ` took it, and has to take it back.
async fn registering<E>(
    registered: &AtomicBool,
    call: impl Future<Output = Result<(), E>>,
) -> Result<(), E> {
    registered.store(true, Ordering::SeqCst);
    call.await
}

/// Makes the call that takes back what [`registering`] registered, if anything may be.
/// `registered` says so until the call is over: one that is given up halfway is made again
/// by the next who looks, and `BlueZ` answers a call for what it does not know with an
/// error that harms nothing.
async fn unregistering(registered: &AtomicBool, call: impl Future<Output = ()>) {
    if registered.load(Ordering::SeqCst) {
        call.await;
        registered.store(false, Ordering::SeqCst);
    }
}

/// Owns what a node has on the bus, from the first object on: asked to, or dropped, it
/// stops the task that keeps the advertisement and takes everything down in a task of its
/// own, which runs to its end whoever stops waiting for it.
struct Owner {
    /// What takes everything down; `None` once that began.
    take_down: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    /// Keeps the advertisement and watches the adapter, once the node is on the air.
    keeper: Option<Task<(), Shared>>,
    /// Ended when everything is down.
    done: Arc<Queue<()>>,
}

impl Owner {
    fn new(take_down: impl Future<Output = ()> + Send + 'static) -> Self {
        Self {
            take_down: Mutex::new(Some(Box::pin(take_down))),
            keeper: None,
            done: Arc::new(Queue::default()),
        }
    }

    /// Begins to take everything down, once.
    fn begin(&mut self) {
        let Some(take_down) = lock(&self.take_down).take() else {
            return;
        };
        let keeper = self.keeper.take();
        let done = self.done.clone();
        let task = spawn("matter-rs-ble-take-down", {
            let done = done.clone();
            async move {
                // The keeper makes calls of its own: it is over before anything is taken
                // back, so that nothing is registered behind the take-down.
                if let Some(keeper) = keeper {
                    keeper.cancel().await;
                }
                take_down.await;
                done.end();
            }
        });
        match task {
            Some(task) => task.detach(),
            // Nothing runs it; `BlueZ` forgets the rest when the process leaves the bus.
            None => done.end(),
        }
    }

    /// Takes everything down and returns what waits until it is. The waiting may be given
    /// up; the take-down goes on.
    fn finish(&mut self) -> impl Future<Output = ()> + Send + 'static {
        self.begin();
        let done = self.done.clone();
        async move {
            // Ended and never filled: over once everything is down.
            let _ = done.next().await;
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.begin();
    }
}

async fn register_advertisement(
    connection: &Connection,
    adapter: &OwnedObjectPath,
    paths: &Paths,
    state: &State,
) -> Result<(), RadioError> {
    registering(&state.advertised, async {
        advertising_manager(connection, adapter)
            .await?
            .register_advertisement(&paths.advertisement, HashMap::new())
            .await
            .map_err(|error| refusal(&error))
    })
    .await
}

async fn unregister_advertisement(
    connection: &Connection,
    adapter: &OwnedObjectPath,
    paths: &Paths,
    state: &State,
) {
    unregistering(&state.advertised, async {
        let result = match advertising_manager(connection, adapter).await {
            Ok(manager) => manager
                .unregister_advertisement(&paths.advertisement)
                .await
                .map_err(|error| bus_error(&error)),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            log::debug!("the advertisement was not taken back: {error}");
        }
    })
    .await;
}

/// Has the node advertised at the interval for the long run. The advertisement stays
/// registered: `BlueZ` hears that the properties changed and refreshes it. One that does not
/// is no loss, the node is advertised all the same.
async fn calm_down(connection: &Connection, paths: &Paths, state: &State) {
    state.eager.store(false, Ordering::SeqCst);
    let told = async {
        let object = connection
            .object_server()
            .interface::<_, Advertised>(&paths.advertisement)
            .await?;
        let advertised = object.get().await;
        // The greater one first: `BlueZ` takes one after the other, and the least must not
        // be above the most in between.
        advertised
            .max_interval_changed(object.signal_emitter())
            .await?;
        advertised
            .min_interval_changed(object.signal_emitter())
            .await
    }
    .await;
    if let Err(error) = told {
        log::debug!("the advertising interval stays as it is: {error}");
    }
}

/// The process that is `BlueZ` on the bus right now.
async fn bluez_owner(connection: &Connection) -> Result<String, RadioError> {
    let bus = DBusProxy::new(connection)
        .await
        .map_err(|error| bus_error(&error))?;
    let name = BusName::try_from(BLUEZ).map_err(|error| RadioError::Failed(error.to_string()))?;
    bus.get_name_owner(name)
        .await
        .map(|owner| owner.to_string())
        .map_err(|error| bus_error(&zbus::Error::from(error)))
}

/// Whether the adapter is there and switched on, and can serve and advertise.
async fn check_adapter(
    connection: &Connection,
    adapter: &OwnedObjectPath,
) -> Result<(), RadioError> {
    let objects = managed_objects(connection).await?;
    let interfaces = objects
        .get(adapter)
        .filter(|interfaces| interfaces.keys().any(|name| name.as_str() == ADAPTER))
        .ok_or(RadioError::Unavailable(BluetoothFault::NoAdapter))?;
    for needed in [GATT_MANAGER, ADVERTISING_MANAGER] {
        if !interfaces.keys().any(|name| name.as_str() == needed) {
            // An adapter that is switched off or cannot be a peripheral shows neither.
            let powered = powered(connection, adapter).await?;
            return Err(RadioError::Unavailable(if powered {
                BluetoothFault::NotSupported
            } else {
                BluetoothFault::AdapterOff
            }));
        }
    }
    if powered(connection, adapter).await? {
        Ok(())
    } else {
        Err(RadioError::Unavailable(BluetoothFault::AdapterOff))
    }
}

async fn powered(connection: &Connection, adapter: &OwnedObjectPath) -> Result<bool, RadioError> {
    let proxy = AdapterProxy::builder(connection)
        .destination(BLUEZ)
        .path(adapter.clone())
        .build()
        .await
        .map_err(|error| bus_error(&error))?;
    proxy
        .powered()
        .await
        .map_err(|error| match bus_error(&error) {
            RadioError::Disconnected => RadioError::Unavailable(BluetoothFault::NoAdapter),
            other => other,
        })
}

/// Keeps the advertisement as the commissioners come and go, and watches the adapter. The
/// node was put on the air just now, and is advertised eagerly for `eager_time` from each
/// time it is.
async fn keep(
    connection: Connection,
    adapter: OwnedObjectPath,
    paths: Arc<Paths>,
    state: Arc<State>,
    owner: String,
    eager_time: Duration,
) {
    let mut eager_until = Instant::now() + eager_time;
    enum Woken {
        Told(Option<Command>),
        Time,
    }
    loop {
        let told = async { Woken::Told(state.commands.next().await) };
        let time = async {
            Timer::after(WATCH_INTERVAL).await;
            Woken::Time
        };
        let result = match futures_lite::future::or(told, time).await {
            Woken::Told(None) => return,
            Woken::Told(Some(Command::Subscribed)) => {
                unregister_advertisement(&connection, &adapter, &paths, &state).await;
                Ok(())
            }
            Woken::Told(Some(Command::Unsubscribed)) => {
                if state.advertised.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    state.eager.store(true, Ordering::SeqCst);
                    eager_until = Instant::now() + eager_time;
                    register_advertisement(&connection, &adapter, &paths, &state).await
                }
            }
            Woken::Told(Some(Command::Released)) => {
                // Said by `BlueZ` when the adapter can advertise no longer; the look at
                // the adapter says why, and when it finds nothing, that is what is said.
                check_adapter(&connection, &adapter).await.and_then(|()| {
                    Err(RadioError::Failed(String::from(
                        "the Bluetooth service took the advertisement back",
                    )))
                })
            }
            Woken::Time => match bluez_owner(&connection).await {
                Ok(now) if now == owner => check_adapter(&connection, &adapter).await,
                // Another process: what was registered with the old one is gone.
                Ok(_) => Err(RadioError::Unavailable(BluetoothFault::ServiceUnreachable)),
                Err(error) => Err(error),
            },
        };
        if let Err(error) = result {
            state.lose(error);
            return;
        }
        if Instant::now() >= eager_until
            && state.eager.load(Ordering::SeqCst)
            && state.advertised.load(Ordering::SeqCst)
        {
            calm_down(&connection, &paths, &state).await;
        }
    }
}

/// Takes everything of the node off the bus again, however far putting it there got. Nothing
/// of it fails: what `BlueZ` no longer knows, or never knew, is gone already.
async fn take_down(
    connection: Connection,
    adapter: OwnedObjectPath,
    paths: Arc<Paths>,
    state: Arc<State>,
) {
    unregister_advertisement(&connection, &adapter, &paths, &state).await;
    unregistering(&state.application, async {
        let result = match GattManagerProxy::builder(&connection)
            .destination(BLUEZ)
            .path(adapter.clone())
            .build()
            .await
        {
            Ok(manager) => manager.unregister_application(&paths.application).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            log::debug!("the Matter service was not taken back: {error}");
        }
    })
    .await;
    // The subscription goes with its socket: `BlueZ` sees the end of it.
    drop(lock(&state.subscription).take());
    let server = connection.object_server();
    let _ = server.remove::<Advertised, _>(&paths.advertisement).await;
    let _ = server.remove::<Indicated, _>(&paths.indicated).await;
    let _ = server.remove::<Written, _>(&paths.written).await;
    let _ = server.remove::<Service, _>(&paths.service).await;
    let _ = server.remove::<ObjectManager, _>(&paths.application).await;
}

impl BluezRadio {
    async fn put_on_air(&self, announced: Advertisement) -> Result<OnAir, RadioError> {
        let connection = self.connection().await?;
        let adapter = self.adapter_path(&connection).await?;
        check_adapter(&connection, &adapter).await?;
        let owner_of_bluez = bluez_owner(&connection).await?;
        let paths = Arc::new(Paths::new()?);
        let state = Arc::new(State {
            events: Queue::default(),
            waiting: AtomicUsize::new(0),
            lost: Mutex::new(None),
            subscription: Mutex::new(None),
            commands: Queue::default(),
            advertised: AtomicBool::new(false),
            application: AtomicBool::new(false),
            eager: AtomicBool::new(true),
        });
        // From here on something may be on the bus: whoever drops this future, at whichever
        // call, leaves the take-down to the owner.
        let mut owner = Owner::new(take_down(
            connection.clone(),
            adapter.clone(),
            paths.clone(),
            state.clone(),
        ));
        let result = async {
            let server = connection.object_server();
            let serve = |error: zbus::Error| bus_error(&error);
            server
                .at(&paths.application, ObjectManager)
                .await
                .map_err(serve)?;
            server.at(&paths.service, Service).await.map_err(serve)?;
            server
                .at(
                    &paths.written,
                    Written {
                        service: paths.service.clone(),
                        state: state.clone(),
                    },
                )
                .await
                .map_err(serve)?;
            server
                .at(
                    &paths.indicated,
                    Indicated {
                        service: paths.service.clone(),
                        state: state.clone(),
                    },
                )
                .await
                .map_err(serve)?;
            server
                .at(
                    &paths.advertisement,
                    Advertised {
                        data: announced.service_data(),
                        state: state.clone(),
                    },
                )
                .await
                .map_err(serve)?;
            registering(&state.application, async {
                GattManagerProxy::builder(&connection)
                    .destination(BLUEZ)
                    .path(adapter.clone())
                    .build()
                    .await
                    .map_err(serve)?
                    .register_application(&paths.application, HashMap::new())
                    .await
                    .map_err(|error| refusal(&error))
            })
            .await?;
            register_advertisement(&connection, &adapter, &paths, &state).await
        }
        .await;
        if let Err(error) = result {
            owner.finish().await;
            return Err(error);
        }
        let Some(keeper) = spawn(
            "matter-rs-ble-advertisement",
            keep(
                connection.clone(),
                adapter.clone(),
                paths,
                state.clone(),
                owner_of_bluez,
                self.eager_time,
            ),
        ) else {
            owner.finish().await;
            return Err(RadioError::Failed(String::from(
                "no task for the advertisement",
            )));
        };
        owner.keeper = Some(keeper);
        Ok(OnAir {
            connection,
            adapter,
            state,
            owner,
        })
    }
}

impl Beacon for BluezRadio {
    fn advertise(&self, announced: Advertisement) -> RadioFuture<'_, Box<dyn Announced>> {
        Box::pin(async move {
            let on_air = self.put_on_air(announced).await?;
            Ok(Box::new(on_air) as Box<dyn Announced>)
        })
    }
}

impl OnAir {
    /// The commissioner `central` as `BlueZ` knows it.
    fn device(
        &self,
        central: &str,
    ) -> impl Future<Output = Result<DeviceProxy<'static>, RadioError>> + Send + use<> {
        // Only a device of the adapter the node is on: the name came from `BlueZ`.
        let path = OwnedObjectPath::try_from(central)
            .ok()
            .filter(|path| path.as_str().starts_with(self.adapter.as_str()));
        let connection = self.connection.clone();
        async move {
            DeviceProxy::builder(&connection)
                .destination(BLUEZ)
                .path(path.ok_or(RadioError::Disconnected)?)
                .build()
                .await
                .map_err(|error| bus_error(&error))
        }
    }
}

impl Announced for OnAir {
    fn next(&self) -> RadioFuture<'_, CentralEvent> {
        Box::pin(async {
            match self.state.events.next().await {
                Some(Ok(event)) => {
                    self.state.waiting.fetch_sub(1, Ordering::SeqCst);
                    Ok(event)
                }
                Some(Err(error)) => Err(error),
                None => Err(lock(&self.state.lost)
                    .clone()
                    .unwrap_or(RadioError::RadioLost)),
            }
        })
    }

    fn indicate(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            let socket = lock(&self.state.subscription)
                .as_ref()
                .map(|subscription| subscription.socket.clone())
                .ok_or(RadioError::Disconnected)?;
            // One packet is one indication. A commissioner that takes none makes this
            // wait; it is let go of then, and the socket ends with it.
            match socket.send(&data).await {
                Ok(_) => Ok(()),
                Err(error) => {
                    log::debug!("an indication was not taken: {error}");
                    Err(RadioError::Disconnected)
                }
            }
        })
    }

    fn release(&self, central: &str) -> RadioFuture<'_, ()> {
        let central = central.to_owned();
        Box::pin(async move {
            let device = self.device(&central).await?;
            let ended = device.disconnect().await.map_err(|error| bus_error(&error));
            // The subscription of that commissioner ends here, whatever the Bluetooth
            // service does with its end of the socket: one that keeps it open (a
            // commissioner that went away without unsubscribing, a service that does not
            // close on a disconnect) would leave the node off the air and deaf to the next
            // commissioner. The reader hears the end and says that it is over.
            let socket = lock(&self.state.subscription)
                .as_ref()
                .filter(|subscription| subscription.central == central)
                .map(|subscription| subscription.socket.clone());
            if let Some(socket) = socket
                && let Err(error) = socket.get_ref().shutdown(std::net::Shutdown::Both)
            {
                log::debug!("the subscription was not ended: {error}");
                self.state.unsubscribed(&socket);
            }
            ended
        })
    }

    /// `BlueZ` lists the services of a device that connects to this machine only where it
    /// has read them, and reads the battery level of each that has the service.
    fn read_battery_of(&self, central: &str) -> RadioFuture<'_, bool> {
        let device = self.device(central);
        Box::pin(async move {
            let services = device
                .await?
                .uuids()
                .await
                .map_err(|error| bus_error(&error))?;
            Ok(services
                .iter()
                .any(|uuid| uuid.eq_ignore_ascii_case(BATTERY_SERVICE_UUID)))
        })
    }

    fn stop(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        // Begun here and not when the future is first polled, and finished whether or not
        // the future is: the node may end before the answer of `BlueZ` is in.
        let down = self.owner.finish();
        Box::pin(async move {
            down.await;
            drop(self);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, poll_fn};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::Poll;
    use std::time::{Duration, Instant};

    use async_io::Timer;

    use super::{Owner, registering, unregistering};
    use crate::ble::bluez::spawn;
    use crate::node::block_on;

    const WAIT: Duration = Duration::from_secs(20);

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < end, "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Polls `future` once and drops it: someone who asks and does not wait.
    fn begin_and_give_up<T>(future: impl Future<Output = T>) {
        let mut future = std::pin::pin!(future);
        let polled = block_on(poll_fn(|cx| {
            Poll::Ready(future.as_mut().poll(cx).is_ready())
        }));
        assert!(!polled, "it was over at once");
    }

    /// A take-down that takes its time and counts how often it ran to its end.
    fn slow(done: &Arc<AtomicUsize>) -> impl Future<Output = ()> + Send + 'static {
        let done = Arc::clone(done);
        async move {
            Timer::after(Duration::from_millis(100)).await;
            done.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Whoever puts the node on the air and gives up halfway drops the owner and nothing
    /// else: what was registered by then is taken down all the same.
    #[test]
    fn an_owner_that_is_dropped_takes_everything_down() {
        let done = Arc::new(AtomicUsize::new(0));
        drop(Owner::new(slow(&done)));
        wait_until("the take-down ran", || done.load(Ordering::SeqCst) == 1);
    }

    /// Stopping is waited for, and happens once however often it is asked for.
    #[test]
    fn an_owner_that_is_finished_is_down_when_the_wait_is_over() {
        let done = Arc::new(AtomicUsize::new(0));
        let mut owner = Owner::new(slow(&done));
        block_on(owner.finish());
        assert_eq!(done.load(Ordering::SeqCst), 1);
        block_on(owner.finish());
        drop(owner);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(done.load(Ordering::SeqCst), 1);
    }

    /// A node that ends while its advertisement is taken back drops the wait: the take-down
    /// goes on to its end, once.
    #[test]
    fn a_take_down_nobody_waits_for_runs_to_its_end() {
        let done = Arc::new(AtomicUsize::new(0));
        let mut owner = Owner::new(slow(&done));
        begin_and_give_up(owner.finish());
        assert_eq!(done.load(Ordering::SeqCst), 0, "nothing was given up");
        drop(owner);
        wait_until("the take-down ran", || done.load(Ordering::SeqCst) == 1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(done.load(Ordering::SeqCst), 1);
    }

    /// The task that keeps the advertisement registers it again and again: it is over, with
    /// everything it holds, before anything is taken down.
    #[test]
    fn the_keeper_is_over_before_anything_is_taken_down() {
        let held = Arc::new(());
        let keeper = spawn("a keeper of a test", {
            let held = Arc::clone(&held);
            async move {
                let _held = held;
                pending::<()>().await;
            }
        })
        .expect("a task");
        wait_until("the keeper runs", || Arc::strong_count(&held) == 2);
        let kept = Arc::new(AtomicUsize::new(usize::MAX));
        let mut owner = Owner::new({
            let (held, kept) = (Arc::clone(&held), Arc::clone(&kept));
            async move {
                // This future's own share and the test's: none of the keeper.
                kept.store(Arc::strong_count(&held), Ordering::SeqCst);
            }
        });
        owner.keeper = Some(keeper);
        block_on(owner.finish());
        assert_eq!(kept.load(Ordering::SeqCst), 2);
    }

    /// A registration counts from before the call: one that is given up before the answer
    /// may have reached the Bluetooth service, and is taken back.
    #[test]
    fn a_registration_that_is_given_up_counts_as_made() {
        let registered = AtomicBool::new(false);
        begin_and_give_up(registering(&registered, pending::<Result<(), ()>>()));
        assert!(registered.load(Ordering::SeqCst));

        let taken_back = AtomicUsize::new(0);
        block_on(unregistering(&registered, async {
            taken_back.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(taken_back.load(Ordering::SeqCst), 1);
        assert!(!registered.load(Ordering::SeqCst));
    }

    /// Taking a registration back counts only once the call is over: one that is given up
    /// halfway is made again, and one for nothing is not made at all.
    #[test]
    fn a_registration_is_taken_back_until_that_was_seen_through() {
        let registered = AtomicBool::new(false);
        block_on(registering(&registered, async { Ok::<(), ()>(()) })).unwrap();
        begin_and_give_up(unregistering(&registered, pending::<()>()));
        assert!(registered.load(Ordering::SeqCst), "forgotten halfway");

        let taken_back = AtomicUsize::new(0);
        let call = || async {
            taken_back.fetch_add(1, Ordering::SeqCst);
        };
        block_on(unregistering(&registered, call()));
        block_on(unregistering(&registered, call()));
        assert_eq!(taken_back.load(Ordering::SeqCst), 1);
    }
}
