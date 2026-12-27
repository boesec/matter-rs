//! Border routers as they announce themselves on the local network.
//!
//! A Thread border router announces the service `_meshcop._udp` by DNS-SD over multicast
//! DNS (Thread Specification, "Border Agent discovery"; the keys of its TXT record are
//! listed in `OpenThread`'s border router,
//! <https://github.com/openthread/ot-br-posix/blob/main/src/border_agent/border_agent.cpp>):
//! `nn` is the network name, `xp` the extended PAN id, `vn` and `mn` the vendor and the
//! model, `tv` the Thread version, `sb` a bitmap of its state, and `omr` the prefix
//! through which the devices of its network are reached from the local network, where the
//! border router says it.
//!
//! This module has no socket. [`question`] is the packet that asks for the border routers,
//! and a [`Browse`] takes the packets that came back ([`Browse::read`]), says what is still
//! to be asked for ([`Browse::follow_up`]) and what was found ([`Browse::routers`]).
//!
//! Everything read here comes from whoever is on the local network. A packet that is no DNS
//! message, a name that loops, a record that is cut short: each is passed over, nothing
//! panics, and a fuzz target feeds [`fuzz_packets`] arbitrary bytes. What is kept is
//! bounded ([`MAX_ROUTERS`], [`MAX_ADDRESSES`]). A field of a TXT record that has not the
//! form it should have stays unknown. The texts (instance, vendor, model, network name) are
//! whatever the sender chose and are to be shown as such, with control characters escaped.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The most border routers one browse keeps.
pub const MAX_ROUTERS: usize = 64;

/// The most addresses kept for one border router.
pub const MAX_ADDRESSES: usize = 8;

/// The port multicast DNS is spoken on.
pub const MDNS_PORT: u16 = 5353;

/// The IPv4 group of multicast DNS.
pub const MDNS_GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// The IPv6 group of multicast DNS.
pub const MDNS_GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);

/// The labels of the service border routers announce.
const SERVICE: [&[u8]; 3] = [b"_meshcop", b"_udp", b"local"];

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;
/// The bit of a question's class that asks for an answer to the asker alone.
const UNICAST_RESPONSE: u16 = 0x8000;

/// The most questions one packet asks.
const MAX_QUESTIONS: usize = 12;

/// The prefix through which the devices of a Thread network are reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefix {
    /// The address with every bit behind the prefix zero.
    pub address: Ipv6Addr,
    /// How many bits the prefix has.
    pub length: u8,
}

impl Prefix {
    /// The prefix of `length` bits of `address`; `None` for more than 128 bits.
    #[must_use]
    pub fn new(address: Ipv6Addr, length: u8) -> Option<Self> {
        if length > 128 {
            return None;
        }
        let mask = u128::MAX.checked_shl(128 - u32::from(length)).unwrap_or(0);
        Some(Self {
            address: Ipv6Addr::from(u128::from(address) & mask),
            length,
        })
    }

    /// Whether every address of `other` is one of this prefix.
    #[must_use]
    pub fn covers(&self, other: &Prefix) -> bool {
        self.length <= other.length
            && Prefix::new(other.address, self.length)
                .is_some_and(|cut| cut.address == self.address)
    }
}

impl core::fmt::Display for Prefix {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}/{}", self.address, self.length)
    }
}

/// A border router that announced itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BorderRouter {
    /// The name of its service instance. Chosen by the border router.
    pub instance: String,
    /// Its host name, without the `.local` at its end.
    pub host: Option<String>,
    /// The addresses of that host, as far as they were said.
    pub addresses: Vec<IpAddr>,
    /// The name of its Thread network.
    pub network_name: Option<String>,
    /// The extended PAN id of its Thread network.
    pub extended_pan_id: Option<[u8; 8]>,
    /// Its vendor.
    pub vendor: Option<String>,
    /// Its model.
    pub model: Option<String>,
    /// The version of Thread it speaks.
    pub thread_version: Option<String>,
    /// Whether its Thread interface is active, where its state says so.
    pub thread_active: Option<bool>,
    /// The prefix its network is reached through from the local network, where it says so.
    pub omr_prefix: Option<Prefix>,
}

/// A domain name as its labels, as they were sent.
type Name = Vec<Vec<u8>>;

/// The key names are compared by: the labels in lower case.
fn key(name: &[Vec<u8>]) -> Vec<Vec<u8>> {
    name.iter()
        .map(|label| label.to_ascii_lowercase())
        .collect()
}

