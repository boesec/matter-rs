//! A beacon without a radio: what the node advertises through in the tests of this crate.
//!
//! [`FakeBeacon`] implements the seam the engine has for every radio in the peripheral role.
//! It holds what the node put on the air, in memory, and a test looks at it, takes the
//! adapter away and gives it back, and plays a commissioner ([`FakeCentral`]) that writes to
//! C1, subscribes to C2 and reads the indications. Nothing of the protocol is simulated:
//! what a central writes is what a Matter node on the other side made.
//!
//! With the controller's Bluetooth in the build, the radio of the controller tests sees a
//! beacon that was put into its world (`Air::hear`) as one more device in range, so a
//! controller of this crate commissions a node of this crate over it.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use matter_rs_engine::BluetoothFault;

use crate::ble::{Advertisement, Announced, Beacon, CentralEvent, RadioError, RadioFuture};

/// The size of an attribute protocol packet on a link of the fake.
pub(crate) const MTU: u16 = 247;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Things on their way to whoever waits for them.
struct Mailbox<T> {
    state: Mutex<(VecDeque<T>, Vec<Waker>)>,
}

impl<T> Default for Mailbox<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new((VecDeque::new(), Vec::new())),
        }
    }
}

impl<T> Mailbox<T> {
    fn push(&self, value: T) {
        let wakers = {
            let mut state = lock(&self.state);
            state.0.push_back(value);
            std::mem::take(&mut state.1)
        };
        wakers.into_iter().for_each(Waker::wake);
    }

    fn wake(&self) {
        let wakers = std::mem::take(&mut lock(&self.state).1);
        wakers.into_iter().for_each(Waker::wake);
    }

    fn clear(&self) {
        lock(&self.state).0.clear();
    }

    fn len(&self) -> usize {
        lock(&self.state).0.len()
    }

    /// The next one, or what `ended` says once nothing is left. Nothing is lost when the
    /// future is dropped.
    async fn next<E>(&self, ended: impl Fn() -> Option<E>) -> Result<T, E> {
        poll_fn(|cx| {
            let mut state = lock(&self.state);
            if let Some(value) = state.0.pop_front() {
                return Poll::Ready(Ok(value));
            }
            if let Some(end) = ended() {
                return Poll::Ready(Err(end));
            }
            state.1.push(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// What a node has on the air.
struct Spot {
    /// The name the radio of a controller connects to it by.
    #[cfg_attr(not(feature = "ble-transport"), allow(dead_code))]
    name: String,
    advertisement: Advertisement,
    events: Mailbox<CentralEvent>,
    indicated: Mailbox<Vec<u8>>,
    /// The commissioner that is subscribed.
    subscribed: Mutex<Option<String>>,
    /// The commissioners the node let go of.
    released: Mutex<Vec<String>>,
    /// Why the radio under it is gone, once it is.
    lost: Mutex<Option<RadioError>>,
    /// The words of commissioners that are gone, while the radio is slow to pass them on.
    held: Mutex<Option<Vec<CentralEvent>>>,
}

impl Spot {
    fn unsubscribe(&self, central: &str) {
        let was = {
            let mut subscribed = lock(&self.subscribed);
            if subscribed.as_deref() == Some(central) {
                subscribed.take()
            } else {
                None
            }
        };
        if was.is_some() {
            self.indicated.clear();
            self.indicated.wake();
            let goodbye = CentralEvent::Unsubscribed {
                central: central.to_owned(),
            };
            match lock(&self.held).as_mut() {
                Some(held) => held.push(goodbye),
                None => self.events.push(goodbye),
            }
        }
    }

    fn cut(&self) {
        let central = lock(&self.subscribed).clone();
        if let Some(central) = central {
            self.unsubscribe(&central);
        }
    }

    fn lose(&self, error: RadioError) {
        *lock(&self.lost) = Some(error);
        lock(&self.subscribed).take();
        self.events.wake();
        self.indicated.wake();
    }
}

/// Says whether the link of a commissioner breaks off instead of carrying this packet.
type Breaks = Box<dyn FnMut(&[u8]) -> bool + Send>;

struct Sky {
    /// Asked before every packet a commissioner writes, until it says that the link breaks.
    breaks: Arc<Mutex<Option<Breaks>>>,
    /// Why the adapter cannot be used, when it cannot.
    fault: Mutex<Option<BluetoothFault>>,
    spot: Mutex<Option<Arc<Spot>>>,
    /// Whether the system reads the battery level of whoever connects.
    reads_battery: AtomicBool,
    /// How many times the node asked to be put on the air.
    asked: AtomicUsize,
    spots: AtomicU32,
    /// Whether the node took something back by dropping it instead of stopping it.
    dropped: AtomicBool,
}

impl Sky {
    fn take_down(&self, spot: &Arc<Spot>) {
        let mut current = lock(&self.spot);
        if current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, spot))
        {
            current.take();
        }
        drop(current);
        spot.lose(RadioError::Disconnected);
    }
}

/// The beacon of a test.
pub(crate) struct FakeBeacon {
    sky: Arc<Sky>,
}

impl FakeBeacon {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            sky: Arc::new(Sky {
                breaks: Arc::new(Mutex::new(None)),
                fault: Mutex::new(None),
                spot: Mutex::new(None),
                reads_battery: AtomicBool::new(false),
                asked: AtomicUsize::new(0),
                spots: AtomicU32::new(0),
                dropped: AtomicBool::new(false),
            }),
        })
    }

