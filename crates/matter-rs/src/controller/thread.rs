//! Thread networks in the controller of the service (Cargo feature `thread`, `[thread]`).
//!
//! The controller keeps the datasets of the Thread networks its operator imported and
//! hands the right one to a device that is commissioned over Bluetooth and joins a Thread
//! network: the one the request names, or the default. It has no Thread radio and forms no
//! network; a device on a Thread network is reached through a border router of that
//! network. With the Cargo feature `thread-radio` and a `[thread.radio]` table the machine
//! has a radio of its own, driven by a border router agent beside the service: the `radio`
//! module asks that agent and lets it form, join or leave a network on request.
//!
//! - [`Part`] is the service's side: the store of `matter-rs-controller` behind the
//!   requests of [`ControllerService`](super::ControllerService), and what the local
//!   network says ([`Lan`]).
//! - [`MdnsLan`] is the local network as the running service sees it: a search for the
//!   border routers that announce `_meshcop._udp`, and the IPv6 routes of this host.
//!
//! # Secrets
//!
//! A dataset holds the key of its network. It enters as a [`Secret`], goes to the store
//! and, for a commissioning, to the engine, and nowhere else: no answer, no log line and
//! no error has an octet of it. What answers say of a network is what every border router
//! announces anyway (names, channel, PAN ids) and, of the keys, whether they are there.
//!
//! # Searching
//!
//! The search asks from a port of its own, so it does not touch the node's own DNS-SD
//! responder; border routers answer such a question to the asker alone (RFC 6762, section
//! 6.7). A firewall on this host that drops those answers makes every border router
//! unseen: what the search says is who answered, and the texts say so.
//!
//! # A device that joined and is not reached
//!
//! When a commissioning gave a device a Thread network, the device joined, and it was then
//! not found or not reached on the network, [`Part::diagnosis`] looks at what can be found
//! out and names one of two reasons where it is one
//! ([`matter_rs_controller::thread::reach`]): no border router of the network answered a
//! search, or this host has no route to the prefix the border router names. It says
//! nothing when it could not find out: when the search could not be made, when a border
//! router does not say its network or its prefix, when the routes cannot be read, and when
//! it is not known that the device was given a Thread network.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_controller::thread::meshcop::{self, Browse};
use matter_rs_controller::thread::{
    BorderRouter, Dataset, Hint, Network, Route, ThreadError, ThreadNetworks, reach,
};
use matter_rs_engine::{
    BoxFuture, CommissioningStep, Error as EngineError, NetworkCredentials, NetworkKind, Secret,
    Storage,
};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tracing::{info, warn};

use super::Diagnosis;
use crate::control::protocol::{ErrorCode, Failure, check_new_thread_name};

#[cfg(feature = "thread-radio")]
pub(crate) mod radio;

/// How long the search after a commissioning that failed listens.
const DIAGNOSIS_WINDOW: Duration = Duration::from_secs(3);

/// How long after a question the next one is sent: the first one again, and what is still
/// missing of the border routers that answered.
const QUESTION_INTERVAL: Duration = Duration::from_secs(1);

/// The most sockets a search asks through: one per address family and interface.
const MAX_SOCKETS: usize = 16;

/// What the service finds out about the local network.
pub(crate) trait Lan: Send + Sync {
    /// The border routers that answer within `window`; `None` when no question could be
    /// sent, which is not the same as nobody answering.
    fn search(&self, window: Duration) -> BoxFuture<'_, Option<Vec<BorderRouter>>>;

    /// The IPv6 routes of this host; `None` when they cannot be read.
    fn routes(&self) -> Option<Vec<Route>>;
}

/// Where a search sends its questions.
#[derive(Debug, Clone)]
enum Targets {
    /// The multicast DNS groups, on every interface of this host.
    Multicast,
    /// These addresses, each from a socket bound to the local address before it.
    #[cfg(test)]
    Fixed(Vec<(SocketAddr, SocketAddr)>),
}

/// The local network of the running service.
#[derive(Debug, Clone)]
pub(crate) struct MdnsLan {
    targets: Targets,
}

impl MdnsLan {
    /// The network this host is on.
    pub(crate) const fn new() -> Self {
        Self {
            targets: Targets::Multicast,
        }
    }

