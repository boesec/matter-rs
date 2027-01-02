//! Whether the host of the node has a network.
//!
//! Two things go by it: a node is advertised over Bluetooth only while its host has no
//! network, and a node that sets up the Wi-Fi of its host offers that only then. The host
//! has a network when the interface the node is told to use has an address of an enabled
//! IP family, or, when it is told none, any interface that can be the network of a host:
//! a piece of hardware or something built on one, or the interface a default route leads
//! through. The bridges of container and virtual-machine runtimes, which have addresses on
//! every host that runs them, are no network.
//!
//! The answer is read when the node starts and then at an interval: the one the node
//! reads its addresses at while the host has a network, a shorter one while it has none,
//! and at once when somebody says that the network may have changed ([`HostNetwork::kick`]).
//! Reading is one system call and changes nothing.

use std::cell::Cell;
use std::sync::Arc;

use embassy_time::{Duration, Timer};
use matter_rs_engine::NetworkConfig;
use rs_matter::utils::futures::select;
use rs_matter::utils::sync::blocking::raw::NoopRawMutex;

use crate::addresses::Interfaces;
use crate::network::has_network;

/// Wakes a job of the engine thread, which is the only thread that uses it.
type Notification = rs_matter::utils::sync::Notification<NoopRawMutex>;

/// Says whether the host has a network. The tests of this crate put their own here.
pub(crate) type Judge = Arc<dyn Fn() -> bool + Send + Sync>;

/// What the node knows about the network of its host.
pub(crate) struct HostNetwork {
    judge: Judge,
    online: Cell<bool>,
    kicked: Notification,
    interval: Duration,
    offline_interval: Duration,
}

impl HostNetwork {
    /// Reads the network of the host for a node with the configuration `config`. With
    /// `judge`, that says it in place of the interfaces.
    pub(crate) fn new(
        interfaces: &Interfaces,
        config: &NetworkConfig,
        judge: Option<Judge>,
    ) -> Self {
        let judge = judge.unwrap_or_else(|| {
            let source = Arc::clone(&interfaces.source);
            let config = config.clone();
            Arc::new(move || {
                // A list that cannot be read says nothing; the node then goes on as a
                // node on a network, which is what it was before it looked.
                source().map_or(true, |list| has_network(&config, &list))
            })
        });
        let millis = |time: std::time::Duration| {
            Duration::from_millis(u64::try_from(time.as_millis()).unwrap_or(u64::MAX))
        };
        Self {
            online: Cell::new(judge()),
            judge,
            kicked: Notification::new(),
            interval: millis(interfaces.interval),
            offline_interval: millis(interfaces.offline_interval),
        }
    }

    /// Whether the host had a network when it was last looked at.
    pub(crate) fn online(&self) -> bool {
        self.online.get()
    }

    /// Looks again at once: something was done that may have given the host a network or
    /// taken it away.
    #[cfg_attr(not(feature = "host-wifi"), allow(dead_code))]
    pub(crate) fn kick(&self) {
        self.kicked.notify();
    }

    /// Looks, and says so when the answer is another one.
    pub(crate) fn look(&self) {
        let online = (self.judge)();
        if self.online.replace(online) != online {
            if online {
                log::info!("the host has a network");
            } else {
                log::info!("the host has no network");
            }
        }
    }

    /// Keeps the answer current. Never returns: the job ends when it is dropped with the
    /// node.
    pub(crate) async fn run(&self) -> Result<(), rs_matter::error::Error> {
        loop {
            let wait = if self.online.get() {
                self.interval
            } else {
                self.offline_interval
            };
            select(Timer::after(wait), self.kicked.wait()).await;
            self.look();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use matter_rs_engine::NetworkConfig;

    use super::HostNetwork;
    use crate::addresses::Interfaces;
    use crate::network::SystemInterface;

    fn interface(name: &str, loopback: bool) -> SystemInterface {
        SystemInterface {
            name: name.into(),
            index: 3,
            loopback,
            ipv4: vec![Ipv4Addr::new(192, 0, 2, 7)],
            ..SystemInterface::default()
        }
    }

    fn on(list: &Arc<Mutex<Option<Vec<SystemInterface>>>>) -> Interfaces {
        let read = Arc::clone(list);
        Interfaces {
            source: Arc::new(move || {
                read.lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| io::Error::other("no list"))
            }),
            ..Interfaces::default()
        }
    }

    fn config(interface: Option<&str>) -> NetworkConfig {
        NetworkConfig {
            interface: interface.map(String::from),
            ..crate::contract_on_rsmatter::network()
        }
    }

    /// A host has a network when an interface that can be its network has an address,
    /// for a node that is told none; a list that cannot be read changes nothing.
    #[test]
    fn any_interface_with_an_address_is_a_network() {
        let list = Arc::new(Mutex::new(Some(vec![interface("lo", true)])));
        let host = HostNetwork::new(&on(&list), &config(None), None);
        assert!(!host.online(), "the loopback is no network");

        *list.lock().unwrap() = Some(vec![interface("lo", true), interface("wlan0", false)]);
        host.look();
        assert!(host.online());

        *list.lock().unwrap() = None;
        host.look();
        assert!(host.online(), "an unreadable list took the network away");

        *list.lock().unwrap() = Some(Vec::new());
        host.look();
        assert!(!host.online());

        // The bridge of a container runtime is no network, with or without the loopback.
        let bridge = SystemInterface {
            dead_end: true,
            ..interface("docker0", false)
        };
        *list.lock().unwrap() = Some(vec![interface("lo", true), bridge.clone()]);
        host.look();
        assert!(!host.online(), "a bridge without a way out is a network");
        *list.lock().unwrap() = Some(vec![bridge, interface("wlan0", false)]);
        host.look();
        assert!(host.online());
    }

    /// For a node that is told an interface, only that one counts.
    #[test]
    fn the_interface_of_the_node_is_the_one_that_counts() {
        let list = Arc::new(Mutex::new(Some(vec![interface("eth0", false)])));
        let host = HostNetwork::new(&on(&list), &config(Some("wlan0")), None);
        assert!(!host.online(), "another interface than the node's counted");

        *list.lock().unwrap() = Some(vec![interface("eth0", false), interface("wlan0", false)]);
        host.look();
        assert!(host.online());
    }

    /// A test says it in place of the interfaces.
    #[test]
    fn a_judge_has_the_word() {
        let list = Arc::new(Mutex::new(Some(vec![interface("eth0", false)])));
        let says = Arc::new(AtomicBool::new(false));
        let judge = Arc::clone(&says);
        let host = HostNetwork::new(
            &on(&list),
            &config(None),
            Some(Arc::new(move || judge.load(Ordering::SeqCst))),
        );
        assert!(!host.online());
        says.store(true, Ordering::SeqCst);
        host.look();
        assert!(host.online());
    }
}
