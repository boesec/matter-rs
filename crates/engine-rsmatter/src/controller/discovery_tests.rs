//! The controller's search for commissionable devices on a simulated network: the node's real
//! mDNS responder with a sending and a receiving side that end in memory, and devices that
//! answer what the responder asks.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use embassy_time::Timer;
use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{Commissionable, CommissionableFilter, Discriminator, MemoryStorage};
use rs_matter::crypto::{Crypto, test_only_crypto};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::error::Error as RsError;
use rs_matter::transport::network::mdns::builtin::{BuiltinMdns, Host};
use rs_matter::transport::network::mdns::{MDNS_PORT, MdnsLocalService};
use rs_matter::transport::network::{Address, NetworkReceive, NetworkSend};
use rs_matter::utils::futures::{Either, select};

use super::super::interact::Link;
use super::super::signal::Notice;
use super::super::state::Controller;
use super::{DISCOVERY_TIMEOUT, MAX_SEND_DELAY, Tee, timer_duration};
use crate::matter::new_matter;

/// How long a test waits for something that has to happen; only a defect takes this long.
const PATIENCE: Duration = Duration::from_secs(60);

/// How long a device waits before it multicasts the same record again (RFC 6762, section 6).
const RECORD_REST: Duration = Duration::from_secs(1);

const DEVICE_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 7);
const DEVICE_PORT: u16 = 5541;

/// The network of one node, and the devices on it.
struct Net {
    /// The discriminators of the devices; the instance ids are made from them.
    devices: Vec<u16>,
    /// Whether the devices answered somebody else just as the first question came, and
    /// therefore hold their answer to it back.
    answered_just_now: bool,
    /// When a device may multicast its records again.
    rests_until: Cell<Option<Instant>>,
    /// How many questions the node sent.
    questions: Cell<usize>,
    /// How many answers the devices sent.
    answers: Cell<usize>,
    asked: Notice,
    inbox: RefCell<VecDeque<Vec<u8>>>,
    arrived: Notice,
}

impl Net {
    fn new(devices: impl IntoIterator<Item = u16>) -> Self {
        Self {
            devices: devices.into_iter().collect(),
            answered_just_now: false,
            rests_until: Cell::new(None),
            questions: Cell::new(0),
            answers: Cell::new(0),
            asked: Notice::new(),
            inbox: RefCell::new(VecDeque::new()),
            arrived: Notice::new(),
        }
    }

    fn holding_back(devices: impl IntoIterator<Item = u16>) -> Self {
        Self {
            answered_just_now: true,
            ..Self::new(devices)
        }
    }

    /// What the devices do with a packet the node sent.
    fn receive(&self, packet: &[u8]) {
        // The QR bit: a response is no question.
        if packet.get(2).is_none_or(|flags| flags & 0x80 != 0) {
            return;
        }
        let first = self.questions.replace(self.questions.get() + 1) == 0;
        self.asked.notify();
        let now = Instant::now();
        if first && self.answered_just_now {
            // The answer to the other question goes out after the longest delay.
            self.rests_until
                .set(Some(now + MAX_SEND_DELAY + RECORD_REST));
        }
        if self.rests_until.get().is_some_and(|until| now <= until) {
            return;
        }
        for discriminator in &self.devices {
            if let Some(answer) = answer(*discriminator, packet) {
                self.answers.set(self.answers.get() + 1);
                self.inbox.borrow_mut().push_back(answer);
                self.arrived.notify();
            }
        }
    }

    /// Runs `test` on a node on this network with its responder at work.
    fn run<T>(&self, test: impl AsyncFnOnce(&dyn Search) -> T) -> T {
        let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let crypto = test_only_crypto();
        let controller = Controller::new(&matter, Arc::new(MemoryStorage::new()), None);
        #[cfg(feature = "ble-transport")]
        let bluetooth = crate::controller::bluetooth::Bluetooth::new(
            None,
            crate::controller::bluetooth::BluetoothTimes::default(),
        );
        let link = Link {
            matter: &matter,
            crypto: &crypto,
            controller: &controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        };
        let host = Host {
            hostname: "node",
            ip: Ipv4Addr::LOCALHOST,
            ipv6: &[],
        };
        let mut responder = BuiltinMdns::new();
        let responding = responder.run(
            Sending(self),
            Tee {
                inner: Receiving(self),
                controller: &controller,
                matter: &matter,
            },
            &host,
            // One address family, so that one question is one packet.
            Some(Ipv4Addr::LOCALHOST),
            None,
            &*matter,
            &crypto,
        );
        match block_on_within(select(responding, test(&link)), PATIENCE) {
            Either::First(ended) => panic!("the responder ended: {ended:?}"),
            Either::Second(result) => result,
        }
    }
}