    /// The local addresses to ask from and where each one asks.
    fn ways(&self) -> Vec<(SocketAddr, SocketAddr)> {
        match &self.targets {
            #[cfg(test)]
            Targets::Fixed(ways) => ways.clone(),
            Targets::Multicast => {
                let mut ways = Vec::new();
                for interface in if_addrs::get_if_addrs().unwrap_or_default() {
                    if interface.is_loopback() {
                        continue;
                    }
                    match (interface.ip(), interface.index) {
                        // Linux sends a multicast packet of a socket that is bound to an
                        // address out of the interface that has the address.
                        (IpAddr::V4(address), _) => ways.push((
                            SocketAddr::new(IpAddr::V4(address), 0),
                            SocketAddr::new(IpAddr::V4(meshcop::MDNS_GROUP_V4), meshcop::MDNS_PORT),
                        )),
                        // One question per interface: from its link-local address.
                        (IpAddr::V6(address), Some(index))
                            if address.segments()[0] & 0xffc0 == 0xfe80 =>
                        {
                            ways.push((
                                SocketAddr::V6(SocketAddrV6::new(address, 0, 0, index)),
                                SocketAddr::V6(SocketAddrV6::new(
                                    meshcop::MDNS_GROUP_V6,
                                    meshcop::MDNS_PORT,
                                    0,
                                    index,
                                )),
                            ));
                        }
                        _ => {}
                    }
                }
                ways.truncate(MAX_SOCKETS);
                ways
            }
        }
    }
}

impl Lan for MdnsLan {
    fn search(&self, window: Duration) -> BoxFuture<'_, Option<Vec<BorderRouter>>> {
        Box::pin(async move {
            let mut sockets = Vec::new();
            for (local, target) in self.ways() {
                if let Ok(socket) = UdpSocket::bind(local).await {
                    sockets.push((Arc::new(socket), target));
                }
            }
            let (heard, mut packets) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let listeners: Vec<_> = sockets
                .iter()
                .map(|(socket, _)| {
                    let socket = Arc::clone(socket);
                    let heard = heard.clone();
                    tokio::spawn(async move {
                        let mut buffer = vec![0_u8; 9000];
                        while let Ok((length, _)) = socket.recv_from(&mut buffer).await {
                            if heard.send(buffer[..length].to_vec()).await.is_err() {
                                break;
                            }
                        }
                    })
                })
                .collect();
            drop(heard);

            let mut browse = Browse::new();
            let mut asked = false;
            let end = tokio::time::Instant::now() + window;
            let mut next = tokio::time::Instant::now();
            loop {
                if tokio::time::Instant::now() >= next {
                    // The first question again, for an answer that was lost, and what is
                    // missing of those that answered.
                    for packet in [Some(meshcop::question()), browse.follow_up()]
                        .into_iter()
                        .flatten()
                    {
                        for (socket, target) in &sockets {
                            asked |= socket.send_to(&packet, target).await.is_ok();
                        }
                    }
                    next += QUESTION_INTERVAL;
                }
                tokio::select! {
                    () = tokio::time::sleep_until(end) => break,
                    () = tokio::time::sleep_until(next) => {}
                    packet = packets.recv() => match packet {
                        Some(packet) => {
                            browse.read(&packet);
                        }
                        // Every listener has ended: nothing more can arrive.
                        None => break,
                    },
                }
            }
            for listener in listeners {
                listener.abort();
            }
            asked.then(|| browse.routers())
        })
    }

    fn routes(&self) -> Option<Vec<Route>> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/net/ipv6_route")
                .ok()
                .map(|table| reach::parse_ipv6_routes(&table))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// A Thread network as a commissioning offers it to a device.
pub(crate) struct Offer {
    /// The name the network is known under.
    pub(crate) name: String,
    /// The extended PAN id of the network.
    pub(crate) id: [u8; 8],
    /// The dataset for the engine. A secret.
    pub(crate) credentials: NetworkCredentials,
}

/// The Thread networks of the running controller.
pub(crate) struct Part {
    /// The store, or why it could not be read.
    networks: Mutex<Result<ThreadNetworks, String>>,
    lan: Arc<dyn Lan>,
    /// The Thread radio of this machine, where the configuration names one.
    #[cfg(feature = "thread-radio")]
    radio: Option<radio::Radio>,
}

impl std::fmt::Debug for Part {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Part").finish_non_exhaustive()
    }
}

