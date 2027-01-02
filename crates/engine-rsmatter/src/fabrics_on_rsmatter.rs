//! How many ecosystems fit into the node's fabric table, in process: the engine's node and a
//! bare node that plays the ecosystems, joined by an in-memory network.
//!
//! The commands of a commissioning travel as real invokes through rs-matter's transport and
//! its own handlers, and the node keeps its state in a storage as a running one does. Only the
//! handshakes are left out: both sides set up the sessions directly. An ecosystem has the node
//! id its fabric names as its administrator.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, poll_fn};
use std::num::NonZeroU8;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use embassy_time::{Timer, with_timeout};
use matter_rs_engine::{EndpointId, MemoryStorage, Storage};
use rs_matter::Matter;
use rs_matter::cert::r#gen::{VALID_FOREVER, Validity};
use rs_matter::crypto::{
    CanonAeadKeyRef, CanonPkcSecretKey, Crypto, SecretKey as _, SigningSecretKey as _,
    test_only_crypto,
};
use rs_matter::dm::clusters::decl::general_commissioning::{
    CommissioningErrorEnum, GeneralCommissioningClient as _,
};
use rs_matter::dm::clusters::decl::operational_credentials::{
    NodeOperationalCertStatusEnum, OperationalCredentialsClient as _,
};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
use rs_matter::dm::networks::SysNetifs;
use rs_matter::error::Error;
use rs_matter::im::{
    AttrPath, GenericPath, ImClient as _, ImStatusCode, InteractionModel, InteractionModelState,
    OpCode, ReportDataResp, StatusResp, SubscribeOutcome,
};
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::persist::PERSISTENT_SUBSCRIPTIONS_START;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::case::CaseInitiator;
use rs_matter::sc::pase::CommWindowState;
use rs_matter::tlv::{FromTLV as _, OctetStr, TLVElement};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::{BtAddr, NoNetwork};
use rs_matter::transport::session::{NocCatIds, ReservedSession, SessionMode};
use rs_matter::utils::futures::{Coalesce as _, Either, select, select3};

use crate::access_on_rsmatter::{PEER, Rx, Tx, Wire};
use crate::channel::Shared;
use crate::clock::HostClock;
use crate::clock::simulated::{DAY, SimulatedClock, after_build};
use crate::contract_on_rsmatter::{capture, install_fabric};
use crate::handler::{DynamicHandler, TableMetadata};
use crate::matter::new_matter;
use crate::node::{KeepCommissionable, block_on};
use crate::store::{FacadeKvStore, KEY_PREFIX, KeyIndex};
use crate::table::Table;

/// The fabrics a node of this crate takes, its own controller's included. Written out here and
/// not taken from the constant under test.
const FABRICS: u8 = 16;
/// The fabrics and the subscriptions a node took before that.
const OLD_FABRICS: u8 = 5;
const OLD_SUBSCRIPTIONS: u8 = 15;
/// The state such a node left, with every place in use.
const OLD_STATE: &str = include_str!("../tests/vectors/state-five-fabrics.txt");

/// The identity protection key every ecosystem hands out.
const IPK: [u8; 16] = [0x5A; 16];
const VENDOR_ID: u16 = 0xFFF1;
/// How long a scenario may take.
const LIMIT: embassy_time::Duration = embassy_time::Duration::from_secs(60);

const OPERATIONAL_CREDENTIALS: u32 = 0x003E;
const COMMISSIONED_FABRICS: u32 = 0x0003;

/// The id the administrator of fabric `fabric_id` has on it, and the node as well.
fn node_id(fabric_id: u64) -> u64 {
    0x1000 + fabric_id
}

/// The two ends of the network: the engine's node and the ecosystems.
struct Link<'a> {
    node: &'a Matter<'a>,
    ecosystems: &'a Matter<'a>,
    sessions: Cell<u16>,
}

