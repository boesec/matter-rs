//! What an ecosystem sees when a node of the controller gets another name: the bridged device
//! of its light is called differently, and it never leaves the list of parts.
//!
//! The service is the real binary in controller mode with a node in its state directory; the
//! ecosystem is the controller of the engine, in this process. They meet over the network of
//! this machine.

#![cfg(all(unix, feature = "role-controller"))]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeWrite, ClusterId, ConcreteAttributePath, ControllerEvent, ControllerIdentity,
    ControllerRunning, EndpointId, Engine as _, MemoryStorage, NetworkConfig, NodeId, NodeIdentity,
    NodeRole, PairingTarget, ProductId, Running, Secret, Status, SubscribeRequest, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;

/// The service, as the ecosystem numbers it.
const BRIDGE: NodeId = NodeId::new(0x4C);
const STEP: Duration = Duration::from_secs(120);
/// `PartsList` of the Descriptor cluster on the aggregator.
const PARTS_LIST: ConcreteAttributePath = ConcreteAttributePath::new(
    EndpointId::new(1),
    ClusterId::new(0x001D),
    AttributeId::new(0x0003),
);

/// `NodeLabel` of the Bridged Device Basic Information cluster.
fn node_label(endpoint: EndpointId) -> ConcreteAttributePath {
    ConcreteAttributePath::new(endpoint, ClusterId::new(0x0039), AttributeId::new(0x0005))
}

/// The network interface the tests of the engine use as well.
fn interface() -> Option<String> {
    std::env::var("MATTER_RS_TEST_INTERFACE")
        .ok()
        .filter(|name| !name.is_empty())
}

fn write_config(directory: &Path) -> PathBuf {
    let interface =
        interface().map_or_else(String::new, |name| format!("interface = \"{name}\"\n"));
    // A discriminator no test that runs at the same time is likely to have.
    let discriminator = 0x0C00 + std::process::id() % 0x100;
    let text = format!(
        "mode = \"controller\"\n\n\
         [node]\npasscode = 73914826\ndiscriminator = {discriminator}\n\n\
         [network]\n{interface}port = 0\n\n[state]\ndir = \"state\"\n\n\
         [log]\nlevel = \"debug\"\n\n[bridge]\n\n\
         [controller.attestation.dcl]\nenabled = false\n"
    );
    let path = directory.join("config.toml");
    fs::write(&path, text).expect("write the configuration");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("set the mode");
    path
}

/// The running service, killed when dropped. Its log goes to a file.
struct Service {
    child: Child,
    log: PathBuf,
}

