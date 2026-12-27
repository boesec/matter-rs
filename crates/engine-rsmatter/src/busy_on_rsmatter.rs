//! Commissioning a device that is busy with another controller, and what a wrong passcode
//! costs a device, in process.
//!
//! The controller and the lights are real nodes of this engine. Where a test decides what a
//! device answers, a [`Front`] stands before the light: a socket at each of the device's
//! addresses that passes the datagrams on to the light and back, says that the device is busy,
//! or says nothing, and counts what it is asked. An [`Announcer`] announces such a device over
//! DNS-SD at the addresses the test wants, one packet for some of them and another one for
//! others.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::DeviceUnderControl;
use matter_rs_engine::{
    Attestation, CommissioningStep, ControllerEvent, ControllerRunning, Error, MemoryStorage,
    NodeId, NodeIdentity, PairingTarget, Secret,
};
use rs_matter::transport::network::mdns::builtin::Host;
use rs_matter::transport::network::mdns::{MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT, MdnsLocalService};
use rs_matter::transport::proto::sc::{GeneralCode, OpCode, SCStatusCodes};

use crate::addresses::Interfaces;
use crate::contract_on_rsmatter::{capture, mdns_listener};
use crate::controller::commission::BusyRetry;
use crate::controller_on_rsmatter::{
    COMMISSION_TIMEOUT, Fixture, Light, PASSCODE, accepting, identity, network, started, stop,
};
use crate::pairing::pairing_info_for;

/// A passcode no light of these tests has.
const WRONG_PASSCODE: u32 = 31_415_926;

/// How long a test waits for something that has to happen at all.
const LIMIT: Duration = Duration::from_secs(60);

/// How long a socket of the fake waits for a datagram before it looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(20);

/// A busy device is asked again soon, for as long as a test may need.
const SOON: BusyRetry = BusyRetry {
    interval: embassy_time::Duration::from_millis(200),
    limit: embassy_time::Duration::from_secs(60),
};

