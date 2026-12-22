//! Runs `matter-rs run` as a real process: start-up, the log it writes, start-up errors and the
//! clean stop on a signal.
//!
//! Every test uses its own state directory, and every node listens on a UDP port the system
//! assigns (`port = 0`), so the tests run in parallel, also next to another run of the suite.
//! No test names a fixed port: a test that needs a port taken binds port 0 first and uses what
//! the system gave it. The nodes listen on IPv4 only, which every CI runner has.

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

/// A configuration with the given Matter port and the given lines of the `[log]` section.
fn write_config_with_log(directory: &Path, port: u16, log: &str) -> PathBuf {
    let path = directory.join("config.toml");
    let text = format!(
        "[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n\n\
         [network]\nipv4 = true\nipv6 = false\nport = {port}\n\n\
         [state]\ndir = \"state\"\n\n\
         [log]\n{log}\n\
         [bridge]\n"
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

/// The binary with a predictable environment.
fn matter_rs() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG");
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
        let mut child = matter_rs()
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
        service.signal(signal);
        let (status, lines, elapsed) = service.wait_exit(STOP_TIMEOUT);
        let output = lines.join("\n");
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
    for expected in [
        "needed=2",
        "limit=18",
        "headroom=16",
        "derived from the configured devices",
    ] {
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
#[cfg(feature = "adapter-mqtt")]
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
    fn http(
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

    fn get(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, serde_json::Value) {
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
    fn listen_address(service: &Service) -> SocketAddr {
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
}
