//! Network setup: the interface the node announces on, the dual-stack Matter socket and the
//! mDNS socket with its multicast memberships.
//!
//! The Matter socket is bound explicitly: an IPv6 socket with `IPV6_V6ONLY` off when both
//! families are enabled, so that IPv4 datagrams arrive on Windows too (where the default is
//! on), an IPv4 socket for IPv4 only, an IPv6-only socket for IPv6 only. The interface named in
//! the configuration (or the one chosen by the heuristic below) decides which addresses the mDNS
//! responder announces and which multicast groups it joins; an interface without IPv6 is
//! tolerated and simply announces IPv4 only.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};

use async_io::Async;
use matter_rs_engine::{Error, NetworkConfig};
use rs_matter::transport::network::mdns::{
    MDNS_IPV4_BROADCAST_ADDR, MDNS_IPV6_BROADCAST_ADDR, MDNS_PORT,
};
use socket2::{Domain, Protocol, Socket, Type};

/// The addresses of the interface the node uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterfaceAddresses {
    /// The interface name.
    pub(crate) name: String,
    /// The interface index, for IPv6 multicast.
    pub(crate) index: u32,
    /// The IPv4 address, if the interface has one and IPv4 is enabled.
    pub(crate) ipv4: Option<Ipv4Addr>,
    /// The IPv6 addresses (link-local first), empty when the interface has none or IPv6 is
    /// disabled.
    pub(crate) ipv6: Vec<Ipv6Addr>,
}

impl InterfaceAddresses {
    /// Whether both are the same addresses on the same interface; the order in which the
    /// system lists them says nothing.
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        let sorted = |addresses: &[Ipv6Addr]| {
            let mut addresses = addresses.to_vec();
            addresses.sort_unstable();
            addresses
        };
        self.name == other.name
            && self.index == other.index
            && self.ipv4 == other.ipv4
            && sorted(&self.ipv6) == sorted(&other.ipv6)
    }
}

/// One interface as the system reports it, before the configuration is applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SystemInterface {
    pub(crate) name: String,
    pub(crate) index: u32,
    pub(crate) loopback: bool,
    pub(crate) ipv4: Vec<Ipv4Addr>,
    pub(crate) ipv6: Vec<Ipv6Addr>,
    /// Those of `ipv6` that are not meant to be handed to others, as far as the system says:
    /// see [`unsettled_addresses`].
    pub(crate) unsettled: Vec<Ipv6Addr>,
    /// Whether the interface cannot be the network of the host, as far as the system says:
    /// see [`leads_nowhere`]. The choice of the interface a node announces itself on does
    /// not look at it.
    pub(crate) dead_end: bool,
}

impl SystemInterface {
    /// Whether the interface can be what connects the host to its network.
    pub(crate) fn is_uplink(&self) -> bool {
        !self.loopback && !self.dead_end
    }
}

/// The interfaces of this host, grouped by name.
pub(crate) fn system_interfaces() -> io::Result<Vec<SystemInterface>> {
    let mut interfaces: Vec<SystemInterface> = Vec::new();
    let unsettled = unsettled_addresses();
    for entry in if_addrs::get_if_addrs()? {
        let interface = match interfaces.iter_mut().find(|i| i.name == entry.name) {
            Some(interface) => interface,
            None => {
                interfaces.push(SystemInterface {
                    name: entry.name.clone(),
                    index: entry.index.unwrap_or(0),
                    loopback: entry.is_loopback(),
                    ..SystemInterface::default()
                });
                interfaces.last_mut().expect("just pushed")
            }
        };
        if let Some(index) = entry.index {
            interface.index = index;
        }
        interface.loopback |= entry.is_loopback();
        match entry.addr {
            if_addrs::IfAddr::V4(v4) => interface.ipv4.push(v4.ip),
            if_addrs::IfAddr::V6(v6) => {
                interface.ipv6.push(v6.ip);
                if unsettled
                    .iter()
                    .any(|(name, ip)| *name == entry.name && *ip == v6.ip)
                {
                    interface.unsettled.push(v6.ip);
                }
            }
        }
    }
    mark_dead_ends(&mut interfaces);
    Ok(interfaces)
}

