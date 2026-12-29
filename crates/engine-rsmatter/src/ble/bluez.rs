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
//! so a connect is tried again.
//!
//! **A weak link** drops in the first seconds, or `BlueZ` fails the connect because it hears
//! no advertisement within the few seconds it listens for one. After a drop `BlueZ` connects
//! nothing again by itself: the device says `Connected` = false, its characteristics are
//! gone, and `ServicesResolved` never becomes true. So the state of the connection is watched
//! until the services are known, and the device is connected to again as long as there is time.
//!
//! The process needs the right to talk to `org.bluez` on the system bus, which the D-Bus
//! policy of a distribution gives to root and usually to the group `bluetooth`. Nothing here
//! needs more than that.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use matter_rs_engine::BluetoothFault;
use rs_matter::utils::zbus::fdo::{ManagedObjects, ObjectManagerProxy};
use rs_matter::utils::zbus::{self, Connection, OwnedObjectPath};
use zruntime::{Shared, SharedRuntime, Task};

use super::RadioError;

#[cfg(feature = "ble")]
mod central;
#[cfg(feature = "ble-advertise")]
mod peripheral;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
#[cfg(feature = "ble")]
const DEVICE: &str = "org.bluez.Device1";
#[cfg(feature = "ble")]
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";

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
#[cfg(feature = "ble")]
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
    /// How long a device is connected to until a connection holds.
    #[cfg(feature = "ble")]
    connect_time: Duration,
    /// How long the node is advertised at the short interval.
    #[cfg(feature = "ble-advertise")]
    eager_time: Duration,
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
            #[cfg(feature = "ble")]
            connect_time: central::CONNECT_TIME,
            #[cfg(feature = "ble-advertise")]
            eager_time: peripheral::EAGER_TIME,
        }
    }

    /// Tries for `time` to connect to a device. For tests, where a device that never holds
    /// should not take a minute.
    #[cfg(all(test, feature = "ble"))]
    fn with_connect_time(mut self, time: Duration) -> Self {
        self.connect_time = time;
        self
    }

    /// Advertises at the short interval for `time`. For tests that see it end.
    #[cfg(all(test, feature = "ble-advertise"))]
    fn with_eager_time(mut self, time: Duration) -> Self {
        self.eager_time = time;
        self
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
#[cfg(all(test, feature = "ble"))]
mod bus_tests;

#[cfg(test)]
mod tests {
    use matter_rs_engine::BluetoothFault;
    use rs_matter::utils::zbus;

    use super::{Queue, bus_error};
    use crate::ble::RadioError;
    use crate::node::block_on;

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
}
