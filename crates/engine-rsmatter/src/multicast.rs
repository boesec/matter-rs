//! The multicast addresses of the node's groups on the Matter socket.
//!
//! A controller sends a command for a group to an IPv6 multicast address that follows from
//! the fabric and the group, always to port 5540. rs-matter works out which addresses the
//! node's groups need and asks the network to join and to leave them; this module is that
//! network. It differs from rs-matter's own for a UDP socket in four ways:
//!
//! - **The interface is the node's.** A membership belongs to an interface. rs-matter joins
//!   on interface 0, which lets the system choose by its routing table: on a host with
//!   several interfaces that is not necessarily the one the node announces itself on and
//!   controllers reach it through. The addresses are joined on the interface the node's
//!   DNS-SD responder serves.
//! - **The memberships follow the interface.** When the node moves to another interface, or
//!   its interface gets its first IPv6 address, the DNS-SD job says so ([`follow`]) and every
//!   address is left on the old interface and joined on the new one. rs-matter joins an
//!   address once and never looks at it again.
//! - **What the node sends leaves on the same interface.** The node sends to groups itself
//!   when it is a controller. The address of a group names no interface, and rs-matter
//!   gives the socket none, so the routing table would choose: the socket is told to send
//!   its IPv6 multicasts on the node's interface, and told again when the node moves.
//! - **A join never fails.** rs-matter repeats a join that failed at once and without end,
//!   which keeps the node's thread busy for as long as the cause lasts. An address that
//!   cannot be joined now (no IPv6 on the interface, an IPv4-only node) is remembered as
//!   wanted, the reason is logged once, and the join is made up for when the interface
//!   changes.
//!
//! A node that does not listen on port 5540 never sees a command for a group, whatever it
//! joins: the port is not part of what a controller knows about a group. That is said once,
//! as a warning, when the first group needs an address.
//!
//! [`follow`]: GroupAddresses::follow

use std::cell::RefCell;
use std::io;
use std::net::{IpAddr, Ipv6Addr, UdpSocket};

use async_io::Async;
use matter_rs_engine::MATTER_PORT;
use rs_matter::error::Error;
use rs_matter::transport::network::NetworkMulticast;
use socket2::SockRef;

/// A socket that can join and leave an IPv6 multicast group on an interface.
pub(crate) trait Membership {
    /// Joins `address` on the interface `interface`.
    fn join(&self, address: Ipv6Addr, interface: u32) -> io::Result<()>;
    /// Leaves `address` on the interface `interface`.
    fn leave(&self, address: Ipv6Addr, interface: u32) -> io::Result<()>;
    /// Makes `interface` the one the socket's own IPv6 multicasts leave on.
    fn send_on(&self, interface: u32) -> io::Result<()>;
}

impl Membership for Async<UdpSocket> {
    fn join(&self, address: Ipv6Addr, interface: u32) -> io::Result<()> {
        self.get_ref().join_multicast_v6(&address, interface)
    }

    fn leave(&self, address: Ipv6Addr, interface: u32) -> io::Result<()> {
        self.get_ref().leave_multicast_v6(&address, interface)
    }

    fn send_on(&self, interface: u32) -> io::Result<()> {
        SockRef::from(self.get_ref()).set_multicast_if_v6(interface)
    }
}

struct State {
    /// The interface the addresses are joined on; `None` while the node has no interface
    /// with IPv6.
    interface: Option<u32>,
    /// The addresses rs-matter asked for and has not given up.
    wanted: Vec<Ipv6Addr>,
    /// Those of `wanted` that are joined on `interface`.
    joined: Vec<Ipv6Addr>,
    /// Whether the warning about the port was given.
    port_warned: bool,
    /// The interface the socket's own multicasts leave on, once it was set.
    sends_on: Option<u32>,
}

/// The multicast addresses of the node's groups, joined on the node's interface.
pub(crate) struct GroupAddresses<'a, S> {
    socket: &'a S,
    /// The port the socket is bound to.
    port: u16,
    state: RefCell<State>,
}

