//! The engine thread: builds the rs-matter node from the facade's inputs and drives it with a
//! single-threaded executor until the product stops it.
//!
//! Everything rs-matter owns lives on this thread's stack for the life of the node: the
//! interaction model, the responder, the sockets and the endpoint table. Only the `Matter`
//! object, and with it the session table, is on the heap.
//! The product side reaches them only through the request queue in [`Shared`], which the
//! service loop below drains next to rs-matter's own jobs (transport, mDNS, responders,
//! interaction model).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::net::{Ipv4Addr, UdpSocket};
use std::num::NonZeroU8;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use async_io::Async;
use embassy_time::Timer;
use matter_rs_engine::{
    Attestation, AttributeId, AttributeValue, CommissioningState, EndpointId, Error, FabricIndex,
    FabricInfo, NetworkConfig, NodeIdentity, NodeRole, StopReason, Storage, Value, VendorId,
    Window, bridged_device,
};
use rs_matter::Matter;
use rs_matter::crypto::{Crypto, default_crypto};
use rs_matter::dm::clusters::basic_info::{BasicInfoConfig, PairingHintFlags};
use rs_matter::dm::clusters::decl::basic_information::AttributeId as BasicInformation;
use rs_matter::dm::devices::DEV_TYPE_AGGREGATOR;
use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
use rs_matter::dm::networks::SysNetifs;
use rs_matter::dm::{
    AttrChangeNotifier, DataModel, Dataver, EVENT_DATA_TAG, EventEmitter, HandlerContext,
};
use rs_matter::im::ReportDataHandler;
use rs_matter::im::encoding::EventPriority;
use rs_matter::im::subscriptions::DEFAULT_MAX_SUBSCRIPTIONS;
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::respond::{DefaultResponder, Responder};
use rs_matter::sc::pase::{
    CommWindowState, MAX_COMM_WINDOW_TIMEOUT_SECS, MIN_COMM_WINDOW_TIMEOUT_SECS,
};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::MatterLocalService;
use rs_matter::transport::network::mdns::builtin::{BuiltinMdns, Host};
#[cfg(any(feature = "ble-transport", feature = "ble-advertise"))]
use rs_matter::transport::network::{Address, ChainedNetwork};
use rs_matter::transport::proto::sc::{SCStatusCodes, sc_write};
use rs_matter::transport::session::{Session, SessionMode, SessionState};
use rs_matter::utils::futures::{Coalesce, Either, select, select4};
use rs_matter::utils::storage::pooled::{Buffers, ByteBuffers};

use crate::addresses::{AddressWatch, Interfaces, Step};
#[cfg(feature = "ble-advertise")]
use crate::advertise::Advertiser;
use crate::attestation::NodeAttestation;
use crate::changes::{ChangeWatch, Snapshot};
use crate::channel::{Reply, Request, Shared};
use crate::clock::{HostClock, ReadClock, TimeSync};
#[cfg(feature = "ble-transport")]
use crate::controller::bluetooth::Bluetooth;
#[cfg(feature = "controller")]
use crate::controller::discovery::Tee;
#[cfg(feature = "controller")]
use crate::controller::interact::Link;
#[cfg(feature = "controller")]
use crate::controller::state::{
    Context as ControllerContext, Controller, handle_command, run as run_controller,
};
use crate::error::facade_error;
use crate::events::EVENT_BUFFER_SIZE;
use crate::handler::{DynamicHandler, TableMetadata};
use crate::hold::Hold;
use crate::matter::new_matter;
#[cfg(feature = "groups")]
use crate::multicast::GroupAddresses;
use crate::network;
use crate::pairing;
use crate::receive::SocketReceive;
use crate::respond::{Door, RESPONDERS};
use crate::store::{FacadeKvStore, KeyIndex};
use crate::table::{Changed, DESCRIPTOR, PARTS_LIST, Table, ValuePath};
#[cfg(feature = "controller")]
use crate::tasks::LocalTasks;
use crate::tlv::write_event_fields;

/// How long the interaction model keeps running after the shut-down event, so that subscribers
/// receive it and deferred persistence can flush.
const SHUTDOWN_GRACE: embassy_time::Duration = embassy_time::Duration::from_millis(500);

/// How long telling the peers that their sessions are closed may take when the node stops.
/// The messages are not acknowledged, so this bounds nothing but the time the network takes
/// to accept them; a peer that is gone costs nothing.
const GOODBYE_LIMIT: embassy_time::Duration = embassy_time::Duration::from_millis(500);

/// The size of the engine thread's stack: rs-matter's objects live on it.
pub(crate) const THREAD_STACK_SIZE: usize = 16 * 1024 * 1024;

/// The longest node label Basic Information stores, in bytes.
const MAX_NODE_LABEL_LEN: usize = 32;

/// How many requests that found no free responder for half a second are answered "busy" at
/// the same time. Over UDP such a request is dropped long before for its sender to
/// retransmit, so these answer only what arrives over Bluetooth.
const BUSY_RESPONDERS: usize = 4;

/// How many subscribers the node reports to at the same time.
///
/// A report waits for its subscriber: a controller that needs twenty seconds for a long
/// report holds one reporter that long. With one reporter the others wait behind it and lose
/// their subscriptions when their maximum interval passes meanwhile. Four cover the fabrics
/// a bridge is usually paired with; a fifth slow subscriber at the same time waits for one
/// of them. A reporter costs its place in the Interaction Model's job and, while its report
/// is under way, one buffer of [`NodeBuffers`].
const REPORTERS: usize = 4;

/// The buffers of the Interaction Model: two for each responder (the request and its
/// answer) and one for each reporter, so that a report never fails for want of a buffer
/// while requests are answered.
type NodeBuffers = MatterBuffers<{ 2 * RESPONDERS + REPORTERS }>;

// The room for changed attributes that are not reported to every subscriber yet. With
// rs-matter's default of 16 a bridge with many devices reports whole endpoints, and then
// everything, instead of the values that changed. The workspace manifest selects the feature.
const _: () = assert!(
    rs_matter::im::subscriptions::MAX_CHANGED_ATTRS == 256,
    "rs-matter is built without its feature `max-changed-attrs-256`"
);

/// The attributes of Basic Information the node leaves out, because the product says nothing
/// about them: those Matter makes optional.
fn unreported(identity: &NodeIdentity) -> Vec<AttributeId> {
    let product = &identity.product;
    [
        (
            BasicInformation::ManufacturingDate,
            &product.manufacturing_date,
        ),
        (BasicInformation::PartNumber, &product.part_number),
        (BasicInformation::ProductURL, &product.product_url),
        (BasicInformation::ProductLabel, &product.product_label),
        (BasicInformation::SerialNumber, &identity.serial_number),
    ]
    .into_iter()
    .filter(|(_, value)| value.is_none())
    .map(|(attribute, _)| AttributeId::new(attribute as u32))
    .collect()
}

/// Everything the engine thread needs to build the node.
pub(crate) struct NodeConfig {
    pub(crate) identity: NodeIdentity,
    pub(crate) network: NetworkConfig,
    pub(crate) attestation: Attestation,
    pub(crate) role: NodeRole,
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) response_timeout: Duration,
    pub(crate) endpoint_capacity: usize,
    pub(crate) interfaces: Interfaces,
    /// The clock of the host, which the node takes its time from.
    pub(crate) host_clock: ReadClock,
    #[cfg(test)]
    pub(crate) floods: Option<crate::flood::Floods>,
    /// What makes the node a device that takes firmware updates, in the tests of them.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) requestor: Option<Arc<crate::controller::update_device::Script>>,
    /// How a commissioning comes back to a device that is busy.
    #[cfg(feature = "controller")]
    pub(crate) busy_retry: crate::controller::commission::BusyRetry,
    /// How long a device the controller updated may still say that it is.
    #[cfg(feature = "controller")]
    pub(crate) notice_grace: std::time::Duration,
    /// The Bluetooth radio of the controller, when the product gave it one.
    #[cfg(feature = "ble-transport")]
    pub(crate) radio: Option<Arc<dyn crate::ble::Radio>>,
    /// How long a commissioning looks and connects over Bluetooth.
    #[cfg(feature = "ble-transport")]
    pub(crate) bluetooth_times: crate::controller::bluetooth::BluetoothTimes,
    /// What the node advertises itself through over Bluetooth, when the product gave it
    /// something.
    #[cfg(feature = "ble-advertise")]
    pub(crate) beacon: Option<Arc<dyn crate::ble::Beacon>>,
    /// Why the node has nothing to advertise with although it was asked to.
    #[cfg(feature = "ble-advertise")]
    pub(crate) no_beacon: Option<matter_rs_engine::BluetoothFault>,
    /// The times of the advertising job.
    #[cfg(feature = "ble-advertise")]
    pub(crate) patience: crate::advertise::Patience,
    /// What the node sets up the Wi-Fi of its host through, when the product gave it
    /// something.
    #[cfg(feature = "host-wifi")]
    pub(crate) host_wifi: Option<Arc<dyn matter_rs_engine::HostWifi>>,
    /// What says whether the host has a network, in place of its interfaces.
    #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
    pub(crate) host_network: Option<crate::hostnet::Judge>,
    /// Whether the node takes updates of its own software.
    #[cfg(feature = "self-update")]
    pub(crate) takes_updates: bool,
    /// How long the node waits for a provider of them.
    #[cfg(feature = "self-update")]
    pub(crate) update_patience: crate::self_update::Patience,
}

/// What the node knows about the network of its host, and what it does about the Wi-Fi of
/// that host; nothing in a build that has neither.
struct HostSide {
    #[cfg(any(feature = "ble-advertise", feature = "host-wifi"))]
    network: crate::hostnet::HostNetwork,
    #[cfg(feature = "host-wifi")]
    wifi: crate::host_wifi::WifiSetup,
}

