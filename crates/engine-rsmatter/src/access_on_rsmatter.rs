//! Write privileges through rs-matter's own access control, in process: a controller node and
//! the engine's node, joined by an in-memory network over a CASE session that both sides set up
//! directly, write attributes with the privilege an access control entry grants the controller.
//!
//! The write travels as a real Write Request through rs-matter's transport, its Interaction
//! Model and its access check against the metadata the engine built from the product's
//! descriptions; what passes reaches the product as a write event, exactly as on a node that
//! runs over UDP.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::num::NonZeroU8;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::{
    AttributeId, ClusterDescription, ClusterId, DeviceType, DeviceTypeId, EndpointDescription,
    EndpointId, Event, MemoryStorage, Response, Storage, Value,
};
use rs_matter::Matter;
use rs_matter::acl::{AclEntry, AuthMode};
use rs_matter::crypto::{Crypto, test_only_crypto};
use rs_matter::dm::Privilege;
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
use rs_matter::dm::networks::SysNetifs;
use rs_matter::error::Error;
use rs_matter::im::{AttrDataTag, ImClient as _, ImStatusCode, ImStatusErrorCode};
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::respond::DefaultResponder;
use rs_matter::tlv::{TLVTag, ToTLV as _};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::{Address, NetworkReceive, NetworkSend, NoNetwork};
use rs_matter::transport::session::{NocCatIds, ReservedSession, SessionMode};
use rs_matter::utils::futures::{Coalesce as _, Either, select, select4};
use rs_matter::utils::sync::Notification;

use crate::channel::Shared;
use crate::handler::{DynamicHandler, TableMetadata};
use crate::matter::new_matter;
use crate::node::block_on;
use crate::store::{FacadeKvStore, KeyIndex};
use crate::table::Table;

const AGGREGATOR: EndpointId = EndpointId::new(1);
const DEVICE: EndpointId = EndpointId::new(2);
const THERMOSTAT: ClusterId = ClusterId::new(0x0201);
const OCCUPIED_HEATING_SETPOINT: AttributeId = AttributeId::new(0x0012);
const SYSTEM_MODE: AttributeId = AttributeId::new(0x001C);
/// A cluster rs-matter has no definition of, so the engine builds its metadata from the
/// description alone.
const VENDOR: ClusterId = ClusterId::new(0xFFF1_FC01);
const VENDOR_MANAGED: AttributeId = AttributeId::new(0x0001);
const VENDOR_OPERATED: AttributeId = AttributeId::new(0x0002);
const THERMOSTAT_DEVICE: DeviceTypeId = DeviceTypeId::new(0x0301);

/// The node ids of the two sides of the session.
const NODE_ID: u64 = 0x0000_0000_0000_0B01;
const CONTROLLER_ID: u64 = 0x0000_0000_0000_0C01;
/// The fabric both sides share.
const FABRIC: NonZeroU8 = NonZeroU8::MIN;
/// The peer address of the in-memory network; there is only one peer on each side.
pub(crate) const PEER: Address = Address::Udp(std::net::SocketAddr::V4(
    std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 5540),
));
/// How long the product side waits before it gives up on a write that should reach it.
const PRODUCT_TIMEOUT: Duration = Duration::from_secs(10);

/// A thermostat whose `SystemMode` and `OccupiedHeatingSetpoint` rs-matter knows (Manage and
/// Operate by the specification), with a vendor cluster whose first attribute is listed as
/// needing Manage to write and whose second is not.
fn thermostat() -> EndpointDescription {
    EndpointDescription {
        id: DEVICE,
        device_types: vec![DeviceType {
            id: THERMOSTAT_DEVICE,
            revision: 6,
        }],
        clusters: vec![
            ClusterDescription {
                id: THERMOSTAT,
                revision: 9,
                feature_map: 0x01,
                attributes: vec![OCCUPIED_HEATING_SETPOINT, SYSTEM_MODE],
                accepted_commands: vec![],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![SYSTEM_MODE],
            },
            ClusterDescription {
                id: VENDOR,
                revision: 1,
                feature_map: 0,
                attributes: vec![VENDOR_MANAGED, VENDOR_OPERATED],
                accepted_commands: vec![],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![VENDOR_MANAGED],
            },
        ],
        parent: None,
        initial_values: vec![
            (THERMOSTAT, OCCUPIED_HEATING_SETPOINT, Value::I16(2000)),
            (THERMOSTAT, SYSTEM_MODE, Value::U8(0)),
            (VENDOR, VENDOR_MANAGED, Value::U8(0)),
            (VENDOR, VENDOR_OPERATED, Value::U8(0)),
        ],
        tags: vec![],
        groups: false,
    }
}

