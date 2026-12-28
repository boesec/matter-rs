//! Groups through rs-matter's own transport and Interaction Model, in process: a controller
//! node and the engine's node, joined by an in-memory network over a CASE session that both
//! sides set up directly.
//!
//! The controller writes a group key set and the group key map over the wire, as an
//! administrator does, adds endpoints to a group with the commands of the Groups cluster and
//! then sends a command to the group: a real group message, encrypted with the group's key,
//! which the node decrypts, checks against its access control and hands to every member. The
//! node's state lives in a storage that outlasts it, so that a second node on the same storage
//! is the first one after a restart.
//!
//! What the in-memory network leaves out is the multicast itself: the module `multicast` has
//! the test of the socket, and the interop suite sends group messages from chip-tool and
//! matter.js over a real network.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroU8;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use embassy_time::Timer;
use matter_rs_engine::contract::RecordingStorage;
use matter_rs_engine::{
    AttributeId, ClusterDescription, ClusterId, CommandId, Correlation, DeviceType, DeviceTypeId,
    EndpointDescription, EndpointId, Event, MemoryStorage, Response, Storage, Value,
};
use rs_matter::Matter;
use rs_matter::acl::{AclEntry, AuthMode};
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::{
    CanonAeadKeyRef, CanonPkcSecretKey, Crypto, SecretKey as _, SigningSecretKey as _,
    test_only_crypto,
};
use rs_matter::dm::Privilege;
use rs_matter::dm::clusters::app::on_off::OnOffClient as _;
use rs_matter::dm::clusters::decl::group_key_management::{
    GroupKeyManagementAttrWrites as _, GroupKeyManagementClient as _, GroupKeyMulticastPolicyEnum,
    GroupKeySecurityPolicyEnum,
};
use rs_matter::dm::clusters::decl::groups::GroupsClient as _;
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
use rs_matter::dm::networks::SysNetifs;
use rs_matter::error::Error;
use rs_matter::fabric::{
    FabricPersist, GROUP_ENDPOINTS_PER_FABRIC, GroupKeyMapping, MAX_GROUP_KEYS_PER_FABRIC,
    MAX_GROUPS_PER_FABRIC,
};
use rs_matter::group_keys::{GROUP_MAX_EPOCH_KEYS, GroupEpochKeyEntry, GroupKeySet};
use rs_matter::im::{CmdDataTag, CmdPath, ImClient as _, ImStatusCode};
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::persist::MatterKvBlobStoreAccess;
use rs_matter::respond::DefaultResponder;
use rs_matter::tlv::{Nullable, OctetStr, TLVTag, TLVWrite as _};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::{Address, NetworkMulticast, NetworkReceive, NetworkSend};
use rs_matter::transport::session::{NocCatIds, ReservedSession, SessionMode};
use rs_matter::utils::futures::{Coalesce as _, Either, select, select4};
use rs_matter::utils::sync::Notification;

use crate::channel::Shared;
use crate::contract_on_rsmatter::capture;
use crate::handler::{DynamicHandler, TableMetadata};
use crate::matter::new_matter;
use crate::node::{block_on, notify_changed};
use crate::store::{FacadeKvStore, KeyIndex};
use crate::table::Table;

const AGGREGATOR: EndpointId = EndpointId::new(1);
const ON_OFF: ClusterId = ClusterId::new(0x0006);
const GROUPS: u32 = 0x0004;
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);
const TOGGLE: CommandId = CommandId::new(0x02);
const ON_OFF_LIGHT: DeviceTypeId = DeviceTypeId::new(0x0100);
const CONTACT_SENSOR: DeviceTypeId = DeviceTypeId::new(0x0015);
const BOOLEAN_STATE: ClusterId = ClusterId::new(0x0045);

/// The node ids of the two sides of the session.
const NODE_ID: u64 = 0x0000_0000_0000_0B01;
const CONTROLLER_ID: u64 = 0x0000_0000_0000_0C01;
/// The fabric both sides share.
const FABRIC: NonZeroU8 = NonZeroU8::MIN;
/// The fabric of the tests, as its certificates name it.
const FABRIC_ID: u64 = 0x0000_0000_0000_F001;
/// The identity protection key of the tests' fabric.
const IPK: [u8; 16] = [0x5a; 16];
/// The group of the tests, its name and its key set.
const GROUP: u16 = 0x0101;
const GROUP_NAME: &str = "Living room";
const KEY_SET: u16 = 0x01A1;
/// The epoch key of the key set: bytes that nothing else in a log has in this order.
const EPOCH_KEY: [u8; 16] = [
    0xD3, 0x7A, 0x91, 0x4E, 0xB8, 0x05, 0xC6, 0x2F, 0x69, 0xE1, 0x1C, 0xA4, 0x53, 0x8D, 0xF7, 0x30,
];
/// The peer address of the in-memory network; there is only one peer on each side.
const PEER: Address = Address::Udp(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::LOCALHOST,
    5540,
)));
/// How long the handler waits for the product before it gives a client `Failure`. Long
/// enough that a test which had to wait for it would be seen to.
const PRODUCT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a scenario may take before it counts as stuck.
const SCENARIO_LIMIT: Duration = Duration::from_secs(60);

/// An On/Off light that can be put into groups.
fn light(id: EndpointId) -> EndpointDescription {
    EndpointDescription {
        id,
        device_types: vec![DeviceType {
            id: ON_OFF_LIGHT,
            revision: 3,
        }],
        clusters: vec![ClusterDescription {
            id: ON_OFF,
            revision: 6,
            feature_map: 0,
            attributes: vec![ON_OFF_ATTRIBUTE],
            accepted_commands: vec![OFF, ON, TOGGLE],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        }],
        parent: None,
        initial_values: vec![(ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(false))],
        tags: vec![],
        groups: true,
    }
}