    fn spot(&self) -> Option<Arc<Spot>> {
        lock(&self.sky.spot).clone()
    }

    /// What a scanner in range sees of the node right now: nothing while a commissioner
    /// is subscribed.
    pub(crate) fn advertised(&self) -> Option<Advertisement> {
        self.spot()
            .filter(|spot| lock(&spot.subscribed).is_none())
            .map(|spot| spot.advertisement)
    }

    /// The name of what is on the air, to connect to it.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn peripheral(&self) -> Option<String> {
        self.spot().map(|spot| spot.name.clone())
    }

    /// Whether the node serves its Matter service, advertised or not.
    pub(crate) fn serves(&self) -> bool {
        self.spot().is_some()
    }

    /// The adapter cannot be used any more, because of `fault`: what is on the air is gone.
    pub(crate) fn fail(&self, fault: BluetoothFault) {
        *lock(&self.sky.fault) = Some(fault);
        if let Some(spot) = lock(&self.sky.spot).take() {
            spot.lose(RadioError::Unavailable(fault));
        }
    }

    /// The adapter is pulled.
    pub(crate) fn unplug(&self) {
        self.fail(BluetoothFault::NoAdapter);
    }

    /// The adapter is back.
    pub(crate) fn plug(&self) {
        *lock(&self.sky.fault) = None;
    }

    /// Whether the node ever took itself off the air by dropping what it had there
    /// instead of stopping it.
    pub(crate) fn dropped(&self) -> bool {
        self.sky.dropped.load(Ordering::SeqCst)
    }

    /// From now on the system reads the battery level of whoever connects, or no longer.
    pub(crate) fn read_batteries(&self, reads: bool) {
        self.sky.reads_battery.store(reads, Ordering::SeqCst);
    }

    /// How many times the node asked to be put on the air.
    pub(crate) fn asked(&self) -> usize {
        self.sky.asked.load(Ordering::SeqCst)
    }

    /// From now on the radio is slow: that a commissioner is gone is told to the node only
    /// with [`FakeBeacon::pass_goodbyes`], as a radio does that reports it after the
    /// connection ended.
    pub(crate) fn hold_goodbyes(&self) {
        if let Some(spot) = self.spot() {
            lock(&spot.held).get_or_insert_with(Vec::new);
        }
    }

    /// Tells the node what was held back, and nothing is held back any more.
    pub(crate) fn pass_goodbyes(&self) {
        if let Some(spot) = self.spot() {
            for goodbye in lock(&spot.held).take().unwrap_or_default() {
                spot.events.push(goodbye);
            }
        }
    }

    /// Breaks the link of the commissioner that is connected, as when it goes out of range:
    /// neither side says anything, and the radio stays usable.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn cut(&self) {
        if let Some(spot) = self.spot() {
            spot.cut();
        }
    }

    /// Breaks the link of a commissioner instead of passing a packet of it on, the first time
    /// `now` says so. It is asked about every packet.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn cut_when(&self, now: impl FnMut(&[u8]) -> bool + Send + 'static) {
        *lock(&self.sky.breaks) = Some(Box::new(now));
    }

    /// Whether the link that was to break with [`FakeBeacon::cut_when`] is broken.
    #[cfg(feature = "ble-transport")]
    pub(crate) fn is_cut(&self) -> bool {
        lock(&self.sky.breaks).is_none()
    }

    /// How many events of commissioners the node has not read yet.
    pub(crate) fn unread(&self) -> usize {
        self.spot().map_or(0, |spot| spot.events.len())
    }

    /// A commissioner in range called `name`; `None` while the node is not on the air.
    pub(crate) fn central(&self, name: &str) -> Option<FakeCentral> {
        self.spot().map(|spot| FakeCentral {
            name: name.to_owned(),
            spot,
            breaks: Arc::clone(&self.sky.breaks),
        })
    }
}

