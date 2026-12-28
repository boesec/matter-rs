//! One command for a group over a network, through the engine facade only: a controller of
//! this engine sends it by IPv6 multicast, and a light of this engine that listens on the
//! Matter port, with the group's address joined on its own socket, carries it out. Nothing
//! stands between the two but the interface.
//!
//! A message for a group always goes to port 5540, and one host has that port once. So this
//! binary has one light; the controller suite in the crate has several, on ports of their
//! own, with a relay in front of them. The test sends multicast and binds the Matter port:
//! it runs only in the network of its own that the quality gate gives every test binary
//! (`scripts/own-network.sh`), and says so elsewhere.

#![cfg(target_os = "linux")]

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::join_group_over_the_wire;
use matter_rs_engine::testing::block_on_unbounded;
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    ClusterDescription, ClusterId, CommandId, ControllerIdentity, ControllerRunning, DeviceType,
    DeviceTypeId, EndpointDescription, EndpointId, Engine, Event, GROUP_KEY_LEN, GroupCommand,
    GroupId, GroupKey, MATTER_PORT, MemoryStorage, NetworkConfig, NodeId, NodeIdentity, NodeRole,
    PairingTarget, ProductId, Response, Running, Secret, Status, Storage, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;

const AGGREGATOR: EndpointId = EndpointId::new(1);
const LIGHT: EndpointId = EndpointId::new(2);
const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);
const NODE: NodeId = NodeId::new(0x51);
const GROUP: GroupId = GroupId::new(0x0E01);

/// How long one request may take, and how long a light may take to follow.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Whether this process is in the test network of `scripts/own-network.sh`, which is known
/// by the address the script gives its interface.
fn in_the_test_network() -> bool {
    const TEST_NETWORK: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 1);
    if_addrs::get_if_addrs().is_ok_and(|interfaces| {
        interfaces
            .iter()
            .any(|interface| interface.ip() == std::net::IpAddr::V6(TEST_NETWORK))
    })
}

fn identity(name: &str, discriminator: u16) -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: name.into(),
        node_label: name.into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.0.0".into(),
        unique_id: format!("{name}-{}", std::process::id()),
        // The test vector of the Matter specification.
        setup: Secret::new(20_202_021_u32).into(),
        discriminator,
    }
}

fn start(
    engine: &RsMatterEngine,
    name: &str,
    port: u16,
    storage: Arc<dyn Storage>,
) -> Arc<dyn Running> {
    let node = block_on_within(
        engine.start(
            identity(name, if port == 0 { 0x0A01 } else { 0x0A02 }),
            NetworkConfig {
                port,
                ..NetworkConfig::default()
            },
            Attestation::Test,
            NodeRole::Bridge {
                aggregator: AGGREGATOR,
            },
            storage,
        ),
        TIMEOUT,
    )
    .expect("the node starts");
    Arc::from(node)
}

/// What the light did with the commands it got.
#[derive(Default)]
struct Lamp {
    on: AtomicBool,
    commands: AtomicUsize,
}