/// A contact sensor: no Groups cluster, no command.
fn sensor(id: EndpointId) -> EndpointDescription {
    EndpointDescription {
        id,
        device_types: vec![DeviceType {
            id: CONTACT_SENSOR,
            revision: 2,
        }],
        clusters: vec![ClusterDescription {
            id: BOOLEAN_STATE,
            revision: 1,
            feature_map: 0,
            attributes: vec![AttributeId::new(0)],
            accepted_commands: vec![],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        }],
        parent: None,
        initial_values: vec![(BOOLEAN_STATE, AttributeId::new(0), Value::Bool(false))],
        tags: vec![],
        groups: false,
    }
}

/// One direction of the in-memory network: the packets in flight and a wake-up for the
/// receiver.
#[derive(Default)]
struct Wire {
    packets: RefCell<VecDeque<Vec<u8>>>,
    arrived: Notification,
}

/// The sending end of a [`Wire`].
struct Tx(Rc<Wire>);

/// The receiving end of a [`Wire`].
struct Rx(Rc<Wire>);

impl NetworkSend for Tx {
    async fn send_to(&mut self, data: &[u8], _addr: Address) -> Result<(), Error> {
        self.0.packets.borrow_mut().push_back(data.to_vec());
        self.0.arrived.notify();
        Ok(())
    }
}

impl NetworkReceive for Rx {
    async fn wait_available(&mut self) -> Result<(), Error> {
        while self.0.packets.borrow().is_empty() {
            self.0.arrived.wait().await;
        }
        Ok(())
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), Error> {
        loop {
            if let Some(packet) = self.0.packets.borrow_mut().pop_front() {
                let len = packet.len().min(buffer.len());
                buffer[..len].copy_from_slice(&packet[..len]);
                return Ok((len, PEER));
            }
            self.0.arrived.wait().await;
        }
    }
}

/// The multicast side of the in-memory network: it keeps what rs-matter joined.
#[derive(Default)]
struct Joined(RefCell<Vec<IpAddr>>);

impl NetworkMulticast for &Joined {
    async fn join(&mut self, addr: IpAddr) -> Result<(), Error> {
        self.0.borrow_mut().push(addr);
        Ok(())
    }

    async fn leave(&mut self, addr: IpAddr) -> Result<(), Error> {
        self.0.borrow_mut().retain(|joined| *joined != addr);
        Ok(())
    }
}

/// Puts a CASE session to `peer` on `matter`, without keys: both sides of the in-memory
/// network set up the same session directly instead of running CASE. Returns the session's
/// id.
fn session(matter: &Matter<'_>, crypto: impl Crypto, local: u64, peer: u64) -> u32 {
    let mut session = ReservedSession::reserve_now(matter.transport(), crypto).unwrap();
    session
        .update(
            local,
            peer,
            1,
            1,
            PEER,
            SessionMode::Case {
                fab_idx: FABRIC,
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
}

/// The certificate authority of the tests' fabric.
struct Root {
    key: CanonPkcSecretKey,
    certificate: Vec<u8>,
}

impl Root {
    fn new() -> Self {
        let mut buffer = [0_u8; 1024];
        let mut generator = RcacGenerator::new(&mut buffer);
        let (key, certificate) = generator
            .generate(test_only_crypto(), FABRIC_ID, VALID_FOREVER)
            .unwrap();
        let certificate = certificate.to_vec();
        Self { key, certificate }
    }
}

/// Puts the tests' fabric on `matter` as the node `node_id` of it, with `administrator` as
/// the node that may administer it. A group message names the node that sent it, so both
/// sides need an identity in the fabric.
fn fabric(matter: &Matter<'_>, crypto: impl Crypto, root: &Root, node_id: u64, administrator: u64) {
    let key = crypto.generate_secret_key().unwrap();
    let mut secret = CanonPkcSecretKey::new();
    key.write_canon(&mut secret).unwrap();
    let mut csr = [0_u8; 1024];
    let csr = key.csr(&mut csr).unwrap();
    let mut noc = [0_u8; 1024];
    let mut generator =
        NocGenerator::create(root.key.reference(), &root.certificate, &[], &mut noc).unwrap();
    let noc = generator
        .generate(&crypto, csr, node_id, &[], VALID_FOREVER)
        .unwrap();
    matter.with_state(|state| {
        let fabric = state
            .fabrics
            .add(
                &crypto,
                secret.reference(),
                &root.certificate,
                noc,
                &[],
                Some(CanonAeadKeyRef::new(&IPK)),
                0xFFF1,
                administrator,
            )
            .unwrap();
        assert_eq!(fabric.fab_idx(), FABRIC);
    });
}

/// What the product does with the commands that reach it.
#[derive(Clone, Copy, PartialEq)]
enum Product {
    /// It answers every command with success at once.
    Answers,
    /// It answers the commands of this endpoint only; the others get no answer at all.
    AnswersOnly(EndpointId),
}

/// A command that reached the product.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reached {
    endpoint: EndpointId,
    command: CommandId,
}

/// The controller of a scenario, as its script sees it.
struct Controller<'a, C: Crypto> {
    matter: &'a Matter<'a>,
    crypto: &'a C,
    session: u32,
    kv: &'a MatterKvBlobStoreAccess<'a, FacadeKvStore>,
    reached: &'a RefCell<Vec<Reached>>,
    unanswered: &'a RefCell<Vec<Correlation>>,
    joined: &'a Joined,
    node: &'a Matter<'a>,
    /// The node's endpoints.
    table: &'a RefCell<Table>,
    /// The product's side of the node, to answer what the product left open.
    shared: &'a Shared,
    /// Removes the fabric from the node as the product does; whether there was one.
    remove_fabric: &'a dyn Fn() -> Result<bool, Error>,
}