/// Text somebody on the local network chose, without what could change a terminal or a
/// log line.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn hex(octets: &[u8]) -> String {
    use std::fmt::Write as _;
    octets.iter().fold(String::new(), |mut text, octet| {
        let _ = write!(text, "{octet:02x}");
        text
    })
}

/// The failure for an error of the store. The store's messages name networks, never an
/// octet of a dataset.
fn failure(error: &ThreadError) -> Failure {
    let code = match error {
        ThreadError::Dataset(_) | ThreadError::NoExtendedPanId | ThreadError::PendingDataset => {
            ErrorCode::InvalidDataset
        }
        ThreadError::NameTaken { .. } => ErrorCode::ThreadNameTaken,
        ThreadError::UnknownNetwork { .. } => ErrorCode::UnknownThreadNetwork,
        ThreadError::CorruptRecord | ThreadError::Storage(_) => ErrorCode::Storage,
        _ => ErrorCode::InvalidRequest,
    };
    let mut message = error.to_string();
    if let ThreadError::Storage(cause) = error {
        message = format!("the Thread networks could not be written: {cause}");
    }
    Failure::new(code, message)
}

/// A network as answers carry it: nothing of its keys but whether they are there.
fn network_json(network: &Network, default: bool) -> Value {
    let info = network.dataset.info();
    json!({
        "name": network.name,
        "default": default,
        "network_name": info.network_name,
        "channel": info.channel.map(|channel| channel.number),
        "channel_page": info.channel.map(|channel| channel.page),
        "pan_id": info.pan_id.map(|id| format!("{id:04x}")),
        "extended_pan_id": info.extended_pan_id.map(|id| hex(&id)),
        "mesh_local_prefix": info.mesh_local_prefix.map(|prefix| {
            let mut address = [0_u8; 16];
            address[..8].copy_from_slice(&prefix);
            format!("{}/64", Ipv6Addr::from(address))
        }),
        "active_timestamp": info.active_timestamp,
        "has_network_key": info.has_network_key,
        "has_pskc": info.has_pskc,
    })
}

impl Part {
    /// Reads the networks from the state directory. A record that cannot be read leaves a
    /// part that says so to every request; the record is not touched.
    pub(crate) fn load(storage: Arc<dyn Storage>, lan: Arc<dyn Lan>) -> Self {
        let networks = ThreadNetworks::load(storage).map_err(|error| {
            let reason = match &error {
                ThreadError::Storage(cause) => format!("{error}: {cause}"),
                _ => error.to_string(),
            };
            warn!(
                "the Thread networks are not available: {reason}; devices on other networks \
                 are commissioned as before"
            );
            reason
        });
        if let Ok(networks) = &networks {
            info!(
                networks = networks.networks().len(),
                "Thread networks loaded"
            );
        }
        Self {
            networks: Mutex::new(networks),
            lan,
            #[cfg(feature = "thread-radio")]
            radio: None,
        }
    }

    /// The same part with the Thread radio of this machine.
    #[cfg(feature = "thread-radio")]
    pub(crate) fn with_radio(mut self, radio: radio::Radio) -> Self {
        self.radio = Some(radio);
        self
    }

    /// Runs `f` on the store.
    fn with<T>(
        &self,
        f: impl FnOnce(&mut ThreadNetworks) -> Result<T, ThreadError>,
    ) -> Result<T, Failure> {
        let mut networks = self.networks.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *networks {
            Ok(networks) => f(networks).map_err(|error| failure(&error)),
            Err(reason) => Err(Failure::new(
                ErrorCode::Storage,
                format!("the Thread networks are not available: {reason}"),
            )),
        }
    }

    /// What the state of the controller says about Thread: how many networks are known and
    /// which one is the default, or why they are not available.
    pub(crate) fn status(&self) -> Value {
        let networks = self.networks.lock().unwrap_or_else(PoisonError::into_inner);
        match &*networks {
            Ok(networks) => json!({
                "enabled": true,
                "networks": networks.networks().len(),
                "default": networks.default_network().map(|network| &network.name),
                "error": null,
            }),
            Err(reason) => json!({
                "enabled": true,
                "networks": null,
                "default": null,
                "error": reason,
            }),
        }
    }