fn text(label: &[u8]) -> Option<String> {
    core::str::from_utf8(label).ok().map(String::from)
}

/// Reads a DNS message front to back.
struct Reader<'p> {
    packet: &'p [u8],
    at: usize,
}

impl<'p> Reader<'p> {
    fn take(&mut self, length: usize) -> Option<&'p [u8]> {
        let end = self.at.checked_add(length)?;
        let octets = self.packet.get(self.at..end)?;
        self.at = end;
        Some(octets)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2)
            .map(|octets| u16::from_be_bytes([octets[0], octets[1]]))
    }

    /// The name that begins here; the reader stands behind it afterwards.
    fn name(&mut self) -> Option<Name> {
        let (name, end) = name_at(self.packet, self.at)?;
        self.at = end;
        Some(name)
    }
}

/// The name that begins at `start` and where it ends there. A name is followed through its
/// compression pointers, each of which must point backwards, so it cannot loop.
fn name_at(packet: &[u8], start: usize) -> Option<(Name, usize)> {
    let mut name = Name::new();
    let mut at = start;
    let mut end = None;
    let mut length = 0usize;
    loop {
        let octet = *packet.get(at)?;
        match octet {
            0 => return Some((name, end.unwrap_or(at + 1))),
            1..=63 => {
                let label = packet.get(at + 1..at + 1 + usize::from(octet))?;
                length += label.len() + 1;
                if length > 255 {
                    return None;
                }
                name.push(label.to_vec());
                at += 1 + usize::from(octet);
            }
            0xc0..=0xff => {
                let low = *packet.get(at + 1)?;
                let target = usize::from(octet & 0x3f) << 8 | usize::from(low);
                if target >= at {
                    return None;
                }
                end.get_or_insert(at + 2);
                at = target;
            }
            _ => return None,
        }
    }
}

/// One service instance, as far as its records were seen.
#[derive(Debug, Default)]
struct Instance {
    name: Name,
    target: Option<Name>,
    txt: Option<Vec<(Vec<u8>, Vec<u8>)>>,
}

/// What a search for border routers has heard so far.
#[derive(Debug, Default)]
pub struct Browse {
    instances: BTreeMap<Vec<Vec<u8>>, Instance>,
    hosts: BTreeMap<Vec<Vec<u8>>, Vec<IpAddr>>,
}

/// The packet that asks every border router on a link to name itself.
#[must_use]
pub fn question() -> Vec<u8> {
    let service: Name = SERVICE.iter().map(|label| label.to_vec()).collect();
    questions(&[(service, TYPE_PTR)])
}

/// A query with these questions.
fn questions(asked: &[(Name, u16)]) -> Vec<u8> {
    let mut packet = Vec::new();
    // Id 0, a standard query, the number of questions, no records.
    packet.extend([0, 0, 0, 0]);
    packet.extend(u16::try_from(asked.len()).unwrap_or(0).to_be_bytes());
    packet.extend([0; 6]);
    for (name, kind) in asked {
        for label in name {
            packet.push(u8::try_from(label.len()).unwrap_or(0));
            packet.extend(label);
        }
        packet.push(0);
        packet.extend(kind.to_be_bytes());
        packet.extend((CLASS_IN | UNICAST_RESPONSE).to_be_bytes());
    }
    packet
}

impl Browse {
    /// A browse that has heard nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes a packet that arrived. Whatever of it is no answer about a border router is
    /// passed over; `true` when it said something about one.
    pub fn read(&mut self, packet: &[u8]) -> bool {
        self.read_message(packet).unwrap_or(false)
    }

