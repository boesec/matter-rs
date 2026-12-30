//! Runs `matter-rs run` as a real process: start-up, the log it writes, start-up errors and the
//! clean stop on a signal.
//!
//! Every test uses its own state directory, and every node listens on a UDP port the system
//! assigns (`port = 0`), so the tests run in parallel, also next to another run of the suite.
//! No test names a fixed port: a test that needs a port taken binds port 0 first and uses what
//! the system gave it. The nodes listen on IPv4 only, which every CI runner has.

mod common;

use std::fs;
use std::io::{BufRead as _, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_matter-rs");
/// How long a debug build may take from start to the ready line.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a stop may take; the stop timeout of the systemd unit.
#[cfg_attr(not(unix), allow(dead_code))]
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
/// The line the service logs when the node is reachable.
const READY: &str = "node is running";
/// A valid passcode that is neither a test passcode nor a trivial one.
const PASSCODE: u32 = 73_914_826;

/// A fresh, empty scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-service-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

/// Writes a configuration with the bridge role, a plain passcode, a Matter port the system
/// assigns and the state directory next to it, readable by its owner only.
fn write_config(directory: &Path, format: &str, level: &str) -> PathBuf {
    write_config_on_port(directory, 0, format, level)
}

/// [`write_config`] with the given Matter port.
fn write_config_on_port(directory: &Path, port: u16, format: &str, level: &str) -> PathBuf {
    write_config_with_log(
        directory,
        port,
        &format!("level = \"{level}\"\nformat = \"{format}\"\n"),
    )
}

/// Whether the tests of this file run their services in controller mode: with
/// `MATTER_RS_TEST_MODE=controller` in the environment of a build that has the controller.
/// Controller mode is the bridge and more, so every scenario here has to pass in it as it
/// does in bridge mode; the quality gate runs the file both ways.
fn controller_mode() -> bool {
    cfg!(feature = "role-controller")
        && std::env::var("MATTER_RS_TEST_MODE").as_deref() == Ok("controller")
}

/// What a configuration of these tests begins with, and what it has before its `[bridge]`
/// section: nothing in bridge mode; in controller mode the mode and a controller that
/// fetches no trust roots, so that no test talks to the public ledger.
fn mode_lines() -> (&'static str, &'static str) {
    if controller_mode() {
        (
            "mode = \"controller\"\n\n",
            "[controller.attestation.dcl]\nenabled = false\n\n",
        )
    } else {
        ("", "")
    }
}

/// A configuration with the given Matter port and the given lines of the `[log]` section.
fn write_config_with_log(directory: &Path, port: u16, log: &str) -> PathBuf {
    let path = directory.join("config.toml");
    let (mode, controller) = mode_lines();
    let text = format!(
        "{mode}[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n\
         [network]\nipv4 = true\nipv6 = false\nport = {port}\n\n\
         [state]\ndir = \"state\"\n\n\
         [log]\n{log}\n\
         {controller}[bridge]\n"
    );
    write_private(&path, &text);
    path
}

fn write_private(path: &Path, text: &str) {
    fs::write(path, text).expect("write the configuration");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// Where the system bus of these tests is: nowhere. The Bluetooth service and the network
/// service of the machine the tests run on are reached over that bus, and no test here may
/// reach them, whatever its configuration switches on.
const NO_SYSTEM_BUS: &str = "unix:path=/nonexistent/matter-rs-tests/no-system-bus";

/// The binary with a predictable environment, and without the system bus of this machine.
fn matter_rs() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG")
        .env("DBUS_SYSTEM_BUS_ADDRESS", NO_SYSTEM_BUS);
    command
}

/// The output lines of a running service, standard output and standard error together.
#[derive(Default)]
struct Lines {
    lines: Mutex<(Vec<String>, usize)>,
    changed: Condvar,
}

impl Lines {
    fn push(&self, line: Option<String>) {
        let mut guard = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        match line {
            Some(line) => guard.0.push(line),
            None => guard.1 += 1,
        }
        self.changed.notify_all();
    }

    fn snapshot(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }
}

/// A running `matter-rs run`.
struct Service {
    child: Child,
    output: Arc<Lines>,
    readers: Vec<thread::JoinHandle<()>>,
}

impl Service {
    fn start(config: &Path) -> Self {
        Self::start_with_env(config, &[])
    }

    /// [`start`](Self::start) with further variables in the environment of the service.
    fn start_with_env(config: &Path, environment: &[(&str, &str)]) -> Self {
        let mut child = matter_rs()
            .envs(environment.iter().copied())
            .arg("run")
            .arg("--config")
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start matter-rs run");
        let output = Arc::new(Lines::default());
        let stdout: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let stderr: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        let readers = [stdout, stderr]
            .into_iter()
            .map(|stream| {
                let output = Arc::clone(&output);
                thread::spawn(move || {
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        output.push(Some(line));
                    }
                    output.push(None);
                })
            })
            .collect();
        Self {
            child,
            output,
            readers,
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn describe(&self) -> String {
        self.output.snapshot().join("\n")
    }

    /// Waits until a line contains `needle`; panics with the output when it does not appear
    /// in time or the output ends first.
    fn wait_for(&self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .output
            .lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(line) = guard.0.iter().find(|line| line.contains(needle)) {
                return line.clone();
            }
            let now = Instant::now();
            assert!(
                guard.1 < 2 && now < deadline,
                "{needle:?} did not appear; output:\n{}",
                guard.0.join("\n")
            );
            guard = self
                .output
                .changed
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits until `count` lines contain every one of `needles` and returns the last of
    /// them; panics with the output when that does not happen in time or the output ends
    /// first.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn wait_for_lines(&self, needles: &[&str], count: usize, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .output
            .lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            let matching = guard
                .0
                .iter()
                .filter(|line| needles.iter().all(|needle| line.contains(needle)))
                .nth(count - 1);
            if let Some(line) = matching {
                return line.clone();
            }
            let now = Instant::now();
            assert!(
                guard.1 < 2 && now < deadline,
                "{needles:?} did not appear {count} time(s); output:\n{}",
                guard.0.join("\n")
            );
            guard = self
                .output
                .changed
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits for the process to exit within `timeout` and returns its status and output.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn wait_exit(mut self, timeout: Duration) -> (ExitStatus, Vec<String>, Duration) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the process") {
                for reader in self.readers.drain(..) {
                    reader.join().expect("the output reader");
                }
                return (status, self.output.snapshot(), started.elapsed());
            }
            if started.elapsed() > timeout {
                let _ = self.child.kill();
                panic!(
                    "matter-rs did not exit within {timeout:?}; output:\n{}",
                    self.describe()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the process and returns its output.
    fn kill(mut self) -> Vec<String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            reader.join().expect("the output reader");
        }
        self.output.snapshot()
    }

    #[cfg(unix)]
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -{name} failed");
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs a short command of the binary and returns its exit code and output.
fn run_once(command: &mut Command) -> (Option<i32>, String) {
    let output = command.output().expect("run matter-rs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), text.replace("\r\n", "\n"))
}

/// The manual pairing code and the QR text of a configuration, from `pairing-info`.
fn pairing_codes(config: &Path) -> (String, String) {
    let (code, text) = run_once(matter_rs().arg("pairing-info").arg(config));
    assert_eq!(code, Some(0), "{text}");
    let value = |prefix: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("{prefix:?} missing in {text}"))
            .trim()
            .to_owned()
    };
    (value("manual pairing code:"), value("qr code text:"))
}

/// The unique id the service keeps in the state directory.
fn stored_unique_id(state: &Path) -> Option<Vec<u8>> {
    use matter_rs_engine::Storage as _;
    matter_rs_engine::DirectoryStorage::open(state)
        .expect("open the state directory")
        .load("service/unique-id")
        .expect("read the unique id")
}

#[cfg(unix)]
#[test]
fn run_starts_and_stops_on_signal() {
    let directory = scratch("signal");
    let config = write_config(&directory, "text", "info");

    for signal in ["TERM", "INT"] {
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("matter-rs pairing-info", START_TIMEOUT);
        if controller_mode() {
            // The run in controller mode is one: the same scenario, with the controller up.
            service.wait_for("controller started", START_TIMEOUT);
        }
        service.signal(signal);
        let (status, lines, elapsed) = service.wait_exit(STOP_TIMEOUT);
        let output = lines.join("\n");
        assert_eq!(
            output.contains("controller stopped"),
            controller_mode(),
            "SIG{signal}: {output}"
        );
        assert_eq!(status.code(), Some(0), "SIG{signal}: {output}");
        assert!(elapsed < STOP_TIMEOUT, "SIG{signal}: took {elapsed:?}");
        for expected in [
            format!("stop signal received, shutting down signal=\"SIG{signal}\""),
            String::from("node stopped"),
            String::from("matter-rs stopped"),
        ] {
            assert!(
                output.contains(&expected),
                "{expected:?} missing:\n{output}"
            );
        }
    }
}

/// The Matter port a running service logs in its ready line (text log format).
fn logged_port(service: &Service) -> u16 {
    let line = service.wait_for(READY, START_TIMEOUT);
    line.split_whitespace()
        .find_map(|word| word.strip_prefix("port="))
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("no port in {line:?}"))
}

/// `port = 0` asks the system for a port: the service logs the port it got once, in its ready
/// line, the engine names the same port, and the port is bound while the node runs.
#[test]
fn run_on_port_zero_logs_the_bound_port() {
    let directory = scratch("port-zero");
    let config = write_config(&directory, "text", "info");
    let service = Service::start(&config);
    let port = logged_port(&service);
    assert_ne!(port, 0);
    let taken = std::net::UdpSocket::bind(("0.0.0.0", port));
    assert!(
        taken.is_err(),
        "the logged port {port} is not bound:\n{}",
        service.output.snapshot().join("\n")
    );
    let output = service.kill();
    let ready: Vec<&String> = output.iter().filter(|line| line.contains(READY)).collect();
    assert_eq!(ready.len(), 1, "{output:#?}");
    let engine_line = output
        .iter()
        .find(|line| line.contains("node started on interface"))
        .unwrap_or_else(|| panic!("no engine start line:\n{output:#?}"));
    assert!(
        engine_line.contains(&format!("port {port},")),
        "{engine_line}"
    );
}

/// What the service says about a bridge that nothing can put a device on.
const NO_SOURCE: &str = "the bridge has no source of devices";

/// A bridge-mode configuration, whatever mode the other scenarios run in, with `extra`
/// appended.
fn bridge_config(directory: &Path, extra: &str) -> PathBuf {
    let path = directory.join("config.toml");
    let text = format!(
        "[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n\
         [network]\nipv4 = true\nipv6 = false\nport = 0\n\n\
         [state]\ndir = \"state\"\n\n\
         [bridge]\n{extra}"
    );
    write_private(&path, &text);
    path
}

#[test]
fn a_bridge_without_a_source_of_devices_starts_and_says_so_once() {
    let directory = scratch("no-source");
    let config = bridge_config(&directory, "");
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    let output = service.kill();
    let said: Vec<&String> = output
        .iter()
        .filter(|line| line.contains(NO_SOURCE))
        .collect();
    assert_eq!(said.len(), 1, "{}", output.join("\n"));
    assert!(said[0].contains("WARN"), "{}", said[0]);
    let reason = if cfg!(any(feature = "adapter-mqtt", feature = "adapter-process")) {
        "no adapter is configured"
    } else {
        "this build contains no adapter"
    };
    assert!(said[0].contains(reason), "{}", said[0]);
}

/// The hint comes before the ready line, so that its absence shows once that is there.
#[cfg(feature = "adapter-mqtt")]
#[test]
fn a_bridge_with_an_adapter_says_nothing_about_its_source() {
    let directory = scratch("with-source");
    // No broker listens there: the adapter is configured, which is what counts.
    let config = bridge_config(
        &directory,
        "\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n",
    );
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    let output = service.kill().join("\n");
    assert!(!output.contains(NO_SOURCE), "{output}");
}

#[test]
fn run_keeps_the_unique_id_across_restarts() {
    let directory = scratch("unique-id");
    let config = write_config(&directory, "text", "info");
    let state = directory.join("state");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.kill();
        ids.push(stored_unique_id(&state).expect("the service stores a unique id"));
    }
    assert_eq!(ids[0].len(), 32, "{:?}", String::from_utf8_lossy(&ids[0]));
    assert_eq!(ids[0], ids[1]);
}

#[cfg(unix)]
#[test]
fn run_exits_1_on_a_second_signal() {
    let directory = scratch("second-signal");
    let config = write_config(&directory, "text", "info");
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    service.signal("TERM");
    // The engine keeps the node running for half a second while it shuts down; the second
    // signal arrives in that time.
    service.wait_for("shutting down", STOP_TIMEOUT);
    service.signal("TERM");
    let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
    let output = lines.join("\n");
    assert_eq!(status.code(), Some(1), "{output}");
    assert!(output.contains("second stop signal"), "{output}");
}

#[test]
fn run_reports_startup_errors() {
    let directory = scratch("startup-errors");

    // An invalid configuration: the errors as `validate` prints them, exit 1.
    let invalid = directory.join("invalid.toml");
    write_private(
        &invalid,
        "[node]\npasscode = 11111111\ndiscriminator = 5000\n",
    );
    let (code, text) = run_once(matter_rs().arg("run").arg("--config").arg(&invalid));
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("error: `node.passcode`"), "{text}");
    assert!(text.contains("is not valid"), "{text}");
    assert!(!text.contains("11111111"), "{text}");

    // A missing file.
    let (code, text) = run_once(
        matter_rs()
            .arg("run")
            .arg("--config")
            .arg(directory.join("missing.toml")),
    );
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("cannot read the configuration file"),
        "{text}"
    );

    // No role enabled.
    let no_role = directory.join("no-role.toml");
    write_private(
        &no_role,
        &format!("[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n[state]\ndir = \"s\"\n"),
    );
    let (code, text) = run_once(matter_rs().arg("run").arg("--config").arg(&no_role));
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("no role is enabled"), "{text}");

    // An invalid log filter in the environment.
    let config = write_config(&directory, "text", "info");
    let (code, text) = run_once(
        matter_rs()
            .arg("run")
            .arg("--config")
            .arg(&config)
            .env("RUST_LOG", "rs_matter=loud"),
    );
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("RUST_LOG is not a valid log filter"),
        "{text}"
    );

    // The Matter port is taken: the engine cannot bind it. The port is one the system handed
    // out to this test, held until the end.
    let blocker = std::net::UdpSocket::bind(("0.0.0.0", 0)).expect("bind a port");
    let taken = blocker.local_addr().expect("the bound address").port();
    let config = write_config_on_port(&directory, taken, "text", "info");
    let started = Instant::now();
    let (code, text) = run_once(matter_rs().arg("run").arg("--config").arg(&config));
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("the node did not start"), "{text}");
    assert!(text.contains("Matter socket"), "{text}");
    assert!(started.elapsed() < START_TIMEOUT, "{:?}", started.elapsed());
    drop(blocker);
}

/// A device mapping that the configuration accepts but the MQTT adapter cannot serve (its
/// source is the bridge's own instance name) stops `run` before the adapters start: exit 1 with
/// the reason, not an instance that fails later in the health report.
#[cfg(feature = "adapter-mqtt")]
#[test]
fn run_refuses_an_unusable_device_mapping() {
    let directory = scratch("bad-mapping");
    let config = write_config(&directory, "text", "info");
    let mut text = fs::read_to_string(&config).expect("read the configuration");
    text.push_str(
        "\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n\n\
         [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
         mapping = { source = \"matter/lamp\" }\n",
    );
    write_private(&config, &text);

    let started = Instant::now();
    let (code, output) = run_once(matter_rs().arg("run").arg("--config").arg(&config));
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("adapter `home` cannot start"), "{output}");
    assert!(output.contains("device `lamp`"), "{output}");
    assert!(output.contains("own instance name"), "{output}");
    assert!(!output.contains(READY), "{output}");
    assert!(started.elapsed() < START_TIMEOUT, "{:?}", started.elapsed());
}

/// The node is sized by the configuration: the log names the endpoints needed, the limit and
/// where the limit comes from.
#[test]
fn run_logs_the_endpoint_capacity() {
    let directory = scratch("capacity");
    let config = write_config(&directory, "text", "info");
    let service = Service::start(&config);
    let line = service.wait_for("endpoint capacity", START_TIMEOUT);
    // In controller mode there is room for 32 parts that are bridged on as well.
    let sizes = if controller_mode() {
        ["limit=50", "headroom=48"]
    } else {
        ["limit=18", "headroom=16"]
    };
    for expected in ["needed=2", "derived from the configured devices"]
        .into_iter()
        .chain(sizes)
    {
        assert!(line.contains(expected), "{expected:?} missing in {line:?}");
    }
    service.wait_for(READY, START_TIMEOUT);
    service.kill();
}

/// A configuration whose devices need more endpoints than `node.max_endpoints` stops `run`
/// before the node exists, with the need and the limit in the message.
#[cfg(feature = "adapter-mqtt")]
#[test]
fn run_refuses_devices_beyond_max_endpoints() {
    let directory = scratch("beyond-capacity");
    let config = write_config(&directory, "text", "info");
    let mut text = fs::read_to_string(&config)
        .expect("read the configuration")
        .replace(
            "discriminator = 2049",
            "discriminator = 2049\nmax_endpoints = 3",
        );
    text.push_str(
        "\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n\n\
         [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
         mapping = { source = \"x/lamp\" }\n\n\
         [devices.plug]\nkind = \"on-off-plug-in-unit\"\nadapter = \"home\"\n\
         mapping = { source = \"x/plug\" }\n",
    );
    write_private(&config, &text);

    let (code, output) = run_once(matter_rs().arg("run").arg("--config").arg(&config));
    assert_eq!(code, Some(1), "{output}");
    assert!(
        output.contains("the configuration needs 4 endpoints"),
        "{output}"
    );
    assert!(
        output.contains("`node.max_endpoints` is 3; raise it to at least 4"),
        "{output}"
    );
    assert!(!output.contains(READY), "{output}");
}

#[test]
fn log_never_contains_secrets() {
    // The JSON half needs the `log-json` feature; the text half always runs.
    let formats = [
        "text",
        #[cfg(feature = "log-json")]
        "json",
    ];
    for format in formats {
        let directory = scratch(&format!("secrets-{format}"));
        let config = write_config(&directory, format, "debug");
        let (manual_code, qr_text) = pairing_codes(&config);

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("matter-rs pairing-info", START_TIMEOUT);
        let output = service.kill().join("\n");

        assert!(output.contains(READY), "{output}");
        for (name, secret) in [
            ("passcode", PASSCODE.to_string()),
            ("manual pairing code", manual_code.clone()),
            ("QR text", qr_text.clone()),
        ] {
            assert!(
                !output.contains(&secret),
                "{format}: the log contains the {name}"
            );
        }
        assert!(
            !output.contains("MT:"),
            "{format}: the log contains an onboarding payload"
        );
    }
}

// Reads the log as JSON lines, which only a build with `log-json` can write.
#[cfg(feature = "log-json")]
#[test]
fn engine_logs_flow_through_tracing() {
    let directory = scratch("engine-logs");
    // The engine's debug lines need the opt-in; `level` alone caps them at `info`.
    let config = write_config_with_log(
        &directory,
        0,
        "level = \"debug\"\nengine_level = \"debug\"\nformat = \"json\"\n",
    );
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    // An info line of rs-matter at start and a debug line once the mDNS responder announces.
    service.wait_for("Running Matter transport", START_TIMEOUT);
    service.wait_for("Broadcasting mDNS entry", START_TIMEOUT);
    let lines = service.kill();

    let records: Vec<serde_json::Value> = lines
        .iter()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("not a JSON line ({error}): {line}"))
        })
        .collect();
    let level_of = |target_prefix: &str, message_part: &str| {
        records
            .iter()
            .find(|record| {
                record["target"]
                    .as_str()
                    .is_some_and(|target| target.starts_with(target_prefix))
                    && record["fields"]["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(message_part))
            })
            .map(|record| record["level"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_else(|| {
                panic!(
                    "no record of {target_prefix} with {message_part:?}:\n{}",
                    lines.join("\n")
                )
            })
    };
    // rs-matter's own lines, written through the `log` facade, keep their target and level.
    assert_eq!(level_of("rs_matter", "Running Matter transport"), "INFO");
    // So do the engine implementation's.
    assert_eq!(
        level_of("matter_rs_engine_rsmatter", "node started"),
        "INFO"
    );
    // And the service's own.
    assert_eq!(level_of("matter_rs", READY), "INFO");
    // Debug lines of rs-matter pass the engine's own level.
    assert_eq!(level_of("rs_matter", "Broadcasting mDNS entry"), "DEBUG");
}

/// At `level = "debug"` rs-matter's own records stop at `info`: its debug and trace records
/// carry the arguments of every command, among them the keys of the fabrics. The service's
/// own debug records still flow.
#[cfg(all(unix, feature = "log-json"))]
#[test]
fn engine_debug_lines_are_capped_at_debug_level() {
    let directory = scratch("engine-capped");
    let config = write_config(&directory, "json", "debug");
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    // rs-matter writes `Responder: Handlers size` at debug between these two info lines of
    // the same thread, so once the second one is there, the debug line was filtered out.
    service.wait_for("Responder: Creating", START_TIMEOUT);
    service.wait_for("Busy Responder: Creating", START_TIMEOUT);
    service.signal("TERM");
    let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
    assert!(status.success(), "{}", lines.join("\n"));

    let records: Vec<serde_json::Value> = lines
        .iter()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("not a JSON line ({error}): {line}"))
        })
        .collect();
    let target =
        |record: &serde_json::Value| record["target"].as_str().unwrap_or_default().to_owned();
    let level =
        |record: &serde_json::Value| record["level"].as_str().unwrap_or_default().to_owned();
    for record in &records {
        if target(record).starts_with("rs_matter") {
            assert!(
                !matches!(level(record).as_str(), "DEBUG" | "TRACE"),
                "an engine record below info passed the cap: {record}"
            );
        }
    }
    assert!(
        records
            .iter()
            .any(|record| target(record).starts_with("rs_matter") && level(record) == "INFO"),
        "the engine's info lines are kept:\n{}",
        lines.join("\n")
    );
    assert!(
        records
            .iter()
            .any(|record| target(record).starts_with("matter_rs") && level(record) == "DEBUG"),
        "the service's own debug lines are kept:\n{}",
        lines.join("\n")
    );
}

#[test]
fn run_help_describes_signals_and_exit_codes() {
    let (code, text) = run_once(matter_rs().args(["run", "--help"]));
    assert_eq!(code, Some(0), "{text}");
    for expected in [
        "SIGTERM",
        "SIGINT",
        "Ctrl-C",
        "second stop signal",
        "SIGHUP (Unix) reads the configuration file again",
        "Exit codes: 0 after a clean stop",
        "1 when the node could not start",
        "RUST_LOG",
        "engine_level",
        "matter-rs pairing-info",
        "SIGUSR1 (Unix) opens a commissioning window for 900 seconds",
        "SIGUSR2 closes it",
        "matter-rs commissioning --help",
    ] {
        assert!(text.contains(expected), "{expected:?} missing:\n{text}");
    }
}