/// A busy device is not asked again while a test lasts.
const NOT_IN_THIS_TEST: BusyRetry = BusyRetry {
    interval: embassy_time::Duration::from_secs(3600),
    limit: embassy_time::Duration::from_secs(7200),
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until `condition` holds.
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "not within {LIMIT:?}: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// An unsecured message, as far as the tests need it.
struct Message {
    /// The node id of the sender, which the answer names as its destination.
    source: Vec<u8>,
    counter: [u8; 4],
    opcode: u8,
    exchange: [u8; 2],
}

impl Message {
    /// Reads a datagram; `None` for a message of a session or one that is none.
    fn read(datagram: &[u8]) -> Option<Self> {
        let flags = *datagram.first()?;
        if datagram.get(1..3)? != [0, 0] {
            return None;
        }
        let source = if flags & 0x04 == 0 { 0 } else { 8 };
        let destination = match flags & 0x03 {
            1 => 8,
            2 => 2,
            _ => 0,
        };
        let protocol = datagram.get(8 + source + destination..)?;
        Some(Self {
            source: datagram.get(8..8 + source)?.to_vec(),
            counter: datagram.get(4..8)?.try_into().ok()?,
            opcode: *protocol.get(1)?,
            exchange: protocol.get(2..4)?.try_into().ok()?,
        })
    }

    /// The answer to this message that the device is busy, with the least time to wait in
    /// milliseconds: a status report that acknowledges the message and asks for no
    /// acknowledgement itself (Matter Core Specification, "Secure Channel Status Report
    /// Messages").
    fn busy(&self) -> Vec<u8> {
        let mut datagram = vec![0x01, 0x00, 0x00, 0x00];
        datagram.extend(rand::random::<u32>().to_le_bytes());
        datagram.extend(&self.source);
        datagram.extend([0x02, OpCode::StatusReport as u8]);
        datagram.extend(self.exchange);
        datagram.extend([0x00, 0x00]);
        datagram.extend(self.counter);
        datagram.extend((GeneralCode::Busy as u16).to_le_bytes());
        datagram.extend(0_u32.to_le_bytes());
        datagram.extend((SCStatusCodes::Busy as u16).to_le_bytes());
        datagram.extend(500_u16.to_le_bytes());
        datagram
    }
}

/// What a [`Front`] does with a request for a passcode session, and what it was asked.
#[derive(Default)]
struct Behaviour {
    /// Say that the device is busy.
    busy: AtomicBool,
    /// Say nothing at the address that is asked first.
    first_is_dead: AtomicBool,
    /// The addresses that were asked, in the order they were asked for the first time.
    asked: Mutex<Vec<IpAddr>>,
    /// The exchanges that were answered "busy".
    refused: Mutex<BTreeSet<[u8; 2]>>,
    /// The exchanges the light got: each is a handshake it takes part in, and one that fails
    /// is one of its attempts.
    handshakes: Mutex<BTreeSet<[u8; 2]>>,
}

impl Behaviour {
    fn busy_answers(&self) -> usize {
        lock(&self.refused).len()
    }

    fn handshakes(&self) -> usize {
        lock(&self.handshakes).len()
    }
}

/// A device: a light behind a socket at each of its addresses.
struct Front {
    port: u16,
    behaviour: Arc<Behaviour>,
    stop: Arc<AtomicBool>,
    sockets: Vec<JoinHandle<()>>,
}

impl Front {
    /// Stands before the light on `light_port`, on one port of all `addresses`.
    fn new(light_port: u16, addresses: &[IpAddr], behaviour: Behaviour) -> Self {
        // The port of the first address is one the system picks; it may be taken at another
        // address by somebody else.
        let bound = (0..100).find_map(|_| {
            let first = UdpSocket::bind((addresses[0], 0)).ok()?;
            let port = first.local_addr().ok()?.port();
            let mut sockets = vec![first];
            for address in &addresses[1..] {
                sockets.push(UdpSocket::bind((*address, port)).ok()?);
            }
            Some((port, sockets))
        });
        let (port, sockets) = bound.expect("a port that is free at every address");
        let behaviour = Arc::new(behaviour);
        let stop = Arc::new(AtomicBool::new(false));
        let sockets = sockets
            .into_iter()
            .map(|socket| {
                let (behaviour, stop) = (Arc::clone(&behaviour), Arc::clone(&stop));
                thread::Builder::new()
                    .name(String::from("front"))
                    .spawn(move || Self::serve(&socket, light_port, &behaviour, &stop))
                    .expect("the thread of the front starts")
            })
            .collect();
        Self {
            port,
            behaviour,
            stop,
            sockets,
        }
    }

    fn serve(socket: &UdpSocket, light_port: u16, behaviour: &Behaviour, stop: &AtomicBool) {
        let here = socket.local_addr().expect("a bound socket").ip();
        let light = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket to the light");
        light
            .connect((Ipv4Addr::LOCALHOST, light_port))
            .expect("the light has an address");
        light.set_nonblocking(true).expect("a socket option");
        socket
            .set_read_timeout(Some(LOOK))
            .expect("a socket option");
        let mut controller = None;
        let mut buffer = [0_u8; 1500];
        while !stop.load(Ordering::SeqCst) {
            if let Ok((length, from)) = socket.recv_from(&mut buffer) {
                controller = Some(from);
                let datagram = &buffer[..length];
                if let Some(answer) = Self::answer(here, datagram, behaviour) {
                    if let Some(answer) = answer {
                        let _ = socket.send_to(&answer, from);
                    }
                } else {
                    let _ = light.send(datagram);
                }
            }
            while let Ok(length) = light.recv(&mut buffer) {
                if let Some(controller) = controller {
                    let _ = socket.send_to(&buffer[..length], controller);
                }
            }
        }
    }

    /// What the front itself makes of a datagram: an answer, or nothing at all. `None` when
    /// it is for the light.
    fn answer(here: IpAddr, datagram: &[u8], behaviour: &Behaviour) -> Option<Option<Vec<u8>>> {
        let message = Message::read(datagram)?;
        if message.opcode == OpCode::PBKDFParamRequest as u8 {
            let mut asked = lock(&behaviour.asked);
            if !asked.contains(&here) {
                asked.push(here);
            }
        }
        if behaviour.first_is_dead.load(Ordering::SeqCst)
            && lock(&behaviour.asked).first() == Some(&here)
        {
            return Some(None);
        }
        if message.opcode != OpCode::PBKDFParamRequest as u8 {
            return None;
        }
        // A repeated request is answered as the first one was.
        if lock(&behaviour.refused).contains(&message.exchange)
            || (behaviour.busy.load(Ordering::SeqCst)
                && !lock(&behaviour.handshakes).contains(&message.exchange))
        {
            lock(&behaviour.refused).insert(message.exchange);
            return Some(Some(message.busy()));
        }
        lock(&behaviour.handshakes).insert(message.exchange);
        None
    }

    /// The device by its address.
    fn target(&self, passcode: u32) -> PairingTarget {
        PairingTarget::Address {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            passcode: Secret::new(passcode),
        }
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for socket in self.sockets.drain(..) {
            let _ = socket.join();
        }
    }
}

/// One packet that announces a device: its instance name and some of its addresses.
struct Record {
    instance: u64,
    ipv4: Ipv4Addr,
    ipv6: Option<Ipv6Addr>,
}

/// Answers the questions for a device, with one packet for each record.
struct Announcer {
    stop: Arc<AtomicBool>,
    /// How many questions were answered with every record, the late ones included.
    answered: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl Announcer {
    /// Announces `front` with `discriminator`: `records` from the start, and `late` as well
    /// once the light behind it was asked for a passcode session.
    fn new(discriminator: u16, front: &Front, records: Vec<Record>, late: Vec<Record>) -> Self {
        let (port, behaviour) = (front.port, Arc::clone(&front.behaviour));
        let interface = Interfaces::default()
            .select(&network())
            .expect("an interface")
            .ipv4
            .expect("the test needs an interface with an IPv4 address");
        let listener = mdns_listener(interface);
        listener
            .set_read_timeout(Some(LOOK))
            .expect("a socket option");
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicUsize::new(0));
        let thread = {
            let (stop, answered) = (Arc::clone(&stop), Arc::clone(&answered));
            thread::Builder::new()
                .name(String::from("announcer"))
                .spawn(move || {
                    let group = SocketAddrV4::new(MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT);
                    let mut buffer = [0_u8; 1500];
                    while !stop.load(Ordering::SeqCst) {
                        let Ok((length, _)) = listener.recv_from(&mut buffer) else {
                            continue;
                        };
                        let packet = &buffer[..length];
                        // The QR bit: a response is no question.
                        if packet.get(2).is_none_or(|flags| flags & 0x80 != 0) {
                            continue;
                        }
                        let mut answers = 0;
                        let late: &[Record] = if behaviour.handshakes() > 0 {
                            &late
                        } else {
                            &[]
                        };
                        for record in records.iter().chain(late) {
                            if let Some(answer) = record.answer(discriminator, port, packet)
                                && listener.send_to(&answer, group).is_ok()
                            {
                                answers += 1;
                            }
                        }
                        if !late.is_empty() && answers == records.len() + late.len() {
                            answered.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                })
                .expect("the thread of the announcer starts")
        };
        Self {
            stop,
            answered,
            thread: Some(thread),
        }
    }

    fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Record {
    fn answer(&self, discriminator: u16, port: u16, question: &[u8]) -> Option<Vec<u8>> {
        let instance = format!("{:016X}", self.instance);
        let subtype = format!("_L{discriminator}");
        let value = discriminator.to_string();
        let service = MdnsLocalService {
            name: &instance,
            service: "_matterc",
            protocol: "_udp",
            service_protocol: "_matterc._udp",
            port,
            service_subtypes: [subtype.as_str()].into_iter(),
            txt_kvs: [("D", value.as_str()), ("CM", "1"), ("VP", "65521+32769")].into_iter(),
        };
        let host = Host {
            hostname: &instance,
            ip: self.ipv4,
            ipv6: self.ipv6.as_slice(),
        };
        let mut buffer = [0; 1280];
        let (length, _) = host
            .respond(&service, question, &mut buffer, 120, false)
            .ok()?;
        (length > 0).then(|| buffer[..length].to_vec())
    }
}

/// The QR code of a device with `discriminator` and `passcode`.
fn code(discriminator: u16, passcode: u32) -> PairingTarget {
    let identity = NodeIdentity {
        discriminator,
        setup: Secret::new(passcode).into(),
        ..identity("code")
    };
    PairingTarget::Code(
        pairing_info_for(&identity)
            .expect("the device has a pairing code")
            .qr_text,
    )
}

/// The steps reported since the last call.
fn steps(controller: &dyn ControllerRunning) -> Vec<CommissioningStep> {
    let mut context = Context::from_waker(Waker::noop());
    let mut steps = Vec::new();
    while let Poll::Ready(Ok(event)) = controller.next_event().as_mut().poll(&mut context) {
        if let ControllerEvent::CommissioningStep { step, .. } = event {
            steps.push(step);
        }
    }
    steps
}

/// Waits until the commissioning in progress reports that it waits for a busy device; the
/// steps up to there.
fn wait_for_the_waiting(controller: &dyn ControllerRunning) -> Vec<CommissioningStep> {
    let mut steps = Vec::new();
    while !steps.contains(&CommissioningStep::WaitingForDevice) {
        let event = block_on_within(controller.next_event(), LIMIT)
            .expect("the commissioning reports its steps");
        if let ControllerEvent::CommissioningStep { step, .. } = event {
            steps.push(step);
        }
    }
    steps
}

/// The failure of a commissioning: the step and the reason.
fn failure(result: Result<impl std::fmt::Debug, Error>) -> (CommissioningStep, String) {
    match result {
        Err(Error::CommissioningFailed { step, reason, .. }) => (step, reason),
        other => panic!("the commissioning did not fail: {other:?}"),
    }
}

/// A device that is busy with another controller is asked again and again, which the steps
/// say, and is commissioned once it is free. None of it costs the device an attempt.
#[test]
fn a_busy_device_is_commissioned_once_it_is_free() {
    const NODE: NodeId = NodeId::new(0x8201);
    capture();
    let fixture = Fixture::coming_back(SOON);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    let front = Front::new(
        light.port(),
        &[Ipv4Addr::LOCALHOST.into()],
        Behaviour {
            busy: AtomicBool::new(true),
            ..Behaviour::default()
        },
    );

    let commissioning = controller.commission(front.target(PASSCODE), NODE, accepting());
    let mut reported = wait_for_the_waiting(&*controller);
    wait_until("the device is asked again", || {
        front.behaviour.busy_answers() >= 3
    });
    assert_eq!(front.behaviour.handshakes(), 0);
    front.behaviour.busy.store(false, Ordering::SeqCst);
    block_on_within(commissioning, COMMISSION_TIMEOUT).expect("the device is commissioned");

    assert!(light.commissioning_state().commissioned);
    assert_eq!(front.behaviour.handshakes(), 1);
    reported.extend(steps(&*controller));
    assert!(
        reported.windows(2).all(|pair| pair[0] < pair[1]),
        "each step once and in order: {reported:?}"
    );
    assert_eq!(
        reported[..2],
        [
            CommissioningStep::EstablishingPase,
            CommissioningStep::WaitingForDevice
        ]
    );
    stop(&*node);
}

/// The same with a light that is really in the middle of a handshake: another controller has
/// begun one and says nothing more. The light gives up on it by itself.
#[test]
fn a_light_left_in_the_middle_of_a_handshake_is_commissioned() {
    const NODE: NodeId = NodeId::new(0x8202);
    capture();
    let fixture = Fixture::coming_back(SOON);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();

    let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket");
    other
        .set_read_timeout(Some(LIMIT))
        .expect("a socket option");
    other
        .send_to(
            &crate::handshakes_on_rsmatter::commissioning_start(),
            (Ipv4Addr::LOCALHOST, light.port()),
        )
        .expect("the start is sent");
    let mut buffer = [0_u8; 1500];
    loop {
        let (length, _) = other.recv_from(&mut buffer).expect("the light answers");
        let message = Message::read(&buffer[..length]).expect("an unsecured message");
        if message.opcode == OpCode::PBKDFParamResponse as u8 {
            break;
        }
    }

    let commissioning = controller.commission(light.pairing_target(), NODE, accepting());
    wait_for_the_waiting(&*controller);
    block_on_within(commissioning, COMMISSION_TIMEOUT).expect("the light is commissioned");
    assert!(light.commissioning_state().commissioned);
    stop(&*node);
}

/// A device that stays busy is given up when the time for it is over, with a message that
/// says so, and has lost no attempt.
#[test]
fn a_device_that_stays_busy_is_named_as_busy() {
    const NODE: NodeId = NodeId::new(0x8203);
    const RETRY: BusyRetry = BusyRetry {
        interval: embassy_time::Duration::from_millis(200),
        limit: embassy_time::Duration::from_millis(1000),
    };
    capture();
    let fixture = Fixture::coming_back(RETRY);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    let front = Front::new(
        light.port(),
        &[Ipv4Addr::LOCALHOST.into()],
        Behaviour {
            busy: AtomicBool::new(true),
            ..Behaviour::default()
        },
    );

    let result = block_on_within(
        controller.commission(front.target(PASSCODE), NODE, accepting()),
        COMMISSION_TIMEOUT,
    );
    let (step, reason) = failure(result);
    assert_eq!(step, CommissioningStep::WaitingForDevice);
    assert!(reason.contains("busy with another controller"), "{reason}");
    // The first time, and at most once for every interval after it.
    let asked = front.behaviour.busy_answers();
    assert!((2..=6).contains(&asked), "asked {asked} times");
    assert_eq!(front.behaviour.handshakes(), 0);
    assert!(!light.commissioning_state().commissioned);
    stop(&*node);
}

/// A cancel ends the waiting for a busy device at once: here the next attempt is an hour
/// away.
#[test]
fn a_cancel_ends_the_waiting_for_a_busy_device() {
    const NODE: NodeId = NodeId::new(0x8204);
    capture();
    let fixture = Fixture::coming_back(NOT_IN_THIS_TEST);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    let front = Front::new(
        light.port(),
        &[Ipv4Addr::LOCALHOST.into()],
        Behaviour {
            busy: AtomicBool::new(true),
            ..Behaviour::default()
        },
    );

    let commissioning = controller.commission(front.target(PASSCODE), NODE, accepting());
    wait_for_the_waiting(&*controller);
    block_on_within(controller.cancel_commissioning(NODE), LIMIT).expect("it is in progress");
    let result = block_on_within(commissioning, LIMIT);
    assert!(
        matches!(result, Err(Error::CommissioningCancelled(NODE))),
        "{result:?}"
    );
    assert_eq!(front.behaviour.busy_answers(), 1);
    stop(&*node);
}

/// A busy device holds up no other one with its discriminator: the light the pairing code
/// belongs to shows up while the first one is waited for, and is commissioned.
#[test]
fn another_device_is_commissioned_while_the_first_one_is_busy() {
    const NODE: NodeId = NodeId::new(0x8205);
    capture();
    let fixture = Fixture::coming_back(NOT_IN_THIS_TEST);
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let namesake = Light::new();
    let front = Front::new(
        namesake.port(),
        &[Ipv4Addr::LOCALHOST.into()],
        Behaviour {
            busy: AtomicBool::new(true),
            ..Behaviour::default()
        },
    );
    let identity = identity("light");
    let _announcer = Announcer::new(
        identity.discriminator,
        &front,
        vec![Record {
            instance: 0x8205_0001,
            ipv4: Ipv4Addr::LOCALHOST,
            ipv6: None,
        }],
        Vec::new(),
    );

    let commissioning =
        controller.commission(code(identity.discriminator, PASSCODE), NODE, accepting());
    wait_for_the_waiting(&*controller);
    let light = Light::attesting(identity, Attestation::Test);
    block_on_within(commissioning, COMMISSION_TIMEOUT).expect("the light is commissioned");
    assert!(light.commissioning_state().commissioned);
    assert!(!namesake.commissioning_state().commissioned);
    assert_eq!(front.behaviour.busy_answers(), 1);
    stop(&*node);
}

/// A wrong passcode costs the device exactly one of its attempts, whatever the number of its
/// addresses: it is not asked at one that was known already, at one that shows up later or at
/// one it announces with a new name.
#[test]
fn a_wrong_passcode_costs_one_attempt_at_all_addresses() {
    const NODE: NodeId = NodeId::new(0x8206);
    const SECOND: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    const THIRD: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
    capture();
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    let front = Front::new(
        light.port(),
        &[
            Ipv4Addr::LOCALHOST.into(),
            Ipv6Addr::LOCALHOST.into(),
            SECOND.into(),
            THIRD.into(),
        ],
        Behaviour::default(),
    );
    let discriminator = identity("announced").discriminator;
    let announcer = Announcer::new(
        discriminator,
        &front,
        // Two addresses at once: both are known when the first one is asked.
        vec![Record {
            instance: 0x8206_0001,
            ipv4: Ipv4Addr::LOCALHOST,
            ipv6: Some(Ipv6Addr::LOCALHOST),
        }],
        vec![
            // A further one of the same device.
            Record {
                instance: 0x8206_0001,
                ipv4: SECOND,
                ipv6: None,
            },
            // The device with another name, at an address it had before and at a new one.
            Record {
                instance: 0x8206_0002,
                ipv4: Ipv4Addr::LOCALHOST,
                ipv6: None,
            },
            Record {
                instance: 0x8206_0002,
                ipv4: THIRD,
                ipv6: None,
            },
        ],
    );

    let result = block_on_within(
        controller.commission(code(discriminator, WRONG_PASSCODE), NODE, accepting()),
        COMMISSION_TIMEOUT,
    );
    let (step, reason) = failure(result);
    assert_eq!(step, CommissioningStep::EstablishingPase);
    assert!(reason.contains("refused the passcode"), "{reason}");
    assert!(
        announcer.answered() >= 1,
        "the device went on announcing itself: {}",
        announcer.answered()
    );
    assert_eq!(
        front.behaviour.handshakes(),
        1,
        "asked at {:?}",
        lock(&front.behaviour.asked)
    );
    // It was the device, and it still takes its passcode.
    block_on_within(
        controller.commission(code(discriminator, PASSCODE), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");
    assert_eq!(front.behaviour.handshakes(), 2);
    stop(&*node);
}

/// An address that does not answer is followed by the next one of the device.
#[test]
fn an_address_that_does_not_answer_is_followed_by_the_next_one() {
    const NODE: NodeId = NodeId::new(0x8207);
    capture();
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    let front = Front::new(
        light.port(),
        &[Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()],
        Behaviour {
            first_is_dead: AtomicBool::new(true),
            ..Behaviour::default()
        },
    );
    let discriminator = identity("announced").discriminator;
    let _announcer = Announcer::new(
        discriminator,
        &front,
        vec![Record {
            instance: 0x8207_0001,
            ipv4: Ipv4Addr::LOCALHOST,
            ipv6: Some(Ipv6Addr::LOCALHOST),
        }],
        Vec::new(),
    );

    block_on_within(
        controller.commission(code(discriminator, PASSCODE), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned at its other address");
    assert_eq!(lock(&front.behaviour.asked).len(), 2);
    assert_eq!(front.behaviour.handshakes(), 1);
    stop(&*node);
}

/// The times of the product: every 5 seconds, for a minute.
#[test]
fn a_busy_device_is_asked_every_five_seconds_for_a_minute() {
    let retry = BusyRetry::default();
    assert_eq!(retry.interval.as_secs(), 5);
    assert_eq!(retry.limit.as_secs(), 60);
}
