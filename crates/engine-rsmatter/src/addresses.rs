//! The addresses the node announces, kept current while it runs.
//!
//! The addresses of an interface change under a running node: the provider hands out another
//! IPv6 prefix, DHCP another IPv4 address, or the interface gets its global address only
//! after the node has started. The node asks for them again at an interval ([`INTERVAL`]) and
//! an [`AddressWatch`] decides what a reading means. Asking is a system call that takes some
//! microseconds, and it needs neither unsafe code nor a listener per operating system.
//!
//! The rules:
//!
//! - A reading that equals what is announced changes nothing, in whatever order the system
//!   lists the addresses.
//! - A reading that differs counts once a second one, [`SETTLE`] later, says the same.
//!   Addresses come and go one by one while an interface is configured anew.
//! - An interface without any usable address, or one that is not there, is no change: there is
//!   nothing to announce and nobody to hear it. What was announced last stays until there are
//!   addresses again, and those are announced even when they are the old ones, because the
//!   network may have forgotten the node meanwhile and a new interface of the same name has
//!   none of the multicast memberships of the old one.
//! - The node stays with the interface it chose at its start. Only when the configuration
//!   names none, and that interface has been without an address for [`GONE_FOR_GOOD`], another
//!   one is chosen; the node returns as soon as its first choice has an address again.
//! - A node that started on a host without a network has no interface yet
//!   ([`AddressWatch::waiting`]). It takes the first one that fits its configuration, and
//!   that one is its choice from then on.
//! - While there is nothing to announce the node asks more often ([`OFFLINE_INTERVAL`]):
//!   somebody waits for the node to turn up.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::{Error, NetworkConfig};

use crate::network::{
    InterfaceAddresses, SystemInterface, addresses_of, choose_interface, system_interfaces,
};

/// How often the node asks for its addresses. DNS-SD records live 120 seconds, so a tenth of
/// that keeps the time in which others hold a stale address well below what their caches
/// allow anyway.
const INTERVAL: Duration = Duration::from_secs(10);

/// How often the node asks while it has no address to announce: a host that was just given
/// a network is found on it within seconds.
const OFFLINE_INTERVAL: Duration = Duration::from_secs(2);

/// How long after a differing reading the second one is taken.
const SETTLE: Duration = Duration::from_secs(2);

/// How long the interface the node chose itself has to be without an address before another
/// one is chosen: longer than a router or a switch takes to restart, since the other interface
/// is often a virtual one that leads nowhere.
const GONE_FOR_GOOD: Duration = Duration::from_secs(300);

/// Lists the interfaces of the host. The tests of this crate put a list of their own here.
pub(crate) type InterfaceSource = Arc<dyn Fn() -> io::Result<Vec<SystemInterface>> + Send + Sync>;

/// Where the interfaces are read from, and how often.
#[derive(Clone)]
pub(crate) struct Interfaces {
    pub(crate) source: InterfaceSource,
    pub(crate) interval: Duration,
    pub(crate) offline_interval: Duration,
    pub(crate) settle: Duration,
    pub(crate) gone_for_good: Duration,
}

impl Default for Interfaces {
    /// The interfaces of this host.
    fn default() -> Self {
        Self {
            source: Arc::new(system_interfaces),
            interval: INTERVAL,
            offline_interval: OFFLINE_INTERVAL,
            settle: SETTLE,
            gone_for_good: GONE_FOR_GOOD,
        }
    }
}

impl Interfaces {
    /// The same interfaces without those that cannot be the network of the host: what a
    /// node chooses from that waits for its host to be given a network, and must not
    /// settle on the bridge of a container runtime meanwhile.
    #[cfg_attr(not(feature = "host-wifi"), allow(dead_code))]
    pub(crate) fn uplinks_only(mut self) -> Self {
        let all = self.source;
        self.source = Arc::new(move || {
            all().map(|mut list| {
                list.retain(|interface| interface.loopback || interface.is_uplink());
                list
            })
        });
        self
    }

    /// Picks the interface for `config` as the node starts.
    pub(crate) fn select(&self, config: &NetworkConfig) -> Result<InterfaceAddresses, Error> {
        let interfaces = (self.source)().map_err(|error| Error::InvalidIdentity {
            reason: format!("the network interfaces cannot be listed: {error}"),
        })?;
        choose_interface(config, &interfaces)
    }
}

/// What to do after a reading.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Read again after this time.
    Wait(Duration),
    /// Serve these addresses from now on, and say so with [`AddressWatch::serve`]. Until then
    /// every further reading that finds them says the same.
    Change(InterfaceAddresses),
}