impl<C: Crypto> Controller<'_, C> {
    fn exchange(&self) -> Result<Exchange<'_>, Error> {
        Exchange::initiate_for_session(self.matter.transport(), self.crypto, self.session)
    }

    /// Writes the key set of the tests and maps `groups` to it, over the wire.
    async fn provision(&self, groups: &[u16]) -> Result<(), Error> {
        self.exchange()?
            .group_key_management()
            .key_set_write(0, |b| {
                b.group_key_set()?
                    .group_key_set_id(KEY_SET)?
                    .group_key_security_policy(GroupKeySecurityPolicyEnum::TrustFirst)?
                    .epoch_key_0(Nullable::some(OctetStr::new(&EPOCH_KEY)))?
                    .epoch_start_time_0(Nullable::some(1))?
                    .epoch_key_1(Nullable::none())?
                    .epoch_start_time_1(Nullable::none())?
                    .epoch_key_2(Nullable::none())?
                    .epoch_start_time_2(Nullable::none())?
                    .group_key_multicast_policy(GroupKeyMulticastPolicyEnum::PerGroupID)?
                    .end()?
                    .end()
            })
            .await?;
        let handle = self
            .exchange()?
            .write_with(None, |builder| {
                let entries = builder.write_requests()?;
                let mut map = entries.group_key_management_write().group_key_map(0)?;
                for group in groups {
                    map = map
                        .push()?
                        .group_id(*group)?
                        .group_key_set_id(KEY_SET)?
                        .fabric_index(None)?
                        .end()?;
                }
                map.end()?.end()?.end()?.end()
            })
            .await?;
        for status in &handle.response()?.write_responses {
            assert_eq!(
                status?.status.status,
                ImStatusCode::Success,
                "the group key map is written"
            );
        }
        Ok(())
    }

    /// `AddGroup` on `endpoint`; the status of the response.
    async fn add_group(&self, endpoint: EndpointId, group: u16, name: &str) -> Result<u8, Error> {
        let handle = self
            .exchange()?
            .groups()
            .add_group(endpoint.raw(), |b| {
                b.group_id(group)?.group_name(name)?.end()
            })
            .await?;
        let status = handle.response()?.status()?;
        handle.complete().await?;
        Ok(status)
    }

    /// `ViewGroup` on `endpoint`; the status and the name of the response.
    async fn view_group(&self, endpoint: EndpointId, group: u16) -> Result<(u8, String), Error> {
        let handle = self
            .exchange()?
            .groups()
            .view_group(endpoint.raw(), |b| b.group_id(group)?.end())
            .await?;
        let answer = {
            let response = handle.response()?;
            (response.status()?, response.group_name()?.to_string())
        };
        handle.complete().await?;
        Ok(answer)
    }

    /// `RemoveGroup` on `endpoint`; the status of the response.
    async fn remove_group(&self, endpoint: EndpointId, group: u16) -> Result<u8, Error> {
        let handle = self
            .exchange()?
            .groups()
            .remove_group(endpoint.raw(), |b| b.group_id(group)?.end())
            .await?;
        let status = handle.response()?.status()?;
        handle.complete().await?;
        Ok(status)
    }

    /// Sends `command` of the On/Off cluster to `group`: one group message, nothing comes
    /// back.
    async fn send_to_group(&self, group: u16, command: CommandId) -> Result<(), Error> {
        let exchange = Exchange::initiate_group(self.matter, self.crypto, self.kv, FABRIC, group)?;
        exchange
            .group_invoke_with(|b| {
                b.push()?
                    .path_from(&CmdPath::new(None, Some(ON_OFF.raw()), Some(command.raw())))?
                    .data(|w| {
                        w.start_struct(&TLVTag::Context(CmdDataTag::Data as u8))?;
                        w.end_container()
                    })?
                    .end()
            })
            .await
    }

    /// Sends `AddGroup` for `added` to the members of `group`: one group message, nothing
    /// comes back.
    async fn add_group_through_group(&self, group: u16, added: u16) -> Result<(), Error> {
        let exchange = Exchange::initiate_group(self.matter, self.crypto, self.kv, FABRIC, group)?;
        exchange
            .group_invoke_with(|b| {
                b.push()?
                    .path_from(&CmdPath::new(None, Some(GROUPS), Some(0x00)))?
                    .data(|w| {
                        w.start_struct(&TLVTag::Context(CmdDataTag::Data as u8))?;
                        w.u16(&TLVTag::Context(0), added)?;
                        w.utf8(&TLVTag::Context(1), "")?;
                        w.end_container()
                    })?
                    .end()
            })
            .await
    }

    /// The clusters the node lists for `endpoint`: what its Descriptor answers as
    /// `ServerList`.
    fn server_list(&self, endpoint: EndpointId) -> Vec<u32> {
        let table = self.table.borrow();
        let endpoint = table
            .endpoints()
            .iter()
            .find(|candidate| candidate.id == endpoint.raw())
            .expect("the endpoint is served");
        endpoint.clusters.iter().map(|cluster| cluster.id).collect()
    }

    /// The node's `ConfigurationVersion`.
    fn configuration_version(&self) -> u32 {
        self.node
            .with_state(|state| state.basic_info_settings.configuration_version)
    }

    /// Waits until `count` commands reached the product, and returns them all.
    async fn reached(&self, count: usize) -> Vec<Reached> {
        while self.reached.borrow().len() < count {
            Timer::after(embassy_time::Duration::from_millis(2)).await;
        }
        self.reached.borrow().clone()
    }

    /// Gives a group message that reaches nobody the time to do so: a command to an
    /// endpoint, sent after it over the same network, is answered once the node has handled
    /// both.
    async fn settle(&self, witness: EndpointId) -> Result<(), Error> {
        self.exchange()?.on_off().off(witness.raw()).await
    }
}

/// The state of a node that outlasts it.
struct State {
    storage: Arc<RecordingStorage>,
    root: Root,
}

impl State {
    fn new() -> Self {
        Self {
            storage: Arc::new(RecordingStorage::new(Arc::new(MemoryStorage::new()))),
            root: Root::new(),
        }
    }

    fn storage(&self) -> Arc<dyn Storage> {
        Arc::clone(&self.storage) as Arc<dyn Storage>
    }
}

