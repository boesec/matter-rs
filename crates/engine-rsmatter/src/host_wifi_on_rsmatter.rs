//! Setting up the Wi-Fi of the host on rs-matter, in process.
//!
//! The host is the fake one of the facade. Its network is what the node sees of the
//! network of this test run: the interfaces of this host are there for the node exactly
//! while the fake host has a network, so that a node on a host without one starts without
//! an interface, as on a real one, and is found on the network once the fake host joined.
//! The commissioner is the controller of this crate with a fake radio, which hears the
//! fake beacon of the node. Nothing here talks to a network service.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::host_wifi::SimulatedHost;
use matter_rs_engine::contract::{AirUnderTest, HostWifiFixture, WifiCommissionerUnderTest};
use matter_rs_engine::testing::FakeHost;
use matter_rs_engine::{
    CommissioningOptions, ControllerRunning, MemoryStorage, NetworkCredentials, NodeId,
    PairingTarget, Running, SearchOver,
};

use crate::addresses::Interfaces;
use crate::beacon_fake::FakeBeacon;
use crate::controller_on_rsmatter::{COMMISSION_TIMEOUT, Fixture, accepting, started};
use crate::engine::RsMatterEngine;

/// The interfaces of this host, for a node on `host`: there while that host has a network.
pub(crate) fn interfaces_of(host: &FakeHost) -> Interfaces {
    let real = Interfaces::default().source;
    let host = host.clone();
    Interfaces {
        source: Arc::new(move || {
            if host.has_network() {
                real()
            } else {
                Ok(Vec::new())
            }
        }),
        interval: Duration::from_millis(100),
        offline_interval: Duration::from_millis(100),
        settle: Duration::from_millis(50),
        ..Interfaces::default()
    }
}

/// An engine whose node sets up the Wi-Fi of `host` and advertises through `beacon`.
pub(crate) fn engine_on(host: &FakeHost, beacon: &Arc<FakeBeacon>) -> RsMatterEngine {
    crate::contract_on_rsmatter::engine()
        .with_endpoint_capacity(8)
        .with_beacon(Arc::clone(beacon) as Arc<dyn crate::ble::Beacon>)
        .with_advertising_patience(crate::advertise_on_rsmatter::quick_retry())
        .with_host_wifi(host.backend())
        .with_interfaces(interfaces_of(host))
}

/// The radio and the cable of a node on a fake host.
struct OnHost {
    beacon: Arc<FakeBeacon>,
    host: FakeHost,
}

impl AirUnderTest for OnHost {
    fn advertised(&self) -> Option<u16> {
        self.beacon
            .advertised()
            .map(|advertised| advertised.discriminator)
    }

    fn unplug(&self) {
        self.beacon.unplug();
    }

    fn plug(&self) {
        self.beacon.plug();
    }

    fn set_host_network(&self, connected: bool) {
        self.host.set_wired(connected);
    }

    fn names_bluetooth(&self, qr_text: &str) -> bool {
        crate::advertise_on_rsmatter::found_over(qr_text)
            .contains(rs_matter::pairing::DiscoveryCapabilities::BLE)
    }
}

/// The two sides of a controller that was started.
type Started = (Box<dyn Running>, Box<dyn ControllerRunning>);

/// A controller with a radio in whose range the node is. It is started when it is first
/// asked to commission.
pub(crate) struct Commissioner {
    fixture: Fixture,
    running: Mutex<Option<Started>>,
}

/// The node ids the commissioners of this test run hand out.
static NODE_IDS: AtomicU64 = AtomicU64::new(0x0041_0000);

impl Commissioner {
    /// A commissioner that hears `beacon`.
    pub(crate) fn hearing(beacon: &Arc<FakeBeacon>) -> Self {
        let fixture = Fixture::new();
        fixture.air.hear(Arc::clone(beacon));
        Self {
            fixture,
            running: Mutex::new(None),
        }
    }