/// Marks the interfaces that cannot be the network of the host. Linux tells; elsewhere
/// every interface can be.
fn mark_dead_ends(interfaces: &mut [SystemInterface]) {
    #[cfg(target_os = "linux")]
    {
        // Below the process's own directory, where a service with a restricted view of
        // /proc has them too.
        let mut routed = parse_default_routes_v4(
            &std::fs::read_to_string("/proc/self/net/route").unwrap_or_default(),
        );
        routed.extend(parse_default_routes_v6(
            &std::fs::read_to_string("/proc/self/net/ipv6_route").unwrap_or_default(),
        ));
        let devices = std::path::Path::new("/sys/class/net");
        for interface in interfaces.iter_mut().filter(|i| !i.loopback) {
            interface.dead_end = leads_nowhere(devices, &interface.name, &routed);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = interfaces;
}

/// Whether the interface `name` cannot be the network of the host: it is not a piece of
/// hardware, is not built on one (as a bridge, a bond or a VLAN is), and no default route
/// leads through it. That is what the bridges of container and virtual-machine runtimes
/// are, the ends of their virtual cables, tunnels of a VPN that is not the way out, and the
/// interface of a Thread border router. `devices` is the directory the system lists its
/// interfaces in (`/sys/class/net`); an interface it does not list can be the network.
///
/// Inside a container the interface of the host's network is a virtual cable as well; it
/// counts because the default route leads through it.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn leads_nowhere(devices: &std::path::Path, name: &str, routed: &[String]) -> bool {
    /// How deep interfaces built on each other are followed.
    const DEPTH: usize = 4;

    fn hardware(devices: &std::path::Path, name: &str, depth: usize) -> bool {
        let of = devices.join(name);
        if of.join("device").exists() {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(&of) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|file| file.strip_prefix("lower_"))
                .is_some_and(|lower| hardware(devices, lower, depth - 1))
        })
    }

    if routed.iter().any(|routed| routed == name) || !devices.join(name).exists() {
        return false;
    }
    !hardware(devices, name, DEPTH)
}

/// The interfaces an IPv4 default route leads through, from the kernel's routing table
/// (`/proc/net/route`): a header line, then one line per route with the interface, the
/// destination, the gateway, the flags and, as the eighth field, the mask, in hexadecimal.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_default_routes_v4(listing: &str) -> Vec<String> {
    /// `RTF_UP` of <linux/route.h>.
    const UP: u32 = 0x1;
    listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (name, destination, flags, mask) = (
                fields.first()?,
                fields.get(1)?,
                fields.get(3)?,
                fields.get(7)?,
            );
            let zero = |field: &str| u32::from_str_radix(field, 16) == Ok(0);
            let up = u32::from_str_radix(flags, 16).ok()? & UP != 0;
            (zero(destination) && zero(mask) && up).then(|| (*name).to_owned())
        })
        .collect()
}

/// The interfaces an IPv6 default route leads through, from the kernel's routing table
/// (`/proc/net/ipv6_route`): one line per route with the destination and its prefix
/// length, the source and its prefix length, the next hop, the metric, two counters, the
/// flags and the interface. A default route the kernel keeps to refuse packets is none.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_default_routes_v6(listing: &str) -> Vec<String> {
    /// `RTF_UP` and `RTF_REJECT` of <linux/route.h>.
    const UP: u32 = 0x1;
    const REJECT: u32 = 0x200;
    listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [destination, length, _, _, _, _, _, _, flags, name] = fields[..] else {
                return None;
            };
            let flags = u32::from_str_radix(flags, 16).ok()?;
            let default = u128::from_str_radix(destination, 16) == Ok(0)
                && u8::from_str_radix(length, 16) == Ok(0);
            (default && flags & UP != 0 && flags & REJECT == 0).then(|| name.to_owned())
        })
        .collect()
}