/// Runs one life of the engine's node on `state` with `endpoints`, and a controller beside
/// it that does what `script` says.
///
/// The first life of a state puts the fabric on the node, with an access control entry that
/// lets the controller administer it and one that lets the members of `GROUP` be operated
/// through the group. A later life finds all of that in the storage, as after a restart.
/// The controller is new in every life and knows the group's key from the start.
fn life<T, C: Crypto>(
    crypto: &C,
    state: &State,
    endpoints: Vec<EndpointDescription>,
    product: Product,
    script: impl AsyncFnOnce(&Controller<'_, C>) -> Result<T, Error>,
) -> T {
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let node: &Matter<'_> = &node;
    let index = Arc::new(KeyIndex::load(state.storage()).unwrap());
    let kv = node.kv(FacadeKvStore::new(state.storage(), index));
    node.startup(&kv).unwrap();
    let first_life = node.with_state(|state| state.fabrics.iter().count() == 0);
    if first_life {
        fabric(node, crypto, &state.root, NODE_ID, CONTROLLER_ID);
        let mut group = AclEntry::new(None, Privilege::OPERATE, AuthMode::Group);
        group.add_subject(u64::from(GROUP)).unwrap();
        node.with_state(|state| {
            let fabric = state.fabrics.fabric_mut(FABRIC).unwrap();
            fabric.acl_add(group).unwrap();
        });
    }
    session(node, crypto, NODE_ID, CONTROLLER_ID);

    let table = Rc::new(RefCell::new(Table::new(AGGREGATOR, endpoints.len())));
    let shared = Arc::new(Shared::new());
    let handler = DynamicHandler::new(
        Rc::clone(&table),
        Arc::clone(&shared),
        PRODUCT_TIMEOUT,
        node,
    );
    let data_model = (
        TableMetadata(Rc::clone(&table)),
        EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(node, crypto.rand().unwrap())
            .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
    );
    let buffers: MatterBuffers = MatterBuffers::new();
    let im_state: InteractionModelState = InteractionModelState::new();
    let im = InteractionModel::new(node, crypto, &buffers, data_model, &kv, &im_state);
    block_on(im.startup()).unwrap();
    // The product adds its endpoints to the started node, as after every start.
    for endpoint in endpoints {
        let changed = table.borrow_mut().add(endpoint).unwrap();
        notify_changed(&im, &changed);
    }
    let responder = DefaultResponder::new(&im);

    // The controller: a bare node with the other side of the session and the group's key.
    let controller = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5541);
    let controller: &Matter<'_> = &controller;
    fabric(
        controller,
        crypto,
        &state.root,
        CONTROLLER_ID,
        CONTROLLER_ID,
    );
    controller.with_state(|state| {
        let groups = state.fabrics.fabric_mut(FABRIC).unwrap().groups_mut();
        let mut key = GroupEpochKeyEntry {
            epoch_key: Default::default(),
            epoch_start_time: 1,
        };
        key.epoch_key.try_load_from_slice(&EPOCH_KEY).unwrap();
        let mut key_set = GroupKeySet {
            group_key_set_id: KEY_SET,
            group_key_security_policy: GroupKeySecurityPolicyEnum::TrustFirst as u8,
            ..Default::default()
        };
        key_set.epoch_keys.push(key).unwrap();
        groups.key_set_add(key_set).unwrap();
        groups
            .key_map_add(GroupKeyMapping {
                group_id: GROUP,
                group_key_set_id: KEY_SET,
            })
            .unwrap();
    });
    let controller_storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let controller_index = Arc::new(KeyIndex::load(Arc::clone(&controller_storage)).unwrap());
    let controller_kv = controller.kv(FacadeKvStore::new(controller_storage, controller_index));
    let controller_session = session(controller, crypto, CONTROLLER_ID, NODE_ID);
    let remove_fabric = || node.remove_fabric(FABRIC, None, &kv, &im, &im);

    let to_node = Rc::new(Wire::default());
    let to_controller = Rc::new(Wire::default());
    let reached = RefCell::new(Vec::new());
    let unanswered = RefCell::new(Vec::new());
    let joined = Joined::default();

    let product_task = async {
        loop {
            let event = poll_fn(|cx| shared.poll_event(cx)).await;
            if let Ok(Event::CommandInvoked {
                correlation,
                endpoint,
                command,
                ..
            }) = event
            {
                reached.borrow_mut().push(Reached { endpoint, command });
                match product {
                    Product::AnswersOnly(only) if only != endpoint => {
                        unanswered.borrow_mut().push(correlation);
                    }
                    _ => shared.respond(correlation, Response::success()).unwrap(),
                }
            }
        }
    };
    let client = Controller {
        matter: controller,
        crypto,
        session: controller_session,
        kv: &controller_kv,
        reached: &reached,
        unanswered: &unanswered,
        joined: &joined,
        node,
        table: &table,
        shared: &shared,
        remove_fabric: &remove_fabric,
    };
    let limit = async {
        let limit = u64::try_from(SCENARIO_LIMIT.as_millis()).unwrap();
        Timer::after(embassy_time::Duration::from_millis(limit)).await;
        Err(rs_matter::error::ErrorCode::RxTimeout.into())
    };

    let finished = block_on(select(
        select(script(&client), limit).coalesce(),
        select4(
            node.run(
                crypto,
                Tx(Rc::clone(&to_controller)),
                Rx(Rc::clone(&to_node)),
                &joined,
            ),
            controller.run(
                crypto,
                Tx(Rc::clone(&to_node)),
                Rx(Rc::clone(&to_controller)),
                &Joined::default(),
            ),
            select(responder.run::<4, 4>(), im.run()).coalesce(),
            async {
                product_task.await;
                Ok(())
            },
        )
        .coalesce(),
    ));
    match finished {
        Either::First(outcome) => outcome.expect("the scenario ran to its end"),
        Either::Second(result) => panic!("a node stopped before the scenario ended: {result:?}"),
    }
}

/// The address a controller sends the commands for `group` of the tests' fabric to: the
/// prefix of all Matter groups, the fabric id and the group id.
fn group_address(group: u16) -> IpAddr {
    let [.., high, low] = FABRIC_ID.to_be_bytes();
    let fabric = u16::from(high);
    IpAddr::V6(Ipv6Addr::new(
        0xff35,
        0x0040,
        0xfd00,
        0,
        0,
        fabric,
        u16::from(low) << 8,
        group,
    ))
}

