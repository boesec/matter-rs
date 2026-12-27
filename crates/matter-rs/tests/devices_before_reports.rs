//! What a subscriber sees of the service when it restarts: the first report after the restart
//! lists every configured device, however long the service took to add them.
//!
//! The service is the real binary with an MQTT adapter whose broker does not answer; the
//! subscriber is the controller of the engine, in this process. They meet over the network of
//! this machine.

#![cfg(all(unix, feature = "role-controller", feature = "adapter-mqtt"))]

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeReport, ClusterId, ConcreteAttributePath, ControllerEvent, ControllerIdentity,
    ControllerRunning, EndpointId, Engine as _, MemoryStorage, NetworkConfig, NodeId, NodeIdentity,
    NodeRole, PairingTarget, ProductId, Secret, SubscribeRequest, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;

const DEVICES: usize = 200;
const NODE: NodeId = NodeId::new(0x28);
const STEP: Duration = Duration::from_secs(120);
/// `PartsList` of the Descriptor cluster on the aggregator.
const PARTS_LIST: ConcreteAttributePath = ConcreteAttributePath::new(
    EndpointId::new(1),
    ClusterId::new(0x001D),
    AttributeId::new(0x0003),
);

/// The network interface the tests of the engine use as well.
fn interface() -> Option<String> {
    std::env::var("MATTER_RS_TEST_INTERFACE")
        .ok()
        .filter(|name| !name.is_empty())
}

/// A discriminator no test that runs at the same time is likely to have.
fn discriminator() -> u16 {
    0x0E00 + u16::try_from(std::process::id() % 0x100).unwrap_or(0)
}

fn write_config(directory: &Path) -> PathBuf {
    let interface =
        interface().map_or_else(String::new, |name| format!("interface = \"{name}\"\n"));
    let mut text = format!(
        "[node]\npasscode = 73914826\ndiscriminator = {}\n\n\
         [network]\n{interface}port = 0\n\n[state]\ndir = \"state\"\n\n\
         [log]\nlevel = \"info\"\n\n[bridge]\n\n\
         [adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n",
        discriminator()
    );
    for number in 0..DEVICES {
        let _ = write!(
            text,
            "\n[devices.lamp{number}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"lights/{number}\" }}\n"
        );
    }
    let path = directory.join("config.toml");
    fs::write(&path, text).expect("write the configuration");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("set the mode");
    path
}

/// The running service, killed when dropped. Its log goes to a file.
struct Service(Child);

impl Service {
    fn start(config: &Path, log: &Path) -> Self {
        let log = fs::File::create(log).expect("create the log");
        Self(
            Command::new(env!("CARGO_BIN_EXE_matter-rs"))
                .env_remove("MATTER_RS_CONFIG")
                .env_remove("RUST_LOG")
                .args(["run", "--config"])
                .arg(config)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone().expect("a second handle")))
                .stderr(Stdio::from(log))
                .spawn()
                .expect("start matter-rs run"),
        )
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_line(log: &Path, needle: &str) {
    let deadline = Instant::now() + STEP;
    loop {
        let text = fs::read_to_string(log).unwrap_or_default();
        if text.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no {needle:?} in the log:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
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

/// How many devices a report of the list of parts names; `None` for another report.
fn listed(report: &AttributeReport) -> Option<usize> {
    if report.path != PARTS_LIST {
        return None;
    }
    match report.value() {
        Some(Value::List(parts)) => Some(parts.len()),
        other => panic!("the list of parts is {other:?}"),
    }
}

/// The next list of parts that is reported.
fn next_list(controller: &dyn ControllerRunning) -> usize {
    loop {
        let event = block_on_within(controller.next_event(), STEP).expect("the controller runs");
        if let ControllerEvent::Report { attributes, .. } = event
            && let Some(listed) = attributes.iter().find_map(listed)
        {
            return listed;
        }
    }
}

#[test]
fn the_first_report_after_a_restart_lists_every_configured_device() {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-devices-first-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("create the scratch directory");
    let config = write_config(&directory);
    let log = directory.join("first.log");
    let service = Service::start(&config, &log);
    wait_for_line(&log, "node is running");
    wait_for_line(
        &log,
        &format!("device lamp{} (1 part(s)) added", DEVICES - 1),
    );

    let engine = RsMatterEngine::new();
    let node = block_on_within(
        engine.start(
            NodeIdentity {
                vendor_id: VendorId::new(0xFFF1),
                product_id: ProductId::new(0x8001),
                vendor_name: "matter-rs".into(),
                product_name: "Subscriber".into(),
                node_label: "Subscriber".into(),
                serial_number: None,
                product: Default::default(),
                software_version: 1,
                software_version_string: "0.0.0".into(),
                unique_id: format!("subscriber-{}", std::process::id()),
                setup: Secret::new(73_914_827).into(),
                discriminator: 0x0D00,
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
    .expect("the subscriber's node starts");
    let controller = block_on_within(
        engine.controller().expect("a controller").start_controller(
            ControllerIdentity {
                fabric_id: 0x28,
                node_id: NodeId::new(0x0001_B669),
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: "subscriber".into(),
            },
            AttestationTrust {
                built_in_roots: false,
                additional_roots: Vec::new(),
            },
        ),
        STEP,
    )
    .expect("the controller starts");
    block_on_within(
        controller.commission(
            PairingTarget::Code(qr_text(&config)),
            NODE,
            AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
        ),
        STEP,
    )
    .expect("the service is commissioned");
    block_on_within(
        controller.subscribe(
            NODE,
            SubscribeRequest {
                attributes: vec![PARTS_LIST.into()],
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
    assert_eq!(next_list(&*controller), DEVICES, "before the restart");
    // The service stores the subscription once it has accepted it, after the answer is out.
    let stored =
        matter_rs_engine::DirectoryStorage::file_name("engine/rsmatter/2048").expect("a valid key");
    let deadline = Instant::now() + STEP;
    while !directory.join("state").join(&stored).exists() {
        assert!(Instant::now() < deadline, "the subscription is not stored");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(service);
    let log = directory.join("second.log");
    let service = Service::start(&config, &log);
    assert_eq!(
        next_list(&*controller),
        DEVICES,
        "the first report after the restart; log:\n{}",
        fs::read_to_string(&log).unwrap_or_default()
    );
    // Not by luck: the node was silent until they were all there. Endpoint 0 and the
    // aggregator count as well.
    wait_for_line(
        &log,
        &format!("node answers controllers with {} endpoint(s)", DEVICES + 2),
    );

    drop(service);
    let _ = block_on_within(controller.stop(), STEP);
    let _ = block_on_within(node.stop(), STEP);
    let _ = fs::remove_dir_all(&directory);
}