/// The IPv6 addresses that are not to be announced while there are others, with the names of
/// their interfaces: temporary ones (the privacy extensions replace them every day), and
/// deprecated ones (the router withdrew their prefix, but the system keeps them for up to two
/// hours for the connections that use them), tentative ones and those another host has.
///
/// The portable listing does not tell them apart. Linux does in a file; elsewhere the list
/// is empty and every address counts.
fn unsettled_addresses() -> Vec<(String, Ipv6Addr)> {
    // Below the process's own directory, where a service with a restricted view of /proc has
    // it too. Without IPv6 there is no such file.
    #[cfg(target_os = "linux")]
    let listing = std::fs::read_to_string("/proc/self/net/if_inet6").unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let listing = String::new();
    parse_unsettled(&listing)
}

/// Reads the kernel's list of IPv6 addresses. One line per address: 32 hex digits, interface
/// index, prefix length, scope, flags, interface name. A line that looks different is passed
/// over.
fn parse_unsettled(listing: &str) -> Vec<(String, Ipv6Addr)> {
    // `IFA_F_*` of <linux/if_addr.h>.
    const TEMPORARY: u32 = 0x01;
    const DUPLICATE: u32 = 0x08;
    const DEPRECATED: u32 = 0x20;
    const TENTATIVE: u32 = 0x40;
    listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [address, _, _, _, flags, name] = fields[..] else {
                return None;
            };
            let address = Ipv6Addr::from(u128::from_str_radix(address, 16).ok()?);
            let flags = u32::from_str_radix(flags, 16).ok()?;
            (flags & (TEMPORARY | DUPLICATE | DEPRECATED | TENTATIVE) != 0)
                .then(|| (name.to_owned(), address))
        })
        .collect()
}

/// Picks the interface for `config` from `interfaces`: the named one, or the first
/// non-loopback interface with an IPv4 address and a link-local IPv6 address, then the first
/// with an IPv4 address, then the first with any address.
pub(crate) fn choose_interface(
    config: &NetworkConfig,
    interfaces: &[SystemInterface],
) -> Result<InterfaceAddresses, Error> {
    let chosen = match &config.interface {
        Some(name) => {
            interfaces
                .iter()
                .find(|i| &i.name == name)
                .ok_or_else(|| Error::InvalidIdentity {
                    reason: format!("network interface {name:?} does not exist"),
                })?
        }
        None => {
            let candidates = || interfaces.iter().filter(|i| !i.loopback);
            candidates()
                .find(|i| !i.ipv4.is_empty() && i.ipv6.iter().any(|ip| is_unicast_link_local(*ip)))
                .or_else(|| candidates().find(|i| !i.ipv4.is_empty()))
                .or_else(|| candidates().find(|i| !i.ipv6.is_empty()))
                .ok_or_else(|| Error::InvalidIdentity {
                    reason: String::from("no network interface with an address found"),
                })?
        }
    };
    addresses_of(config, chosen, None).ok_or_else(|| Error::InvalidIdentity {
        reason: format!(
            "network interface {:?} has no address of an enabled IP family",
            chosen.name
        ),
    })
}

/// Whether the host has a network for a node with the configuration `config`: the
/// interface the node is told to use has an address of an enabled IP family, or, when it
/// is told none, any interface that can be the network of the host has
/// ([`SystemInterface::is_uplink`]). The interface the node names has the last word: it
/// counts whatever it is.
#[cfg_attr(
    not(any(feature = "ble-advertise", feature = "host-wifi")),
    allow(dead_code)
)]
pub(crate) fn has_network(config: &NetworkConfig, interfaces: &[SystemInterface]) -> bool {
    if config.interface.is_some() {
        return choose_interface(config, interfaces).is_ok();
    }
    interfaces
        .iter()
        .any(|interface| interface.is_uplink() && addresses_of(config, interface, None).is_some())
}