/// What the node sends goes to the devices.
struct Sending<'a>(&'a Net);

impl NetworkSend for Sending<'_> {
    async fn send_to(&mut self, data: &[u8], _: Address) -> Result<(), RsError> {
        self.0.receive(data);
        Ok(())
    }
}

/// What the devices answered.
struct Receiving<'a>(&'a Net);

impl NetworkReceive for Receiving<'_> {
    async fn wait_available(&mut self) -> Result<(), RsError> {
        while self.0.inbox.borrow().is_empty() {
            self.0.arrived.wait().await;
        }
        Ok(())
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), RsError> {
        self.wait_available().await?;
        let packet = self.0.inbox.borrow_mut().pop_front().unwrap();
        buffer[..packet.len()].copy_from_slice(&packet);
        let from = SocketAddr::from((DEVICE_ADDRESS, MDNS_PORT));
        Ok((packet.len(), Address::Udp(from)))
    }
}

/// The searches of a [`Link`], whatever its crypto back-end is.
trait Search {
    fn discover(&self, filter: CommissionableFilter, window: Duration)
    -> Found<'_, Commissionable>;
    /// The results of the first `count` steps of a commissioning's search.
    fn search(&self, discriminator: Discriminator, count: usize) -> Found<'_, Vec<SocketAddr>>;
}

type Found<'a, T> = Pin<Box<dyn Future<Output = Vec<T>> + 'a>>;

impl<C: Crypto> Search for Link<'_, C> {
    fn discover(
        &self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> Found<'_, Commissionable> {
        Box::pin(Link::discover(*self, filter, window))
    }

    fn search(&self, discriminator: Discriminator, count: usize) -> Found<'_, Vec<SocketAddr>> {
        let mut search = Link::search(*self, discriminator);
        Box::pin(async move {
            let mut steps = Vec::new();
            for _ in 0..count {
                let devices = search.next().await;
                steps.push(
                    devices
                        .into_iter()
                        .flat_map(|device| device.addresses)
                        .collect(),
                );
            }
            steps
        })
    }
}

/// The answer of the device with `discriminator` to `question`, when the question fits it.
fn answer(discriminator: u16, question: &[u8]) -> Option<Vec<u8>> {
    let instance = format!("{discriminator:016X}");
    let long = format!("_L{discriminator}");
    let short = format!("_S{}", discriminator >> 8);
    let value = discriminator.to_string();
    let service = MdnsLocalService {
        name: &instance,
        service: "_matterc",
        protocol: "_udp",
        service_protocol: "_matterc._udp",
        port: DEVICE_PORT,
        service_subtypes: [long.as_str(), short.as_str()].into_iter(),
        txt_kvs: [("D", value.as_str()), ("CM", "1"), ("VP", "65521+32769")].into_iter(),
    };
    let host = Host {
        hostname: "device",
        ip: DEVICE_ADDRESS,
        ipv6: &[],
    };
    let mut buffer = [0; 1280];
    let (len, _) = host
        .respond(&service, question, &mut buffer, 120, false)
        .unwrap();
    (len > 0).then(|| buffer[..len].to_vec())
}

fn with_discriminator(discriminator: u16) -> CommissionableFilter {
    CommissionableFilter {
        discriminator: Some(Discriminator::Long(discriminator)),
        ..CommissionableFilter::default()
    }
}

fn discriminators(found: &[Commissionable]) -> Vec<u16> {
    found.iter().map(|device| device.discriminator).collect()
}