impl HostSide {
    /// What the node says about the Wi-Fi of its host.
    fn wifi_state(&self) -> matter_rs_engine::HostWifiState {
        #[cfg(feature = "host-wifi")]
        {
            self.wifi.state(&self.network)
        }
        #[cfg(not(feature = "host-wifi"))]
        {
            matter_rs_engine::HostWifiState::OFF
        }
    }

    /// Keeps what the node knows current and does what was asked of the Wi-Fi of the host.
    /// Never returns.
    async fn run(&self) -> Result<(), rs_matter::error::Error> {
        #[cfg(feature = "host-wifi")]
        {
            select(self.network.run(), self.wifi.run(&self.network))
                .coalesce()
                .await
        }
        #[cfg(all(feature = "ble-advertise", not(feature = "host-wifi")))]
        {
            self.network.run().await
        }
        #[cfg(not(any(feature = "ble-advertise", feature = "host-wifi")))]
        {
            core::future::pending().await
        }
    }
}

/// The node as one that takes updates of its own software; nothing in a build without it.
#[cfg(feature = "self-update")]
type OwnUpdates = crate::self_update::State;
#[cfg(not(feature = "self-update"))]
type OwnUpdates = ();

/// The advertising side of the node; nothing in a build without it.
#[cfg(feature = "ble-advertise")]
type OnAir = Advertiser;
#[cfg(not(feature = "ble-advertise"))]
type OnAir = ();

/// What the node does about advertising over Bluetooth.
#[cfg(feature = "ble-advertise")]
fn advertising(air: &OnAir) -> matter_rs_engine::BluetoothAdvertising {
    air.state()
}

#[cfg(not(feature = "ble-advertise"))]
fn advertising((): &OnAir) -> matter_rs_engine::BluetoothAdvertising {
    matter_rs_engine::BluetoothAdvertising::Off
}

/// The pairing information of the node: its QR code names Bluetooth while the node would
/// be advertised there, which is while its host has no network. A commissioner that reads
/// Bluetooth in a code looks there first, and finds nothing of a node on a network.
#[cfg(feature = "ble-advertise")]
fn pairing_info(
    identity: &NodeIdentity,
    air: &OnAir,
    host: &HostSide,
) -> Result<matter_rs_engine::PairingInfo, crate::Error> {
    if air.is_on() && !host.network.online() {
        pairing::pairing_info_with_bluetooth(identity)
    } else {
        pairing::pairing_info_for(identity)
    }
}

#[cfg(not(feature = "ble-advertise"))]
fn pairing_info(
    identity: &NodeIdentity,
    (): &OnAir,
    _host: &HostSide,
) -> Result<matter_rs_engine::PairingInfo, crate::Error> {
    pairing::pairing_info_for(identity)
}

/// The body of the engine thread.
pub(crate) fn run_thread(
    config: NodeConfig,
    shared: Arc<Shared>,
    started: Reply<Result<u16, Error>>,
) {
    let mut started = Some(started);
    let mut stop_reply = None;
    let outcome = run_node(config, &shared, &mut started, &mut stop_reply);
    match outcome {
        Ok(()) => {
            log::info!("node stopped");
            shared.finish(StopReason::Requested);
        }
        Err(error) => match started.take() {
            Some(started) => {
                log::error!("node failed to start: {error}");
                shared.abort();
                started.complete(Err(error));
            }
            None => {
                log::error!("node failed: {error}");
                shared.finish(StopReason::Failed(error.to_string()));
            }
        },
    }
    if let Some(reply) = stop_reply {
        reply.complete(Ok(()));
    }
}

/// Runs a future to completion on this thread, parking it between polls.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

fn io_error(what: &str, error: &std::io::Error) -> Error {
    Error::Engine(format!("{what}: {error}"))
}