impl Beacon for FakeBeacon {
    fn advertise(&self, announced: Advertisement) -> RadioFuture<'_, Box<dyn Announced>> {
        Box::pin(async move {
            self.sky.asked.fetch_add(1, Ordering::SeqCst);
            if let Some(fault) = *lock(&self.sky.fault) {
                return Err(RadioError::Unavailable(fault));
            }
            let mut current = lock(&self.sky.spot);
            assert!(
                current.is_none(),
                "the node puts itself on the air twice at once"
            );
            let number = self.sky.spots.fetch_add(1, Ordering::SeqCst);
            let spot = Arc::new(Spot {
                name: format!("node-on-air-{number}"),
                advertisement: announced,
                events: Mailbox::default(),
                indicated: Mailbox::default(),
                subscribed: Mutex::new(None),
                released: Mutex::new(Vec::new()),
                lost: Mutex::new(None),
                held: Mutex::new(None),
            });
            *current = Some(Arc::clone(&spot));
            drop(current);
            Ok(Box::new(FakeAnnounced {
                sky: Arc::clone(&self.sky),
                spot,
                stopped: false,
            }) as Box<dyn Announced>)
        })
    }
}

struct FakeAnnounced {
    sky: Arc<Sky>,
    spot: Arc<Spot>,
    stopped: bool,
}

impl Announced for FakeAnnounced {
    fn next(&self) -> RadioFuture<'_, CentralEvent> {
        Box::pin(self.spot.events.next(|| lock(&self.spot.lost).clone()))
    }

    fn indicate(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            if let Some(error) = lock(&self.spot.lost).clone() {
                return Err(error);
            }
            if lock(&self.spot.subscribed).is_none() {
                return Err(RadioError::Disconnected);
            }
            self.spot.indicated.push(data);
            Ok(())
        })
    }

    fn release(&self, central: &str) -> RadioFuture<'_, ()> {
        let central = central.to_owned();
        Box::pin(async move {
            lock(&self.spot.released).push(central.clone());
            self.spot.unsubscribe(&central);
            Ok(())
        })
    }

    fn read_battery_of(&self, _central: &str) -> RadioFuture<'_, bool> {
        Box::pin(async { Ok(self.sky.reads_battery.load(Ordering::SeqCst)) })
    }

    fn stop(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.stopped = true;
            self.sky.take_down(&self.spot);
            Ok(())
        })
    }
}

impl Drop for FakeAnnounced {
    fn drop(&mut self) {
        if !self.stopped {
            self.sky.dropped.store(true, Ordering::SeqCst);
            self.sky.take_down(&self.spot);
        }
    }
}

/// A commissioner in range of the node.
pub(crate) struct FakeCentral {
    name: String,
    spot: Arc<Spot>,
    breaks: Arc<Mutex<Option<Breaks>>>,
}

impl FakeCentral {
    fn gone(&self) -> bool {
        lock(&self.spot.lost).is_some()
    }