impl Service {
    /// Starts the service and waits until its controller can be operated.
    fn start(config: &Path, log: PathBuf) -> Self {
        let file = fs::File::create(&log).expect("create the log");
        let child = Command::new(env!("CARGO_BIN_EXE_matter-rs"))
            .env_remove("MATTER_RS_CONFIG")
            .env_remove("RUST_LOG")
            .args(["run", "--config"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file.try_clone().expect("a second handle")))
            .stderr(Stdio::from(file))
            .spawn()
            .expect("start matter-rs run");
        let service = Self { child, log };
        service.wait_for("control socket listening");
        service
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + STEP;
        while !self.log().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in the log:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs a command of `matter-rs nodes` on the service.
fn nodes(directory: &Path, arguments: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_matter-rs"))
        .env_remove("MATTER_RS_CONFIG")
        .args(["nodes", "--state-dir"])
        .arg(directory.join("state"))
        .args(arguments)
        .output()
        .expect("run matter-rs nodes");
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The QR text of the service's configuration.
fn qr_text(config: &Path) -> Secret<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_matter-rs"))
        .arg("pairing-info")
        .arg(config)
        .output()
        .expect("run pairing-info");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let code = text
        .lines()
        .find_map(|line| line.strip_prefix("qr code text:"))
        .expect("the QR text is printed");
    Secret::new(code.trim().to_owned())
}

/// A Matter controller that has nothing to do with the service: an ecosystem.
struct Ecosystem {
    node: Box<dyn Running>,
    controller: Box<dyn ControllerRunning>,
    /// Stops the node when it is dropped.
    _engine: RsMatterEngine,
}

impl Ecosystem {
    fn start() -> Self {
        let engine = RsMatterEngine::new();
        let node = block_on_within(
            engine.start(
                NodeIdentity {
                    vendor_id: VendorId::new(0xFFF1),
                    product_id: ProductId::new(0x8001),
                    vendor_name: "matter-rs".into(),
                    product_name: "Ecosystem".into(),
                    node_label: "Ecosystem".into(),
                    serial_number: None,
                    product: Default::default(),
                    software_version: 1,
                    software_version_string: "0.0.0".into(),
                    unique_id: format!("ecosystem-{}", std::process::id()),
                    setup: Secret::new(73_914_827).into(),
                    discriminator: 0x0D01,
                },
                NetworkConfig {
                    interface: interface(),
                    port: 0,
                    ..NetworkConfig::default()
                },
                Attestation::Test,
                NodeRole::Bridge {
                    aggregator: EndpointId::new(1),
                },
                Arc::new(MemoryStorage::new()),
            ),
            STEP,
        )
        .expect("the ecosystem's node starts");
        let controller = block_on_within(
            engine.controller().expect("a controller").start_controller(
                ControllerIdentity {
                    fabric_id: 0x4C,
                    node_id: NodeId::new(0x0001_B66A),
                    vendor_id: VendorId::new(0xFFF1),
                    fabric_label: "ecosystem".into(),
                },
                AttestationTrust {
                    built_in_roots: false,
                    additional_roots: Vec::new(),
                },
            ),
            STEP,
        )
        .expect("the controller starts");
        Self {
            node,
            controller,
            _engine: engine,
        }
    }

    fn commission(&self, code: Secret<String>) {
        block_on_within(
            self.controller.commission(
                PairingTarget::Code(code),
                BRIDGE,
                AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
            ),
            STEP,
        )
        .expect("the service is commissioned");
    }

    fn read(&self, path: ConcreteAttributePath) -> Value {
        let reports = block_on_within(self.controller.read(BRIDGE, vec![path.into()]), STEP)
            .expect("the service answers");
        reports[0].value().expect("a value").clone()
    }

    fn write(&self, path: ConcreteAttributePath, value: Value) {
        let writes = vec![AttributeWrite::new(path, value)];
        let results = block_on_within(self.controller.write(BRIDGE, writes, None), STEP)
            .expect("the service answers");
        assert_eq!(results[0].status.status(), Some(Status::Success));
    }

    fn subscribe(&self, paths: &[ConcreteAttributePath]) {
        block_on_within(
            self.controller.subscribe(
                BRIDGE,
                SubscribeRequest {
                    attributes: paths.iter().map(|path| (*path).into()).collect(),
                    events: vec![],
                    min_interval: Duration::ZERO,
                    max_interval: Duration::from_secs(600),
                    event_min: None,
                    keep_subscriptions: false,
                },
            ),
            STEP,
        )
        .expect("the service accepts the subscription");
    }

    /// Everything that is reported up to and with the first report of `path`.
    fn reported_until(&self, path: ConcreteAttributePath) -> Vec<(ConcreteAttributePath, Value)> {
        let mut reported = Vec::new();
        while !reported.iter().any(|(of, _)| *of == path) {
            let event =
                block_on_within(self.controller.next_event(), STEP).expect("the controller runs");
            match event {
                ControllerEvent::Report { attributes, .. } => {
                    reported.extend(attributes.iter().map(|report| {
                        let value = report
                            .value()
                            .unwrap_or_else(|| panic!("a status instead of a value: {report:?}"));
                        (report.path, value.clone())
                    }));
                }
                ControllerEvent::SubscriptionLost { .. } => panic!("lost: {event:?}"),
                _ => {}
            }
        }
        reported
    }
}

fn text(text: &str) -> Value {
    Value::Utf8(text.to_owned())
}

#[test]
fn another_name_of_a_node_is_reported_while_its_bridged_devices_stay() {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-node-names-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("create the scratch directory");
    let config = write_config(&directory);
    // Two nodes, each with a light the device has no name for.
    let known = common::nodes::seed(
        &directory.join("state"),
        &[("Hall", ["", ""]), ("Attic", ["", ""])],
    );
    let ids: Vec<String> = known.iter().map(u64::to_string).collect();
    let service = Service::start(&config, directory.join("first.log"));
    let ecosystem = Ecosystem::start();
    ecosystem.commission(qr_text(&config));
    // One after the other, so that the endpoints are known: 2 and 3.
    for (number, id) in ids.iter().enumerate() {
        nodes(&directory, &["expose", id, "--bridge", "1"]);
        let deadline = Instant::now() + STEP;
        while !matches!(ecosystem.read(PARTS_LIST), Value::List(parts) if parts.len() == number + 1)
        {
            assert!(Instant::now() < deadline, "{}", service.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let [hall, attic] = [2, 3].map(|endpoint| node_label(EndpointId::new(endpoint)));
    ecosystem.subscribe(&[PARTS_LIST, hall, attic]);
    let mut first = ecosystem.reported_until(attic);
    first.sort_by_key(|(path, _)| path.endpoint);
    assert_eq!(first[1..], [(hall, text("Hall")), (attic, text("Attic"))]);
    assert_eq!(first[0].0, PARTS_LIST);
    let listed = first[0].1.clone();
    assert!(
        matches!(&listed, Value::List(listed) if listed.len() == 2),
        "{listed:?}"
    );

    // The name is all that is reported: the list of parts did not change on the way.
    nodes(&directory, &["label", &ids[0], "Hallway"]);
    assert_eq!(ecosystem.reported_until(hall), [(hall, text("Hallway"))]);

    // The ecosystem gives the second one a name of its own. That one stays whatever the node is
    // called; the first node's next name shows that nothing about it was reported.
    ecosystem.write(attic, text("Reading lamp"));
    assert_eq!(
        ecosystem.reported_until(attic),
        [(attic, text("Reading lamp"))]
    );
    nodes(&directory, &["label", &ids[1], "Loft"]);
    nodes(&directory, &["label", &ids[0], "Entrance"]);
    assert_eq!(ecosystem.reported_until(hall), [(hall, text("Entrance"))]);
    assert_eq!(ecosystem.read(attic), text("Reading lamp"));
    assert_eq!(ecosystem.read(PARTS_LIST), listed);

    // Both names survive a restart.
    drop(service);
    let service = Service::start(&config, directory.join("second.log"));
    service.wait_for("node answers controllers");
    assert_eq!(ecosystem.read(hall), text("Entrance"));
    assert_eq!(ecosystem.read(attic), text("Reading lamp"));
    assert_eq!(ecosystem.read(PARTS_LIST), listed);

    let _ = block_on_within(ecosystem.controller.stop(), STEP);
    let _ = block_on_within(ecosystem.node.stop(), STEP);
    drop(service);
    let _ = fs::remove_dir_all(&directory);
}
