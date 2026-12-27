//! Many requests of one peer at the same moment, in process: the node's transport and its
//! door for requests, and a bare node that plays the peers, joined by an in-memory network.
//!
//! The sessions are set up directly on both sides. Behind the door is a handler that keeps
//! the requests of one peer until the test lets them go, as a device does that takes its time.

use std::cell::Cell;
use std::num::NonZeroU8;
use std::rc::Rc;

use embassy_time::{Duration, Timer, with_timeout};
use rs_matter::Matter;
use rs_matter::crypto::test_only_crypto;
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::error::Error;
use rs_matter::im::{ImStatusCode, ImStatusErrorCode, OpCode, StatusResp};
use rs_matter::respond::{ExchangeHandler, Responder};
use rs_matter::tlv::{FromTLV as _, TLVElement};
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::NoNetwork;
use rs_matter::transport::session::{NocCatIds, ReservedSession, SessionMode};
use rs_matter::utils::futures::{Coalesce as _, Either, join, join_array, select, select3};

use crate::access_on_rsmatter::{PEER, Rx, Tx, Wire};
use crate::contract_on_rsmatter::capture;
use crate::matter::new_matter;
use crate::node::block_on;
use crate::respond::{Door, RESPONDERS};

/// The exchanges a session of the node carries. Written out here and not taken from the
/// constant under test.
const EXCHANGES: usize = 16;

/// The peer whose requests are kept, a node of the fabric 1.
const PATIENT: u64 = 0x4601;
/// A peer that is answered at once, a node of the fabric 2.
const OTHER: u64 = 0x4602;

/// What a request is answered with that is beyond the share of its peer.
const BUSY: ImStatusCode = ImStatusCode::Error(ImStatusErrorCode::Busy);

/// How long a scenario may take.
const LIMIT: Duration = Duration::from_secs(60);
/// How long a request may take that has to wait for nobody. It needs a few milliseconds; one
/// that finds no handler comes again after 300 ms and more, for as long as there is none.
const AT_ONCE: Duration = Duration::from_secs(5);

/// The requests of [`PATIENT`] that the handler keeps.
#[derive(Default)]
struct Kept {
    under_way: Cell<usize>,
    served: Cell<usize>,
    let_go: Cell<bool>,
}

impl Kept {
    /// Waits until `count` requests are kept.
    async fn reach(&self, count: usize) {
        while self.under_way.get() < count {
            Timer::after_millis(1).await;
        }
        assert_eq!(self.under_way.get(), count);
    }
}

/// Answers every request with success, those of [`PATIENT`] once they are let go.
struct Device<'a> {
    node: &'a Matter<'a>,
    kept: &'a Kept,
}

impl ExchangeHandler for Device<'_> {
    async fn handle(&self, mut exchange: Exchange<'_>) -> Result<(), Error> {
        exchange.recv().await?;
        let session = exchange.id().session_id();
        let peer = self
            .node
            .with_state(|state| state.sessions.get(session)?.get_peer_node_id());
        if peer == Some(PATIENT) {
            self.kept.under_way.set(self.kept.under_way.get() + 1);
            while !self.kept.let_go.get() {
                Timer::after_millis(1).await;
            }
            self.kept.under_way.set(self.kept.under_way.get() - 1);
            self.kept.served.set(self.kept.served.get() + 1);
        }
        exchange
            .send_with(|_, buffer| {
                StatusResp::write(buffer, ImStatusCode::Success)?;
                Ok(Some(OpCode::StatusResponse.into()))
            })
            .await
    }
}

/// The two ends of the network: the node and its peers.
struct Link<'a> {
    node: &'a Matter<'a>,
    peers: &'a Matter<'a>,
}

impl Link<'_> {
    /// Sets up a session with the number `number` between the node and `peer`, which is on
    /// the fabric `fabric`. Its id at the node and its id at the peer.
    fn session(&self, number: u16, fabric: u8, peer: u64) -> (u32, u32) {
        let open = |matter: &Matter<'_>| {
            let mut session =
                ReservedSession::reserve_now(matter.transport(), test_only_crypto()).unwrap();
            // The ends have the same node id: the keys are empty, and the node id of the
            // sender goes into the nonce.
            session
                .update(
                    peer,
                    peer,
                    number,
                    number,
                    PEER,
                    SessionMode::Case {
                        fab_idx: NonZeroU8::new(fabric).unwrap(),
                        cat_ids: NocCatIds::default(),
                    },
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let id = session.id();
            session.complete();
            id
        };
        (open(self.node), open(self.peers))
    }

    /// Sends a request over the session `session` of a peer and returns the status it is
    /// answered with.
    async fn request(&self, session: u32) -> Result<ImStatusCode, Error> {
        let mut exchange =
            Exchange::initiate_for_session(self.peers.transport(), test_only_crypto(), session)?;
        // An empty structure: the handler does not read it.
        exchange.send(OpCode::ReadRequest, &[0x15, 0x18]).await?;
        let status = {
            let message = exchange.recv().await?;
            assert_eq!(message.meta().proto_opcode, OpCode::StatusResponse as u8);
            StatusResp::from_tlv(&TLVElement::new(message.payload()))?.status
        };
        exchange.acknowledge().await?;
        Ok(status)
    }

    /// Sends `N` requests over `session` at the same moment.
    async fn requests<const N: usize>(&self, session: u32) -> [Option<ImStatusCode>; N] {
        join_array(core::array::from_fn::<_, N, _>(|_| self.request(session)))
            .await
            .map(Result::ok)
    }
}

