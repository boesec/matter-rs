//! A node beside senders that start sessions and then say nothing, in process: a controller
//! reads from a light and commands it while session starts arrive at the light that nobody
//! follows up, as from a controller that restarts or a phone that leaves the network.
//!
//! The starts are real datagrams on the loopback, each from a socket of its own, so every one
//! comes from another port and they take turns over several addresses.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::DeviceUnderControl;
use matter_rs_engine::{
    CommandId, CommandPath, ConcreteAttributePath, ControllerRunning, MemoryStorage, NodeId,
    Running, Storage, Value, Window,
};
use rs_matter::crypto::{Hash, test_only_crypto};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::transport::proto::sc::{GeneralCode, OpCode, SCStatusCodes};

use crate::contract_on_rsmatter::capture;
use crate::controller_on_rsmatter::{
    COMMISSION_TIMEOUT, Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting, started,
};
use crate::matter::new_matter;
use crate::store::{FacadeKvStore, KeyIndex};

const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);

/// How long the test waits for something that has to happen at all.
const LIMIT: Duration = Duration::from_secs(60);

/// How long the light may take for one request of the controller while the starts arrive.
/// It needs a few milliseconds. A request that meets no free responder is dropped and comes
/// again after the 300 ms and more of its first retransmission; this is far above the
/// first and far below what a light costs that answers only now and then.
const REQUEST_LIMIT: Duration = Duration::from_secs(5);

/// How many starts a second the senders make.
const STARTS_PER_SECOND: u32 = 20;

/// How many sockets of earlier starts stay open, so that the answers to them are counted:
/// those of the last ten seconds and more, which is longer than any answer is repeated.
const OPEN_SOCKETS: usize = 256;

/// What a sender starts.
#[derive(Clone, Copy, Debug)]
enum Start {
    /// A CASE session for a fabric the node does not have.
    UnknownFabric,
    /// A CASE session for the fabric of the node that this random and destination name.
    KnownFabric([u8; 32], [u8; 32]),
    /// A commissioning (PASE).
    Commissioning,
}

impl Start {
    /// The start as a datagram: an unsecured message that opens an exchange and asks for an
    /// acknowledgement, from a node id and with a counter nobody used before.
    fn datagram(self) -> Vec<u8> {
        let (opcode, payload) = match self {
            Self::UnknownFabric => (OpCode::CASESigma1, sigma1(&rand::random(), &rand::random())),
            Self::KnownFabric(random, destination) => {
                (OpCode::CASESigma1, sigma1(&random, &destination))
            }
            Self::Commissioning => (OpCode::PBKDFParamRequest, pbkdf_param_request()),
        };
        let mut datagram = Vec::with_capacity(22 + payload.len());
        // No session, a source node id, no destination.
        datagram.extend_from_slice(&[0x04, 0x00, 0x00, 0x00]);
        datagram.extend_from_slice(&rand::random::<u32>().to_le_bytes());
        datagram.extend_from_slice(&rand::random::<u64>().to_le_bytes());
        // From the initiator, to be acknowledged; the Secure Channel protocol.
        datagram.extend_from_slice(&[0x05, opcode as u8]);
        datagram.extend_from_slice(&rand::random::<u16>().to_le_bytes());
        datagram.extend_from_slice(&[0x00, 0x00]);
        datagram.extend_from_slice(&payload);
        datagram
    }
}

/// The start of a commissioning that nobody follows up, as a datagram.
pub(crate) fn commissioning_start() -> Vec<u8> {
    Start::Commissioning.datagram()
}

/// A public key that is one: the base point of the curve P-256, uncompressed. A node goes on
/// with a session start only when the key in it is a point of the curve.
const PUBLIC_KEY: [u8; 65] = [
    0x04, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63, 0xa4, 0x40,
    0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39, 0x45, 0xd8, 0x98, 0xc2,
    0x96, 0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a, 0x7f, 0x9b, 0x8e, 0xe7, 0xeb, 0x4a, 0x7c, 0x0f, 0x9e,
    0x16, 0x2b, 0xce, 0x33, 0x57, 0x6b, 0x31, 0x5e, 0xce, 0xcb, 0xb6, 0x40, 0x68, 0x37, 0xbf, 0x51,
    0xf5,
];