/// One direction of the in-memory network: the packets in flight and a wake-up for the
/// receiver.
#[derive(Default)]
pub(crate) struct Wire {
    packets: RefCell<VecDeque<Vec<u8>>>,
    arrived: Notification,
}

/// The sending end of a [`Wire`].
pub(crate) struct Tx(pub(crate) Rc<Wire>);

/// The receiving end of a [`Wire`].
pub(crate) struct Rx(pub(crate) Rc<Wire>);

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

/// Puts a fabric on `matter` and a CASE session to `peer` in it, without keys: both sides of
/// the in-memory network set up the same session directly instead of running CASE. Returns the
/// session's id.
fn join(matter: &Matter<'_>, crypto: impl Crypto, local: u64, peer: u64) -> u32 {
    matter.with_state(|state| {
        let fabric = state.fabrics.add_with_post_init(|_| Ok(())).unwrap();
        assert_eq!(fabric.fab_idx(), FABRIC);
    });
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

/// What happened to the writes of one controller.
#[derive(Debug, PartialEq)]
struct Outcome {
    /// The status the node answered for each write, in order.
    statuses: Vec<ImStatusCode>,
    /// The writes that reached the product, as (cluster, attribute, value).
    reached: Vec<(ClusterId, AttributeId, Value)>,
}

/// Starts the engine's node with [`thermostat`], lets a controller that holds `privilege` on
/// the fabric write each of `attributes` in turn (the first gets the `u8` 1, the second 2, and
/// so on), and answers every write that reaches the product with success.
fn write_with(privilege: Privilege, attributes: &[(ClusterId, AttributeId)]) -> Outcome {
    let crypto = test_only_crypto();

    // The engine's node, built like the running node but on the in-memory network.
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let node = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
    let kv = node.kv(FacadeKvStore::new(storage, index));
    node.startup(&kv).unwrap();
    join(&node, &crypto, NODE_ID, CONTROLLER_ID);
    let mut entry = AclEntry::new(None, privilege, AuthMode::Case);
    entry.add_subject(CONTROLLER_ID).unwrap();
    node.with_state(|state| {
        state
            .fabrics
            .fabric_mut(FABRIC)
            .unwrap()
            .acl_add(entry)
            .unwrap();
    });

    let table = Rc::new(RefCell::new(Table::new(AGGREGATOR, 4)));
    table.borrow_mut().add(thermostat()).unwrap();
    let shared = Arc::new(Shared::new());
    let handler = DynamicHandler::new(
        Rc::clone(&table),
        Arc::clone(&shared),
        PRODUCT_TIMEOUT,
        &node,
    );
    let data_model = (
        TableMetadata(Rc::clone(&table)),
        EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(&node, crypto.rand().unwrap())
            .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
    );
    let buffers: MatterBuffers = MatterBuffers::new();
    let im_state: InteractionModelState = InteractionModelState::new();
    let im = InteractionModel::new(&node, &crypto, &buffers, data_model, &kv, &im_state);
    let responder = DefaultResponder::new(&im);

    // The controller: a bare node with the other side of the session.
    let controller = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5541);
    let controller_session = join(&controller, &crypto, CONTROLLER_ID, NODE_ID);

    let to_node = Rc::new(Wire::default());
    let to_controller = Rc::new(Wire::default());

    let reached = RefCell::new(Vec::new());
    let product = async {
        loop {
            let event = poll_fn(|cx| shared.poll_event(cx)).await;
            if let Ok(Event::WriteRequested {
                correlation,
                cluster,
                attribute,
                value,
                ..
            }) = event
            {
                reached.borrow_mut().push((cluster, attribute, value));
                shared.respond(correlation, Response::success()).unwrap();
            }
        }
    };

    let writes = async {
        let mut statuses = Vec::new();
        for (index, (cluster, attribute)) in attributes.iter().enumerate() {
            let value = u8::try_from(index + 1).unwrap();
            let exchange = Exchange::initiate_for_session(
                controller.transport(),
                &crypto,
                controller_session,
            )?;
            let handle = exchange
                .write_with(None, |builder| {
                    builder
                        .write_requests()?
                        .push()?
                        .path(DEVICE.raw(), cluster.raw(), attribute.raw())?
                        .data(|w| value.to_tlv(&TLVTag::Context(AttrDataTag::Data as u8), w))?
                        .end()?
                        .end()?
                        .end()
                })
                .await?;
            let response = handle.response()?;
            for status in &response.write_responses {
                statuses.push(status?.status.status);
            }
        }
        Ok::<_, Error>(statuses)
    };

    let finished = block_on(select(
        writes,
        select4(
            node.run(
                &crypto,
                Tx(Rc::clone(&to_controller)),
                Rx(Rc::clone(&to_node)),
                NoNetwork,
            ),
            controller.run(
                &crypto,
                Tx(Rc::clone(&to_node)),
                Rx(Rc::clone(&to_controller)),
                NoNetwork,
            ),
            select(responder.run::<4, 4>(), im.run()).coalesce(),
            async {
                product.await;
                Ok(())
            },
        )
        .coalesce(),
    ));
    let statuses = match finished {
        Either::First(statuses) => statuses.expect("the writes were answered"),
        Either::Second(result) => {
            panic!("a node stopped before the writes were answered: {result:?}")
        }
    };
    Outcome {
        statuses,
        reached: reached.into_inner(),
    }
}

