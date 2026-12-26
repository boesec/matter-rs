//! Nodes whose addresses change while they run, in process.
//!
//! The nodes use the test interface with its real index and addresses; the list they read has
//! one more IPv6 address, from the documentation range, which the test replaces. A listener on
//! the mDNS port sees what they announce and answer.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use matter_rs_engine::MemoryStorage;
use rs_matter::transport::network::mdns::{MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT};

use crate::addresses::Interfaces;
use crate::contract_on_rsmatter::{
    contains, engine, identity, mdns_listener, mdns_query_for, network, start_with, stop,
};

/// How long a node may take to announce a change.
const LIMIT: Duration = Duration::from_secs(30);

/// The service types of a node that is open for commissioning and of one that is on a fabric.
const COMMISSIONABLE: [&str; 2] = ["_matterc", "_udp"];
#[cfg(feature = "controller")]
const OPERATIONAL: [&str; 2] = ["_matter", "_tcp"];

/// The interfaces of this host, read often, with one IPv6 address more on each: the one a
/// test sets.
#[derive(Clone)]
struct ExtraAddress(Arc<Mutex<Ipv6Addr>>);

impl ExtraAddress {
    fn new(address: Ipv6Addr) -> Self {
        Self(Arc::new(Mutex::new(address)))
    }

    fn set(&self, address: Ipv6Addr) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = address;
    }

    fn interfaces(&self) -> Interfaces {
        let extra = Arc::clone(&self.0);
        let real = Interfaces::default().source;
        Interfaces {
            source: Arc::new(move || {
                let mut interfaces = real()?;
                let extra = *extra.lock().unwrap_or_else(PoisonError::into_inner);
                for interface in &mut interfaces {
                    interface.ipv6.push(extra);
                }
                Ok(interfaces)
            }),
            interval: Duration::from_millis(200),
            settle: Duration::from_millis(50),
            ..Interfaces::default()
        }
    }
}

/// The part of the process id that keeps apart test runs on one network at the same time.
fn run(range: u16) -> u16 {
    u16::try_from(std::process::id() % u32::from(range)).unwrap_or(0)
}

/// An address of the documentation range, in a network of its own for every `subnet` and
/// every test run.
fn address(subnet: u16) -> Ipv6Addr {
    Ipv6Addr::new(0x2001, 0xdb8, run(u16::MAX), subnet, 0, 0, 0, 1)
}

/// The IPv4 address of the test interface.
fn interface_ipv4() -> Ipv4Addr {
    Interfaces::default()
        .select(&network())
        .expect("an interface")
        .ipv4
        .expect("the test needs an interface with an IPv4 address")
}

/// The next packet with `needle` in it that reaches `listener`, asking for it with `query`
/// again and again if there is one.
fn next_with(listener: &UdpSocket, needle: &[u8], query: Option<&[u8]>) -> Vec<u8> {
    let group = SocketAddr::V4(SocketAddrV4::new(MDNS_IPV4_BROADCAST_ADDR, MDNS_PORT));
    let deadline = Instant::now() + LIMIT;
    let mut asked: Option<Instant> = None;
    let mut buffer = [0_u8; 2048];
    while Instant::now() < deadline {
        if let Some(query) = query
            && asked.is_none_or(|asked| asked.elapsed() > Duration::from_millis(300))
        {
            listener.send_to(query, group).unwrap();
            asked = Some(Instant::now());
        }
        // Other nodes of this test run announce themselves too; their packets are passed over.
        if let Ok((len, _)) = listener.recv_from(&mut buffer)
            && contains(&buffer[..len], needle)
        {
            return buffer[..len].to_vec();
        }
    }
    panic!("no such packet within {LIMIT:?}");
}

/// The address list changes while the node runs: the node announces the new address without
/// being asked, and answers with it and not with the old one.
#[test]
fn a_new_address_is_announced_and_replaces_the_old_one() {
    let (old, new) = (address(1), address(2));
    let extra = ExtraAddress::new(old);
    let listener = mdns_listener(interface_ipv4());
    let engine = engine().with_interfaces(extra.interfaces());
    let mut identity = identity();
    // Above 3840 (0xF00), where no other test has its nodes.
    identity.discriminator = 0x0F02 + run(0xF0);
    // As in the TXT record, with the length in front.
    let ours = format!("\x06D={}", identity.discriminator).into_bytes();
    identity.unique_id = "address-change-test".into();
    let node = start_with(&engine, identity, Arc::new(MemoryStorage::new()));

    let answer = next_with(&listener, &ours, Some(&mdns_query_for(COMMISSIONABLE)));
    assert!(contains(&answer, &old.octets()));

    extra.set(new);
    let announced = next_with(&listener, &new.octets(), None);
    assert!(contains(&announced, &ours), "the announcement of this node");
    assert!(!contains(&announced, &old.octets()));

    // Whatever comes now, announcement or answer, holds the new address only.
    for _ in 0..3 {
        let answer = next_with(&listener, &ours, Some(&mdns_query_for(COMMISSIONABLE)));
        assert!(contains(&answer, &new.octets()));
        assert!(!contains(&answer, &old.octets()));
    }
    stop(&*node);
}

