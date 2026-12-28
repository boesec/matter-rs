//! As many groups as the controller says it keeps, on the real engine and over a network: the
//! service is the real binary in controller mode, operated through its command line, and the
//! member of the last group is a light of the engine in this process.
//!
//! A message for a group goes to port 5540, so the light listens on the Matter port. The test
//! runs only in the network of its own that the quality gate gives every test binary
//! (`scripts/own-network.sh`), and says so elsewhere.

#![cfg(all(target_os = "linux", feature = "role-controller", feature = "groups"))]

use std::fs;
use std::net::{IpAddr, Ipv6Addr, UdpSocket};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::testing::block_on_unbounded;
use matter_rs_engine::{
    Attestation, AttributeId, ClusterDescription, ClusterId, CommandId, DeviceType, DeviceTypeId,
    EndpointDescription, EndpointId, Engine as _, Event, MATTER_PORT, MemoryStorage, NetworkConfig,
    NodeIdentity, NodeRole, ProductId, Response, Running, Secret, Status, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;
use serde_json::Value as Json;

/// How many groups the controller keeps: written out, not taken from the constant.
const GROUPS: u64 = 32;
const STEP: Duration = Duration::from_secs(120);
const AGGREGATOR: EndpointId = EndpointId::new(1);
const LIGHT: EndpointId = EndpointId::new(2);
const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);

/// Whether this process is in the test network of `scripts/own-network.sh`: the address the
/// script gives its interface is one a socket can be bound to there and nowhere else.
fn in_the_test_network() -> bool {
    const TEST_NETWORK: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 1);
    UdpSocket::bind((IpAddr::V6(TEST_NETWORK), 0)).is_ok()
}

