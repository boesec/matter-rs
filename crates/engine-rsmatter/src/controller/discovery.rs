//! What the controller learns from DNS-SD: the commissionable devices on the network, and
//! the nodes of its fabric that announce themselves.
//!
//! The node has one mDNS responder, rs-matter's, and the controller shares it. rs-matter's
//! browse sends the query and reports the instance ids that answered, but not what the
//! answers said: the discriminator, the vendor and product ids and the commissioning mode
//! are in the TXT record. The controller therefore looks at every packet the responder
//! receives ([`Tee`]) and reads the answers with rs-matter's own parser. The same view shows
//! the operational records nodes announce without being asked, which is how a node that
//! restarted is noticed.
//!
//! Limits that follow from reading single packets: a service whose records are spread over
//! several packets is not seen (rs-matter's own resolve has the same limit), and of several
//! services in one packet only the first is. A packet with a record whose TTL is 0 is a
//! goodbye for the service it names.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use domain::base::Message;
use embassy_time::{Instant, Timer};
use matter_rs_engine::{
    Commissionable, CommissionableFilter, DeviceTypeId, Discriminator, NodeId, ProductId, VendorId,
    Window,
};
use rs_matter::Matter;
use rs_matter::crypto::Crypto;
use rs_matter::error::Error as RsError;
use rs_matter::transport::network::mdns::builtin::parse_into_answer;
use rs_matter::transport::network::mdns::{CommissionableFilter as BrowseFilter, MdnsBrowseQuery};
use rs_matter::transport::network::{Address, NetworkReceive};
use rs_matter::utils::futures::{Either, select};

use super::interact::Link;
use super::state::Controller;

/// How long a commissioning looks for the device its pairing code names.
pub(crate) const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The browse window of one look for a device that is to be commissioned.
const DISCOVERY_WINDOW: Duration = Duration::from_secs(1);

/// Announcements of one node closer together than this are one announcement: a node
/// announces itself twice, a second apart, when it starts.
const ANNOUNCEMENT_GAP: Duration = Duration::from_secs(3);

/// The service labels of a commissionable and of an operational node.
const COMMISSIONABLE: [&str; 2] = ["_matterc", "_udp"];
const OPERATIONAL: [&str; 2] = ["_matter", "_tcp"];

/// Whether the packet says goodbye: a record with a TTL of 0 withdraws what it names.
fn is_goodbye(packet: &[u8]) -> bool {
    let Ok(message) = Message::from_octets(packet) else {
        return false;
    };
    [message.answer(), message.additional()]
        .into_iter()
        .flatten()
        .flat_map(IntoIterator::into_iter)
        .flatten()
        .any(|record| record.ttl().as_secs() == 0)
}

/// The compressed fabric id and the node id an operational instance name is made of.
fn operational_instance(instance: &str) -> Option<(u64, u64)> {
    let (fabric, node) = instance.split_once('-')?;
    if fabric.len() != 16 || node.len() != 16 {
        return None;
    }
    Some((
        u64::from_str_radix(fabric, 16).ok()?,
        u64::from_str_radix(node, 16).ok()?,
    ))
}

/// The commissioning window a `CM` value stands for; `None` for a device that is not in
/// commissioning mode.
fn window(commissioning_mode: Option<&str>) -> Option<Window> {
    match commissioning_mode? {
        "1" => Some(Window::Basic),
        "2" => Some(Window::Enhanced),
        _ => None,
    }
}

/// The vendor and product ids of a `VP` value, `<vendor>` or `<vendor>+<product>` in decimal.
fn vendor_product(value: &str) -> (Option<VendorId>, Option<ProductId>) {
    let (vendor, product) = match value.split_once('+') {
        Some((vendor, product)) => (vendor, Some(product)),
        None => (value, None),
    };
    (
        vendor.parse().ok().map(VendorId::new),
        product
            .and_then(|product| product.parse().ok())
            .map(ProductId::new),
    )
}

/// The devices one discovery has seen so far.
struct Collector {
    filter: CommissionableFilter,
    found: RefCell<BTreeMap<String, Commissionable>>,
    /// The waker of the discovery that waits for a device it can use.
    waiting: RefCell<Option<Waker>>,
}