/// What a node answered to an attempt to add one more fabric.
struct Answer {
    /// The answer to `AddTrustedRootCertificate`.
    root: Result<(), Error>,
    /// The answer to `AddNOC`.
    noc: NodeOperationalCertStatusEnum,
    /// The index the node gave the fabric.
    index: Option<u8>,
}

impl Link<'_> {
    /// Sets up the session `mode` on both sides, between two nodes with the id `id`.
    fn session(&self, mode: &SessionMode, id: u64) -> u32 {
        let number = self.sessions.get() + 1;
        self.sessions.set(number);
        let open = |matter: &Matter<'_>| {
            let mut session =
                ReservedSession::reserve_now(matter.transport(), test_only_crypto()).unwrap();
            session
                .update(
                    id,
                    id,
                    number,
                    number,
                    PEER,
                    mode.clone(),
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
        open(self.node);
        open(self.ecosystems)
    }

    /// The session a commissioner has once it knows the passcode.
    fn passcode_session(&self) -> u32 {
        self.session(&SessionMode::Pase { fab_idx: 0 }, 0)
    }

    /// The session of the administrator of fabric `fabric_id`, which has `index` on the node.
    fn operational_session(&self, index: u8, fabric_id: u64) -> u32 {
        let mode = SessionMode::Case {
            fab_idx: NonZeroU8::new(index).unwrap(),
            cat_ids: NocCatIds::default(),
        };
        self.session(&mode, node_id(fabric_id))
    }

    fn exchange(&self, session: u32) -> Result<Exchange<'_>, Error> {
        Exchange::initiate_for_session(self.ecosystems.transport(), test_only_crypto(), session)
    }

    /// Arms the fail-safe over `session`, or gives it up with 0 seconds.
    async fn arm(&self, session: u32, seconds: u16) -> Result<(), Error> {
        let handle = self
            .exchange(session)?
            .general_commissioning()
            .arm_fail_safe(ROOT_ENDPOINT_ID, |request| {
                request.expiry_length_seconds(seconds)?.breadcrumb(0)?.end()
            })
            .await?;
        assert_eq!(handle.response()?.error_code()?, CommissioningErrorEnum::OK);
        handle.complete().await
    }

    /// Adds the fabric `fabric_id` over `session`, up to the answer to `AddNOC`.
    async fn add_fabric(&self, session: u32, fabric_id: u64) -> Result<Answer, Error> {
        let crypto = test_only_crypto();
        self.arm(session, 60).await?;

        let mut rcac_buffer = [0_u8; 1024];
        let mut roots = RcacGenerator::new(&mut rcac_buffer);
        let (root_key, rcac): (CanonPkcSecretKey, &[u8]) =
            roots.generate(&crypto, fabric_id, VALID_FOREVER)?;
        let mut noc_buffer = [0_u8; 1024];
        let mut nocs = NocGenerator::create(root_key.reference(), rcac, &[], &mut noc_buffer)?;

        let nonce = [7_u8; 32];
        let handle = self
            .exchange(session)?
            .operational_credentials()
            .csr_request(ROOT_ENDPOINT_ID, |request| {
                request
                    .csr_nonce(OctetStr::new(&nonce))?
                    .is_for_update_noc(None)?
                    .end()
            })
            .await?;
        let noc = {
            let response = handle.response()?;
            let elements = response.nocsr_elements()?;
            let csr = OctetStr::from_tlv(&TLVElement::new(elements.0).structure()?.ctx(1)?)?;
            nocs.generate(&crypto, csr.0, node_id(fabric_id), &[], VALID_FOREVER)?
        };
        handle.complete().await?;

        let root = self
            .exchange(session)?
            .operational_credentials()
            .add_trusted_root_certificate(ROOT_ENDPOINT_ID, |request| {
                request.root_ca_certificate(OctetStr::new(rcac))?.end()
            })
            .await;

        let handle = self
            .exchange(session)?
            .operational_credentials()
            .add_noc(ROOT_ENDPOINT_ID, |request| {
                request
                    .noc_value(OctetStr::new(noc))?
                    .icac_value(None)?
                    .ipk_value(OctetStr::new(&IPK))?
                    .case_admin_subject(node_id(fabric_id))?
                    .admin_vendor_id(VENDOR_ID)?
                    .end()
            })
            .await?;
        let (noc, index) = {
            let response = handle.response()?;
            (response.status_code()?, response.fabric_index()?)
        };
        handle.complete().await?;
        Ok(Answer { root, noc, index })
    }

    /// Commissions the node into the fabric `fabric_id` over `session` and returns the index
    /// it got and the operational session the commissioning was completed over.
    async fn commission(&self, session: u32, fabric_id: u64) -> Result<(u8, u32), Error> {
        let answer = self.add_fabric(session, fabric_id).await?;
        answer.root?;
        assert_eq!(answer.noc, NodeOperationalCertStatusEnum::OK);
        let index = answer.index.expect("the new fabric has an index");
        let session = self.operational_session(index, fabric_id);
        let handle = self
            .exchange(session)?
            .general_commissioning()
            .commissioning_complete(ROOT_ENDPOINT_ID)
            .await?;
        assert_eq!(handle.response()?.error_code()?, CommissioningErrorEnum::OK);
        handle.complete().await?;
        Ok((index, session))
    }

    /// `SupportedFabrics` and `CommissionedFabrics`, as an ecosystem reads them.
    async fn table(&self, session: u32) -> Result<(u8, u8), Error> {
        let supported = self
            .exchange(session)?
            .operational_credentials()
            .supported_fabrics_read(ROOT_ENDPOINT_ID)
            .await?;
        let commissioned = self
            .exchange(session)?
            .operational_credentials()
            .commissioned_fabrics_read(ROOT_ENDPOINT_ID)
            .await?;
        Ok((supported, commissioned))
    }

    /// Subscribes over `session` beside what the subscriber already has, and returns the id
    /// of the subscription.
    async fn subscribe(&self, session: u32) -> Result<u32, Error> {
        let path = AttrPath::from_gp(&GenericPath::new(
            Some(ROOT_ENDPOINT_ID),
            Some(OPERATIONAL_CREDENTIALS),
            Some(COMMISSIONED_FABRICS),
        ));
        let mut chunk = self
            .exchange(session)?
            .subscribe_with(|builder| {
                builder
                    .keep_subs(true)?
                    .min_int_floor(0)?
                    .max_int_ceil(600)?
                    .attr_requests_from(std::slice::from_ref(&path))?
                    .fabric_filtered(false)?
                    .end()
            })
            .await?;
        loop {
            match chunk.complete().await? {
                SubscribeOutcome::NextChunk(next) => chunk = next,
                SubscribeOutcome::Established(established) => {
                    return Ok(established.subscription_id);
                }
            }
        }
    }

    /// Takes the next report the node sends by itself and returns its subscription.
    async fn report(&self) -> Result<Option<u32>, Error> {
        let mut exchange = Exchange::accept(self.ecosystems.transport()).await?;
        exchange.recv_fetch().await?;
        let subscription = {
            let message = exchange.rx()?;
            assert_eq!(message.meta().proto_opcode, OpCode::ReportData as u8);
            ReportDataResp::from_tlv(&TLVElement::new(message.payload()))?.subscription_id
        };
        exchange
            .send_with(|_, buffer| {
                StatusResp::write(buffer, ImStatusCode::Success)?;
                Ok(Some(OpCode::StatusResponse.into()))
            })
            .await?;
        Ok(subscription)
    }
}