const SUCCESS: u8 = 0x00;
const UNSUPPORTED_ACCESS: u8 = 0x7E;
const RESOURCE_EXHAUSTED: u8 = 0x89;
const NOT_FOUND: u8 = 0x8B;

fn id(endpoint: u16) -> EndpointId {
    EndpointId::new(endpoint)
}

fn command(endpoint: u16, command: CommandId) -> Reached {
    Reached {
        endpoint: id(endpoint),
        command,
    }
}

/// A controller forms a group of two of three lights and switches it: the command reaches
/// the two members, in the order of their ids, and not the third light. The node joined the
/// multicast address of the group when its first member was added. After a restart on the
/// same state the group is still there, with its name, and a command reaches the same two;
/// the address is joined again without a controller doing anything. A member that leaves the
/// group is no longer reached, and when the last one has left, the address is left as well.
#[test]
fn a_group_is_formed_switched_and_kept_over_a_restart() {
    let state = State::new();
    let lights = || vec![light(id(2)), light(id(3)), light(id(4)), sensor(id(5))];

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            // No key for the group yet: the endpoint cannot join it.
            assert_eq!(
                controller.add_group(id(3), GROUP, GROUP_NAME).await?,
                UNSUPPORTED_ACCESS
            );
            controller.provision(&[GROUP]).await?;
            assert!(controller.joined.0.borrow().is_empty());
            assert_eq!(
                controller.add_group(id(3), GROUP, GROUP_NAME).await?,
                SUCCESS
            );
            assert_eq!(
                controller.add_group(id(2), GROUP, GROUP_NAME).await?,
                SUCCESS
            );
            assert_eq!(*controller.joined.0.borrow(), [group_address(GROUP)]);
            assert_eq!(
                controller.view_group(id(2), GROUP).await?,
                (SUCCESS, String::from(GROUP_NAME))
            );
            assert_eq!(controller.view_group(id(4), GROUP).await?.0, NOT_FOUND);

            controller.send_to_group(GROUP, TOGGLE).await?;
            assert_eq!(
                controller.reached(2).await,
                [command(2, TOGGLE), command(3, TOGGLE)]
            );
            // Nothing else follows: the third light and the sensor are no members.
            controller.settle(id(4)).await?;
            assert_eq!(controller.reached(3).await.len(), 3);
            Ok(())
        },
    );

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            // Joined by the node itself, from what it stored.
            while controller.joined.0.borrow().is_empty() {
                Timer::after(embassy_time::Duration::from_millis(2)).await;
            }
            assert_eq!(*controller.joined.0.borrow(), [group_address(GROUP)]);
            assert_eq!(
                controller.view_group(id(3), GROUP).await?,
                (SUCCESS, String::from(GROUP_NAME))
            );
            controller.send_to_group(GROUP, ON).await?;
            assert_eq!(
                controller.reached(2).await,
                [command(2, ON), command(3, ON)]
            );

            assert_eq!(controller.remove_group(id(3), GROUP).await?, SUCCESS);
            assert_eq!(controller.remove_group(id(3), GROUP).await?, NOT_FOUND);
            controller.send_to_group(GROUP, OFF).await?;
            assert_eq!(controller.reached(3).await[2], command(2, OFF));
            controller.settle(id(4)).await?;
            assert_eq!(controller.reached(4).await.len(), 4);

            assert_eq!(controller.remove_group(id(2), GROUP).await?, SUCCESS);
            while !controller.joined.0.borrow().is_empty() {
                Timer::after(embassy_time::Duration::from_millis(2)).await;
            }
            Ok(())
        },
    );
}

/// The product of two of three members never answers: the command for the group has
/// reached all three long before the time the handler gives the product to answer a command
/// of a client that waits, and a command to one endpoint is answered meanwhile. The answers
/// the product gives later are taken, each once.
#[test]
fn a_member_that_does_not_answer_holds_up_nobody() {
    let state = State::new();
    let lights = vec![light(id(2)), light(id(3)), light(id(4)), light(id(6))];

    life(
        &test_only_crypto(),
        &state,
        lights,
        Product::AnswersOnly(id(6)),
        async |controller| {
            controller.provision(&[GROUP]).await?;
            for endpoint in [2, 3, 4] {
                assert_eq!(
                    controller.add_group(id(endpoint), GROUP, "").await?,
                    SUCCESS
                );
            }
            let sent = Instant::now();
            controller.send_to_group(GROUP, ON).await?;
            assert_eq!(
                controller.reached(3).await,
                [command(2, ON), command(3, ON), command(4, ON)]
            );
            // A client that waits for its answer gets it while the three are open.
            controller.exchange()?.on_off().toggle(6).await?;
            assert!(
                sent.elapsed() < PRODUCT_TIMEOUT / 3,
                "the node waited for the product: {:?}",
                sent.elapsed()
            );
            assert_eq!(controller.reached(4).await[3], command(6, TOGGLE));

            // The product answers late, and each answer counts once.
            let unanswered = controller.unanswered.borrow().clone();
            assert_eq!(unanswered.len(), 3);
            for correlation in unanswered {
                controller
                    .shared
                    .respond(correlation, Response::success())
                    .expect("the late answer is taken");
                assert_eq!(
                    controller.shared.respond(correlation, Response::success()),
                    Err(matter_rs_engine::Error::UnknownCorrelation(correlation))
                );
            }
            Ok(())
        },
    );
}