/// The addresses of `interface` the node announces under `config`; `None` when it has none.
///
/// Of several IPv4 addresses `current`, the one announced so far, is kept while it is there.
/// An IPv4 address from the link-local range is taken only when there is no other: a host
/// gives itself one while it waits for DHCP.
pub(crate) fn addresses_of(
    config: &NetworkConfig,
    interface: &SystemInterface,
    current: Option<Ipv4Addr>,
) -> Option<InterfaceAddresses> {
    let ipv4 = if config.ipv4 {
        let routable = || interface.ipv4.iter().filter(|ip| !ip.is_link_local());
        routable()
            .find(|ip| Some(**ip) == current)
            .or_else(|| routable().next())
            .or_else(|| interface.ipv4.first())
            .copied()
    } else {
        None
    };
    let mut ipv6: Vec<Ipv6Addr> = Vec::new();
    if config.ipv6 {
        for link_local in [true, false] {
            let all = || {
                let addresses = interface.ipv6.iter().copied();
                addresses.filter(|ip| !ip.is_loopback() && is_unicast_link_local(*ip) == link_local)
            };
            let settled = || all().filter(|ip| !interface.unsettled.contains(ip));
            // An address that will not last is better than none of its kind.
            if settled().next().is_some() {
                ipv6.extend(settled());
            } else {
                ipv6.extend(all());
            }
        }
    }
    (ipv4.is_some() || !ipv6.is_empty()).then(|| InterfaceAddresses {
        name: interface.name.clone(),
        index: interface.index,
        ipv4,
        ipv6,
    })
}

fn is_unicast_link_local(ip: Ipv6Addr) -> bool {
    ip.segments()[0] & 0xFFC0 == 0xFE80
}

/// Binds the Matter UDP socket on the configured port for the enabled IP families.
pub(crate) fn bind_matter_socket(config: &NetworkConfig) -> io::Result<UdpSocket> {
    let socket = match (config.ipv4, config.ipv6) {
        (true, false) => {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.bind(
                &SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, config.port)).into(),
            )?;
            socket
        }
        (ipv4, true) => {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_only_v6(!ipv4)?;
            socket.bind(
                &SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, config.port, 0, 0)).into(),
            )?;
            socket
        }
        (false, false) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "neither IPv4 nor IPv6 is enabled",
            ));
        }
    };
    Ok(socket.into())
}

/// Binds the mDNS socket (port 5353, shared with other responders through `SO_REUSEADDR`) and
/// joins the mDNS multicast groups on `interface` for the enabled families.
///
/// Returns the socket and whether the IPv6 group was joined; a failed IPv6 join on an interface
/// without IPv6 is logged once and tolerated, as is a failed IPv4 join.
pub(crate) fn bind_mdns_socket(
    config: &NetworkConfig,
    interface: &InterfaceAddresses,
) -> io::Result<(UdpSocket, bool)> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_only_v6(!config.ipv4)?;
    socket
        .bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, MDNS_PORT, 0, 0)).into())?;
    // Outgoing multicast leaves through the chosen interface, not through whatever interface
    // the routing table prefers for the multicast range (on a multi-homed host often a virtual
    // adapter), and is looped back to listeners on this host.
    if let Some(ipv4) = interface.ipv4 {
        socket.set_multicast_if_v4(&ipv4)?;
        socket.set_multicast_loop_v4(true)?;
    }
    if !interface.ipv6.is_empty() {
        socket.set_multicast_if_v6(interface.index)?;
        socket.set_multicast_loop_v6(true)?;
    }
    // Linux gives a socket the datagrams of every multicast group any socket of the host
    // joined, on every interface, unless told otherwise: with this off, the IPv4 group is
    // heard on the chosen interface only. (IPv6 has no such switch for a joined group; there
    // the receiving side tells the interfaces apart by the sender's scope.)
    #[cfg(target_os = "linux")]
    if interface.ipv4.is_some() {
        socket.set_multicast_all_v4(false)?;
    }
    let socket: UdpSocket = socket.into();

    if let Some(ipv4) = interface.ipv4
        && let Err(error) = socket.join_multicast_v4(&MDNS_IPV4_BROADCAST_ADDR, &ipv4)
    {
        log::warn!(
            "mDNS: joining the IPv4 group on {} ({ipv4}) failed: {error}",
            interface.name
        );
    }
    let ipv6_joined = if interface.ipv6.is_empty() {
        log::info!(
            "mDNS: interface {} has no IPv6 address, announcing on IPv4 only",
            interface.name
        );
        false
    } else {
        match socket.join_multicast_v6(&MDNS_IPV6_BROADCAST_ADDR, interface.index) {
            Ok(()) => true,
            Err(error) => {
                log::warn!(
                    "mDNS: joining the IPv6 group on {} failed, announcing on IPv4 only: {error}",
                    interface.name
                );
                false
            }
        }
    };
    Ok((socket, ipv6_joined))
}

