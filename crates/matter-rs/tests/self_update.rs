//! The updates of the service itself on a running service: the two switches, what the command
//! line is told, and the sign of life a version on trial writes.
//!
//! The service is the real binary. There is no update helper on the machine of the tests: what
//! it would say about itself is a file the test writes, which the service is pointed to by
//! `MATTER_RS_UPDATE_STATUS`. No provider is on the network either; what a provider and an
//! image lead to is tested inside the binary on the fake engine.

#![cfg(all(unix, feature = "self-update"))]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[cfg(feature = "adapter-mqtt")]
mod common;

/// How long a step of the service may take.
const STEP: Duration = Duration::from_secs(120);
const NONCE: &str = "000102030405060708090a0b0c0d0e0f";

fn matter_rs() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_matter-rs"));
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG");
    command
}

struct Service {
    child: Child,
    directory: PathBuf,
}

/// A fresh directory for one service.
fn scratch(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "matter-rs-self-update-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

impl Service {
    /// Starts a bridge with these lines in `[self_update]` and, when there is one, this
    /// status of the update helper.
    fn start(name: &str, section: &str, helper: Option<&Value>) -> Self {
        let directory = scratch(name);
        let interface = std::env::var("MATTER_RS_TEST_INTERFACE")
            .ok()
            .filter(|interface| !interface.is_empty())
            .map_or_else(String::new, |name| format!("interface = \"{name}\"\n"));
        // Every service of this file is a node of its own on the network of the tests.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let discriminator = 0x0E00
            + (std::process::id() % 0x10) * 0x10
            + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0x10;
        let config = directory.join("config.toml");
        fs::write(
            &config,
            format!(
                "[node]\npasscode = 73914826\ndiscriminator = {discriminator}\n\
                 [network]\n{interface}port = 0\n[state]\ndir = \"state\"\n\
                 [log]\nlevel = \"debug\"\n[bridge]\n[self_update]\n{section}\n"
            ),
        )
        .expect("write the configuration");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("set the mode");
        let status = directory.join("helper-status.json");
        if let Some(helper) = helper {
            // The helper of these tests takes its offers from where this service puts
            // them, unless a test says otherwise.
            let mut helper = helper.clone();
            if helper.get("offers").is_none() {
                helper["offers"] = json!(directory.join("state/self-update"));
            }
            fs::write(&status, helper.to_string()).expect("write the status of the helper");
        }
        let log = fs::File::create(directory.join("log")).expect("create the log");
        let child = matter_rs()
            .args(["run", "--config"])
            .arg(&config)
            .env("MATTER_RS_UPDATE_STATUS", &status)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start the service");
        let service = Self { child, directory };
        service.wait_for("node is running");
        service
    }

    fn log(&self) -> String {
        fs::read_to_string(self.directory.join("log")).unwrap_or_default()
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

    fn state(&self) -> PathBuf {
        self.directory.join("state")
    }

    /// Runs `matter-rs self-update --json`: the exit code and the answer.
    fn command(&self, arguments: &[&str]) -> (Option<i32>, Value, String) {
        let output = matter_rs()
            .args(["self-update", "--json", "--state-dir"])
            .arg(self.state())
            .args(arguments)
            .env(
                "MATTER_RS_UPDATE_STATUS",
                self.directory.join("helper-status.json"),
            )
            .stdin(Stdio::null())
            .output()
            .expect("run matter-rs self-update");
        let out = String::from_utf8(output.stdout).expect("UTF-8");
        let error = String::from_utf8(output.stderr).expect("UTF-8");
        let answer = serde_json::from_str(&out)
            .unwrap_or_else(|_| panic!("no JSON on standard output: {out:?}; {error}"));
        (output.status.code(), answer, error)
    }

    fn status(&self) -> Value {
        let (code, answer, error) = self.command(&["status"]);
        assert_eq!(code, Some(0), "{answer} {error}");
        answer
    }

    /// The code a command is refused with.
    fn refused(&self, arguments: &[&str]) -> String {
        let (code, answer, error) = self.command(arguments);
        assert_eq!(code, Some(1), "{answer} {error}");
        assert!(error.starts_with("error: "), "{error}");
        answer["error"]["code"].as_str().expect("a code").to_owned()
    }

    fn stop(self) {
        let directory = self.directory.clone();
        drop(self);
        let _ = fs::remove_dir_all(directory);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn helper(more: Value) -> Value {
    let mut status = json!({ "format": 1, "enabled": true, "ready": true, "keys": [],
                             "installed": env!("CARGO_PKG_VERSION"), "failed": [] });
    for (name, value) in more.as_object().expect("an object") {
        status[name] = value.clone();
    }
    status
}

/// Nothing of an update is where the helper looks.
fn nothing_offered(state: &Path) -> bool {
    !state.join("self-update/offer.ota").exists()
}

#[test]
fn the_node_takes_updates_only_with_both_switches() {
    // The section alone: the service runs as always, says why, and refuses by name.
    let service = Service::start("no-helper", "enabled = true", None);
    service.wait_for("the node takes no updates of matter-rs");
    assert!(
        service.log().contains("helper-not-installed"),
        "{}",
        service.log()
    );
    let status = service.status();
    assert_eq!(status["enabled"], false, "{status}");
    assert_eq!(status["reason"], "helper-not-installed");
    assert_eq!(
        status["installed"]["version_string"],
        env!("CARGO_PKG_VERSION")
    );
    for arguments in [
        &["check"][..],
        &["allow"],
        &["install", "1.2.3"],
        &["cancel"],
    ] {
        assert_eq!(
            service.refused(arguments),
            "self_update_off",
            "{arguments:?}"
        );
    }
    assert!(nothing_offered(&service.state()));
    service.stop();

    // A helper that is installed and not switched on.
    let off = helper(json!({ "enabled": false }));
    let service = Service::start("helper-off", "enabled = true", Some(&off));
    let status = service.status();
    assert_eq!(status["enabled"], false, "{status}");
    assert_eq!(status["reason"], "helper-not-enabled");
    assert!(
        status["message"]
            .as_str()
            .unwrap()
            .contains("matter-rs-update enable"),
        "{status}"
    );
    assert_eq!(status["helper"]["enabled"], false);
    service.stop();

    // A helper that cannot install here.
    let unready = helper(json!({ "ready": false, "not_ready": "development build" }));
    let service = Service::start("helper-unready", "enabled = true", Some(&unready));
    let status = service.status();
    assert_eq!(status["reason"], "helper-not-ready", "{status}");
    assert!(
        status["message"]
            .as_str()
            .unwrap()
            .contains("development build")
    );
    service.stop();

    // A helper that takes its offers from another directory than this service's: a service
    // with a state directory of its own would hand its images to nobody.
    let elsewhere = helper(json!({ "offers": "/var/lib/matter-rs/self-update" }));
    let service = Service::start("other-state", "enabled = true", Some(&elsewhere));
    let status = service.status();
    assert_eq!(status["enabled"], false, "{status}");
    assert_eq!(status["reason"], "other-state-directory", "{status}");
    assert!(
        status["message"]
            .as_str()
            .unwrap()
            .contains("/var/lib/matter-rs/self-update"),
        "{status}"
    );
    assert_eq!(service.refused(&["check"]), "self_update_off");
    service.stop();

    // The helper alone: the section decides, and nothing is said about it in the log.
    let service = Service::start("no-section", "enabled = false", Some(&helper(json!({}))));
    let status = service.status();
    assert_eq!(status["enabled"], false, "{status}");
    assert_eq!(status["reason"], "not-configured");
    assert!(!service.log().contains("self-update:"), "{}", service.log());
    assert_eq!(service.refused(&["check"]), "self_update_off");
    service.stop();
}

#[test]
fn a_node_with_both_switches_answers_the_command_line() {
    let service = Service::start("on", "enabled = true", Some(&helper(json!({}))));
    service.wait_for("the node takes updates of matter-rs over Matter");
    let status = service.status();
    assert_eq!(status["enabled"], true, "{status}");
    assert_eq!(status["confirm"], "administrator");
    assert_eq!(status["state"], "idle");
    assert_eq!(status["providers"], json!([]));
    assert_eq!(status["offer"], Value::Null);
    assert_eq!(status["helper"]["ready"], true);

    // Nobody named a provider, and the confirmation is not given here.
    assert_eq!(service.refused(&["check"]), "no_provider");
    assert_eq!(service.refused(&["allow"]), "confirmation_not_local");
    assert_eq!(
        service.refused(&["install", "1.2.3"]),
        "confirmation_not_local"
    );
    let (code, answer, error) = service.command(&["cancel"]);
    assert_eq!(code, Some(0), "{answer} {error}");
    assert_eq!(answer, json!({ "cancelled": null, "window_closed": false }));

    // The text for people says the same.
    let output = matter_rs()
        .args(["self-update", "status", "--state-dir"])
        .arg(service.state())
        .output()
        .expect("run matter-rs self-update");
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).expect("UTF-8");
    assert!(text.contains("updates over Matter: on"), "{text}");
    assert!(text.contains("state: idle"), "{text}");

    // The directory of the images is the service's alone, and nothing is left of a request.
    let state = service.state();
    let mode = fs::metadata(state.join("self-update"))
        .expect("the directory")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    for file in ["self-update.request", "self-update.result"] {
        assert!(!state.join(file).exists(), "{file} is left behind");
    }
    assert!(nothing_offered(&state));
    assert!(
        !state.join("self-update/alive").exists(),
        "no version is on trial"
    );
    service.stop();

    // Confirmed here: the window opens and closes.
    let service = Service::start(
        "local",
        "enabled = true\nconfirm = \"local\"",
        Some(&helper(json!({}))),
    );
    let (code, answer, error) = service.command(&["allow", "--minutes", "5"]);
    assert_eq!(code, Some(0), "{answer} {error}");
    assert_eq!(answer["minutes"], 5);
    assert!(service.status()["allowed_until"].is_u64());
    assert_eq!(service.refused(&["install", "1.2.3"]), "unknown_offer");
    let (_, answer, _) = service.command(&["cancel"]);
    assert_eq!(answer["window_closed"], true);
    assert_eq!(service.status()["allowed_until"], Value::Null);
    service.stop();
}

#[test]
fn a_version_on_trial_tells_the_helper_that_it_is_alive() {
    // The helper installed this version and watches it: whether the node takes updates or
    // not, the answer with the nonce of the attempt is written when the node runs.
    let watching = helper(json!({
        "phase": "watching", "target": env!("CARGO_PKG_VERSION"), "nonce": NONCE,
    }));
    let service = Service::start("trial", "enabled = true", Some(&watching));
    let alive = service.state().join("self-update/alive");
    let deadline = Instant::now() + STEP;
    while !alive.exists() {
        assert!(
            Instant::now() < deadline,
            "no sign of life:\n{}",
            service.log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(&alive).expect("the sign of life"),
        format!("nonce={NONCE}\nversion={}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        fs::metadata(&alive).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!service.log().contains(NONCE), "the nonce is in the log");
    service.stop();

    // Another version is on trial: this one says nothing.
    let other = helper(json!({ "phase": "watching", "target": "99.0.0", "nonce": NONCE }));
    let service = Service::start("trial-other", "enabled = true", Some(&other));
    service.status();
    assert!(!service.state().join("self-update/alive").exists());
    service.stop();

    // A section that is off answers nobody.
    let service = Service::start("trial-off", "enabled = false", Some(&watching));
    service.status();
    assert!(!service.state().join("self-update/alive").exists());
    service.stop();
}

#[test]
fn without_a_service_the_command_says_so() {
    let directory = scratch("none");
    let output = matter_rs()
        .args(["self-update", "status", "--state-dir"])
        .arg(&directory)
        .output()
        .expect("run matter-rs self-update");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("no matter-rs service runs"), "{error}");
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(feature = "adapter-mqtt")]
mod over_mqtt {
    use rumqttc::QoS;

    use super::common::broker::start_broker;
    use super::common::client::{Session, TestClient};
    use super::*;

    /// The next message on `topic` that `wanted` takes.
    fn message(client: &TestClient, topic: &str, wanted: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + STEP;
        loop {
            let (at, payload) = client.receive(deadline).expect("a message");
            if at == topic && wanted(&payload) {
                return payload;
            }
        }
    }

    fn watcher(port: u16, name: &str) -> TestClient {
        // What an earlier run left there.
        let session = Session::default()
            .retain(
                "matter/status/update",
                QoS::AtLeastOnce,
                "{\"val\":\"old\"}",
            )
            .subscribe("matter/status/update");
        TestClient::connect(name, port, session, STEP).expect("connect")
    }

    fn adapter(port: u16) -> String {
        format!("[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n")
    }

    /// The chain from the configuration to the broker and back: what the service says of itself,
    /// and a request that the updates of the running node answer.
    #[test]
    fn the_broker_shows_the_updates_and_starts_one_only_with_the_switch() {
        const TOPIC: &str = "matter/status/update";
        const SET: &str = "matter/set/update";
        let section = "enabled = true\nconfirm = \"local\"\n";

        let port = start_broker();
        let client = watcher(port, "with");
        let service = Service::start(
            "mqtt-with",
            &format!("{section}mqtt_start = true\n{}", adapter(port)),
            Some(&helper(json!({}))),
        );
        let status: Value =
            serde_json::from_str(&message(&client, TOPIC, |text| text.contains("installed")))
                .expect("JSON");
        assert_eq!(status["val"]["enabled"], true, "{status}");
        assert_eq!(status["val"]["reason"], Value::Null);
        assert_eq!(
            status["val"]["installed"]["version_string"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(status["val"]["found"], Value::Null);
        client.publish(SET, false, "4000000000").expect("publish");
        service.wait_for("no update with this version is offered");
        assert!(nothing_offered(&service.state()));
        drop(service);

        // The helper is not there: the reason is on the broker, and nothing is subscribed.
        let port = start_broker();
        let client = watcher(port, "without");
        let service = Service::start(
            "mqtt-without",
            &format!("{section}{}commissioning_set = true\n", adapter(port)),
            None,
        );
        let status: Value =
            serde_json::from_str(&message(&client, TOPIC, |text| text.contains("installed")))
                .expect("JSON");
        assert_eq!(status["val"]["enabled"], false, "{status}");
        assert_eq!(status["val"]["reason"], "helper-not-installed");
        client.publish(SET, false, "4000000000").expect("publish");
        client
            .publish("matter/set/commissioning/window_open", false, "soon")
            .expect("publish");
        service.wait_for("matter/set/commissioning/window_open refused");
        assert!(!service.log().contains(SET), "{}", service.log());
        drop(service);

        // Switched off: what an earlier run left is gone.
        let port = start_broker();
        let client = watcher(port, "off");
        let service = Service::start(
            "mqtt-off",
            &format!("enabled = false\n{}", adapter(port)),
            None,
        );
        message(&client, TOPIC, str::is_empty);
        drop(service);
    }
}