/// A group takes as many endpoints as the capabilities of the engine say and refuses the
/// next one with `RESOURCE_EXHAUSTED`, which leaves the group as it was.
#[test]
fn a_group_is_full_at_the_limit_the_engine_names() {
    let limit = u16::try_from(GROUP_ENDPOINTS_PER_FABRIC).unwrap();
    let state = State::new();
    let lights: Vec<EndpointDescription> = (2..=limit + 2).map(|n| light(id(n))).collect();

    life(
        &test_only_crypto(),
        &state,
        lights,
        Product::Answers,
        async |controller| {
            controller.provision(&[GROUP]).await?;
            for endpoint in 2..limit + 2 {
                assert_eq!(
                    controller.add_group(id(endpoint), GROUP, "").await?,
                    SUCCESS
                );
            }
            assert_eq!(
                controller.add_group(id(limit + 2), GROUP, "").await?,
                RESOURCE_EXHAUSTED
            );
            controller.send_to_group(GROUP, ON).await?;
            let reached = controller.reached(usize::from(limit)).await;
            let expected: Vec<Reached> = (2..limit + 2).map(|n| command(n, ON)).collect();
            assert_eq!(reached, expected);
            Ok(())
        },
    );
}

/// The largest table a fabric can have, every group of it full and with a name of the full
/// length, is kept over a restart: the fabric is stored as one record, which has to take
/// all of it. After the restart the last member of the first and of the last group is still
/// there, with the name, and a command for a group reaches all its members.
#[test]
fn every_group_full_is_kept_over_a_restart() {
    const NAME: &str = "0123456789abcdef";
    let limit = u16::try_from(GROUP_ENDPOINTS_PER_FABRIC).unwrap();
    let groups: Vec<u16> = (0..u16::try_from(MAX_GROUPS_PER_FABRIC).unwrap())
        .map(|n| GROUP + n)
        .collect();
    let last = *groups.last().unwrap();
    let state = State::new();
    let lights = || -> Vec<EndpointDescription> { (2..limit + 2).map(|n| light(id(n))).collect() };

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            controller.provision(&groups).await?;
            for group in &groups {
                for endpoint in 2..limit + 2 {
                    assert_eq!(
                        controller.add_group(id(endpoint), *group, NAME).await?,
                        SUCCESS,
                        "endpoint {endpoint} joins group {group:#06x}"
                    );
                }
            }
            Ok(())
        },
    );

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            for group in [GROUP, last] {
                assert_eq!(
                    controller.view_group(id(limit + 1), group).await?,
                    (SUCCESS, String::from(NAME))
                );
            }
            controller.send_to_group(GROUP, ON).await?;
            let reached = controller.reached(usize::from(limit)).await;
            let expected: Vec<Reached> = (2..limit + 2).map(|n| command(n, ON)).collect();
            assert_eq!(reached, expected);
            Ok(())
        },
    );
}

/// The largest record a fabric can have because of its groups is stored and read again: every
/// key set with all its epoch keys, every group mapped, full and named. rs-matter has one
/// buffer for a record, and the rest of a fabric (certificates, access control entries) has
/// to fit next to this. The test prints the size.
#[test]
fn a_fabric_with_all_its_group_tables_full_fits_its_record() {
    const NAME: &str = "0123456789abcdef";
    /// What a fabric needs besides its groups at the most: four certificates of 400 bytes
    /// and its access control entries.
    const REST: usize = 8 * 1024;

    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let index = || Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
    let node = || new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let record = || storage.load("engine/rsmatter/1").unwrap().unwrap().len();
    load_stored_fabric(&*storage);
    let before = record();

    let full = node();
    let kv = full.kv(FacadeKvStore::new(Arc::clone(&storage), index()));
    full.startup(&kv).unwrap();
    full.with_state(|state| {
        let groups = state.fabrics.fabric_mut(FABRIC).unwrap().groups_mut();
        for n in 0..u16::try_from(MAX_GROUP_KEYS_PER_FABRIC).unwrap() {
            let mut key_set = GroupKeySet {
                group_key_set_id: 0x0F00 + n,
                ..Default::default()
            };
            for _ in 0..GROUP_MAX_EPOCH_KEYS {
                let mut key = GroupEpochKeyEntry {
                    epoch_key: Default::default(),
                    epoch_start_time: u64::MAX,
                };
                key.epoch_key.try_load_from_slice(&EPOCH_KEY).unwrap();
                key_set.epoch_keys.push(key).unwrap();
            }
            groups.key_set_add(key_set).unwrap();
        }
        for n in 0..u16::try_from(MAX_GROUPS_PER_FABRIC).unwrap() {
            let key_set = 0x0F00 + n % u16::try_from(MAX_GROUP_KEYS_PER_FABRIC).unwrap();
            groups.key_map_set_group(0x0F00 + n, key_set).unwrap();
            for endpoint in 0..u16::try_from(GROUP_ENDPOINTS_PER_FABRIC).unwrap() {
                groups.add(0x0F00 + endpoint, 0x0F00 + n, NAME).unwrap();
            }
        }
        let mut persist = FabricPersist::strict(&kv);
        persist.store_changed(state.fabrics, FABRIC).unwrap();
        persist.run().unwrap();
    });
    let of_groups = record() - before;
    println!(
        "{of_groups} bytes for the groups of a fabric, a fabric takes {} bytes of memory",
        size_of::<rs_matter::fabric::Fabric>()
    );
    assert!(
        of_groups + REST <= rs_matter::persist::KV_BUF_SIZE,
        "{of_groups} bytes for the groups of a fabric"
    );

    let again = node();
    let kv = again.kv(FacadeKvStore::new(Arc::clone(&storage), index()));
    again.startup(&kv).unwrap();
    again.with_state(|state| {
        let groups = state.fabrics.fabric(FABRIC).unwrap().groups();
        assert_eq!(groups.key_set_iter().count(), MAX_GROUP_KEYS_PER_FABRIC);
        assert_eq!(groups.key_map_iter().count(), MAX_GROUPS_PER_FABRIC);
        assert_eq!(groups.iter().count(), MAX_GROUPS_PER_FABRIC);
        assert!(
            groups
                .iter()
                .all(|group| group.endpoints.len() == GROUP_ENDPOINTS_PER_FABRIC)
        );
    });
}