/// Registers a bound socket with the reactor of the engine's thread.
///
/// The socket is switched to non-blocking mode here. rs-matter waits until a socket is
/// readable before it receives, so a blocking socket seems to work, until a receive finds
/// nothing after all: Windows reports a send to a closed port as a connection reset of the
/// next receive, rs-matter's adapter ignores it and receives again, and that second receive
/// would block the whole engine thread until the next datagram arrives. A node that talks to
/// a peer that has gone off the network (a controller does, with every device that is
/// switched off) would then answer nothing any more and could not even be stopped.
pub(crate) fn register(socket: UdpSocket) -> io::Result<Async<UdpSocket>> {
    Async::new(socket)
}

/// The mDNS host name of a node: 16 hexadecimal digits derived from its unique id, so that the
/// name is stable across restarts and distinct for distinct nodes.
pub(crate) fn hostname(unique_id: &str) -> String {
    // FNV-1a over the unique id; a hash, not a secret.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in unique_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016X}")
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use matter_rs_engine::{Error, NetworkConfig};

    use super::{
        SystemInterface, addresses_of, bind_matter_socket, choose_interface, has_network, hostname,
        leads_nowhere, parse_default_routes_v4, parse_default_routes_v6, parse_unsettled, register,
    };

    fn lan() -> SystemInterface {
        SystemInterface {
            name: "lan".into(),
            index: 7,
            loopback: false,
            ipv4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            ipv6: vec![
                Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
                Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            ],
            unsettled: vec![],
            dead_end: false,
        }
    }

    fn v4_only() -> SystemInterface {
        SystemInterface {
            name: "eth".into(),
            index: 3,
            loopback: false,
            ipv4: vec![Ipv4Addr::new(10, 0, 0, 2)],
            ipv6: vec![],
            unsettled: vec![],
            dead_end: false,
        }
    }

    fn loopback() -> SystemInterface {
        SystemInterface {
            name: "lo".into(),
            index: 1,
            loopback: true,
            ipv4: vec![Ipv4Addr::LOCALHOST],
            ipv6: vec![Ipv6Addr::LOCALHOST],
            unsettled: vec![],
            dead_end: false,
        }
    }

    /// The bridge of a container runtime: an address of each family, and no way out.
    fn bridge(name: &str, index: u32) -> SystemInterface {
        SystemInterface {
            name: name.into(),
            index,
            loopback: false,
            ipv4: vec![Ipv4Addr::new(172, 17, 0, 1)],
            ipv6: vec![Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x42)],
            unsettled: vec![],
            dead_end: true,
        }
    }

    /// The interface a node announces itself on is chosen as it always was: whether an
    /// interface can be the network of the host is not looked at. A host whose first
    /// interface is a bridge without a way out keeps announcing on it until its
    /// configuration names another one, and a host whose bridge comes later is not
    /// affected at all.
    #[test]
    fn the_choice_of_the_interface_does_not_look_at_dead_ends() {
        let config = NetworkConfig::default();
        for (list, chosen) in [
            (vec![loopback(), bridge("docker0", 2), lan()], "docker0"),
            (vec![loopback(), lan(), bridge("docker0", 9)], "lan"),
            (vec![loopback(), v4_only(), bridge("virbr0", 9)], "virbr0"),
            (vec![loopback(), bridge("docker0", 2)], "docker0"),
            (
                vec![bridge("br-1", 2), bridge("veth1", 3), v4_only()],
                "br-1",
            ),
        ] {
            assert_eq!(choose_interface(&config, &list).unwrap().name, chosen);
            // The same list without the marks gives the same choice.
            let unmarked: Vec<SystemInterface> = list
                .into_iter()
                .map(|interface| SystemInterface {
                    dead_end: false,
                    ..interface
                })
                .collect();
            assert_eq!(choose_interface(&config, &unmarked).unwrap().name, chosen);
        }
    }

    /// A host has a network when an interface that can be its network has an address.
    /// Bridges of containers and virtual machines do not make one, however many there
    /// are; an interface the configuration names counts whatever it is.
    #[test]
    fn bridges_without_a_way_out_are_no_network() {
        let config = NetworkConfig::default();
        let virtual_only = [
            loopback(),
            bridge("docker0", 2),
            bridge("veth3f2a", 3),
            bridge("virbr0", 4),
            bridge("podman1", 5),
        ];
        assert!(!has_network(&config, &virtual_only));
        assert!(choose_interface(&config, &virtual_only).is_ok());
        let mut with_lan = virtual_only.to_vec();
        with_lan.push(lan());
        assert!(has_network(&config, &with_lan));
        assert!(!has_network(&config, &[loopback()]));
        assert!(!has_network(&config, &[]));

        // An uplink without an address of an enabled family is no network either.
        let v4_off = NetworkConfig {
            ipv4: false,
            ..NetworkConfig::default()
        };
        assert!(!has_network(&v4_off, &[loopback(), v4_only()]));

        let named = NetworkConfig {
            interface: Some("docker0".into()),
            ..NetworkConfig::default()
        };
        assert!(has_network(&named, &virtual_only));
        let named = NetworkConfig {
            interface: Some("lan".into()),
            ..NetworkConfig::default()
        };
        assert!(!has_network(&named, &virtual_only));
    }

    /// What the kernel's routing tables say about the way out.
    #[test]
    fn default_routes_are_read_from_the_routing_tables() {
        let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                  eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
                  docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
                  wg0\t00000000\t00000000\t0000\t0\t0\t0\t00000000\t0\t0\t0\n\
                  short line\n";
        assert_eq!(parse_default_routes_v4(v4), ["eth0"]);
        assert!(parse_default_routes_v4("").is_empty());

        let v6 = "\
20010db8000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000064 00000002 00000000 00400001     eth0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000002 00000000 00400003    wlan0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000004 00000000 80200001       lo
not a route
zz 00 0 00 0 0 0 0 00000003 eth9
";
        assert_eq!(parse_default_routes_v6(v6), ["wlan0"]);
        assert!(parse_default_routes_v6("").is_empty());
    }

    /// What the system's list of interfaces says about what an interface is made of.
    #[test]
    fn hardware_and_what_is_built_on_it_can_be_the_network() {
        let devices = std::env::temp_dir().join(format!("mrs-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&devices);
        let make = |path: &str| std::fs::create_dir_all(devices.join(path)).unwrap();
        // A network card, a bridge on it, a VLAN on the bridge.
        make("eth0/device");
        make("br0/lower_eth0");
        make("br0.7/lower_br0");
        // The bridge of a container runtime with the end of a virtual cable in it, a
        // tunnel, and the interface a container has.
        make("docker0/lower_veth1");
        make("veth1");
        make("tun0");
        make("eth1");
        // Two interfaces that name each other.
        make("loop-a/lower_loop-b");
        make("loop-b/lower_loop-a");

        let none: [String; 0] = [];
        for (name, nowhere) in [
            ("eth0", false),
            ("br0", false),
            ("br0.7", false),
            ("docker0", true),
            ("veth1", true),
            ("tun0", true),
            ("eth1", true),
            ("loop-a", true),
            // Not listed: nothing says it leads nowhere.
            ("unknown0", false),
        ] {
            assert_eq!(leads_nowhere(&devices, name, &none), nowhere, "{name}");
        }
        // A default route makes a network of anything: the interface of a container.
        let routed = [String::from("eth1")];
        assert!(!leads_nowhere(&devices, "eth1", &routed));
        assert!(leads_nowhere(&devices, "tun0", &routed));
        std::fs::remove_dir_all(&devices).unwrap();
    }

    #[test]
    fn the_named_interface_wins() {
        let config = NetworkConfig {
            interface: Some("eth".into()),
            ..NetworkConfig::default()
        };
        let chosen = choose_interface(&config, &[loopback(), lan(), v4_only()]).unwrap();
        assert_eq!(chosen.name, "eth");
        assert_eq!(chosen.ipv4, Some(Ipv4Addr::new(10, 0, 0, 2)));
        assert!(chosen.ipv6.is_empty());

        let config = NetworkConfig {
            interface: Some("missing".into()),
            ..NetworkConfig::default()
        };
        assert!(matches!(
            choose_interface(&config, &[lan()]),
            Err(Error::InvalidIdentity { .. })
        ));
    }

    #[test]
    fn the_heuristic_prefers_ipv4_with_link_local_ipv6() {
        let chosen =
            choose_interface(&NetworkConfig::default(), &[loopback(), v4_only(), lan()]).unwrap();
        assert_eq!(chosen.name, "lan");
        assert_eq!(chosen.index, 7);
        // Link-local first, then the routable address.
        assert_eq!(
            chosen.ipv6,
            vec![
                Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
                Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)
            ]
        );

        let chosen = choose_interface(&NetworkConfig::default(), &[loopback(), v4_only()]).unwrap();
        assert_eq!(chosen.name, "eth");

        assert!(matches!(
            choose_interface(&NetworkConfig::default(), &[loopback()]),
            Err(Error::InvalidIdentity { .. })
        ));
    }

    #[test]
    fn disabled_families_are_left_out() {
        let config = NetworkConfig {
            ipv6: false,
            ..NetworkConfig::default()
        };
        let chosen = choose_interface(&config, &[lan()]).unwrap();
        assert!(chosen.ipv6.is_empty());
        assert!(chosen.ipv4.is_some());

        let config = NetworkConfig {
            ipv4: false,
            ..NetworkConfig::default()
        };
        assert!(matches!(
            choose_interface(&config, &[v4_only()]),
            Err(Error::InvalidIdentity { .. })
        ));
    }

    #[test]
    fn addresses_that_do_not_last_are_left_out_while_there_are_others() {
        let stable = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let temporary = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xabcd);
        let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let mut interface = lan();
        interface.ipv6 = vec![temporary, stable, link_local];
        interface.unsettled = vec![temporary];
        let config = NetworkConfig::default();
        let ipv6 =
            |interface: &SystemInterface| addresses_of(&config, interface, None).unwrap().ipv6;
        assert_eq!(ipv6(&interface), vec![link_local, stable]);
        // The link-local address is no replacement for the only one that is routable.
        interface.ipv6 = vec![temporary, link_local];
        assert_eq!(ipv6(&interface), vec![link_local, temporary]);
    }

    #[test]
    fn a_self_assigned_ipv4_address_is_the_last_choice() {
        let own = Ipv4Addr::new(169, 254, 1, 1);
        let leased = Ipv4Addr::new(192, 0, 2, 1);
        let mut interface = v4_only();
        interface.ipv4 = vec![own];
        let config = NetworkConfig::default();
        let ipv4 = |interface: &SystemInterface, current| {
            addresses_of(&config, interface, current).unwrap().ipv4
        };
        assert_eq!(ipv4(&interface, None), Some(own));
        interface.ipv4 = vec![own, leased];
        assert_eq!(ipv4(&interface, Some(own)), Some(leased));
    }

    #[test]
    fn the_kernel_tells_which_addresses_do_not_last() {
        let listing = "\
20010db8000000000000000000000001 02 40 00 00     eth0
20010db8000000000000000000000002 02 40 00 01     eth0
20010db8000000000000000000000003 02 40 00 20     eth0
20010db8000000000000000000000004 02 40 00 80     eth0
fe800000000000000000000000000001 03 40 20 c0    wlan0
not a line of the kernel
zz 02 40 00 01 eth0
";
        let address = |last| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last);
        assert_eq!(
            parse_unsettled(listing),
            vec![
                (String::from("eth0"), address(2)),
                (String::from("eth0"), address(3)),
                (
                    String::from("wlan0"),
                    Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)
                ),
            ]
        );
        assert!(parse_unsettled("").is_empty());
    }

    #[test]
    fn matter_socket_binds_for_each_family_set() {
        for (ipv4, ipv6) in [(true, true), (true, false), (false, true)] {
            let config = NetworkConfig {
                ipv4,
                ipv6,
                port: 0,
                ..NetworkConfig::default()
            };
            let socket = bind_matter_socket(&config).unwrap();
            let local = socket.local_addr().unwrap();
            assert_eq!(local.is_ipv6(), ipv6, "{ipv4} {ipv6}");
            assert_ne!(local.port(), 0);
        }
        let config = NetworkConfig {
            ipv4: false,
            ipv6: false,
            ..NetworkConfig::default()
        };
        assert!(bind_matter_socket(&config).is_err());
    }

    /// The node has to announce its link-local address, so the interface listing must not
    /// lose it. The kernel's own list is the reference.
    #[cfg(target_os = "linux")]
    #[test]
    fn link_local_addresses_are_listed() {
        // One line per address: 32 hex digits, interface index, prefix length, scope, flags,
        // interface name. Scope 0x20 is link-local.
        let Ok(kernel) = std::fs::read_to_string("/proc/net/if_inet6") else {
            return; // No IPv6 on this host.
        };
        let listed = super::system_interfaces().unwrap();
        for line in kernel.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [address, _, _, scope, _, name] = fields[..] else {
                panic!("unexpected line in /proc/net/if_inet6: {line:?}");
            };
            if scope != "20" {
                continue;
            }
            let address = Ipv6Addr::from(u128::from_str_radix(address, 16).unwrap());
            assert!(
                listed
                    .iter()
                    .any(|i| i.name == name && i.ipv6.contains(&address)),
                "the link-local address of {name} is missing from the interface listing"
            );
        }
    }

    #[test]
    fn hostname_is_stable_hex() {
        let name = hostname("bridge-1");
        assert_eq!(name.len(), 16);
        assert!(name.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(name, hostname("bridge-1"));
        assert_ne!(name, hostname("bridge-2"));
    }

    /// A receive on a registered socket that has nothing to receive returns at once: the
    /// engine's thread is never parked inside a socket call.
    #[test]
    fn a_registered_socket_never_blocks() {
        let config = NetworkConfig {
            interface: None,
            ipv4: true,
            ipv6: false,
            port: 0,
        };
        let socket = register(bind_matter_socket(&config).expect("a socket")).expect("registered");
        let mut buffer = [0_u8; 16];
        let error = socket
            .get_ref()
            .recv_from(&mut buffer)
            .expect_err("nothing was sent");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }
}