/// A device that has just answered somebody else says nothing to the first question. It is
/// found all the same, and the search takes the time it was given.
#[test]
fn a_device_that_holds_its_first_answer_back_is_found() {
    const WINDOW: Duration = Duration::from_secs(5);
    let net = Net::holding_back([2730]);
    let started = Instant::now();
    let found = net.run(async |link| link.discover(with_discriminator(2730), WINDOW).await);
    assert_eq!(discriminators(&found), [2730]);
    assert!(net.questions.get() > net.answers.get());
    assert!(started.elapsed() >= WINDOW);
}

/// The commissioning asks again as well, and finds such a device by the full discriminator of
/// a QR code and by the short one of a manual code.
#[test]
fn a_commissioning_finds_a_device_that_holds_its_first_answer_back() {
    for discriminator in [Discriminator::Long(2730), Discriminator::Short(10)] {
        let net = Net::holding_back([2730]);
        let steps = net.run(async |link| link.search(discriminator, 1).await);
        assert_eq!(
            steps,
            [[SocketAddr::from((DEVICE_ADDRESS, DEVICE_PORT))]],
            "{discriminator:?}"
        );
        assert!(net.questions.get() > net.answers.get());
    }
}

/// A search that goes on after a device was tried gives out no address twice, asks further, and
/// ends with nothing when its time is over.
#[test]
fn a_search_that_goes_on_ends_when_nobody_else_answers() {
    for discriminator in [Discriminator::Long(2730), Discriminator::Short(10)] {
        let net = Net::new([2730]);
        let started = Instant::now();
        let steps = net.run(async |link| link.search(discriminator, 3).await);
        assert_eq!(
            steps,
            [
                vec![SocketAddr::from((DEVICE_ADDRESS, DEVICE_PORT))],
                Vec::new(),
                Vec::new()
            ],
            "{discriminator:?}"
        );
        assert!(started.elapsed() >= DISCOVERY_TIMEOUT);
        assert!(net.questions.get() > 2);
    }
}

#[test]
fn a_device_that_answers_every_question_is_listed_once() {
    let net = Net::new([2730]);
    let found = net.run(async |link| {
        let everything = CommissionableFilter::default();
        link.discover(everything, Duration::from_secs(3)).await
    });
    assert!(net.answers.get() > 1, "{} answers", net.answers.get());
    assert_eq!(discriminators(&found), [2730]);
    assert_eq!(
        found[0].addresses,
        [SocketAddr::from((DEVICE_ADDRESS, DEVICE_PORT))]
    );
}

/// A window too short for a second question asks the first one and hears its answers. More
/// devices than one browse of rs-matter holds do not make it ask again.
#[test]
fn a_window_under_a_second_asks_once() {
    const WINDOW: Duration = Duration::from_millis(900);
    let devices = 2720..2740;
    let net = Net::new(devices.clone());
    let started = Instant::now();
    let found = net.run(async |link| link.discover(CommissionableFilter::default(), WINDOW).await);
    assert_eq!(discriminators(&found), Vec::from_iter(devices));
    assert_eq!(net.questions.get(), 1);
    assert!(started.elapsed() >= WINDOW);
}

/// A search that is given up after its question went out asks nothing more. The time waited
/// is longer than any search waits for its second question.
#[test]
fn a_search_that_is_dropped_asks_nothing_more() {
    let net = Net::new([]);
    net.run(async |link| {
        let search = link.discover(CommissionableFilter::default(), Duration::from_secs(30));
        let given_up = select(search, net.asked.wait()).await;
        assert!(matches!(given_up, Either::Second(())));
        Timer::after(timer_duration(Duration::from_secs(3))).await;
    });
    assert_eq!(net.questions.get(), 1);
}

/// rs-matter carries out one browse at a time. A long search leaves room for the questions
/// of the others.
#[test]
fn a_long_search_does_not_keep_another_one_from_asking() {
    let net = Net::new([2730, 3840]);
    let found = net.run(async |link| {
        let long = link.discover(with_discriminator(2730), PATIENCE);
        let short = link.discover(with_discriminator(3840), Duration::from_secs(3));
        match select(long, short).await {
            Either::First(_) => panic!("the long search ended first"),
            Either::Second(found) => found,
        }
    });
    assert_eq!(discriminators(&found), [3840]);
}