    fn read_message(&mut self, packet: &[u8]) -> Option<bool> {
        let mut reader = Reader { packet, at: 0 };
        let _id = reader.u16()?;
        let flags = reader.u16()?;
        // Only responses say anything.
        if flags & 0x8000 == 0 {
            return Some(false);
        }
        let questions = reader.u16()?;
        let records =
            u32::from(reader.u16()?) + u32::from(reader.u16()?) + u32::from(reader.u16()?);
        for _ in 0..questions {
            reader.name()?;
            reader.take(4)?;
        }
        let service = key(&SERVICE.iter().map(|label| label.to_vec()).collect::<Name>());
        let mut useful = false;
        for _ in 0..records {
            // A record that is cut ends the packet; what was read before it counts.
            let Some(owner) = reader.name() else { break };
            let (Some(kind), Some(_class), Some(ttl), Some(length)) = (
                reader.u16(),
                reader.u16(),
                reader.take(4).map(|ttl| ttl != [0; 4]),
                reader.u16(),
            ) else {
                break;
            };
            let start = reader.at;
            let Some(data) = reader.take(usize::from(length)) else {
                break;
            };
            // A record with a time to live of 0 takes back what it names.
            if !ttl {
                continue;
            }
            let owner_key = key(&owner);
            match kind {
                TYPE_PTR if owner_key == service => {
                    if let Some((instance, _)) = name_at(packet, start) {
                        useful |= self.instance(instance).is_some();
                    }
                }
                TYPE_SRV if is_instance(&owner_key, &service) => {
                    // Priority, weight and port come before the target.
                    if data.len() > 6
                        && let Some((target, _)) = name_at(packet, start + 6)
                        && let Some(instance) = self.instance(owner)
                    {
                        instance.target = Some(target);
                        useful = true;
                    }
                }
                TYPE_TXT if is_instance(&owner_key, &service) => {
                    let entries = txt_entries(data);
                    if let Some(instance) = self.instance(owner) {
                        instance.txt = Some(entries);
                        useful = true;
                    }
                }
                TYPE_AAAA | TYPE_A => {
                    let address = match (kind, data.len()) {
                        (TYPE_AAAA, 16) => <[u8; 16]>::try_from(data).ok().map(IpAddr::from),
                        (TYPE_A, 4) => <[u8; 4]>::try_from(data).ok().map(IpAddr::from),
                        _ => None,
                    };
                    if let Some(address) = address
                        && (self.hosts.len() < 4 * MAX_ROUTERS
                            || self.hosts.contains_key(&owner_key))
                    {
                        let addresses = self.hosts.entry(owner_key).or_default();
                        if !addresses.contains(&address) && addresses.len() < MAX_ADDRESSES {
                            addresses.push(address);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(useful)
    }

    /// The instance of this name, new when it was not heard of; `None` when there is no
    /// room for another one.
    fn instance(&mut self, name: Name) -> Option<&mut Instance> {
        let instance_key = key(&name);
        if !is_instance(
            &instance_key,
            &key(&SERVICE.iter().map(|l| l.to_vec()).collect::<Name>()),
        ) || (self.instances.len() >= MAX_ROUTERS && !self.instances.contains_key(&instance_key))
        {
            return None;
        }
        let instance = self.instances.entry(instance_key).or_default();
        if instance.name.is_empty() {
            instance.name = name;
        }
        Some(instance)
    }

    /// The packet that asks for what is still missing of the border routers that were
    /// heard of: their records, and the addresses of their hosts. `None` when nothing is.
    #[must_use]
    pub fn follow_up(&self) -> Option<Vec<u8>> {
        let mut asked = Vec::new();
        for instance in self.instances.values() {
            if instance.target.is_none() {
                asked.push((instance.name.clone(), TYPE_SRV));
            }
            if instance.txt.is_none() {
                asked.push((instance.name.clone(), TYPE_TXT));
            }
            if let Some(target) = &instance.target
                && !self.hosts.contains_key(&key(target))
            {
                asked.push((target.clone(), TYPE_AAAA));
            }
        }
        asked.truncate(MAX_QUESTIONS);
        (!asked.is_empty()).then(|| questions(&asked))
    }

    /// The border routers that were found, by the name of their instance.
    #[must_use]
    pub fn routers(&self) -> Vec<BorderRouter> {
        let mut routers: Vec<BorderRouter> = self
            .instances
            .values()
            .map(|instance| {
                let mut router = BorderRouter {
                    instance: instance
                        .name
                        .first()
                        .map(|label| String::from_utf8_lossy(label).into_owned())
                        .unwrap_or_default(),
                    ..BorderRouter::default()
                };
                if let Some(target) = &instance.target {
                    router.host = target.first().and_then(|label| text(label));
                    router.addresses = self.hosts.get(&key(target)).cloned().unwrap_or_default();
                }
                for (name, value) in instance.txt.iter().flatten() {
                    match name.as_slice() {
                        b"nn" => router.network_name = text(value),
                        b"vn" => router.vendor = text(value),
                        b"mn" => router.model = text(value),
                        b"tv" => router.thread_version = text(value),
                        b"xp" => router.extended_pan_id = value.as_slice().try_into().ok(),
                        b"sb" => {
                            // Bits 3 and 4 are the state of the Thread interface; 2 is active.
                            router.thread_active = <[u8; 4]>::try_from(value.as_slice())
                                .ok()
                                .map(|bitmap| u32::from_be_bytes(bitmap) >> 3 & 0b11 == 2);
                        }
                        b"omr" => router.omr_prefix = omr_prefix(value),
                        _ => {}
                    }
                }
                router
            })
            .collect();
        routers.sort_by(|a, b| a.instance.cmp(&b.instance));
        routers
    }
}

/// Whether the name is that of an instance of the service: one label before it.
fn is_instance(name: &[Vec<u8>], service: &[Vec<u8>]) -> bool {
    name.len() == service.len() + 1 && name[1..] == *service
}

/// The entries of a TXT record: `key=value`, the key in lower case; of two entries with one
/// key the first counts (RFC 6763, section 6.4).
fn txt_entries(data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut rest = data;
    while let Some((&length, after)) = rest.split_first() {
        let Some((entry, after)) = after.split_at_checked(usize::from(length)) else {
            break;
        };
        rest = after;
        let Some(equals) = entry.iter().position(|octet| *octet == b'=') else {
            continue;
        };
        let name = entry[..equals].to_ascii_lowercase();
        if !name.is_empty() && !entries.iter().any(|(known, _)| *known == name) {
            entries.push((name, entry[equals + 1..].to_vec()));
        }
    }
    entries
}

/// The prefix of an `omr` entry: its length in bits, then as many octets as hold it.
fn omr_prefix(value: &[u8]) -> Option<Prefix> {
    let (&length, octets) = value.split_first()?;
    if length == 0 || length > 128 || octets.len() != usize::from(length).div_ceil(8) {
        return None;
    }
    let mut address = [0u8; 16];
    address[..octets.len()].copy_from_slice(octets);
    Prefix::new(Ipv6Addr::from(address), length)
}

/// What a fuzz target does with arbitrary bytes: reads them as one packet and, cut at
/// every 0xff 0x00 pair, as several. Nothing panics, and what is kept stays bounded.
#[doc(hidden)]
pub fn fuzz_packets(data: &[u8]) {
    let mut browse = Browse::new();
    browse.read(data);
    for packet in data.split(|octet| *octet == 0xff) {
        browse.read(packet);
    }
    let routers = browse.routers();
    assert!(routers.len() <= MAX_ROUTERS);
    assert!(
        routers
            .iter()
            .all(|router| router.addresses.len() <= MAX_ADDRESSES)
    );
    if let Some(packet) = browse.follow_up() {
        // A question is no answer.
        assert!(!Browse::new().read(&packet));
    }
}

/// Builds answers as a border router sends them, for the tests of this crate and of the
/// service.
#[doc(hidden)]
pub mod testing {
    use alloc::vec::Vec;
    use core::net::IpAddr;

    use super::{CLASS_IN, SERVICE, TYPE_A, TYPE_AAAA, TYPE_PTR, TYPE_SRV, TYPE_TXT};

    fn name(packet: &mut Vec<u8>, labels: &[&[u8]]) {
        for label in labels {
            packet.push(u8::try_from(label.len()).expect("a label"));
            packet.extend(*label);
        }
        packet.push(0);
    }

    fn record(packet: &mut Vec<u8>, owner: &[&[u8]], kind: u16, ttl: u32, data: &[u8]) {
        name(packet, owner);
        packet.extend(kind.to_be_bytes());
        packet.extend(CLASS_IN.to_be_bytes());
        packet.extend(ttl.to_be_bytes());
        packet.extend(u16::try_from(data.len()).expect("a record").to_be_bytes());
        packet.extend(data);
    }

    /// A border router to announce.
    #[derive(Debug, Clone)]
    pub struct Announcement<'a> {
        /// The instance name.
        pub instance: &'a str,
        /// The host name, without `.local`.
        pub host: &'a str,
        /// The entries of the TXT record.
        pub txt: Vec<(&'a str, Vec<u8>)>,
        /// The addresses of the host.
        pub addresses: Vec<IpAddr>,
        /// The time to live of every record; 0 takes the border router back.
        pub ttl: u32,
    }

    impl Announcement<'_> {
        /// The response with every record of the border router.
        #[must_use]
        pub fn packet(&self) -> Vec<u8> {
            self.packet_of(true, true, true)
        }

        /// The response with the pointer and the chosen further records.
        #[must_use]
        pub fn packet_of(&self, srv: bool, txt: bool, addresses: bool) -> Vec<u8> {
            let instance: [&[u8]; 4] =
                [self.instance.as_bytes(), SERVICE[0], SERVICE[1], SERVICE[2]];
            let host: [&[u8]; 2] = [self.host.as_bytes(), b"local"];
            let mut records = Vec::new();
            let mut count = 1u16;
            let mut pointer = Vec::new();
            name(&mut pointer, &instance);
            record(&mut records, &SERVICE, TYPE_PTR, self.ttl, &pointer);
            if srv {
                let mut data = alloc::vec![0, 0, 0, 0, 0xc0, 0x11];
                name(&mut data, &host);
                record(&mut records, &instance, TYPE_SRV, self.ttl, &data);
                count += 1;
            }
            if txt {
                let mut data = Vec::new();
                for (key, value) in &self.txt {
                    data.push(u8::try_from(key.len() + 1 + value.len()).expect("an entry"));
                    data.extend(key.as_bytes());
                    data.push(b'=');
                    data.extend(value);
                }
                record(&mut records, &instance, TYPE_TXT, self.ttl, &data);
                count += 1;
            }
            if addresses {
                for address in &self.addresses {
                    match address {
                        IpAddr::V4(address) => {
                            record(&mut records, &host, TYPE_A, self.ttl, &address.octets());
                        }
                        IpAddr::V6(address) => {
                            record(&mut records, &host, TYPE_AAAA, self.ttl, &address.octets());
                        }
                    }
                    count += 1;
                }
            }
            // A response, authoritative; no questions, `count` answers.
            let mut packet = alloc::vec![0, 0, 0x84, 0, 0, 0];
            packet.extend(count.to_be_bytes());
            packet.extend([0; 4]);
            packet.extend(records);
            packet
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use proptest::prelude::*;

    use super::testing::Announcement;
    use super::{Browse, MAX_ROUTERS, Prefix, fuzz_packets, question};

    fn announcement() -> Announcement<'static> {
        Announcement {
            instance: "Border Router #1A2B",
            host: "border-router",
            txt: vec![
                ("rv", b"1".to_vec()),
                ("nn", b"home".to_vec()),
                ("xp", vec![0xd0, 0, 0, 0, 0, 0, 0, 1]),
                ("vn", b"Example Vendor".to_vec()),
                ("mn", b"Router One".to_vec()),
                ("tv", b"1.3.0".to_vec()),
                // Connection mode 1, Thread interface active.
                ("sb", vec![0, 0, 0, 0b1_0001]),
                ("omr", vec![64, 0xfd, 0x12, 0x34, 0x56, 0x78, 0x9a, 0, 1]),
            ],
            addresses: vec![
                IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x99)),
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)),
            ],
            ttl: 120,
        }
    }

    #[test]
    fn a_border_router_is_read_from_its_answer() {
        let mut browse = Browse::new();
        assert!(browse.read(&announcement().packet()));
        let routers = browse.routers();
        assert_eq!(routers.len(), 1);
        let router = &routers[0];
        assert_eq!(router.instance, "Border Router #1A2B");
        assert_eq!(router.host.as_deref(), Some("border-router"));
        assert_eq!(router.addresses, announcement().addresses);
        assert_eq!(router.network_name.as_deref(), Some("home"));
        assert_eq!(router.extended_pan_id, Some([0xd0, 0, 0, 0, 0, 0, 0, 1]));
        assert_eq!(router.vendor.as_deref(), Some("Example Vendor"));
        assert_eq!(router.model.as_deref(), Some("Router One"));
        assert_eq!(router.thread_version.as_deref(), Some("1.3.0"));
        assert_eq!(router.thread_active, Some(true));
        assert_eq!(
            router
                .omr_prefix
                .map(|prefix| prefix.to_string())
                .as_deref(),
            Some("fd12:3456:789a:1::/64")
        );
        assert_eq!(browse.follow_up(), None);
    }

    #[test]
    fn what_an_answer_leaves_out_is_asked_for_and_added() {
        let mut browse = Browse::new();
        assert!(browse.read(&announcement().packet_of(false, false, false)));
        let router = browse.routers().remove(0);
        assert_eq!(router.instance, "Border Router #1A2B");
        assert_eq!(
            (router.host, router.network_name, router.extended_pan_id),
            (None, None, None)
        );
        // The records of the instance are asked for, then the address of its host.
        let asked = browse.follow_up().expect("questions");
        assert_eq!(asked[5], 2, "two questions");
        assert!(!Browse::new().read(&asked));
        browse.read(&announcement().packet_of(true, true, false));
        assert_eq!(browse.follow_up().expect("a question")[5], 1);
        browse.read(&announcement().packet());
        assert_eq!(browse.follow_up(), None);
        assert_eq!(browse.routers()[0].addresses.len(), 2);
        // The question for the service is one question and no answer.
        assert_eq!(question()[5], 1);
        assert!(!Browse::new().read(&question()));
    }

    #[test]
    fn fields_that_have_not_their_form_stay_unknown() {
        let mut announcement = announcement();
        announcement.txt = vec![
            ("NN", vec![0xff, 0xfe]),
            ("xp", vec![1, 2, 3]),
            ("sb", vec![1]),
            ("omr", vec![64, 0xfd]),
            ("vn", b"first".to_vec()),
            ("vn", b"second".to_vec()),
        ];
        let mut browse = Browse::new();
        browse.read(&announcement.packet());
        let router = browse.routers().remove(0);
        assert_eq!(router.network_name, None);
        assert_eq!(router.extended_pan_id, None);
        assert_eq!(router.thread_active, None);
        assert_eq!(router.omr_prefix, None);
        assert_eq!(router.vendor.as_deref(), Some("first"));
        // An interface that is not active is said to be so.
        announcement.txt = vec![("sb", vec![0, 0, 0, 0b0_1001])];
        let mut browse = Browse::new();
        browse.read(&announcement.packet());
        assert_eq!(browse.routers()[0].thread_active, Some(false));
    }

    #[test]
    fn other_services_goodbyes_and_broken_packets_are_passed_over() {
        let mut browse = Browse::new();
        let mut goodbye = announcement();
        goodbye.ttl = 0;
        assert!(!browse.read(&goodbye.packet()));
        // Another service in the same form.
        let mut other = announcement().packet();
        while let Some(at) = other.windows(8).position(|window| window == b"_meshcop") {
            other[at..at + 8].copy_from_slice(b"_matterc");
        }
        assert!(!browse.read(&other));
        // A name that points at itself, and one that points forward.
        let mut looping = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0xc0, 12];
        looping.extend([0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 40]);
        assert!(!browse.read(&looping));
        assert!(browse.routers().is_empty());
        // Every cut of a good answer is passed over or read as far as it goes.
        let packet = announcement().packet();
        for end in 0..packet.len() {
            Browse::new().read(&packet[..end]);
        }
    }