/// A well-formed Sigma1: a random, a session id, the destination and a public key.
fn sigma1(random: &[u8; 32], destination: &[u8; 32]) -> Vec<u8> {
    let mut tlv = vec![0x15, 0x30, 0x01, 32];
    tlv.extend_from_slice(random);
    tlv.extend_from_slice(&[0x25, 0x02]);
    tlv.extend_from_slice(&rand::random::<u16>().to_le_bytes());
    tlv.extend_from_slice(&[0x30, 0x03, 32]);
    tlv.extend_from_slice(destination);
    tlv.extend_from_slice(&[0x30, 0x04, 65]);
    tlv.extend_from_slice(&PUBLIC_KEY);
    tlv.push(0x18);
    tlv
}

/// A well-formed `PBKDFParamRequest`: a random, a session id, passcode id 0 and no parameters.
fn pbkdf_param_request() -> Vec<u8> {
    let mut tlv = vec![0x15, 0x30, 0x01, 32];
    tlv.extend_from_slice(&rand::random::<[u8; 32]>());
    tlv.extend_from_slice(&[0x25, 0x02]);
    tlv.extend_from_slice(&rand::random::<u16>().to_le_bytes());
    tlv.extend_from_slice(&[0x24, 0x03, 0x00, 0x28, 0x04, 0x18]);
    tlv
}

/// What the node answered a start with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// A status report with this general and protocol code.
    Status(u16, u16),
    /// Another message of the Secure Channel, by its opcode.
    Message(u8),
    /// Something that is no unsecured Secure Channel message.
    Unreadable,
}

impl Answer {
    const NO_SHARED_TRUST_ROOTS: Self = Self::Status(
        GeneralCode::Failure as u16,
        SCStatusCodes::NoSharedTrustRoots as u16,
    );
    const BUSY: Self = Self::Status(GeneralCode::Busy as u16, SCStatusCodes::Busy as u16);
    const SIGMA2: Self = Self::Message(OpCode::CASESigma2 as u8);
    /// An acknowledgement and nothing else, which is no answer.
    const ACKNOWLEDGEMENT: Self = Self::Message(OpCode::MRPStandAloneAck as u8);

    /// Reads a datagram of the node: what it is, whether it acknowledges the start and
    /// whether it asks for an acknowledgement itself.
    fn read(datagram: &[u8]) -> (Self, bool, bool) {
        let unreadable = (Self::Unreadable, false, false);
        let Some(&flags) = datagram.first() else {
            return unreadable;
        };
        // The message header: flags, session id, security flags, counter, then the node ids.
        let source = if flags & 0x04 == 0 { 0 } else { 8 };
        let destination = match flags & 0x03 {
            1 => 8,
            2 => 2,
            _ => 0,
        };
        let Some(protocol) = datagram.get(8 + source + destination..) else {
            return unreadable;
        };
        // The protocol header: exchange flags, opcode, exchange id, protocol id, and the
        // acknowledged counter when the message acknowledges one.
        let [exchange, opcode, _, _, 0, 0, payload @ ..] = protocol else {
            return unreadable;
        };
        let (acknowledges, wants_acknowledgement) = (exchange & 0x02 != 0, exchange & 0x04 != 0);
        let payload = payload
            .get(if acknowledges { 4 } else { 0 }..)
            .unwrap_or(&[]);
        let answer = match payload {
            [
                general_low,
                general_high,
                _,
                _,
                _,
                _,
                code_low,
                code_high,
                ..,
            ] if *opcode == OpCode::StatusReport as u8 => Self::Status(
                u16::from_le_bytes([*general_low, *general_high]),
                u16::from_le_bytes([*code_low, *code_high]),
            ),
            _ => Self::Message(*opcode),
        };
        (answer, acknowledges, wants_acknowledgement)
    }
}

/// What the node sent the senders.
#[derive(Default, Debug)]
struct Heard {
    /// The answers to the starts, each once for its start.
    answers: Vec<Answer>,
    /// How many of those acknowledged the start.
    acknowledging: usize,
    /// How many datagrams asked for an acknowledgement.
    wanting_acknowledgement: usize,
    /// How many times an answer came again for its start: retransmissions.
    repeated: usize,
}

/// Senders that start sessions with a node and never say anything again, until this is
/// dropped.
struct Silent {
    stop: Arc<AtomicBool>,
    heard: Arc<Mutex<Heard>>,
    sender: Option<JoinHandle<()>>,
}