    /// Commissions the node with the pairing code `code` over Bluetooth, handing it the
    /// Wi-Fi `ssid`, and returns the id it gave the node.
    pub(crate) fn commission_as(
        &self,
        code: matter_rs_engine::Secret<String>,
        ssid: &[u8],
        password: &[u8],
    ) -> Result<NodeId, matter_rs_engine::Error> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, controller) =
            running.get_or_insert_with(|| started(&self.fixture, Arc::new(MemoryStorage::new())));
        let node = NodeId::new(NODE_IDS.fetch_add(1, Ordering::SeqCst));
        let options = CommissioningOptions::new()
            .over(SearchOver::Bluetooth)
            .with_network(NetworkCredentials::wifi(
                String::from_utf8_lossy(ssid),
                String::from_utf8_lossy(password),
            ));
        block_on_within(
            controller.commission_with(PairingTarget::Code(code), node, accepting(), options),
            COMMISSION_TIMEOUT,
        )
        .map(|commissioned| commissioned.node)
    }

    /// Does `act` with the controller, which must have commissioned something.
    pub(crate) fn with_controller<R>(&self, act: impl FnOnce(&dyn ControllerRunning) -> R) -> R {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, controller) = running.as_ref().expect("the commissioner was started");
        act(&**controller)
    }
}

impl Drop for Commissioner {
    fn drop(&mut self) {
        let running = self
            .running
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((node, _)) = running {
            let _ = block_on_within(node.stop(), COMMISSION_TIMEOUT);
        }
    }
}