    /// The networks that are known.
    pub(crate) fn list(&self) -> Result<Value, Failure> {
        self.with(|networks| {
            let list: Vec<Value> = networks
                .networks()
                .iter()
                .map(|network| network_json(network, networks.is_default(&network.name)))
                .collect();
            Ok(json!({
                "networks": list,
                "default": networks.default_network().map(|network| &network.name),
            }))
        })
    }

    /// One network.
    pub(crate) fn show(&self, name: &str) -> Result<Value, Failure> {
        self.with(|networks| {
            let network = networks.get(name)?;
            Ok(network_json(network, networks.is_default(name)))
        })
    }

    /// Takes a dataset in. The text is read here and nowhere repeated.
    pub(crate) fn import(
        &self,
        name: Option<&str>,
        dataset: &Secret<String>,
        default: bool,
    ) -> Result<Value, Failure> {
        let dataset = Dataset::from_hex(dataset.expose())
            .map_err(|error| failure(&ThreadError::Dataset(error)))?;
        // A network that is not known yet and is given no name gets the one of its dataset,
        // which has to be a name a new network may have.
        let derived = match name {
            Some(_) => None,
            None => self.with(|networks| {
                let info = dataset.info();
                let known = info
                    .extended_pan_id
                    .is_some_and(|id| networks.by_extended_pan_id(id).is_some());
                Ok(info.network_name.clone().filter(|_| !known))
            })?,
        };
        if let Some(name) = name.or(derived.as_deref())
            && matches!(name, "." | "..")
        {
            check_new_thread_name(name)?;
        }
        let answer = self.with(|networks| {
            let imported = networks.import(name, dataset, default)?;
            let network = networks.get(&imported.name)?;
            let mut answer = network_json(network, imported.default);
            answer["replaced"] = json!(imported.replaced);
            Ok(answer)
        })?;
        info!(
            network = answer["name"].as_str().unwrap_or_default(),
            replaced = answer["replaced"].as_bool().unwrap_or_default(),
            default = answer["default"].as_bool().unwrap_or_default(),
            "Thread network imported"
        );
        Ok(answer)
    }

    /// Forgets a network.
    pub(crate) fn forget(&self, name: &str) -> Result<Value, Failure> {
        let default = self.with(|networks| networks.forget(name))?;
        info!(network = name, "Thread network forgotten");
        Ok(json!({ "name": name, "forgotten": true, "default": default }))
    }

    /// Makes a network the default.
    pub(crate) fn set_default(&self, name: &str) -> Result<Value, Failure> {
        self.with(|networks| networks.set_default(name))?;
        info!(network = name, "Thread network made the default");
        Ok(json!({ "default": name }))
    }

    /// A border router as answers carry it, with the name of the known network it is on.
    fn router_json(&self, router: &BorderRouter) -> Value {
        let known = router.extended_pan_id.and_then(|id| {
            let networks = self.networks.lock().unwrap_or_else(PoisonError::into_inner);
            networks
                .as_ref()
                .ok()
                .and_then(|networks| networks.by_extended_pan_id(id))
                .map(|network| network.name.clone())
        });
        json!({
            "instance": router.instance,
            "host": router.host,
            "addresses": router.addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "vendor": router.vendor,
            "model": router.model,
            "network_name": router.network_name,
            "extended_pan_id": router.extended_pan_id.map(|id| hex(&id)),
            "thread_version": router.thread_version,
            "thread_active": router.thread_active,
            "omr_prefix": router.omr_prefix.map(|prefix| prefix.to_string()),
            "known_as": known,
        })
    }

    /// Looks for the border routers on the local network.
    pub(crate) async fn routers(&self, window: Duration) -> Result<Value, Failure> {
        let Some(routers) = self.lan.search(window).await else {
            return Err(Failure::new(
                ErrorCode::Internal,
                "the search for border routers could not be made: this host has no network \
                 interface to ask on",
            ));
        };
        let routers: Vec<Value> = routers
            .iter()
            .map(|router| self.router_json(router))
            .collect();
        Ok(json!({ "window_s": window.as_secs(), "border_routers": routers }))
    }