/// Builds and runs the node. Returns when the product stops it, or with the error that ended
/// it.
fn run_node(
    config: NodeConfig,
    shared: &Arc<Shared>,
    started: &mut Option<Reply<Result<u16, Error>>>,
    stop_reply: &mut Option<Reply<Result<(), Error>>>,
) -> Result<(), Error> {
    let NodeConfig {
        identity,
        network,
        attestation,
        role,
        storage,
        response_timeout,
        endpoint_capacity,
        interfaces,
        host_clock,
        #[cfg(test)]
        floods,
        #[cfg(all(test, feature = "controller"))]
        requestor,
        #[cfg(feature = "controller")]
        busy_retry,
        #[cfg(feature = "controller")]
        notice_grace,
        #[cfg(feature = "ble-transport")]
        radio,
        #[cfg(feature = "ble-transport")]
        bluetooth_times,
        #[cfg(feature = "ble-advertise")]
        beacon,
        #[cfg(feature = "ble-advertise")]
        no_beacon,
        #[cfg(feature = "ble-advertise")]
        patience,
        #[cfg(feature = "host-wifi")]
        host_wifi,
        #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
        host_network,
        #[cfg(feature = "self-update")]
        takes_updates,
        #[cfg(feature = "self-update")]
        update_patience,
    } = config;
    let NodeRole::Bridge { aggregator } = role else {
        return Err(Error::Unsupported {
            operation: "this node role",
        });
    };
    let attestation = NodeAttestation::from_facade(attestation)?;
    // A node that can give its host a network starts on a host without one, and waits
    // for the interface it will announce itself on.
    #[cfg(feature = "host-wifi")]
    let may_wait = host_wifi.is_some();
    #[cfg(not(feature = "host-wifi"))]
    let may_wait = false;
    // Such a node, when it is told no interface, chooses among those that can be the
    // network of its host: the bridge of a container runtime, which has an address
    // before the host has a network, is not where it is looked for later. Every other
    // node chooses as it always did.
    let interfaces = if may_wait && network.interface.is_none() {
        interfaces.uplinks_only()
    } else {
        interfaces
    };
    let interface = match interfaces.select(&network) {
        Ok(interface) => Some(interface),
        Err(_) if may_wait => None,
        Err(error) => return Err(error),
    };
    #[cfg(all(test, any(feature = "ble-advertise", feature = "host-wifi")))]
    let judge = host_network;
    #[cfg(all(not(test), any(feature = "ble-advertise", feature = "host-wifi")))]
    let judge = None;
    let host = HostSide {
        #[cfg(any(feature = "ble-advertise", feature = "host-wifi"))]
        network: crate::hostnet::HostNetwork::new(&interfaces, &network, judge),
        #[cfg(feature = "host-wifi")]
        wifi: {
            // Asked once before the node exists: what the backend says decides what the
            // node is to a commissioner.
            let probed = host_wifi
                .as_ref()
                .map_or(Ok(()), |backend| block_on(backend.probe()));
            if let (Some(backend), Err(fault)) = (&host_wifi, probed) {
                log::warn!(
                    "the Wi-Fi of the host cannot be set up through {}: {fault}",
                    backend.name()
                );
            }
            crate::host_wifi::WifiSetup::new(host_wifi, probed)
        },
    };
    let host = &host;

    // What the product does not say is empty here, and the table takes the attribute off
    // Basic Information where Matter allows that.
    fn text(value: &Option<String>) -> &str {
        value.as_deref().unwrap_or_default()
    }
    let product = &identity.product;
    let basic_info = BasicInfoConfig {
        vendor_name: &identity.vendor_name,
        vid: identity.vendor_id.raw(),
        product_name: &identity.product_name,
        pid: identity.product_id.raw(),
        hw_ver: product.hardware_version.unwrap_or(0),
        hw_ver_str: text(&product.hardware_version_string),
        manufacturing_date: text(&product.manufacturing_date),
        part_number: text(&product.part_number),
        product_url: text(&product.product_url),
        product_label: text(&product.product_label),
        sw_ver: identity.software_version,
        sw_ver_str: &identity.software_version_string,
        serial_no: text(&identity.serial_number),
        unique_id: &identity.unique_id,
        device_name: &identity.product_name,
        // The commissionable DNS-SD record carries these two. The device type of the root
        // node's function lets a commissioner show what it found before it connects. The
        // pairing hint must not be zero when the key is present, and rs-matter always
        // writes the key: the node enters commissioning mode when it is started
        // uncommissioned (power cycle), anything else is in the manual.
        device_type: Some(DEV_TYPE_AGGREGATOR.dtype),
        pairing_hint: PairingHintFlags::POWER_CYCLE | PairingHintFlags::DEVICE_MANUAL,
        ..BasicInfoConfig::new()
    };
    // The Matter socket is bound before the node exists: with port 0 the system picks the
    // port, and rs-matter advertises whatever port it is given over DNS-SD, so it gets the
    // port actually bound, never the configured 0.
    let matter_socket = network::bind_matter_socket(&network)
        .map_err(|e| io_error("binding the Matter socket", &e))?;
    let port = matter_socket
        .local_addr()
        .map_err(|e| io_error("reading the Matter socket's address", &e))?
        .port();
    let matter = new_matter(
        &basic_info,
        pairing::commissioning_data(&identity)?,
        attestation.as_dyn(),
        port,
    );
    let matter: &Matter<'_> = &matter;

    let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).map_err(Error::Storage)?);
    let kv = matter.kv(FacadeKvStore::new(Arc::clone(&storage), Arc::clone(&index)));
    matter.startup(&kv).map_err(|e| facade_error(&e))?;
    // This start counts: General Diagnostics' `RebootCount` goes up with every start of the
    // node. rs-matter leaves the one write to its product, so that a device in a boot loop
    // does not wear out its flash; a service on a disk has no such worry. A controller tells
    // by this count that a device started again without a new firmware version.
    matter
        .persist_reboot_count(&kv)
        .map_err(|e| facade_error(&e))?;
    // From the start on; nobody can have subscribed to anything yet.
    let clock = HostClock::new(host_clock);
    clock.follow(matter, &());
    apply_node_label(matter, &identity.node_label);

    let crypto = default_crypto(rand::rng(), attestation.private_key());
    let buffers = NodeBuffers::new();
    let im_state: InteractionModelState<DEFAULT_MAX_SUBSCRIPTIONS, EVENT_BUFFER_SIZE> =
        InteractionModelState::new();

    let table = Rc::new(RefCell::new(
        Table::new(aggregator, endpoint_capacity).leaving_out(&unreported(&identity)),
    ));
    let handler = DynamicHandler::new(
        Rc::clone(&table),
        Arc::clone(shared),
        response_timeout,
        matter,
    );
    let rand = crypto.rand().map_err(|e| facade_error(&e.into()))?;
    #[cfg(not(feature = "host-wifi"))]
    let system = EthSysHandlerBuilder::new()
        .netif_diag(&SysNetifs)
        .build(matter, rand);
    // The same clusters with the same settings, in rs-matter's chain for a node whose kind
    // of network is known only while it runs: Network Commissioning works on the Wi-Fi
    // setup, which answers as rs-matter's Ethernet types do while the node is one on
    // Ethernet.
    #[cfg(feature = "host-wifi")]
    let net_ctl = host.wifi.controller(&host.network);
    #[cfg(feature = "host-wifi")]
    let system = rs_matter::dm::endpoints::any_net_handler(
        matter,
        &true,
        &(),
        &SysNetifs,
        &(),
        &net_ctl,
        &(),
        host.wifi.networks(),
        &net_ctl,
        rs_matter::dm::Async(rs_matter::dm::endpoints::root_handler(
            matter,
            &(),
            crypto.rand().map_err(|e| facade_error(&e.into()))?,
        )),
        rand,
    );
    let time_sync = TimeSync::new(
        Dataver::new_rand(&mut crypto.rand().map_err(|e| facade_error(&e.into()))?),
        matter,
        &clock,
    );
    // A node with a controller is the provider of the firmware updates the controller gives:
    // the cluster answers from the update in progress, and is listed on the root endpoint
    // only while the controller is started.
    #[cfg(feature = "controller")]
    let updates = Rc::new(crate::controller::update::Updates::with_grace(notice_grace));
    #[cfg(feature = "controller")]
    let system = system.chain(
        crate::controller::update::serves,
        rs_matter::dm::clusters::ota_prov::OtaProviderHandler::new(
            Dataver::new_rand(&mut crypto.rand().map_err(|e| facade_error(&e.into()))?),
            matter,
            crate::controller::update::Registry(Rc::clone(&updates)),
        )
        .adapt(),
    );
    // In the tests of the updates a node can be the device that takes one.
    #[cfg(all(test, feature = "controller"))]
    let requestor_state = crate::controller::update_device::State::new();
    #[cfg(all(test, feature = "controller"))]
    let scripted = {
        use crate::controller::update_device::{CLUSTER, Device};
        if requestor.is_some() {
            table.borrow_mut().set_root_cluster(&CLUSTER, true);
        }
        let dataver = Dataver::new_rand(&mut crypto.rand().map_err(|e| facade_error(&e.into()))?);
        Device::new(requestor, matter, &requestor_state, dataver)
    };
    #[cfg(all(test, feature = "controller", not(feature = "self-update")))]
    let system = system.chain(
        crate::controller::update_device::serves,
        rs_matter::dm::Async(scripted),
    );
    // A node that takes updates of its own software is an OTA requestor: the cluster and
    // the device type are on the root endpoint of such a node and of no other. The handler
    // is in the chain of every node of a build that can, because the chain is a type; on
    // a node that takes none the cluster is not listed, so no request reaches the handler,
    // which would refuse it, and the handler does nothing.
    #[cfg(feature = "self-update")]
    let own_updates = crate::self_update::State::new(takes_updates, update_patience);
    #[cfg(all(test, feature = "controller", feature = "self-update"))]
    let test_requestor = scripted.is_scripted();
    #[cfg(all(not(all(test, feature = "controller")), feature = "self-update"))]
    let test_requestor = false;
    #[cfg(feature = "self-update")]
    let system = {
        if takes_updates {
            table
                .borrow_mut()
                .set_ota_requestor(&crate::self_update::CLUSTER);
        }
        let dataver = Dataver::new_rand(&mut crypto.rand().map_err(|e| facade_error(&e.into()))?);
        let requestor = crate::self_update::Requestor::new(matter, &own_updates, shared, dataver);
        #[cfg(all(test, feature = "controller"))]
        let requestor = if test_requestor {
            requestor.scripted(scripted)
        } else {
            requestor
        };
        system.chain(
            |endpoint, cluster| {
                endpoint == ROOT_ENDPOINT_ID && cluster == crate::self_update::CLUSTER.id
            },
            rs_matter::dm::Async(requestor),
        )
    };
    #[cfg(not(feature = "self-update"))]
    let own_updates = ();
    let data_model = (
        TableMetadata(Rc::clone(&table)),
        system
            .chain(TimeSync::serves, rs_matter::dm::Async(time_sync))
            .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
    );
    let mdns_start = match &interface {
        Some(interface) => Some(
            network::bind_mdns_socket(&network, interface)
                .map_err(|e| io_error("binding the mDNS socket", &e))?,
        ),
        None => None,
    };
    // The interface the node sends its multicasts on, when it has one and joined there.
    #[cfg(any(feature = "controller", feature = "groups"))]
    let scope_at_start = interface
        .as_ref()
        .filter(|_| mdns_start.as_ref().is_some_and(|(_, joined)| *joined))
        .map(|interface| interface.index);
    // The controller's state exists with the node, started or not: it knows which fabric of
    // the table is the controller's, and it takes the reports devices send.
    #[cfg(feature = "controller")]
    let controller = Controller::new(matter, Arc::clone(&storage), scope_at_start)
        .with_busy_retry(busy_retry)
        .with_updates(Rc::clone(&updates));
    #[cfg(feature = "controller")]
    let im = InteractionModel::new_with_reports(
        matter,
        &crypto,
        &buffers,
        data_model,
        &kv,
        &controller,
        &im_state,
    );
    #[cfg(not(feature = "controller"))]
    let im = InteractionModel::new(matter, &crypto, &buffers, data_model, &kv, &im_state);
    // The requestor notes the version the node runs at every start, and only the requestor
    // does: the record says that the node took updates when it started last.
    #[cfg(feature = "self-update")]
    let took_updates = index.has(rs_matter::persist::RUNNING_VERSION_KEY);
    block_on(im.startup()).map_err(|e| facade_error(&e))?;
    // A node that takes updates now and did not before, or the other way round, has
    // another root endpoint than the one its clients know. One that takes none any more
    // forgets the default providers too: they belong to fabrics, and nothing would take
    // them away with their fabric while the requestor is not at work.
    #[cfg(feature = "self-update")]
    if took_updates != takes_updates && !test_requestor {
        // Counted first: the record that is removed next is what says that there is
        // something to count, so a node that ends in between counts it once more at its
        // next start and loses nothing. The other way round cannot be had: the record of
        // a node that takes updates now was written by rs-matter's requestor during the
        // start above, and the version cannot be counted before that start.
        im.bump_configuration_version()
            .map_err(|e| facade_error(&e))?;
        if !takes_updates {
            index
                .forget(rs_matter::persist::OTA_PROVIDERS_KEY)
                .and(index.forget(rs_matter::persist::RUNNING_VERSION_KEY))
                .map_err(Error::Storage)?;
        }
    }
    // What the node is to a commissioner, now that it knows what it holds.
    #[cfg(feature = "host-wifi")]
    {
        host.wifi.settle(&host.network);
        table.borrow_mut().set_on_wifi(host.wifi.is_on_wifi());
    }
    // rs-matter's handlers of the Interaction Model and the Secure Channel, behind the door
    // that keeps session starts from taking every responder.
    let handlers = DefaultResponder::new(&im);
    let answers = handlers.responder().handler();
    // A device that is updated fetches its image over BDX: one protocol more to answer,
    // for that device alone.
    #[cfg(feature = "controller")]
    let transfers = crate::controller::update::Transfers {
        matter,
        updates: Rc::clone(&updates),
    };
    #[cfg(feature = "controller")]
    let answers = rs_matter::respond::ChainedExchangeHandler::new(
        rs_matter::bdx::PROTO_ID_BDX,
        &transfers,
        answers,
    );
    let responder = Responder::new("Responder", Door::new(matter, &crypto, answers), matter, 0);

    let matter_socket: Async<UdpSocket> = network::register(matter_socket)
        .map_err(|e| io_error("registering the Matter socket", &e))?;
    let mdns_start = match mdns_start {
        Some((socket, joined)) => Some((
            network::register(socket).map_err(|e| io_error("registering the mDNS socket", &e))?,
            joined,
        )),
        None => None,
    };
    #[cfg(feature = "ble-transport")]
    let bluetooth = Bluetooth::new(radio, bluetooth_times);
    #[cfg(feature = "ble-advertise")]
    let air = Advertiser::new(
        beacon,
        no_beacon,
        identity.vendor_id.raw(),
        identity.product_id.raw(),
        patience,
    );
    #[cfg(not(feature = "ble-advertise"))]
    let air = ();
    #[cfg(feature = "controller")]
    let tasks = LocalTasks::new();
    #[cfg(feature = "controller")]
    let side = ControllerContext {
        link: Link {
            matter,
            crypto: &crypto,
            controller: &controller,
            #[cfg(feature = "ble-transport")]
            bluetooth: &bluetooth,
        },
        tasks: &tasks,
        node: shared,
    };
    #[cfg(not(feature = "controller"))]
    let side = ();
    let hostname = network::hostname(&identity.unique_id);
    let mut mdns = BuiltinMdns::new();

    // Uncommissioned is a node nobody else has commissioned: the fabric of its own
    // controller does not count.
    if own_fabrics(matter, side.hidden_fabric()) == 0 {
        im.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS)
            .map_err(|e| facade_error(&e))?;
    }
    check_advertised_port(matter, port)?;
    // Somebody knows the endpoints of a commissioned node, and the product has yet to add
    // them. Nobody knows those of any other node.
    let hold = Hold::new(own_fabrics(matter, side.hidden_fabric()) > 0);
    log::info!(
        "node started on {}, port {}, {} fabric(s)",
        interface.as_ref().map_or_else(
            || String::from("a host without a network"),
            ToString::to_string
        ),
        port,
        own_fabrics(matter, side.hidden_fabric()),
    );
    if let Some(started) = started.take() {
        started.complete(Ok(port));
    }

    let matter_receive = SocketReceive::new(&matter_socket);
    #[cfg(test)]
    let matter_receive = matter_receive.flooded(floods.as_ref().map(|floods| &floods.matter));
    // With Bluetooth the node has more than one way out: what is addressed to a Bluetooth
    // peer goes to the transport protocol the radio carries, everything else to the socket
    // as before. The controller's side talks to the device it commissions, the advertising
    // side to the commissioner that found the node; each has a transport session of its own,
    // and a message goes to the side that serves its address.
    #[cfg(all(feature = "ble-transport", not(feature = "ble-advertise")))]
    let (matter_send, matter_receive) = (
        ChainedNetwork::new(Address::is_udp, &matter_socket, &bluetooth),
        ChainedNetwork::new(Address::is_udp, matter_receive, bluetooth.btp()),
    );
    #[cfg(all(feature = "ble-advertise", not(feature = "ble-transport")))]
    let (matter_send, matter_receive) = (
        ChainedNetwork::new(Address::is_udp, &matter_socket, &air),
        ChainedNetwork::new(Address::is_udp, matter_receive, air.btp()),
    );
    #[cfg(all(feature = "ble-advertise", feature = "ble-transport"))]
    let (matter_send, matter_receive) = (
        ChainedNetwork::new(
            Address::is_udp,
            &matter_socket,
            ChainedNetwork::new(
                |address: &Address| address.btp().is_some_and(|peer| air.serves(peer)),
                &air,
                &bluetooth,
            ),
        ),
        ChainedNetwork::new(
            Address::is_udp,
            matter_receive,
            ChainedNetwork::new(Address::is_udp, air.btp(), bluetooth.btp()),
        ),
    );
    #[cfg(not(any(feature = "ble-transport", feature = "ble-advertise")))]
    let matter_send = &matter_socket;
    // The addresses of the node's groups are joined on the interface the node announces
    // itself on, and move with it. A build without groups joins none: rs-matter never asks.
    #[cfg(feature = "groups")]
    let group_addresses = GroupAddresses::new(&matter_socket, port, scope_at_start);
    #[cfg(feature = "groups")]
    let multicast = &group_addresses;
    #[cfg(not(feature = "groups"))]
    let multicast = &matter_socket;
    let mut transport = pin!(matter.run(&crypto, matter_send, matter_receive, multicast));
    let mdns_job = async {
        let (mut watch, mut socket, mut ipv6_joined) = match (interface, mdns_start) {
            (Some(interface), Some((socket, joined))) => (
                AddressWatch::new(network.clone(), interfaces, interface),
                socket,
                joined,
            ),
            // A host without a network: nothing is announced until it has one.
            _ => {
                let mut watch = AddressWatch::waiting(network.clone(), interfaces);
                let (socket, joined) = address_change(&network, &mut watch).await;
                (watch, socket, joined)
            }
        };
        // The responder borrows the addresses it announces, so it ends with them and another
        // one takes over: it announces everything at once, and rs-matter gives it the lookups
        // the last one was asked for. Sessions and subscriptions are none of its business;
        // they live on the Matter socket, which is bound to every address.
        loop {
            let served = watch.served().clone();
            let scope = ipv6_joined.then_some(served.index);
            #[cfg(feature = "groups")]
            group_addresses.follow(scope);
            let host = Host {
                hostname: &hostname,
                ip: served.ipv4.unwrap_or(Ipv4Addr::UNSPECIFIED),
                ipv6: &served.ipv6,
            };
            let mdns_receive = SocketReceive::new(&socket).on_interface(scope);
            #[cfg(test)]
            let mdns_receive = mdns_receive.flooded(floods.as_ref().map(|floods| &floods.mdns));
            // The controller looks at what the responder receives: that is where it sees the
            // commissionable devices and the nodes of its fabric.
            #[cfg(feature = "controller")]
            let mdns_receive = {
                controller.listens_on(scope);
                Tee {
                    inner: mdns_receive,
                    controller: &controller,
                    matter,
                }
            };
            let changed = {
                let mut respond = pin!(mdns.run(
                    &socket,
                    mdns_receive,
                    &host,
                    served.ipv4,
                    scope,
                    matter,
                    &crypto,
                ));
                let mut change = pin!(address_change(&network, &mut watch));
                match select(&mut respond, &mut change).await {
                    Either::First(ended) => return ended,
                    Either::Second(changed) => changed,
                }
            };
            (socket, ipv6_joined) = changed;
        }
    };
    let mut mdns_job = pin!(mdns_job);
    let mut respond = pin!(
        select(
            responder.run::<RESPONDERS>(),
            handlers.busy_responder().run::<BUSY_RESPONDERS>(),
        )
        .coalesce()
    );
    let mut im_job = pin!(im.run_with_reporters::<REPORTERS>());
    let keep = KeepCommissionable::new(matter, side.hidden_fabric());
    let changes = ChangeWatch::new(shared, || {
        // A fabric of the controller that somebody removed is no longer hidden.
        side.check_fabric();
        let hidden = side.hidden_fabric();
        keep.check(&im, matter, hidden);
        let (snapshot, _discriminator) = snapshot(matter, hidden);
        // A host that got or lost its network makes another node of this one, when it
        // can be given a Wi-Fi: every client is told that the root endpoint changed.
        #[cfg(feature = "host-wifi")]
        if host.wifi.settle(&host.network) && table.borrow_mut().set_on_wifi(host.wifi.is_on_wifi())
        {
            im.notify_endpoint_changed(ROOT_ENDPOINT_ID);
            if let Err(error) = im.bump_configuration_version() {
                log::warn!("configuration version not bumped: {error:?}");
            }
        }
        // The node is a provider of firmware updates exactly while its controller is
        // started: every client is told that the root endpoint changed.
        #[cfg(feature = "controller")]
        if table
            .borrow_mut()
            .set_root_cluster(&crate::controller::update::CLUSTER, controller.is_active())
        {
            im.notify_endpoint_changed(ROOT_ENDPOINT_ID);
            if let Err(error) = im.bump_configuration_version() {
                log::warn!("configuration version not bumped: {error:?}");
            }
        }
        // The node is on the air exactly while a window is open, whoever opened it, and
        // its host has no network.
        #[cfg(feature = "ble-advertise")]
        air.observe(_discriminator, host.network.online());
        snapshot
    });
    let mut service = pin!(service_loop(
        shared,
        &im,
        matter,
        &crypto,
        &kv,
        &table,
        &index,
        &identity,
        &hold,
        &changes,
        &keep,
        &side,
        &air,
        host,
        &own_updates,
        stop_reply
    ));
    #[cfg(not(feature = "ble-advertise"))]
    let side_only = side.run(&kv);
    // The advertising runs beside the controller's jobs: it is no part of what the node
    // is held back from, because nobody is answered over it before the transport runs.
    #[cfg(feature = "ble-advertise")]
    let side_only = select(side.run(&kv), air.run(matter)).coalesce();
    // So does what the node knows and does about the network of its host.
    let mut side_jobs = pin!(select(side_only, host.run()).coalesce());
    // While the node is held back none of rs-matter's jobs runs: it announces nothing, resumes
    // no subscription and takes no datagram. What a controller sends meanwhile waits in the
    // socket and is answered as soon as the node is released. The requests of the product are
    // handled all the same, and so are the controller's, which reach no device until then.
    let network_jobs = async {
        hold.released().await;
        select4(&mut transport, &mut mdns_job, &mut respond, &mut im_job)
            .coalesce()
            .await
    };
    let mut network_jobs = pin!(network_jobs);
    let jobs = select(&mut network_jobs, &mut side_jobs).coalesce();
    // Whatever a job or a request changes is reported by the poll that changed it.
    // Whatever needs the time finds that of the host, read by the same poll.
    let everything = changes.after_every_poll(select(jobs, &mut service));
    let result = block_on(clock.before_every_poll(matter, &im, everything));

    match result {
        Either::Second(Ok(())) => Ok(()),
        Either::Second(Err(error)) | Either::First(Err(error)) => Err(facade_error(&error)),
        Either::First(Ok(())) => Err(Error::Engine(String::from(
            "an rs-matter job ended unexpectedly",
        ))),
    }
}