/// Runs `future` and calls `look` after every poll of it.
async fn after_every_poll<F: Future>(look: impl Fn(), future: F) -> F::Output {
    let mut future = pin!(future);
    poll_fn(|cx| {
        let poll = future.as_mut().poll(cx);
        look();
        poll
    })
    .await
}

/// Starts the node on `storage`, as after a restart, and plays `scenario` against it.
fn with_node<R>(
    storage: &Arc<dyn Storage>,
    scenario: impl AsyncFnOnce(&Link<'_>) -> Result<R, Error>,
) -> R {
    let crypto = test_only_crypto();
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(storage)).unwrap());
    let kv = node.kv(FacadeKvStore::new(Arc::clone(storage), index));
    node.startup(&kv).unwrap();
    let table = Rc::new(RefCell::new(Table::new(EndpointId::new(1), 4)));
    let handler = DynamicHandler::new(
        Rc::clone(&table),
        Arc::new(Shared::new()),
        Duration::from_secs(10),
        &node,
    );
    let data_model = (
        TableMetadata(table),
        EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(&node, crypto.rand().unwrap())
            .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
    );
    let buffers: MatterBuffers = MatterBuffers::new();
    let im_state: InteractionModelState = InteractionModelState::new();
    let im = InteractionModel::new(&node, &crypto, &buffers, data_model, &kv, &im_state);
    block_on(im.startup()).unwrap();
    let responder = DefaultResponder::new(&im);

    // The ecosystems share one node, which knows a fabric for every index the node gives out.
    let ecosystems = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5541);
    ecosystems.with_state(
        |state| {
            while state.fabrics.add_with_post_init(|_| Ok(())).is_ok() {}
        },
    );
    let link = Link {
        node: &node,
        ecosystems: &ecosystems,
        sessions: Cell::new(0),
    };
    let to_node = Rc::new(Wire::default());
    let to_ecosystems = Rc::new(Wire::default());

    // The node opens its window as a running one does, which looks after every poll.
    let keep = KeepCommissionable::new(&node, None);
    let finished = block_on(after_every_poll(
        || keep.check(&im, &node, None),
        select(
            with_timeout(LIMIT, scenario(&link)),
            select3(
                node.run(
                    &crypto,
                    Tx(Rc::clone(&to_ecosystems)),
                    Rx(Rc::clone(&to_node)),
                    NoNetwork,
                ),
                ecosystems.run(
                    &crypto,
                    Tx(Rc::clone(&to_node)),
                    Rx(Rc::clone(&to_ecosystems)),
                    NoNetwork,
                ),
                select(responder.run::<4, 4>(), im.run()).coalesce(),
            )
            .coalesce(),
        ),
    ));
    match finished {
        Either::First(played) => played
            .expect("the scenario ends in time")
            .expect("the node answers"),
        Either::Second(result) => panic!("a node stopped before the end: {result:?}"),
    }
}