impl Silent {
    /// Starts `start` at the node on `port`, [`STARTS_PER_SECOND`] times a second.
    fn starting(start: Start, port: u16) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let heard = Arc::new(Mutex::new(Heard::default()));
        let sender = {
            let (stop, heard) = (Arc::clone(&stop), Arc::clone(&heard));
            thread::Builder::new()
                .name(String::from("silent"))
                .spawn(move || Self::send(start, port, &stop, &heard))
                .expect("the sender thread starts")
        };
        Self {
            stop,
            heard,
            sender: Some(sender),
        }
    }

    fn send(start: Start, port: u16, stop: &AtomicBool, heard: &Mutex<Heard>) {
        let node = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let pause = Duration::from_secs(1) / STARTS_PER_SECOND;
        // The sockets of the latest starts, each with what the node answered it.
        let mut open: VecDeque<(UdpSocket, Vec<Answer>)> = VecDeque::new();
        let mut sent: u8 = 0;
        while !stop.load(Ordering::SeqCst) {
            // Every start from another port, and from one of eight addresses in turn.
            let from = Ipv4Addr::new(127, 0, 0, 1 + sent % 8);
            sent = sent.wrapping_add(1);
            if let Ok(socket) = UdpSocket::bind((from, 0))
                && socket.set_nonblocking(true).is_ok()
                && socket.send_to(&start.datagram(), node).is_ok()
            {
                open.push_back((socket, Vec::new()));
            }
            if open.len() > OPEN_SOCKETS {
                open.pop_front();
            }
            // The answers are read and counted, and never acknowledged.
            let mut buffer = [0_u8; 1500];
            for (socket, answered) in &mut open {
                while let Ok((length, _)) = socket.recv_from(&mut buffer) {
                    let (answer, acknowledges, wants_acknowledgement) =
                        Answer::read(&buffer[..length]);
                    let mut heard = heard.lock().unwrap_or_else(PoisonError::into_inner);
                    heard.wanting_acknowledgement += usize::from(wants_acknowledgement);
                    if answer == Answer::ACKNOWLEDGEMENT {
                        continue;
                    }
                    if answered.contains(&answer) {
                        heard.repeated += 1;
                    } else {
                        answered.push(answer);
                        heard.answers.push(answer);
                        heard.acknowledging += usize::from(acknowledges);
                    }
                }
            }
            thread::sleep(pause);
        }
    }

    fn heard(&self) -> std::sync::MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many of the starts the node has answered, with `answer` or, without one, at all.
    fn answered(&self, answer: Option<Answer>) -> usize {
        let heard = self.heard();
        heard
            .answers
            .iter()
            .filter(|heard| answer.is_none_or(|answer| **heard == answer))
            .count()
    }

    /// Waits until the node has answered `more` starts beyond those it has answered: with
    /// `answer` or, without one, at all.
    fn wait_for(&self, more: usize, answer: Option<Answer>) {
        let target = self.answered(answer) + more;
        let deadline = Instant::now() + LIMIT;
        while self.answered(answer) < target {
            assert!(
                Instant::now() < deadline,
                "the node did not answer {target} session starts with {answer:?}: {:?}",
                self.heard()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Silent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(sender) = self.sender.take() {
            let _ = sender.join();
        }
    }
}

/// The controller switches the light and reads the value back, `rounds` times, and every
/// request is answered within [`REQUEST_LIMIT`].
fn switch_and_read(controller: &dyn ControllerRunning, node: NodeId, rounds: usize) {
    let mut longest = Duration::ZERO;
    let mut on = false;
    for _ in 0..rounds {
        on = !on;
        let command = if on { ON } else { OFF };
        let asked = Instant::now();
        let result = block_on_within(
            controller.invoke(
                node,
                CommandPath::new(LIGHT, ON_OFF, command),
                Value::Null,
                None,
            ),
            LIMIT,
        )
        .expect("the light takes the command");
        assert!(result.is_success(), "{result:?}");
        longest = longest.max(asked.elapsed());

        let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
        let asked = Instant::now();
        let reports = block_on_within(controller.read(node, vec![path.into()]), LIMIT)
            .expect("the light answers the read");
        let values: Vec<_> = reports.iter().map(|report| report.value()).collect();
        assert_eq!(values, [Some(&Value::Bool(on))]);
        longest = longest.max(asked.elapsed());
    }
    assert!(
        longest < REQUEST_LIMIT,
        "a request took {longest:?} while session starts went unacknowledged"
    );
}

/// A controller with a light on `storage` that is commissioned to it as `node`.
fn commissioned(
    fixture: &Fixture,
    node: NodeId,
    storage: Arc<dyn Storage>,
) -> (Box<dyn Running>, Box<dyn ControllerRunning>, Light) {
    let (running, controller) = started(fixture, Arc::new(MemoryStorage::new()));
    let light = Light::on_one_port(storage);
    block_on_within(
        controller.commission(light.pairing_target(), node, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");
    switch_and_read(&*controller, node, 1);
    (running, controller, light)
}

/// The destination identifier that, with `random`, names the node of the first fabric in
/// `storage`; `None` while the storage holds no fabric.
fn destination(storage: &Arc<dyn Storage>, random: &[u8; 32]) -> Option<[u8; 32]> {
    let crypto = test_only_crypto();
    // A node object only for its fabric table; it never runs.
    let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(storage)).ok()?);
    matter.with_state(|state| {
        state
            .fabrics
            .load_persist(
                FacadeKvStore::new(Arc::clone(storage), index),
                &mut vec![0_u8; 32 * 1024],
            )
            .ok()?;
        let fabric = state.fabrics.iter().next()?;
        let mut identifier = Hash::new();
        fabric
            .compute_dest_id(&crypto, random, fabric.node_id(), &mut identifier)
            .ok()?;
        Some(*identifier.access())
    })
}

/// Session starts for a fabric the light does not have, from senders that never acknowledge
/// its refusal, do not keep the light from answering its controller. Each of them is refused
/// in one message that acknowledges the start, asks for no acknowledgement and is never
/// repeated.
#[test]
fn a_controller_is_answered_while_starts_for_an_unknown_fabric_go_unacknowledged() {
    const NODE: NodeId = NodeId::new(0x7301);

    capture();
    let fixture = Fixture::new();
    let (_node, controller, light) = commissioned(&fixture, NODE, Arc::new(MemoryStorage::new()));

    let silent = Silent::starting(Start::UnknownFabric, light.port());
    // Far more starts than the light has responders, and each of them refused.
    silent.wait_for(32, Some(Answer::NO_SHARED_TRUST_ROOTS));
    switch_and_read(&*controller, NODE, 10);
    // The starts went on to the end.
    silent.wait_for(1, Some(Answer::NO_SHARED_TRUST_ROOTS));

    let heard = silent.heard();
    assert!(
        heard
            .answers
            .iter()
            .all(|answer| *answer == Answer::NO_SHARED_TRUST_ROOTS),
        "{heard:?}"
    );
    assert_eq!(heard.acknowledging, heard.answers.len(), "{heard:?}");
    assert_eq!(heard.wanting_acknowledgement, 0, "{heard:?}");
    assert_eq!(heard.repeated, 0, "{heard:?}");
}

/// Session starts for the light's own fabric that are given up after the light's answer,
/// as by a controller that restarts in the middle, do not keep the light from answering its
/// controller either: only so many are under way at a time, the others are asked to come
/// again.
#[test]
fn a_controller_is_answered_while_starts_for_its_fabric_are_given_up() {
    const NODE: NodeId = NodeId::new(0x7302);

    capture();
    let fixture = Fixture::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let (_node, controller, light) = commissioned(&fixture, NODE, Arc::clone(&storage));
    let random = rand::random();
    let deadline = Instant::now() + LIMIT;
    let destination = loop {
        // The light stores its fabric a moment after it is commissioned.
        if let Some(destination) = destination(&storage, &random) {
            break destination;
        }
        assert!(Instant::now() < deadline, "the light stored no fabric");
        thread::sleep(Duration::from_millis(10));
    };

    let silent = Silent::starting(Start::KnownFabric(random, destination), light.port());
    // The light goes on with some of them, and has no place for more.
    silent.wait_for(1, Some(Answer::SIGMA2));
    silent.wait_for(32, Some(Answer::BUSY));
    switch_and_read(&*controller, NODE, 10);
    silent.wait_for(1, Some(Answer::BUSY));

    let heard = silent.heard();
    assert!(
        heard
            .answers
            .iter()
            .all(|answer| [Answer::SIGMA2, Answer::BUSY].contains(answer)),
        "{heard:?}"
    );
}

/// The same for commissioning starts while the light's commissioning window is open.
#[test]
fn a_controller_is_answered_while_commissioning_starts_go_unacknowledged() {
    const NODE: NodeId = NodeId::new(0x7303);

    capture();
    let fixture = Fixture::new();
    let (_node, controller, light) = commissioned(&fixture, NODE, Arc::new(MemoryStorage::new()));
    block_on_within(
        light
            .node()
            .open_commissioning_window(Window::Basic, Duration::from_secs(600)),
        LIMIT,
    )
    .expect("the light opens its window");

    let silent = Silent::starting(Start::Commissioning, light.port());
    silent.wait_for(32, None);
    switch_and_read(&*controller, NODE, 10);
    silent.wait_for(1, None);
}
