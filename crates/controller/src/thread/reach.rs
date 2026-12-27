//! Why a Thread device that joined its network is not reached, as far as that can be told.
//!
//! A device on a Thread network is reached through a border router: the border router is on
//! the local network, announces itself there ([`meshcop`](super::meshcop)) and tells the
//! hosts of that network, in its router advertisements, which prefix lies behind it (a
//! route information option, RFC 4191). A host reaches the device when it has taken that
//! route. Linux takes it only where the interface accepts route information
//! (`net.ipv6.conf.<interface>.accept_ra_rt_info_max_plen` of at least 64, and
//! `accept_ra = 2` on a host that forwards).
//!
//! [`hint`] names one of two reasons, and only when it was found out, never by default:
//!
//! - [`Hint::NoBorderRouter`]: a search was made, every border router that answered named
//!   its network, and none of them is on the network of the device.
//! - [`Hint::NoRoute`]: a border router of the network answered and named the prefix of its
//!   network, the routes of this host were read, and none of them but the default route
//!   leads to that prefix.
//!
//! A search that could not be made, a border router that does not say its network or its
//! prefix, routes that cannot be read: each leaves the reason unknown, and [`hint`] says
//! nothing.

use alloc::string::String;
use alloc::vec::Vec;
use core::net::Ipv6Addr;

use super::meshcop::{BorderRouter, Prefix};

/// The flag of a route that is up (`RTF_UP` of Linux).
const ROUTE_UP: u32 = 0x0001;
/// The flag of a route that refuses what it matches (`RTF_REJECT` of Linux).
const ROUTE_REJECT: u32 = 0x0200;

/// A route of this host that leads somewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// What it leads to.
    pub prefix: Prefix,
    /// The interface it leaves through.
    pub device: String,
}

/// Reads the IPv6 routes of Linux as `/proc/net/ipv6_route` lists them: per line the
/// destination and its prefix length, the source and its prefix length, the next hop, the
/// metric, two counters, the flags and the interface, the numbers in hexadecimal. Routes
/// that are not up, that refuse, and those of the loopback interface (the host's own
/// addresses) are left out, as is every line that has not this form.
#[must_use]
pub fn parse_ipv6_routes(text: &str) -> Vec<Route> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            let &[destination, length, _, _, _, _, _, _, flags, device] = fields.as_slice() else {
                return None;
            };
            if destination.len() != 32 {
                return None;
            }
            let address = Ipv6Addr::from(u128::from_str_radix(destination, 16).ok()?);
            let prefix = Prefix::new(address, u8::from_str_radix(length, 16).ok()?)?;
            let flags = u32::from_str_radix(flags, 16).ok()?;
            (flags & ROUTE_UP != 0 && flags & ROUTE_REJECT == 0 && device != "lo").then(|| Route {
                prefix,
                device: String::from(device),
            })
        })
        .collect()
}

/// Why a Thread device that joined its network is not reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hint {
    /// No border router of the device's network answered a search on the local network.
    NoBorderRouter {
        /// How many border routers of other networks answered.
        others: usize,
    },
    /// This host has no route to the prefix of the device's network.
    NoRoute {
        /// The prefix the border router named.
        prefix: Prefix,
        /// The instance name of that border router. Chosen by the border router.
        router: String,
    },
}

impl Hint {
    /// The stable name of the hint.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::NoBorderRouter { .. } => "no-border-router",
            Self::NoRoute { .. } => "no-route",
        }
    }
}