/// The indices of the fabrics in `storage`, as a node that starts on it loads them.
fn stored_fabrics(storage: &Arc<dyn Storage>) -> Vec<u8> {
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(storage)).unwrap());
    let kv = node.kv(FacadeKvStore::new(Arc::clone(storage), index));
    node.startup(&kv).unwrap();
    node.with_state(|state| {
        state
            .fabrics
            .iter()
            .map(|fabric| fabric.fab_idx().get())
            .collect()
    })
}

/// The records of subscriptions in `storage`, by their place.
fn stored_subscriptions(storage: &dyn Storage) -> BTreeMap<u16, Vec<u8>> {
    (0..256)
        .filter_map(|place| {
            let key = format!("{KEY_PREFIX}{}", PERSISTENT_SUBSCRIPTIONS_START + place);
            Some((place, storage.load(&key).unwrap()?))
        })
        .collect()
}

/// Waits until `storage` holds `count` records: the node stores a subscription after its
/// subscriber has the answer.
async fn stored(storage: &dyn Storage, count: usize) {
    while stored_subscriptions(storage).len() != count {
        Timer::after_millis(10).await;
    }
}

/// A storage whose node has `count` fabrics, with the ids 1 to `count`.
fn with_fabrics(count: u8) -> Arc<dyn Storage> {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    for number in 1..=count {
        let id = u64::from(number);
        assert_eq!(install_fabric(&storage, id, node_id(id)), number);
    }
    storage
}