/// Decides which readings are a change of the node's addresses.
pub(crate) struct AddressWatch {
    config: NetworkConfig,
    interfaces: Interfaces,
    /// The interface chosen at the start.
    home: String,
    served: InterfaceAddresses,
    /// The differing addresses of the last reading, waiting to be confirmed.
    pending: Option<InterfaceAddresses>,
    /// Since when neither the interface at the start nor the one in use has an address.
    gone_since: Option<Instant>,
    /// Whether the node was without an address since it last announced.
    was_gone: bool,
    /// Whether the node has not had an interface yet.
    homeless: bool,
}

impl AddressWatch {
    /// A watch for a node that serves `served`, its choice at the start.
    pub(crate) fn new(
        config: NetworkConfig,
        interfaces: Interfaces,
        served: InterfaceAddresses,
    ) -> Self {
        Self {
            config,
            interfaces,
            home: served.name.clone(),
            served,
            pending: None,
            gone_since: None,
            was_gone: false,
            homeless: false,
        }
    }

    /// A watch for a node that started without an interface to serve: the host had no
    /// network. The first interface that fits the configuration is a change.
    pub(crate) fn waiting(config: NetworkConfig, interfaces: Interfaces) -> Self {
        let name = config.interface.clone().unwrap_or_default();
        Self {
            config,
            interfaces,
            home: name.clone(),
            served: InterfaceAddresses {
                name,
                index: 0,
                ipv4: None,
                ipv6: Vec::new(),
            },
            pending: None,
            gone_since: None,
            // Nothing was announced, so there is nothing to warn about.
            was_gone: true,
            homeless: true,
        }
    }

    /// The addresses the node serves.
    pub(crate) fn served(&self) -> &InterfaceAddresses {
        &self.served
    }

    /// Notes that the node serves `addresses` now.
    pub(crate) fn serve(&mut self, addresses: InterfaceAddresses) {
        if self.homeless {
            self.homeless = false;
            self.home.clone_from(&addresses.name);
        }
        self.served = addresses;
        self.pending = None;
        self.was_gone = false;
    }

    /// Reads the interfaces, at the time `now`.
    pub(crate) fn read(&mut self, now: Instant) -> Step {
        let found = match (self.interfaces.source)() {
            Ok(interfaces) => self.find(&interfaces, now),
            Err(error) => {
                // Says nothing about the addresses, so nothing is concluded from it.
                log::debug!("the network interfaces cannot be listed: {error}");
                return Step::Wait(self.interfaces.interval);
            }
        };
        let Some(found) = found else {
            self.pending = None;
            if !self.was_gone {
                self.was_gone = true;
                log::warn!(
                    "network interface {} has no usable address any more; waiting for one",
                    self.served.name
                );
            }
            return Step::Wait(self.interfaces.offline_interval);
        };
        if !self.was_gone && found.same_as(&self.served) {
            self.pending = None;
            return Step::Wait(self.interfaces.interval);
        }
        if self.pending.as_ref().is_some_and(|p| p.same_as(&found)) {
            return Step::Change(found);
        }
        self.pending = Some(found);
        Step::Wait(self.interfaces.settle)
    }

    /// How long to wait after a change that could not be served.
    pub(crate) fn retry_after(&self) -> Duration {
        self.interfaces.interval
    }

    /// The addresses the node should serve according to `interfaces`, if there are any.
    fn find(&mut self, interfaces: &[SystemInterface], now: Instant) -> Option<InterfaceAddresses> {
        let known = [&self.home, &self.served.name];
        let found = known.into_iter().find_map(|name| {
            let interface = interfaces.iter().find(|i| &i.name == name)?;
            addresses_of(&self.config, interface, self.served.ipv4)
        });
        if found.is_some() {
            self.gone_since = None;
            return found;
        }
        let since = *self.gone_since.get_or_insert(now);
        if self.config.interface.is_some()
            || (!self.homeless
                && now.saturating_duration_since(since) < self.interfaces.gone_for_good)
        {
            return None;
        }
        choose_interface(&self.config, interfaces).ok()
    }
}

impl fmt::Display for InterfaceAddresses {
    /// The interface, its IPv4 address and the number of its IPv6 addresses, for the log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "interface {} (IPv4 ", self.name)?;
        match self.ipv4 {
            Some(ip) => write!(f, "{ip}")?,
            None => f.write_str("none")?,
        }
        match self.ipv6.len() {
            0 => f.write_str(", IPv6 none)"),
            count => write!(f, ", IPv6 {count} address(es))"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use matter_rs_engine::NetworkConfig;

    use super::{AddressWatch, Interfaces, Step};
    use crate::network::{InterfaceAddresses, SystemInterface};

    const LINK_LOCAL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    const OLD: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xa, 0, 0, 0, 0, 1);
    const NEW: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xb, 0, 0, 0, 0, 1);
    const IPV4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