/// A device table for the MQTT adapter instance `home`.
#[cfg(feature = "adapter-mqtt")]
fn device(id: &str) -> String {
    format!(
        "\n[devices.{id}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
         mapping = {{ source = \"lights/{id}\" }}\n"
    )
}

/// An MQTT adapter instance `home` on a broker address nothing listens on: the adapter
/// bridges its devices and keeps trying to connect.
#[cfg(all(feature = "adapter-mqtt", any(unix, feature = "mgmt-api")))]
const ADAPTER_HOME: &str = "\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n";

/// `SIGHUP` reloads the configuration: a new device is bridged, an invalid file changes
/// nothing and is reported, a setting that is fixed at start is named as waiting for a
/// restart, and the service keeps running through all of it until it is stopped.
#[cfg(all(unix, feature = "adapter-mqtt"))]
#[test]
fn sighup_reloads_the_configuration() {
    let directory = scratch("sighup");
    let config = write_config(&directory, "text", "info");
    let base = fs::read_to_string(&config).expect("read the configuration");
    let start = format!("{base}{ADAPTER_HOME}{}", device("lamp"));
    write_private(&config, &start);

    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    service.wait_for("device lamp (1 part(s)) added", START_TIMEOUT);

    // A device more: the reload adds it.
    write_private(&config, &format!("{start}{}", device("porch")));
    service.signal("HUP");
    service.wait_for(
        "reloading the configuration trigger=\"signal\"",
        START_TIMEOUT,
    );
    service.wait_for(
        "the configuration was reloaded: 1 device added",
        START_TIMEOUT,
    );
    service.wait_for("device porch (1 part(s)) added", START_TIMEOUT);

    // An invalid file: the error is logged with its place, nothing changes.
    write_private(
        &config,
        &format!(
            "{start}{}{}",
            device("porch"),
            device("hall").replace("home", "nowhere")
        ),
    );
    service.signal("HUP");
    service.wait_for(
        "`devices.hall.adapter` names no `[adapters.<id>]` table",
        START_TIMEOUT,
    );
    service.wait_for("the configuration was not reloaded", START_TIMEOUT);

    // A valid file again, with a removed device and a setting that is fixed at start.
    write_private(
        &config,
        &format!("{start}{}", device("hall")).replace("port = 0", "port = 5999"),
    );
    service.signal("HUP");
    service.wait_for("1 device added, 1 device removed", START_TIMEOUT);
    let restart = service.wait_for("restart required:", START_TIMEOUT);
    assert!(restart.contains("keys=\"network.port\""), "{restart}");
    service.wait_for("device hall (1 part(s)) added", START_TIMEOUT);

    service.signal("TERM");
    let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
    let output = lines.join("\n");
    assert_eq!(status.code(), Some(0), "{output}");
    assert!(output.contains("matter-rs stopped"), "{output}");
    // The invalid file added nothing, and the node was never restarted.
    assert_eq!(output.matches(READY).count(), 1, "{output}");
    assert_eq!(
        output.matches("device hall (1 part(s)) added").count(),
        1,
        "{output}"
    );
    assert!(!output.contains(&PASSCODE.to_string()), "{output}");
}

/// Plays a source on the broker at `port`: says on `source/state` (retained, and again after a
/// lost connection) that it runs, and is the client its device's state messages are published
/// with.
#[cfg(all(unix, feature = "adapter-mqtt"))]
fn source_client(port: u16) -> common::client::TestClient {
    use common::client::{Session, TestClient};

    let session = Session::default().retain("source/state", rumqttc::QoS::AtLeastOnce, "online");
    TestClient::connect("source", port, session, START_TIMEOUT)
        .unwrap_or_else(|failure| panic!("{failure}"))
}

/// Publishes `report` on `source/plug` until the service logs `needle`: the report is not
/// retained, so one sent while nobody hears it, or while the connection is lost, is gone.
#[cfg(all(unix, feature = "adapter-mqtt"))]
fn report_until_logged(
    source: &common::client::TestClient,
    service: &Service,
    report: &str,
    needle: &str,
) {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut refused = None;
    while !service
        .output
        .snapshot()
        .iter()
        .any(|line| line.contains(needle))
    {
        assert!(
            Instant::now() < deadline,
            "{}; output:\n{}",
            source.failure(&format!(
                "{needle:?} was not logged (last refused report: {refused:?})"
            )),
            service.describe()
        );
        // A queue that is full while the connection is lost refuses; the next round asks again.
        if let Err(failure) = source.publish("source/plug", false, report) {
            refused = Some(failure);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A plug that said it is on is reachable at once after a restart, with that state: the
/// service remembers it in its state directory when it stops. The source retains nothing, so
/// without that the plug would stay unreachable until it is switched the next time.
#[cfg(all(unix, feature = "adapter-mqtt"))]
#[test]
fn a_restart_keeps_the_last_reported_state_and_the_device_reachable() {
    use matter_rs_engine::Storage as _;

    const REACHABLE: &str = "device plug is reachable";

    let port = common::broker::start_broker();
    let directory = scratch("remembered");
    let config = write_config(&directory, "text", "debug");
    let base = fs::read_to_string(&config).expect("read the configuration");
    write_private(
        &config,
        &format!(
            "{base}\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n\n\
             [devices.plug]\nkind = \"on-off-plug-in-unit\"\nadapter = \"home\"\n\n\
             [devices.plug.mapping]\nsource = \"source/plug\"\n\
             source_availability = {{ topic = \"source/state\", map = {{ online = true }} }}\n\n\
             [devices.plug.mapping.items.on-off]\nstatus = \"source/plug\"\npath = \"/state\"\n\
             map = {{ ON = true, OFF = false }}\n"
        ),
    );
    let source = source_client(port);
    let remembered = || {
        matter_rs_engine::DirectoryStorage::open(directory.join("state"))
            .expect("open the state directory")
            .load("bridge/remembered")
            .expect("read the remembered values")
    };
    let stop = |service: Service| {
        service.signal("TERM");
        let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
        assert_eq!(status.code(), Some(0), "{}", lines.join("\n"));
    };

    // The first run: the plug has never been seen and is unreachable until it reports. The
    // state is not retained and the adapter subscribes a moment after it started, so the
    // plug reports until it is heard.
    let service = Service::start(&config);
    service.wait_for("device plug (1 part(s)) added", START_TIMEOUT);
    report_until_logged(&source, &service, r#"{"state":"ON"}"#, REACHABLE);
    assert_eq!(remembered(), None, "a report does not write");
    stop(service);
    // Written at the clean stop: the record of the one plug ends with its `OnOff`, a boolean
    // (tag 1) that is true.
    let record = remembered().expect("the remembered values are written at the stop");
    assert!(record.ends_with(&[0x01, 0x01]), "{record:?}");

    // The second run: nothing reports, and the plug is reachable as soon as its source is
    // heard.
    let service = Service::start(&config);
    service.wait_for(REACHABLE, START_TIMEOUT);
    // A report replaces what was remembered. The adapter has subscribed by now: it has heard
    // the source.
    // The adapter logs the value it read before it hands it to the bridge, and takes the
    // stop signal only after it is done with the message.
    report_until_logged(
        &source,
        &service,
        r#"{"state":"OFF"}"#,
        "on-off = Bool(false) from source/plug",
    );
    stop(service);
    let record = remembered().expect("the remembered values are still there");
    assert!(record.ends_with(&[0x01, 0x00]), "{record:?}");
}

/// The running service on a real engine publishes its statistics: the counts of this
/// configuration and, on Linux, the memory and the processor use of the process. In
/// controller mode the nodes are counted as well, and what the service runs for itself is no
/// adapter. A reload that sets the interval to 0 deletes the message.
#[cfg(all(unix, feature = "adapter-mqtt"))]
#[test]
fn the_service_publishes_its_statistics_until_they_are_switched_off() {
    use common::client::{Session, TestClient};

    const TOPIC: &str = "matter/maintenance/stats";

    let port = common::broker::start_broker();
    let directory = scratch("statistics");
    let config = write_config(&directory, "text", "info");
    let base = fs::read_to_string(&config).expect("read the configuration");
    let write = |interval: u32| {
        write_private(
            &config,
            &format!(
                "{base}\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n\
                 stats_interval = {interval}\n{}",
                device("lamp")
            ),
        );
    };
    write(1);
    let session = Session::default().subscribe(TOPIC);
    let watcher = TestClient::connect("watcher", port, session, START_TIMEOUT)
        .unwrap_or_else(|failure| panic!("{failure}"));
    let service = Service::start(&config);
    let receive = |deadline: Instant| {
        let (topic, payload) = watcher
            .receive(deadline)
            .unwrap_or_else(|failure| panic!("{failure}; {}", service.describe()));
        assert_eq!(topic, TOPIC);
        payload
    };

    // The controller loads its nodes beside the adapters, and the processor use needs a
    // second message: wait for the first object that has everything.
    let deadline = Instant::now() + START_TIMEOUT;
    let object = loop {
        let payload = receive(deadline);
        let object: serde_json::Value = serde_json::from_str(&payload)
            .unwrap_or_else(|error| panic!("no JSON ({error}): {payload}"));
        let measured = !cfg!(target_os = "linux") || object.get("cpu").is_some();
        if measured && object.get("nodes").is_some() == controller_mode() {
            break object;
        }
    };
    assert_eq!(object["adapters"], 1, "{object}");
    assert_eq!(object["adapters_healthy"], 1, "{object}");
    assert_eq!(object["fabrics"], 0, "{object}");
    // One light; the derived limit leaves room for 16 more endpoints, and in controller mode
    // for 32 parts that are bridged on.
    let max = if controller_mode() { 17 + 32 } else { 17 };
    assert_eq!(object["endpoints"], 1, "{object}");
    assert_eq!(object["endpoints_max"], max, "{object}");
    if controller_mode() {
        assert_eq!(object["nodes"], 0, "{object}");
        assert_eq!(object["nodes_reachable"], 0, "{object}");
    }
    if cfg!(target_os = "linux") {
        // A service takes some megabytes, whatever the build.
        let rss = object["rss"].as_u64().expect("the memory is known");
        assert!((1 << 20..1 << 30).contains(&rss), "{object}");
    }
    let fields = object.as_object().expect("an object");
    assert!(
        fields.values().all(serde_json::Value::is_number),
        "{object}"
    );

    write(0);
    service.signal("HUP");
    let deadline = Instant::now() + START_TIMEOUT;
    while !receive(deadline).is_empty() {}

    service.signal("TERM");
    let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
    assert_eq!(status.code(), Some(0), "{}", lines.join("\n"));
}

/// A reload applies a new `log.level` at once: no debug line before it, debug lines after it, no
/// restart asked for, and the level goes down again the same way.
#[cfg(unix)]
#[test]
fn sighup_applies_a_new_log_level() {
    let directory = scratch("log-level");
    let config = write_config(&directory, "text", "info");
    let service = Service::start(&config);
    service.wait_for(READY, START_TIMEOUT);
    let is_debug = |line: &String| line.contains(" DEBUG ");
    assert!(
        !service.output.snapshot().iter().any(is_debug),
        "{}",
        service.describe()
    );

    write_private(
        &config,
        &fs::read_to_string(&config)
            .expect("read the configuration")
            .replace("level = \"info\"", "level = \"debug\""),
    );
    service.signal("HUP");
    let reloaded = service.wait_for("the configuration was reloaded:", START_TIMEOUT);
    assert!(reloaded.contains("log level set to debug"), "{reloaded}");
    let debug = service.wait_for("reload: the log level was changed", START_TIMEOUT);
    assert!(debug.contains(" DEBUG "), "{debug}");

    // Back to info: the debug lines stop, and no reload ever asks for a restart.
    write_private(
        &config,
        &fs::read_to_string(&config)
            .expect("read the configuration")
            .replace("level = \"debug\"", "level = \"info\""),
    );
    service.signal("HUP");
    service.wait_for("log level set to info", START_TIMEOUT);

    service.signal("TERM");
    let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
    let output = lines.join("\n");
    assert_eq!(status.code(), Some(0), "{output}");
    assert!(!output.contains("restart required"), "{output}");
    // Dependencies may log their own debug lines while the level is debug, so only the part after
    // the level is back at info is checked: it must stay free of debug lines until exit.
    let lowered = lines
        .iter()
        .position(|line| line.contains("log level set to info"))
        .expect("the output has the line that lowers the level");
    assert!(
        !lines[lowered..].iter().any(is_debug),
        "no debug line after the level is lowered again: {output}"
    );
}

/// The management API of a running service, reached over its real socket.
/// The commissioning window of a running service: opened and closed by signal, by the
/// `commissioning` subcommand and from the broker.
mod commissioning {
    // What a test uses depends on the platform and the features; a build that has neither
    // Unix signals nor the MQTT adapter runs the help test only.
    #[allow(unused_imports)]
    use super::*;

    /// Asserts that nothing of `output` is a secret of the configuration.
    #[cfg_attr(not(any(unix, feature = "adapter-mqtt")), allow(dead_code))]
    fn assert_no_secret(what: &str, output: &str, manual_code: &str, qr_text: &str) {
        for (name, secret) in [
            ("passcode", PASSCODE.to_string()),
            ("manual pairing code", manual_code.to_owned()),
            ("QR text", qr_text.to_owned()),
            ("onboarding payload", String::from("MT:")),
        ] {
            assert!(
                !output.contains(&secret),
                "{what} contains the {name}:\n{output}"
            );
        }
    }

    #[cfg(unix)]
    fn commissioning(config: &Path, arguments: &[&str]) -> (Option<i32>, String) {
        run_once(
            matter_rs()
                .arg("--config")
                .arg(config)
                .arg("commissioning")
                .args(arguments),
        )
    }

    /// `SIGUSR1` and `SIGUSR2` and the subcommand that sends them open and close the window
    /// of the running node; every request is logged with its route and duration, an invalid
    /// one changes nothing, and neither the log nor the command shows a secret.
    #[cfg(unix)]
    #[test]
    fn window_opens_and_closes_by_signal_and_command() {
        const OPENED: &str = "commissioning window opened";
        const CLOSED: &str = "commissioning window closed";
        const STATE: &str = "commissioning state changed";

        let directory = scratch("commissioning");
        // At debug level: whatever these routes log at any level is in the output.
        let config = write_config(&directory, "text", "debug");
        let state = directory.join("state");
        let (manual_code, qr_text) = pairing_codes(&config);
        let mut said = String::new();

        // Without a service the command says so and exits 1.
        let (code, text) = commissioning(&config, &["open"]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs service runs"), "{text}");
        said.push_str(&text);

        let service = Service::start(&config);
        let ready = service.wait_for(READY, START_TIMEOUT);
        // A node without fabrics starts with its basic window open.
        assert!(ready.contains("window=Some(Basic)"), "{ready}");
        let pid = fs::read_to_string(state.join("matter-rs.pid")).expect("the PID file");
        assert_eq!(
            pid.lines().next(),
            Some(service.child.id().to_string().as_str()),
            "{pid}"
        );

        // The command closes the window, and says so when there is none to close.
        let (code, text) = commissioning(&config, &["close"]);
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(text, "commissioning window closed\n");
        said.push_str(&text);
        let line = service.wait_for_lines(&[CLOSED], 1, START_TIMEOUT);
        assert!(line.contains("route=\"signal\""), "{line}");
        service.wait_for_lines(&[STATE, "window=None"], 1, START_TIMEOUT);
        let (code, text) = commissioning(&config, &["close"]);
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(text, "no commissioning window was open\n");
        service.wait_for(
            "no commissioning window is open, nothing to close",
            START_TIMEOUT,
        );

        // SIGUSR1 alone opens for the default duration.
        service.signal("USR1");
        let line = service.wait_for_lines(&[OPENED], 1, START_TIMEOUT);
        assert!(line.contains("route=\"signal\""), "{line}");
        assert!(line.contains("duration_s=900"), "{line}");
        assert!(line.contains("replaced=false"), "{line}");
        service.wait_for_lines(&[STATE, "window=Some(Basic)"], 1, START_TIMEOUT);

        // The command with a duration: the open window is replaced, the duration is the
        // one asked for.
        let (code, text) = commissioning(&config, &["open", "--duration", "300"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(
            text.starts_with(
                "commissioning window open for 300 seconds; the window that was open was \
                 replaced\n"
            ),
            "{text}"
        );
        assert!(text.contains("matter-rs pairing-info"), "{text}");
        said.push_str(&text);
        let line = service.wait_for_lines(&[OPENED], 2, START_TIMEOUT);
        assert!(line.contains("duration_s=300"), "{line}");
        assert!(line.contains("replaced=true"), "{line}");
        // Closed and open again: the state changed twice more.
        service.wait_for_lines(&[STATE, "window=None"], 2, START_TIMEOUT);
        service.wait_for_lines(&[STATE, "window=Some(Basic)"], 2, START_TIMEOUT);

        // SIGUSR2 alone closes.
        service.signal("USR2");
        service.wait_for_lines(&[CLOSED], 2, START_TIMEOUT);
        service.wait_for_lines(&[STATE, "window=None"], 3, START_TIMEOUT);

        // The command without a duration opens for 900 seconds; the state directory can be
        // named instead of the configuration.
        let (code, text) = run_once(
            matter_rs()
                .args(["commissioning", "open", "--state-dir"])
                .arg(&state),
        );
        assert_eq!(code, Some(0), "{text}");
        assert!(
            text.starts_with("commissioning window open for 900 seconds\n"),
            "{text}"
        );
        said.push_str(&text);
        let line = service.wait_for_lines(&[OPENED], 3, START_TIMEOUT);
        assert!(line.contains("duration_s=900"), "{line}");
        assert!(line.contains("replaced=false"), "{line}");
        service.wait_for_lines(&[STATE, "window=Some(Basic)"], 3, START_TIMEOUT);

        // A duration a window cannot have is refused before anything is sent ...
        for seconds in ["60", "179", "901", "86400"] {
            let (code, text) = commissioning(&config, &["open", "--duration", seconds]);
            assert_eq!(code, Some(2), "{text}");
            assert!(
                text.contains(&format!(
                    "a commissioning window stays open for 180 to 900 seconds, not {seconds}"
                )),
                "{text}"
            );
            said.push_str(&text);
        }
        // ... and by the service, when a request file asks for one: the window stays as
        // it is, and the request does not decide the next signal.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock after 1970")
            .as_secs();
        fs::write(
            state.join("commissioning.request"),
            format!("open 60 by-hand {now}\n"),
        )
        .expect("write a request");
        service.signal("USR1");
        let line = service.wait_for("the commissioning request was refused", START_TIMEOUT);
        assert!(line.contains("180 to 900 seconds, not 60"), "{line}");
        assert!(!state.join("commissioning.request").exists());
        // The answer names the request it is for.
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let result = fs::read_to_string(state.join("commissioning.result"));
            if result
                .as_ref()
                .is_ok_and(|text| text.starts_with("by-hand error "))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no result for the refused request: {result:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        service.signal("USR1");
        let line = service.wait_for_lines(&[OPENED], 4, START_TIMEOUT);
        assert!(line.contains("duration_s=900"), "{line}");
        assert!(line.contains("replaced=true"), "{line}");

        // A clean stop removes the PID file and what the requests left.
        service.signal("TERM");
        let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
        let output = lines.join("\n");
        assert_eq!(status.code(), Some(0), "{output}");
        for file in [
            "matter-rs.pid",
            "commissioning.request",
            "commissioning.result",
        ] {
            assert!(!state.join(file).exists(), "{file} is left behind");
        }
        let (code, text) = commissioning(&config, &["close"]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs service runs"), "{text}");
        said.push_str(&text);

        // Four windows were opened and two closed on request, no more.
        assert_eq!(output.matches(OPENED).count(), 4, "{output}");
        assert_eq!(output.matches(CLOSED).count(), 2, "{output}");
        assert_no_secret("the log", &output, &manual_code, &qr_text);
        assert_no_secret("the command's output", &said, &manual_code, &qr_text);
    }

    /// A PID file whose process is gone is stale: the command says so and signals nobody.
    #[cfg(unix)]
    #[test]
    fn command_refuses_a_stale_pid_file() {
        let directory = scratch("commissioning-stale");
        let config = write_config(&directory, "text", "info");
        let state = directory.join("state");
        fs::create_dir_all(&state).expect("create the state directory");
        fs::write(state.join("matter-rs.pid"), "2147483647\n").expect("write a PID file");
        let (code, text) = commissioning(&config, &["open"]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("matter-rs.pid is stale"), "{text}");
        assert!(text.contains("process 2147483647"), "{text}");
        assert!(!state.join("commissioning.request").exists());
    }

    /// Windows has no such signals: the subcommand says so and exits with the usage code.
    #[cfg(not(unix))]
    #[test]
    fn command_is_refused_where_there_are_no_signals() {
        for arguments in [&["open"][..], &["open", "--duration", "300"], &["close"]] {
            let (code, text) = run_once(matter_rs().arg("commissioning").args(arguments));
            assert_eq!(code, Some(2), "{text}");
            assert!(
                text.contains("`matter-rs commissioning` is not supported on Windows"),
                "{text}"
            );
            assert!(text.contains("commissioning_set = true"), "{text}");
        }
    }

    #[test]
    fn commissioning_help_describes_the_command_and_the_signals() {
        let (code, text) = run_once(matter_rs().args(["commissioning", "--help"]));
        assert_eq!(code, Some(0), "{text}");
        for expected in [
            "matter-rs commissioning open",
            "matter-rs pairing-info",
            "matter-rs.pid",
            "commissioning.request",
            "commissioning.result",
            "systemctl kill -s USR1 matter-rs",
            "systemctl kill -s USR2 matter-rs",
            "--state-dir",
            "commissioning_set = true",
            "Not available on Windows",
            "Exit codes: 0 when the service did it",
        ] {
            assert!(text.contains(expected), "{expected:?} missing:\n{text}");
        }
        let (code, text) = run_once(matter_rs().args(["commissioning", "open", "--help"]));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("180 to 900"), "{text}");
        assert!(text.contains("[default: 900]"), "{text}");
    }

    /// The window from the broker, with the real binary: with `commissioning_set = true` a
    /// message on the instance's `set` item opens and closes the window, the retained status
    /// item follows, and no message the instance publishes carries a secret.
    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn window_opens_and_closes_from_the_broker() {
        use rumqttc::QoS;

        use crate::common::client::{Session, TestClient};

        const WINDOW: &str = "matter/status/commissioning/window_open";
        const SET: &str = "matter/set/commissioning/window_open";
        const WAIT: Duration = Duration::from_secs(60);

        let directory = scratch("commissioning-mqtt");
        let config = write_config(&directory, "text", "debug");
        let port = common::broker::start_broker();
        let base = fs::read_to_string(&config).expect("read the configuration");
        write_private(
            &config,
            &format!(
                "{base}\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n\
                 commissioning_set = true\n{}",
                device("lamp")
            ),
        );
        let (manual_code, qr_text) = pairing_codes(&config);

        // The test's client plays the source of the lamp and watches the bridge's instance.
        // The retained messages and the subscription are renewed after a lost connection; the
        // commands below are sent once, because the log counts what they did.
        let session = Session::default()
            .retain("lights/connected", QoS::AtMostOnce, "2")
            .retain("lights/status/lamp/on_off", QoS::AtMostOnce, "true")
            .subscribe("matter/#");
        let client = TestClient::connect("commissioning-test", port, session, WAIT)
            .unwrap_or_else(|failure| panic!("{failure}"));
        let publish = |topic: &str, payload: &str| {
            client
                .publish(topic, false, payload)
                .unwrap_or_else(|failure| panic!("{failure}"));
        };
        let mut seen: Vec<(String, String)> = Vec::new();
        // Waits for a message on `topic` whose `val` is `value`.
        let mut expect = |topic: &str, value: bool| {
            let deadline = Instant::now() + WAIT;
            loop {
                let (got, payload) = client.receive(deadline).unwrap_or_else(|failure| {
                    panic!("no `{value}` on {topic}: {failure}; seen: {seen:#?}");
                });
                seen.push((got.clone(), payload.clone()));
                let val = serde_json::from_str::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|json| json.get("val").and_then(serde_json::Value::as_bool));
                if got == topic && val == Some(value) {
                    return;
                }
            }
        };

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        // A fresh node has its window open. The lamp is reachable once the instance has read
        // its retained value, which the broker sends for the subscriptions of the instance:
        // from then on the `set` item, subscribed in the same request, is live.
        expect(WINDOW, true);
        expect("matter/status/devices/lamp/reachable", true);

        publish(SET, "false");
        expect(WINDOW, false);
        let line = service.wait_for_lines(&["commissioning window closed"], 1, START_TIMEOUT);
        assert!(line.contains("route=\"mqtt\""), "{line}");
        assert!(line.contains("adapter=\"home\""), "{line}");

        publish(SET, "300");
        expect(WINDOW, true);
        let line = service.wait_for_lines(&["commissioning window opened"], 1, START_TIMEOUT);
        assert!(line.contains("route=\"mqtt\""), "{line}");
        assert!(line.contains("duration_s=300"), "{line}");
        assert!(line.contains("replaced=false"), "{line}");

        // A duration out of range is refused with topic and payload, and changes nothing;
        // the request after it is the next one the node sees.
        publish(SET, "60");
        publish(SET, r#"{"val": false}"#);
        expect(WINDOW, false);
        let line = service.wait_for("refused (payload 60)", START_TIMEOUT);
        assert!(line.contains(SET), "{line}");
        assert!(line.contains("60 is not a duration"), "{line}");

        publish(SET, "true");
        expect(WINDOW, true);
        let line = service.wait_for_lines(&["commissioning window opened"], 2, START_TIMEOUT);
        assert!(line.contains("duration_s=900"), "{line}");

        let output = service.kill().join("\n");
        assert_eq!(
            output.matches("commissioning window opened").count(),
            2,
            "{output}"
        );
        assert_eq!(
            output.matches("commissioning window closed").count(),
            2,
            "{output}"
        );
        assert_no_secret("the log", &output, &manual_code, &qr_text);
        let published: String = seen
            .iter()
            .map(|(topic, payload)| format!("{topic} {payload}\n"))
            .collect();
        assert!(published.contains("matter/info"), "{published}");
        assert_no_secret(
            "what the instance published",
            &published,
            &manual_code,
            &qr_text,
        );
    }
}

/// The client of these tests on a lost connection.
#[cfg(feature = "adapter-mqtt")]
mod test_client {
    use std::io::Read as _;
    use std::net::Shutdown;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rumqttc::QoS;

    use crate::common::broker::start_broker;
    use crate::common::client::{Session, TestClient, answer_connect, forward, front};

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    fn it_publishes_and_subscribes_again_after_the_first_connection_is_lost() {
        let broker = start_broker();
        let (lost_tx, lost) = mpsc::channel();
        let port = front(move |number, mut stream| {
            if number > 0 {
                forward(stream, broker);
                return;
            }
            // The first connection is accepted and dropped once the session is on its way.
            answer_connect(&mut stream, 0).expect("accept the first client");
            stream.read_exact(&mut [0_u8]).expect("the publish starts");
            lost_tx.send(()).expect("report the lost connection");
        });
        let session = Session::default()
            .retain("first/state", QoS::AtLeastOnce, "online")
            .subscribe("first/#");
        let client = TestClient::connect("first", port, session, WAIT).expect("connect");
        lost.try_recv().expect("the first connection was lost");

        let message = client.receive(Instant::now() + WAIT).expect("the state");
        assert_eq!(message, ("first/state".to_owned(), "online".to_owned()));
    }

    #[test]
    fn it_subscribes_again_after_a_connection_lost_later() {
        let broker = start_broker();
        let (stream_tx, streams) = mpsc::channel();
        let port = front(move |_, stream| {
            stream_tx
                .send(stream.try_clone().expect("clone the stream"))
                .expect("hand out the connection");
            forward(stream, broker);
        });
        let session = Session::default().subscribe("later/#");
        let client = TestClient::connect("later", port, session, WAIT).expect("connect");
        let first = streams.recv_timeout(WAIT).expect("the first connection");
        first.shutdown(Shutdown::Both).expect("lose the connection");
        streams.recv_timeout(WAIT).expect("it connects again");

        // Retained: it arrives whether it is published before or after the new subscription.
        let session = Session::default().retain("later/item", QoS::AtLeastOnce, "kept");
        TestClient::connect("publisher", broker, session, WAIT).expect("publish");
        let message = client.receive(Instant::now() + WAIT).expect("the item");
        assert_eq!(message, ("later/item".to_owned(), "kept".to_owned()));
    }

    #[test]
    fn a_wait_that_fails_names_the_last_connection_error() {
        let broker = start_broker();
        let (stream_tx, streams) = mpsc::channel();
        let port = front(move |number, mut stream| {
            stream_tx
                .send(stream.try_clone().expect("clone the stream"))
                .expect("hand out the connection");
            if number == 0 {
                forward(stream, broker);
            } else {
                // 5: not authorized, which reads the same on every platform.
                let _ = answer_connect(&mut stream, 5);
            }
        });
        let session = Session::default().subscribe("refused/#");
        let client = TestClient::connect("refused", port, session, WAIT).expect("connect");
        let first = streams.recv_timeout(WAIT).expect("the first connection");
        first.shutdown(Shutdown::Both).expect("lose the connection");
        // With the second refused attempt the client has recorded the first one.
        for _ in 0..2 {
            streams.recv_timeout(WAIT).expect("it keeps connecting");
        }

        let failure = client
            .receive(Instant::now())
            .expect_err("nothing was published");
        assert!(failure.contains("NotAuthorized"), "{failure}");
    }
}

#[cfg(feature = "mgmt-api")]
mod management {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[cfg(feature = "adapter-mqtt")]
    use super::{ADAPTER_HOME, device};
    use super::{
        PASSCODE, READY, START_TIMEOUT, Service, fs, matter_rs, pairing_codes, run_once, scratch,
        write_config, write_private,
    };

    const TOKEN: &str = "e2e-management-token-0123456789";

    /// One HTTP/1.1 exchange on a connection of its own: the status code and the body.
    pub(super) fn http(
        address: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(address).expect("connect to the management API");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("set the read timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream
            .write_all(request.as_bytes())
            .expect("send the request");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("read the answer");
        let answer = String::from_utf8_lossy(&answer).into_owned();
        let (head, body) = answer
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("not an HTTP answer: {answer:?}"));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status code in {head:?}"));
        (status, body.to_owned())
    }

    pub(super) fn get(
        address: SocketAddr,
        path: &str,
        token: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let authorization = token.map(|token| format!("Bearer {token}"));
        let headers: Vec<(&str, &str)> = authorization
            .iter()
            .map(|value| ("Authorization", value.as_str()))
            .collect();
        let (status, body) = http(address, "GET", path, &headers, "");
        let json = serde_json::from_str(&body)
            .unwrap_or_else(|error| panic!("{path}: the body is not JSON ({error}): {body}"));
        (status, json)
    }

    /// The address the service says its management API listens on.
    pub(super) fn listen_address(service: &Service) -> SocketAddr {
        let line = service.wait_for("management API listening", START_TIMEOUT);
        line.split_whitespace()
            .find_map(|word| word.strip_prefix("address="))
            .and_then(|address| address.parse().ok())
            .unwrap_or_else(|| panic!("no address in {line:?}"))
    }

    /// Asks for the status until the node reports as running: the API is up before the
    /// supervisor has read the node's state for the first time.
    fn running_status(address: SocketAddr, token: Option<&str>) -> serde_json::Value {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let (code, status) = get(address, "/api/v1/status", token);
            assert_eq!(code, 200, "{status}");
            if status["node"]["running"] == true {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the node never reported as running: {status}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A service configuration with a `[management]` section appended.
    fn config_with(directory: &std::path::Path, management: &str) -> std::path::PathBuf {
        let config = write_config(directory, "text", "debug");
        let mut text = fs::read_to_string(&config).expect("read the configuration");
        text.push_str(management);
        write_private(&config, &text);
        config
    }

    /// A node that advertises over Bluetooth says in its status what it does about it. The
    /// machine of the test has a network or it has none; the node says one of the two, and
    /// that nothing sets up the Wi-Fi.
    #[cfg(feature = "ble")]
    #[test]
    fn the_status_of_a_node_that_advertises_says_what_it_does_about_it() {
        let directory = scratch("management-advertise");
        let config = config_with(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\
                 token = \"{TOKEN}\"\n\n[bluetooth]\nadvertise = true\n"
            ),
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        let status = running_status(address, Some(TOKEN));
        // The controller says the same in its state, which `matter-rs nodes status` shows.
        if super::controller_mode() {
            let (code, controller) = get(address, "/api/v1/controller", Some(TOKEN));
            assert_eq!(code, 200, "{controller}");
            assert_eq!(
                controller["bluetooth_pairing"], status["bluetooth_pairing"],
                "{controller}"
            );
        }
        let pairing = &status["bluetooth_pairing"];
        let advertising = pairing["advertising"].as_str().unwrap_or_default();
        assert!(
            ["not-needed", "advertising", "unavailable"].contains(&advertising),
            "{status}"
        );
        assert_eq!(pairing["host_wifi"], "off", "{status}");
        assert_eq!(pairing["host_wifi_fault"], serde_json::Value::Null);
        assert_eq!(pairing["missing_rights"], serde_json::json!([]));
        drop(service.kill());
    }

    /// The service starts when the Wi-Fi of the machine was asked for and the network
    /// service cannot be reached: it says why once, with what to do, and its status keeps
    /// the reason. The system bus of this machine is out of reach for every test here.
    #[cfg(all(feature = "host-wifi", target_os = "linux"))]
    #[test]
    fn a_service_that_cannot_reach_the_network_service_starts_and_says_so() {
        let directory = scratch("management-host-wifi");
        let config = config_with(
            &directory,
            "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\
             \n[bluetooth]\nadvertise = true\nhost_wifi = \"auto\"\n",
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        let said = service.wait_for("the Wi-Fi of this machine cannot be set up", START_TIMEOUT);
        assert!(said.contains("service-unreachable"), "{said}");
        assert!(
            said.contains("neither NetworkManager nor wpa_supplicant answers"),
            "{said}"
        );
        let status = running_status(address, None);
        let pairing = &status["bluetooth_pairing"];
        let setup = pairing["host_wifi"].as_str().unwrap_or_default();
        assert!(["not-needed", "offered"].contains(&setup), "{status}");
        assert_eq!(
            pairing["host_wifi_fault"], "service-unreachable",
            "{status}"
        );
        assert!(
            pairing["host_wifi_message"]
                .as_str()
                .is_some_and(|message| message.contains("NetworkManager")),
            "{status}"
        );
        assert_eq!(pairing["missing_rights"], serde_json::json!([]));
        drop(service.kill());
    }

    #[test]
    fn management_api_serves_status() {
        let directory = scratch("management");
        let config = config_with(
            &directory,
            "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
        );
        let (manual_code, qr_text) = pairing_codes(&config);

        let service = Service::start(&config);
        let address = listen_address(&service);
        assert!(address.ip().is_loopback(), "{address}");
        service.wait_for(READY, START_TIMEOUT);

        let status = running_status(address, None);
        assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            status["node"],
            serde_json::json!({
                "running": true,
                "commissioned": false,
                "window_open": true,
                "fabric_count": 0,
            })
        );
        assert_eq!(status["adapters"], serde_json::json!([]));
        // A node that is not paired over Bluetooth says nothing about it.
        assert!(status.get("bluetooth_pairing").is_none(), "{status}");

        let (code, devices) = get(address, "/api/v1/devices", None);
        assert_eq!(code, 200, "{devices}");
        assert_eq!(devices, serde_json::json!({ "devices": [] }));

        let (code, pairing) = get(address, "/api/v1/pairing", None);
        assert_eq!(code, 200, "{pairing}");
        assert_eq!(pairing["discriminator"], 2049);
        assert_eq!(pairing["vendor_id"], 0xFFF1);
        assert_eq!(pairing["commissioned"], false);

        // Without a token the codes and the configuration's secrets stay closed.
        let (code, refused) = get(address, "/api/v1/pairing/code", None);
        assert_eq!(code, 403, "{refused}");
        assert_eq!(refused["error"], "token_required");
        let (code, shown) = get(address, "/api/v1/config", None);
        assert_eq!(code, 200, "{shown}");
        assert_eq!(shown["config"]["node"]["passcode"], "<redacted>");

        let answers = format!("{status}{pairing}{refused}{shown}");
        let log = service.kill().join("\n");
        for (name, secret) in [
            ("passcode", PASSCODE.to_string()),
            ("manual pairing code", manual_code),
            ("QR text", qr_text),
        ] {
            assert!(!answers.contains(&secret), "an answer contains the {name}");
            assert!(!log.contains(&secret), "the log contains the {name}");
        }
    }

    #[test]
    fn management_api_with_a_token_hands_out_codes_and_writes_the_config() {
        let directory = scratch("management-token");
        let config = config_with(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
            ),
        );
        let original = fs::read_to_string(&config).expect("read the configuration");
        let (manual_code, qr_text) = pairing_codes(&config);

        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);

        // Every endpoint needs the token now.
        let (code, refused) = get(address, "/api/v1/status", None);
        assert_eq!(code, 401, "{refused}");
        let (code, refused) = get(address, "/api/v1/status", Some("not-the-token"));
        assert_eq!(code, 401, "{refused}");
        running_status(address, Some(TOKEN));

        // The codes are those of `pairing-info`.
        let (code, codes) = get(address, "/api/v1/pairing/code", Some(TOKEN));
        assert_eq!(code, 200, "{codes}");
        assert_eq!(codes["manual_code"], manual_code.as_str());
        assert_eq!(codes["qr_payload"], qr_text.as_str());

        // Read the configuration, change one setting, write it back: the secrets the answer
        // hid are still in the file, and the previous file is kept.
        let (code, shown) = get(address, "/api/v1/config", Some(TOKEN));
        assert_eq!(code, 200, "{shown}");
        let etag = shown["etag"].as_str().expect("an entity tag");
        let text = shown["toml"].as_str().expect("the text");
        assert!(
            !text.contains(TOKEN) && !text.contains(&PASSCODE.to_string()),
            "{text}"
        );
        let edited = text.replace("discriminator = 2049", "discriminator = 2050");
        let authorization = format!("Bearer {TOKEN}");
        let (code, body) = http(
            address,
            "PUT",
            "/api/v1/config",
            &[("Authorization", &authorization), ("If-Match", etag)],
            &edited,
        );
        assert_eq!(code, 200, "{body}");
        let written: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(written["restart_required"], true, "{written}");
        assert_eq!(
            fs::read_to_string(&config).expect("read the written configuration"),
            original.replace("discriminator = 2049", "discriminator = 2050")
        );
        assert_eq!(
            fs::read_to_string(directory.join("config.toml.bak")).expect("read the backup"),
            original
        );
        // The running node keeps its configuration until it is restarted.
        let (_, pairing) = get(address, "/api/v1/pairing", Some(TOKEN));
        assert_eq!(pairing["discriminator"], 2049, "{pairing}");

        let log = service.kill().join("\n");
        assert!(log.contains("refused: authentication failed"), "{log}");
        assert!(log.contains("pairing codes read by 127.0.0.1:"), "{log}");
        assert!(log.contains("configuration file"), "{log}");
        for (name, secret) in [
            ("token", String::from(TOKEN)),
            ("presented token", String::from("not-the-token")),
            ("passcode", PASSCODE.to_string()),
            ("manual pairing code", manual_code),
            ("QR text", qr_text),
        ] {
            assert!(
                !log.contains(&secret),
                "the log contains the {name}:\n{log}"
            );
        }
    }

    /// The API says each device's layout, and names the parts of a device that really is
    /// split as the bridge does: the part's own name, or the device's and the part's label.
    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn management_api_serves_the_layout_and_the_part_names() {
        let directory = scratch("management-layout");
        let table = |id: &str, extra: &str, parts: &str| {
            format!(
                "\n[devices.{id}]\nadapter = \"home\"\n{parts}{extra}\
                 mapping = {{ source = \"lights/{id}\" }}\n"
            )
        };
        let two = "parts = [{ kind = \"on-off-light\", label = \"left\" }, \
                   { kind = \"on-off-light\", name = \"Hall\" }]\n";
        let devices = [
            table("strip", "name = \"Strip\"\n", two),
            table("twin", "name = \"Twin\"\nlayout = \"split\"\n", two),
            table("lone", "layout = \"split\"\n", "kind = \"on-off-light\"\n"),
        ]
        .concat();
        let config = config_with(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n{ADAPTER_HOME}{devices}"
            ),
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        let (code, answer) = get(address, "/api/v1/devices", None);
        assert_eq!(code, 200, "{answer}");
        let listed: Vec<(&str, &str, Vec<Option<&str>>)> = answer["devices"]
            .as_array()
            .expect("the device list")
            .iter()
            .map(|device| {
                let names = device["parts"]
                    .as_array()
                    .expect("the parts")
                    .iter()
                    .map(|part| part.get("name").map(|name| name.as_str().expect("a name")))
                    .collect();
                (
                    device["key"].as_str().expect("a key"),
                    device["layout"].as_str().expect("a layout"),
                    names,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("lone", "split", vec![None]),
                ("strip", "composed", vec![None, None]),
                ("twin", "split", vec![Some("Twin left"), Some("Hall")]),
            ]
        );
        service.kill();
    }

    /// The keys of the devices the API lists.
    #[cfg(feature = "adapter-mqtt")]
    fn device_keys(address: SocketAddr, token: Option<&str>) -> Vec<String> {
        let (code, devices) = get(address, "/api/v1/devices", token);
        assert_eq!(code, 200, "{devices}");
        devices["devices"]
            .as_array()
            .expect("the device list")
            .iter()
            .map(|device| device["key"].as_str().expect("a key").to_owned())
            .collect()
    }

    /// The service does not watch its configuration file: a change of the file alone changes
    /// nothing in the running node.
    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn a_changed_file_is_not_applied_on_its_own() {
        let directory = scratch("management-no-watch");
        let config = config_with(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n{ADAPTER_HOME}{}",
                device("lamp")
            ),
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        running_status(address, None);
        assert_eq!(device_keys(address, None), ["lamp"]);

        let mut text = fs::read_to_string(&config).expect("read the configuration");
        text.push_str(&device("porch"));
        write_private(&config, &text);
        std::thread::sleep(Duration::from_secs(2));

        assert_eq!(device_keys(address, None), ["lamp"]);
        let status = running_status(address, None);
        assert_eq!(status["adapters"].as_array().map(Vec::len), Some(1));
        let output = service.kill().join("\n");
        assert!(!output.contains("porch"), "{output}");
    }

    /// `POST` without a body, with the token when there is one: the status code and the JSON.
    #[cfg(feature = "adapter-mqtt")]
    fn post(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, serde_json::Value) {
        let authorization = token.map(|token| format!("Bearer {token}"));
        let headers: Vec<(&str, &str)> = authorization
            .iter()
            .map(|value| ("Authorization", value.as_str()))
            .collect();
        let (status, body) = http(address, "POST", path, &headers, "");
        let json = serde_json::from_str(&body)
            .unwrap_or_else(|error| panic!("{path}: the body is not JSON ({error}): {body}"));
        (status, json)
    }

    /// The reload through the API, end to end: the route needs the token, applies a changed
    /// file, refuses an invalid one without changing anything, and the status shows the last
    /// reload, also one a signal asked for.
    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn management_api_reloads_the_configuration() {
        const RELOAD: &str = "/api/v1/config/reload";
        let directory = scratch("management-reload");
        let config = config_with(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n\
                 {ADAPTER_HOME}{}",
                device("lamp")
            ),
        );
        let start = fs::read_to_string(&config).expect("read the configuration");
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        let status = running_status(address, Some(TOKEN));
        assert_eq!(status["reload"], serde_json::Value::Null, "{status}");
        assert_eq!(device_keys(address, Some(TOKEN)), ["lamp"]);

        // Not without the token.
        write_private(&config, &format!("{start}{}", device("porch")));
        for token in [None, Some("not-the-token")] {
            let (code, refused) = post(address, RELOAD, token);
            assert_eq!(code, 401, "{refused}");
        }
        assert_eq!(device_keys(address, Some(TOKEN)), ["lamp"]);

        let (code, report) = post(address, RELOAD, Some(TOKEN));
        assert_eq!(code, 200, "{report}");
        assert_eq!(report["result"], "applied", "{report}");
        assert_eq!(report["trigger"], "api", "{report}");
        assert_eq!(report["devices"]["added"], serde_json::json!(["porch"]));
        assert_eq!(report["devices"]["removed"], serde_json::json!([]));
        assert_eq!(report["adapters"]["restarted"], serde_json::json!([]));
        assert_eq!(report["restart_required"], serde_json::json!([]));
        assert_eq!(report["failed"], serde_json::json!([]));
        assert!(
            report["time"]
                .as_u64()
                .is_some_and(|time| time > 1_700_000_000)
        );
        assert_eq!(device_keys(address, Some(TOKEN)), ["lamp", "porch"]);
        let (_, status) = get(address, "/api/v1/status", Some(TOKEN));
        assert_eq!(status["reload"], report, "{status}");
        assert_eq!(status["adapters"].as_array().map(Vec::len), Some(1));

        // An invalid file is refused with the loader's diagnostics and changes nothing; the
        // status shows the failed reload.
        write_private(
            &config,
            &format!("{start}{}", device("hall").replace("home", "nowhere")),
        );
        let (code, refused) = post(address, RELOAD, Some(TOKEN));
        assert_eq!(code, 422, "{refused}");
        assert_eq!(refused["error"], "invalid_config", "{refused}");
        let diagnostic = refused["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(diagnostic.contains("devices.hall.adapter"), "{refused}");
        assert_eq!(device_keys(address, Some(TOKEN)), ["lamp", "porch"]);
        let (_, status) = get(address, "/api/v1/status", Some(TOKEN));
        assert_eq!(status["reload"]["result"], "invalid", "{status}");
        assert_eq!(status["reload"]["message"], refused["message"], "{status}");

        // A setting that is fixed at start is named and not applied; the devices of the same
        // file are.
        write_private(
            &config,
            &format!("{start}{}", device("hall"))
                .replace("discriminator = 2049", "discriminator = 2050"),
        );
        let (code, report) = post(address, RELOAD, Some(TOKEN));
        assert_eq!(code, 200, "{report}");
        assert_eq!(
            report["restart_required"],
            serde_json::json!(["node.discriminator"])
        );
        assert_eq!(report["devices"]["added"], serde_json::json!(["hall"]));
        assert_eq!(report["devices"]["removed"], serde_json::json!(["porch"]));
        assert_eq!(device_keys(address, Some(TOKEN)), ["hall", "lamp"]);
        let (_, pairing) = get(address, "/api/v1/pairing", Some(TOKEN));
        assert_eq!(pairing["discriminator"], 2049, "{pairing}");

        // A reload by signal shows in the status as well.
        #[cfg(unix)]
        {
            write_private(&config, &start);
            service.signal("HUP");
            let deadline = Instant::now() + START_TIMEOUT;
            loop {
                let (_, status) = get(address, "/api/v1/status", Some(TOKEN));
                if status["reload"]["trigger"] == "signal" {
                    assert_eq!(status["reload"]["result"], "applied", "{status}");
                    assert_eq!(
                        status["reload"]["devices"]["removed"],
                        serde_json::json!(["hall"])
                    );
                    break;
                }
                assert!(Instant::now() < deadline, "no reload by signal: {status}");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(device_keys(address, Some(TOKEN)), ["lamp"]);
        }

        let log = service.kill().join("\n");
        assert!(
            log.contains("configuration reload requested by 127.0.0.1:"),
            "{log}"
        );
        for (name, secret) in [
            ("token", String::from(TOKEN)),
            ("passcode", PASSCODE.to_string()),
        ] {
            assert!(
                !log.contains(&secret),
                "the log contains the {name}:\n{log}"
            );
        }
    }

    /// Without a token the reload route is closed, also to a local client.
    #[test]
    fn management_api_without_a_token_does_not_reload() {
        let directory = scratch("management-reload-closed");
        let config = config_with(
            &directory,
            "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        running_status(address, None);
        let (code, body) = http(address, "POST", "/api/v1/config/reload", &[], "");
        assert_eq!(code, 403, "{body}");
        assert!(body.contains("token_required"), "{body}");
        let status = running_status(address, None);
        assert_eq!(status["reload"], serde_json::Value::Null, "{status}");
        let log = service.kill().join("\n");
        assert!(!log.contains("reloading the configuration"), "{log}");
    }

    /// The API stops with the service: a signal ends the process cleanly while the API is
    /// served, and the address is free afterwards.
    #[cfg(unix)]
    #[test]
    fn management_api_stops_with_the_service() {
        let directory = scratch("management-stop");
        let config = config_with(
            &directory,
            "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
        );
        let service = Service::start(&config);
        let address = listen_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        running_status(address, None);

        service.signal("TERM");
        let (status, lines, _) = service.wait_exit(super::STOP_TIMEOUT);
        let output = lines.join("\n");
        assert_eq!(status.code(), Some(0), "{output}");
        assert!(output.contains("management API stopped"), "{output}");
        assert!(output.contains("matter-rs stopped"), "{output}");
        assert!(
            TcpStream::connect(address).is_err(),
            "the address is still served"
        );
    }

    #[test]
    fn management_api_address_in_use_is_a_startup_error() {
        let directory = scratch("management-in-use");
        let blocker = TcpListener::bind("127.0.0.1:0").expect("bind a port");
        let taken = blocker.local_addr().expect("the bound address");
        let config = config_with(
            &directory,
            &format!("\n[management]\nenabled = true\nlisten = \"{taken}\"\n"),
        );
        let started = Instant::now();
        let (code, output) = run_once(matter_rs().arg("run").arg("--config").arg(&config));
        assert_eq!(code, Some(1), "{output}");
        assert!(
            output.contains(&format!(
                "the management API cannot start: cannot listen on {taken}"
            )),
            "{output}"
        );
        assert!(!output.contains(READY), "{output}");
        assert!(started.elapsed() < START_TIMEOUT, "{:?}", started.elapsed());
        drop(blocker);
    }

    #[test]
    fn management_api_is_not_served_unless_enabled() {
        let directory = scratch("management-disabled");
        let config = config_with(
            &directory,
            "\n[management]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        );
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("matter-rs pairing-info", START_TIMEOUT);
        let output = service.kill().join("\n");
        assert!(output.contains("configured but not enabled"), "{output}");
        assert!(!output.contains("management API listening"), "{output}");
    }

    /// The web UI (Cargo feature `ui`): the service serves the browser application under `/`
    /// on the management API's address, and the UI's own client logic drives the
    /// configuration editor against the running service.
    #[cfg(feature = "ui")]
    mod ui {
        use std::io::{Read as _, Write as _};
        use std::net::{SocketAddr, TcpStream};
        use std::time::Duration;

        use matter_rs_ui_core::api::{
            Document, File, PairingCode, Request, Response, Status, Token, parse,
        };
        use matter_rs_ui_core::editor::{Editor, Level};

        use super::super::{READY, START_TIMEOUT, Service, fs, scratch};
        use super::{TOKEN, config_with, http, listen_address, running_status};

        /// One `GET` as a browser on the machine sends it: the status code, the header lines
        /// in lower case, and the body as bytes.
        fn fetch(address: SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
            let mut stream = TcpStream::connect(address).expect("connect to the service");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            stream
                .write_all(
                    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .expect("send the request");
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).expect("read the answer");
            let split = answer
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("an HTTP answer");
            let head = String::from_utf8_lossy(&answer[..split]).to_lowercase();
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no status code in {head:?}"));
            (status, head, answer[split + 4..].to_vec())
        }

        /// What `fetch` does in the browser: carries a request of the UI to the service.
        fn send(address: SocketAddr, request: &Request) -> Response {
            let headers = request.headers();
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            let (status, body) = http(
                address,
                request.method.name(),
                &request.path,
                &headers,
                request.body.as_deref().unwrap_or(""),
            );
            Response { status, body }
        }

        #[test]
        fn the_service_serves_the_ui_and_the_api_next_to_it() {
            let directory = scratch("ui-open");
            let config = config_with(
                &directory,
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
            );
            let service = Service::start(&config);
            let address = listen_address(&service);
            service.wait_for(
                &format!("web UI served by the management API at http://{address}/"),
                START_TIMEOUT,
            );
            service.wait_for(READY, START_TIMEOUT);

            let (status, head, page) = fetch(address, "/");
            assert_eq!(status, 200, "{head}");
            assert!(
                head.contains("content-type: text/html; charset=utf-8"),
                "{head}"
            );
            assert!(
                head.contains("content-security-policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval';"),
                "{head}"
            );
            assert!(head.contains("x-content-type-options: nosniff"), "{head}");
            let page = String::from_utf8(page).expect("the page is text");
            assert!(
                page.contains("<script type=\"module\" src=\"boot.js\"></script>"),
                "{page}"
            );

            for (path, content_type, starts_with) in [
                (
                    "/boot.js",
                    "text/javascript; charset=utf-8",
                    &b"// Starts"[..],
                ),
                ("/app.js", "text/javascript; charset=utf-8", b""),
                ("/app_bg.wasm", "application/wasm", b"\0asm"),
                ("/style.css", "text/css; charset=utf-8", b"/*"),
                ("/favicon.svg", "image/svg+xml", b"<svg"),
            ] {
                let (status, head, body) = fetch(address, path);
                assert_eq!(status, 200, "{path}: {head}");
                assert!(
                    head.contains(&format!("content-type: {content_type}")),
                    "{path}: {head}"
                );
                assert!(head.contains("content-security-policy: "), "{path}: {head}");
                assert!(body.starts_with(starts_with), "{path}");
                assert!(body.len() > 100, "{path}: {} bytes", body.len());
            }

            // The API is where it was, and what is not a file of the UI is not found.
            running_status(address, None);
            let (status, _, body) = fetch(address, "/nowhere");
            assert_eq!(status, 404, "{}", String::from_utf8_lossy(&body));
            drop(service.kill());
        }

        #[test]
        fn the_ui_edits_the_configuration_of_the_running_service() {
            let directory = scratch("ui-editor");
            let config = config_with(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
                ),
            );
            let service = Service::start(&config);
            let address = listen_address(&service);
            service.wait_for(READY, START_TIMEOUT);
            running_status(address, Some(TOKEN));

            // The page loads without the token; everything it asks for needs it.
            let (status, _, _) = fetch(address, "/");
            assert_eq!(status, 200);
            let refused = parse::<Status>(&send(address, &Request::status())).unwrap_err();
            assert!(refused.is_unauthorized(), "{refused:?}");
            let token = Token::new(TOKEN);
            let call = |request: Request| send(address, &request.with_token(token.as_ref()));

            let code: PairingCode = parse(&call(Request::pairing_code())).expect("the codes");
            assert!(code.qr_payload.starts_with("MT:"));

            // Open the configuration in the editor, break it, validate: the loader's
            // diagnostic with its position.
            let document: Document = parse(&call(Request::read(File::Config))).expect("the file");
            assert!(!document.toml.contains(TOKEN), "{}", document.toml);
            let mut editor = Editor::open(File::Config, document);
            let original = editor.text.clone();
            editor.text = original.replace("discriminator = 2049", "discriminator = 5000");
            editor.validated(parse(&call(editor.validate_request())));
            assert_eq!(
                editor.notice.as_ref().map(|notice| notice.level),
                Some(Level::Bad)
            );
            assert_eq!(editor.diagnostics.len(), 1, "{:?}", editor.diagnostics);
            assert!(editor.diagnostics[0].line > 1 && editor.diagnostics[0].column > 1);

            // A valid change, but the file changed on the machine meanwhile: refused, shown,
            // nothing written.
            editor.text = original.replace("discriminator = 2049", "discriminator = 2050");
            let on_disk = fs::read_to_string(&config).expect("read the configuration");
            let by_hand = format!("# edited by hand\n{on_disk}");
            fs::write(&config, &by_hand).expect("change the file by hand");
            let request = editor.write_request();
            let sent = request.body.clone().unwrap_or_default();
            editor.written(&sent, parse(&call(request)));
            assert!(editor.has_conflict(), "{:?}", editor.notice);
            assert_eq!(fs::read_to_string(&config).expect("read"), by_hand);

            // Load the current version, change it, save: written with its secrets and comments.
            let document: Document = parse(&call(Request::read(File::Config))).expect("the file");
            let mut editor = Editor::open(File::Config, document);
            assert!(editor.text.starts_with("# edited by hand"));
            editor.text = editor
                .text
                .replace("discriminator = 2049", "discriminator = 2050");
            let request = editor.write_request();
            let sent = request.body.clone().unwrap_or_default();
            editor.written(&sent, parse(&call(request)));
            assert_eq!(
                editor.notice.as_ref().map(|notice| notice.level),
                Some(Level::Good),
                "{:?} {:?}",
                editor.notice,
                editor.diagnostics
            );
            assert_eq!(
                fs::read_to_string(&config).expect("read"),
                by_hand.replace("discriminator = 2049", "discriminator = 2050")
            );

            // Reload: the service reads the file again and reports; the identity of the node
            // waits for a restart, which the editor says.
            editor.reloaded(parse(&call(Request::reload())));
            let notice = editor.notice.clone().expect("a notice");
            assert_ne!(notice.level, Level::Bad, "{notice:?}");
            assert!(notice.text.contains("node.discriminator"), "{notice:?}");
            let status: Status = parse(&call(Request::status())).expect("the status");
            assert_eq!(status.reload.expect("the last reload").trigger, "api");

            let log = service.kill().join("\n");
            assert!(!log.contains(TOKEN), "the log contains the token");
        }

        /// The device page of the UI against the running service: the forms come from the
        /// service's schemas, the new device goes into the devices file the configuration
        /// names, and a reload bridges it.
        #[cfg(all(feature = "role-bridge", feature = "adapter-mqtt"))]
        #[test]
        fn the_forms_add_a_device_to_the_devices_file_of_the_running_service() {
            use matter_rs_ui_core::api::{Devices, Validation, Written};
            use matter_rs_ui_core::document::Path;
            use matter_rs_ui_core::form::{self, Context, Edit, Section};
            use matter_rs_ui_core::schema::Schemas;

            let directory = scratch("ui-forms");
            let config = config_with(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n\
                     \n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1\"\n"
                ),
            );
            // `devices_file` is a key of the document itself, so it stands before the tables.
            let text = fs::read_to_string(&config).expect("read the configuration");
            fs::write(&config, format!("devices_file = \"devices.toml\"\n{text}"))
                .expect("name the devices file");
            let devices_path = directory.join("devices.toml");
            let comment = "# Devices of the test; kept by hand.\n";
            fs::write(&devices_path, comment).expect("write the devices file");

            let service = Service::start(&config);
            let address = listen_address(&service);
            service.wait_for(READY, START_TIMEOUT);
            let token = Token::new(TOKEN);
            let call = |request: Request| send(address, &request.with_token(token.as_ref()));

            // What the page loads.
            let schemas: Schemas = parse(&call(Request::schema())).expect("the schemas");
            let configuration: Document =
                parse(&call(Request::read(File::Config))).expect("the configuration");
            let context = Context::new(schemas, &configuration.toml);
            let (file, document) = form::target(
                Section::Devices,
                configuration,
                parse(&call(Request::read(File::Devices))),
            )
            .expect("the file of the devices");
            assert_eq!(file, File::Devices);
            let mut editor = Editor::open(file, document);
            assert!(
                form::entries(&context, &editor.text, Section::Devices)
                    .expect("the forms")
                    .is_empty()
            );

            // What the user does in the form of a new device.
            let device = Path::keys(&["devices", "porch"]);
            let edits = [
                Edit::AddEntry {
                    path: Section::Devices.path(),
                    key: String::from("porch"),
                },
                Edit::Set {
                    path: device.key("kind"),
                    text: String::from("on-off-light"),
                },
                Edit::Set {
                    path: device.key("adapter"),
                    text: String::from("home"),
                },
                Edit::Set {
                    path: device.key("mapping").key("source"),
                    text: String::from("lights/porch"),
                },
            ];
            for edit in &edits {
                editor.text = form::apply(&context, &editor.text, edit)
                    .unwrap_or_else(|error| panic!("{edit:?}: {error}"));
            }

            // Validate, save, reload.
            let checked: Validation = parse(&call(editor.validate_request())).expect("checked");
            assert!(checked.valid, "{:?}", checked.diagnostics);
            let request = editor.write_request();
            let sent = request.body.clone().unwrap_or_default();
            let written: Result<Written, _> = parse(&call(request));
            editor.written(&sent, written);
            assert_eq!(
                editor.notice.as_ref().map(|notice| notice.level),
                Some(Level::Good),
                "{:?} {:?}",
                editor.notice,
                editor.diagnostics
            );
            let on_disk = fs::read_to_string(&devices_path).expect("read the devices file");
            assert!(on_disk.starts_with(comment), "{on_disk}");
            assert!(on_disk.contains("[devices.porch]"), "{on_disk}");

            editor.reloaded(parse(&call(Request::reload())));
            let notice = editor.notice.clone().expect("a notice");
            assert_eq!(notice.level, Level::Good, "{notice:?}");
            assert!(notice.text.contains("porch"), "{notice:?}");
            let devices: Devices = parse(&call(Request::devices())).expect("the devices");
            assert!(
                devices.devices.iter().any(|device| device.key == "porch"),
                "{devices:?}"
            );
            drop(service.kill());
        }
    }
}

/// The controller of the service as a process: the mode, the control socket, the command
/// line and the management API over it, without a device. What needs a device is in the
/// interop harness, which drives the same binary.
#[cfg(all(unix, feature = "role-controller"))]
mod controller {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{
        PASSCODE, READY, START_TIMEOUT, STOP_TIMEOUT, Service, fs, matter_rs, pairing_codes,
        run_once, scratch, write_private,
    };

    /// A pairing code in the right form that no device on the test's network answers to: the
    /// well-known code of the development passcode with discriminator 3840.
    const DEVICE_CODE: &str = "34970112332";
    const DEVICE_QR: &str = "MT:Y.K9042C00KA0648G00";
    /// The last line of a start in controller mode: the controller runs and is reachable.
    const STARTED: &str = "control socket listening";

    /// A configuration in controller mode that fetches no trust roots, with `extra` appended.
    fn controller_config(directory: &Path, extra: &str) -> PathBuf {
        let path = directory.join("config.toml");
        let text = format!(
            "mode = \"controller\"\n\n\
             [node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n\
             [network]\nipv4 = true\nipv6 = false\nport = 0\n\n\
             [state]\ndir = \"state\"\n\n\
             [log]\nlevel = \"debug\"\n\n\
             [bridge]\n\n\
             [controller.attestation.dcl]\nenabled = false\n{extra}"
        );
        write_private(&path, &text);
        path
    }

    fn nodes(state: &Path) -> Command {
        let mut command = matter_rs();
        command.arg("nodes").arg("--state-dir").arg(state);
        command
    }

    fn socket(state: &Path) -> PathBuf {
        state.join("control.sock")
    }

    /// The JSON a `nodes --json` command printed on standard output.
    fn json_of(command: &mut Command) -> (Option<i32>, serde_json::Value) {
        let output = command.output().expect("run matter-rs");
        let text = String::from_utf8_lossy(&output.stdout);
        let json = serde_json::from_str(text.trim())
            .unwrap_or_else(|error| panic!("no JSON ({error}): {text}"));
        (output.status.code(), json)
    }

    #[test]
    fn controller_mode_runs_the_controller_next_to_the_bridge() {
        let directory = scratch("controller-mode");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for(STARTED, START_TIMEOUT);

        // The socket is for the service's user only.
        let mode = fs::metadata(socket(&state))
            .expect("the control socket")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");

        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("controller: running"), "{text}");
        assert!(
            text.contains("nodes: 0 of at most 128, 0 subscribed"),
            "{text}"
        );
        assert!(text.contains("ledgers: none"), "{text}");
        // The state directory is also found through the configuration file.
        let (code, text) = run_once(
            matter_rs()
                .arg("--config")
                .arg(&config)
                .args(["nodes", "list"]),
        );
        assert_eq!(code, Some(0), "{text}");
        assert!(text.starts_with("no nodes"), "{text}");

        let (code, state_json) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{state_json}");
        assert_eq!(state_json["state"], "running");
        assert_eq!(state_json["fabric"]["node_id"], 1);
        let fabric = state_json["fabric"]["fabric_id"]
            .as_str()
            .expect("an id")
            .to_owned();

        let (code, refused) = json_of(nodes(&state).args(["--json", "show", "7"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "unknown_node");
        let (code, text) = run_once(nodes(&state).args(["remove", "7"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("the controller has no node 7"), "{text}");
        let (code, text) = run_once(nodes(&state).args(["discover", "--window", "1"]));
        assert_eq!(code, Some(0), "{text}");

        // Windows and administrators are of a node the controller has.
        let (code, text) = run_once(nodes(&state).args(["window", "open", "7"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("the controller has no node 7"), "{text}");
        let (code, refused) = json_of(nodes(&state).args(["--json", "window", "close", "7"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "unknown_node");
        let (code, refused) = json_of(nodes(&state).args(["--json", "admins", "list", "7"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "unknown_node");
        let (code, text) = run_once(nodes(&state).args(["admins", "remove", "7", "2", "--yes"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("the controller has no node 7"), "{text}");
        // A window stays open for 3 to 15 minutes; anything else is wrong usage and never
        // reaches the service.
        for minutes in ["0", "2", "16", "900", "x"] {
            let (code, text) =
                run_once(nodes(&state).args(["window", "open", "7", "--minutes", minutes]));
            assert_eq!(code, Some(2), "{minutes}: {text}");
        }
        for arguments in [
            &["admins", "remove", "7", "0", "--yes"][..],
            &["admins", "remove", "7", "255", "--yes"],
            &["admins", "remove", "7", "2", "--fabric-id", "xyz"],
            &["admins", "remove", "7"],
        ] {
            let (code, text) = run_once(nodes(&state).args(arguments));
            assert_eq!(code, Some(2), "{arguments:?}: {text}");
        }

        // A clean stop removes the socket; the next start is the same controller.
        service.signal("TERM");
        let (status, output, elapsed) = service.wait_exit(STOP_TIMEOUT);
        assert!(status.success(), "{}", output.join("\n"));
        assert!(elapsed < STOP_TIMEOUT);
        assert!(!socket(&state).exists(), "the socket is left behind");
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs controller runs"), "{text}");

        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        let (_, again) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(again["fabric"]["fabric_id"], fabric.as_str());
        drop(service.kill());

        // A killed service leaves its socket; the command says so, and the next start
        // replaces it.
        assert!(socket(&state).exists());
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(1), "{text}");
        assert!(
            text.contains("a service that was killed left behind"),
            "{text}"
        );
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        drop(service.kill());
    }

    /// The controller's own devices are a source: no hint in controller mode, though no
    /// adapter is configured.
    #[test]
    fn controller_mode_without_adapters_is_not_told_it_has_no_source() {
        let directory = scratch("controller-no-adapter");
        let config = controller_config(&directory, "");
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        let output = service.kill().join("\n");
        assert!(!output.contains(super::NO_SOURCE), "{output}");
    }

    /// The controller, without any adapter, commissions a device over the network of the
    /// test: a second service of the same binary, a bridge with the test attestation.
    #[test]
    fn controller_mode_commissions_a_device() {
        const DEVICE_PASSCODE: u32 = 52_184_637;
        let device_directory = scratch("controller-commission-device");
        let device_config = device_directory.join("config.toml");
        write_private(
            &device_config,
            &format!(
                "[node]\npasscode = {DEVICE_PASSCODE}\ndiscriminator = 3331\n\n\
                 [network]\nipv4 = true\nipv6 = false\nport = 0\n\n\
                 [state]\ndir = \"state\"\n\n\
                 [bridge]\n"
            ),
        );
        let (manual_code, _) = pairing_codes(&device_config);
        let device = Service::start(&device_config);
        device.wait_for(READY, START_TIMEOUT);

        let directory = scratch("controller-commission");
        // The device is a development device: its certificates are the test ones.
        let config = controller_config(
            &directory,
            "\n[controller.attestation]\naccept = [\"unknown-root\", \"certificate-expired\", \
             \"test-declaration-signer\", \"unknown-declaration-signer\"]\n",
        );
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);

        let code_file = directory.join("code");
        write_private(&code_file, &format!("{manual_code}\n"));
        // The service gives a commissioning up after three minutes, so this ends.
        let (code, text) = run_once(
            nodes(&state)
                .args(["commission", "--label", "device", "--code-file"])
                .arg(&code_file),
        );
        assert_eq!(code, Some(0), "{text}\n{}", service.describe());

        // The node is on the controller's list, and its structure and values arrive.
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let (code, list) = json_of(nodes(&state).args(["--json", "list"]));
            assert_eq!(code, Some(0), "{list}");
            let entry = &list["nodes"][0];
            if entry["label"] == "device" && entry["state"] == "subscribed" {
                break;
            }
            assert!(Instant::now() < deadline, "{list}");
            std::thread::sleep(Duration::from_millis(100));
        }
        let (_, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(status["nodes"]["count"], 1, "{status}");

        // The device knows it has been commissioned.
        device.wait_for("commissioning state changed", START_TIMEOUT);
        drop(service.kill());
        drop(device.kill());
    }

    #[test]
    fn bridge_mode_has_no_controller() {
        let directory = scratch("controller-bridge-mode");
        let config = controller_config(&directory, "");
        let text = fs::read_to_string(&config).expect("read the configuration");
        write_private(
            &config,
            &text.replace("mode = \"controller\"", "mode = \"bridge\""),
        );
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        assert!(!socket(&state).exists());
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs controller runs"), "{text}");
        assert!(text.contains("mode = \"controller\""), "{text}");
        let output = service.kill().join("\n");
        assert!(!output.contains(STARTED), "{output}");
        // The section without the mode is a warning, not a controller.
        assert!(output.contains("has no effect in bridge mode"), "{output}");
        // No fabric came into being.
        let stored: Vec<String> = fs::read_dir(&state)
            .expect("the state directory")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !stored.iter().any(|name| name.contains("controller")),
            "{stored:?}"
        );
    }

    #[test]
    fn the_socket_takes_any_bytes_without_a_panic() {
        let directory = scratch("controller-socket");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);

        let mut stream = UnixStream::connect(socket(&state)).expect("the socket answers");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("set the timeout");
        let mut reader = BufReader::new(stream.try_clone().expect("a second handle"));
        let mut answer = |line: &[u8]| {
            stream.write_all(line).expect("written");
            stream.write_all(b"\n").expect("written");
            let mut reply = String::new();
            reader.read_line(&mut reply).expect("an answer");
            serde_json::from_str::<serde_json::Value>(&reply)
                .unwrap_or_else(|error| panic!("no JSON ({error}): {reply:?}"))
        };
        let long = vec![b'{'; 200_000];
        for line in [
            &b"\xFF\xFE\x00\x01"[..],
            b"",
            b"}{",
            b"{\"v\":1,\"op\":\"node\",\"node\":\"1\"}",
            b"{\"v\":1,\"op\":\"commission\",\"code\":17}",
            &long,
        ] {
            let reply = answer(line);
            assert_eq!(reply["error"]["code"], "invalid_request", "{reply}");
        }
        assert_eq!(
            answer(b"{\"v\":9,\"op\":\"state\"}")["error"]["code"],
            "unsupported_version"
        );
        assert_eq!(
            answer(b"{\"v\":1,\"op\":\"state\"}")["ok"]["state"],
            "running"
        );

        // A connection that is dropped in the middle of a line does no harm either.
        let mut half = UnixStream::connect(socket(&state)).expect("the socket answers");
        half.write_all(b"{\"v\":1,\"op\":").expect("written");
        drop(half);
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        let output = service.kill().join("\n");
        assert!(!output.contains("panicked"), "{output}");
    }

    /// The command line of a process, as every user of the machine can read it.
    fn command_line(pid: u32) -> String {
        let bytes = fs::read(format!("/proc/{pid}/cmdline")).expect("the process runs");
        String::from_utf8_lossy(&bytes).replace('\0', " ")
    }

    #[test]
    fn a_pairing_code_is_in_no_log_line_and_in_no_process_list() {
        let directory = scratch("controller-secrets");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        let (manual_code, qr_text) = pairing_codes(&config);
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);

        // The code comes from a file: the command line names the file, not the code.
        let code_file = directory.join("code");
        write_private(&code_file, &format!("{DEVICE_CODE}\n"));
        let mut child = nodes(&state)
            .arg("commission")
            .arg("--code-file")
            .arg(&code_file)
            .args(["--label", "lamp"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the command");
        let mut progress = BufReader::new(child.stderr.take().expect("standard error"));
        let mut shown = String::new();
        // The steps arrive as they happen: the first one while the device is looked for.
        while !shown.contains("discovering") {
            let mut line = String::new();
            let read = progress.read_line(&mut line).expect("a line");
            assert!(read > 0, "the command ended early: {shown}");
            shown.push_str(&line);
        }
        let seen = command_line(child.id());
        assert!(seen.contains("commission"), "{seen}");
        assert!(!seen.contains(DEVICE_CODE), "{seen}");
        assert!(!command_line(service.child.id()).contains(DEVICE_CODE));

        // A second commissioning meanwhile is refused by name; this code comes on standard
        // input.
        let mut second = nodes(&state)
            .args(["--json", "commission"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the command");
        second
            .stdin
            .take()
            .expect("standard input")
            .write_all(format!("{DEVICE_QR}\n").as_bytes())
            .expect("written");
        let refused = second.wait_with_output().expect("the command ends");
        assert_eq!(refused.status.code(), Some(1));
        let answer: serde_json::Value =
            serde_json::from_slice(&refused.stdout).expect("a JSON answer");
        assert_eq!(
            answer["error"]["code"], "commissioning_in_progress",
            "{answer}"
        );

        // Ctrl-C cancels the first one, and the command waits for the service to say so.
        let status = Command::new("kill")
            .arg("-INT")
            .arg(child.id().to_string())
            .status()
            .expect("run kill");
        assert!(status.success());
        let mut rest = String::new();
        progress.read_to_string(&mut rest).expect("the rest");
        let status = child.wait().expect("the command ends");
        assert_eq!(status.code(), Some(1), "{shown}{rest}");
        assert!(
            rest.contains("the commissioning was cancelled (requested)"),
            "{rest}"
        );
        assert!(rest.contains("still commissionable"), "{rest}");

        // A code that has not the form of one is refused before it is sent anywhere.
        let (code, text) = run_once(
            nodes(&state)
                .arg("commission")
                .arg("--code-file")
                .arg(&config),
        );
        assert_eq!(code, Some(1), "{text}");
        assert!(!text.contains(&PASSCODE.to_string()), "{text}");

        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0));
        assert_eq!(status["commissioning"]["state"], "cancelled");
        assert_eq!(status["nodes"]["count"], 0);

        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success());
        let log = output.join("\n");
        assert!(log.contains("commissioning started"), "{log}");
        assert!(log.contains("cancelling the commissioning"), "{log}");
        for (name, secret) in [
            ("device's manual code", DEVICE_CODE.to_owned()),
            ("device's QR text", DEVICE_QR.to_owned()),
            ("passcode", PASSCODE.to_string()),
            ("manual pairing code", manual_code),
            ("QR text", qr_text),
        ] {
            assert!(!log.contains(&secret), "the log contains the {name}");
            assert!(
                !status.to_string().contains(&secret),
                "the state contains the {name}"
            );
        }
        assert!(
            !log.contains("MT:"),
            "the log contains an onboarding payload"
        );
    }

    /// Bluetooth is switched on and the Bluetooth service of the system cannot be reached
    /// (the bus the service is pointed at does not exist, as in a container): the service
    /// starts, says why in its state, goes on over the network, and the Wi-Fi network of a
    /// commissioning is in no log line, no answer and no process list.
    #[cfg(all(feature = "ble", target_os = "linux"))]
    #[test]
    fn bluetooth_that_cannot_be_reached_never_stops_the_service() {
        const DEFAULT_PASSWORD: &str = "default-wifi-password-1618";
        const OWN_PASSWORD: &str = "own-wifi-password-2718";
        const DEFAULT_NAME: &str = "default-network-of-the-test";
        const OWN_NAME: &str = "own-network-of-the-test";
        let directory = scratch("controller-bluetooth-unreachable");
        let config = controller_config(
            &directory,
            &format!(
                "\n[controller.wifi]\nssid = \"{DEFAULT_NAME}\"\n\
                 password = \"{DEFAULT_PASSWORD}\"\n\n[bluetooth]\n"
            ),
        );
        let state = directory.join("state");
        // Never the bus of this machine: an address nothing listens on.
        let bus = format!("unix:path={}", directory.join("no-such-bus").display());
        let service = Service::start_with_env(&config, &[("DBUS_SYSTEM_BUS_ADDRESS", &bus)]);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for(STARTED, START_TIMEOUT);
        service.wait_for("Bluetooth is not available", START_TIMEOUT);

        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["state"], "running");
        assert_eq!(status["bluetooth"]["enabled"], true);
        assert_eq!(status["bluetooth"]["available"], false);
        assert_eq!(status["bluetooth"]["reason"], "service-unreachable");
        assert_eq!(status["bluetooth"]["default_wifi"], true);
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("service-unreachable"), "{text}");

        // The network is searched as before; Bluetooth alone is refused with the reason.
        let (code, found) = json_of(nodes(&state).args(["--json", "discover", "--window", "1"]));
        assert_eq!(code, Some(0), "{found}");
        assert!(found["devices"].is_array(), "{found}");
        let (code, refused) = json_of(nodes(&state).args([
            "--json",
            "discover",
            "--window",
            "1",
            "--over",
            "bluetooth",
        ]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "bluetooth_unavailable");
        assert_eq!(refused["error"]["reason"], "service-unreachable");

        // A commissioning with a network of its own goes on over the network: the password
        // comes from a file, so the command line names the file.
        let code_file = directory.join("code");
        write_private(&code_file, &format!("{DEVICE_CODE}\n"));
        let password_file = directory.join("wifi-password");
        write_private(&password_file, &format!("{OWN_PASSWORD}\n"));
        let mut child = nodes(&state)
            .arg("commission")
            .arg("--code-file")
            .arg(&code_file)
            .args(["--wifi-ssid", OWN_NAME])
            .arg("--wifi-password-file")
            .arg(&password_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the command");
        let mut progress = BufReader::new(child.stderr.take().expect("standard error"));
        let mut shown = String::new();
        while !shown.contains("discovering") {
            let mut line = String::new();
            let read = progress.read_line(&mut line).expect("a line");
            assert!(read > 0, "the command ended early: {shown}");
            shown.push_str(&line);
        }
        for process in [child.id(), service.child.id()] {
            let seen = command_line(process);
            assert!(!seen.contains(OWN_PASSWORD), "{seen}");
            assert!(!seen.contains(DEFAULT_PASSWORD), "{seen}");
            assert!(!seen.contains(DEVICE_CODE), "{seen}");
        }
        let (code, running) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0));
        assert_eq!(running["commissioning"]["state"], "running", "{running}");
        let status = Command::new("kill")
            .arg("-INT")
            .arg(child.id().to_string())
            .status()
            .expect("run kill");
        assert!(status.success());
        let mut rest = String::new();
        progress.read_to_string(&mut rest).expect("the rest");
        assert_eq!(child.wait().expect("the command ends").code(), Some(1));

        let (code, ended) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0));
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success());
        let log = output.join("\n");
        assert!(log.contains("commissioning started"), "{log}");
        let said = [
            log,
            shown,
            rest,
            running.to_string(),
            ended.to_string(),
            refused.to_string(),
        ]
        .join("\n");
        for secret in [
            OWN_PASSWORD,
            DEFAULT_PASSWORD,
            OWN_NAME,
            DEFAULT_NAME,
            DEVICE_CODE,
        ] {
            assert!(!said.contains(secret), "something names {secret}");
        }
    }

    #[test]
    fn a_registry_that_cannot_be_read_leaves_the_bridge_running() {
        let directory = scratch("controller-corrupt");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        // A first run creates the fabric; then the list of nodes is damaged.
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        service.signal("TERM");
        let (exit, _, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success());
        let index = state.join("controller%2Fnodes%2Findex");
        write_private(&index, "\u{1}this is no list of nodes");

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("the node registry cannot be loaded", START_TIMEOUT);
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("controller: failed"), "{text}");
        assert!(text.contains("controller/nodes/index"), "{text}");
        let (code, refused) = json_of(nodes(&state).args(["--json", "list"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "controller_unavailable");
        // The record is left as it is, for a backup to replace.
        assert_eq!(
            fs::read(&index).expect("the record"),
            b"\x01this is no list of nodes"
        );
        // The bridge is as commissionable as ever, and stops cleanly.
        let (code, text) = run_once(
            matter_rs()
                .arg("commissioning")
                .arg("--state-dir")
                .arg(&state)
                .arg("open"),
        );
        assert_eq!(code, Some(0), "{text}");
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
    }

    #[test]
    fn a_fabric_id_that_cannot_be_read_leaves_the_bridge_running() {
        let directory = scratch("controller-fabric-id");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        fs::create_dir_all(&state).expect("the state directory");
        write_private(&state.join("service%2Fcontroller-fabric-id"), "not an id");
        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("the controller did not start", START_TIMEOUT);
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("controller: failed"), "{text}");
        assert!(text.contains("service/controller-fabric-id"), "{text}");
        drop(service.kill());
    }

    #[test]
    fn a_ledger_that_cannot_be_reached_delays_nothing() {
        let directory = scratch("controller-ledger");
        let config = controller_config(&directory, "");
        // The ledger is on, and every request to it goes to a proxy nobody listens on: a
        // machine without a network, and no request leaves the test.
        let text = fs::read_to_string(&config).expect("read the configuration");
        write_private(&config, &text.replace("enabled = false", "enabled = true"));
        let state = directory.join("state");
        let service = Service::start_with_env(
            &config,
            &[
                ("HTTPS_PROXY", "http://127.0.0.1:1"),
                ("https_proxy", "http://127.0.0.1:1"),
                ("NO_PROXY", ""),
                ("no_proxy", ""),
            ],
        );
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for(STARTED, START_TIMEOUT);
        service.wait_for("the cached roots stay in use", START_TIMEOUT);
        let deadline = Instant::now() + START_TIMEOUT;
        let status = loop {
            let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
            assert_eq!(code, Some(0), "{status}");
            if !status["attestation"]["trust"]["last_error"].is_null() {
                break status;
            }
            assert!(Instant::now() < deadline, "{status}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(status["state"], "running");
        assert_eq!(
            status["attestation"]["trust"]["ledgers"],
            serde_json::json!(["mainnet"])
        );
        assert_eq!(status["attestation"]["trust"]["roots"], 0);
        assert!(status["attestation"]["trust"]["last_refresh"].is_null());
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("ledger: last fetch failed"), "{text}");
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
    }

    #[test]
    fn a_state_directory_that_takes_no_writes_is_reported() {
        let directory = scratch("controller-read-only");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);

        fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).expect("set the mode");
        let restore = || {
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("set the mode");
        };
        if fs::write(state.join("probe"), b"").is_ok() {
            // Root writes wherever it likes: nothing to observe.
            restore();
            drop(service.kill());
            eprintln!("skipped: this user can write into a read-only directory");
            return;
        }
        // A commissioning needs a node id on record before a device is touched.
        let (code, refused) = {
            let mut child = nodes(&state)
                .args(["--json", "commission"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("start the command");
            child
                .stdin
                .take()
                .expect("standard input")
                .write_all(DEVICE_CODE.as_bytes())
                .expect("written");
            let output = child.wait_with_output().expect("the command ends");
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("a JSON answer");
            (output.status.code(), json)
        };
        restore();
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "storage", "{refused}");
        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["state"], "running");
        assert!(
            status["storage"]["last_error"]["message"].is_string(),
            "{status}"
        );
        // The bridge was not touched by it.
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
    }

    /// Thread networks through the running service and its command line: a dataset comes
    /// from a file or from standard input and is never an argument; what is known is listed,
    /// shown, made the default and forgotten, and kept over a restart in a file only the
    /// user of the service can read; and no output and no log line has an octet of a key.
    #[cfg(feature = "thread")]
    #[test]
    fn thread_networks_are_kept_through_the_command_line_and_their_keys_are_never_shown() {
        // The dataset of the chip-tool guide of the Matter SDK
        // (docs/development_controllers/chip-tool/chip_tool_guide.md of connectedhomeip) and
        // an active dataset of the command line reference of OpenThread
        // (src/cli/README_DATASET.md); their keys are public.
        const HOME: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
        const HOME_KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";
        const HOME_PSKC: &str = "b92f8c7fbb4f9f3e08492ee3915fbd2f";
        const GARDEN: &str = "0e08000000000001000000030000164a0300001735060004001fffe00208b182e6a17996cecc0708fd3f363fa8f1b0bc0510ebb6f6a447c96e1542176df3a834ac0e030f4f70656e5468726561642d3663393901026c99041096e9cdfe1eb1363a3676e2b94df0271b0c0402a0f7f8";
        const GARDEN_KEY: &str = "ebb6f6a447c96e1542176df3a834ac0e";

        fn thread(state: &Path) -> Command {
            let mut command = matter_rs();
            command.arg("thread").arg("--state-dir").arg(state);
            command
        }

        /// Runs the command with `input` on its standard input.
        fn with_input(command: &mut Command, input: &str) -> (Option<i32>, String) {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start the command");
            child
                .stdin
                .take()
                .expect("standard input")
                .write_all(input.as_bytes())
                .expect("written");
            let output = child.wait_with_output().expect("the command ends");
            (
                output.status.code(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
            )
        }

        fn octets(hex: &str) -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hexadecimal"))
                .collect()
        }

        /// The files below `directory` that hold `needle`.
        fn holding(directory: &Path, needle: &[u8], found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(directory).expect("a directory") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    holding(&path, needle, found);
                } else if fs::read(&path)
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|part| part == needle))
                {
                    found.push(path);
                }
            }
        }

        let directory = scratch("controller-thread");
        let config = controller_config(&directory, "\n[thread]\n");
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        let said = std::cell::RefCell::new(String::new());
        let say = |(code, text): (Option<i32>, String), expected: i32| {
            assert_eq!(code, Some(expected), "{text}");
            said.borrow_mut().push_str(&text);
            text
        };

        let text = say(run_once(thread(&state).arg("list")), 0);
        assert!(text.starts_with("no Thread network is known"), "{text}");
        let text = say(run_once(nodes(&state).arg("status")), 0);
        assert!(text.contains("thread: no network is known"), "{text}");

        // From a file: the command line names the file, and the name of the network.
        let file = directory.join("home.dataset");
        write_private(&file, &format!("{HOME}\n"));
        let text = say(
            run_once(
                thread(&state)
                    .arg("import")
                    .arg("--file")
                    .arg(&file)
                    .args(["--name", "home"]),
            ),
            0,
        );
        assert_eq!(
            text,
            "Thread network home imported; it is the default network\n"
        );
        // From standard input, under the name the dataset has.
        let text = say(
            with_input(thread(&state).args(["--json", "import"]), GARDEN),
            0,
        );
        let garden: serde_json::Value = serde_json::from_str(text.trim()).expect("JSON");
        assert_eq!(garden["name"], "OpenThread-6c99", "{garden}");
        assert_eq!(garden["default"], false, "{garden}");
        assert_eq!(garden["has_network_key"], true, "{garden}");
        // The same network again, from `-`: its dataset is replaced and its name stays.
        let text = say(
            with_input(thread(&state).args(["import", "--file", "-"]), HOME),
            0,
        );
        assert_eq!(
            text,
            "Thread network home updated with its new dataset; it is the default network\n"
        );

        // What is no dataset is refused, and what was read is not repeated.
        let text = say(
            with_input(thread(&state).arg("import"), &format!("{HOME}zz")),
            1,
        );
        assert!(text.contains("not hexadecimal"), "{text}");
        assert!(text.contains("ot-ctl dataset active -x"), "{text}");
        let text = say(with_input(thread(&state).arg("import"), ""), 1);
        assert!(text.contains("the dataset is empty"), "{text}");
        // A dataset is no argument: there is no place for one.
        let text = say(run_once(thread(&state).args(["import", "0e08"])), 2);
        assert!(text.contains("unexpected argument"), "{text}");
        let help = say(run_once(thread(&state).args(["import", "--help"])), 0);
        let options: Vec<&str> = help
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with("--"))
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert_eq!(
            options,
            [
                "--config",
                "--file",
                "--state-dir",
                "--json",
                "--name",
                "--default"
            ],
            "{help}"
        );

        let (code, list) = json_of(thread(&state).args(["--json", "list"]));
        assert_eq!(code, Some(0), "{list}");
        said.borrow_mut().push_str(&list.to_string());
        assert_eq!(list["default"], "home", "{list}");
        assert_eq!(list["networks"].as_array().map(Vec::len), Some(2), "{list}");
        let text = say(run_once(thread(&state).arg("list")), 0);
        assert!(text.contains("4fe76e9a8b5edaf5"), "{text}");
        assert!(text.contains("b182e6a17996cecc"), "{text}");

        let text = say(run_once(thread(&state).args(["show", "home"])), 0);
        assert!(
            text.starts_with("Thread network home (the default network)\n"),
            "{text}"
        );
        assert!(text.contains("  channel: 19\n"), "{text}");
        assert!(
            text.contains("  network key: present (never shown)\n"),
            "{text}"
        );
        let text = say(run_once(thread(&state).args(["show", "attic"])), 1);
        assert!(text.contains("matter-rs thread list"), "{text}");

        let text = say(
            run_once(thread(&state).args(["default", "OpenThread-6c99"])),
            0,
        );
        assert_eq!(text, "the default Thread network is OpenThread-6c99\n");

        // A search for border routers asks the local network; who answers is not the
        // test's to say, only that the answer is one.
        let (code, routers) = json_of(thread(&state).args(["--json", "routers", "--window", "1"]));
        said.borrow_mut().push_str(&routers.to_string());
        match code {
            Some(0) => assert!(routers["border_routers"].is_array(), "{routers}"),
            // A machine without any network interface cannot ask.
            _ => assert_eq!(routers["error"]["code"], "internal", "{routers}"),
        }

        // The network of a commissioning is one that is known, and of a device that is
        // found over Bluetooth.
        let text = say(
            with_input(
                nodes(&state).args(["commission", "--thread-network", "attic"]),
                DEVICE_CODE,
            ),
            1,
        );
        assert!(text.contains("attic"), "{text}");
        assert!(text.contains("matter-rs thread list"), "{text}");
        let text = say(
            with_input(
                nodes(&state).args([
                    "commission",
                    "--over",
                    "network",
                    "--thread-network",
                    "home",
                ]),
                DEVICE_CODE,
            ),
            2,
        );
        assert!(
            text.contains("with `--over network` no device is given one"),
            "{text}"
        );

        // What is known is one record in the state directory, for the service's user only.
        let mut files = Vec::new();
        holding(&state, &octets(HOME_KEY), &mut files);
        assert_eq!(files.len(), 1, "{files:?}");
        let mode = fs::metadata(&files[0])
            .expect("the record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        let mode = fs::metadata(&state)
            .expect("the state directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");

        // A restart knows the same networks.
        service.signal("TERM");
        let (exit, mut output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        let text = say(run_once(nodes(&state).arg("status")), 0);
        assert!(
            text.contains("thread: 2 known, the default network is OpenThread-6c99\n"),
            "{text}"
        );
        let text = say(
            run_once(thread(&state).args(["forget", "OpenThread-6c99"])),
            0,
        );
        assert_eq!(
            text,
            "Thread network OpenThread-6c99 forgotten; the default network is home\n"
        );
        let text = say(run_once(thread(&state).args(["forget", "home"])), 0);
        assert_eq!(
            text,
            "Thread network home forgotten; no network is known any more\n"
        );
        // Nothing of a forgotten network stays behind.
        let mut files = Vec::new();
        holding(&state, &octets(HOME_KEY), &mut files);
        holding(&state, &octets(GARDEN_KEY), &mut files);
        assert_eq!(files, Vec::<PathBuf>::new());

        service.signal("TERM");
        let (exit, more, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", more.join("\n"));
        output.extend(more);
        let log = output.join("\n");
        assert!(log.contains("Thread network imported"), "{log}");
        assert!(log.contains("Thread network forgotten"), "{log}");
        let said = said.borrow().clone();
        for secret in [HOME_KEY, HOME_PSKC, GARDEN_KEY, HOME, GARDEN] {
            for (name, text) in [("the log", &log), ("an output", &said)] {
                assert!(
                    !text.contains(secret) && !text.contains(&secret.to_uppercase()),
                    "{name} holds {secret}"
                );
            }
        }
    }

    /// A service whose configuration has no `[thread]` section answers by name, and so does
    /// the command without a service.
    #[cfg(feature = "thread")]
    #[test]
    fn thread_networks_need_their_section() {
        let directory = scratch("controller-no-thread");
        let config = controller_config(&directory, "");
        let state = directory.join("state");
        let service = Service::start(&config);
        service.wait_for(STARTED, START_TIMEOUT);
        let thread = |arguments: &[&str]| {
            let mut command = matter_rs();
            command.arg("thread").arg("--state-dir").arg(&state);
            command.args(arguments);
            command.stdin(Stdio::null());
            command
        };
        let (code, refused) = json_of(&mut thread(&["--json", "list"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(refused["error"]["code"], "thread_not_enabled", "{refused}");
        let (code, text) = run_once(&mut thread(&["show", "home"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("`[thread]` section"), "{text}");
        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["thread"]["enabled"], false, "{status}");
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("thread: not switched on"), "{text}");
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));

        let (code, text) = run_once(&mut thread(&["list"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs controller runs"), "{text}");
    }

    /// The management API serves the same Thread networks as the command line, with the
    /// token only, and gives no key out either.
    #[cfg(all(feature = "thread", feature = "mgmt-api"))]
    #[test]
    fn the_management_api_serves_the_thread_networks() {
        use std::net::{SocketAddr, TcpStream};

        const TOKEN: &str = "e2e-thread-token-0123456789abcdef";
        const HOME: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
        const HOME_KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";

        fn http(
            address: SocketAddr,
            method: &str,
            path: &str,
            token: Option<&str>,
            body: &str,
        ) -> (u16, String) {
            let mut stream = TcpStream::connect(address).expect("connect to the management API");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            let mut request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Length: {}\r\n",
                body.len()
            );
            if let Some(token) = token {
                request.push_str(&format!("Authorization: Bearer {token}\r\n"));
            }
            request.push_str("\r\n");
            request.push_str(body);
            stream
                .write_all(request.as_bytes())
                .expect("send the request");
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).expect("read the answer");
            let answer = String::from_utf8_lossy(&answer).into_owned();
            let status = answer
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no status code in {answer:?}"));
            (status, answer)
        }

        fn body(answer: &str) -> serde_json::Value {
            let (_, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
            serde_json::from_str(body).unwrap_or_else(|error| panic!("no JSON ({error}): {body}"))
        }

        let directory = scratch("controller-thread-api");
        let config = controller_config(
            &directory,
            &format!(
                "\n[thread]\n\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\
                 token = \"{TOKEN}\"\n"
            ),
        );
        let state = directory.join("state");
        let service = Service::start(&config);
        let line = service.wait_for("management API listening", START_TIMEOUT);
        let address: SocketAddr = line
            .split_whitespace()
            .find_map(|word| word.strip_prefix("address="))
            .and_then(|address| address.parse().ok())
            .unwrap_or_else(|| panic!("no address in {line:?}"));
        service.wait_for(STARTED, START_TIMEOUT);
        let mut said = String::new();
        let mut call = |method: &str, path: &str, token: Option<&str>, body: &str| {
            let (status, answer) = http(address, method, path, token, body);
            said.push_str(&answer);
            (status, answer)
        };
        let networks = "/api/v1/controller/thread/networks";

        // Nothing without the token, not even the names.
        for (method, path) in [
            ("GET", networks),
            ("POST", networks),
            ("GET", "/api/v1/controller/thread/networks/home"),
            ("DELETE", "/api/v1/controller/thread/networks/home"),
            ("PUT", "/api/v1/controller/thread/default"),
            ("POST", "/api/v1/controller/thread/border-routers"),
        ] {
            let (status, answer) = call(method, path, None, "");
            assert_eq!(status, 401, "{method} {path}: {answer}");
        }

        let import = format!(r#"{{"dataset": "{HOME}", "name": "home"}}"#);
        let (status, answer) = call("POST", networks, Some(TOKEN), &import);
        assert_eq!(status, 200, "{answer}");
        let imported = body(&answer);
        assert_eq!(imported["name"], "home", "{imported}");
        assert_eq!(imported["default"], true, "{imported}");
        assert_eq!(imported["has_network_key"], true, "{imported}");

        // The command line shows what the API took in, and the API what the command line
        // changed.
        let (code, by_socket) = json_of(
            matter_rs()
                .arg("thread")
                .arg("--state-dir")
                .arg(&state)
                .args(["--json", "list"]),
        );
        assert_eq!(code, Some(0), "{by_socket}");
        let (status, answer) = call("GET", networks, Some(TOKEN), "");
        assert_eq!(status, 200, "{answer}");
        assert_eq!(body(&answer), by_socket);
        assert_eq!(by_socket["default"], "home");

        let (status, answer) = call(
            "GET",
            "/api/v1/controller/thread/networks/home",
            Some(TOKEN),
            "",
        );
        assert_eq!(status, 200, "{answer}");
        assert_eq!(body(&answer)["extended_pan_id"], "4fe76e9a8b5edaf5");
        let (status, answer) = call(
            "PUT",
            "/api/v1/controller/thread/default",
            Some(TOKEN),
            r#"{"name": "attic"}"#,
        );
        assert_eq!(status, 404, "{answer}");
        assert_eq!(body(&answer)["error"], "unknown_thread_network");
        let (status, answer) = call("POST", networks, Some(TOKEN), r#"{"dataset": "zz"}"#);
        assert_eq!(status, 422, "{answer}");
        assert_eq!(body(&answer)["error"], "invalid_dataset");
        let (status, answer) = call("GET", "/api/v1/controller", Some(TOKEN), "");
        assert_eq!(status, 200, "{answer}");
        assert_eq!(body(&answer)["thread"]["networks"], 1, "{answer}");

        let (status, answer) = call(
            "DELETE",
            "/api/v1/controller/thread/networks/home",
            Some(TOKEN),
            "",
        );
        assert_eq!(status, 200, "{answer}");
        assert_eq!(body(&answer)["default"], serde_json::Value::Null);

        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
        let log = output.join("\n");
        assert!(
            log.contains("import of a Thread network requested by"),
            "{log}"
        );
        for secret in [HOME_KEY, HOME] {
            assert!(!log.contains(secret), "the log holds {secret}");
            // The request of the test is not in `said`: only what the service answered.
            assert!(!said.contains(secret), "an answer holds {secret}");
        }
    }

    /// One request to the management API of a running service; the status and the JSON body.
    #[cfg(all(feature = "thread-radio", feature = "mgmt-api"))]
    fn api(
        address: std::net::SocketAddr,
        token: &str,
        method: &str,
        path: &str,
        body: &str,
    ) -> (u16, serde_json::Value) {
        let mut stream =
            std::net::TcpStream::connect(address).expect("connect to the management API");
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("set the read timeout");
        write!(
            stream,
            "{method} /api/v1/controller{path} HTTP/1.1\r\nHost: localhost\r\n\
             Connection: close\r\nAuthorization: Bearer {token}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .expect("send the request");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("read the answer");
        let answer = String::from_utf8_lossy(&answer).into_owned();
        let status = answer
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status code in {answer:?}"));
        let (_, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
        let body = serde_json::from_str(body)
            .unwrap_or_else(|error| panic!("{path}: no JSON ({error}): {body}"));
        (status, body)
    }

    /// The configuration of a service with Thread networks, a Thread radio and the
    /// management API; no real agent is asked, because the test names the bus.
    #[cfg(all(feature = "thread-radio", feature = "mgmt-api"))]
    fn radio_config(directory: &Path, token: &str) -> PathBuf {
        controller_config(
            directory,
            &format!(
                "\n[thread]\n\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n\n[management]\n\
                 enabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{token}\"\n"
            ),
        )
    }

    /// The address the management API of a starting service listens on.
    #[cfg(all(feature = "thread-radio", feature = "mgmt-api"))]
    fn api_address(service: &Service) -> std::net::SocketAddr {
        let line = service.wait_for("management API listening", START_TIMEOUT);
        line.split_whitespace()
            .find_map(|word| word.strip_prefix("address="))
            .and_then(|address| address.parse().ok())
            .unwrap_or_else(|| panic!("no address in {line:?}"))
    }

    /// The network the Thread radio is on, through both interfaces of the running service:
    /// it is forgotten only with a confirmation, it is left only when it is the one that
    /// was confirmed, and no network gets the name of a directory.
    #[cfg(all(feature = "thread-radio", feature = "mgmt-api"))]
    #[test]
    fn the_network_of_the_thread_radio_is_kept_until_it_is_confirmed() {
        use matter_rs_thread_radio::testing::{FakeBus, dataset};

        const TOKEN: &str = "e2e-thread-radio-token-0123456789";

        let hex =
            |bytes: Vec<u8>| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
        let directory = scratch("controller-thread-radio-api");
        let config = radio_config(&directory, TOKEN);
        let state = directory.join("state");
        let bus = FakeBus::start("wpan0");
        let bus_address = bus.address();
        let service =
            Service::start_with_env(&config, &[("DBUS_SYSTEM_BUS_ADDRESS", &bus_address)]);
        let address = api_address(&service);
        service.wait_for(STARTED, START_TIMEOUT);
        let api = |method: &str, path: &str, body: &str| api(address, TOKEN, method, path, body);
        let thread = |arguments: &[&str]| {
            let mut command = matter_rs();
            command.arg("thread").arg("--state-dir").arg(&state);
            command.args(arguments);
            command.stdin(Stdio::null());
            command
        };

        let (code, answer) = api("GET", "", "");
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["setup"]["thread"], "present", "{answer}");
        assert_eq!(answer["setup"]["thread_radio"], "present", "{answer}");

        for (id, name) in [(1, "home"), (2, "garden")] {
            let body = serde_json::json!({"dataset": hex(dataset(id, name, 15)), "name": name});
            let (code, answer) = api("POST", "/thread/networks", &body.to_string());
            assert_eq!(code, 200, "{answer}");
        }
        // The names a browser takes for directories, given or brought along.
        for body in [
            serde_json::json!({"dataset": hex(dataset(3, "attic", 15)), "name": ".."}),
            serde_json::json!({"dataset": hex(dataset(3, ".", 15))}),
        ] {
            let (code, answer) = api("POST", "/thread/networks", &body.to_string());
            assert_eq!(code, 400, "{answer}");
            assert_eq!(answer["error"], "invalid_request", "{answer}");
        }
        for body in [
            r#"{"confirm": true, "name": "."}"#,
            r#"{"confirm": true, "network_name": ".."}"#,
        ] {
            let (code, answer) = api("POST", "/thread/radio/form", body);
            assert_eq!(code, 400, "{answer}");
            assert_eq!(answer["error"], "invalid_request", "{answer}");
        }
        for arguments in [
            &["import", "--name", ".."][..],
            &["form", "--yes", "--name", "."],
            &["form", "--yes", "--network-name", ".."],
        ] {
            let (code, text) = run_once(&mut thread(arguments));
            assert_eq!(code, Some(2), "{text}");
            assert!(text.contains("another name"), "{text}");
        }
        assert!(bus.world().changes.is_empty());

        let (code, answer) = api("POST", "/thread/radio/join", r#"{"name": "home"}"#);
        assert_eq!(code, 200, "{answer}");
        let home = answer["radio"]["network"]["extended_pan_id"].clone();

        // Forgetting: refused through both without a confirmation, by the same name.
        let (code, answer) = api("DELETE", "/thread/networks/home", "");
        assert_eq!(code, 400, "{answer}");
        assert_eq!(answer["error"], "confirmation_missing", "{answer}");
        assert_eq!(answer["kind"], "thread-network", "{answer}");
        assert_eq!(answer["in_use"], true, "{answer}");
        assert!(
            answer["message"]
                .as_str()
                .is_some_and(|message| message.contains("`confirm=true`")),
            "{answer}"
        );
        let (code, refused) = json_of(&mut thread(&["--json", "forget", "home"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(
            refused["error"]["code"], "confirmation_missing",
            "{refused}"
        );
        assert_eq!(refused["error"]["kind"], "thread-network", "{refused}");
        let (code, text) = run_once(&mut thread(&["forget", "home"]));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("Give --yes"), "{text}");
        let (code, answer) = api("DELETE", "/thread/networks/home?confirm=yes", "");
        assert_eq!(code, 400, "{answer}");
        assert_eq!(answer["error"], "invalid_request", "{answer}");
        let (code, answer) = api("GET", "/thread/networks/home", "");
        assert_eq!(code, 200, "{answer}");

        // Leaving: only the network that was confirmed.
        let confirmed = serde_json::json!({"confirm": true, "extended_pan_id": home});
        let elsewhere = serde_json::json!({"confirm": true,
                                           "extended_pan_id": "fa4e000000000002"});
        let (code, answer) = api("POST", "/thread/radio/leave", &elsewhere.to_string());
        assert_eq!(code, 409, "{answer}");
        assert_eq!(answer["error"], "thread_network_changed", "{answer}");
        assert_eq!(answer["thread_network"], "home", "{answer}");
        assert_eq!(answer["extended_pan_id"], home, "{answer}");
        let (code, refused) = json_of(&mut thread(&["--json", "leave", "garden", "--yes"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(
            refused["error"]["code"], "thread_network_changed",
            "{refused}"
        );
        let (code, refused) = json_of(&mut thread(&["--json", "leave", "garden"]));
        assert_eq!(code, Some(1), "{refused}");
        assert_eq!(
            refused["error"]["code"], "thread_network_changed",
            "{refused}"
        );
        assert!(!bus.world().changes.contains(&String::from("LeaveNetwork")));
        let (code, answer) = api("POST", "/thread/radio/leave", &confirmed.to_string());
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer, serde_json::json!({"left": true, "name": "home"}));
        let (code, answer) = api("POST", "/thread/radio/join", r#"{"name": "home"}"#);
        assert_eq!(code, 200, "{answer}");
        let (code, text) = run_once(&mut thread(&["leave", "home", "--yes"]));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("left the network home"), "{text}");

        // Confirmed, the network in use is forgotten; another one needs no confirmation.
        let (code, answer) = api("POST", "/thread/radio/join", r#"{"name": "home"}"#);
        assert_eq!(code, 200, "{answer}");
        let (code, answer) = api("DELETE", "/thread/networks/garden", "");
        assert_eq!(code, 200, "{answer}");
        let (code, answer) = api("DELETE", "/thread/networks/home?confirm=true", "");
        assert_eq!(code, 200, "{answer}");
        let body = serde_json::json!({"dataset": hex(dataset(1, "home", 15)), "name": "home"});
        let (code, answer) = api("POST", "/thread/networks", &body.to_string());
        assert_eq!(code, 200, "{answer}");
        let (code, text) = run_once(&mut thread(&["forget", "home", "--yes"]));
        assert_eq!(code, Some(0), "{text}");
        assert!(text.starts_with("Thread network home forgotten"), "{text}");

        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
    }

    /// What the management API serves of a controller that did not start: its state, the
    /// Thread networks and the Thread radio, and of the rest the reason.
    #[cfg(all(feature = "thread-radio", feature = "mgmt-api"))]
    #[test]
    fn the_management_api_of_a_controller_that_did_not_start_says_what_it_serves() {
        use matter_rs_thread_radio::testing::{FakeBus, dataset};

        const TOKEN: &str = "e2e-failed-token-0123456789abcdef";

        let directory = scratch("controller-failed-api");
        let config = radio_config(&directory, TOKEN);
        let state = directory.join("state");
        let bus = FakeBus::start("wpan0");
        let bus_address = bus.address();
        let environment = [("DBUS_SYSTEM_BUS_ADDRESS", bus_address.as_str())];
        let service = Service::start_with_env(&config, &environment);
        service.wait_for(STARTED, START_TIMEOUT);
        service.signal("TERM");
        let (exit, _, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success());
        write_private(&state.join("service%2Fcontroller-fabric-id"), "not an id");

        let service = Service::start_with_env(&config, &environment);
        let address = api_address(&service);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("the controller did not start", START_TIMEOUT);
        let api = |method: &str, path: &str, body: &str| api(address, TOKEN, method, path, body);
        let import: String = dataset(9, "home", 15)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let import = format!(r#"{{"dataset": "{import}"}}"#);
        for (method, path, body) in [
            ("GET", "", ""),
            ("POST", "/thread/networks", import.as_str()),
            ("GET", "/thread/networks", ""),
            ("GET", "/thread/networks/home", ""),
            ("PUT", "/thread/default", r#"{"name": "home"}"#),
            ("GET", "/thread/radio", ""),
            ("POST", "/thread/radio/join", ""),
            ("POST", "/thread/radio/leave", r#"{"confirm": true}"#),
            (
                "POST",
                "/thread/radio/form",
                r#"{"confirm": true, "name": "house"}"#,
            ),
            ("DELETE", "/thread/networks/home", ""),
        ] {
            let (code, answer) = api(method, path, body);
            assert_eq!(code, 200, "{method} {path}: {answer}");
        }
        assert_eq!(api("GET", "", "").1["state"], "failed");
        for (method, path, body) in [
            ("GET", "/nodes", ""),
            ("GET", "/nodes/2", ""),
            ("POST", "/discover", ""),
            ("POST", "/commissioning", r#"{"code": "34970112332"}"#),
            ("DELETE", "/commissioning/1", ""),
            ("DELETE", "/nodes/2", ""),
            ("GET", "/nodes/2/admins", ""),
            ("POST", "/nodes/2/window", ""),
        ] {
            let (code, answer) = api(method, path, body);
            assert_eq!(code, 503, "{method} {path}: {answer}");
            assert_eq!(answer["error"], "controller_unavailable", "{answer}");
        }
        let (code, answer) = api("GET", "/commissioning/1", "");
        assert_eq!(code, 404, "{answer}");
        assert_eq!(answer["error"], "unknown_commissioning");
        drop(service.kill());
    }

    /// The whole way of a lent radio through the running service: the operator opens the way
    /// in on the command line and is shown the address once; a machine connects with it,
    /// without a token and by any name; a guess is answered like a path that does not exist;
    /// closing ends the connection; after a restart the old address opens nothing; a stop
    /// does not wait for a connected machine; and the log never has the secret.
    #[cfg(feature = "ble-proxy")]
    #[test]
    fn a_radio_is_lent_to_the_running_service_and_the_address_stays_secret() {
        use std::net::{SocketAddr, TcpStream};

        const TOKEN: &str = "e2e-radio-token-0123456789abcdef";
        const BASE: &str = "/api/v1/controller/bluetooth/proxy";

        /// Asks for a WebSocket at `path` and gives the status line of the answer with the
        /// connection, which stays open after a `101`.
        fn dial(address: SocketAddr, path: &str, host: &str) -> (String, TcpStream) {
            let mut stream = TcpStream::connect(address).expect("connect to the management API");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\n\
                 Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            );
            stream
                .write_all(request.as_bytes())
                .expect("send the request");
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    other => panic!("the answer ended early ({other:?}): {head:?}"),
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let status = head.lines().next().unwrap_or_default().to_owned();
            (status, stream)
        }

        /// The address the management API of a starting service listens on.
        fn listening(service: &Service) -> SocketAddr {
            let line = service.wait_for("management API listening", START_TIMEOUT);
            line.split_whitespace()
                .find_map(|word| word.strip_prefix("address="))
                .and_then(|address| address.parse().ok())
                .unwrap_or_else(|| panic!("no address in {line:?}"))
        }

        /// The path with its secret that `nodes radio open` shows.
        fn open(state: &Path) -> String {
            let (code, opened) =
                json_of(nodes(state).args(["--json", "radio", "open", "--minutes", "5"]));
            assert_eq!(code, Some(0), "the way in opens");
            assert_eq!(opened["minutes"], 5);
            let path = opened["path"].as_str().expect("a path").to_owned();
            // The configured public address is shown in front of it.
            assert_eq!(
                opened["url"].as_str().expect("an address"),
                format!("wss://matter.example.net{path}")
            );
            path
        }

        let directory = scratch("controller-lent-radio");
        let config = controller_config(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n\n\
                 [bluetooth.proxy]\nurl = \"wss://matter.example.net\"\n"
            ),
        );
        let state = directory.join("state");
        // Never the Bluetooth of this machine, in a build that also has a radio of its own:
        // the system bus is an address nothing listens on.
        let bus = format!("unix:path={}", directory.join("no-such-bus").display());
        let environment = [("DBUS_SYSTEM_BUS_ADDRESS", bus.as_str())];
        let service = Service::start_with_env(&config, &environment);
        let address = listening(&service);
        service.wait_for(STARTED, START_TIMEOUT);

        // Before anybody opened it there is no way in, and the state says so.
        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["bluetooth"]["enabled"], true, "{status}");
        assert_eq!(status["bluetooth"]["available"], false, "{status}");
        // With a radio of its own as well, the reason is that radio's.
        let reason = if cfg!(feature = "ble") {
            "service-unreachable"
        } else {
            "no-remote-radio"
        };
        assert_eq!(status["bluetooth"]["reason"], reason, "{status}");
        assert_eq!(status["bluetooth"]["lent"]["open"], false, "{status}");
        assert_eq!(status["setup"]["lent_radios"], "present", "{status}");
        // A search of both says that it was one of the network, and why.
        let (code, found) =
            json_of(nodes(&state).args(["--json", "discover", "--over", "both", "--window", "1"]));
        assert_eq!(code, Some(0), "{found}");
        assert_eq!(found["over"], "network", "{found}");
        assert_eq!(found["not_searched"]["over"], "bluetooth", "{found}");
        assert_eq!(found["not_searched"]["reason"], reason, "{found}");
        let unknown = dial(address, "/api/v1/no-such-path", "localhost").0;
        assert!(unknown.contains("401"), "{unknown}");
        let guess = format!("{BASE}/a-GUESS-that-is-no-secret-0123456789abcdefgh");
        assert_eq!(dial(address, &guess, "localhost").0, unknown);

        let path = open(&state);
        let secret = path.rsplit('/').next().expect("a secret").to_owned();
        assert!(
            path.starts_with(BASE) && secret.len() >= 43,
            "the path has a secret"
        );
        // A guess is still answered like a path that does not exist; the secret lets in,
        // without the token and under the name a reverse proxy passes on.
        assert_eq!(dial(address, &guess, "localhost").0, unknown);
        let (status_line, mut lent) = dial(address, &path, "matter.example.net");
        assert!(status_line.contains("101"), "{status_line}");
        service.wait_for("lends its Bluetooth radio", START_TIMEOUT);
        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["bluetooth"]["lent"]["open"], true, "{status}");
        assert!(
            !status.to_string().contains(&secret),
            "the state has the secret"
        );
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(0), "{text}");
        assert!(!text.contains(&secret), "the state has the secret");

        // Closing takes the address back and ends the connection of the machine.
        let (code, closed) = json_of(nodes(&state).args(["--json", "radio", "close"]));
        assert_eq!(code, Some(0), "{closed}");
        assert_eq!(closed["was_open"], true, "{closed}");
        let mut rest = Vec::new();
        let _ = lent.read_to_end(&mut rest);
        service.wait_for("is gone", START_TIMEOUT);
        assert_eq!(dial(address, &path, "localhost").0, unknown);

        // A second opening has a new address; the service stops at once with a machine
        // connected to it.
        let second = open(&state);
        assert_ne!(second, path);
        let (status_line, mut lent) = dial(address, &second, "localhost");
        assert!(status_line.contains("101"), "{status_line}");
        service.wait_for_lines(&["lends its Bluetooth radio"], 2, START_TIMEOUT);
        service.signal("TERM");
        let (exit, output, took) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
        assert!(took < Duration::from_secs(10), "the stop took {took:?}");
        let _ = lent.read_to_end(&mut rest);
        let mut log = output.join("\n");

        // After a restart the address of before opens nothing, and nothing is open.
        let service = Service::start_with_env(&config, &environment);
        let address = listening(&service);
        service.wait_for(STARTED, START_TIMEOUT);
        let unknown = dial(address, "/api/v1/no-such-path", "localhost").0;
        assert!(unknown.contains("401"), "{unknown}");
        for old in [&path, &second] {
            assert_eq!(dial(address, old, "localhost").0, unknown);
        }
        let (code, status) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["bluetooth"]["lent"]["open"], false, "{status}");
        service.signal("TERM");
        let (exit, output, _) = service.wait_exit(STOP_TIMEOUT);
        assert!(exit.success(), "{}", output.join("\n"));
        log.push_str(&output.join("\n"));

        // The log, at the debug level, tells what happened and never by which address.
        for line in [
            "the way in for lent Bluetooth radios is open",
            "the way in for lent Bluetooth radios is closed",
            "/api/v1/controller/bluetooth/proxy/<not shown>",
        ] {
            assert!(log.contains(line), "the log lacks {line:?}:\n{log}");
        }
        for (name, hidden) in [
            ("first secret", secret.as_str()),
            (
                "second secret",
                second.rsplit('/').next().expect("a secret"),
            ),
            ("guess", "a-GUESS-that-is-no-secret"),
            ("token", TOKEN),
        ] {
            assert!(!log.contains(hidden), "the log contains the {name}");
        }
    }

    #[cfg(feature = "mgmt-api")]
    #[test]
    fn the_management_api_serves_the_controller() {
        use std::net::{SocketAddr, TcpStream};

        const TOKEN: &str = "e2e-controller-token-0123456789";

        fn http(
            address: SocketAddr,
            method: &str,
            path: &str,
            token: Option<&str>,
            body: &str,
        ) -> (u16, String, serde_json::Value) {
            let mut stream = TcpStream::connect(address).expect("connect to the management API");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            let mut request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Length: {}\r\n",
                body.len()
            );
            if let Some(token) = token {
                request.push_str(&format!("Authorization: Bearer {token}\r\n"));
            }
            request.push_str("\r\n");
            request.push_str(body);
            stream
                .write_all(request.as_bytes())
                .expect("send the request");
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).expect("read the answer");
            let answer = String::from_utf8_lossy(&answer).into_owned();
            let (head, body) = answer
                .split_once("\r\n\r\n")
                .unwrap_or_else(|| panic!("not an HTTP answer: {answer:?}"));
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no status code in {head:?}"));
            let json = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("{path}: no JSON ({error}): {body}"));
            (status, head.to_lowercase(), json)
        }

        let directory = scratch("controller-api");
        let config = controller_config(
            &directory,
            &format!(
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
            ),
        );
        let state = directory.join("state");
        let service = Service::start(&config);
        let line = service.wait_for("management API listening", START_TIMEOUT);
        let address: SocketAddr = line
            .split_whitespace()
            .find_map(|word| word.strip_prefix("address="))
            .and_then(|address| address.parse().ok())
            .unwrap_or_else(|| panic!("no address in {line:?}"));
        service.wait_for(STARTED, START_TIMEOUT);
        let get = |path: &str| http(address, "GET", path, Some(TOKEN), "");

        // Nothing without the token.
        let (code, _, refused) = http(address, "GET", "/api/v1/controller", None, "");
        assert_eq!(code, 401, "{refused}");

        let (code, _, status) = get("/api/v1/status");
        assert_eq!(code, 200, "{status}");
        assert_eq!(status["mode"], "controller");
        assert_eq!(status["controller"]["state"], "running");

        // The API and the command line show the same controller.
        let (code, _, controller) = get("/api/v1/controller");
        assert_eq!(code, 200, "{controller}");
        let (_, by_socket) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(controller["fabric"], by_socket["fabric"]);
        assert_eq!(controller["max_nodes"], 128);
        let (code, _, list) = get("/api/v1/controller/nodes");
        assert_eq!(code, 200, "{list}");
        assert_eq!(list, serde_json::json!({"nodes": [], "max_nodes": 128}));
        let (code, _, missing) = get("/api/v1/controller/nodes/7");
        assert_eq!(code, 404, "{missing}");
        assert_eq!(missing["error"], "unknown_node");
        // Windows and administrators: the same operations as on the command line.
        for (method, path, body) in [
            ("POST", "/api/v1/controller/nodes/7/window", ""),
            (
                "POST",
                "/api/v1/controller/nodes/7/window",
                "{\"minutes\":3}",
            ),
            ("DELETE", "/api/v1/controller/nodes/7/window", ""),
            ("GET", "/api/v1/controller/nodes/7/admins", ""),
            (
                "DELETE",
                "/api/v1/controller/nodes/7/admins/2?vendor_id=1&fabric_id=0B",
                "",
            ),
        ] {
            let (code, _, missing) = http(address, method, path, Some(TOKEN), body);
            assert_eq!(code, 404, "{method} {path}: {missing}");
            assert_eq!(missing["error"], "unknown_node", "{method} {path}");
            let (code, _, refused) = http(address, method, path, None, body);
            assert_eq!(code, 401, "{method} {path}: {refused}");
        }
        for body in [
            "{\"minutes\":2}",
            "{\"minutes\":16}",
            "{\"minutes\":\"15\"}",
        ] {
            let (code, _, refused) = http(
                address,
                "POST",
                "/api/v1/controller/nodes/7/window",
                Some(TOKEN),
                body,
            );
            assert_eq!(code, 400, "{body}: {refused}");
            assert_eq!(refused["error"], "invalid_request", "{body}");
        }
        for path in [
            "/api/v1/controller/nodes/7/admins/0?vendor_id=1&fabric_id=0B",
            "/api/v1/controller/nodes/7/admins/255?vendor_id=1&fabric_id=0B",
            "/api/v1/controller/nodes/7/admins/2?vendor_id=1&fabric_id=xyz",
        ] {
            let (code, _, refused) = http(address, "DELETE", path, Some(TOKEN), "");
            assert_eq!(code, 400, "{path}: {refused}");
            assert_eq!(refused["error"], "invalid_request", "{path}");
        }
        let (code, _, found) = http(
            address,
            "POST",
            "/api/v1/controller/discover",
            Some(TOKEN),
            "{\"window_s\":1}",
        );
        assert_eq!(code, 200, "{found}");
        assert!(found["devices"].is_array(), "{found}");
        // No Bluetooth is switched on: the usual search misses nothing, and the one that
        // names Bluetooth is told so.
        assert_eq!(found["over"], "network", "{found}");
        assert!(found["not_searched"].is_null(), "{found}");
        let (code, _, found) = http(
            address,
            "POST",
            "/api/v1/controller/discover",
            Some(TOKEN),
            "{\"window_s\":1,\"over\":\"both\"}",
        );
        assert_eq!(code, 200, "{found}");
        assert_eq!(found["over"], "network", "{found}");
        assert_eq!(found["not_searched"]["over"], "bluetooth", "{found}");
        // What this service has not says why.
        for (part, built) in [
            ("lent_radios", cfg!(feature = "ble-proxy")),
            ("thread", cfg!(feature = "thread")),
            ("thread_radio", cfg!(feature = "thread-radio")),
        ] {
            assert_eq!(
                controller["setup"][part],
                if built { "not-configured" } else { "not-built" },
                "{part}: {controller}"
            );
        }

        // A commissioning is accepted at once and followed at its own address, also after
        // the client that started it has gone: every request here is a connection of its own.
        let body = format!("{{\"code\":\"{DEVICE_CODE}\",\"label\":\"lamp\"}}");
        let (code, head, started) = http(
            address,
            "POST",
            "/api/v1/controller/commissioning",
            Some(TOKEN),
            &body,
        );
        assert_eq!(code, 202, "{started}");
        let id = started["id"].as_u64().expect("an id");
        let resource = format!("/api/v1/controller/commissioning/{id}");
        assert!(head.contains(&format!("location: {resource}")), "{head}");
        assert_eq!(started["state"], "running");
        let (code, _, busy) = http(
            address,
            "POST",
            "/api/v1/controller/commissioning",
            Some(TOKEN),
            &body,
        );
        assert_eq!(code, 409, "{busy}");
        assert_eq!(busy["error"], "commissioning_in_progress");
        assert_eq!(busy["commissioning"], id);
        // The command line sees it too, and is refused the same way.
        let (_, by_socket) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(by_socket["commissioning"]["id"], id);

        let (code, _, cancelling) = http(address, "DELETE", &resource, Some(TOKEN), "");
        assert!(code == 202 || code == 200, "{code}: {cancelling}");
        let deadline = Instant::now() + START_TIMEOUT;
        let end = loop {
            let (code, _, commissioning) = get(&resource);
            assert_eq!(code, 200, "{commissioning}");
            if commissioning["state"] != "running" {
                break commissioning;
            }
            assert!(Instant::now() < deadline, "{commissioning}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(end["state"], "cancelled", "{end}");
        assert_eq!(end["error"]["reason"], "requested");
        let (code, _, unknown) = get("/api/v1/controller/commissioning/999");
        assert_eq!(code, 404, "{unknown}");
        // A code that has not the form of one ends the commissioning by name.
        let (code, _, invalid) = http(
            address,
            "POST",
            "/api/v1/controller/commissioning",
            Some(TOKEN),
            "{\"code\":\"12\"}",
        );
        assert_eq!(code, 202, "{invalid}");
        let resource = format!("/api/v1/controller/commissioning/{}", invalid["id"]);
        let deadline = Instant::now() + START_TIMEOUT;
        let invalid = loop {
            let (_, _, commissioning) = get(&resource);
            if commissioning["state"] != "running" {
                break commissioning;
            }
            assert!(Instant::now() < deadline, "{commissioning}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            invalid["error"]["code"], "invalid_pairing_code",
            "{invalid}"
        );

        let answers = format!("{started}{busy}{cancelling}{end}{controller}{invalid}");
        let log = service.kill().join("\n");
        assert!(
            log.contains("commissioning requested by 127.0.0.1"),
            "{log}"
        );
        assert!(
            !answers.contains(DEVICE_CODE),
            "an answer contains the pairing code"
        );
        assert!(
            !log.contains(DEVICE_CODE),
            "the log contains the pairing code"
        );
        assert!(!log.contains(TOKEN), "the log contains the token");
    }

    /// One state directory, three starts: controller mode with no ecosystem paired, bridge
    /// mode, controller mode again. The controller's fabric is the node's own business: in
    /// neither mode does the bridge count it or take itself for commissioned because of it,
    /// whatever is asked (the log, the management API, the broker), and the controller that
    /// comes back is the one that left.
    #[cfg(all(feature = "mgmt-api", feature = "adapter-mqtt"))]
    #[test]
    fn the_mode_changes_on_one_state_directory() {
        use std::net::{SocketAddr, TcpStream};

        use crate::common::client::{Session, TestClient};

        const WAIT: Duration = Duration::from_secs(60);

        fn get(address: SocketAddr, path: &str) -> (u16, serde_json::Value) {
            let mut stream = TcpStream::connect(address).expect("connect to the management API");
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            stream
                .write_all(request.as_bytes())
                .expect("send the request");
            let mut answer = String::new();
            stream.read_to_string(&mut answer).expect("read the answer");
            let (head, body) = answer
                .split_once("\r\n\r\n")
                .unwrap_or_else(|| panic!("not an HTTP answer: {answer:?}"));
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no status code in {head:?}"));
            let json = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("{path}: no JSON ({error}): {body}"));
            (status, json)
        }

        /// What the instance publishes about its commissioning on a broker that has seen
        /// nothing else: the values at the moment the window is reported open. A value that
        /// says the node is part of a fabric fails the test whenever it is seen.
        fn published(port: u16) {
            let session = Session::default().subscribe("matter/status/commissioning/#");
            let client = TestClient::connect("mode-test", port, session, WAIT)
                .unwrap_or_else(|failure| panic!("{failure}"));
            let deadline = Instant::now() + WAIT;
            let (mut commissioned, mut fabrics, mut window) = (None, None, None);
            while (commissioned, fabrics, window) != (Some(false), Some(0), Some(true)) {
                let (topic, payload) = client.receive(deadline).unwrap_or_else(|failure| {
                    panic!(
                        "the broker has commissioned {commissioned:?}, fabric_count {fabrics:?}, \
                         window_open {window:?}: {failure}"
                    )
                });
                let value = serde_json::from_str::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|json| json.get("val").cloned())
                    .unwrap_or_else(|| panic!("{topic}: no status object: {payload}"));
                match topic.as_str() {
                    "matter/status/commissioning/commissioned" => {
                        assert_eq!(value, false, "{topic} {payload}");
                        commissioned = value.as_bool();
                    }
                    "matter/status/commissioning/fabric_count" => {
                        assert_eq!(value, 0, "{topic} {payload}");
                        fabrics = value.as_u64();
                    }
                    "matter/status/commissioning/window_open" => window = value.as_bool(),
                    _ => {}
                }
            }
        }

        /// Starts the service in `mode` on a broker of its own and checks what the bridge
        /// says about its commissioning. The service is returned running.
        fn start(config: &Path, mode: &str) -> (Service, SocketAddr) {
            let port = crate::common::broker::start_broker();
            write_private(
                config,
                &format!(
                    "mode = \"{mode}\"\n\n\
                     [node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n\
                     [network]\nipv4 = true\nipv6 = false\nport = 0\n\n\
                     [state]\ndir = \"state\"\n\n\
                     [log]\nlevel = \"debug\"\n\n\
                     [bridge]\n\n\
                     [controller.attestation.dcl]\nenabled = false\n\n\
                     [management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\n\
                     [adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n{}",
                    super::device("lamp")
                ),
            );
            let service = Service::start(config);
            let line = service.wait_for("management API listening", START_TIMEOUT);
            let address: SocketAddr = line
                .split_whitespace()
                .find_map(|word| word.strip_prefix("address="))
                .and_then(|address| address.parse().ok())
                .unwrap_or_else(|| panic!("no address in {line:?}"));
            service.wait_for(READY, START_TIMEOUT);
            if mode == "controller" {
                service.wait_for(STARTED, START_TIMEOUT);
            }

            // The log, the API and the broker agree: nobody has commissioned the bridge.
            service.wait_for("the node is not commissioned yet", START_TIMEOUT);
            let deadline = Instant::now() + START_TIMEOUT;
            loop {
                let (code, status) = get(address, "/api/v1/status");
                assert_eq!(code, 200, "{status}");
                let node = &status["node"];
                assert_ne!(node["commissioned"], true, "{mode}: {status}");
                assert!(
                    node["fabric_count"].is_null() || node["fabric_count"] == 0,
                    "{mode}: {status}"
                );
                if node["running"] == true && node["window_open"] == true {
                    assert_eq!(node["commissioned"], false, "{mode}: {status}");
                    assert_eq!(node["fabric_count"], 0, "{mode}: {status}");
                    assert_eq!(status["mode"], mode, "{status}");
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{mode}: the window never opened: {status}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let (code, pairing) = get(address, "/api/v1/pairing");
            assert_eq!(code, 200, "{pairing}");
            assert_eq!(pairing["commissioned"], false, "{mode}: {pairing}");
            published(port);
            (service, address)
        }

        fn stop(service: Service) -> String {
            service.signal("TERM");
            let (status, output, _) = service.wait_exit(STOP_TIMEOUT);
            let output = output.join("\n");
            assert!(status.success(), "{output}");
            output
        }

        let directory = scratch("controller-mode-change");
        let config = directory.join("config.toml");
        let state = directory.join("state");

        // Controller mode on a fresh state directory: the fabric comes into being.
        let (service, address) = start(&config, "controller");
        let (code, first) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{first}");
        assert_eq!(first["state"], "running");
        let fabric = first["fabric"].clone();
        assert!(fabric["fabric_id"].is_string(), "{first}");
        let (code, status) = get(address, "/api/v1/status");
        assert_eq!(code, 200, "{status}");
        assert_eq!(status["controller"]["state"], "running", "{status}");
        stop(service);

        // Bridge mode on the same state: the fabric is in the node's table and is nobody's
        // commissioning. No controller answers, by no route.
        let (service, address) = start(&config, "bridge");
        let (code, status) = get(address, "/api/v1/status");
        assert_eq!(code, 200, "{status}");
        assert!(status["controller"].is_null(), "{status}");
        let (code, refused) = get(address, "/api/v1/controller");
        assert_eq!(code, 409, "{refused}");
        assert_eq!(refused["error"], "not_controller_mode");
        assert!(!socket(&state).exists(), "a control socket in bridge mode");
        let (code, text) = run_once(nodes(&state).arg("status"));
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no matter-rs controller runs"), "{text}");
        let log = stop(service);
        assert!(!log.contains("controller started"), "{log}");

        // Controller mode again: the same fabric, the same controller.
        let (service, _) = start(&config, "controller");
        let (code, again) = json_of(nodes(&state).args(["--json", "status"]));
        assert_eq!(code, Some(0), "{again}");
        assert_eq!(again["state"], "running");
        assert_eq!(
            again["fabric"], fabric,
            "the controller is on another fabric"
        );
        let (code, listed) = json_of(nodes(&state).args(["--json", "list"]));
        assert_eq!(code, Some(0), "{listed}");
        assert_eq!(listed["nodes"], serde_json::json!([]));
        stop(service);
    }

    #[cfg(feature = "mgmt-api")]
    #[test]
    fn the_management_api_names_bridge_mode() {
        use std::net::{SocketAddr, TcpStream};

        let directory = scratch("controller-api-bridge");
        let config = controller_config(
            &directory,
            "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
        );
        let text = fs::read_to_string(&config).expect("read the configuration");
        write_private(
            &config,
            &text.replace("mode = \"controller\"", "mode = \"bridge\""),
        );
        let service = Service::start(&config);
        let line = service.wait_for("management API listening", START_TIMEOUT);
        let address: SocketAddr = line
            .split_whitespace()
            .find_map(|word| word.strip_prefix("address="))
            .and_then(|address| address.parse().ok())
            .unwrap_or_else(|| panic!("no address in {line:?}"));
        service.wait_for(READY, START_TIMEOUT);
        let mut stream = TcpStream::connect(address).expect("connect");
        stream
            .write_all(
                b"GET /api/v1/controller HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .expect("send");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("read");
        assert!(answer.starts_with("HTTP/1.1 409"), "{answer}");
        assert!(answer.contains("not_controller_mode"), "{answer}");
        drop(service.kill());
    }

    /// The controller page of the web UI against the running service: the requests it sends,
    /// and what it makes of the answers.
    #[cfg(feature = "ui")]
    mod ui {
        use std::net::{SocketAddr, TcpStream};

        use matter_rs_ui_core::api::{DeviceCode, Request, Response, Status, Token, parse};
        use matter_rs_ui_core::controller::{
            Administrators, Admins, Board, Bridged, Choice, Commissioning, Controller,
            DEFAULT_WINDOW_MINUTES, Discovery, ExposedPart, Exposure, JoinNetwork, NewNode,
            NodeDetail, NodeSummary, Nodes, OpenedWindow, Outcome, Outside, Presence, Removal,
            Switch, WINDOW_MINUTES, Window, words,
        };
        use matter_rs_ui_core::route::Page;

        use super::*;

        const TOKEN: &str = "e2e-controller-ui-token-0123456789";

        /// What `fetch` does in the browser: carries a request of the UI to the service.
        fn send(address: SocketAddr, request: &Request) -> Response {
            let mut stream = TcpStream::connect(address).expect("connect to the management API");
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .expect("set the read timeout");
            let body = request.body.as_deref().unwrap_or("");
            let mut text = format!(
                "{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
                request.method.name(),
                request.path,
                body.len()
            );
            for (name, value) in request.headers() {
                text.push_str(&format!("{name}: {value}\r\n"));
            }
            text.push_str("\r\n");
            text.push_str(body);
            stream.write_all(text.as_bytes()).expect("send the request");
            let mut answer = String::new();
            stream.read_to_string(&mut answer).expect("read the answer");
            let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok());
            Response {
                status: status.unwrap_or_else(|| panic!("no status code in {head:?}")),
                body: body.to_owned(),
            }
        }

        fn address(service: &Service) -> SocketAddr {
            let line = service.wait_for("management API listening", START_TIMEOUT);
            line.split_whitespace()
                .find_map(|word| word.strip_prefix("address="))
                .and_then(|address| address.parse().ok())
                .unwrap_or_else(|| panic!("no address in {line:?}"))
        }

        /// The request to commission a device that is on the network already.
        fn commission(code: &DeviceCode, label: &str) -> Request {
            Request::commission(code, label, NewNode::default(), None, &JoinNetwork::Unnamed)
        }

        /// Asks for the state as the page does until the commissioning it follows has ended.
        fn follow(board: &mut Board, call: &dyn Fn(Request) -> Response) -> Commissioning {
            let deadline = Instant::now() + START_TIMEOUT;
            while board.is_following() {
                assert!(Instant::now() < deadline, "{board:?}");
                let number = board.ask();
                board.answered(number, parse(&call(Request::controller())));
                assert_eq!(board.failure(), None);
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!board.is_lost());
            board
                .commissioning()
                .cloned()
                .expect("the last commissioning")
        }

        #[test]
        fn the_controller_page_works_with_the_running_service() {
            let directory = scratch("controller-ui");
            let config = controller_config(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
                ),
            );
            let service = Service::start(&config);
            let address = address(&service);
            service.wait_for(STARTED, START_TIMEOUT);
            let token = Token::new(TOKEN);
            let call = |request: Request| send(address, &request.with_token(token.as_ref()));

            // Without the token the service does not say what it is: the page is offered and
            // asks for the token. With it, the service says so.
            let presence = Presence::default().after(&parse(&send(address, &Request::status())));
            assert!(matches!(&presence, Presence::Unknown(why) if why.is_unauthorized()));
            assert!(Page::Controller.is_offered(presence.is_offered()));
            let presence = presence.after(&parse(&call(Request::status())));
            assert_eq!(presence, Presence::Controller);

            // The state and the empty list.
            let mut board = Board::default();
            let number = board.ask();
            board.answered(number, parse(&call(Request::controller())));
            assert!(board.is_operable() && !board.is_following());
            let state: &Controller = board.controller().expect("the state");
            assert_eq!(state.state.as_deref(), Some("running"));
            assert_eq!(words::capacity(state), "0 of at most 128");
            assert_eq!(words::trust_roots(state), "0 (no ledger)");
            let nodes: Nodes = parse(&call(Request::controller_nodes())).expect("the nodes");
            assert_eq!(nodes.nodes, Some(Vec::new()));

            let found: Discovery =
                parse(&call(Request::discover(Some(1), None))).expect("the discovery");
            assert_eq!(found.window_s, Some(1));
            assert!(found.devices.is_some());

            // A node the controller does not have.
            let unknown = [
                parse::<NodeDetail>(&call(Request::controller_node(7))).unwrap_err(),
                parse::<NodeSummary>(&call(Request::label_node(7, "Hall"))).unwrap_err(),
                parse::<NodeSummary>(&call(Request::label_node(7, ""))).unwrap_err(),
                parse::<Removal>(&call(Request::remove_node(7))).unwrap_err(),
            ];
            for failure in unknown {
                assert_eq!(failure.code, "unknown_node", "{failure:?}");
                assert!(words::failure(&failure).contains("node 7"), "{failure:?}");
            }

            // Nor can such a node be shared: the page says so and has no code. The minutes it
            // offers are those the service takes.
            for minutes in WINDOW_MINUTES {
                let asked = call(Request::open_window(7, minutes));
                let refused = parse::<OpenedWindow>(&asked).unwrap_err();
                assert_eq!(refused.code, "unknown_node", "{minutes}: {refused:?}");
                let mut window = Window::default();
                window.opened(minutes, Duration::ZERO, Duration::ZERO, Err(refused));
                assert!(window.code().is_none() && window.notice().is_some());
            }
            assert_eq!(DEFAULT_WINDOW_MINUTES, *WINDOW_MINUTES.end());
            for minutes in [WINDOW_MINUTES.start() - 1, WINDOW_MINUTES.end() + 1] {
                let refused = parse::<OpenedWindow>(&call(Request::open_window(7, minutes)));
                assert_eq!(refused.unwrap_err().code, "invalid_request", "{minutes}");
            }
            let refused = parse::<serde_json::Value>(&call(Request::close_window(7)));
            assert_eq!(refused.unwrap_err().code, "unknown_node");
            let mut admins = Administrators::default();
            let number = admins.ask();
            admins.answered(number, parse::<Admins>(&call(Request::admins(7))));
            let refused = admins.list().and_then(|list| list.as_ref().err());
            assert_eq!(refused.expect("a refusal").code, "unknown_node");
            // The removal of an entry is understood as the page writes it.
            let entry = serde_json::json!({"admins": [{"fabric_index": 2, "vendor_id": 24582,
                "fabric_id": "00000000000011AA", "label": "Hall", "ours": false}]});
            let shown: Admins = serde_json::from_value(entry).expect("a list");
            admins.confirm(shown.admins.expect("its entries").remove(0));
            let request = admins.confirmed(7).expect("a request");
            let refused = parse::<serde_json::Value>(&call(request));
            assert_eq!(refused.unwrap_err().code, "unknown_node");

            // A text that is no pairing code ends the commissioning, and the page says why.
            let wrong = DeviceCode::new("12").expect("something typed");
            let begun = parse(&call(commission(&wrong, ""))).expect("it begins");
            board.commissioning_answered(begun);
            let end = follow(&mut board, &call);
            assert_eq!(end.state.as_deref(), Some("failed"));
            assert_eq!(
                end.error.as_ref().and_then(|error| error.code.as_deref()),
                Some("invalid_pairing_code")
            );
            assert!(words::commissioning(&end).0.contains("pairing code"));

            // The code of a device that is not there: it is looked for until it is cancelled.
            let code = DeviceCode::new(DEVICE_CODE).expect("a code");
            let begun = call(commission(&code, "lamp"));
            assert_eq!(begun.status, 202, "{}", begun.body);
            board.commissioning_answered(parse(&begun).expect("it begins"));
            assert!(board.is_following());
            let busy = parse::<Commissioning>(&call(commission(&code, ""))).unwrap_err();
            assert_eq!(busy.code, "commissioning_in_progress");

            // A page that is loaded meanwhile finds it.
            let mut again = Board::default();
            let number = again.ask();
            again.answered(number, parse(&call(Request::controller())));
            assert!(again.is_following());
            let running = again.commissioning().expect("the running one");
            assert_eq!(running.label.as_deref(), Some("lamp"));
            let id = running.id.expect("an id");

            let cancelled = call(Request::cancel_commissioning(id));
            board.commissioning_answered(parse(&cancelled).expect("it is being cancelled"));
            let end = follow(&mut board, &call);
            assert_eq!(
                (end.id, end.state.as_deref()),
                (Some(id), Some("cancelled"))
            );
            assert!(words::commissioning(&end).0.contains("was cancelled"));
            let gone = parse::<Commissioning>(&call(Request::cancel_commissioning(999)));
            assert_eq!(gone.unwrap_err().code, "unknown_commissioning");

            let log = service.kill().join("\n");
            assert!(log.contains("commissioning requested by"), "{log}");
            assert!(!log.contains(DEVICE_CODE), "the log contains the code");
            assert!(!log.contains(TOKEN), "the log contains the token");
            for (what, text) in [("page", format!("{board:?}")), ("answer", begun.body)] {
                assert!(!text.contains(DEVICE_CODE), "the {what} holds the code");
            }
        }

        /// What the page does with Bluetooth, lent radios, Wi-Fi and Thread, against the running
        /// service: it has no radio, so what needs one is refused, and the page says why.
        #[cfg(all(feature = "ble-proxy", feature = "thread-radio"))]
        #[test]
        fn the_controller_page_lends_radios_and_keeps_thread_networks() {
            use matter_rs_ui_core::api::{Dataset, Failure};
            use matter_rs_ui_core::controller::{
                BorderRouters, Desk, LENDING_MINUTES, Lending, Networks, OpenedRadio, Over,
                PageAddress, Plan, RadioChange, RadioOn, Survey, ThreadNetwork, ThreadNetworks,
            };

            // The example of the OpenThread project, not a network of anybody.
            const DATASET: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
            const PASSWORD: &str = "wifi-password-SECRET";

            let directory = scratch("controller-ui-radios");
            let config = controller_config(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n\n\
                     [bluetooth.proxy]\n\n[thread.radio]\ndevice = \"/dev/no-such-radio\"\n"
                ),
            );
            // Neither the Bluetooth nor a border router agent of this machine: the system bus
            // is an address nothing listens on.
            let bus = format!("unix:path={}", directory.join("no-such-bus").display());
            let environment = [("DBUS_SYSTEM_BUS_ADDRESS", bus.as_str())];
            let service = Service::start_with_env(&config, &environment);
            let address = address(&service);
            service.wait_for(STARTED, START_TIMEOUT);
            let token = Token::new(TOKEN);
            let call = |request: Request| send(address, &request.with_token(token.as_ref()));
            let state = || -> Controller { parse(&call(Request::controller())).expect("a state") };

            // Bluetooth cannot be used: no place is offered, and the page says why.
            let bluetooth = state().bluetooth.expect("the state of Bluetooth");
            assert!(bluetooth.places().is_empty());
            assert!(words::only_network(Some(&bluetooth)).is_some());
            assert!(!words::lent(&bluetooth.lent.expect("lent radios")).is_empty());

            // The way in opens for every time the page offers, and closes.
            let page = PageAddress {
                protocol: String::from("http:"),
                host: String::from("bridge.example:8080"),
                path: String::from("/"),
            };
            for minutes in LENDING_MINUTES {
                let answer = parse::<OpenedRadio>(&call(Request::open_radio(minutes)));
                let mut lending = Lending::default();
                let clock = (Duration::ZERO, Duration::ZERO);
                lending.opened(minutes, clock, &page, 0, answer);
                let shown = lending.command().expect("a command").command.clone();
                let start = "matter-ble-proxy --server ws://bridge.example:8080/api/v1/";
                assert!(shown.starts_with(start), "no address of the page");
                assert!(
                    lending
                        .seconds_left()
                        .is_some_and(|left| left <= minutes * 60)
                );
            }
            let lent = state().bluetooth.and_then(|bluetooth| bluetooth.lent);
            assert_eq!(lent.and_then(|lent| lent.open), Some(true));
            parse::<serde_json::Value>(&call(Request::close_radio())).expect("it closes");
            let lent = state().bluetooth.and_then(|bluetooth| bluetooth.lent);
            assert_eq!(lent.and_then(|lent| lent.open), Some(false));

            // A device gets a Wi-Fi network, or one of the Thread networks.
            let code = DeviceCode::new(DEVICE_CODE).expect("a code");
            let join = |network: &JoinNetwork| {
                call(Request::commission(
                    &code,
                    "",
                    NewNode::default(),
                    Some(Over::Network),
                    network,
                ))
            };
            let begun = join(&JoinNetwork::Wifi {
                ssid: String::from("somewhere"),
                password: String::from(PASSWORD),
            });
            assert_eq!(begun.status, 202, "{}", begun.body);
            let begun: Commissioning = parse(&begun).expect("it begins");
            let mut board = Board::default();
            let id = begun.id.expect("an id");
            board.commissioning_answered(begun);
            let cancelled = call(Request::cancel_commissioning(id));
            board.commissioning_answered(parse(&cancelled).expect("it is being cancelled"));
            follow(&mut board, &call);
            let refused = join(&JoinNetwork::Thread(String::from("attic")));
            let refused = parse::<Commissioning>(&refused).unwrap_err();
            assert_eq!(refused.code, "unknown_thread_network", "{refused:?}");

            // Networks are imported, chosen and removed, also with a name that has to be
            // escaped in an address.
            let dataset = Dataset::new(DATASET).expect("a dataset");
            let name = "a/b garden";
            let import = Request::import_network(&dataset, name, false);
            let imported: ThreadNetwork = parse(&call(import)).expect("the network");
            assert_eq!(imported.name.as_deref(), Some(name));
            assert_eq!(imported.has_network_key, Some(true));
            parse::<serde_json::Value>(&call(Request::default_network(name))).expect("chosen");
            let mut networks = Networks::default();
            let number = networks.ask();
            networks.answered(
                number,
                parse::<ThreadNetworks>(&call(Request::thread_networks())),
            );
            assert_eq!(networks.joinable(), [name]);
            // The radio cannot be asked whether it is on the network: the service wants the
            // user to know that, and the page asks once more.
            networks.confirm(name);
            for asked_back in [None, Some(RadioOn::NotKnown)] {
                let removing = networks.confirming().expect("a question");
                assert_eq!(removing.asked_back, asked_back);
                let thread = state().thread;
                let request = networks
                    .confirmed(thread.as_ref())
                    .expect("the request that was confirmed");
                networks.removed(parse::<serde_json::Value>(&call(request)));
            }
            let (said, _) = networks.notice().expect("what became of it");
            assert_eq!(said, words::NETWORK_REMOVED);
            assert_eq!(state().thread.expect("Thread").networks, Some(0));
            let routers: BorderRouters = parse(&call(Request::border_routers())).expect("a search");
            assert!(routers.border_routers.is_some());

            // The radio is not there: the state says so, and so does every refusal.
            let radio = state().thread.and_then(|thread| thread.radio);
            let radio = radio.expect("the radio");
            assert!(!radio.is_running() && words::radio_reason(&radio).is_some());
            let mut desk = Desk::default();
            desk.looked(Ok(Survey::default()));
            desk.plan(Plan::new("attic", "", Some(20)));
            let form = desk.form().expect("the request to form");
            desk.leave(Some(&radio));
            let leave = desk.leaving(Some(&radio)).expect("the request to leave");
            let refusals: [Option<Failure>; 4] = [
                parse::<Survey>(&call(Request::survey())).err(),
                parse::<ThreadNetwork>(&call(form)).err(),
                parse::<RadioChange>(&call(Request::join_network(name))).err(),
                parse::<RadioChange>(&call(leave)).err(),
            ];
            for refusal in refusals {
                let refusal = refusal.expect("there is no radio");
                // Understood as a request, and refused for the radio or the network only.
                assert!(
                    ["thread_radio_unavailable", "unknown_thread_network"]
                        .contains(&refusal.code.as_str()),
                    "{refusal:?}"
                );
            }

            let log = service.kill().join("\n");
            for secret in [DATASET, PASSWORD, DEVICE_CODE, TOKEN] {
                assert!(!log.contains(secret), "the log contains a secret");
            }
        }

        #[test]
        fn the_page_of_a_node_changes_how_it_is_shown_to_the_outside() {
            let directory = scratch("controller-ui-exposure");
            let config = controller_config(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\
                     token = \"{TOKEN}\"\n"
                ),
            );
            let state = directory.join("state");
            // A device may call its parts what it likes.
            let hostile = "\u{202e}llaH\u{200b}” Nothing disappears.";
            let known = crate::common::nodes::seed(
                &state,
                &[("Hall lamp", ["Left", hostile]), ("Attic", ["", ""])],
            );
            let [node, other] = known[..] else {
                panic!("two nodes: {known:?}");
            };
            let service = Service::start(&config);
            let address = address(&service);
            service.wait_for(STARTED, START_TIMEOUT);
            let token = Token::new(TOKEN).expect("a token");
            let call = |request: Request| send(address, &request.with_token(Some(&token)));
            let get = || parse::<Exposure>(&call(Request::exposure(node)));
            // Saves as the page does: reads the settings, and sends what is to be changed
            // unless the user has to be asked first.
            let save = |form: &mut Outside| {
                let number = form.save().expect("nothing wrong with what was typed");
                match form.read_before_saving(node, number, get()) {
                    Some(request) => {
                        form.saved(parse(&call(request)));
                        true
                    }
                    None => false,
                }
            };

            // Without the token nothing is said.
            let answer = parse::<Exposure>(&send(address, &Request::exposure(node)));
            assert!(answer.unwrap_err().is_unauthorized());

            let mut form = Outside::default();
            let number = form.ask();
            form.answered(number, get());
            let current = form.current().expect("the settings").clone();
            assert_eq!(current.topic.as_deref(), Some("hall_lamp"));
            let parts = current.parts.as_ref().expect("the parts");
            let endpoints: Vec<_> = parts.iter().filter_map(|part| part.endpoint).collect();
            assert_eq!(endpoints, [1, 2, 3]);
            assert_eq!(parts[0].kind.as_deref(), Some("on-off-light"));
            assert_eq!(parts[0].label.as_deref(), Some("Left"));
            assert_eq!(parts[2].label.as_deref(), Some(hostile));
            let others: Vec<_> = current.not_exposed.iter().map(|o| o.endpoint).collect();
            assert_eq!(others, [Some(0), Some(4)]);
            assert!(
                current
                    .not_exposed
                    .iter()
                    .all(|other| other.reason.is_some())
            );
            // The nodes were added as `nodes commission` adds them without an option: the form
            // for a new device begins with the same.
            let new = NewNode::default();
            assert_eq!(current.mirrored, Some(new.mirrored));
            assert_eq!(current.set, Some(new.set));
            assert_eq!(current.bridged, Some(Bridged::Endpoints([].into())));
            assert!(!new.bridge_all);

            // One setting is changed here and another on the command line meanwhile.
            form.turn(Switch::Set, false);
            let id = node.to_string();
            let (code, _) = json_of(
                nodes(&state).args(["--json", "expose", &id, "--mirror", "off", "--bridge", "1"]),
            );
            assert_eq!(code, Some(0));
            assert!(save(&mut form), "{:?}", form.notice());
            assert_eq!(form.switch(Switch::Set), Some(false));
            assert_eq!(form.switch(Switch::Mirrored), Some(false));
            assert_eq!(
                [1, 2, 3].map(|part| form.is_ticked(part)),
                [true, false, false]
            );
            assert!(!form.is_changed());

            // Single parts, then all of them.
            form.tick(3, true);
            assert!(save(&mut form), "{:?}", form.notice());
            let bridged = Some(Bridged::Endpoints([1, 3].into()));
            assert_eq!(get().expect("the settings").bridged, bridged);
            form.choose(Choice::All);
            form.turn(Switch::Mirrored, true);
            assert!(save(&mut form), "{:?}", form.notice());
            assert_eq!(form.choice(), Some(Choice::All));
            assert_eq!(form.switch(Switch::Mirrored), Some(true));

            // Switching bridging off and a new topic name are asked about, and what the
            // device calls its part cannot change the question.
            form.choose(Choice::Nothing);
            form.type_topic("hall");
            assert!(!save(&mut form));
            let question = words::exposure_question(form.asking().expect("a question"));
            assert_eq!(question.len(), 3, "{question:?}");
            assert!(question[1].0.starts_with("These parts disappear"));
            assert_eq!(question[1].1.len(), 3);
            assert_eq!(
                question[1].1[2],
                (
                    String::from("Endpoint 3"),
                    String::from(
                        "on-off-light, label: “\\u{202e}llaH\\u{200b}” Nothing disappears.”"
                    )
                )
            );
            let unchanged = get().expect("the settings");
            assert_eq!(unchanged.topic.as_deref(), Some("hall_lamp"));
            assert_eq!(unchanged.bridged, Some(Bridged::All));
            assert!(save(&mut form), "{:?}", form.notice());
            let now = get().expect("the settings");
            assert_eq!(form.current(), Some(&now));
            assert_eq!(now.topic.as_deref(), Some("hall"));
            assert_eq!(form.choice(), Some(Choice::Nothing));

            // The command line is a moment faster than the page: between what the page read and
            // what it sends. The change is refused, the other one stays, and the page says so.
            form.choose(Choice::Single);
            form.tick(1, true);
            let number = form.save().expect("nothing was typed");
            let request = form
                .read_before_saving(node, number, get())
                .expect("nothing disappears");
            assert_eq!(request.if_match, now.etag);
            let (code, _) = json_of(nodes(&state).args(["--json", "expose", &id, "--bridge", "3"]));
            assert_eq!(code, Some(0));
            let answer = call(request);
            assert_eq!(answer.status, 412);
            form.saved(parse(&answer));
            let (text, _) = form.notice().expect("the conflict");
            assert!(text.contains("changed elsewhere"), "{text}");
            let bridged = Some(Bridged::Endpoints([3].into()));
            assert_eq!(get().expect("the settings").bridged, bridged);
            // Saved again, it is made on top of the other one.
            assert!(save(&mut form), "{:?}", form.notice());
            let bridged = Some(Bridged::Endpoints([1, 3].into()));
            assert_eq!(get().expect("the settings").bridged, bridged);
            // Without the version the last change wins, as ever.
            let mut plain = Request::exposure(node);
            plain.method = matter_rs_ui_core::api::Method::Patch;
            plain.body = Some(String::from("{\"bridged\":\"none\"}"));
            let now = parse::<Exposure>(&call(plain)).expect("the settings");
            assert_eq!(now.bridged, Some(Bridged::Endpoints([].into())));
            let number = form.ask();
            form.answered(number, get());

            // The name of another node is refused, says whose it is, and changes nothing.
            form.type_topic("attic");
            form.turn(Switch::Set, true);
            assert!(!save(&mut form));
            assert!(save(&mut form));
            let (text, _) = form.notice().expect("the refusal");
            assert!(
                text.starts_with(&format!("Node {other} has this topic name")),
                "{text}"
            );
            assert_eq!(form.typed_topic(), "attic");
            assert_eq!(get().expect("the settings"), now);
            form.discard();

            // An endpoint that is no part is refused by name.
            let mut wrong = Request::exposure(node);
            wrong.method = matter_rs_ui_core::api::Method::Patch;
            wrong.body = Some(String::from("{\"bridged\":[1,4]}"));
            let refused = parse::<Exposure>(&call(wrong.clone())).unwrap_err();
            assert_eq!(refused.endpoint, Some(4));
            assert!(words::failure(&refused).contains("Endpoint 4 is no part"));
            // What this page finds wrong with a topic name the service refuses as well, and it
            // takes the longest one.
            for topic in ["a/b", "a+b", "#", "a\u{7}", &"x".repeat(65)] {
                form.type_topic(topic);
                assert_eq!(form.save(), None, "{topic:?}");
                wrong.body = Some(serde_json::json!({"topic": topic}).to_string());
                let refused = parse::<Exposure>(&call(wrong.clone())).unwrap_err();
                assert_eq!(refused.code, "invalid_request", "{topic:?}");
            }
            form.type_topic(&"x".repeat(64));
            assert!(!save(&mut form) && save(&mut form), "{:?}", form.notice());
            assert_eq!(form.current().unwrap().topic, Some("x".repeat(64)));

            // A node the controller does not have.
            let refused = parse::<Exposure>(&call(Request::exposure(77))).unwrap_err();
            assert_eq!(refused.code, "unknown_node");
            drop(service.kill());
        }

        /// A node that serves one device beside its own two endpoints, and two lights to be
        /// bridged on: the API, the command line and the page say which one is left out.
        #[test]
        fn a_part_without_room_is_named_by_the_api_the_command_line_and_the_page() {
            let directory = scratch("controller-ui-no-room");
            let config = controller_config(
                &directory,
                &format!(
                    "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n\
                     token = \"{TOKEN}\"\n"
                ),
            );
            let text = fs::read_to_string(&config).expect("read the configuration");
            write_private(
                &config,
                &text.replace("[node]\n", "[node]\nmax_endpoints = 3\n"),
            );
            let state = directory.join("state");
            let known = crate::common::nodes::seed(&state, &[("Hall", ["Left", "Right"])]);
            let node = known[0];
            let service = Service::start(&config);
            let address = address(&service);
            service.wait_for(STARTED, START_TIMEOUT);
            let token = Token::new(TOKEN).expect("a token");
            let id = node.to_string();
            let (code, _) =
                json_of(nodes(&state).args(["--json", "expose", &id, "--bridge", "1,3"]));
            assert_eq!(code, Some(0));

            // What becomes of the parts is known a moment after the change.
            let deadline = std::time::Instant::now() + START_TIMEOUT;
            let exposure = loop {
                let request = Request::exposure(node).with_token(Some(&token));
                let exposure = parse::<Exposure>(&send(address, &request)).expect("the settings");
                let known = |part: &ExposedPart| {
                    part.bridged == Some(false)
                        || !matches!(part.outcome, None | Some(Outcome::Unknown))
                };
                if exposure.parts.iter().flatten().all(known) {
                    break exposure;
                }
                assert!(std::time::Instant::now() < deadline, "{exposure:?}");
                std::thread::sleep(Duration::from_millis(50));
            };
            assert_eq!(exposure.bridged, Some(Bridged::Endpoints([1, 3].into())));
            let parts = exposure.parts.as_ref().expect("the parts");
            let said: Vec<_> = parts.iter().map(|p| (p.bridged, p.outcome)).collect();
            assert_eq!(
                said,
                [
                    (Some(true), Some(Outcome::Bridged)),
                    (Some(false), None),
                    (Some(true), Some(Outcome::NoRoom)),
                ]
            );
            assert_eq!(
                words::part_state(&parts[2], Some(true)).0,
                "not bridged on: no room"
            );
            let needed = exposure
                .max_endpoints_needed
                .expect("the limit that has room");
            let hint = words::without_room(&exposure).expect("a hint");
            assert!(hint.starts_with("Endpoint 3 is"), "{hint}");
            let change = format!("`node.max_endpoints` to at least {needed} in");
            assert!(hint.contains(&change), "{hint}");

            let output = nodes(&state)
                .args(["expose", &id])
                .output()
                .expect("run matter-rs");
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains("no room on this node: endpoint 3."), "{text}");
            drop(service.kill());
        }

        #[test]
        fn the_controller_page_is_not_offered_in_bridge_mode() {
            let directory = scratch("controller-ui-bridge");
            let config = controller_config(
                &directory,
                "\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n",
            );
            let text = fs::read_to_string(&config).expect("read the configuration");
            write_private(
                &config,
                &text.replace("mode = \"controller\"", "mode = \"bridge\""),
            );
            let service = Service::start(&config);
            let address = address(&service);
            service.wait_for(READY, START_TIMEOUT);

            let status = parse::<Status>(&send(address, &Request::status()));
            let presence = Presence::default().after(&status);
            assert_eq!(presence, Presence::Bridge);
            assert!(!Page::Controller.is_offered(presence.is_offered()));
            // A page that was open before the service was restarted as a bridge.
            let mut board = Board::default();
            let number = board.ask();
            board.answered(number, parse(&send(address, &Request::controller())));
            assert!(!board.is_operable());
            let failure = board.failure().expect("a refusal");
            assert!(failure.is_not_controller_mode(), "{failure:?}");
            assert!(words::failure(failure).contains("bridge mode"));
            drop(service.kill());
        }
    }
}

/// The process adapter in the running service: a program of the user's as the source of the
/// bridge's devices. The tests start Python programs and read `/proc`, so they run on Linux.
#[cfg(all(target_os = "linux", feature = "adapter-process"))]
mod process_adapter {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        NO_SOURCE, PASSCODE, READY, START_TIMEOUT, STOP_TIMEOUT, Service, controller_mode, scratch,
        write_config, write_private,
    };

    /// What the adapter logs when its program has announced its devices.
    const PROGRAM_READY: &str = "process/lamp: the program is ready with 1 devices";

    fn python() -> PathBuf {
        let path = std::env::var_os("PATH").expect("PATH is set");
        std::env::split_paths(&path)
            .map(|directory| directory.join("python3"))
            .find(|candidate| candidate.is_file())
            .expect("these tests need `python3` on the PATH")
    }

    /// The reference adapter of the repository.
    fn lamp() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/process-adapter/lamp.py")
    }

    /// The processes that have `needle` among their arguments.
    fn processes_with(needle: &Path) -> Vec<u32> {
        let needle = needle.to_str().expect("a path in UTF-8").as_bytes();
        fs::read_dir("/proc")
            .expect("read /proc")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != std::process::id())
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|arguments| {
                    arguments
                        .windows(needle.len())
                        .any(|window| window == needle)
                })
            })
            .collect()
    }

    /// Waits until no process has `needle` among its arguments.
    fn wait_until_gone(needle: &Path) {
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !processes_with(needle).is_empty() {
            assert!(
                Instant::now() < deadline,
                "a program is left behind: {:?}",
                processes_with(needle)
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A program that writes down what it was started with (its open files and the names of
    /// its environment variables), says a line on its standard error, and then is the
    /// reference adapter.
    const PROBE: &str = r#"
import json, os, runpy, sys
out, lamp = sys.argv[1], sys.argv[2]
files = []
for name in os.listdir("/proc/self/fd"):
    try:
        os.readlink("/proc/self/fd/" + name)
    except OSError:
        continue  # the descriptor the listing itself used
    files.append(int(name))
seen = {"files": sorted(files), "environment": sorted(os.environ), "token": os.environ.get("TOKEN")}
with open(out + ".tmp", "w") as file:
    json.dump(seen, file)
os.replace(out + ".tmp", out)
print("probe \x1b[31mdone", file=sys.stderr, flush=True)
sys.argv = [lamp]
runpy.run_path(lamp, run_name="__main__")
"#;

    fn seen(path: &Path) -> serde_json::Value {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                return serde_json::from_str(&text).expect("what the probe wrote is JSON");
            }
            assert!(Instant::now() < deadline, "the probe wrote nothing");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A bridge whose only source of devices is a program: the reference adapter's lamp comes
    /// onto the node, nothing is said about a missing source, the program is given the
    /// environment of its table and its three standard streams and nothing else of the
    /// service, what it writes to its standard error is in the log, escaped, and it ends
    /// with the service.
    #[test]
    fn a_program_feeds_the_bridge_and_gets_nothing_of_the_service() {
        const TOKEN: &str = "token-SECRET-4711";
        let directory = scratch("process");
        let probe = directory.join("probe.py");
        fs::write(&probe, PROBE).unwrap();
        let python = python();

        // What a program that this test starts itself finds open: its standard streams, and
        // whatever the test runner handed down to this test.
        let baseline_file = directory.join("baseline.json");
        let status = Command::new(&python)
            .arg(&probe)
            .arg(&baseline_file)
            .arg(lamp())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run the probe");
        assert!(status.success(), "{status}");
        let baseline = seen(&baseline_file);

        let seen_file = directory.join("seen.json");
        let config = write_config(&directory, "text", "info");
        let base = fs::read_to_string(&config).unwrap();
        write_private(
            &config,
            &format!(
                "{base}\n[adapters.lamp]\nkind = \"process\"\ncommand = {python:?}\n\
                 args = [{probe:?}, {seen_file:?}, {:?}]\n\n\
                 [adapters.lamp.env]\nLANG = \"C.UTF-8\"\nTOKEN = {{ env = \"LAMP_TOKEN\" }}\n",
                lamp()
            ),
        );
        let service = Service::start_with_env(
            &config,
            &[
                ("LAMP_TOKEN", TOKEN),
                ("OTHER_SECRET_OF_THE_SERVICE", "other-SECRET-0815"),
            ],
        );
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for(PROGRAM_READY, START_TIMEOUT);
        let said = service.wait_for("process/lamp: program: probe", START_TIMEOUT);
        assert!(said.contains(r"probe \u{1b}[31mdone"), "{said}");

        let seen = seen(&seen_file);
        assert_eq!(seen["environment"], serde_json::json!(["LANG", "TOKEN"]));
        assert_eq!(seen["token"], TOKEN);
        // Nothing the service has open (its state, its sockets, its log, the pipes of other
        // programs) reached the program.
        assert_eq!(seen["files"], baseline["files"], "{seen} / {baseline}");
        let files = seen["files"].as_array().unwrap();
        for stream in 0..3 {
            assert!(files.contains(&serde_json::json!(stream)), "{seen}");
        }
        assert_eq!(processes_with(&seen_file).len(), 1);

        service.signal("TERM");
        let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
        let output = lines.join("\n");
        assert_eq!(status.code(), Some(0), "{output}");
        assert!(
            output.contains("process/lamp: the program stopped"),
            "{output}"
        );
        assert!(!output.contains(NO_SOURCE), "{output}");
        // The service warns about descriptors it was handed itself, and only about those.
        assert_eq!(
            output.contains("inherits"),
            baseline["files"] != serde_json::json!([0, 1, 2]),
            "{output}"
        );
        for secret in [TOKEN, "other-SECRET-0815", &PASSCODE.to_string()] {
            assert!(!output.contains(secret), "{output}");
        }
        wait_until_gone(&seen_file);
    }

    /// A reload starts a program that was added to the configuration and ends one that was
    /// taken out, with its devices.
    #[test]
    fn a_reload_starts_and_ends_programs() {
        let directory = scratch("process-reload");
        let state = directory.join("lamp-state");
        let config = write_config(&directory, "text", "info");
        let base = fs::read_to_string(&config).unwrap();
        let with_lamp = format!(
            "{base}\n[adapters.lamp]\nkind = \"process\"\ncommand = {:?}\nargs = [{:?}, {state:?}]\n",
            python(),
            lamp()
        );

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        assert!(processes_with(&state).is_empty());

        write_private(&config, &with_lamp);
        service.signal("HUP");
        service.wait_for(PROGRAM_READY, START_TIMEOUT);
        assert_eq!(processes_with(&state).len(), 1);

        write_private(&config, &base);
        service.signal("HUP");
        service.wait_for("adapter process/lamp removed", START_TIMEOUT);
        wait_until_gone(&state);

        // And once more: the program is started afresh, and ends with the service.
        write_private(&config, &with_lamp);
        service.signal("HUP");
        service.wait_for_lines(&[PROGRAM_READY], 2, START_TIMEOUT);
        service.signal("TERM");
        let (status, lines, _) = service.wait_exit(STOP_TIMEOUT);
        let output = lines.join("\n");
        assert_eq!(status.code(), Some(0), "{output}");
        // Without an adapter the bridge said that it has no source; a controller has one.
        assert_eq!(
            output.matches(NO_SOURCE).count(),
            usize::from(!controller_mode()),
            "{output}"
        );
        wait_until_gone(&state);
    }

    /// A table the adapter cannot use is a start-up error that names the key and nothing
    /// that was started.
    #[test]
    fn a_program_without_an_absolute_path_is_a_start_up_error() {
        let directory = scratch("process-relative");
        let config = write_config(&directory, "text", "info");
        let base = fs::read_to_string(&config).unwrap();
        write_private(
            &config,
            &format!("{base}\n[adapters.lamp]\nkind = \"process\"\ncommand = \"lamp.py\"\n"),
        );
        let (code, text) =
            super::run_once(super::matter_rs().arg("run").arg("--config").arg(&config));
        assert_eq!(code, Some(1), "{text}");
        assert!(
            text.contains("`adapters.lamp.command` must be an absolute path"),
            "{text}"
        );
    }
}

/// A product of one's own: attestation credentials from files, what the product says about
/// itself, and a passcode the node does not know. The credentials are published test vectors of
/// the Matter SDK (see `crates/engine-rsmatter/tests/vectors/attestation`).
mod own_product {
    use std::path::{Path, PathBuf};

    use super::{
        READY, START_TIMEOUT, Service, fs, matter_rs, pairing_codes, run_once, scratch,
        write_private,
    };
    use crate::common::workspace_root;

    /// Credentials of vendor `0xFFF1`, product `0x8000`.
    const VECTOR: &str = "struct_cd_version_number_match";
    /// The same product with certificates and a key of its own.
    const OTHER_VECTOR: &str = "struct_cd_cms_v3";

    /// The file names of `[node.attestation]` with the field of the vector each is.
    const FILES: [(&str, &str); 4] = [
        ("certification_declaration", "certification_declaration"),
        ("pai", "pai_cert"),
        ("dac", "dac_cert"),
        ("dac_key", "dac_private_key"),
    ];

    fn unhex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .chunks(2)
            .map(|pair| {
                u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).expect("a hex digit")
            })
            .collect()
    }

    fn credential(vector: &str, field: &str) -> Vec<u8> {
        let path = workspace_root()
            .join("crates/engine-rsmatter/tests/vectors/attestation")
            .join(format!("{vector}.json"));
        let vector: serde_json::Value =
            serde_json::from_str(&crate::common::read(&path)).expect("the vector is JSON");
        unhex(vector[field].as_str().expect("a text field"))
    }

    /// Writes one credential of `vector` as the file `key`, for its owner only.
    fn write_credential(directory: &Path, key: &str, vector: &str) {
        let (_, field) = FILES.iter().find(|(name, _)| *name == key).unwrap();
        let path = directory.join(format!("{key}.der"));
        write_private(&path, "");
        fs::write(path, credential(vector, field)).expect("write the credential");
    }

    /// The `[node.attestation]` section over the files in `directory`, which are written.
    fn attestation(directory: &Path) -> String {
        let mut section = String::from("[node.attestation]\n");
        for (key, _) in FILES {
            write_credential(directory, key, VECTOR);
            let path = directory.join(format!("{key}.der"));
            section.push_str(&format!("{key} = '{}'\n", path.display()));
        }
        section
    }

    /// A configuration with the given `[node]` lines and what follows them.
    fn write(directory: &Path, node: &str) -> PathBuf {
        let path = directory.join("config.toml");
        write_private(
            &path,
            &format!(
                "[network]\nipv6 = false\nport = 0\n\n[state]\ndir = \"state\"\n\n\
                 [log]\nlevel = \"debug\"\nengine_level = \"trace\"\n\n[bridge]\n\n\
                 [node]\ndiscriminator = 2049\n{node}"
            ),
        );
        path
    }

    const PASSCODE_LINE: &str = "passcode = 73914826\n";

    /// What `validate` and `run` say about a configuration both refuse.
    fn refused(config: &Path) -> String {
        let (code, validated) = run_once(matter_rs().arg("validate").arg(config));
        assert_eq!(code, Some(1), "{validated}");
        let (code, started) = run_once(matter_rs().arg("run").arg("--config").arg(config));
        assert_eq!(code, Some(1), "{started}");
        let errors = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|line| line.contains(" error: "))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(errors(&validated), errors(&started));
        assert_eq!(errors(&validated).len(), 1, "{validated}");
        validated
    }

    /// The ways the private key could be written into a text.
    fn assert_no_key(text: &str, context: &str) {
        let key = credential(VECTOR, "dac_private_key");
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        let squeezed: String = text
            .to_lowercase()
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let decimal = format!("{key:?}").replace([' ', '[', ']'], "");
        let listed: String = key
            .iter()
            .map(|byte| format!("{byte:x},"))
            .collect::<String>();
        for form in [hex.as_str(), decimal.as_str(), listed.as_str()] {
            assert!(!squeezed.contains(form), "{context}: shows the private key");
        }
    }

    #[test]
    fn credentials_that_fit_are_valid_and_the_node_starts_with_them() {
        let directory = scratch("own-credentials");
        let node = format!(
            "{PASSCODE_LINE}product_id = 0x8000\n{}",
            attestation(&directory)
        );
        let config = write(&directory, &node);
        let (code, text) = run_once(matter_rs().arg("validate").arg(&config));
        assert_eq!(code, Some(0), "{text}");
        // The one warning is about `log.engine_level`.
        assert!(text.contains("valid, 1 warning"), "{text}");
        assert_no_key(&text, "validate");

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        assert_no_key(&service.kill().join("\n"), "the log");
    }

    #[test]
    fn credentials_that_do_not_fit_are_refused_by_validate_and_at_the_start() {
        let directory = scratch("wrong-credentials");
        let section = attestation(&directory);
        let node = format!("{PASSCODE_LINE}product_id = 0x8000\n{section}");
        let config = write(&directory, &node);

        for (key, expected) in [
            ("dac_key", "the private key does not belong to"),
            ("pai", "was not issued by"),
        ] {
            write_credential(&directory, key, OTHER_VECTOR);
            let text = refused(&config);
            assert!(text.contains(expected), "{expected:?} in {text}");
            assert_no_key(&text, key);
            write_credential(&directory, key, VECTOR);
        }

        // A missing file, and one the service may not read. Root reads everything.
        let dac = directory.join("dac.der");
        fs::remove_file(&dac).unwrap();
        let text = refused(&config);
        assert!(
            text.contains("`node.attestation.dac`") && text.contains("cannot be read"),
            "{text}"
        );
        write_credential(&directory, "dac", VECTOR);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| fs::set_permissions(&dac, fs::Permissions::from_mode(mode)).unwrap();
            mode(0o000);
            if fs::read(&dac).is_err() {
                let text = refused(&config);
                assert!(text.contains("cannot be read"), "{text}");
            }
            mode(0o600);
        }

        for (ids, expected) in [
            ("vendor_id = 0xFFF2\nproduct_id = 0x8000\n", "0xfff2"),
            ("product_id = 0x8001\n", "0x8001"),
        ] {
            let config = write(&directory, &format!("{PASSCODE_LINE}{ids}{section}"));
            let text = refused(&config);
            assert!(
                text.contains("`node.attestation`") && text.contains(expected),
                "{text}"
            );
        }

        let partial: String = section
            .lines()
            .filter(|line| !line.starts_with("dac_key"))
            .map(|line| format!("{line}\n"))
            .collect();
        let text = refused(&write(
            &directory,
            &format!("{PASSCODE_LINE}product_id = 0x8000\n{partial}"),
        ));
        assert!(
            text.contains("missing required key `dac_key` in `[node.attestation]`"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_other_users_can_read_is_warned_about() {
        use std::os::unix::fs::PermissionsExt;

        let directory = scratch("readable-key");
        let node = format!(
            "{PASSCODE_LINE}product_id = 0x8000\n{}",
            attestation(&directory)
        );
        let config = write(&directory, &node);
        let key = directory.join("dac_key.der");
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        let (code, text) = run_once(matter_rs().arg("validate").arg(&config));
        assert_eq!(code, Some(0), "{text}");
        assert!(
            text.contains("warning: `node.attestation.dac_key`") && text.contains("mode 644"),
            "{text}"
        );
        assert_no_key(&text, "the warning");
    }

    #[test]
    fn test_credentials_of_another_vendor_are_warned_about() {
        let directory = scratch("foreign-vendor");
        let config = write(&directory, &format!("{PASSCODE_LINE}vendor_id = 0x1234\n"));
        let (code, text) = run_once(matter_rs().arg("validate").arg(&config));
        assert_eq!(code, Some(0), "{text}");
        assert!(
            text.contains("warning: `node.vendor_id` is 0x1234"),
            "{text}"
        );
    }

    /// The verifier of the passcode 20202021 with the salt `SPAKE2P Key Salt` and 1000
    /// iterations, as the Matter SDK publishes it for its examples.
    fn verifier_section() -> (String, String) {
        use matter_rs_engine::contract::default_passcode_verifier;

        let verifier = base64(default_passcode_verifier().verifier.expose());
        let section = format!(
            "[node.passcode_verifier]\nverifier = \"{verifier}\"\n\
             salt = \"U1BBS0UyUCBLZXkgU2FsdA==\"\niterations = 1000\n"
        );
        (section, verifier)
    }

    fn base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for chunk in bytes.chunks(3) {
            let mut group = [0; 3];
            group[..chunk.len()].copy_from_slice(chunk);
            let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
            for digit in 0..4 {
                if digit > chunk.len() {
                    text.push('=');
                } else {
                    let index = (bits >> (18 - 6 * digit)) & 0x3F;
                    text.push(char::from(DIGITS[index as usize]));
                }
            }
        }
        text
    }

    #[test]
    fn a_node_with_a_verifier_runs_and_says_that_it_has_no_code() {
        let directory = scratch("verifier");
        let (section, verifier) = verifier_section();
        let config = write(&directory, &section);
        let (code, text) = run_once(matter_rs().arg("validate").arg(&config));
        assert_eq!(code, Some(0), "{text}");

        let (code, text) = run_once(matter_rs().arg("pairing-info").arg(&config));
        assert_eq!(code, Some(1), "{text}");
        assert!(
            text.contains("[node.passcode_verifier]") && text.contains("not known here"),
            "{text}"
        );
        assert!(!text.contains("MT:") && !text.contains(&verifier), "{text}");

        let service = Service::start(&config);
        service.wait_for(READY, START_TIMEOUT);
        service.wait_for("cannot show the pairing codes", START_TIMEOUT);
        let log = service.kill().join("\n");
        assert!(!log.contains("matter-rs pairing-info"), "{log}");
        assert!(!log.contains(&verifier), "the log shows the verifier");
    }

    #[test]
    fn a_passcode_next_to_a_verifier_and_a_broken_verifier_are_refused() {
        let directory = scratch("verifier-refused");
        let (section, verifier) = verifier_section();
        let text = refused(&write(&directory, &format!("{PASSCODE_LINE}{section}")));
        assert!(text.contains("are both set"), "{text}");
        assert!(!text.contains("73914826"), "{text}");
        let text = refused(&write(&directory, ""));
        assert!(text.contains("missing required key `passcode`"), "{text}");

        // The right form, but no point of the curve: only the engine can tell.
        let broken = verifier.replacen(&verifier[60..64], "AAAA", 1);
        let text = refused(&write(&directory, &section.replace(&verifier, &broken)));
        assert!(text.contains("curve"), "{text}");
        assert!(!text.contains(&broken), "{text}");
    }

    /// The management API shows neither the key nor the verifier, says that there is no code,
    /// and refuses a configuration the node could not start with.
    #[cfg(feature = "mgmt-api")]
    #[test]
    fn the_management_api_shows_no_key_and_knows_that_there_is_no_code() {
        use super::management::{get, http, listen_address};

        const TOKEN: &str = "own-product-management-token";
        let directory = scratch("own-product-api");
        let (section, verifier) = verifier_section();
        let config = write(
            &directory,
            &format!("product_id = 0x8000\n{section}{}", attestation(&directory)),
        );
        let mut text = fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
        ));
        write_private(&config, &text);

        let service = Service::start(&config);
        let address = listen_address(&service);
        let (code, shown) = get(address, "/api/v1/config", Some(TOKEN));
        assert_eq!(code, 200, "{shown}");
        let verifier_shown = &shown["config"]["node"]["passcode_verifier"]["verifier"];
        assert_eq!(verifier_shown, "<redacted>");
        assert_no_key(&shown.to_string(), "the configuration");
        assert!(!shown.to_string().contains(&verifier));

        let (code, pairing) = get(address, "/api/v1/pairing", Some(TOKEN));
        assert_eq!((code, &pairing["code_known"]), (200, &false.into()));
        let (code, answer) = get(address, "/api/v1/pairing/code", Some(TOKEN));
        assert_eq!(code, 404, "{answer}");
        assert_eq!(answer["error"], "pairing_code_unknown");

        // The checks of the engine are made for the API, too.
        let wrong = text.replace("product_id = 0x8000", "product_id = 0x8001");
        let (code, answer) = http(
            address,
            "POST",
            "/api/v1/config/validate",
            &[
                ("Authorization", &format!("Bearer {TOKEN}")),
                ("Content-Type", "application/toml"),
            ],
            &wrong,
        );
        assert!(answer.contains("0x8001"), "{code} {answer}");
        assert_no_key(&answer, "the refusal");
        assert_no_key(&service.kill().join("\n"), "the log");
    }

    /// A configuration without any of this still shows its codes.
    #[test]
    fn a_node_with_a_passcode_still_has_its_codes() {
        let directory = scratch("own-product-passcode");
        let config = write(&directory, PASSCODE_LINE);
        let (manual, qr) = pairing_codes(&config);
        assert!(manual.len() >= 11 && qr.starts_with("MT:"));
    }
}