    /// The network a commissioning offers a device that joins Thread: the one of this
    /// name, or the default; `None` when no name is given and no network is known.
    ///
    /// # Errors
    ///
    /// For a network that is named: [`ErrorCode::UnknownThreadNetwork`] for a name no
    /// network has, [`ErrorCode::InvalidDataset`] for a network whose dataset has no key,
    /// which no device can join with, [`ErrorCode::Storage`] when the networks cannot be
    /// read. A default that cannot be offered is not offered.
    pub(crate) fn offer(&self, name: Option<&str>) -> Result<Option<Offer>, Failure> {
        let offer = self.with(|networks| {
            let network = match name {
                Some(name) => networks.get(name)?,
                None => match networks.default_network() {
                    Some(network) => network,
                    None => return Ok(None),
                },
            };
            let info = network.dataset.info();
            Ok(Some((
                network.name.clone(),
                info.extended_pan_id,
                info.has_network_key,
                NetworkCredentials::thread(network.dataset.expose_tlvs().to_vec()),
            )))
        });
        let named = name;
        let offer = match (offer, name) {
            // Networks that cannot be read are no reason to refuse a commissioning that
            // names none: the state says that they are not available.
            (Err(_), None) => return Ok(None),
            (offer, _) => offer?,
        };
        let Some((name, id, has_key, credentials)) = offer else {
            return Ok(None);
        };
        let Some(id) = id.filter(|_| has_key) else {
            // A default no device can join with is no reason to refuse a commissioning that
            // names no network: most of them have nothing to do with Thread. A device that
            // asks for a Thread network is then told that it is given none.
            if named.is_none() {
                return Ok(None);
            }
            return Err(Failure::new(
                ErrorCode::InvalidDataset,
                format!(
                    "the dataset of the Thread network {name:?} has no network key: no device \
                     can join with it. Import the whole active dataset of the network"
                ),
            )
            .with("thread_network", json!(name)));
        };
        Ok(Some(Offer {
            name,
            id,
            credentials,
        }))
    }

    /// What looks into a commissioning that offered this network and failed. `only` says
    /// that Thread was the only kind of network the device was offered.
    pub(crate) fn diagnosis(self: &Arc<Self>, offer: &Offer, only: bool) -> Diagnosis {
        let part = Arc::clone(self);
        let (name, id) = (offer.name.clone(), offer.id);
        Box::new(move |error, steps| {
            // The device was told to join and was looked for on the network afterwards.
            let joined = steps.contains(&CommissioningStep::JoiningNetwork)
                && steps.contains(&CommissioningStep::FindingOperational);
            // And the network it joined was this one: the engine says so, or it had no
            // other one to join.
            let thread = match error {
                EngineError::NetworkRefused { kind, .. } => *kind == NetworkKind::Thread,
                EngineError::CommissioningFailed { .. } => only,
                _ => false,
            };
            Box::pin(async move {
                if !(joined && thread) {
                    return None;
                }
                let routers = part.lan.search(DIAGNOSIS_WINDOW).await;
                let routes = part.lan.routes();
                let hint = reach::hint(id, routers.as_deref(), routes.as_deref())?;
                Some(hint_failure(&hint, &name))
            })
        })
    }
}