impl WifiCommissionerUnderTest for Commissioner {
    fn commission(&self, node: &dyn Running, ssid: &[u8], password: &[u8]) -> Result<(), String> {
        let code = block_on_within(node.pairing_info(), COMMISSION_TIMEOUT)
            .map_err(|error| error.to_string())?
            .qr_text;
        self.commission_as(code, ssid, password)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// The fixture of the engine suite: an engine on a fake host, its radio, and a
/// commissioner in range. `keep` is told the engine, so that the suite can look into it.
pub(crate) fn fixture(keep: impl FnOnce(&Arc<RsMatterEngine>)) -> HostWifiFixture {
    let host = FakeHost::new();
    let beacon = FakeBeacon::new();
    let engine = Arc::new(engine_on(&host, &beacon));
    keep(&engine);
    let boxed: Box<dyn SimulatedHost> = Box::new(host.clone());
    HostWifiFixture {
        engine: Box::new(crate::contract_on_rsmatter::SharedEngine(engine)),
        host: boxed,
        air: Box::new(OnHost {
            beacon: Arc::clone(&beacon),
            host,
        }),
        commissioner: Box::new(Commissioner::hearing(&beacon)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::testing::FakeHost;
    use matter_rs_engine::{
        BluetoothAdvertising, ClusterId, CommissioningOptions, CommissioningStep, ControllerEvent,
        ControllerRunning, Error, HostWifiSetup, HostWifiState, MemoryStorage, NetworkCredentials,
        NodeId, PairingTarget, Running, SearchOver, WifiFault, Window,
    };

    use super::{Commissioner, engine_on};
    use crate::advertise_on_rsmatter::{wait_for_state, wait_until};
    use crate::beacon_fake::FakeBeacon;
    use crate::contract_on_rsmatter::{capture, line_with_a_secret, start, stop};
    use crate::controller_on_rsmatter::{
        COMMISSION_TIMEOUT, Fixture, accepting, alone, renderings, started,
    };
    use crate::network_kind_on_rsmatter::{NETWORK_ATTRIBUTES, root_attributes};

    const HOME: &[u8] = b"rig-home-7731";
    const PASSWORD: &[u8] = b"rig-password-4409";
    const OTHER: &[u8] = b"rig-other-2268";
    const WRONG: &[u8] = b"rig-wrong-password-9154";
    const NETWORK_COMMISSIONING: ClusterId = ClusterId::new(0x0031);
    const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);

    fn wifi_state(node: &dyn Running) -> HostWifiState {
        block_on_within(node.host_wifi(), COMMISSION_TIMEOUT).expect("the node says it")
    }

    fn code(node: &dyn Running) -> matter_rs_engine::Secret<String> {
        block_on_within(node.pairing_info(), COMMISSION_TIMEOUT)
            .expect("pairing data")
            .qr_text
    }

    /// What a commissioner reads of a node that was given a Wi-Fi: a node on Wi-Fi with
    /// that one network, connected, with the commands and times of a Wi-Fi interface and
    /// without the Ethernet diagnostics.
    #[test]
    fn a_node_that_was_given_a_wifi_is_a_node_on_wifi() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);
        let id = commissioner
            .commission_as(code(&*node), HOME, PASSWORD)
            .expect("the node is commissioned");

        let (network, servers) = commissioner.with_controller(|controller| {
            (
                root_attributes(controller, id, NETWORK_COMMISSIONING, NETWORK_ATTRIBUTES),
                root_attributes(controller, id, DESCRIPTOR, &[0x0001]),
            )
        });
        let name: Vec<String> = HOME.iter().map(ToString::to_string).collect();
        let name = name.join(", ");
        assert_eq!(
            network,
            [
                "0x0000 = U8(1)".to_owned(),
                format!("0x0001 = List([Struct([(0, Octets([{name}])), (1, Bool(true))])])"),
                // Ten seconds to scan; half a minute to join and ten seconds for the way
                // back.
                "0x0002 = U8(10)".to_owned(),
                "0x0003 = U8(40)".to_owned(),
                "0x0004 = Bool(true)".to_owned(),
                "0x0005 = U8(0)".to_owned(),
                format!("0x0006 = Octets([{name}])"),
                "0x0007 = Null".to_owned(),
                "0x0008 = List([U8(0)])".to_owned(),
                "0x0009 = a status".to_owned(),
                "0x000a = a status".to_owned(),
                "0xfff8 = List([U8(1), U8(5), U8(7)])".to_owned(),
                "0xfff9 = List([U8(0), U8(2), U8(4), U8(6), U8(8)])".to_owned(),
                "0xfffb = List([U8(0), U8(1), U8(2), U8(3), U8(4), U8(5), U8(6), U8(7), U8(8), \
                 U16(65528), U16(65529), U16(65531), U16(65532), U16(65533)])"
                    .to_owned(),
                "0xfffc = U8(1)".to_owned(),
                "0xfffd = U8(2)".to_owned(),
            ],
            "Network Commissioning of a node on Wi-Fi"
        );
        assert_eq!(
            servers,
            [
                "0x0001 = List([U8(29), U8(31), U8(40), U8(48), U8(51), U8(52), U8(56), U8(60), \
                 U8(62), U8(63), U8(49)])"
            ],
            "the clusters of the root endpoint of a node on Wi-Fi"
        );
        stop(&*node);
    }

    /// The ecosystem that gave the host its Wi-Fi takes the node off its fabric: the host
    /// keeps the network, and the node opens its window. It is found on that network, so it
    /// is not advertised over Bluetooth.
    #[test]
    fn a_node_its_last_ecosystem_removed_keeps_the_wifi_and_opens_its_window() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);
        let id = commissioner
            .commission_as(code(&*node), HOME, PASSWORD)
            .expect("the node is commissioned");
        let window = || {
            block_on_within(node.commissioning_state(), COMMISSION_TIMEOUT)
                .expect("the node says it")
                .window
        };
        let permanent = [(HOME.to_vec(), true)];
        wait_until("the Wi-Fi is permanent", || host.own() == permanent);
        wait_until("the window is closed", || window().is_none());