/// A command of the Groups cluster that arrives for a group is carried out on its members:
/// a controller that may manage the group adds its members to a second group with one
/// message. The product hears nothing of it.
#[test]
fn a_group_command_for_the_groups_cluster_reaches_the_members() {
    const SECOND: u16 = 0x0201;
    let state = State::new();
    let lights = vec![light(id(2)), light(id(3)), light(id(4))];

    life(
        &test_only_crypto(),
        &state,
        lights,
        Product::Answers,
        async |controller| {
            controller.provision(&[GROUP, SECOND]).await?;
            let mut manage = AclEntry::new(None, Privilege::MANAGE, AuthMode::Group);
            manage.add_subject(u64::from(GROUP)).unwrap();
            controller.node.with_state(|state| {
                let fabric = state.fabrics.fabric_mut(FABRIC).unwrap();
                fabric.acl_add(manage).unwrap();
            });
            for endpoint in [2, 3] {
                assert_eq!(
                    controller.add_group(id(endpoint), GROUP, "").await?,
                    SUCCESS
                );
            }
            controller.add_group_through_group(GROUP, SECOND).await?;
            controller.settle(id(4)).await?;
            for endpoint in [2, 3] {
                assert_eq!(
                    controller.view_group(id(endpoint), SECOND).await?.0,
                    SUCCESS,
                    "endpoint {endpoint} is in the second group"
                );
            }
            assert_eq!(controller.view_group(id(4), SECOND).await?.0, NOT_FOUND);
            assert_eq!(controller.reached(1).await, [command(4, OFF)]);
            Ok(())
        },
    );
}

/// A group as large as the engine allows, whose members' product answers nothing: the
/// command reaches every member, and a client that asks one endpoint meanwhile has its
/// answer long before the product's time is up. The test prints both times, which is the
/// measurement of how the node holds up under a group of that size.
#[test]
fn a_full_group_is_switched_while_the_node_answers() {
    let limit = u16::try_from(GROUP_ENDPOINTS_PER_FABRIC).unwrap();
    assert!(limit >= 100, "a group takes a hundred lamps of one bridge");
    let witness = limit + 2;
    let state = State::new();
    let lights: Vec<EndpointDescription> = (2..=witness).map(|n| light(id(n))).collect();

    life(
        &test_only_crypto(),
        &state,
        lights,
        Product::AnswersOnly(id(witness)),
        async |controller| {
            controller.provision(&[GROUP]).await?;
            for endpoint in 2..witness {
                assert_eq!(
                    controller.add_group(id(endpoint), GROUP, "").await?,
                    SUCCESS
                );
            }
            let sent = Instant::now();
            controller.send_to_group(GROUP, ON).await?;
            let reached = controller.reached(usize::from(limit)).await;
            let all_reached = sent.elapsed();
            let expected: Vec<Reached> = (2..witness).map(|n| command(n, ON)).collect();
            assert_eq!(reached, expected);

            let asked = Instant::now();
            controller.exchange()?.on_off().toggle(witness).await?;
            let answered = asked.elapsed();
            println!(
                "group of {limit}: every member reached after {all_reached:?}, \
                 a client answered meanwhile after {answered:?}"
            );
            assert!(
                sent.elapsed() < PRODUCT_TIMEOUT / 3,
                "the node waited for the product: {:?}",
                sent.elapsed()
            );
            assert_eq!(controller.unanswered.borrow().len(), usize::from(limit));
            Ok(())
        },
    );
}

/// Removing the fabric removes its groups and its keys: nothing of the fabric stays in the
/// storage, a node that starts on it has no fabric, and the multicast address is left.
#[test]
fn removing_the_fabric_removes_its_groups_and_keys() {
    let state = State::new();
    let lights = || vec![light(id(2)), light(id(3))];

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            controller.provision(&[GROUP]).await?;
            assert_eq!(
                controller.add_group(id(2), GROUP, GROUP_NAME).await?,
                SUCCESS
            );
            assert_eq!(*controller.joined.0.borrow(), [group_address(GROUP)]);
            Ok(())
        },
    );
    let with_fabric = state.storage.present();
    let holds_key = |key: &String| {
        let value = state.storage.load(key).unwrap().unwrap_or_default();
        value.windows(EPOCH_KEY.len()).any(|w| w == EPOCH_KEY)
    };
    assert!(
        with_fabric.iter().any(holds_key),
        "the fabric is stored with its group key"
    );

    life(
        &test_only_crypto(),
        &state,
        lights(),
        Product::Answers,
        async |controller| {
            assert!((controller.remove_fabric)()?);
            while !controller.joined.0.borrow().is_empty() {
                Timer::after(embassy_time::Duration::from_millis(2)).await;
            }
            Ok(())
        },
    );
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(state.storage()).unwrap());
    let kv = node.kv(FacadeKvStore::new(state.storage(), index));
    node.startup(&kv).unwrap();
    assert_eq!(node.with_state(|state| state.fabrics.iter().count()), 0);
    // What is left in the storage has no byte of the group's key, and no fabric record.
    let after = state.storage.present();
    assert!(
        with_fabric.iter().any(|key| !after.contains(key)),
        "the fabric's record is gone: {after:?} after {with_fabric:?}"
    );
    if let Some(key) = after.iter().find(|key| holds_key(key)) {
        panic!("the epoch key is still stored under {key}");
    }
}

/// An update of the service that brings groups adds a cluster to endpoints the controllers
/// know already. They learn of it the way they learn of every change of the node's shape: the
/// endpoint lists the cluster and the node's `ConfigurationVersion` is higher than the one
/// they saw last. (The data versions of an endpoint are drawn anew at every start, so a
/// controller that kept an old one reads the endpoint again in any case.)
#[test]
fn an_update_that_adds_groups_is_announced() {
    let state = State::new();
    let before = || EndpointDescription {
        groups: false,
        ..light(id(2))
    };

    let old_version = life(
        &test_only_crypto(),
        &state,
        vec![before()],
        Product::Answers,
        async |controller| {
            assert!(!controller.server_list(id(2)).contains(&GROUPS));
            Ok(controller.configuration_version())
        },
    );

    life(
        &test_only_crypto(),
        &state,
        vec![light(id(2))],
        Product::Answers,
        async |controller| {
            assert!(controller.server_list(id(2)).contains(&GROUPS));
            assert!(
                controller.configuration_version() > old_version,
                "the configuration version moved on from {old_version}"
            );
            // And the cluster is served: the fabric that was there before can use it.
            controller.provision(&[GROUP]).await?;
            assert_eq!(
                controller.add_group(id(2), GROUP, GROUP_NAME).await?,
                SUCCESS
            );
            controller.send_to_group(GROUP, ON).await?;
            assert_eq!(controller.reached(1).await, [command(2, ON)]);
            Ok(())
        },
    );
}