/// What a hint adds to the failure of a commissioning: its name, the network, and the
/// sentences for people.
fn hint_failure(hint: &Hint, network: &str) -> super::Found {
    let (message, details) = match hint {
        Hint::NoBorderRouter { others } => (
            format!(
                "The device joined the Thread network {network:?} and cannot be reached from \
                 here: no border router of that network answered a search on the local \
                 network (border routers of other networks that answered: {others}). A device on a Thread network is \
                 reached through a border router of its network that is on the same local \
                 network as this host; a firewall on this host must let the answers to a \
                 DNS-SD search in"
            ),
            vec![("border_routers_seen", json!(others))],
        ),
        Hint::NoRoute { prefix, router } => (
            format!(
                "The device joined the Thread network {network:?} and cannot be reached from \
                 here: the border router {:?} of that network answered a search, and this \
                 host has no route to the prefix {prefix} of the network. A host takes that \
                 route from the router advertisements of the border router; Linux does so \
                 only where the interface accepts route information: set \
                 `net.ipv6.conf.<interface>.accept_ra_rt_info_max_plen` to 64, and \
                 `accept_ra` to 2 on a host that forwards IPv6",
                plain(router)
            ),
            vec![
                ("prefix", json!(prefix.to_string())),
                ("border_router", json!(plain(router))),
            ],
        ),
    };
    super::Found {
        hint: hint.name(),
        message,
        details: [("thread_network", json!(network))]
            .into_iter()
            .chain(details)
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A local network that says what the test tells it to.
    #[derive(Default)]
    pub(crate) struct FakeLan {
        /// What a search finds; `None` when it cannot be made.
        pub(crate) routers: Mutex<Option<Vec<BorderRouter>>>,
        /// The routes of the host; `None` when they cannot be read.
        pub(crate) routes: Mutex<Option<Vec<Route>>>,
        /// How many searches were made.
        pub(crate) searches: std::sync::atomic::AtomicUsize,
    }

    impl Lan for FakeLan {
        fn search(&self, _window: Duration) -> BoxFuture<'_, Option<Vec<BorderRouter>>> {
            self.searches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let routers = self.routers.lock().expect("the routers").clone();
            Box::pin(async move { routers })
        }

        fn routes(&self) -> Option<Vec<Route>> {
            self.routes.lock().expect("the routes").clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use matter_rs_controller::thread::meshcop::testing::Announcement;

    use super::*;

    fn announcement() -> Announcement<'static> {
        Announcement {
            instance: "Router One",
            host: "router-one",
            txt: vec![
                ("nn", b"home".to_vec()),
                ("xp", vec![0xd0, 0, 0, 0, 0, 0, 0, 1]),
                ("vn", b"Example Vendor".to_vec()),
                ("mn", b"Model 1".to_vec()),
            ],
            addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9))],
            ttl: 120,
        }
    }

    /// A border router on a socket of this machine: it answers the first question with its
    /// name alone and every later one with all its records, like one whose answer does not
    /// carry the additional records.
    async fn responder() -> (SocketAddr, tokio::task::JoinHandle<usize>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("a socket");
        let address = socket.local_addr().expect("an address");
        let task = tokio::spawn(async move {
            let mut buffer = [0_u8; 1500];
            let mut questions = 0;
            loop {
                let Ok(Ok((length, asker))) =
                    tokio::time::timeout(Duration::from_secs(10), socket.recv_from(&mut buffer))
                        .await
                else {
                    return questions;
                };
                questions += 1;
                // What is asked: the service the first time, the instance afterwards.
                let first = buffer[..length] == meshcop::question()[..];
                let answer = if first {
                    announcement().packet_of(false, false, false)
                } else {
                    announcement().packet()
                };
                socket.send_to(&answer, asker).await.expect("an answer");
            }
        });
        (address, task)
    }

    #[tokio::test]
    async fn a_search_asks_hears_and_asks_for_what_is_missing() {
        let (address, responder) = responder().await;
        let lan = MdnsLan {
            targets: Targets::Fixed(vec![("127.0.0.1:0".parse().expect("an address"), address)]),
        };
        let routers = lan
            .search(Duration::from_millis(2500))
            .await
            .expect("a search that asked");
        assert_eq!(routers.len(), 1, "{routers:?}");
        let router = &routers[0];
        assert_eq!(router.instance, "Router One");
        assert_eq!(router.vendor.as_deref(), Some("Example Vendor"));
        assert_eq!(router.model.as_deref(), Some("Model 1"));
        assert_eq!(router.network_name.as_deref(), Some("home"));
        assert_eq!(router.extended_pan_id, Some([0xd0, 0, 0, 0, 0, 0, 0, 1]));
        assert_eq!(router.host.as_deref(), Some("router-one"));
        assert_eq!(router.addresses, announcement().addresses);
        responder.abort();
    }

    #[tokio::test]
    async fn a_search_nobody_answers_finds_nobody_and_one_that_cannot_ask_says_so() {
        // A socket that never answers.
        let silent = UdpSocket::bind("127.0.0.1:0").await.expect("a socket");
        let lan = MdnsLan {
            targets: Targets::Fixed(vec![(
                "127.0.0.1:0".parse().expect("an address"),
                silent.local_addr().expect("an address"),
            )]),
        };
        assert_eq!(
            lan.search(Duration::from_millis(300)).await,
            Some(Vec::new())
        );
        // No way to ask at all.
        let nowhere = MdnsLan {
            targets: Targets::Fixed(Vec::new()),
        };
        assert_eq!(nowhere.search(Duration::from_millis(300)).await, None);
    }
}