/// Waits until the node has other addresses than those `watch` serves, and returns an mDNS
/// socket for them and whether it joined the IPv6 group.
///
/// The socket is a new one: the source address of its IPv4 multicasts and its memberships
/// belong to the old addresses, and a new interface of the same name has none of them. The
/// old socket keeps answering until the new one is there.
async fn address_change(
    network: &NetworkConfig,
    watch: &mut AddressWatch,
) -> (Async<UdpSocket>, bool) {
    let mut failed = false;
    loop {
        let wait = match watch.read(Instant::now()) {
            Step::Wait(wait) => wait,
            Step::Change(addresses) => {
                let bound = network::bind_mdns_socket(network, &addresses)
                    .and_then(|(socket, joined)| Ok((network::register(socket)?, joined)));
                match bound {
                    Ok(bound) => {
                        log::info!("the node's addresses changed: {addresses}");
                        watch.serve(addresses);
                        return bound;
                    }
                    Err(error) => {
                        // Once, not with every attempt.
                        if !failed {
                            log::warn!("the mDNS socket for {addresses} cannot be bound: {error}");
                        }
                        failed = true;
                        watch.retry_after()
                    }
                }
            }
        };
        let wait = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        Timer::after(embassy_time::Duration::from_millis(wait)).await;
    }
}