/// What can be said about why a device on the network with this extended PAN id is not
/// reached. `routers` is what a search found, `None` when none could be made; `routes` are
/// the routes of this host, `None` when they cannot be read.
#[must_use]
pub fn hint(
    network: [u8; 8],
    routers: Option<&[BorderRouter]>,
    routes: Option<&[Route]>,
) -> Option<Hint> {
    let routers = routers?;
    let of_network: Vec<&BorderRouter> = routers
        .iter()
        .filter(|router| router.extended_pan_id == Some(network))
        .collect();
    if of_network.is_empty() {
        // One that does not say its network may be the one.
        return routers
            .iter()
            .all(|router| router.extended_pan_id.is_some())
            .then_some(Hint::NoBorderRouter {
                others: routers.len(),
            });
    }
    let routes = routes?;
    let reached = |prefix: &Prefix| {
        routes
            .iter()
            .any(|route| route.prefix.length > 0 && route.prefix.covers(prefix))
    };
    // Every border router of the network has to say its prefix: one that does not may be
    // the way that works.
    let mut missing = None;
    for router in of_network {
        let prefix = router.omr_prefix?;
        if reached(&prefix) {
            return None;
        }
        missing.get_or_insert(Hint::NoRoute {
            prefix,
            router: router.instance.clone(),
        });
    }
    missing
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::{Hint, Route, hint, parse_ipv6_routes};
    use crate::thread::meshcop::{BorderRouter, Prefix};

    const NETWORK: [u8; 8] = [0xd0, 0, 0, 0, 0, 0, 0, 1];
    const OTHER: [u8; 8] = [0xd0, 0, 0, 0, 0, 0, 0, 2];

    fn prefix(text: &str, length: u8) -> Prefix {
        Prefix::new(text.parse().expect("an address"), length).expect("a prefix")
    }

    fn router(instance: &str, network: Option<[u8; 8]>, omr: Option<Prefix>) -> BorderRouter {
        BorderRouter {
            instance: String::from(instance),
            extended_pan_id: network,
            omr_prefix: omr,
            ..BorderRouter::default()
        }
    }

    fn route(text: &str, length: u8) -> Route {
        Route {
            prefix: prefix(text, length),
            device: String::from("eth0"),
        }
    }

    /// The table of a host with a global address, a default route, a route it took from a
    /// border router's advertisement, a route that refuses and its own addresses.
    const TABLE: &str = "\
20010db8000000010000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000064 00000001 00000000 00000001     eth0
fd123456789a00010000000000000000 40 00000000000000000000000000000000 00 fe800000000000000000000000000099 00000064 00000001 00000000 00800003     eth0
fd00000000000000000000000000dead 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000400 00000001 00000000 00000201       lo
fdaa0000000000000000000000000000 30 00000000000000000000000000000000 00 00000000000000000000000000000000 00000400 00000001 00000000 00000200     eth0
fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001     eth0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000002 00000000 00000003     eth0
20010db8000000010000000000000005 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000002 00000000 80200001       lo
this line is no route
";

    #[test]
    fn the_routes_of_linux_are_read() {
        let routes = parse_ipv6_routes(TABLE);
        let shown: Vec<String> = routes
            .iter()
            .map(|route| alloc::format!("{} {}", route.prefix, route.device))
            .collect();
        assert_eq!(
            shown,
            [
                "2001:db8:0:1::/64 eth0",
                "fd12:3456:789a:1::/64 eth0",
                "fe80::/64 eth0",
                "::/0 eth0",
            ]
        );
        assert!(parse_ipv6_routes("").is_empty());
        assert!(parse_ipv6_routes("zz 40 0 0 0 0 0 0 1 eth0\n\u{0}\n").is_empty());
    }

    #[test]
    fn no_border_router_of_the_network_is_said_when_a_search_found_none() {
        // Nobody answered.
        assert_eq!(
            hint(NETWORK, Some(&[]), None),
            Some(Hint::NoBorderRouter { others: 0 })
        );
        // Only border routers of other networks answered.
        let others = [
            router("a", Some(OTHER), None),
            router("b", Some(OTHER), None),
        ];
        let said = hint(NETWORK, Some(&others), None).expect("a hint");
        assert_eq!(said, Hint::NoBorderRouter { others: 2 });
        assert_eq!(said.name(), "no-border-router");
    }

    #[test]
    fn nothing_is_said_about_border_routers_that_was_not_found_out() {
        // No search could be made.
        assert_eq!(hint(NETWORK, None, Some(&[])), None);
        // One that answered does not say which network it is on.
        let unclear = [router("a", Some(OTHER), None), router("b", None, None)];
        assert_eq!(hint(NETWORK, Some(&unclear), Some(&[])), None);
    }

    #[test]
    fn a_missing_route_is_said_when_the_prefix_and_the_routes_are_known() {
        let omr = prefix("fd12:3456:789a:1::", 64);
        let routers = [
            router("Router One", Some(NETWORK), Some(omr)),
            router("x", Some(OTHER), None),
        ];
        // Only the default route and the local network.
        let routes = vec![
            route("::", 0),
            route("2001:db8:0:1::", 64),
            route("fe80::", 64),
        ];
        let said = hint(NETWORK, Some(&routers), Some(&routes)).expect("a hint");
        assert_eq!(
            said,
            Hint::NoRoute {
                prefix: omr,
                router: String::from("Router One")
            }
        );
        assert_eq!(said.name(), "no-route");
        // With the routes of a host without any route, too.
        assert!(hint(NETWORK, Some(&routers), Some(&[])).is_some());
    }

    #[test]
    fn a_route_to_the_prefix_is_no_reason() {
        let omr = prefix("fd12:3456:789a:1::", 64);
        let routers = [router("Router One", Some(NETWORK), Some(omr))];
        for covering in [
            route("fd12:3456:789a:1::", 64),
            route("fd12:3456::", 32),
            route("fc00::", 7),
        ] {
            assert_eq!(
                hint(NETWORK, Some(&routers), Some(&[route("::", 0), covering])),
                None
            );
        }
        assert_eq!(
            hint(NETWORK, Some(&routers), Some(&parse_ipv6_routes(TABLE))),
            None
        );
        // A second border router of the network whose prefix is reached is reason enough.
        let two = [
            router("far", Some(NETWORK), Some(prefix("fd77::", 64))),
            router("near", Some(NETWORK), Some(omr)),
        ];
        assert_eq!(
            hint(
                NETWORK,
                Some(&two),
                Some(&[route("fd12:3456:789a:1::", 64)])
            ),
            None
        );
    }

    #[test]
    fn nothing_is_said_about_routes_that_was_not_found_out() {
        let omr = prefix("fd12:3456:789a:1::", 64);
        // The border router does not name its prefix.
        let silent = [router("Router One", Some(NETWORK), None)];
        assert_eq!(hint(NETWORK, Some(&silent), Some(&[route("::", 0)])), None);
        // One of two does not: it may be the way that works.
        let mixed = [
            router("a", Some(NETWORK), Some(omr)),
            router("b", Some(NETWORK), None),
        ];
        assert_eq!(hint(NETWORK, Some(&mixed), Some(&[route("::", 0)])), None);
        // The routes of this host cannot be read.
        let clear = [router("Router One", Some(NETWORK), Some(omr))];
        assert_eq!(hint(NETWORK, Some(&clear), None), None);
    }
}