fn wait_until(what: &str, reached: impl Fn() -> bool) {
    let deadline = Instant::now() + STEP;
    while !reached() {
        assert!(Instant::now() < deadline, "{what}: not within {STEP:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// What the light did with the commands it got.
#[derive(Default)]
struct Lamp {
    on: AtomicBool,
    commands: AtomicUsize,
}

/// A light on the Matter port, with the Groups cluster on its endpoint.
struct Light {
    node: Arc<dyn Running>,
    lamp: Arc<Lamp>,
    product: Option<thread::JoinHandle<()>>,
    _engine: RsMatterEngine,
}

impl Light {
    fn start() -> Self {
        let engine = RsMatterEngine::new();
        let node: Arc<dyn Running> = Arc::from(
            block_on_within(
                engine.start(
                    NodeIdentity {
                        vendor_id: VendorId::new(0xFFF1),
                        product_id: ProductId::new(0x8001),
                        vendor_name: "matter-rs".into(),
                        product_name: "Light".into(),
                        node_label: "Light".into(),
                        serial_number: None,
                        product: Default::default(),
                        software_version: 1,
                        software_version_string: "0.0.0".into(),
                        unique_id: format!("many-groups-{}", std::process::id()),
                        setup: Secret::new(73_914_828).into(),
                        discriminator: 0x0B32,
                    },
                    NetworkConfig {
                        port: MATTER_PORT,
                        ..NetworkConfig::default()
                    },
                    Attestation::Test,
                    NodeRole::Bridge {
                        aggregator: AGGREGATOR,
                    },
                    Arc::new(MemoryStorage::new()),
                ),
                STEP,
            )
            .expect("the light starts"),
        );
        block_on_within(
            node.add_endpoint(EndpointDescription {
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
            STEP,
        )
        .expect("the light endpoint is added");
        block_on_within(node.endpoints_ready(), STEP).expect("the light is ready");
        let lamp = Arc::new(Lamp::default());
        let product = {
            let (node, lamp) = (Arc::clone(&node), Arc::clone(&lamp));
            thread::spawn(move || serve(&*node, &lamp))
        };
        Self {
            node,
            lamp,
            product: Some(product),
            _engine: engine,
        }
    }

    fn wait_for(&self, on: bool, commands: usize) {
        wait_until("the light follows the group", || {
            self.lamp.on.load(Ordering::SeqCst) == on
        });
        assert_eq!(
            self.lamp.commands.load(Ordering::SeqCst),
            commands,
            "every command is carried out once"
        );
    }
}

impl Drop for Light {
    fn drop(&mut self) {
        let _ = block_on_within(self.node.stop(), STEP);
        if let Some(product) = self.product.take() {
            let _ = product.join();
        }
    }
}

/// The product of the light: carries out `On` and `Off` until the node stops.
fn serve(node: &dyn Running, lamp: &Lamp) {
    loop {
        match block_on_unbounded(node.next_event()) {
            Ok(Event::CommandInvoked {
                correlation,
                endpoint: LIGHT,
                cluster: ON_OFF,
                command: command @ (ON | OFF),
                ..
            }) => {
                let on = command == ON;
                let _ = block_on_unbounded(node.set_attribute(
                    LIGHT,
                    ON_OFF,
                    ON_OFF_ATTRIBUTE,
                    Value::Bool(on),
                ));
                lamp.commands.fetch_add(1, Ordering::SeqCst);
                lamp.on.store(on, Ordering::SeqCst);
                let _ = block_on_unbounded(node.respond(correlation, Response::success()));
            }
            Ok(Event::CommandInvoked { correlation, .. }) => {
                let refused = Response::status(Status::UnsupportedCommand);
                let _ = block_on_unbounded(node.respond(correlation, refused));
            }
            Ok(Event::Stopped(_)) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// The running service, killed when dropped. Its log goes to a file.
struct Service {
    child: Child,
    log: PathBuf,
}

impl Service {
    /// Starts the service and waits until its controller can be operated.
    fn start(directory: &Path, log: &str) -> Self {
        let log = directory.join(log);
        let file = fs::File::create(&log).expect("create the log");
        let child = matter_rs()
            .args(["run", "--config"])
            .arg(directory.join("config.toml"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(file.try_clone().expect("a second handle")))
            .stderr(Stdio::from(file))
            .spawn()
            .expect("start matter-rs run");
        let service = Self { child, log };
        wait_until("the control socket", || {
            service.log().contains("control socket listening")
        });
        service
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn matter_rs() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_matter-rs"));
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG");
    command
}

/// Runs `matter-rs <what> --json` on the service in `directory`: whether it succeeded, and the
/// JSON it printed.
fn call(directory: &Path, what: &str, arguments: &[&str]) -> (bool, Json) {
    let output = matter_rs()
        .args([what, "--state-dir"])
        .arg(directory.join("state"))
        .arg("--json")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .expect("run matter-rs");
    let text = String::from_utf8_lossy(&output.stdout);
    // A commissioning prints a line for every step; the last one is how it ended.
    let last = text.trim().lines().last().unwrap_or_default();
    let json = serde_json::from_str(text.trim())
        .or_else(|_| serde_json::from_str(last))
        .unwrap_or_else(|error| {
            panic!(
                "{what} {arguments:?} printed no JSON ({error}): {text}{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    (output.status.success(), json)
}

fn done(directory: &Path, what: &str, arguments: &[&str]) -> Json {
    let (success, json) = call(directory, what, arguments);
    assert!(success, "{what} {arguments:?}: {json}");
    json
}

fn write_private(path: &Path, text: &str) {
    fs::write(path, text).expect("write a file");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("set the mode");
}

#[test]
fn the_controller_keeps_32_groups_and_switches_the_last_one() {
    if !in_the_test_network() {
        eprintln!("skipped: not in the test network of scripts/own-network.sh");
        return;
    }
    let directory =
        std::env::temp_dir().join(format!("matter-rs-many-groups-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("create the scratch directory");
    write_private(
        &directory.join("config.toml"),
        "mode = \"controller\"\n\n[node]\npasscode = 73914826\ndiscriminator = 2867\n\n\
         [network]\nport = 0\n\n[state]\ndir = \"state\"\n\n[bridge]\n\n\
         [controller.attestation]\naccept = [\"unknown-root\", \"certificate-expired\", \
         \"test-declaration-signer\", \"unknown-declaration-signer\"]\n\n\
         [controller.attestation.dcl]\nenabled = false\n",
    );
    let light = Light::start();
    let service = Service::start(&directory, "first.log");

    // Every group finds room, with a key of its own.
    for number in 1..=GROUPS {
        let group = done(&directory, "groups", &["create", &format!("Room {number}")]);
        assert_eq!(group["group"], number);
    }
    // One more does not, and is told so by name and number.
    let (success, refused) = call(&directory, "groups", &["create", "One too many"]);
    assert!(!success, "{refused}");
    assert_eq!(refused["error"]["code"], "too_many_groups", "{refused}");
    assert_eq!(refused["error"]["max_groups"], GROUPS, "{refused}");
    let all_there = || {
        let list = done(&directory, "groups", &["list"]);
        assert_eq!(list["max_groups"], GROUPS);
        let ids: Vec<u64> = list["groups"]
            .as_array()
            .expect("the groups")
            .iter()
            .filter_map(|group| group["group"].as_u64())
            .collect();
        assert_eq!(ids, (1..=GROUPS).collect::<Vec<_>>());
    };
    all_there();

    // The light is a member of the last group, and one command for it switches the light.
    let code = block_on_within(light.node.pairing_info(), STEP)
        .expect("the light has a pairing code")
        .qr_text;
    let code_file = directory.join("code");
    write_private(&code_file, code.expose());
    let code_file = code_file.to_str().expect("a path in UTF-8");
    done(
        &directory,
        "nodes",
        &["commission", "--code-file", code_file],
    );
    let nodes = || done(&directory, "nodes", &["list"]);
    let subscribed = || nodes()["nodes"][0]["state"] == "subscribed";
    wait_until("the light is subscribed", subscribed);
    let node = nodes()["nodes"][0]["node"].to_string();
    let last = GROUPS.to_string();
    let group = done(&directory, "groups", &["add", &last, &node, "--wait", "60"]);
    assert_eq!(
        (&group["done"], &group["pending"]),
        (&1.into(), &0.into()),
        "{group}"
    );
    let send = |command: &str| {
        let sent = done(&directory, "groups", &[command, &last]);
        assert_eq!(sent["result"], "sent", "{sent}");
    };
    send("on");
    light.wait_for(true, 1);

    // After a restart all of them are there, and the last one still has its key.
    drop(service);
    let service = Service::start(&directory, "second.log");
    all_there();
    send("off");
    light.wait_for(false, 2);
    // Every key was given to the engine again: each group can be sent to.
    for number in 1..GROUPS {
        done(&directory, "groups", &["on", &number.to_string()]);
    }
    assert!(
        !light.lamp.on.load(Ordering::SeqCst),
        "another group's command"
    );

    drop(service);
    drop(light);
    let _ = fs::remove_dir_all(&directory);
}