/// A light and its controller both get other addresses, more than once: the subscription
/// goes on reporting, a command reaches the light, and a further light is found and
/// commissioned while the controller's addresses go on changing.
#[cfg(feature = "controller")]
#[test]
fn sessions_subscriptions_and_lookups_survive_a_change() {
    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::contract::controller::DeviceUnderControl as _;
    use matter_rs_engine::{
        CommandId, CommandPath, ConcreteAttributePath, ControllerEvent, NodeId, SubscribeRequest,
        Value,
    };

    use crate::contract_on_rsmatter::capture;
    use crate::controller_on_rsmatter::{
        Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting, started,
    };

    const STEP: Duration = Duration::from_secs(120);
    const ON: CommandId = CommandId::new(0x01);

    capture();
    let listener = mdns_listener(interface_ipv4());
    let of_controller = ExtraAddress::new(address(0x10));
    let fixture = Fixture::on_interfaces(of_controller.interfaces());
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let of_light = ExtraAddress::new(address(0x20));
    let light = Light::on_interfaces(of_light.interfaces());
    let id = NodeId::new(0x31);
    block_on_within(
        controller.commission(light.pairing_target(), id, accepting()),
        STEP,
    )
    .expect("the light is commissioned");
    let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
    let subscription = block_on_within(
        controller.subscribe(
            id,
            SubscribeRequest {
                attributes: vec![path.into()],
                events: vec![],
                min_interval: Duration::ZERO,
                max_interval: Duration::from_secs(600),
                event_min: None,
                keep_subscriptions: false,
            },
        ),
        STEP,
    )
    .expect("the light accepts the subscription");

    // Waits for the report that the light is `on`; a lost subscription fails the test.
    let reported = |on: bool| {
        loop {
            match block_on_within(controller.next_event(), STEP).expect("an event") {
                ControllerEvent::Report {
                    subscription: reporting,
                    attributes,
                    ..
                } => {
                    assert_eq!(reporting, subscription);
                    let value = attributes.iter().find(|report| report.path == path);
                    if value.and_then(|report| report.value()) == Some(&Value::Bool(on)) {
                        return;
                    }
                }
                ControllerEvent::SubscriptionLost { cause, .. } => {
                    panic!("the subscription was lost: {cause:?}")
                }
                _ => {}
            }
        }
    };
    let mut on = light.on_off();
    reported(on);

    for round in 1..=3 {
        // Asked for, not only listened to: nobody reads the listener between the rounds, so
        // an announcement may find its buffer full.
        for (list, subnet) in [(&of_light, 0x20 + round), (&of_controller, 0x10 + round)] {
            list.set(address(subnet));
            let query = mdns_query_for(OPERATIONAL);
            next_with(&listener, &address(subnet).octets(), Some(&query));
        }
        on = !on;
        light.set_on_off(on);
        reported(on);
    }
    light.set_on_off(false);
    reported(false);
    let result = block_on_within(
        controller.invoke(id, CommandPath::new(LIGHT, ON_OFF, ON), Value::Null, None),
        STEP,
    )
    .expect("the light answers");
    assert!(result.is_success());
    reported(true);

    // The responder that is asked for the second light is replaced about once a second. The
    // changes end with the block, also when the commissioning fails the test.
    let second = Light::new();
    std::thread::scope(|scope| {
        let (done, until_done) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            for subnet in 0x40_u16.. {
                of_controller.set(address(subnet));
                let more = until_done.recv_timeout(Duration::from_secs(1));
                if more != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        let _done = done;
        block_on_within(
            controller.commission(second.pairing_target(), NodeId::new(0x32), accepting()),
            STEP,
        )
        .expect("the second light is commissioned");
    });

    drop(controller);
    stop(&*node);
}