/// The table of before is full. An ecosystem joins with the passcode, and adds a second fabric
/// of its own over the operational session of the first, as an iPhone does. Both stay over a
/// restart.
#[test]
fn two_more_fabrics_join_a_node_with_five() {
    let storage = with_fabrics(OLD_FABRICS);
    with_node(&storage, async |link| {
        let (sixth, session) = link.commission(link.passcode_session(), 6).await?;
        assert_eq!(sixth, 6);
        assert_eq!(link.table(session).await?, (FABRICS, 6));

        let (seventh, session) = link.commission(session, 7).await?;
        assert_eq!(seventh, 7);
        assert_eq!(link.table(session).await?, (FABRICS, 7));
        Ok(())
    });
    assert_eq!(stored_fabrics(&storage), (1..=7).collect::<Vec<u8>>());
}

/// The last place of the table is as good as the first. Then the table is full: the node says
/// so before anything is tried (`CommissionedFabrics` is `SupportedFabrics`), still takes the
/// root certificate, and answers `AddNOC` with `TableFull`. Nothing is added, and the fabrics
/// that are there go on.
#[test]
fn a_full_table_refuses_the_operational_certificate() {
    let storage = with_fabrics(FABRICS - 1);
    with_node(&storage, async |link| {
        let (last, session) = link.commission(link.passcode_session(), 16).await?;
        assert_eq!(last, FABRICS);
        assert_eq!(link.table(session).await?, (FABRICS, FABRICS));

        for session in [link.passcode_session(), session] {
            let answer = link.add_fabric(session, 17).await?;
            answer.root.expect("the root certificate is taken");
            assert_eq!(answer.noc, NodeOperationalCertStatusEnum::TableFull);
            assert_eq!(answer.index, None);
            link.arm(session, 0).await?;
        }
        assert_eq!(link.table(session).await?, (FABRICS, FABRICS));
        Ok(())
    });
    assert_eq!(stored_fabrics(&storage), (1..=FABRICS).collect::<Vec<u8>>());
}

/// Whether the commissioning window of `node` is open.
fn window_is_open(node: &Matter<'_>) -> bool {
    matches!(node.comm_window_state(), CommWindowState::Open { .. })
}

/// Waits until the node is in no fabric.
async fn without_fabrics(node: &Matter<'_>) {
    while node.has_fabrics() {
        Timer::after_millis(10).await;
    }
}

/// A first commissioning that comes to nothing after `AddNOC`, because its fail-safe runs out
/// or the commissioner gives it up, takes the fabric back and leaves the window as it was: open
/// for the next attempt, or closed when it was closed meanwhile.
#[test]
fn an_unfinished_commissioning_does_not_touch_the_window() {
    for open in [true, false] {
        for given_up in [true, false] {
            with_node(&with_fabrics(0), async |link| {
                let crypto = test_only_crypto();
                link.node.open_basic_comm_window(900, &crypto, &())?;
                let session = link.passcode_session();
                let answer = link.add_fabric(session, 1).await?;
                assert_eq!(answer.noc, NodeOperationalCertStatusEnum::OK);
                assert!(link.node.has_fabrics());
                if !open {
                    assert!(link.node.close_comm_window(&())?);
                }
                link.arm(session, if given_up { 0 } else { 1 }).await?;
                without_fabrics(link.node).await;
                // What the node does about it, it has done once it answers again.
                link.arm(link.passcode_session(), 0).await?;
                assert_eq!(window_is_open(link.node), open, "given up: {given_up}");
                Ok(())
            });
        }
    }
}