/// The product of the light: carries out `On` and `Off` until the node stops.
fn serve(node: &dyn Running, lamp: &Lamp) {
    loop {
        match block_on_unbounded(node.next_event()) {
            Ok(Event::CommandInvoked {
                correlation,
                endpoint,
                cluster,
                command,
                ..
            }) => {
                let target = match command {
                    OFF => Some(false),
                    ON => Some(true),
                    _ => None,
                }
                .filter(|_| endpoint == LIGHT && cluster == ON_OFF);
                let response = match target {
                    Some(on) => {
                        let _ = block_on_unbounded(node.set_attribute(
                            LIGHT,
                            ON_OFF,
                            ON_OFF_ATTRIBUTE,
                            Value::Bool(on),
                        ));
                        lamp.on.store(on, Ordering::SeqCst);
                        lamp.commands.fetch_add(1, Ordering::SeqCst);
                        Response::success()
                    }
                    None => Response::status(Status::UnsupportedCommand),
                };
                let _ = block_on_unbounded(node.respond(correlation, response));
            }
            Ok(Event::Stopped(_)) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

fn wait_until(what: &str, reached: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !reached() {
        assert!(Instant::now() < deadline, "{what}: not within {TIMEOUT:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn start_controller(engine: &RsMatterEngine) -> Box<dyn ControllerRunning> {
    block_on_within(
        engine
            .controller()
            .expect("the engine has a controller")
            .start_controller(
                ControllerIdentity {
                    fabric_id: 0xE1,
                    node_id: NodeId::new(0xE2),
                    vendor_id: VendorId::new(0xFFF1),
                    fabric_label: String::from("groups"),
                },
                AttestationTrust::default(),
            ),
        TIMEOUT,
    )
    .expect("the controller starts")
}

#[test]
fn a_group_command_reaches_a_light_on_the_matter_port_also_after_a_restart() {
    if !in_the_test_network() {
        eprintln!("skipped: not in the test network of scripts/own-network.sh");
        return;
    }
    // The light: on the Matter port, with the Groups cluster on its endpoint.
    let light_engine = RsMatterEngine::new();
    let light = start(
        &light_engine,
        "light",
        MATTER_PORT,
        Arc::new(MemoryStorage::new()),
    );
    block_on_within(
        light.add_endpoint(EndpointDescription {
            id: LIGHT,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x0100),
                revision: 3,
            }],
            clusters: vec![ClusterDescription {
                id: ON_OFF,
                revision: 6,
                feature_map: 0,
                attributes: vec![ON_OFF_ATTRIBUTE],
                accepted_commands: vec![OFF, ON],
                generated_commands: vec![],
                events: vec![],
                manage_writes: vec![],
            }],
            parent: Some(AGGREGATOR),
            initial_values: vec![(ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(false))],
            tags: vec![],
            groups: true,
        }),
        TIMEOUT,
    )
    .expect("the light endpoint is added");
    block_on_within(light.endpoints_ready(), TIMEOUT).expect("the light is ready");
    let lamp = Arc::new(Lamp::default());
    let product = {
        let (light, lamp) = (Arc::clone(&light), Arc::clone(&lamp));
        thread::spawn(move || serve(&*light, &lamp))
    };
    let code = block_on_within(light.pairing_info(), TIMEOUT)
        .expect("the light has a pairing code")
        .qr_text;

    // The controller: on a port of its own, on a storage that outlasts its node.
    let engine = RsMatterEngine::new();
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let node = start(&engine, "controller", 0, Arc::clone(&storage));
    let controller = start_controller(&engine);
    block_on_within(
        controller.commission(
            PairingTarget::Code(code),
            NODE,
            AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
        ),
        TIMEOUT,
    )
    .expect("the light is commissioned");
    let key = GroupKey {
        key_set: 0x0E5E,
        epoch_key: Secret::new([0xE5; GROUP_KEY_LEN]),
        epoch_start: 1,
    };
    join_group_over_the_wire(TIMEOUT, &*controller, NODE, LIGHT, GROUP, &key);
    block_on_within(controller.set_group_key(GROUP, key), TIMEOUT).expect("the key is taken");
    let send = |controller: &dyn ControllerRunning, command: CommandId| {
        block_on_within(
            controller.invoke_group(GROUP, GroupCommand::new(ON_OFF, command), Value::Null),
            TIMEOUT,
        )
        .expect("the command is sent");
    };

    send(&*controller, ON);
    wait_until("the light turns on", || lamp.on.load(Ordering::SeqCst));
    assert_eq!(lamp.commands.load(Ordering::SeqCst), 1);

    // The controller's node starts again on its storage. The key is there, and the light
    // takes the first message of the new run: its counter is beyond those of the last run.
    block_on_within(node.stop(), TIMEOUT).expect("the controller's node stops");
    let node = start(&engine, "controller", 0, storage);
    let controller = start_controller(&engine);
    send(&*controller, OFF);
    wait_until("the light turns off", || !lamp.on.load(Ordering::SeqCst));
    assert_eq!(
        lamp.commands.load(Ordering::SeqCst),
        2,
        "every command is carried out once"
    );

    block_on_within(node.stop(), TIMEOUT).expect("the controller's node stops");
    block_on_within(light.stop(), TIMEOUT).expect("the light stops");
    product.join().expect("the light's product ends");
}