/// Plays `scenario` against a node.
fn with_node(scenario: impl AsyncFnOnce(&Link<'_>, &Kept)) {
    capture();
    let crypto = test_only_crypto();
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let peers = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5541);
    for matter in [&node, &peers] {
        matter.with_state(|state| {
            for _ in 0..2 {
                state.fabrics.add_with_post_init(|_| Ok(())).unwrap();
            }
        });
    }
    let kept = Kept::default();
    let device = Device {
        node: &node,
        kept: &kept,
    };
    let responder = Responder::new("test", Door::new(&node, &crypto, device), &node, 0);
    let link = Link {
        node: &node,
        peers: &peers,
    };
    let to_node = Rc::new(Wire::default());
    let to_peers = Rc::new(Wire::default());

    let finished = block_on(select(
        with_timeout(LIMIT, scenario(&link, &kept)),
        select3(
            node.run(
                &crypto,
                Tx(Rc::clone(&to_peers)),
                Rx(Rc::clone(&to_node)),
                NoNetwork,
            ),
            peers.run(
                &crypto,
                Tx(Rc::clone(&to_node)),
                Rx(Rc::clone(&to_peers)),
                NoNetwork,
            ),
            responder.run::<RESPONDERS>(),
        )
        .coalesce(),
    ));
    match finished {
        Either::First(played) => played.expect("the scenario ends in time"),
        Either::Second(result) => panic!("a node stopped before the end: {result:?}"),
    }
}

/// A session carries sixteen requests at the same time. One more is not answered while they
/// are under way and costs neither them nor the session anything; it is served as soon as
/// one of them has ended. The log says it once.
#[test]
fn a_request_beyond_the_exchanges_of_a_session_waits_for_its_turn() {
    const NUMBER: u16 = 0x4611;

    let _recording = capture().record();
    with_node(async |link, kept| {
        let (at_node, session) = link.session(NUMBER, 1, PATIENT);
        // The peer of this test has no more exchanges for a session than the node, so the
        // node uses one of its own, as for a report.
        let report =
            Exchange::initiate_for_session(link.node.transport(), test_only_crypto(), at_node)
                .unwrap();

        let last = async {
            kept.reach(EXCHANGES - 1).await;
            link.request(session).await
        };
        let watch = async {
            kept.reach(EXCHANGES - 1).await;
            // Long enough for the first retransmission of the last request.
            Timer::after_millis(600).await;
            kept.reach(EXCHANGES - 1).await;
            kept.let_go.set(true);
        };
        let (answers, (last, ())) = join(
            link.requests::<{ EXCHANGES - 1 }>(session),
            join(last, watch),
        )
        .await;

        assert_eq!(answers, [Some(ImStatusCode::Success); EXCHANGES - 1]);
        assert!(matches!(last, Ok(ImStatusCode::Success)), "{last:?}");
        assert_eq!(kept.served.get(), EXCHANGES);
        assert!(
            link.node
                .with_state(|state| state.sessions.get(at_node).is_some()),
            "the session is gone"
        );
        drop(report);
    });
    let named = format!("[SID:{NUMBER:x},");
    let warnings = capture()
        .lines()
        .iter()
        .filter(|line| line.contains(&named) && line.contains("exchanges are in use"))
        .count();
    assert_eq!(warnings, 1);
}

/// A peer with two sessions asks for more than the node has handlers, and none of its
/// requests is answered for now. The requests beyond its share are told at once that the node
/// is busy, and another peer is answered as if nothing was going on.
#[test]
fn a_peer_with_many_requests_leaves_handlers_to_the_others() {
    const ASKED: usize = 2 * EXCHANGES;
    const { assert!(ASKED > RESPONDERS) };

    with_node(async |link, kept| {
        let (_, first) = link.session(0x4621, 1, PATIENT);
        let (_, second) = link.session(0x4622, 1, PATIENT);
        let (_, other) = link.session(0x4623, 2, OTHER);

        let more = async {
            kept.reach(EXCHANGES).await;
            let refused = with_timeout(AT_ONCE, link.requests::<EXCHANGES>(second))
                .await
                .expect("the requests beyond the share of a peer are answered at once");
            assert_eq!(refused, [Some(BUSY); EXCHANGES]);

            for _ in 0..8 {
                let answer = with_timeout(AT_ONCE, link.request(other))
                    .await
                    .expect("another peer does not wait");
                assert!(matches!(answer, Ok(ImStatusCode::Success)), "{answer:?}");
            }

            kept.reach(EXCHANGES).await;
            kept.let_go.set(true);
        };
        let (answers, ()) = join(link.requests::<EXCHANGES>(first), more).await;
        assert_eq!(answers, [Some(ImStatusCode::Success); EXCHANGES]);

        // The peer has its share again.
        let answer = link.request(second).await;
        assert!(matches!(answer, Ok(ImStatusCode::Success)), "{answer:?}");
        assert_eq!(kept.served.get(), EXCHANGES + 1);
    });
}