/// A commissioner on the network, with the passcode or as the administrator of a fabric, adds a
/// fabric while the Bluetooth link of another one ends. That is no business of its fail-safe:
/// it stays, on a host without a network for all the node knows, and the commissioning is
/// completed.
#[test]
fn a_bluetooth_link_that_ends_leaves_a_commissioning_over_the_network() {
    for with_passcode in [true, false] {
        with_node(&with_fabrics(1), async |link| {
            let session = if with_passcode {
                link.passcode_session()
            } else {
                link.operational_session(1, 1)
            };
            let lose = async || {
                link.node.link_lost(BtAddr([6, 0, 0, 0, 0, 1]), false);
                Timer::after_millis(100).await;
                assert!(link.node.with_state(|state| state.failsafe.is_armed()));
            };
            link.arm(session, 60).await?;
            lose().await;
            let answer = link.add_fabric(session, 2).await?;
            assert_eq!(answer.noc, NodeOperationalCertStatusEnum::OK);
            lose().await;
            let session = link.operational_session(2, 2);
            let handle = link
                .exchange(session)?
                .general_commissioning()
                .commissioning_complete(ROOT_ENDPOINT_ID)
                .await?;
            assert_eq!(handle.response()?.error_code()?, CommissioningErrorEnum::OK);
            handle.complete().await?;
            assert_eq!(link.table(session).await?, (FABRICS, 2));
            Ok(())
        });
    }
}

/// The last fabric that was completed goes while another one is being added, and then the
/// fail-safe takes that one back: the node lost its last ecosystem and opens its window.
#[test]
fn an_unfinished_commissioning_after_the_last_ecosystem_opens_the_window() {
    with_node(&with_fabrics(1), async |link| {
        let session = link.passcode_session();
        let answer = link.add_fabric(session, 2).await?;
        assert_eq!(answer.noc, NodeOperationalCertStatusEnum::OK);
        let handle = link
            .exchange(link.operational_session(1, 1))?
            .operational_credentials()
            .remove_fabric(ROOT_ENDPOINT_ID, |request| request.fabric_index(1)?.end())
            .await?;
        assert_eq!(
            handle.response()?.status_code()?,
            NodeOperationalCertStatusEnum::OK
        );
        handle.complete().await?;
        assert!(link.node.has_fabrics());
        assert!(!window_is_open(link.node));

        link.arm(session, 0).await?;
        without_fabrics(link.node).await;
        while !window_is_open(link.node) {
            Timer::after_millis(10).await;
        }
        Ok(())
    });
}

/// Puts the node and the ecosystems' side on a new fabric whose certificates are all valid for
/// `validity`, and connects them. Both sides of the handshake check the chain of the other,
/// so it covers a node that is called and one that calls, as the controller does.
async fn connect_with(link: &Link<'_>, validity: Validity) -> Result<(), Error> {
    const FABRIC: u64 = 1;
    const CALLED: u64 = 0x2001;
    const CALLING: u64 = 0x2002;

    let crypto = test_only_crypto();
    let mut rcac_buffer = [0_u8; 1024];
    let mut roots = RcacGenerator::new(&mut rcac_buffer);
    let (root_key, rcac) = roots.generate(&crypto, FABRIC, validity)?;
    let mut noc_buffer = [0_u8; 1024];
    let mut nocs = NocGenerator::create(root_key.reference(), rcac, &[], &mut noc_buffer)?;

    // The other node starts with a full table.
    link.ecosystems
        .with_state(|state| state.fabrics.remove(NonZeroU8::MIN))?;
    let mut join = |matter: &Matter<'_>, id: u64| -> Result<NonZeroU8, Error> {
        let key = crypto.generate_secret_key()?;
        let mut csr_buffer = [0_u8; 1024];
        let noc = nocs.generate(&crypto, key.csr(&mut csr_buffer)?, id, &[], validity)?;
        let mut secret = CanonPkcSecretKey::new();
        key.write_canon(&mut secret)?;
        matter.with_state(|state| {
            assert!(
                state.rtc.utc_time().any_secs() > u64::from(validity.not_after),
                "the certificates have expired for the node"
            );
            let fabric = state.fabrics.add(
                &crypto,
                secret.reference(),
                rcac,
                noc,
                &[],
                Some(CanonAeadKeyRef::new(&IPK)),
                VENDOR_ID,
                CALLING,
            )?;
            Ok(fabric.fab_idx())
        })
    };
    join(link.node, CALLED)?;
    let fabric = join(link.ecosystems, CALLING)?;

    let transport = link.ecosystems.transport();
    let exchange = Exchange::initiate_plaintext(transport, &crypto, PEER).await?;
    CaseInitiator::perform(link.ecosystems, exchange, &crypto, fabric, CALLED, None).await
}