/// Checks that every service the node announces over DNS-SD names `port`, the port the Matter
/// socket is bound to. rs-matter takes the advertised port from the `Matter` object, not from
/// the socket; a mismatch would send commissioners to a port nobody listens on, so the start
/// fails instead.
fn check_advertised_port(matter: &Matter<'_>, port: u16) -> Result<(), Error> {
    // The services are collected first: describing one reads the node's state, which
    // `mdns_services` holds while it lists them.
    let mut services = Vec::new();
    matter
        .mdns_services(|service| {
            services.push(service);
            Ok(())
        })
        .map_err(|e| facade_error(&e))?;
    let mut advertised = Vec::with_capacity(services.len());
    for service in services {
        let mut buffer = [0_u8; 512];
        let (description, _) = service
            .service(matter, &mut buffer)
            .map_err(|e| facade_error(&e))?;
        advertised.push(description.port);
    }
    match advertised.iter().find(|&&announced| announced != port) {
        Some(announced) => Err(Error::Engine(format!(
            "the node would announce port {announced} over DNS-SD but listens on port {port}"
        ))),
        None => Ok(()),
    }
}

/// Puts the configured node label into Basic Information when nothing persisted overrides it.
fn apply_node_label(matter: &Matter<'_>, label: &str) {
    matter.with_state(|state| {
        if !state.basic_info_settings.node_label.is_empty() {
            return;
        }
        let mut end = label.len().min(MAX_NODE_LABEL_LEN);
        while !label.is_char_boundary(end) {
            end -= 1;
        }
        if end < label.len() {
            log::warn!("node label truncated to {MAX_NODE_LABEL_LEN} bytes");
        }
        // The label fits the bound by construction.
        let _ = state.basic_info_settings.node_label.push_str(&label[..end]);
    });
}

/// What the node's own jobs and request handling need of the controller that may live on the
/// node. `()` is the node without a controller.
trait ControllerSide {
    /// The fabric of the node's table that is the controller's: no part of what the product
    /// sees of the node's commissioning.
    fn hidden_fabric(&self) -> Option<NonZeroU8> {
        None
    }

    /// Looks at what the node's fabric table holds of the controller. Called whenever the
    /// node's state is observed for the product, which is after every poll of the thread.
    fn check_fabric(&self) {}

    /// The controller's jobs; never completes.
    async fn run<K: KvBlobStoreAccess + Copy>(
        &self,
        _kv: K,
    ) -> Result<(), rs_matter::error::Error> {
        std::future::pending().await
    }

    /// The node is reset to its factory state: the controller ends and leaves nothing
    /// behind.
    fn factory_reset(&self) -> Result<(), Error> {
        Ok(())
    }

    /// The node is about to stop.
    fn node_stopping(&self) {}

    /// Handles a request to the controller.
    #[cfg(feature = "controller")]
    async fn handle<K: KvBlobStoreAccess>(&self, command: crate::controller::Command, _kv: K) {
        command.fail(Error::Unsupported {
            operation: "the controller",
        });
    }
}

impl ControllerSide for () {}

#[cfg(feature = "controller")]
impl<C: Crypto> ControllerSide for ControllerContext<'_, '_, C> {
    fn hidden_fabric(&self) -> Option<NonZeroU8> {
        self.link.controller.hidden_fabric()
    }

    fn check_fabric(&self) {
        self.link.controller.check_fabric(self.link.matter);
    }

    async fn run<K: KvBlobStoreAccess + Copy>(&self, kv: K) -> Result<(), rs_matter::error::Error> {
        select(self.tasks.run(), run_controller(self, kv)).await;
        Ok(())
    }

    fn factory_reset(&self) -> Result<(), Error> {
        self.tasks.abort(0);
        self.node.set_controller(None);
        self.link.controller.factory_reset()
    }

    fn node_stopping(&self) {
        self.link.controller.cancel_all_commissionings();
    }

    async fn handle<K: KvBlobStoreAccess>(&self, command: crate::controller::Command, kv: K) {
        handle_command(command, self, kv).await;
    }
}

/// How many fabrics the node has besides `hidden`.
fn own_fabrics(matter: &Matter<'_>, hidden: Option<NonZeroU8>) -> usize {
    matter.with_state(|state| {
        state
            .fabrics
            .iter()
            .filter(|fabric| Some(fabric.fab_idx()) != hidden)
            .count()
    })
}

/// Opens the commissioning window when the node lost the last fabric somebody else
/// commissioned it into, so that it can be paired again without a restart.
///
/// Every way a fabric goes ends here: `RemoveFabric` of an administrator, a request of the
/// product, a fabric whose stored copy cannot be read back. rs-matter's own switch for this
/// (`CommPolicy::open_comm_window_on_last_fabric`) is off by default and stays off: it looks at
/// the whole fabric table, which never is empty with the fabric of the node's own controller
/// in it, and it does not tell a fabric that was left from one whose commissioning was given
/// up. The node is looked at whenever its state is observed for the product, so the product
/// never sees it uncommissioned and closed.
///
/// Two ends of a fabric open nothing. After a factory reset the window is the product's
/// decision, see [`forget`](Self::forget). And on a node without a controller a commissioning
/// that was never completed took nothing from it: its window is the one the commissioner came
/// through, and when that has closed meanwhile it stays closed.
pub(crate) struct KeepCommissionable {
    /// What the node had of fabrics of others since it last had none.
    had: Cell<OtherFabrics>,
}

/// The fabrics of a node besides its own controller's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct OtherFabrics {
    /// There is one, which may be in the middle of its commissioning.
    any: bool,
    /// There is one whose commissioning is complete.
    completed: bool,
}

impl OtherFabrics {
    fn of(matter: &Matter<'_>, hidden: Option<NonZeroU8>) -> Self {
        matter.with_state(|state| {
            let mut others = Self::default();
            for fabric in state.fabrics.iter() {
                if Some(fabric.fab_idx()) != hidden {
                    others.any = true;
                    others.completed |= !state.failsafe.has_pending_noc_for(fabric.fab_idx());
                }
            }
            others
        })
    }
}

impl KeepCommissionable {
    pub(crate) fn new(matter: &Matter<'_>, hidden: Option<NonZeroU8>) -> Self {
        Self {
            had: Cell::new(OtherFabrics::of(matter, hidden)),
        }
    }

    /// The fabrics the node has go without a window in their place: the node is about to be
    /// reset.
    fn forget(&self) {
        self.had.set(OtherFabrics::default());
    }

    /// Whether the node, which has the fabrics `now`, lost its last one since the last call,
    /// and is to be commissionable again. `controller` says whether the fabric of a controller
    /// is on the node.
    fn lost_the_last(&self, now: OtherFabrics, controller: bool) -> bool {
        let had = self.had.get();
        if now.any {
            // A completed fabric counts as one while its certificate is being replaced, too.
            self.had.set(OtherFabrics {
                any: true,
                completed: had.completed || now.completed,
            });
            return false;
        }
        self.had.set(now);
        had.completed || (controller && had.any)
    }

    pub(crate) fn check<C, B, T, K, R, const NS: usize, const NE: usize>(
        &self,
        im: &InteractionModel<'_, C, B, T, K, R, NS, NE>,
        matter: &Matter<'_>,
        hidden: Option<NonZeroU8>,
    ) where
        C: Crypto,
        B: ByteBuffers,
        T: DataModel,
        K: KvBlobStoreAccess,
        R: ReportDataHandler,
    {
        if self.lost_the_last(OtherFabrics::of(matter, hidden), hidden.is_some())
            && matches!(matter.comm_window_state(), CommWindowState::Closed)
        {
            log::info!("last fabric removed; opening the commissioning window");
            if let Err(error) = im.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS) {
                log::warn!("commissioning window not opened: {:?}", error.code());
            }
        }
    }
}

/// What the node shows of its commissioning and fabrics right now, without the fabric
/// `hidden`.
///
/// The second value is the discriminator of the commissioning window that is open, which
/// is the one its commissionable DNS-SD record carries: the node's own for a basic window,
/// the one an administrator chose for an enhanced one.
fn snapshot(matter: &Matter<'_>, hidden: Option<NonZeroU8>) -> (Snapshot, Option<u16>) {
    let mut discriminator = None;
    let window = match matter.comm_window_state() {
        CommWindowState::Closed => None,
        CommWindowState::Open { .. } => {
            let mut enhanced = false;
            let _ = matter.mdns_services(|service| {
                if let MatterLocalService::Commissionable {
                    enhanced: e,
                    discriminator: d,
                    ..
                } = service
                {
                    enhanced = e;
                    discriminator = Some(d);
                }
                Ok(())
            });
            Some(if enhanced {
                Window::Enhanced
            } else {
                Window::Basic
            })
        }
    };
    let fabrics: BTreeMap<u8, FabricInfo> = matter.with_state(|state| {
        state
            .fabrics
            .iter()
            .filter(|fabric| Some(fabric.fab_idx()) != hidden)
            .map(|fabric| {
                let index = fabric.fab_idx().get();
                (
                    index,
                    FabricInfo {
                        index: FabricIndex::new(index),
                        vendor_id: VendorId::new(fabric.vendor_id()),
                        fabric_id: fabric.fabric_id(),
                        node_id: fabric.node_id(),
                        label: fabric.label().to_owned(),
                    },
                )
            })
            .collect()
    });
    let snapshot = Snapshot {
        state: CommissioningState {
            commissioned: !fabrics.is_empty(),
            window,
        },
        fabrics,
    };
    (snapshot, discriminator)
}