    fn interface(name: &str, ipv4: &[Ipv4Addr], ipv6: &[Ipv6Addr]) -> SystemInterface {
        SystemInterface {
            name: name.into(),
            index: 7,
            ipv4: ipv4.to_vec(),
            ipv6: ipv6.to_vec(),
            ..SystemInterface::default()
        }
    }

    fn lan(ipv6: &[Ipv6Addr]) -> SystemInterface {
        interface("lan", &[IPV4], ipv6)
    }

    fn other() -> SystemInterface {
        interface("other", &[Ipv4Addr::new(198, 51, 100, 1)], &[LINK_LOCAL])
    }

    /// A node that waits for its host to be given a network chooses among the interfaces
    /// that can be that network: the bridge of a container runtime is not there for it,
    /// before or after the network came. Without the restriction the choice is the old one.
    #[test]
    fn a_node_that_waits_for_a_network_does_not_settle_on_a_dead_end() {
        let bridge = SystemInterface {
            dead_end: true,
            ..interface("docker0", &[Ipv4Addr::new(172, 17, 0, 1)], &[LINK_LOCAL])
        };
        let list = Arc::new(Mutex::new(vec![bridge.clone()]));
        let read = Arc::clone(&list);
        let all = Interfaces {
            source: Arc::new(move || Ok(read.lock().unwrap().clone())),
            ..Interfaces::default()
        };
        let config = NetworkConfig::default();
        let uplinks = all.clone().uplinks_only();
        assert_eq!(all.select(&config).unwrap().name, "docker0");
        assert!(uplinks.select(&config).is_err(), "a dead end was chosen");

        *list.lock().unwrap() = vec![bridge, lan(&[LINK_LOCAL])];
        assert_eq!(all.select(&config).unwrap().name, "docker0");
        assert_eq!(uplinks.select(&config).unwrap().name, "lan");
    }

    /// A watch on a list the test changes, with a clock the test moves.
    struct Bench {
        list: Arc<Mutex<Option<Vec<SystemInterface>>>>,
        watch: AddressWatch,
        now: Instant,
    }

    impl Bench {
        fn new(config: NetworkConfig, list: Vec<SystemInterface>) -> Self {
            let list = Arc::new(Mutex::new(Some(list)));
            let read = Arc::clone(&list);
            let interfaces = Interfaces {
                source: Arc::new(move || {
                    read.lock()
                        .unwrap()
                        .clone()
                        .ok_or_else(|| io::Error::other("no list"))
                }),
                ..Interfaces::default()
            };
            let start = interfaces.select(&config).expect("an interface");
            Self {
                list,
                watch: AddressWatch::new(config, interfaces, start),
                now: Instant::now(),
            }
        }

        fn set(&self, list: Vec<SystemInterface>) {
            *self.list.lock().unwrap() = Some(list);
        }

        /// One reading. A wait passes at once.
        fn read(&mut self) -> Step {
            let step = self.watch.read(self.now);
            if let Step::Wait(time) = &step {
                self.now += *time;
            }
            step
        }

        /// A reading that changes nothing. While there is nothing to announce the next
        /// one comes sooner.
        fn unchanged(&mut self) {
            let step = self.read();
            let wait = if self.watch.was_gone {
                super::OFFLINE_INTERVAL
            } else {
                super::INTERVAL
            };
            assert_eq!(step, Step::Wait(wait));
        }

        /// Two readings that confirm one another; the change is served.
        fn changed(&mut self) -> InterfaceAddresses {
            assert_eq!(self.read(), Step::Wait(super::SETTLE));
            let Step::Change(new) = self.read() else {
                panic!("two equal readings are a change");
            };
            self.watch.serve(new.clone());
            self.unchanged();
            new
        }
    }