/// Puts the state of a node with one fabric into `storage`, as a build without the feature
/// stored it.
fn load_stored_fabric(storage: &dyn Storage) {
    const STORED: &str = include_str!("../tests/vectors/fabric-stored-without-groups.txt");

    for line in STORED.lines().filter(|line| !line.starts_with('#')) {
        let (key, hex) = line.split_once(' ').unwrap();
        let value: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect();
        storage.store(key, &value).unwrap();
    }
}

/// A node that was commissioned before it had groups keeps its fabrics: the record a build
/// without the feature stored loads, with no group, no key set and no key map, and takes
/// them from then on.
#[test]
fn a_fabric_stored_without_groups_still_loads() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    load_stored_fabric(&*storage);

    // One life of the node on the storage: what it finds there, and what it does with it.
    let life = |script: &dyn Fn(&Matter<'_>, &MatterKvBlobStoreAccess<'_, FacadeKvStore>)| {
        let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
        let kv = node.kv(FacadeKvStore::new(Arc::clone(&storage), index));
        node.startup(&kv).unwrap();
        script(&node, &kv);
    };

    life(&|node, kv| {
        node.with_state(|state| {
            assert_eq!(state.fabrics.iter().count(), 1);
            let fabric = state.fabrics.fabric(FABRIC).unwrap();
            assert_eq!(fabric.fabric_id(), 0xF0A1);
            assert_eq!(fabric.node_id(), 0x0B07);
            assert_eq!(fabric.label(), "contract");
            let groups = fabric.groups();
            assert_eq!(groups.iter().count(), 0);
            assert_eq!(groups.key_set_iter().count(), 0);
            assert_eq!(groups.key_map_iter().count(), 0);
        });
        // The loaded fabric takes a group, and a build with groups stores it.
        node.with_state(|state| {
            let fabric = state.fabrics.fabric_mut(FABRIC).unwrap();
            let already = fabric.groups_mut().add(2, GROUP, GROUP_NAME).unwrap();
            assert!(!already);
            let mut persist = FabricPersist::new(kv);
            persist.store(fabric).unwrap();
            persist.run().unwrap();
        });
    });
    life(&|node, _| {
        node.with_state(|state| {
            let fabric = state.fabrics.fabric(FABRIC).unwrap();
            assert_eq!(fabric.fabric_id(), 0xF0A1);
            assert_eq!(fabric.groups().iter().count(), 1);
        });
    });
}

/// The group's key is a secret: nothing the node or rs-matter logs at the most verbose level
/// while the key is written, used and stored again has its bytes, as hex or as decimal
/// numbers, and the `Debug` output of what holds it has none either.
#[test]
fn the_group_key_is_never_logged() {
    let capture = capture();
    let recording = capture.record();
    let state = State::new();
    life(
        &test_only_crypto(),
        &state,
        vec![light(id(2))],
        Product::Answers,
        async |controller| {
            controller.provision(&[GROUP]).await?;
            assert_eq!(
                controller.add_group(id(2), GROUP, GROUP_NAME).await?,
                SUCCESS
            );
            controller.send_to_group(GROUP, ON).await?;
            controller.reached(1).await;
            // The key set as the node holds it.
            let held = controller.node.with_state(|state| {
                let groups = state.fabrics.fabric(FABRIC).unwrap().groups();
                format!("{:?}", groups.key_set_iter().collect::<Vec<_>>())
            });
            assert!(held.contains("GroupKeySet"), "{held}");
            log::trace!("the key set as the node holds it: {held}");
            Ok(())
        },
    );
    drop(recording);
    let lines = capture.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("KeySetWrite")
                || line.contains("key set as the node holds it")),
        "nothing was logged; the capture is not installed"
    );
    for line in &lines {
        assert!(
            !has_bytes(line, &EPOCH_KEY),
            "the epoch key is in the log: {line}"
        );
    }
}

/// Whether `line` has the first bytes of `secret` in order, as hex or as decimal numbers,
/// whatever separates them.
fn has_bytes(line: &str, secret: &[u8]) -> bool {
    // Enough bytes to tell the secret, few enough for a line that shortens it.
    let secret = &secret[..6];
    let numbers = |radix: u32| -> Vec<u8> {
        let digit = |c: char| c.is_digit(radix);
        line.split(|c: char| !digit(c))
            .filter(|token| !token.is_empty())
            .filter_map(|token| u8::from_str_radix(token, radix).ok())
            .collect()
    };
    let contiguous_hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    line.to_lowercase().contains(&contiguous_hex)
        || [10, 16]
            .into_iter()
            .any(|radix| numbers(radix).windows(secret.len()).any(|w| w == secret))
}

#[test]
fn has_bytes_finds_a_secret_in_every_notation() {
    assert!(has_bytes(
        "key [211, 122, 145, 78, 184, 5, 198]",
        &EPOCH_KEY
    ));
    assert!(has_bytes("key d37a914eb805c62f", &EPOCH_KEY));
    assert!(has_bytes("key D3:7A:91:4E:B8:05:C6", &EPOCH_KEY));
    assert!(has_bytes("key [d3, 7a, 91, 4e, b8, 05]", &EPOCH_KEY));
    assert!(!has_bytes("key [211, 122, 145, 78, 184, 6]", &EPOCH_KEY));
}
