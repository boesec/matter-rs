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
//!
//! A search asks more than once. A device does not multicast a record again within a second
//! of the last time (RFC 6762, section 6), so one that has just answered somebody else says
//! nothing to the first question, and a packet may be lost. See [`Link::ask`].
//!
//! A discriminator does not name one device. It has 12 bits, a manual pairing code carries 4
//! of them, and an administrator that opens a window draws one at random. Which of the
//! devices that share one a pairing code belongs to shows only when a passcode session is
//! established, so a commissioning goes through them one after the other. See [`Search`].

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use domain::base::Message;
use embassy_time::{Instant, Timer};
use matter_rs_engine::{
    Commissionable, CommissionableFilter, DeviceTypeId, Discriminator, Error, Medium, NodeId,
    ProductId, SearchOver, VendorId, Window,
};
use rs_matter::Matter;
use rs_matter::crypto::Crypto;
use rs_matter::error::Error as RsError;
use rs_matter::transport::network::mdns::builtin::parse_into_answer;
use rs_matter::transport::network::mdns::{CommissionableFilter as BrowseFilter, MdnsBrowseQuery};
use rs_matter::transport::network::{Address, NetworkReceive};
#[cfg(feature = "ble-transport")]
use rs_matter::utils::futures::join;
use rs_matter::utils::futures::{Either, select};

use super::interact::Link;
use super::signal::Signal;
use super::state::Controller;

/// How long a commissioning looks for the device its pairing code names.
pub(crate) const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a commissioning with a short discriminator looks whether devices were found.
const DISCOVERY_LOOK: Duration = Duration::from_secs(1);

/// The longest rs-matter's responder waits before it sends a question (20 to 120 ms, at
/// random), and the longest a device waits before it answers one (RFC 6762, section 6).
const MAX_SEND_DELAY: Duration = Duration::from_millis(120);

/// How long one question is given to be sent and answered: both delays and some room. A
/// question that no longer has this long until the search ends is not asked, and the browse
/// that carries it occupies rs-matter's only place for browses no longer than this.
const QUESTION_TIME: Duration = Duration::from_millis(250);

/// How long after the first question the second one is asked. It has to reach a device more
/// than one second after the answer the device held the first one back for.
const QUESTION_INTERVAL: Duration = Duration::from_millis(1250);

// The worst case: the first question left after the longest delay and the second one after
// none, and the device sent its last answer the longest delay after the first question came.
const _: () = assert!(
    QUESTION_INTERVAL.as_millis() > 1000 + 2 * MAX_SEND_DELAY.as_millis()
        && QUESTION_TIME.as_millis() > 2 * MAX_SEND_DELAY.as_millis()
);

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

/// A device to ask for a passcode session, with the addresses it was not asked at before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device {
    /// The name it announces itself with; none for one that was given by its address.
    pub(crate) instance: Option<String>,
    pub(crate) addresses: Vec<SocketAddr>,
}

/// What a search has given out so far, and must not give out again.
#[derive(Default)]
struct Given {
    /// The addresses that were tried.
    tried: Vec<SocketAddr>,
    /// The devices that need not be asked at any address: their names, and the addresses they
    /// were seen at, by which one is known that announces itself with a new name.
    refused: Vec<String>,
    refused_at: Vec<SocketAddr>,
}

impl Given {
    /// Whether `device` is one that need not be asked any more.
    fn refused(&self, device: &Commissionable) -> bool {
        self.refused.contains(&device.instance_name)
            || device
                .addresses
                .iter()
                .any(|address| self.refused_at.contains(address))
    }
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

    /// The devices seen so far with the addresses not `given` out yet; none without such an
    /// address.
    fn untried(&self, given: &Given) -> Vec<Device> {
        self.devices()
            .into_iter()
            .filter(|device| !given.refused(device))
            .map(|device| Device {
                addresses: device
                    .addresses
                    .into_iter()
                    .filter(|address| !given.tried.contains(address))
                    .collect(),
                instance: Some(device.instance_name),
            })
            .filter(|device| !device.addresses.is_empty())
            .collect()
    }