/// A fabric whose certificates have all expired still connects.
#[test]
fn a_fabric_with_expired_certificates_connects() {
    const EXPIRED: Validity = Validity {
        not_before: 1,
        not_after: 1000,
    };
    with_node(&with_fabrics(0), async |link| {
        connect_with(link, EXPIRED).await
    });
}

/// Certificates that were valid when the program was built and are not any more by the clock
/// of the host: each side of the handshake says by how much, from the clock of its own host.
/// No ecosystem told either of them the time.
#[test]
fn validity_periods_are_judged_by_the_clock_of_the_host() {
    const CALLED_LATE: u64 = 40;
    const CALLING_LATE: u64 = 80;

    let capture = capture();
    let _recording = capture.record();
    let expiry = after_build(1) / 1_000_000;
    let validity = Validity {
        not_before: 1,
        not_after: u32::try_from(expiry).unwrap(),
    };
    // Off by hours that no other test uses, so that the lines are those of this one.
    let host = |days: u64| {
        let clock = SimulatedClock::at((expiry + days * DAY + 5 * 3600) * 1_000_000);
        HostClock::new(clock.reader())
    };
    let (called, calling) = (host(CALLED_LATE), host(CALLING_LATE));
    with_node(&with_fabrics(0), async |link| {
        let scenario = connect_with(link, validity);
        let scenario = calling.before_every_poll(link.ecosystems, &(), scenario);
        called.before_every_poll(link.node, &(), scenario).await
    });

    let late = |days: u64| {
        let least = days * DAY + 5 * 3600;
        let lines = capture.lines();
        lines
            .iter()
            .filter(|line| line.contains("CASE: the ") && line.contains("has expired"))
            .filter_map(|line| {
                let (_, rest) = line.split_once("NotAfter is ")?;
                rest.split_once("s before our time")?.0.parse::<u64>().ok()
            })
            .filter(|seconds| (least..least + 3600).contains(seconds))
            .count()
    };
    // The root and the operational certificate of the other side.
    assert_eq!(late(CALLED_LATE), 2);
    assert_eq!(late(CALLING_LATE), 2);
}

/// Every one of 16 ecosystems has the three subscriptions Matter grants it, at the same time,
/// each over a session of its own, and all of them come back after a restart.
#[test]
fn every_fabric_has_its_subscriptions() {
    let storage = with_fabrics(FABRICS);
    let open = |link: &Link<'_>| -> Vec<u32> {
        (1..=FABRICS)
            .map(|index| link.operational_session(index, u64::from(index)))
            .collect()
    };
    let all = 3 * usize::from(FABRICS);
    let granted = with_node(&storage, async |link| {
        let sessions = open(link);
        let mut granted = BTreeSet::new();
        for _ in 0..3 {
            for session in &sessions {
                granted.insert(link.subscribe(*session).await?);
            }
        }
        stored(storage.as_ref(), all).await;
        Ok(granted)
    });
    assert_eq!(granted.len(), all);
    let reported = with_node(&storage, async |link| {
        open(link);
        reports(link, all).await
    });
    assert_eq!(reported, granted);
}

/// The subscriptions the node reports by itself, until there are `count` of them.
async fn reports(link: &Link<'_>, count: usize) -> Result<BTreeSet<u32>, Error> {
    let mut reported = BTreeSet::new();
    while reported.len() < count {
        reported.extend(link.report().await?);
    }
    Ok(reported)
}