impl Collector {
    fn add(&self, device: &Commissionable) {
        if !self.filter.fits(device) {
            return;
        }
        let mut found = self.found.borrow_mut();
        match found.get_mut(&device.instance_name) {
            // A further answer of the same device may bring further addresses.
            Some(known) => {
                let mut addresses = std::mem::take(&mut known.addresses);
                for address in &device.addresses {
                    if !addresses.contains(address) {
                        addresses.push(*address);
                    }
                }
                *known = Commissionable {
                    addresses,
                    ..device.clone()
                };
            }
            None => {
                found.insert(device.instance_name.clone(), device.clone());
            }
        }
        drop(found);
        if let Some(waker) = self.waiting.borrow_mut().take() {
            waker.wake();
        }
    }

    fn remove(&self, instance: &str) {
        self.found.borrow_mut().remove(instance);
    }

    fn devices(&self) -> Vec<Commissionable> {
        self.found.borrow().values().cloned().collect()
    }

    /// The devices that can be connected to.
    fn usable(&self) -> Vec<Commissionable> {
        self.devices()
            .into_iter()
            .filter(|device| !device.addresses.is_empty())
            .collect()
    }

    /// Resolves when a device that can be connected to was seen.
    fn wait_usable(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(move |cx| {
            if self.usable().is_empty() {
                *self.waiting.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
    }
}

/// A discovery in progress: its collector sees answers until this is dropped.
struct Collecting<'a> {
    discovery: &'a Discovery,
    collector: Rc<Collector>,
}

impl Drop for Collecting<'_> {
    fn drop(&mut self) {
        self.discovery
            .collectors
            .borrow_mut()
            .retain(|collector| !Rc::ptr_eq(collector, &self.collector));
    }
}

/// The controller's view of DNS-SD.
pub(crate) struct Discovery {
    /// The interface the responder listens on, as the scope of link-local addresses.
    ipv6_scope: Option<u32>,
    collectors: RefCell<Vec<Rc<Collector>>>,
    /// The nodes the controller is looking for right now, with how many are looking.
    looking: RefCell<BTreeMap<u64, usize>>,
    /// When each node was last reported as announced.
    announced: RefCell<BTreeMap<u64, Instant>>,
}

impl Discovery {
    pub(crate) fn new(ipv6_scope: Option<u32>) -> Self {
        Self {
            ipv6_scope,
            collectors: RefCell::new(Vec::new()),
            looking: RefCell::new(BTreeMap::new()),
            announced: RefCell::new(BTreeMap::new()),
        }
    }

    pub(crate) fn start_looking_for(&self, node: NodeId) {
        *self.looking.borrow_mut().entry(node.raw()).or_insert(0) += 1;
    }

    pub(crate) fn stop_looking_for(&self, node: NodeId) {
        let mut looking = self.looking.borrow_mut();
        if let Some(count) = looking.get_mut(&node.raw()) {
            *count -= 1;
            if *count == 0 {
                looking.remove(&node.raw());
            }
        }
    }

    fn collect(&self, filter: CommissionableFilter) -> Collecting<'_> {
        let collector = Rc::new(Collector {
            filter,
            found: RefCell::new(BTreeMap::new()),
            waiting: RefCell::new(None),
        });
        self.collectors.borrow_mut().push(Rc::clone(&collector));
        Collecting {
            discovery: self,
            collector,
        }
    }