/// Drains the product's requests, next to rs-matter's jobs, and reports what each request
/// changed before the next one is handled. Returns when the product stops the node.
#[allow(clippy::too_many_arguments)]
async fn service_loop<C, G, B, T, K, R, O, S, const NS: usize, const NE: usize>(
    shared: &Arc<Shared>,
    im: &InteractionModel<'_, C, B, T, K, R, NS, NE>,
    matter: &Matter<'_>,
    crypto: &G,
    kv: K,
    table: &Rc<RefCell<Table>>,
    index: &KeyIndex,
    identity: &NodeIdentity,
    hold: &Hold,
    changes: &ChangeWatch<'_, O>,
    keep: &KeepCommissionable,
    side: &S,
    air: &OnAir,
    host: &HostSide,
    own_updates: &OwnUpdates,
    stop_reply: &mut Option<Reply<Result<(), Error>>>,
) -> Result<(), rs_matter::error::Error>
where
    C: Crypto,
    G: Crypto,
    B: ByteBuffers,
    T: DataModel,
    K: KvBlobStoreAccess + Copy,
    R: ReportDataHandler,
    O: Fn() -> Snapshot,
    S: ControllerSide,
{
    loop {
        match shared.next_request().await {
            Request::Stop(reply) => {
                side.node_stopping();
                #[cfg(feature = "ble-advertise")]
                air.shut();
                if let Err(error) = im.emit_shut_down() {
                    log::debug!("shut-down event not emitted: {error:?}");
                }
                Timer::after(SHUTDOWN_GRACE).await;
                close_sessions(matter, crypto).await;
                *stop_reply = Some(reply);
                return Ok(());
            }
            Request::EndpointsReady(reply) => {
                hold.release(table.borrow().endpoints().len());
                reply.complete(Ok(()));
            }
            #[cfg(all(test, feature = "controller"))]
            Request::Halt(reply) => {
                *stop_reply = Some(reply);
                return Ok(());
            }
            other => {
                handle_request(
                    other,
                    shared,
                    im,
                    matter,
                    kv,
                    table,
                    index,
                    identity,
                    keep,
                    side,
                    air,
                    host,
                    own_updates,
                )
                .await;
            }
        }
        changes.report();
    }
}

/// Tells every peer the node has a secure session with that the session is closed.
///
/// A node that stops forgets its sessions, and a peer cannot see that: a message on a session
/// the receiver does not know is dropped without an answer, so a controller would send its
/// next command into the void and find out when its retransmissions have run out, seconds
/// later. Told that the session is closed, it sets up a new one for its next message.
///
/// The message is the secure channel's `CloseSession` status report, which is sent once and
/// not acknowledged. The whole of it ends after [`GOODBYE_LIMIT`] at the latest.
async fn close_sessions<C: Crypto>(matter: &Matter<'_>, crypto: &C) {
    let sessions: Vec<u32> = matter.with_state(|state| {
        state
            .sessions
            .iter()
            .filter(|session| {
                matches!(
                    session.get_session_mode(),
                    SessionMode::Case { .. } | SessionMode::Pase { .. }
                ) && session.state() == SessionState::Active
            })
            .map(Session::id)
            .collect()
    });
    if sessions.is_empty() {
        return;
    }
    let transport = matter.transport();
    let goodbye = async {
        let mut told = 0_usize;
        for session in &sessions {
            let Ok(mut exchange) = Exchange::initiate_for_session(transport, crypto, *session)
            else {
                // The session ended by itself in the meantime.
                continue;
            };
            let sent = exchange
                .send_with(|_, buffer| sc_write(buffer, SCStatusCodes::CloseSession, &[]))
                .await;
            match sent {
                Ok(()) => told += 1,
                Err(error) => log::debug!("a session not closed: {:?}", error.code()),
            }
            // The message is on the network once the transport has given its buffer back.
            // Its exchange lives until then: the transport encrypts the message when it
            // sends it, and drops one whose exchange is gone.
            drop(transport.tx_buffer().get().await);
        }
        told
    };
    match select(goodbye, Timer::after(GOODBYE_LIMIT)).await {
        Either::First(told) => log::info!("{told} session(s) closed"),
        Either::Second(()) => log::warn!(
            "not every one of {} session(s) was closed in time",
            sessions.len()
        ),
    }
}

/// Handles one request and completes its reply.
#[allow(clippy::too_many_arguments)]
async fn handle_request<C, B, T, K, R, S, const NS: usize, const NE: usize>(
    request: Request,
    shared: &Arc<Shared>,
    im: &InteractionModel<'_, C, B, T, K, R, NS, NE>,
    matter: &Matter<'_>,
    kv: K,
    table: &Rc<RefCell<Table>>,
    index: &KeyIndex,
    identity: &NodeIdentity,
    keep: &KeepCommissionable,
    side: &S,
    air: &OnAir,
    host: &HostSide,
    own_updates: &OwnUpdates,
) where
    C: Crypto,
    B: ByteBuffers,
    T: DataModel,
    K: KvBlobStoreAccess + Copy,
    R: ReportDataHandler,
    S: ControllerSide,
{
    match request {
        Request::AddEndpoint(description, reply) => {
            let id = description.id;
            let result = table.borrow_mut().add(description);
            reply.complete(result.map(|changed| {
                log::info!("endpoint {id} added");
                notify_changed(im, &changed);
            }));
        }
        Request::RemoveEndpoint(endpoint, reply) => {
            let result = table.borrow_mut().remove(endpoint);
            reply.complete(result.map(|changed| {
                log::info!("endpoint {endpoint} removed");
                notify_changed(im, &changed);
            }));
        }
        Request::SetAttributes(values, reply) => {
            let result = table.borrow_mut().set_values(values);
            reply.complete(result.map(|changed| notify_values(im, &changed)));
        }
        Request::EmitEvent {
            endpoint,
            cluster,
            event,
            payload,
            reply,
        } => {
            let result = table
                .borrow()
                .check_event(endpoint, cluster, event)
                .and_then(|()| emit(im, endpoint, cluster, event, &payload));
            reply.complete(result);
        }
        Request::SetReachable(endpoint, reachable, reply) => {
            let value = AttributeValue {
                endpoint,
                cluster: bridged_device::CLUSTER,
                attribute: bridged_device::REACHABLE,
                value: Value::Bool(reachable),
            };
            // The event check covers the cluster; the attribute check is the one
            // `set_attribute` makes. The shared borrow ends before the mutable one starts.
            let checked = table.borrow().check_event(
                endpoint,
                bridged_device::CLUSTER,
                bridged_device::REACHABLE_CHANGED,
            );
            let result = checked
                .and_then(|()| table.borrow_mut().set_values(vec![value]))
                .and_then(|changed| {
                    notify_values(im, &changed);
                    emit(
                        im,
                        endpoint,
                        bridged_device::CLUSTER,
                        bridged_device::REACHABLE_CHANGED,
                        &Value::Struct(vec![(
                            bridged_device::REACHABLE_NEW_VALUE_TAG,
                            Value::Bool(reachable),
                        )]),
                    )
                });
            reply.complete(result);
        }
        Request::CommissioningState(reply) => {
            reply.complete(Ok(snapshot(matter, side.hidden_fabric()).0.state));
        }
        Request::OpenWindow(window, timeout, reply) => {
            let result = match window {
                Window::Basic => {
                    let seconds = u16::try_from(timeout.as_secs())
                        .unwrap_or(u16::MAX)
                        .clamp(MIN_COMM_WINDOW_TIMEOUT_SECS, MAX_COMM_WINDOW_TIMEOUT_SECS);
                    im.open_basic_comm_window(seconds)
                        .map_err(|e| facade_error(&e))
                }
                _ => Err(Error::Unsupported {
                    operation: "enhanced commissioning window",
                }),
            };
            reply.complete(result);
        }
        Request::CloseWindow(reply) => {
            reply.complete(
                im.close_comm_window()
                    .map(|_| ())
                    .map_err(|e| facade_error(&e)),
            );
        }
        Request::Fabrics(reply) => {
            reply.complete(Ok(snapshot(matter, side.hidden_fabric())
                .0
                .fabrics
                .into_values()
                .collect()));
        }
        Request::RemoveFabric(fabric, reply) => {
            // The controller's fabric is not the product's to remove as a fabric of the node.
            let hidden = side.hidden_fabric().map(NonZeroU8::get);
            reply.complete(if hidden == Some(fabric.raw()) {
                Err(Error::UnknownFabric(fabric))
            } else {
                remove_fabric(im, matter, kv, fabric)
            });
        }
        Request::PairingInfo(reply) => {
            reply.complete(
                pairing_info(identity, air, host).map_err(|error| match error {
                    crate::Error::Engine(inner) => inner,
                    other => Error::Engine(other.to_string()),
                }),
            );
        }
        Request::BluetoothAdvertising(reply) => reply.complete(Ok(advertising(air))),
        Request::HostWifi(reply) => reply.complete(Ok(host.wifi_state())),
        Request::FactoryReset(reply) => {
            log::info!("factory reset");
            keep.forget();
            let result = matter
                .factory_reset(kv)
                .map_err(|e| facade_error(&e))
                .and(im.factory_reset().await.map_err(|e| facade_error(&e)))
                .and(index.remove_all().map_err(Error::Storage))
                .and(side.factory_reset());
            // The reset ended the controller, so the node is no provider of firmware
            // updates any more. That is taken out here, as a part of the reset, and not
            // found as a change of the root endpoint afterwards: a change is counted in the
            // configuration version, which is kept in the storage, and the count would put
            // a record of the time before back into the storage the reset just emptied.
            // Nobody is left to be told either: the reset took every fabric and session.
            #[cfg(feature = "controller")]
            table
                .borrow_mut()
                .set_root_cluster(&crate::controller::update::CLUSTER, false);
            reply.complete(result);
        }
        Request::Stop(reply) | Request::EndpointsReady(reply) => {
            // Handled by the service loop; one that lands here would be a logic error.
            reply.complete(Err(Error::NotRunning));
        }
        #[cfg(all(test, feature = "controller"))]
        Request::Halt(reply) => reply.complete(Err(Error::NotRunning)),
        #[cfg(feature = "controller")]
        Request::Controller(command) => side.handle(command, kv).await,
        #[cfg(feature = "self-update")]
        Request::SelfUpdate(command) => own_updates.take(command),
        #[cfg(test)]
        Request::Read {
            endpoint,
            cluster,
            attribute,
            reply,
        } => reply.complete(Ok(table.borrow().reported(endpoint, cluster, attribute))),
        #[cfg(test)]
        Request::DataVersion {
            endpoint,
            cluster,
            reply,
        } => reply.complete(Ok(table
            .borrow()
            .dataver(endpoint.raw(), cluster.raw())
            .ok())),
    }
    let _ = (shared, own_updates);
}