        commissioner.with_controller(|controller| {
            block_on_within(controller.decommission(id), COMMISSION_TIMEOUT)
                .expect("the ecosystem leaves");
        });
        wait_until("the window is open", || window() == Some(Window::Basic));
        assert_eq!(host.own(), permanent);
        assert_eq!(host.joined().as_deref(), Some(HOME));
        wait_for_state(&*node, BluetoothAdvertising::NotNeeded);
        stop(&*node);
    }

    /// A commissioning that is abandoned after the host joined: the network leads
    /// nowhere, so the commissioner never finds the node on it. The fail-safe of the node
    /// runs out, the trial is taken back, the host is as it was and the node is on the air
    /// again.
    #[test]
    fn an_abandoned_commissioning_takes_the_wifi_back() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        host.make_dead_end(HOME);
        let foreign = host.foreign();
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);

        let began = Instant::now();
        let abandoned = commissioner.commission_as(code(&*node), HOME, PASSWORD);
        assert!(
            abandoned.is_err(),
            "a node nobody could reach was commissioned"
        );
        let end = Instant::now() + Duration::from_secs(240);
        while !host.own().is_empty() {
            assert!(
                Instant::now() < end,
                "the trial is still there {:?} after the commissioning began: {:?}",
                began.elapsed(),
                wifi_state(&*node)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(host.joined(), None);
        assert_eq!(host.foreign(), foreign);
        wait_until("the node offers the setup again", || {
            wifi_state(&*node).setup == HostWifiSetup::Offered
        });
        assert_eq!(
            block_on_within(node.fabrics(), COMMISSION_TIMEOUT),
            Ok(Vec::new())
        );
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        stop(&*node);
    }

    /// How long the next commissioner may take from the moment the one before was cut off: far
    /// less than the fail-safe of that one, which a controller that hands over a Wi-Fi arms for
    /// two minutes and more.
    const AT_ONCE: Duration = Duration::from_secs(30);

    /// Over Bluetooth, with the Wi-Fi `ssid` and [`PASSWORD`].
    fn handing_over(ssid: &[u8]) -> CommissioningOptions {
        CommissioningOptions::new()
            .over(SearchOver::Bluetooth)
            .with_network(NetworkCredentials::wifi(
                String::from_utf8_lossy(ssid),
                String::from_utf8_lossy(PASSWORD),
            ))
    }

    /// A commissioner that hands the node the Wi-Fi `ssid` and whose link breaks for good: in
    /// `step`, when it is about to send another message after `sent`. Lets `meanwhile` happen
    /// once the link is broken, while the commissioner may still be busy with its failure.
    fn cut_off_at<R>(
        (step, sent): (CommissioningStep, usize),
        node: &dyn Running,
        beacon: &Arc<FakeBeacon>,
        ssid: &[u8],
        meanwhile: impl FnOnce() -> R,
    ) -> R {
        let fixture = Fixture::new();
        fixture.air.hear(Arc::clone(beacon));
        let (running, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
        let reported = Arc::clone(&controller);
        let mut left = None;
        beacon.cut_when(move |packet| {
            let mut context = Context::from_waker(Waker::noop());
            while let Poll::Ready(Ok(event)) = reported.next_event().as_mut().poll(&mut context) {
                if matches!(event, ControllerEvent::CommissioningStep { step: at, .. } if at == step)
                {
                    left = Some(sent);
                }
            }
            // The transport protocol marks the first packet of every message.
            let begins = packet.first().is_some_and(|flags| flags & 0x01 != 0);
            match &mut left {
                Some(0) => begins,
                Some(left) if begins => {
                    *left -= 1;
                    false
                }
                _ => false,
            }
        });
        let options = handing_over(ssid);
        let target = PairingTarget::Code(code(node));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                block_on_within(
                    controller.commission_with(target, NodeId::new(0x71), accepting(), options),
                    COMMISSION_TIMEOUT,
                )
            });
            wait_until("the link is cut", || beacon.is_cut());
            let result = meanwhile();
            // It need not look for the node on the network until its time is over.
            block_on_within(running.stop(), COMMISSION_TIMEOUT).expect("the controller stops");
            let first = first.join().expect("the first commissioner ends");
            assert!(first.is_err(), "commissioned over a link that was cut");
            result
        })
    }

    /// A commissioner goes away without a word before the node is on its network, and the next
    /// one gets through at once. What the first one left is gone: its fabric, and its Wi-Fi,
    /// which takes the password `other` and beside which the node would have no room for that
    /// of the next.
    fn the_next_one_gets_through_after(step: CommissioningStep, sent: usize, other: &[u8]) {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        host.put_on_air(OTHER, Some(other), -50);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let next = Commissioner::hearing(&beacon);

        cut_off_at((step, sent), &*node, &beacon, OTHER, || {
            let cut = Instant::now();
            assert_eq!(
                host.calls().contains(&"connect"),
                other != PASSWORD,
                "the host was told to join, or was not"
            );
            wait_for_state(&*node, BluetoothAdvertising::Advertising);
            wait_until("the fabric is taken back", || {
                block_on_within(node.fabrics(), COMMISSION_TIMEOUT) == Ok(Vec::new())
            });
            next.commission_as(code(&*node), HOME, PASSWORD)
                .unwrap_or_else(|error| panic!("the next one is refused after {step}: {error}"));
            let took = cut.elapsed();
            assert!(took < AT_ONCE, "the next one took {took:?}");
        });

        wait_until("the Wi-Fi is permanent", || {
            host.own() == [(HOME.to_vec(), true)]
        });
        let fabrics = block_on_within(node.fabrics(), COMMISSION_TIMEOUT).expect("the fabrics");
        assert_eq!(fabrics.len(), 1, "{fabrics:?}");
        stop(&*node);
    }

    /// The link is lost when the node has the root certificate of the commissioner and not yet
    /// its own: it would take no other root while that attempt lasts.
    #[test]
    fn a_link_lost_before_the_noc_makes_room_for_the_next_commissioner() {
        the_next_one_gets_through_after(CommissioningStep::InstallingCredentials, 1, PASSWORD);
    }

    /// The link is lost when the commissioner has installed its certificate and added the
    /// Wi-Fi, and has not told the node to join it.
    #[test]
    fn a_link_lost_before_the_network_is_asked_for_makes_room_for_the_next_commissioner() {
        the_next_one_gets_through_after(CommissioningStep::JoiningNetwork, 0, PASSWORD);
    }

    /// The link is lost after the Wi-Fi refused the password: nothing but the link led the
    /// commissioner to the node. It asks for more time and then for the join, and its next
    /// message follows the answer to that.
    #[test]
    fn a_link_lost_after_a_failed_join_makes_room_for_the_next_commissioner() {
        the_next_one_gets_through_after(CommissioningStep::JoiningNetwork, 2, WRONG);
    }

    /// A join that fails is answered without any pause: the host is asked once, and the
    /// commissioner has its answer well before rs-matter's repetitions, whose pauses alone
    /// add up to 7.5 seconds, would have ended.
    #[test]
    fn a_failed_join_is_answered_at_once() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);
        let code = code(&*node);

        host.hold_joins(true);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| commissioner.commission_as(code, HOME, WRONG));
            wait_until("the host joins", || host.calls().contains(&"connect"));
            let refused = Instant::now();
            host.hold_joins(false);
            first
                .join()
                .expect("the commissioner ends")
                .expect_err("a wrong password");
            let took = refused.elapsed();
            assert!(took < Duration::from_secs(6), "the answer took {took:?}");
        });
        let joins = host.calls().into_iter().filter(|call| *call == "connect");
        assert_eq!(joins.count(), 1);
        stop(&*node);
    }

    /// The link is lost while the host joins. The attempt stays as long as the join may
    /// succeed, and when it fails the next commissioner gets through at once. Whether the host
    /// has a network during the join, as one that got no address yet may seem to, makes no
    /// difference.
    #[test]
    fn a_join_that_fails_after_the_link_is_lost_makes_room_for_the_next_commissioner() {
        for dead_end in [true, false] {
            let host = FakeHost::new();
            host.put_on_air(HOME, Some(WRONG), -40);
            if dead_end {
                host.make_dead_end(HOME);
            }
            host.hold_joins(true);
            let beacon = FakeBeacon::new();
            let engine = engine_on(&host, &beacon);
            let node = start(&engine, Arc::new(MemoryStorage::new()));
            wait_for_state(&*node, BluetoothAdvertising::Advertising);
            let next = Commissioner::hearing(&beacon);
            let fabrics =
                || block_on_within(node.fabrics(), COMMISSION_TIMEOUT).expect("the fabrics");

            // The first one goes away while the host joins, before it can find the node on the
            // network.
            let fixture = Fixture::new();
            fixture.air.hear(Arc::clone(&beacon));
            let (running, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
            std::thread::scope(|scope| {
                let target = PairingTarget::Code(code(&*node));
                let first = scope.spawn(|| {
                    block_on_within(
                        controller.commission_with(
                            target,
                            NodeId::new(0x71),
                            accepting(),
                            handing_over(HOME),
                        ),
                        COMMISSION_TIMEOUT,
                    )
                });
                wait_until("the host joins", || host.calls().contains(&"connect"));
                beacon.cut();
                block_on_within(running.stop(), COMMISSION_TIMEOUT).expect("the controller stops");
                let first = first.join().expect("the first commissioner ends");
                assert!(first.is_err(), "commissioned over a link that was cut");
            });
            // Longer than an attempt that ends with its link takes to be taken back.
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(fabrics().len(), 1, "the attempt ended before the join");

            let failed = Instant::now();
            host.hold_joins(false);
            wait_until("the fabric is taken back", || fabrics().is_empty());
            wait_for_state(&*node, BluetoothAdvertising::Advertising);
            host.put_on_air(HOME, Some(PASSWORD), -40);
            next.commission_as(code(&*node), HOME, PASSWORD)
                .expect("the next one gets through");
            let took = failed.elapsed();
            assert!(took < AT_ONCE, "the next one took {took:?}");
            wait_until("the Wi-Fi is permanent", || {
                host.own() == [(HOME.to_vec(), true)]
            });
            stop(&*node);
        }
    }

    /// The link is lost while the host joins, before the commissioner has an answer, and the
    /// host has no network for a while longer. That the host was told to join is enough: the
    /// attempt stays, and the commissioner completes it over the network.
    #[test]
    fn a_link_lost_while_the_host_joins_does_not_end_the_commissioning() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        host.make_dead_end(HOME);
        host.hold_joins(true);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);
        let code = code(&*node);

        std::thread::scope(|scope| {
            let commissioned = scope.spawn(|| commissioner.commission_as(code, HOME, PASSWORD));
            wait_until("the host joins", || host.calls().contains(&"connect"));
            beacon.cut();
            // The node knows that the link is gone, and waits for a commissioner again.
            wait_for_state(&*node, BluetoothAdvertising::Advertising);
            host.hold_joins(false);
            wait_until("the host is on trial", || {
                wifi_state(&*node).setup == HostWifiSetup::Trial
            });
            // Longer than an attempt that ends with its link takes to be taken back.
            std::thread::sleep(Duration::from_secs(1));
            assert!(!host.has_network());
            assert_eq!(host.own(), [(HOME.to_vec(), false)], "the trial is gone");
            let fabrics = block_on_within(node.fabrics(), COMMISSION_TIMEOUT).expect("the fabrics");
            assert_eq!(fabrics.len(), 1, "the fabric is gone");

            // The Wi-Fi leads somewhere now.
            host.put_on_air(HOME, Some(PASSWORD), -40);
            commissioned
                .join()
                .expect("the commissioner ends")
                .expect("the node is commissioned over the network");
        });
        wait_until("the Wi-Fi is permanent", || {
            host.own() == [(HOME.to_vec(), true)]
        });
        stop(&*node);
    }

    /// The host is on the Wi-Fi a moment before its network service says so, and a commissioner
    /// that lost the Bluetooth link finds the node there and completes the commissioning in
    /// that moment. The Wi-Fi is permanent like any other.
    #[test]
    fn a_commissioning_completed_before_the_join_returns_keeps_the_wifi() {
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        host.hold_joins(true);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);
        let code = code(&*node);

        std::thread::scope(|scope| {
            let commissioned = scope.spawn(|| commissioner.commission_as(code, HOME, PASSWORD));
            wait_until("the host joins", || host.calls().contains(&"connect"));
            beacon.cut();
            commissioned
                .join()
                .expect("the commissioner ends")
                .expect("the node is commissioned over the network");
        });
        assert_eq!(host.own(), [(HOME.to_vec(), false)], "the join returned");

        host.hold_joins(false);
        wait_until("the Wi-Fi is permanent", || {
            host.own() == [(HOME.to_vec(), true)]
        });
        wait_until("the node says so", || {
            wifi_state(&*node).setup == HostWifiSetup::Joined
        });
        stop(&*node);
    }

    /// A node whose backend cannot do its work is a node on Ethernet that says why, and
    /// changes nothing on its host.
    #[test]
    fn a_backend_without_rights_makes_no_node_on_wifi() {
        let host = FakeHost::new();
        host.set_fault(Some(WifiFault::AccessDenied));
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        assert_eq!(
            wifi_state(&*node),
            HostWifiState {
                setup: HostWifiSetup::Offered,
                fault: Some(WifiFault::AccessDenied),
            }
        );
        assert_eq!(host.own(), Vec::new());
        stop(&*node);
    }

    /// A node that is given no backend does not start on a host without a network, as
    /// ever: it could never be reached.
    #[test]
    fn without_a_backend_a_host_without_a_network_is_an_error() {
        let host = FakeHost::new();
        let engine =
            crate::contract_on_rsmatter::engine().with_interfaces(super::interfaces_of(&host));
        let refused = block_on_within(
            matter_rs_engine::Engine::start(
                &engine,
                crate::contract_on_rsmatter::identity(),
                crate::contract_on_rsmatter::network(),
                matter_rs_engine::Attestation::Test,
                matter_rs_engine::NodeRole::Bridge {
                    aggregator: matter_rs_engine::EndpointId::new(1),
                },
                Arc::new(MemoryStorage::new()),
            ),
            COMMISSION_TIMEOUT,
        );
        assert!(
            matches!(refused, Err(Error::InvalidIdentity { .. })),
            "a node without a network and without a backend started"
        );
    }

    /// No log line at `info` or above carries the name of the Wi-Fi, and none at any
    /// level its password, a wrong one included; neither does what the node says about
    /// its state.
    #[test]
    fn host_wifi_logs_contain_no_secret() {
        alone(
            "host_wifi_on_rsmatter::tests::host_wifi_logs_contain_no_secret",
            logs_case,
        );
    }

    fn logs_case() {
        let capture = capture();
        let _recording = capture.record();
        let host = FakeHost::new();
        host.put_on_air(HOME, Some(PASSWORD), -40);
        let beacon = FakeBeacon::new();
        let engine = engine_on(&host, &beacon);
        let node = start(&engine, Arc::new(MemoryStorage::new()));
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        let commissioner = Commissioner::hearing(&beacon);

        let refused = commissioner
            .commission_as(code(&*node), HOME, WRONG)
            .expect_err("a wrong password");
        wait_until("the fault is named", || {
            wifi_state(&*node).fault == Some(WifiFault::AuthFailed)
        });
        let mut said = vec![
            format!("{refused} {refused:?}"),
            format!("{:?}", wifi_state(&*node)),
        ];
        wait_for_state(&*node, BluetoothAdvertising::Advertising);
        commissioner
            .commission_as(code(&*node), HOME, PASSWORD)
            .expect("the node is commissioned");
        wait_until("the Wi-Fi is permanent", || {
            host.own() == [(HOME.to_vec(), true)]
        });
        said.push(format!("{:?}", wifi_state(&*node)));
        stop(&*node);

        let mut passwords = Vec::new();
        for bytes in [PASSWORD, WRONG] {
            passwords.extend(renderings(bytes));
            passwords.push(String::from_utf8_lossy(bytes).into_owned());
        }
        let mut names = renderings(HOME);
        names.push(String::from_utf8_lossy(HOME).into_owned());
        for text in &said {
            for secret in passwords.iter().chain(&names) {
                assert!(!text.contains(secret.as_str()), "a secret in {text}");
            }
        }
        let lines = capture.lines();
        for expected in [
            "joining the Wi-Fi a commissioner gave the host",
            "the host did not join the Wi-Fi",
            "the host joined the Wi-Fi",
            "permanent now",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "nothing in the log about: {expected}"
            );
        }
        assert_eq!(
            line_with_a_secret(&lines, &passwords),
            None,
            "a password in a log line"
        );
        let loud: Vec<_> = lines
            .iter()
            .filter(|line| !line.starts_with("DEBUG") && !line.starts_with("TRACE"))
            .cloned()
            .collect();
        assert_eq!(
            line_with_a_secret(&loud, &names),
            None,
            "the name of the network in a log line at info or above"
        );
    }
}
