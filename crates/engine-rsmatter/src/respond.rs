//! What the node does with a request that opens an exchange: session starts go through a
//! door of their own, so that they cannot keep the node from answering the peers it already
//! has sessions with, and no peer with a session keeps it from answering the others.
//!
//! rs-matter answers every new exchange with one of a fixed number of handlers, and a
//! handler stays with its exchange until the peer has acknowledged the last message or all
//! retransmissions of it have run out, which takes several seconds. A request that finds no
//! free handler is dropped for its sender to retransmit. A session start is the one request
//! anybody on the network can make, and whoever makes it and then says nothing (a controller
//! that restarts, a phone that leaves the Wi-Fi, a device of a fabric the node left) holds a
//! handler that long. A few of those a second used to hold all of them, and the node
//! answered nobody.
//!
//! A peer with a session can do the same: a controller that shows many devices reads them all
//! at once, and one that disappears in the middle holds a handler for each of its requests.
//!
//! Three things keep that from happening:
//!
//! - A CASE start for a fabric the node is not on is refused here, in one message nobody
//!   waits for. The refusal acknowledges the start and asks for no acknowledgement itself:
//!   when it is lost, the sender repeats its start and is refused again. No session is
//!   reserved for such a start either, so it pushes no session of a real peer out of a full
//!   table.
//! - Of the starts that go on to rs-matter (CASE for one of the node's fabrics, PASE), only
//!   so many are under way at the same time that [`RESERVED`] handlers are left for
//!   everything else. A start beyond that is answered "busy, come again", which is what the
//!   reference implementation of Matter answers while it is at a session start
//!   (<https://github.com/project-chip/connectedhomeip/blob/master/src/protocols/secure_channel/CASEServer.cpp>).
//!   That answer is not acknowledged either.
//! - One peer has at most [`PEER_REQUESTS`] requests under way at the same time, over all its
//!   sessions: as many as one session carries, so only a peer with several sessions ever
//!   meets the limit. A request beyond it is answered with the status `Busy` of the
//!   Interaction Model, which nobody waits for. With all of those and all session starts
//!   under way, [`RESERVED`] handlers are left for the other peers.

use core::cell::{Cell, RefCell};

use rs_matter::Matter;
use rs_matter::crypto::Crypto;
use rs_matter::error::Error;
use rs_matter::im::{
    ImStatusErrorCode, OpCode as ImOpCode, PROTO_ID_INTERACTION_MODEL, StatusResp,
};
use rs_matter::respond::ExchangeHandler;
use rs_matter::sc::busy::BusySecureChannel;
use rs_matter::tlv::TLVElement;
use rs_matter::transport::exchange::{Exchange, MessageMeta};
use rs_matter::transport::proto::sc::{OpCode, PROTO_ID_SECURE_CHANNEL, SCStatusCodes};
use rs_matter::transport::session::{MAX_EXCHANGES, SessionMode};

/// How many requests the node answers at the same time.
///
/// A handler stays with its request until the peer has acknowledged the answer. A peer that
/// disappears in the middle (a phone that leaves the Wi-Fi) holds the handlers of the
/// requests it had under way until their retransmissions have run out, for up to seven
/// seconds. So there are handlers for all requests of one such peer, for the session starts,
/// and for everybody else.
pub(crate) const RESPONDERS: usize = PEER_REQUESTS + STARTS + RESERVED;

/// How many requests of one peer are under way at the same time, over all its sessions.
pub(crate) const PEER_REQUESTS: usize = 16;

/// How many session starts are under way at the same time.
const STARTS: usize = 4;

/// How many of the [`RESPONDERS`] neither the session starts nor any single peer ever get:
/// they answer the other peers that have a session, whatever arrives.
const RESERVED: usize = 4;

// A peer with one session is limited by its exchanges alone and never told that the node is
// busy.
const _: () = assert!(PEER_REQUESTS >= MAX_EXCHANGES && RESERVED > 0 && STARTS > 0);

/// The handler of the node's responders: `inner` behind the door for session starts.
pub(crate) struct Door<'a, C, H> {
    matter: &'a Matter<'a>,
    crypto: C,
    inner: H,
    /// How many session starts `inner` is handling.
    starts: Cell<usize>,
    /// The requests of the peers that `inner` is handling.
    requests: Requests,
}

impl<'a, C, H> Door<'a, C, H> {
    pub(crate) const fn new(matter: &'a Matter<'a>, crypto: C, inner: H) -> Self {
        Self {
            matter,
            crypto,
            inner,
            starts: Cell::new(0),
            requests: Requests::new(),
        }
    }
}