    /// Takes in a packet the mDNS responder received. Commissionable devices go to the
    /// discoveries in progress, except the node itself, whose instance id `own` gives: a
    /// node with an open window hears its own announcement. Returns the node of `fabric`
    /// (compressed fabric id and the controller's own node id) that announced itself with
    /// the packet, if one did.
    pub(crate) fn observe(
        &self,
        packet: &[u8],
        fabric: Option<(u64, u64)>,
        own: impl FnOnce() -> Option<u64>,
    ) -> Option<NodeId> {
        let answer = parse_into_answer(packet, self.ipv6_scope).ok()??;
        let name = answer.instance_name.to_string();
        let mut labels = name.trim_end_matches('.').split('.');
        let instance = labels.next()?;
        let service = [labels.next()?, labels.next()?];
        let goodbye = is_goodbye(packet);

        if service
            .iter()
            .zip(OPERATIONAL)
            .all(|(label, wanted)| label.eq_ignore_ascii_case(wanted))
        {
            let (compressed_fabric_id, node) = operational_instance(instance)?;
            let (own_fabric, own_node) = fabric?;
            if goodbye || compressed_fabric_id != own_fabric || node == own_node {
                return None;
            }
            // An answer to the controller's own question is no announcement.
            if self.looking.borrow().contains_key(&node) {
                return None;
            }
            let now = Instant::now();
            let mut announced = self.announced.borrow_mut();
            let gap = embassy_time::Duration::from_millis(
                u64::try_from(ANNOUNCEMENT_GAP.as_millis()).unwrap_or(0),
            );
            if announced
                .get(&node)
                .is_some_and(|last| now.saturating_duration_since(*last) < gap)
            {
                return None;
            }
            announced.insert(node, now);
            return Some(NodeId::new(node));
        }

        if !service
            .iter()
            .zip(COMMISSIONABLE)
            .all(|(label, wanted)| label.eq_ignore_ascii_case(wanted))
        {
            return None;
        }
        let collectors = self.collectors.borrow();
        if collectors.is_empty() {
            return None;
        }
        if let Some(own) = own()
            && u64::from_str_radix(instance, 16) == Ok(own)
        {
            return None;
        }
        let mut discriminator = None;
        let mut vendor_id = None;
        let mut product_id = None;
        let mut device_type = None;
        let mut device_name = None;
        let mut commissioning_mode = None;
        for (key, value) in answer.txt {
            match key.to_ascii_uppercase().as_str() {
                "D" => discriminator = value.parse::<u16>().ok(),
                "VP" => (vendor_id, product_id) = vendor_product(value),
                "DT" => device_type = value.parse().ok().map(DeviceTypeId::new),
                "DN" => device_name = Some(value.to_owned()),
                "CM" => commissioning_mode = Some(value),
                _ => {}
            }
        }
        let open = window(commissioning_mode);
        let (Some(discriminator), Some(open), false) = (discriminator, open, goodbye) else {
            // Withdrawn, not in commissioning mode, or nothing to tell devices apart by.
            for collector in collectors.iter() {
                collector.remove(instance);
            }
            return None;
        };
        let scope = self.ipv6_scope.unwrap_or(0);
        let addresses = match answer.port {
            Some(port) => answer
                .addrs
                .map(|ip| match ip {
                    IpAddr::V6(v6) if v6.is_unicast_link_local() => {
                        SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope))
                    }
                    other => SocketAddr::new(other, port),
                })
                .collect(),
            None => Vec::new(),
        };
        let device = Commissionable {
            instance_name: instance.to_owned(),
            addresses,
            discriminator,
            vendor_id,
            product_id,
            device_type,
            device_name,
            window: open,
        };
        for collector in collectors.iter() {
            collector.add(&device);
        }
        None
    }
}

fn browse_query(filter: &CommissionableFilter) -> MdnsBrowseQuery {
    let (discriminator, short_discriminator) = match filter.discriminator {
        Some(Discriminator::Long(long)) => (Some(long), None),
        Some(Discriminator::Short(short)) => (None, Some(short)),
        None => (None, None),
    };
    MdnsBrowseQuery::Commissionable(BrowseFilter {
        discriminator,
        short_discriminator,
        vendor_id: filter.vendor_id.map(VendorId::raw),
        // Applied to what is found: a device may announce an anonymous product id.
        product_id: None,
        device_type: None,
        commissioning_mode_only: false,
    })
}

fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

