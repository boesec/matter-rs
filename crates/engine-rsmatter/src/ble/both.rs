//! Two radios as one.
//!
//! A controller may have the radio of its own machine and one that another machine lends
//! it. [`Both`] is the two behind the one seam the engine has: a scan runs on each that can
//! be used, a device is reported by whichever heard it, and a connection to it is made
//! through the radio that reported it. A radio that cannot be used right now is left out
//! without a word; only when neither can be used does the failure of the first one show.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use super::{Radio, RadioError, RadioFuture, RadioLink, RadioScan, Sighting};

/// How many devices are remembered with the radio that heard them. A scan that hears more
/// reports them all the same; the ones beyond cannot be connected to.
const MAX_SEEN: usize = 512;

/// Which of the two radios.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    First,
    Second,
}

type Seen = Arc<Mutex<BTreeMap<String, Side>>>;

/// Two radios behind the seam of one.
///
/// The names the two give their devices are kept apart by remembering which radio reported
/// a device in the scan that is running or ran last; a device both of them hear belongs to
/// the one that reported it first.
pub struct Both {
    first: Arc<dyn Radio>,
    second: Arc<dyn Radio>,
    seen: Seen,
}

impl Both {
    /// The two radios as one. When neither can be used, the reason is the one `first`
    /// gives.
    #[must_use]
    pub fn new(first: Arc<dyn Radio>, second: Arc<dyn Radio>) -> Self {
        Self {
            first,
            second,
            seen: Arc::default(),
        }
    }

    fn radio(&self, side: Side) -> &Arc<dyn Radio> {
        match side {
            Side::First => &self.first,
            Side::Second => &self.second,
        }
    }
}

impl Radio for Both {
    fn probe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            match self.first.probe().await {
                Ok(()) => Ok(()),
                Err(error) => self.second.probe().await.map_err(|_| error),
            }
        })
    }

    fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>> {
        Box::pin(async move {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            // A scan that started is stopped by being dropped, should this future be
            // dropped while the other radio is asked.
            let first = self.first.scan().await;
            let second = self.second.scan().await;
            match (first, second) {
                (Err(error), Err(_)) => Err(error),
                (first, second) => Ok(Box::new(BothScan {
                    first: first.ok(),
                    second: second.ok(),
                    failed: None,
                    second_first: false,
                    seen: Arc::clone(&self.seen),
                }) as Box<dyn RadioScan>),
            }
        })
    }

    fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>> {
        let side = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(peripheral)
            .copied();
        let peripheral = peripheral.to_owned();
        Box::pin(async move {
            match side {
                Some(side) => self.radio(side).connect(&peripheral).await,
                None => Err(RadioError::NotConnected(String::from(
                    "no radio has seen the device",
                ))),
            }
        })
    }
}

/// The scans of the two radios, as far as each could start one.
struct BothScan {
    first: Option<Box<dyn RadioScan>>,
    second: Option<Box<dyn RadioScan>>,
    /// Why the scan that ended first did so.
    failed: Option<RadioError>,
    /// Which scan is asked first next time, so that neither starves the other.
    second_first: bool,
    seen: Seen,
}

impl BothScan {
    /// The next sighting of either scan, or the end of one of them.
    async fn either(&mut self) -> Option<(Side, Result<Sighting, RadioError>)> {
        match (self.first.as_mut(), self.second.as_mut()) {
            (None, None) => None,
            (Some(first), None) => Some((Side::First, first.next().await)),
            (None, Some(second)) => Some((Side::Second, second.next().await)),
            (Some(first), Some(second)) => {
                self.second_first = !self.second_first;
                let second_first = self.second_first;
                // Neither future loses a sighting when it is dropped: that is the seam's
                // rule for `next`.
                let mut first = first.next();
                let mut second = second.next();
                Some(
                    poll_fn(move |cx| {
                        let order = if second_first {
                            [Side::Second, Side::First]
                        } else {
                            [Side::First, Side::Second]
                        };
                        for side in order {
                            let next = match side {
                                Side::First => first.as_mut().poll(cx),
                                Side::Second => second.as_mut().poll(cx),
                            };
                            if let Poll::Ready(result) = next {
                                return Poll::Ready((side, result));
                            }
                        }
                        Poll::Pending
                    })
                    .await,
                )
            }
        }
    }
}