/// Tells the interaction model what an add or a removal changed, and bumps the node's
/// configuration version because its fixed-quality surface changed.
pub(crate) fn notify_changed<C, B, T, K, R, const NS: usize, const NE: usize>(
    im: &InteractionModel<'_, C, B, T, K, R, NS, NE>,
    changed: &Changed,
) where
    C: Crypto,
    B: ByteBuffers,
    T: DataModel,
    K: KvBlobStoreAccess,
    R: ReportDataHandler,
{
    notify_endpoints(im, changed);
    if let Err(error) = im.bump_configuration_version() {
        log::warn!("configuration version not bumped: {error:?}");
    }
}

/// Tells the notifier what an add or a removal changed: the added or removed endpoints as a
/// whole, the ancestors and the root through their Descriptor `PartsList` only.
///
/// An endpoint-wide notification makes the interaction model bump the data version of every
/// cluster of that endpoint and re-report all of it to every subscriber. That is right for the
/// endpoint that appeared or disappeared, and wrong for its ancestors: nothing changed on them
/// but one list, and on the root an endpoint-wide notification would re-report every system
/// cluster to every subscriber on every bridged add or removal. The attribute-level
/// notification bumps the Descriptor's data version alone and is recorded for that one
/// attribute, so a subscriber of another root cluster, or of another Basic Information
/// attribute than `ConfigurationVersion`, receives nothing.
fn notify_endpoints(notifier: &dyn AttrChangeNotifier, changed: &Changed) {
    for endpoint in &changed.endpoints {
        notifier.notify_endpoint_changed(endpoint.raw());
    }
    for endpoint in &changed.parts_lists {
        notifier.notify_attr_changed(endpoint.raw(), DESCRIPTOR.raw(), PARTS_LIST.raw());
    }
}

/// Tells the interaction model which attributes have another value. It takes every call for a
/// change: it moves the data version and reports, without a look at the value.
fn notify_values(notifier: &dyn AttrChangeNotifier, changed: &[ValuePath]) {
    for (endpoint, cluster, attribute) in changed {
        notifier.notify_attr_changed(endpoint.raw(), cluster.raw(), attribute.raw());
    }
}

pub(crate) fn emit<E: EventEmitter>(
    emitter: &E,
    endpoint: EndpointId,
    cluster: matter_rs_engine::ClusterId,
    event: matter_rs_engine::EventId,
    payload: &Value,
) -> Result<(), Error> {
    emitter
        .emit_event(
            endpoint.raw(),
            cluster.raw(),
            event.raw(),
            EventPriority::Info,
            |mut tw| write_event_fields(payload, &EVENT_DATA_TAG, &mut tw),
        )
        .map(|_| ())
        .map_err(|e| facade_error(&e))
}

/// Removes a fabric the way rs-matter's `RemoveFabric` command does: the fabric table entry,
/// the sessions on it, the persisted record and the next fabric index, the mDNS records and
/// the `Leave` event; then the handlers are told so that they drop what they keep of it.
fn remove_fabric<C, B, T, K, R, const NS: usize, const NE: usize>(
    im: &InteractionModel<'_, C, B, T, K, R, NS, NE>,
    matter: &Matter<'_>,
    kv: K,
    fabric: FabricIndex,
) -> Result<(), Error>
where
    C: Crypto,
    B: ByteBuffers,
    T: DataModel,
    K: KvBlobStoreAccess + Copy,
    R: ReportDataHandler,
{
    let index = NonZeroU8::new(fabric.raw()).ok_or(Error::UnknownFabric(fabric))?;
    match matter.remove_fabric(index, None, kv, im, im) {
        Ok(true) => {}
        Ok(false) => return Err(Error::UnknownFabric(fabric)),
        Err(error) => return Err(facade_error(&error)),
    }
    log::info!("fabric {fabric} removed by the product");
    im.notify_fabric_removed(index);
    Ok(())
}