impl<C: Crypto> Link<'_, C> {
    /// Asks the network for commissionable devices and returns those that fit `filter` and
    /// answered within `window`.
    pub(crate) async fn discover(
        self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> Vec<Commissionable> {
        let collecting = self.controller.discovery.collect(filter);
        let query = browse_query(&filter);
        let browse = self
            .matter
            .transport()
            .browse(&query, millis(window).max(1), |_| {});
        let end = Timer::after(embassy_time::Duration::from_millis(u64::from(millis(
            window,
        ))));
        if let Either::First(Err(error)) = select(browse, end).await {
            log::warn!("discovery query not sent: {:?}", error.code());
        }
        collecting.collector.devices()
    }

    /// Looks for the commissionable devices with `discriminator` for up to
    /// [`DISCOVERY_TIMEOUT`] and returns the addresses to try, device by device.
    pub(crate) async fn find_commissionable(self, discriminator: Discriminator) -> Vec<SocketAddr> {
        let filter = CommissionableFilter {
            discriminator: Some(discriminator),
            ..CommissionableFilter::default()
        };
        let collecting = self.controller.discovery.collect(filter);
        let collector = &collecting.collector;
        let query = browse_query(&filter);
        // A full discriminator names one device, so the first answer ends the search. A
        // short one may fit several devices: the window is waited out to see them all.
        let unique = matches!(discriminator, Discriminator::Long(_));
        let started = Instant::now();
        let timeout = embassy_time::Duration::from_millis(u64::from(millis(DISCOVERY_TIMEOUT)));
        loop {
            let browse = self
                .matter
                .transport()
                .browse(&query, millis(DISCOVERY_WINDOW), |_| {});
            let result: Result<(), RsError> = if unique {
                match select(browse, collector.wait_usable()).await {
                    Either::First(result) => result,
                    Either::Second(()) => Ok(()),
                }
            } else {
                browse.await
            };
            if let Err(error) = result {
                log::warn!("discovery query not sent: {:?}", error.code());
            }
            let usable = collector.usable();
            if !usable.is_empty() {
                return usable
                    .into_iter()
                    .flat_map(|device| device.addresses)
                    .collect();
            }
            if Instant::now().saturating_duration_since(started) >= timeout {
                return Vec::new();
            }
        }
    }
}

/// The receiving side of the mDNS socket with the controller looking on: every packet the
/// responder receives is shown to the controller before the responder handles it.
pub(crate) struct Tee<'a, R> {
    pub(crate) inner: R,
    pub(crate) controller: &'a Controller,
    pub(crate) matter: &'a Matter<'a>,
}

impl<R: NetworkReceive> NetworkReceive for Tee<'_, R> {
    async fn wait_available(&mut self) -> Result<(), RsError> {
        self.inner.wait_available().await
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), RsError> {
        let (len, address) = self.inner.recv_from(buffer).await?;
        self.controller.observe_mdns(&buffer[..len], self.matter);
        Ok((len, address))
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{ProductId, VendorId, Window};

    use super::{is_goodbye, operational_instance, vendor_product, window};

    #[test]
    fn operational_instance_names_are_two_hex_ids() {
        assert_eq!(
            operational_instance("87E1B004E235A130-8FC7772401CD0696"),
            Some((0x87E1_B004_E235_A130, 0x8FC7_7724_01CD_0696))
        );
        assert_eq!(operational_instance("87E1B004E235A130"), None);
        assert_eq!(operational_instance("87E1-0696"), None);
        assert_eq!(
            operational_instance("ZZE1B004E235A130-8FC7772401CD0696"),
            None
        );
    }

    #[test]
    fn txt_values_are_read_tolerantly() {
        assert_eq!(
            vendor_product("65521+32769"),
            (Some(VendorId::new(0xFFF1)), Some(ProductId::new(0x8001)))
        );
        assert_eq!(vendor_product("65521"), (Some(VendorId::new(0xFFF1)), None));
        assert_eq!(vendor_product("x+y"), (None, None));
        assert_eq!(window(Some("1")), Some(Window::Basic));
        assert_eq!(window(Some("2")), Some(Window::Enhanced));
        assert_eq!(window(Some("0")), None);
        assert_eq!(window(None), None);
    }

    #[test]
    fn anything_that_is_no_dns_message_is_no_goodbye() {
        assert!(!is_goodbye(&[]));
        assert!(!is_goodbye(&[0xFF; 7]));
        assert!(!is_goodbye(&[0; 12]));
    }
}