    /// Writes `data` to C1.
    pub(crate) fn write(&self, data: Vec<u8>) -> Result<(), RadioError> {
        if self.gone() {
            return Err(RadioError::Disconnected);
        }
        let mut breaks = lock(&self.breaks);
        if breaks.as_mut().is_some_and(|now| now(&data)) {
            self.spot.cut();
            breaks.take();
            return Err(RadioError::Disconnected);
        }
        drop(breaks);
        self.spot.events.push(CentralEvent::Written {
            central: self.name.clone(),
            mtu: Some(MTU),
            data,
        });
        Ok(())
    }

    /// Subscribes to the indications of C2; refused while another one is subscribed.
    pub(crate) fn subscribe(&self) -> Result<(), RadioError> {
        if self.gone() {
            return Err(RadioError::Disconnected);
        }
        let mut subscribed = lock(&self.spot.subscribed);
        if subscribed.as_deref().is_some_and(|name| name != self.name) {
            return Err(RadioError::NotConnected(String::from(
                "another commissioner is subscribed",
            )));
        }
        *subscribed = Some(self.name.clone());
        drop(subscribed);
        self.spot.events.push(CentralEvent::Subscribed {
            central: self.name.clone(),
            mtu: Some(MTU),
        });
        Ok(())
    }

    /// Whether this commissioner is the one subscribed.
    pub(crate) fn is_subscribed(&self) -> bool {
        lock(&self.spot.subscribed).as_deref() == Some(self.name.as_str())
    }

    /// The next indication of C2.
    ///
    /// # Errors
    ///
    /// [`RadioError::Disconnected`] once this commissioner is no longer subscribed.
    pub(crate) async fn indication(&self) -> Result<Vec<u8>, RadioError> {
        self.spot
            .indicated
            .next(|| (!self.is_subscribed()).then_some(RadioError::Disconnected))
            .await
    }

    /// How many indications wait to be read.
    pub(crate) fn waiting(&self) -> usize {
        self.spot.indicated.len()
    }

    /// Whether the node let go of this commissioner.
    pub(crate) fn was_released(&self) -> bool {
        lock(&self.spot.released).contains(&self.name)
    }

    /// Ends the link.
    pub(crate) fn disconnect(&self) {
        self.spot.unsubscribe(&self.name);
    }
}

/// The beacon as the radio of a controller sees it: a device in range.
#[cfg(feature = "ble-transport")]
mod heard {
    use std::sync::Arc;

    use super::{FakeBeacon, FakeCentral, MTU};
    use crate::ble::{RadioFuture, RadioLink, Sighting};

    impl FakeBeacon {
        /// What a scan sees of the node, if it advertises.
        pub(crate) fn sighting(&self) -> Option<Sighting> {
            let advertised = self.advertised()?;
            Some(Sighting {
                peripheral: self.peripheral()?,
                service_data: advertised.service_data(),
            })
        }

        /// Connects to what is on the air under the name `peripheral`.
        pub(crate) fn link(self: &Arc<Self>, peripheral: &str) -> Option<Box<dyn RadioLink>> {
            if self.advertised().is_none() || self.peripheral().as_deref() != Some(peripheral) {
                return None;
            }
            let central = self.central("the-controller-of-the-test")?;
            Some(Box::new(Link(central)))
        }
    }

    struct Link(FakeCentral);

    impl RadioLink for Link {
        fn mtu(&self) -> Option<u16> {
            Some(MTU)
        }

        fn write(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
            Box::pin(async move { self.0.write(data) })
        }

        fn subscribe(&self) -> RadioFuture<'_, ()> {
            Box::pin(async { self.0.subscribe() })
        }

        fn indication(&self) -> RadioFuture<'_, Vec<u8>> {
            Box::pin(self.0.indication())
        }

        fn disconnect(self: Box<Self>) -> RadioFuture<'static, ()> {
            Box::pin(async move {
                self.0.disconnect();
                Ok(())
            })
        }
    }

    impl Drop for Link {
        fn drop(&mut self) {
            self.0.disconnect();
        }
    }
}