impl RadioScan for BothScan {
    fn next(&mut self) -> RadioFuture<'_, Sighting> {
        Box::pin(async move {
            loop {
                let Some((side, result)) = self.either().await else {
                    return Err(self.failed.clone().unwrap_or_else(|| {
                        RadioError::Failed(String::from("no radio scans any more"))
                    }));
                };
                match result {
                    Ok(sighting) => {
                        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
                        if seen.len() < MAX_SEEN || seen.contains_key(&sighting.peripheral) {
                            seen.entry(sighting.peripheral.clone()).or_insert(side);
                        }
                        return Ok(sighting);
                    }
                    Err(error) => {
                        // That radio is out of the scan; the other one goes on. Dropping
                        // its scan is what stops it.
                        log::debug!("one of two Bluetooth radios stopped scanning: {error}");
                        match side {
                            Side::First => self.first = None,
                            Side::Second => self.second = None,
                        }
                        self.failed.get_or_insert(error);
                    }
                }
            }
        })
    }

    fn stop(mut self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            let mut result = Ok(());
            for scan in [self.first.take(), self.second.take()]
                .into_iter()
                .flatten()
            {
                if let Err(error) = scan.stop().await {
                    result = Err(error);
                }
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use matter_rs_engine::BluetoothFault;

    use super::Both;
    use crate::ble::{Radio, RadioError, RadioFuture, RadioLink, RadioScan, Sighting};
    use crate::node::block_on;

    /// A radio that reports what it is told to and remembers what it was asked.
    struct Stub {
        name: &'static str,
        fault: Mutex<Option<RadioError>>,
        /// What a scan reports, in order; then it waits for ever, or ends when
        /// `ends` is set.
        hears: Mutex<VecDeque<&'static str>>,
        ends: AtomicBool,
        scans: Arc<AtomicUsize>,
        stopped: AtomicUsize,
        connected: Mutex<Vec<String>>,
    }

    impl Stub {
        fn new(name: &'static str, hears: &[&'static str]) -> Arc<Self> {
            Arc::new(Self {
                name,
                fault: Mutex::new(None),
                hears: Mutex::new(hears.iter().copied().collect()),
                ends: AtomicBool::new(false),
                scans: Arc::default(),
                stopped: AtomicUsize::new(0),
                connected: Mutex::default(),
            })
        }

        fn broken(name: &'static str, fault: BluetoothFault) -> Arc<Self> {
            let stub = Self::new(name, &[]);
            *stub.fault.lock().expect("lock") = Some(RadioError::Unavailable(fault));
            stub
        }

        fn check(&self) -> Result<(), RadioError> {
            self.fault.lock().expect("lock").clone().map_or(Ok(()), Err)
        }

        fn active_scans(&self) -> usize {
            self.scans.load(Ordering::SeqCst)
        }
    }

    struct StubScan {
        radio: Arc<Stub>,
    }

    impl Drop for StubScan {
        fn drop(&mut self) {
            self.radio.scans.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl RadioScan for StubScan {
        fn next(&mut self) -> RadioFuture<'_, Sighting> {
            Box::pin(async move {
                let next = self.radio.hears.lock().expect("lock").pop_front();
                match next {
                    Some(peripheral) => Ok(Sighting {
                        peripheral: peripheral.to_owned(),
                        service_data: self.radio.name.as_bytes().to_vec(),
                    }),
                    None if self.radio.ends.load(Ordering::SeqCst) => Err(RadioError::RadioLost),
                    None => std::future::pending().await,
                }
            })
        }

        fn stop(self: Box<Self>) -> RadioFuture<'static, ()> {
            Box::pin(async move {
                self.radio.stopped.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct StubLink;

    impl RadioLink for StubLink {
        fn mtu(&self) -> Option<u16> {
            None
        }
        fn write(&self, _data: Vec<u8>) -> RadioFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn subscribe(&self) -> RadioFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn indication(&self) -> RadioFuture<'_, Vec<u8>> {
            Box::pin(async { Err(RadioError::Disconnected) })
        }
        fn disconnect(self: Box<Self>) -> RadioFuture<'static, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    /// The seam is implemented for the stub behind an `Arc`, so that a test keeps a handle.
    struct Handle(Arc<Stub>);

    impl Radio for Handle {
        fn probe(&self) -> RadioFuture<'_, ()> {
            Box::pin(async move { self.0.check() })
        }

        fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>> {
            Box::pin(async move {
                self.0.check()?;
                self.0.scans.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(StubScan {
                    radio: Arc::clone(&self.0),
                }) as Box<dyn RadioScan>)
            })
        }

        fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>> {
            self.0
                .connected
                .lock()
                .expect("lock")
                .push(peripheral.to_owned());
            Box::pin(async { Ok(Box::new(StubLink) as Box<dyn RadioLink>) })
        }
    }

    fn both(first: &Arc<Stub>, second: &Arc<Stub>) -> Both {
        Both::new(
            Arc::new(Handle(Arc::clone(first))),
            Arc::new(Handle(Arc::clone(second))),
        )
    }

    fn connected(stub: &Stub) -> Vec<String> {
        stub.connected.lock().expect("lock").clone()
    }

    #[test]
    fn one_radio_that_can_be_used_is_enough() {
        let local = Stub::broken("local", BluetoothFault::ServiceUnreachable);
        let lent = Stub::new("lent", &["plug"]);
        block_on(async {
            let radio = both(&local, &lent);
            assert_eq!(radio.probe().await, Ok(()));
            let mut scan = radio.scan().await.expect("one radio scans");
            assert_eq!(scan.next().await.expect("a device").peripheral, "plug");
            scan.stop().await.expect("stopped");
            let radio = both(&lent, &local);
            assert_eq!(radio.probe().await, Ok(()));
            drop(radio.scan().await.expect("one radio scans"));
        });
        assert_eq!(local.active_scans(), 0);
        assert_eq!(lent.active_scans(), 0);
        assert_eq!(lent.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn without_any_radio_the_first_one_says_why() {
        let local = Stub::broken("local", BluetoothFault::NoAdapter);
        let lent = Stub::broken("lent", BluetoothFault::NoRemoteRadio);
        block_on(async {
            let radio = both(&local, &lent);
            let fault = RadioError::Unavailable(BluetoothFault::NoAdapter);
            assert_eq!(radio.probe().await, Err(fault.clone()));
            assert_eq!(radio.scan().await.err(), Some(fault));
        });
    }

    #[test]
    fn a_device_is_connected_to_through_the_radio_that_heard_it() {
        let local = Stub::new("local", &["lamp", "both"]);
        let lent = Stub::new("lent", &["plug", "both"]);
        block_on(async {
            let radio = both(&local, &lent);
            let mut scan = radio.scan().await.expect("both scan");
            let mut heard = Vec::new();
            for _ in 0..4 {
                let sighting = scan.next().await.expect("a device");
                heard.push((
                    sighting.peripheral,
                    String::from_utf8(sighting.service_data).expect("a name"),
                ));
            }
            // The two take turns, so neither is starved by the other.
            assert_eq!(
                heard,
                [
                    (String::from("plug"), String::from("lent")),
                    (String::from("lamp"), String::from("local")),
                    (String::from("both"), String::from("lent")),
                    (String::from("both"), String::from("local")),
                ]
            );
            scan.stop().await.expect("stopped");
            for device in ["lamp", "plug", "both"] {
                radio.connect(device).await.expect("a link");
            }
            assert!(matches!(
                radio.connect("unheard").await.err(),
                Some(RadioError::NotConnected(_))
            ));
        });
        assert_eq!(connected(&local), ["lamp"]);
        // A device both heard belongs to the radio that reported it first.
        assert_eq!(connected(&lent), ["plug", "both"]);
        assert_eq!((local.active_scans(), lent.active_scans()), (0, 0));
        assert_eq!(local.stopped.load(Ordering::SeqCst), 1);
        assert_eq!(lent.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_radio_that_goes_away_leaves_the_scan_to_the_other() {
        let local = Stub::new("local", &["lamp"]);
        let lent = Stub::new("lent", &[]);
        lent.ends.store(true, Ordering::SeqCst);
        block_on(async {
            let radio = both(&local, &lent);
            let mut scan = radio.scan().await.expect("both scan");
            // The lent radio ends its scan; the lamp of the other one is still reported.
            assert_eq!(scan.next().await.expect("a device").peripheral, "lamp");
            assert_eq!(lent.active_scans(), 0, "its scan was let go");
            assert_eq!(local.active_scans(), 1);
            // When the other one ends too, the scan ends with what ended it first.
            local.ends.store(true, Ordering::SeqCst);
            assert_eq!(scan.next().await.err(), Some(RadioError::RadioLost));
            assert_eq!(scan.next().await.err(), Some(RadioError::RadioLost));
            scan.stop().await.expect("nothing left to stop");
        });
        assert_eq!((local.active_scans(), lent.active_scans()), (0, 0));
    }

    #[test]
    fn a_new_scan_forgets_what_the_last_one_heard() {
        let local = Stub::new("local", &["lamp"]);
        let lent = Stub::new("lent", &[]);
        block_on(async {
            let radio = both(&local, &lent);
            let mut scan = radio.scan().await.expect("both scan");
            scan.next().await.expect("the lamp");
            drop(scan);
            radio.connect("lamp").await.expect("heard in the last scan");
            drop(radio.scan().await.expect("both scan"));
            assert!(radio.connect("lamp").await.is_err());
        });
    }
}