/// [`OLD_STATE`] by its keys.
fn old_state() -> BTreeMap<&'static str, Vec<u8>> {
    OLD_STATE
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let (key, value) = line.split_once(' ').expect("a key and a value");
            let value = value
                .as_bytes()
                .chunks(2)
                .map(|digits| u8::from_str_radix(str::from_utf8(digits).unwrap(), 16).unwrap())
                .collect();
            (key, value)
        })
        .collect()
}

fn old_storage() -> Arc<dyn Storage> {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    for (key, value) in old_state() {
        storage.store(key, &value).unwrap();
    }
    storage
}

/// What an update meets: the fabrics keep their indices, and the subscriptions their ids and
/// their places. A fabric that joins afterwards gets the next index, and its subscription the
/// first place the old table did not have, and no record from before is touched.
#[test]
fn the_state_of_a_node_with_five_fabrics_goes_on() {
    let storage = old_storage();
    assert_eq!(
        stored_fabrics(&storage),
        (1..=OLD_FABRICS).collect::<Vec<u8>>()
    );
    let before = stored_subscriptions(storage.as_ref());
    assert_eq!(before.len(), usize::from(OLD_SUBSCRIPTIONS));

    let new = with_node(&storage, async |link| {
        for index in 2..=OLD_FABRICS {
            link.operational_session(index, u64::from(index));
        }
        assert_eq!(
            reports(link, before.len()).await?,
            (1..=u32::from(OLD_SUBSCRIPTIONS)).collect()
        );
        let join = async {
            let (index, session) = link.commission(link.passcode_session(), 6).await?;
            assert_eq!(index, OLD_FABRICS + 1);
            let new = link.subscribe(session).await?;
            stored(storage.as_ref(), before.len() + 1).await;
            Ok(new)
        };
        // The others are told of the new fabric meanwhile.
        match select(join, reports(link, usize::MAX)).await {
            Either::First(new) => new,
            Either::Second(ended) => panic!("the reports ended: {ended:?}"),
        }
    });
    assert!(new > u32::from(OLD_SUBSCRIPTIONS), "id {new} is taken");

    let mut after = stored_subscriptions(storage.as_ref());
    assert!(after.remove(&u16::from(OLD_SUBSCRIPTIONS)).is_some());
    assert_eq!(after, before);
    let old = old_state();
    for index in 1..=OLD_FABRICS {
        let key = format!("{KEY_PREFIX}{index}");
        assert_eq!(storage.load(&key).unwrap().as_ref(), old.get(&*key));
    }
}

/// The controller finds its fabric in that state, at the index it had, and makes no new one.
#[cfg(feature = "controller")]
#[test]
fn the_controller_of_a_node_with_five_fabrics_goes_on() {
    use matter_rs_engine::contract::controller::ControllerFixture as _;

    use crate::controller_on_rsmatter::{Fixture, started, stop};

    let storage = old_storage();
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::clone(&storage));
    let fabric = matter_rs_engine::testing::block_on(controller.fabric()).unwrap();
    assert_eq!(fabric.fabric_id, fixture.identity().fabric_id);
    assert_eq!(fabric.node_id, fixture.identity().node_id);
    // The fabrics of the others, which are what the product sees of the table.
    let others = matter_rs_engine::testing::block_on(node.fabrics()).unwrap();
    assert_eq!(
        others
            .iter()
            .map(|fabric| fabric.index.raw())
            .collect::<Vec<u8>>(),
        (2..=OLD_FABRICS).collect::<Vec<u8>>()
    );
    stop(&*node);

    assert_eq!(
        stored_fabrics(&storage),
        (1..=OLD_FABRICS).collect::<Vec<u8>>()
    );
    let own = format!("{KEY_PREFIX}1");
    for (key, value) in old_state() {
        if key.starts_with("engine/controller/") || key == own {
            assert_eq!(storage.load(key).unwrap(), Some(value), "{key}");
        }
    }
}