    #[test]
    fn a_crowd_of_border_routers_is_bounded() {
        let mut browse = Browse::new();
        for index in 0..(MAX_ROUTERS + 20) {
            let mut announcement = announcement();
            let instance = alloc::format!("router-{index}");
            announcement.instance = &instance;
            announcement.addresses = (0..20u16)
                .map(|n| IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 1, n)))
                .collect();
            browse.read(&announcement.packet());
        }
        let routers = browse.routers();
        assert_eq!(routers.len(), MAX_ROUTERS);
        assert!(
            routers
                .iter()
                .all(|router| router.addresses.len() <= super::MAX_ADDRESSES)
        );
    }

    #[test]
    fn a_prefix_covers_what_lies_in_it() {
        let prefix = |text: &str, length| {
            Prefix::new(text.parse().expect("an address"), length).expect("a prefix")
        };
        let omr = prefix("fd12:3456:789a:1::", 64);
        assert!(prefix("fd12:3456:789a:1::", 64).covers(&omr));
        assert!(prefix("fd12:3456::", 32).covers(&omr));
        assert!(prefix("fc00::", 7).covers(&omr));
        assert!(prefix("::", 0).covers(&omr));
        assert!(!prefix("fd12:3456:789a:2::", 64).covers(&omr));
        assert!(!prefix("fd12:3456:789a:1::5", 128).covers(&omr));
        // The bits behind the prefix do not count.
        assert_eq!(prefix("fd12:3456:789a:1::77", 64), omr);
        assert_eq!(Prefix::new(Ipv6Addr::UNSPECIFIED, 129), None);
    }

    proptest! {
        #[test]
        fn any_bytes_are_passed_over_or_read(data in proptest::collection::vec(any::<u8>(), 0..400)) {
            fuzz_packets(&data);
        }

        #[test]
        fn a_damaged_answer_never_panics(position in 0usize..300, octet in any::<u8>()) {
            let mut packet = announcement().packet();
            let position = position % packet.len();
            packet[position] = octet;
            fuzz_packets(&packet);
        }
    }
}