    /// Resolves when a device was seen at an address that was not `given` out yet.
    fn wait_untried(&self, given: &Given) -> impl Future<Output = ()> {
        poll_fn(move |cx| {
            if self.untried(given).is_empty() {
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
    ipv6_scope: Cell<Option<u32>>,
    collectors: RefCell<Vec<Rc<Collector>>>,
    /// The nodes the controller is looking for right now, with how many are looking and
    /// since when.
    looking: RefCell<BTreeMap<u64, (usize, Instant)>>,
    /// When each node was last reported as announced.
    announced: RefCell<BTreeMap<u64, Instant>>,
}

impl Discovery {
    pub(crate) fn new(ipv6_scope: Option<u32>) -> Self {
        Self {
            ipv6_scope: Cell::new(ipv6_scope),
            collectors: RefCell::new(Vec::new()),
            looking: RefCell::new(BTreeMap::new()),
            announced: RefCell::new(BTreeMap::new()),
        }
    }

    /// Notes that the responder listens on another interface now.
    pub(crate) fn listens_on(&self, ipv6_scope: Option<u32>) {
        self.ipv6_scope.set(ipv6_scope);
    }

    /// The interface the node uses, when it has IPv6: where a message for a group leaves.
    #[cfg(feature = "groups")]
    pub(crate) fn ipv6_scope(&self) -> Option<u32> {
        self.ipv6_scope.get()
    }

    pub(crate) fn start_looking_for(&self, node: NodeId) {
        self.looking
            .borrow_mut()
            .entry(node.raw())
            .or_insert_with(|| (0, Instant::now()))
            .0 += 1;
    }

    /// Since when `node` is being looked for, when it is.
    pub(crate) fn looking_since(&self, node: NodeId) -> Option<Instant> {
        self.looking
            .borrow()
            .get(&node.raw())
            .map(|(_, since)| *since)
    }

    pub(crate) fn stop_looking_for(&self, node: NodeId) {
        let mut looking = self.looking.borrow_mut();
        if let Some((count, _)) = looking.get_mut(&node.raw()) {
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
        let answer = parse_into_answer(packet, self.ipv6_scope.get()).ok()??;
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
        let scope = self.ipv6_scope.get().unwrap_or(0);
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
            medium: Medium::Network,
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

/// The duration for embassy's timers; one longer than 49 days is cut to that.
fn timer_duration(duration: Duration) -> embassy_time::Duration {
    embassy_time::Duration::from_millis(u64::from(millis(duration)))
}

impl<'a, C: Crypto> Link<'a, C> {
    /// Asks the network `query` again and again until `end`: at once, after
    /// [`QUESTION_INTERVAL`], and then at intervals `growth` times as long as the one before.
    /// The answers go to the collectors, which hear every packet whether or not a browse is
    /// in progress. Dropping this asks nothing more; only a question rs-matter's responder
    /// has already taken over, at most [`MAX_SEND_DELAY`] before, still goes out.
    async fn ask(self, query: &MdnsBrowseQuery, end: Instant, growth: u32) {
        let question_time = timer_duration(QUESTION_TIME);
        let mut interval = timer_duration(QUESTION_INTERVAL);
        loop {
            // rs-matter sends one question for a browse, and a further one for every handful
            // of devices that answered. The first report ends the browse before that: its
            // results are not used.
            let reported = Signal::new();
            let browse = self
                .matter
                .transport()
                .browse(query, millis(QUESTION_TIME), |_| reported.raise());
            let question = select(browse, reported.wait());
            match select(question, Timer::at(end)).await {
                Either::First(Either::First(Err(error))) => {
                    log::warn!("discovery query not sent: {:?}", error.code());
                }
                Either::First(_) => {}
                Either::Second(()) => return,
            }
            // Counted from when the browse began. That is now and not when this round
            // began, because the browse of another search may have been in the way.
            let next = Instant::now() + (interval - question_time);
            if next + question_time > end {
                Timer::at(end).await;
                return;
            }
            Timer::at(next).await;
            interval *= growth;
        }
    }

    /// Asks the network for commissionable devices and returns those that fit `filter` and
    /// answered within `window`. The questions follow one another at doubling intervals
    /// (RFC 6762, section 5.2). A window shorter than [`QUESTION_INTERVAL`] and
    /// [`QUESTION_TIME`] together has room for one question only.
    pub(crate) async fn discover(
        self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> Vec<Commissionable> {
        let collecting = self.controller.discovery.collect(filter);
        let end = Instant::now() + timer_duration(window);
        self.ask(&browse_query(&filter), end, 2).await;
        collecting.collector.devices()
    }

    /// The commissionable devices seen where `search` says within `window`. Without a radio
    /// that can be used, a discovery over Bluetooth only fails, and one over both lists what
    /// is on the network.
    pub(crate) async fn discover_over(
        self,
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
    ) -> Result<Vec<Commissionable>, Error> {
        #[cfg(feature = "ble-transport")]
        {
            let network = async {
                if search.network() {
                    self.discover(filter, window).await
                } else {
                    Vec::new()
                }
            };
            let bluetooth = async {
                if search.bluetooth() {
                    self.bluetooth.discover(filter, window).await
                } else {
                    Ok(Vec::new())
                }
            };
            let (mut found, over_bluetooth) = join(network, bluetooth).await;
            match over_bluetooth {
                Ok(seen) => found.extend(seen),
                Err(error) if search.network() => {
                    log::debug!("discovery on the network only: {error}");
                }
                Err(error) => return Err(error),
            }
            Ok(found)
        }
        #[cfg(not(feature = "ble-transport"))]
        {
            if !search.network() {
                return Err(Error::BluetoothUnavailable(
                    matter_rs_engine::BluetoothFault::NotSupported,
                ));
            }
            Ok(self.discover(filter, window).await)
        }
    }

    /// Begins a search for the devices with `discriminator`. Nothing is asked before the
    /// first [`Search::next`].
    pub(crate) fn search(self, discriminator: Discriminator) -> Search<'a, C> {
        let filter = CommissionableFilter {
            discriminator: Some(discriminator),
            ..CommissionableFilter::default()
        };
        Search {
            link: self,
            collecting: self.controller.discovery.collect(filter),
            filter,
            end: Instant::now() + timer_duration(DISCOVERY_TIMEOUT),
            given: Given::default(),
        }
    }
}

/// The search of a commissioning for the device its pairing code belongs to, among all that
/// have the discriminator of the code. It takes [`DISCOVERY_TIMEOUT`] at the most and hears
/// answers for as long as it exists, also while a device is being tried.
pub(crate) struct Search<'a, C> {
    link: Link<'a, C>,
    collecting: Collecting<'a>,
    filter: CommissionableFilter,
    end: Instant,
    given: Given,
}

impl<C: Crypto> Search<'_, C> {
    /// The next devices to try: those that answered since the last call, or the next ones to
    /// answer. A device that is seen at a further address later is given out again with that
    /// one. None when the time is over. Somebody waits for the device, so the questions follow
    /// one another at the shortest interval.
    pub(crate) async fn next(&mut self) -> Vec<Device> {
        let collector = &self.collecting.collector;
        let given = &self.given;
        if collector.untried(given).is_empty() && Instant::now() < self.end {
            let query = browse_query(&self.filter);
            let found = async {
                // A full discriminator nearly always names one device, so the first answer
                // is tried at once. A short one may well fit several: a while is waited out
                // to see them all.
                if matches!(self.filter.discriminator, Some(Discriminator::Long(_))) {
                    collector.wait_untried(given).await;
                    return;
                }
                loop {
                    Timer::after(timer_duration(DISCOVERY_LOOK)).await;
                    if !collector.untried(given).is_empty() {
                        return;
                    }
                }
            };
            select(self.link.ask(&query, self.end, 1), found).await;
        }
        let next = collector.untried(given);
        self.given
            .tried
            .extend(next.iter().flat_map(|device| &device.addresses));
        next
    }

    /// Notes that `device` refused the passcode: it is not given out again, at whatever
    /// address and under whatever name it shows up.
    pub(crate) fn refused(&mut self, device: &Device) {
        self.given.refused_at.extend(&device.addresses);
        for seen in self.collecting.collector.devices() {
            if device.instance.as_ref() == Some(&seen.instance_name) {
                self.given.refused_at.extend(seen.addresses);
            }
        }
        self.given.refused.extend(device.instance.clone());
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
#[path = "discovery_tests.rs"]
mod search_tests;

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