/// One of the [`STARTS`] places, given back when it is dropped.
struct Place<'a>(&'a Cell<usize>);

impl<'a> Place<'a> {
    fn take(starts: &'a Cell<usize>) -> Option<Self> {
        (starts.get() < STARTS).then(|| {
            starts.set(starts.get() + 1);
            Self(starts)
        })
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// Who a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Peer {
    /// A node of the fabric with this index, over any of its sessions.
    Node(u8, u64),
    /// A peer that is no node of a fabric yet, by its one session.
    Session(u32),
}

/// The requests under way: for each its peer. There are never more than [`RESPONDERS`].
struct Requests {
    peers: RefCell<Vec<Peer>>,
    /// The peer the log named last for having too many: once until it has none under way.
    named: Cell<Option<Peer>>,
}

impl Requests {
    const fn new() -> Self {
        Self {
            peers: RefCell::new(Vec::new()),
            named: Cell::new(None),
        }
    }

    fn of(&self, peer: Peer) -> usize {
        self.peers
            .borrow()
            .iter()
            .filter(|other| **other == peer)
            .count()
    }

    /// One of the [`PEER_REQUESTS`] places of `peer`; `None` when it has them all.
    fn take(&self, peer: Peer) -> Option<Request<'_>> {
        (self.of(peer) < PEER_REQUESTS).then(|| {
            self.peers.borrow_mut().push(peer);
            Request {
                requests: self,
                peer,
            }
        })
    }

    /// Whether the log is to name `peer` for having too many requests under way.
    fn names(&self, peer: Peer) -> bool {
        self.named.replace(Some(peer)) != Some(peer)
    }
}

/// A place of a peer in [`Requests`], given back when it is dropped.
struct Request<'a> {
    requests: &'a Requests,
    peer: Peer,
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        let mut peers = self.requests.peers.borrow_mut();
        if let Some(index) = peers.iter().position(|peer| *peer == self.peer) {
            peers.swap_remove(index);
        }
        if !peers.contains(&self.peer) && self.requests.named.get() == Some(self.peer) {
            self.requests.named.set(None);
        }
    }
}

/// What a session start asks for.
#[derive(Debug, PartialEq, Eq)]
enum Start<'a> {
    /// A CASE session with the node that this random and destination identifier name.
    Case {
        random: &'a [u8],
        destination: &'a [u8],
    },
    /// Anything else rs-matter looks at itself: a PASE session, a CASE session that is
    /// resumed, a start that cannot be read.
    Other,
}

impl<'a> Start<'a> {
    /// Reads a session start; `None` for a message that starts no session.
    fn read(protocol: u16, opcode: u8, payload: &'a [u8]) -> Option<Self> {
        if protocol != PROTO_ID_SECURE_CHANNEL {
            return None;
        }
        if opcode == OpCode::PBKDFParamRequest as u8 {
            Some(Self::Other)
        } else if opcode == OpCode::CASESigma1 as u8 {
            Some(Self::sigma1(payload).unwrap_or(Self::Other))
        } else {
            None
        }
    }

    /// The random and the destination of a Sigma1 that asks for a new session. `None` for
    /// one that resumes a session, which is found by its resumption identifier, and for one
    /// that cannot be read.
    fn sigma1(payload: &'a [u8]) -> Option<Self> {
        let fields = TLVElement::new(payload).structure().ok()?;
        let random = fields.ctx(1).ok()?.str().ok()?;
        let destination = fields.ctx(3).ok()?.str().ok()?;
        // Read to the end: a field that cannot be read is no reason to refuse here.
        for field in fields.iter() {
            if matches!(field.ok()?.try_ctx().ok()?, Some(6 | 7)) {
                return None;
            }
        }
        Some(Self::Case {
            random,
            destination,
        })
    }
}

impl<C: Crypto, H> Door<'_, C, H> {
    /// Whether the node is the one a Sigma1 names: the node of one of its fabrics.
    fn is_named(&self, random: &[u8], destination: &[u8]) -> bool {
        self.matter.with_state(|state| {
            state
                .fabrics
                .get_by_dest_id(&self.crypto, random, destination)
                .is_some()
        })
    }
}