/// `SystemMode` needs Manage (rs-matter's Thermostat definition, the Matter specification and
/// the product's manage list agree): a controller with Operate is refused with
/// `UNSUPPORTED_ACCESS` and the product never sees the write.
#[test]
fn system_mode_write_with_operate_is_unsupported_access() {
    let outcome = write_with(Privilege::OPERATE, &[(THERMOSTAT, SYSTEM_MODE)]);
    assert_eq!(
        outcome,
        Outcome {
            statuses: vec![ImStatusCode::Error(ImStatusErrorCode::UnsupportedAccess)],
            reached: vec![],
        }
    );
}

/// With Manage the `SystemMode` write reaches the product, which decides on it as before.
#[test]
fn system_mode_write_with_manage_reaches_the_product() {
    let outcome = write_with(Privilege::MANAGE, &[(THERMOSTAT, SYSTEM_MODE)]);
    assert_eq!(
        outcome,
        Outcome {
            statuses: vec![ImStatusCode::Success],
            reached: vec![(THERMOSTAT, SYSTEM_MODE, Value::U8(1))],
        }
    );
}

/// An attribute of a cluster rs-matter does not know gets its privilege from the product's
/// manage list alone: listed, Operate is refused and Manage passes; not listed, Operate
/// passes, as it did before there was a list.
#[test]
fn manage_list_guards_attributes_rs_matter_does_not_know() {
    let writes = [(VENDOR, VENDOR_MANAGED), (VENDOR, VENDOR_OPERATED)];
    assert_eq!(
        write_with(Privilege::OPERATE, &writes),
        Outcome {
            statuses: vec![
                ImStatusCode::Error(ImStatusErrorCode::UnsupportedAccess),
                ImStatusCode::Success
            ],
            reached: vec![(VENDOR, VENDOR_OPERATED, Value::U8(2))],
        }
    );
    assert_eq!(
        write_with(Privilege::MANAGE, &writes),
        Outcome {
            statuses: vec![ImStatusCode::Success, ImStatusCode::Success],
            reached: vec![
                (VENDOR, VENDOR_MANAGED, Value::U8(1)),
                (VENDOR, VENDOR_OPERATED, Value::U8(2)),
            ],
        }
    );
}

/// Attributes outside the manage list keep Operate: the thermostat's occupied heating setpoint
/// is written by an operator, and a viewer may write nothing.
#[test]
fn attributes_outside_the_list_keep_operate() {
    assert_eq!(
        write_with(
            Privilege::OPERATE,
            &[(THERMOSTAT, OCCUPIED_HEATING_SETPOINT)]
        ),
        Outcome {
            statuses: vec![ImStatusCode::Success],
            reached: vec![(THERMOSTAT, OCCUPIED_HEATING_SETPOINT, Value::U8(1))],
        }
    );
    assert_eq!(
        write_with(
            Privilege::VIEW,
            &[
                (THERMOSTAT, OCCUPIED_HEATING_SETPOINT),
                (VENDOR, VENDOR_OPERATED)
            ]
        ),
        Outcome {
            statuses: vec![
                ImStatusCode::Error(ImStatusErrorCode::UnsupportedAccess),
                ImStatusCode::Error(ImStatusErrorCode::UnsupportedAccess)
            ],
            reached: vec![],
        }
    );
}