/// What the fuzz target of the stored subscriptions runs: a node whose state holds the
/// fuzzer's bytes where rs-matter keeps its records of subscriptions starts its interaction
/// model, which resumes the subscriptions, and runs it for a few steps. The start must succeed
/// and nothing may panic, whatever the bytes are: a damaged state must not keep a node down.
///
/// `data` is a sequence of records, each a length of two bytes (little endian) and that many
/// bytes, stored under the keys of the subscriptions in order.
///
/// # Panics
///
/// When the interaction model does not start.
#[doc(hidden)]
pub fn fuzz_stored_subscriptions(data: &[u8]) {
    use matter_rs_engine::MemoryStorage;
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::persist::{KvBlobStore, PERSISTENT_SUBSCRIPTIONS_START};

    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let Ok(index) = KeyIndex::load(Arc::clone(&storage)) else {
        return;
    };
    let index = Arc::new(index);
    let mut store = FacadeKvStore::new(Arc::clone(&storage), Arc::clone(&index));
    let mut rest = data;
    let mut key = PERSISTENT_SUBSCRIPTIONS_START;
    while let [low, high, tail @ ..] = rest {
        let length = usize::from(u16::from_le_bytes([*low, *high])).min(tail.len());
        let (record, tail) = tail.split_at(length);
        if store.store(key, record, &mut []).is_err() {
            return;
        }
        rest = tail;
        key += 1;
        if usize::from(key - PERSISTENT_SUBSCRIPTIONS_START) == DEFAULT_MAX_SUBSCRIPTIONS {
            break;
        }
    }

    let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let matter: &Matter<'_> = &matter;
    let kv = matter.kv(store);
    if matter.startup(&kv).is_err() {
        return;
    }
    let crypto = test_only_crypto();
    let buffers: MatterBuffers = MatterBuffers::new();
    let im_state: InteractionModelState<DEFAULT_MAX_SUBSCRIPTIONS, EVENT_BUFFER_SIZE> =
        InteractionModelState::new();
    let table = Rc::new(RefCell::new(Table::new(EndpointId::new(1), 4)));
    let handler = DynamicHandler::new(
        Rc::clone(&table),
        Arc::new(Shared::new()),
        Duration::from_millis(100),
        matter,
    );
    let Ok(rand) = crypto.rand() else {
        return;
    };
    let data_model = (
        TableMetadata(Rc::clone(&table)),
        EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(matter, rand)
            .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
    );
    let im = InteractionModel::new(matter, &crypto, &buffers, data_model, &kv, &im_state);
    block_on(im.startup()).expect("stored subscriptions never stop the start");

    // The reporter looks at what was resumed: it drops what belongs to no fabric and stores
    // the rest again.
    let mut run = pin!(im.run());
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..4 {
        if run.as_mut().poll(&mut context).is_ready() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::Future;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::{
        AttributeId, ClusterDescription, ClusterId, CommandId, DeviceType, DeviceTypeId,
        EndpointDescription, EndpointId, MemoryStorage, Storage, Value,
    };
    use rs_matter::crypto::{Crypto, test_only_crypto};
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
    use rs_matter::dm::networks::SysNetifs;
    use rs_matter::dm::{
        AsyncHandler, AttrChangeNotifier, DmError, HandlerContext, InvokeContext, InvokeReply,
        LifecycleOp, MatchContext, ReadContext, ReadReply, WriteContext,
    };
    use rs_matter::im::{InteractionModel, InteractionModelState};
    use rs_matter::transport::MatterBuffers;

    use crate::channel::Shared;
    use crate::handler::{DynamicHandler, TableMetadata};
    use crate::matter::new_matter;
    use crate::store::{FacadeKvStore, KeyIndex};
    use crate::table::{Changed, DESCRIPTOR, PARTS_LIST, Table};

    use super::{KeepCommissionable, OtherFabrics, notify_changed, notify_endpoints};

    const AGGREGATOR: EndpointId = EndpointId::new(1);
    const LIGHT: EndpointId = EndpointId::new(2);
    const PART: EndpointId = EndpointId::new(3);
    const ON_OFF: ClusterId = ClusterId::new(0x0006);
    /// `BasicInformation`, whose `ConfigurationVersion` the configuration bump reports.
    const BASIC_INFORMATION: u32 = 0x0028;

    /// What a node loses decides, not that its table is empty: a fabric that was completed
    /// counts, also while its certificate is being replaced, and is counted once. One in the
    /// middle of its commissioning counts only on a node with a controller. A reset takes the
    /// fabrics without a window in their place.
    #[test]
    fn the_last_fabric_counts_once_and_only_when_it_was_completed() {
        const NONE: OtherFabrics = OtherFabrics {
            any: false,
            completed: false,
        };
        const PENDING: OtherFabrics = OtherFabrics {
            any: true,
            completed: false,
        };
        const COMPLETED: OtherFabrics = OtherFabrics {
            any: true,
            completed: true,
        };
        let on = |had, controller, course: &[OtherFabrics]| -> Vec<bool> {
            let keep = KeepCommissionable {
                had: std::cell::Cell::new(had),
            };
            course
                .iter()
                .map(|now| keep.lost_the_last(*now, controller))
                .collect()
        };
        for controller in [false, true] {
            assert_eq!(on(NONE, controller, &[NONE, NONE]), [false, false]);
            assert_eq!(
                on(COMPLETED, controller, &[COMPLETED, NONE, NONE]),
                [false, true, false]
            );
            assert_eq!(
                on(NONE, controller, &[PENDING, COMPLETED, PENDING, NONE]),
                [false, false, false, true]
            );
            assert_eq!(
                on(NONE, controller, &[PENDING, NONE, NONE]),
                [false, controller, false]
            );
            let keep = KeepCommissionable {
                had: std::cell::Cell::new(COMPLETED),
            };
            keep.forget();
            assert!(!keep.lost_the_last(NONE, controller));
        }
    }

    fn light(id: EndpointId, parent: Option<EndpointId>) -> EndpointDescription {
        EndpointDescription {
            id,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x0100),
                revision: 3,
            }],
            clusters: vec![ClusterDescription {
                id: ON_OFF,
                revision: 6,
                feature_map: 0,
                attributes: vec![AttributeId::new(0)],
                accepted_commands: vec![CommandId::new(2)],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![],
            }],
            parent,
            initial_values: vec![(ON_OFF, AttributeId::new(0), Value::Bool(false))],
            tags: vec![],
            groups: false,
        }
    }

    /// What the engine told the interaction model.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Notified {
        Attribute(u16, u32, u32),
        Cluster(u16, u32),
        Endpoint(u16),
        All,
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<Notified>>);

    impl AttrChangeNotifier for Recorder {
        fn notify_attr_changed(&self, endpoint_id: u16, cluster_id: u32, attr_id: u32) {
            self.0
                .borrow_mut()
                .push(Notified::Attribute(endpoint_id, cluster_id, attr_id));
        }

        fn notify_cluster_changed(&self, endpoint_id: u16, cluster_id: u32) {
            self.0
                .borrow_mut()
                .push(Notified::Cluster(endpoint_id, cluster_id));
        }

        fn notify_endpoint_changed(&self, endpoint_id: u16) {
            self.0.borrow_mut().push(Notified::Endpoint(endpoint_id));
        }

        fn notify_all_changed(&self) {
            self.0.borrow_mut().push(Notified::All);
        }
    }

    /// An add or a removal notifies the added or removed endpoints as a whole and every
    /// ancestor, the aggregator and the root through `Descriptor::PartsList` alone, so a
    /// subscriber of anything else on them, Basic Information included, is not woken.
    #[test]
    fn ancestors_and_root_are_notified_through_descriptor_parts_list_only() {
        let parts_list = |endpoint: EndpointId| {
            Notified::Attribute(endpoint.raw(), DESCRIPTOR.raw(), PARTS_LIST.raw())
        };
        let mut table = Table::new(AGGREGATOR, 4);
        table.add(light(LIGHT, None)).unwrap();

        let recorder = Recorder::default();
        let changed = table.add(light(PART, Some(LIGHT))).unwrap();
        notify_endpoints(&recorder, &changed);
        assert_eq!(
            recorder.0.borrow().as_slice(),
            [
                Notified::Endpoint(PART.raw()),
                parts_list(LIGHT),
                parts_list(AGGREGATOR),
                parts_list(EndpointId::new(ROOT_ENDPOINT_ID)),
            ]
        );

        let recorder = Recorder::default();
        let changed = table.remove(LIGHT).unwrap();
        notify_endpoints(&recorder, &changed);
        assert_eq!(
            recorder.0.borrow().as_slice(),
            [
                Notified::Endpoint(LIGHT.raw()),
                Notified::Endpoint(PART.raw()),
                parts_list(AGGREGATOR),
                parts_list(EndpointId::new(ROOT_ENDPOINT_ID)),
            ]
        );
        // Nothing is notified endpoint- or cluster-wide on the root, and nothing node-wide.
        assert!(!recorder.0.borrow().iter().any(|n| matches!(
            n,
            Notified::Endpoint(0) | Notified::Cluster(0, _) | Notified::All
        )));
    }

    /// The hook of the fuzz target takes records that are none, in every slot, and an empty
    /// input.
    #[test]
    fn stored_subscriptions_of_any_bytes_do_not_stop_the_start() {
        super::fuzz_stored_subscriptions(&[]);
        super::fuzz_stored_subscriptions(&[0]);
        let mut records = Vec::new();
        for slot in 0_u8..20 {
            let record = vec![0x15 ^ slot; usize::from(slot) * 7];
            records.extend_from_slice(&u16::try_from(record.len()).unwrap().to_le_bytes());
            records.extend_from_slice(&record);
        }
        super::fuzz_stored_subscriptions(&records);
    }

    /// The `(endpoint, cluster)` contexts of the data version bumps a handler received.
    type Bumps = Rc<RefCell<Vec<(Option<u16>, Option<u32>)>>>;

    /// A handler that records every data version bump the interaction model routes to it and
    /// forwards everything to the wrapped handler chain.
    struct Recording<H> {
        inner: H,
        bumps: Bumps,
    }

    impl<H: AsyncHandler> AsyncHandler for Recording<H> {
        fn read(
            &self,
            ctx: impl ReadContext,
            reply: impl ReadReply,
        ) -> impl Future<Output = Result<(), DmError>> {
            self.inner.read(ctx, reply)
        }

        fn write(&self, ctx: impl WriteContext) -> impl Future<Output = Result<(), DmError>> {
            self.inner.write(ctx)
        }

        fn invoke(
            &self,
            ctx: impl InvokeContext,
            reply: impl InvokeReply,
        ) -> impl Future<Output = Result<(), DmError>> {
            self.inner.invoke(ctx, reply)
        }

        fn bump_dataver(&self, ctx: impl MatchContext) {
            self.bumps.borrow_mut().push((ctx.endpt(), ctx.cluster()));
            self.inner.bump_dataver(ctx);
        }

        fn lifecycle(
            &self,
            ctx: impl HandlerContext,
            op: LifecycleOp,
        ) -> Result<(), rs_matter::error::Error> {
            self.inner.lifecycle(ctx, op)
        }

        fn run(
            &self,
            ctx: impl HandlerContext,
        ) -> impl Future<Output = Result<(), rs_matter::error::Error>> {
            self.inner.run(ctx)
        }
    }

    /// Through a real interaction model over the node's data model, an add bumps on the root
    /// the data versions of the Descriptor (for `PartsList`) and of Basic Information (for
    /// `ConfigurationVersion`) and of no other system cluster, on the aggregator the
    /// Descriptor's alone, and on the new endpoint every cluster's; the data versions of an
    /// endpoint that was there before stay as they were.
    #[test]
    fn interaction_model_bumps_only_the_descriptor_on_ancestors_and_root() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
        let kv = matter.kv(FacadeKvStore::new(storage, index));
        matter.startup(&kv).unwrap();
        let crypto = test_only_crypto();
        let buffers: MatterBuffers = MatterBuffers::new();
        let im_state: InteractionModelState = InteractionModelState::new();

        let table = Rc::new(RefCell::new(Table::new(AGGREGATOR, 4)));
        table.borrow_mut().add(light(LIGHT, None)).unwrap();
        let bumps = Rc::new(RefCell::new(Vec::new()));
        let handler = DynamicHandler::new(
            Rc::clone(&table),
            Arc::new(Shared::new()),
            Duration::from_millis(100),
            &matter,
        );
        let data_model = (
            TableMetadata(Rc::clone(&table)),
            Recording {
                inner: EthSysHandlerBuilder::new()
                    .netif_diag(&SysNetifs)
                    .build(&matter, crypto.rand().unwrap())
                    .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
                bumps: Rc::clone(&bumps),
            },
        );
        let im = InteractionModel::new(&matter, &crypto, &buffers, data_model, &kv, &im_state);

        let light_datavers = {
            let table = table.borrow();
            (
                table.dataver(LIGHT.raw(), DESCRIPTOR.raw()).unwrap(),
                table.dataver(LIGHT.raw(), ON_OFF.raw()).unwrap(),
            )
        };
        let aggregator_dataver = table
            .borrow()
            .dataver(AGGREGATOR.raw(), DESCRIPTOR.raw())
            .unwrap();

        let changed = table.borrow_mut().add(light(PART, None)).unwrap();
        assert_eq!(
            changed,
            Changed {
                endpoints: vec![PART],
                parts_lists: vec![AGGREGATOR, EndpointId::new(ROOT_ENDPOINT_ID)],
            }
        );
        notify_changed(&im, &changed);

        let bumps = bumps.borrow();
        let on = |endpoint: u16| -> Vec<u32> {
            let mut clusters: Vec<u32> = bumps
                .iter()
                .filter(|(e, _)| *e == Some(endpoint))
                .map(|(_, c)| c.expect("every bump names its cluster"))
                .collect();
            clusters.sort_unstable();
            clusters
        };
        assert_eq!(
            on(ROOT_ENDPOINT_ID),
            vec![DESCRIPTOR.raw(), BASIC_INFORMATION]
        );
        assert_eq!(on(AGGREGATOR.raw()), vec![DESCRIPTOR.raw()]);
        assert_eq!(on(PART.raw()), vec![ON_OFF.raw(), DESCRIPTOR.raw()]);
        assert_eq!(on(LIGHT.raw()), Vec::<u32>::new());
        assert!(
            bumps.iter().all(|(e, _)| e.is_some()),
            "no node-wide bump: {bumps:?}"
        );

        let table = table.borrow();
        assert_eq!(
            table.dataver(AGGREGATOR.raw(), DESCRIPTOR.raw()).unwrap(),
            aggregator_dataver.wrapping_add(1)
        );
        assert_eq!(
            (
                table.dataver(LIGHT.raw(), DESCRIPTOR.raw()).unwrap(),
                table.dataver(LIGHT.raw(), ON_OFF.raw()).unwrap(),
            ),
            light_datavers
        );
    }
}