impl<C, H: ExchangeHandler> Door<'_, C, H> {
    /// The peer at the other end of `exchange`. `None` for a message to a group, which nobody
    /// waits for, and when the session is gone.
    fn peer(&self, exchange: &Exchange<'_>) -> Option<Peer> {
        let id = exchange.id().session_id();
        self.matter.with_state(|state| {
            let session = state.sessions.get(id)?;
            match (session.get_session_mode(), session.get_peer_node_id()) {
                (SessionMode::Case { fab_idx, .. }, Some(node)) => {
                    Some(Peer::Node(fab_idx.get(), node))
                }
                (SessionMode::Group { .. }, _) => None,
                _ => Some(Peer::Session(id)),
            }
        })
    }

    /// Handles a request of the Interaction Model, unless its peer has too many under way.
    async fn request(&self, mut exchange: Exchange<'_>) -> Result<(), Error> {
        let Some(peer) = self.peer(&exchange) else {
            return self.inner.handle(exchange).await;
        };
        let Some(_request) = self.requests.take(peer) else {
            if self.requests.names(peer) {
                log::warn!(
                    "a peer has {PEER_REQUESTS} requests under way: further ones are answered busy"
                );
            }
            return exchange
                .send_with(|_, buffer| {
                    StatusResp::write(buffer, ImStatusErrorCode::Busy.into())?;
                    let meta: MessageMeta = ImOpCode::StatusResponse.into();
                    // Nobody waits for an acknowledgement of it.
                    Ok(Some(meta.reliable(false)))
                })
                .await;
        };
        self.inner.handle(exchange).await
    }
}

impl<C: Crypto, H: ExchangeHandler> ExchangeHandler for Door<'_, C, H> {
    async fn handle(&self, mut exchange: Exchange<'_>) -> Result<(), Error> {
        let message = exchange.recv_fetch().await?;
        let meta = message.meta();
        if meta.proto_id == PROTO_ID_INTERACTION_MODEL {
            return self.request(exchange).await;
        }
        let stranger = match Start::read(meta.proto_id, meta.proto_opcode, message.payload()) {
            Some(Start::Case {
                random,
                destination,
            }) => Some(!self.is_named(random, destination)),
            Some(Start::Other) => Some(false),
            None => None,
        };
        let Some(stranger) = stranger else {
            return self.inner.handle(exchange).await;
        };
        if stranger {
            log::debug!("a session start for a fabric the node is not on is refused");
            return exchange
                .send_with(|_, buffer| {
                    SCStatusCodes::NoSharedTrustRoots
                        .as_report(&[])
                        .write(buffer)?;
                    // Nobody waits for an acknowledgement of it.
                    Ok(Some(OpCode::StatusReport.meta().reliable(false)))
                })
                .await;
        }
        let Some(_place) = Place::take(&self.starts) else {
            log::warn!("{STARTS} session starts are under way: one more is asked to come again");
            return BusySecureChannel::new().handle(exchange).await;
        };
        self.inner.handle(exchange).await
    }
}

