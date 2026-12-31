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
use std::time::{Duration, Instant};

use common::ecosystem::{Ecosystem, Named, STEP, interface};
use matter_rs_engine::{AttributeId, ClusterId, ConcreteAttributePath, EndpointId, Secret, Value};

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
    let ecosystem = Ecosystem::start(Named {
        vendor_id: 0xFFF1,
        fabric_id: 0x4C,
        label: "ecosystem",
        discriminator: 0x0D01,
    });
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

    ecosystem.stop();
    drop(service);
    let _ = fs::remove_dir_all(&directory);
}