impl<'a, S: Membership> GroupAddresses<'a, S> {
    /// No address yet, on `socket`, which is bound to `port`; addresses are joined on
    /// `interface`, the index of the node's interface when it has IPv6.
    pub(crate) fn new(socket: &'a S, port: u16, interface: Option<u32>) -> Self {
        Self {
            socket,
            port,
            state: RefCell::new(State {
                interface,
                wanted: Vec::new(),
                joined: Vec::new(),
                port_warned: false,
                sends_on: None,
            }),
        }
    }

    /// The node's interface is `interface` from now on (`None`: it has none with IPv6):
    /// leaves every address on the interface it was joined on and joins every wanted
    /// address on the new one. Also to be called when the interface stays and its addresses
    /// changed, which is when a join that failed before may succeed.
    pub(crate) fn follow(&self, interface: Option<u32>) {
        let mut state = self.state.borrow_mut();
        if let Some(old) = state.interface
            && state.interface != interface
        {
            for address in state.joined.drain(..) {
                // The interface may be gone, and its memberships with it.
                if let Err(error) = self.socket.leave(address, old) {
                    log::debug!("group address {address} not left on interface {old}: {error}");
                }
            }
        }
        state.interface = interface;
        if let Some(interface) = interface
            && state.sends_on != Some(interface)
        {
            // What the node sends to a group leaves on the same interface. The address of a
            // group says nothing about it, and without this the routing table decides.
            match self.socket.send_on(interface) {
                Ok(()) => state.sends_on = Some(interface),
                Err(error) => log::warn!(
                    "messages for groups are not bound to interface {interface}: {error}; \
                     the system chooses where they leave"
                ),
            }
        }
        let missing: Vec<Ipv6Addr> = state
            .wanted
            .iter()
            .filter(|address| !state.joined.contains(address))
            .copied()
            .collect();
        for address in missing {
            self.try_join(&mut state, address);
        }
    }

    /// Joins `address` on the current interface, if there is one, and logs why not otherwise.
    fn try_join(&self, state: &mut State, address: Ipv6Addr) {
        let Some(interface) = state.interface else {
            log::warn!(
                "group address {address} is not joined: the node's interface has no IPv6, \
                 commands for the group do not reach this node until it has"
            );
            return;
        };
        match self.socket.join(address, interface) {
            Ok(()) => {
                log::info!("joined group address {address} on interface {interface}");
                state.joined.push(address);
            }
            Err(error) => log::warn!(
                "group address {address} is not joined on interface {interface}: {error}; \
                 commands for the group do not reach this node"
            ),
        }
    }

    fn want(&self, address: Ipv6Addr) {
        let mut state = self.state.borrow_mut();
        if !state.port_warned && self.port != MATTER_PORT {
            state.port_warned = true;
            log::warn!(
                "this node listens on port {}, and controllers send commands for a group to \
                 port {MATTER_PORT}: they will not reach it",
                self.port
            );
        }
        if state.wanted.contains(&address) {
            return;
        }
        state.wanted.push(address);
        self.try_join(&mut state, address);
    }

    fn give_up(&self, address: Ipv6Addr) {
        let mut state = self.state.borrow_mut();
        state.wanted.retain(|wanted| *wanted != address);
        let Some(position) = state.joined.iter().position(|joined| *joined == address) else {
            return;
        };
        state.joined.swap_remove(position);
        if let Some(interface) = state.interface {
            match self.socket.leave(address, interface) {
                Ok(()) => log::info!("left group address {address} on interface {interface}"),
                Err(error) => {
                    log::debug!(
                        "group address {address} not left on interface {interface}: {error}"
                    );
                }
            }
        }
    }

    /// The addresses that are joined right now, sorted.
    #[cfg(test)]
    pub(crate) fn joined(&self) -> Vec<Ipv6Addr> {
        let mut joined = self.state.borrow().joined.clone();
        joined.sort_unstable();
        joined
    }
}