/// Feeds `data` to the reader of session starts, as what anybody on the network sends the
/// node: a protocol, an opcode and a payload. For the fuzz target `session_start`.
#[doc(hidden)]
pub fn fuzz_session_start(data: &[u8]) {
    let (head, payload) = data.split_at(data.len().min(3));
    if let [low, high, opcode] = *head {
        let _ = Start::read(u16::from_le_bytes([low, high]), opcode, payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Sigma1 with a random of ones, a destination of twos and `more` after its public key.
    fn sigma1(more: &[u8]) -> Vec<u8> {
        let mut tlv = vec![0x15, 0x30, 0x01, 32];
        tlv.extend_from_slice(&[1; 32]);
        tlv.extend_from_slice(&[0x25, 0x02, 0x34, 0x12, 0x30, 0x03, 32]);
        tlv.extend_from_slice(&[2; 32]);
        tlv.extend_from_slice(&[0x30, 0x04, 65]);
        tlv.extend_from_slice(&[4; 65]);
        tlv.extend_from_slice(more);
        tlv.push(0x18);
        tlv
    }

    const SIGMA1: u8 = OpCode::CASESigma1 as u8;

    #[test]
    fn a_sigma1_for_a_new_session_names_its_destination() {
        assert_eq!(
            Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &sigma1(&[])),
            Some(Start::Case {
                random: &[1; 32],
                destination: &[2; 32],
            })
        );
        // Session parameters after the public key change nothing.
        let parameters = [0x35, 0x05, 0x25, 0x01, 0xf4, 0x01, 0x18];
        assert!(matches!(
            Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &sigma1(&parameters)),
            Some(Start::Case { .. })
        ));
    }

    #[test]
    fn a_sigma1_that_resumes_a_session_is_left_to_the_engine() {
        let mut resumption = vec![0x30, 0x06, 16];
        resumption.extend_from_slice(&[6; 16]);
        resumption.extend_from_slice(&[0x30, 0x07, 16]);
        resumption.extend_from_slice(&[7; 16]);
        assert_eq!(
            Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &sigma1(&resumption)),
            Some(Start::Other)
        );
        // One of the two fields alone is malformed, which the engine says.
        assert_eq!(
            Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &sigma1(&resumption[..19])),
            Some(Start::Other)
        );
    }

    #[test]
    fn a_sigma1_that_is_cut_short_is_never_misread() {
        let whole = sigma1(&[]);
        // The random, the session id and the destination end after 75 bytes.
        for cut in 0..whole.len() {
            let read = Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &whole[..cut]);
            let named = Some(Start::Case {
                random: &[1; 32],
                destination: &[2; 32],
            });
            assert!(
                read == Some(Start::Other) || (cut >= 75 && read == named),
                "cut after {cut} bytes: {read:?}"
            );
        }
        // A destination that is no string.
        let mut wrong = whole.clone();
        wrong[40] = 0x24;
        assert_eq!(
            Start::read(PROTO_ID_SECURE_CHANNEL, SIGMA1, &wrong),
            Some(Start::Other)
        );
    }

    #[test]
    fn a_commissioning_start_is_a_session_start() {
        assert_eq!(
            Start::read(
                PROTO_ID_SECURE_CHANNEL,
                OpCode::PBKDFParamRequest as u8,
                &[]
            ),
            Some(Start::Other)
        );
    }

    #[test]
    fn other_messages_start_no_session() {
        // A read request of the Interaction Model, whose opcode is that of nothing here.
        assert_eq!(Start::read(0x0001, 0x02, &[]), None);
        // An Interaction Model message with the opcode of a Sigma1.
        assert_eq!(Start::read(0x0001, SIGMA1, &sigma1(&[])), None);
        for opcode in [
            OpCode::MRPStandAloneAck,
            OpCode::CASESigma3,
            OpCode::StatusReport,
            OpCode::PASEPake1,
        ] {
            assert_eq!(
                Start::read(PROTO_ID_SECURE_CHANNEL, opcode as u8, &sigma1(&[])),
                None
            );
        }
    }

    #[test]
    fn the_places_for_session_starts_are_given_back() {
        let starts = Cell::new(0);
        let taken: Vec<_> = (0..STARTS).map(|_| Place::take(&starts)).collect();
        assert!(taken.iter().all(Option::is_some));
        assert!(Place::take(&starts).is_none());
        drop(taken);
        assert_eq!(starts.get(), 0);
        assert!(Place::take(&starts).is_some());
    }

    #[test]
    fn a_peer_has_so_many_requests_under_way_whatever_the_others_have() {
        let requests = Requests::new();
        let (one, other) = (Peer::Node(1, 7), Peer::Node(2, 7));
        let mut taken: Vec<_> = (0..PEER_REQUESTS).map(|_| requests.take(one)).collect();
        assert!(taken.iter().all(Option::is_some));
        assert!(requests.take(one).is_none());
        for peer in [other, Peer::Node(1, 8), Peer::Session(7)] {
            assert!(requests.take(peer).is_some(), "{peer:?}");
        }

        taken.pop();
        assert_eq!(requests.of(one), PEER_REQUESTS - 1);
        assert!(requests.take(one).is_some());
        drop(taken);
        assert_eq!(requests.of(one), 0);
        assert!(requests.peers.borrow().is_empty());
    }

    #[test]
    fn a_peer_with_too_many_requests_is_named_once() {
        let requests = Requests::new();
        let (one, other) = (Peer::Node(1, 7), Peer::Node(2, 7));
        let first = requests.take(one);
        let second = requests.take(one);
        assert!(requests.names(one));
        assert!(!requests.names(one));
        drop(first);
        assert!(!requests.names(one));
        // It had none under way in between.
        drop(second);
        drop(requests.take(one));
        assert!(requests.names(one));
        assert!(requests.names(other));
    }

    #[test]
    fn the_fuzz_entry_takes_any_input() {
        fuzz_session_start(&[]);
        fuzz_session_start(&[0, 0]);
        let mut start = vec![0, 0, SIGMA1];
        start.extend_from_slice(&sigma1(&[]));
        fuzz_session_start(&start);
    }
}