    #[test]
    fn an_unchanged_list_changes_nothing_in_any_order() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[LINK_LOCAL, OLD, NEW])]);
        bench.unchanged();
        bench.set(vec![other(), lan(&[NEW, OLD, LINK_LOCAL])]);
        bench.unchanged();
    }

    #[test]
    fn a_new_prefix_counts_after_two_equal_readings() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[LINK_LOCAL, OLD])]);
        // The old address goes first, the new one comes next: two states, one change.
        bench.set(vec![lan(&[LINK_LOCAL])]);
        assert_eq!(bench.read(), Step::Wait(super::SETTLE));
        bench.set(vec![lan(&[LINK_LOCAL, NEW])]);
        let new = bench.changed();
        assert_eq!(new.ipv6, vec![LINK_LOCAL, NEW]);
        assert_eq!(new.ipv4, Some(IPV4));
    }

    #[test]
    fn addresses_that_come_back_at_once_are_no_change() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[LINK_LOCAL, OLD])]);
        bench.set(vec![lan(&[LINK_LOCAL])]);
        assert_eq!(bench.read(), Step::Wait(super::SETTLE));
        bench.set(vec![lan(&[LINK_LOCAL, OLD])]);
        bench.unchanged();
    }

    #[test]
    fn a_change_that_could_not_be_served_is_found_again() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[OLD])]);
        bench.set(vec![lan(&[NEW])]);
        assert_eq!(bench.read(), Step::Wait(super::SETTLE));
        assert!(matches!(bench.read(), Step::Change(_)));
        assert!(matches!(bench.read(), Step::Change(_)));
        // Unless it is over by then.
        bench.set(vec![lan(&[OLD])]);
        bench.unchanged();
    }

    #[test]
    fn the_ipv4_address_is_followed_and_kept_while_it_is_there() {
        let second = Ipv4Addr::new(192, 0, 2, 20);
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[LINK_LOCAL])]);
        bench.set(vec![interface("lan", &[second, IPV4], &[LINK_LOCAL])]);
        bench.unchanged();
        bench.set(vec![interface("lan", &[second], &[LINK_LOCAL])]);
        assert_eq!(bench.changed().ipv4, Some(second));
        // Without IPv4 the node goes on with IPv6 only.
        bench.set(vec![interface("lan", &[], &[LINK_LOCAL])]);
        assert_eq!(bench.changed().ipv4, None);
    }

    #[test]
    fn a_rotated_temporary_address_is_no_change() {
        let mut before = lan(&[LINK_LOCAL, OLD, Ipv6Addr::from(OLD.to_bits() + 1)]);
        before.unsettled = vec![Ipv6Addr::from(OLD.to_bits() + 1)];
        let mut after = lan(&[LINK_LOCAL, OLD, Ipv6Addr::from(OLD.to_bits() + 2)]);
        after.unsettled = vec![Ipv6Addr::from(OLD.to_bits() + 2)];
        let mut bench = Bench::new(NetworkConfig::default(), vec![before]);
        bench.set(vec![after]);
        bench.unchanged();
    }

    #[test]
    fn an_interface_that_was_gone_is_announced_again_with_the_same_addresses() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[OLD])]);
        for gone in [vec![other()], vec![interface("lan", &[], &[]), other()]] {
            bench.set(gone);
            bench.unchanged();
            bench.unchanged();
            bench.set(vec![other(), lan(&[OLD])]);
            assert_eq!(bench.changed().name, "lan");
        }
    }

    #[test]
    fn a_new_interface_of_the_same_name_is_a_change() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[OLD])]);
        let mut replaced = lan(&[OLD]);
        replaced.index = 8;
        bench.set(vec![replaced]);
        assert_eq!(bench.changed().index, 8);
    }

    #[test]
    fn another_interface_is_chosen_only_when_the_first_is_gone_for_good() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[OLD])]);
        // A better candidate alone is no reason to move.
        bench.set(vec![other(), interface("lan", &[], &[OLD])]);
        assert_eq!(bench.changed().name, "lan");

        bench.set(vec![other()]);
        let start = bench.now;
        while bench.now < start + super::GONE_FOR_GOOD {
            bench.unchanged();
        }
        assert_eq!(bench.changed().name, "other");
        // The first choice is back.
        bench.set(vec![other(), lan(&[OLD])]);
        assert_eq!(bench.changed().name, "lan");
    }

    #[test]
    fn a_configured_interface_is_never_left() {
        let config = NetworkConfig {
            interface: Some("lan".into()),
            ..NetworkConfig::default()
        };
        let mut bench = Bench::new(config, vec![lan(&[OLD])]);
        bench.set(vec![other()]);
        let start = bench.now;
        while bench.now < start + super::GONE_FOR_GOOD + Duration::from_secs(60) {
            bench.unchanged();
        }
    }

    #[test]
    fn a_list_that_cannot_be_read_says_nothing() {
        let mut bench = Bench::new(NetworkConfig::default(), vec![lan(&[OLD])]);
        *bench.list.lock().unwrap() = None;
        bench.unchanged();
        bench.set(vec![lan(&[OLD])]);
        bench.unchanged();
    }
}