impl<S: Membership> NetworkMulticast for &GroupAddresses<'_, S> {
    async fn join(&mut self, addr: IpAddr) -> Result<(), Error> {
        // Matter's group addresses are IPv6; rs-matter asks for no other.
        if let IpAddr::V6(address) = addr {
            self.want(address);
        }
        Ok(())
    }

    async fn leave(&mut self, addr: IpAddr) -> Result<(), Error> {
        if let IpAddr::V6(address) = addr {
            self.give_up(address);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;
    use std::net::{IpAddr, Ipv6Addr, SocketAddrV6, UdpSocket};
    use std::time::Duration;

    use async_io::Async;
    use rs_matter::transport::network::NetworkMulticast;

    use super::{GroupAddresses, Membership};
    use crate::node::block_on;

    /// A socket that records what is asked of it and refuses what the test tells it to.
    #[derive(Default)]
    struct Recorder {
        calls: RefCell<Vec<(&'static str, Ipv6Addr, u32)>>,
        refuse_joins_on: RefCell<Option<u32>>,
        /// The interfaces the socket was told to send its multicasts on, in order.
        sends_on: RefCell<Vec<u32>>,
    }

    impl Membership for Recorder {
        fn join(&self, address: Ipv6Addr, interface: u32) -> io::Result<()> {
            if *self.refuse_joins_on.borrow() == Some(interface) {
                return Err(io::Error::other("refused"));
            }
            self.calls.borrow_mut().push(("join", address, interface));
            Ok(())
        }

        fn leave(&self, address: Ipv6Addr, interface: u32) -> io::Result<()> {
            self.calls.borrow_mut().push(("leave", address, interface));
            Ok(())
        }

        fn send_on(&self, interface: u32) -> io::Result<()> {
            self.sends_on.borrow_mut().push(interface);
            Ok(())
        }
    }

    impl Recorder {
        fn take(&self) -> Vec<(&'static str, Ipv6Addr, u32)> {
            self.calls.borrow_mut().drain(..).collect()
        }
    }

    const FIRST: Ipv6Addr = Ipv6Addr::new(0xff35, 0x40, 0xfd00, 0, 0, 0x100, 0, 1);
    const SECOND: Ipv6Addr = Ipv6Addr::new(0xff35, 0x40, 0xfd00, 0, 0, 0x100, 0, 2);

    fn join<S: Membership>(addresses: &GroupAddresses<'_, S>, address: Ipv6Addr) {
        let mut network = addresses;
        block_on(network.join(IpAddr::V6(address))).expect("a join never fails");
    }

    fn leave<S: Membership>(addresses: &GroupAddresses<'_, S>, address: Ipv6Addr) {
        let mut network = addresses;
        block_on(network.leave(IpAddr::V6(address))).expect("a leave never fails");
    }

    /// Addresses are joined on the node's interface, once each, and left there.
    #[test]
    fn addresses_are_joined_on_the_nodes_interface() {
        let socket = Recorder::default();
        let addresses = GroupAddresses::new(&socket, 5540, Some(7));
        join(&addresses, FIRST);
        join(&addresses, FIRST);
        join(&addresses, SECOND);
        assert_eq!(socket.take(), [("join", FIRST, 7), ("join", SECOND, 7)]);
        leave(&addresses, FIRST);
        leave(&addresses, FIRST);
        assert_eq!(socket.take(), [("leave", FIRST, 7)]);
        assert_eq!(addresses.joined(), [SECOND]);
    }

    /// When the node moves to another interface every address moves with it.
    #[test]
    fn memberships_follow_the_interface() {
        let socket = Recorder::default();
        let addresses = GroupAddresses::new(&socket, 5540, Some(7));
        join(&addresses, FIRST);
        join(&addresses, SECOND);
        socket.take();
        addresses.follow(Some(9));
        assert_eq!(
            socket.take(),
            [
                ("leave", FIRST, 7),
                ("leave", SECOND, 7),
                ("join", FIRST, 9),
                ("join", SECOND, 9)
            ]
        );
        // The same interface again, with other addresses: nothing to do.
        addresses.follow(Some(9));
        assert!(socket.take().is_empty());
        assert_eq!(addresses.joined(), [FIRST, SECOND]);
    }

    /// What the node sends to a group leaves on the node's interface, and moves with the
    /// node; the socket is told once for every interface.
    #[test]
    fn multicasts_are_sent_on_the_nodes_interface() {
        let socket = Recorder::default();
        let addresses = GroupAddresses::new(&socket, 5540, Some(7));
        addresses.follow(Some(7));
        addresses.follow(Some(7));
        assert_eq!(*socket.sends_on.borrow(), [7]);
        // Without IPv6 the socket keeps what it has: nothing can be sent anyway.
        addresses.follow(None);
        addresses.follow(Some(9));
        addresses.follow(Some(7));
        assert_eq!(*socket.sends_on.borrow(), [7, 9, 7]);
    }

    /// An address that cannot be joined is not an error for rs-matter, which would ask
    /// again without end; it is joined when the interface changes.
    #[test]
    fn a_join_that_fails_is_made_up_for() {
        let socket = Recorder::default();
        // No interface with IPv6 yet.
        let addresses = GroupAddresses::new(&socket, 5540, None);
        join(&addresses, FIRST);
        assert!(socket.take().is_empty());
        assert!(addresses.joined().is_empty());
        // An interface that refuses.
        *socket.refuse_joins_on.borrow_mut() = Some(7);
        addresses.follow(Some(7));
        assert!(addresses.joined().is_empty());
        // The same interface once it takes the address.
        *socket.refuse_joins_on.borrow_mut() = None;
        addresses.follow(Some(7));
        assert_eq!(socket.take(), [("join", FIRST, 7)]);
        // An address that was given up meanwhile is not joined later.
        join(&addresses, SECOND);
        addresses.follow(None);
        leave(&addresses, SECOND);
        socket.take();
        addresses.follow(Some(7));
        assert_eq!(socket.take(), [("join", FIRST, 7)]);
    }

    /// On a real socket: a datagram to a group address arrives once the address is joined
    /// on the interface, and no longer after it is left. The test sends multicast, so it runs
    /// only in the network of its own that the quality gate gives every test binary
    /// (`scripts/own-network.sh`), and never puts a datagram on a real network.
    #[test]
    fn a_joined_address_receives_on_a_real_socket() {
        let Some((index, source)) = multicast_interface() else {
            eprintln!("skipped: not in the test network of scripts/own-network.sh");
            return;
        };
        let receiver =
            Async::<UdpSocket>::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).unwrap();
        let port = receiver.get_ref().local_addr().unwrap().port();
        let addresses = GroupAddresses::new(&receiver, port, Some(index));
        // The address of group 0x0101 of the fabric 0x0000_0000_0000_0001.
        let group = Ipv6Addr::new(0xff35, 0x40, 0xfd00, 0, 0, 0x100, 0, 0x0101);
        let sender = UdpSocket::bind(SocketAddrV6::new(source, 0, 0, index)).unwrap();
        sender.set_multicast_loop_v6(true).unwrap();
        let target = SocketAddrV6::new(group, port, 0, index);
        receiver
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        receiver.get_ref().set_nonblocking(false).unwrap();
        let mut buffer = [0_u8; 16];

        sender.send_to(b"before", target).unwrap();
        assert!(
            receiver.get_ref().recv_from(&mut buffer).is_err(),
            "nothing arrives before the address is joined"
        );

        join(&addresses, group);
        assert_eq!(addresses.joined(), [group]);
        sender.send_to(b"joined", target).unwrap();
        receiver
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (length, _) = receiver.get_ref().recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], b"joined");

        leave(&addresses, group);
        receiver
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        sender.send_to(b"left", target).unwrap();
        assert!(
            receiver.get_ref().recv_from(&mut buffer).is_err(),
            "nothing arrives after the address is left"
        );
    }

    /// On a real socket: a datagram to a group address that names no interface, as rs-matter
    /// sends it, leaves on the interface the socket was told, and no longer there after the
    /// node moved. Who listens on the other interface does not get it. In the test network
    /// only, as the test above.
    ///
    /// Linux only: a listener is bound to its interface, which no other system offers, and
    /// the test network exists there only.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_multicast_leaves_on_the_interface_the_node_uses() {
        let Some((index, _)) = multicast_interface() else {
            eprintln!("skipped: not in the test network of scripts/own-network.sh");
            return;
        };
        let interfaces = crate::network::system_interfaces().expect("the interfaces are listed");
        let by = |wanted: &dyn Fn(&crate::network::SystemInterface) -> bool| {
            interfaces
                .iter()
                .find(|interface| wanted(interface))
                .expect("the interface is listed")
                .clone()
        };
        let network = by(&|interface| interface.index == index);
        let loopback = by(&|interface| interface.loopback);
        let group = Ipv6Addr::new(0xff35, 0x40, 0xfd00, 0, 0, 0x100, 0, 0x0102);
        // A listener that hears one interface only. Joining there is not enough: the system
        // hands a multicast to every socket that joined its address anywhere, so the socket
        // is bound to the interface as well.
        let listener = |interface: &crate::network::SystemInterface| {
            let socket =
                UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).unwrap();
            socket2::SockRef::from(&socket)
                .bind_device(Some(interface.name.as_bytes()))
                .expect("a socket is bound to an interface");
            socket.join_multicast_v6(&group, interface.index).unwrap();
            socket
        };
        let (on_network, on_loopback) = (listener(&network), listener(&loopback));
        let (index, loopback) = (network.index, loopback.index);
        let hears = |socket: &UdpSocket, wait: Duration| {
            socket.set_read_timeout(Some(wait)).unwrap();
            let mut buffer = [0_u8; 16];
            socket
                .recv_from(&mut buffer)
                .ok()
                .map(|(length, _)| buffer[..length].to_vec())
        };
        let (long, short) = (Duration::from_secs(10), Duration::from_millis(300));

        let sender =
            Async::<UdpSocket>::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).unwrap();
        let addresses = GroupAddresses::new(&sender, 5540, Some(index));
        let send = |text: &[u8]| {
            for socket in [&on_network, &on_loopback] {
                let port = socket.local_addr().unwrap().port();
                // No interface in the address: scope 0.
                let target = SocketAddrV6::new(group, port, 0, 0);
                // The loopback interface takes no multicast on every system: then the
                // datagram is refused, which is as good as not arriving.
                let _ = sender.get_ref().send_to(text, target);
            }
        };

        addresses.follow(Some(index));
        send(b"network");
        assert_eq!(hears(&on_network, long).as_deref(), Some(&b"network"[..]));
        assert_eq!(hears(&on_loopback, short), None);

        addresses.follow(Some(loopback));
        send(b"loopback");
        assert_eq!(hears(&on_network, short), None);

        addresses.follow(Some(index));
        send(b"back");
        assert_eq!(hears(&on_network, long).as_deref(), Some(&b"back"[..]));
        assert_eq!(hears(&on_loopback, short), None);
    }

    /// The interface of the test network, which leads nowhere: its index and its link-local
    /// address. `None` on any other network. The interface is known by the address
    /// `scripts/own-network.sh` gives it, from the range reserved for documentation.
    fn multicast_interface() -> Option<(u32, Ipv6Addr)> {
        const TEST_NETWORK: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 1);
        crate::network::system_interfaces()
            .ok()?
            .into_iter()
            .filter(|interface| !interface.loopback && interface.index != 0)
            .filter(|interface| interface.ipv6.contains(&TEST_NETWORK))
            .find_map(|interface| {
                interface
                    .ipv6
                    .iter()
                    .find(|address| address.is_unicast_link_local())
                    .map(|address| (interface.index, *address))
            })
    }
}
