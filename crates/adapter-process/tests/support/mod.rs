//! Shared helpers of the integration tests: a bridge on the fake engine with process adapters
//! and a mock adapter under one supervisor, test programs in Python, and the files those
//! programs leave for the test to read.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use matter_rs_adapter_api::testing::MockControl;
use matter_rs_adapter_api::{
    AdapterFactory, AdapterId, Health, Supervisor, SupervisorOptions, TokioTimer,
};
use matter_rs_adapter_process::{Config, Limits, ProcessAdapter};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceKey, DeviceKind, DeviceSpec, InitialValues, Options,
};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, AttributeId, ClusterId, CommandId, EndpointId, MemoryStorage, NetworkConfig,
    NodeIdentity, ProductId, Secret, Status, Value, VendorId,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;

pub const ON_OFF: ClusterId = ClusterId::new(0x0006);
pub const OFF: CommandId = CommandId::new(0x00);
pub const ON: CommandId = CommandId::new(0x01);
pub const ON_OFF_VALUE: AttributeId = AttributeId::new(0x0000);
pub const BRIDGED_DEVICE: ClusterId = ClusterId::new(0x0039);
pub const REACHABLE: AttributeId = AttributeId::new(0x0011);

/// How long a test waits for something that must happen. Long, because the programs are
/// started on a machine that may be busy; a test never waits this long when all is well.
pub const WAIT: Duration = Duration::from_secs(120);

/// The key of the device of the mock adapter that every harness runs beside the programs.
pub const OTHER: &str = "other";

/// A directory of its own for one test, removed when the test is through.
pub struct Scratch {
    pub dir: PathBuf,
}

impl Scratch {
    pub fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("matter-rs-process-{}-{name}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("remove an old scratch directory");
        }
        fs::create_dir_all(&dir).expect("create the scratch directory");
        Self { dir }
    }

    /// The directory of a program of this test.
    pub fn of(&self, program: &str) -> PathBuf {
        let dir = self.dir.join(program);
        fs::create_dir_all(&dir).expect("create the directory of the program");
        dir
    }
}

impl Scratch {
    /// The processes that were started with this directory among their arguments, as every
    /// test program is. Empty where the system does not show the arguments of processes.
    pub fn processes(&self) -> Vec<u32> {
        let needle = self.dir.to_str().expect("a path in UTF-8").as_bytes();
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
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

    /// Waits until no process of this test is left.
    pub async fn until_no_process_is_left(&self) {
        until("no process of the test is left", || {
            self.processes().is_empty()
        })
        .await;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The Python interpreter, which the test programs and the reference adapter need.
pub fn python() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|directory| directory.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("these tests need `python3` on the PATH")
}

/// The directory of this crate's test support files.
pub fn support() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support")
}

/// The root of the repository.
pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The configuration of an instance that runs `command` with `args`.
pub fn config(command: PathBuf, args: &[&Path]) -> Config {
    Config {
        command,
        args: args
            .iter()
            .map(|argument| argument.to_str().expect("a path in UTF-8").to_owned())
            .collect(),
        env: BTreeMap::new(),
        cwd: None,
    }
}

/// A test program: the prelude and `body`, written into the directory `name` of the scratch
/// directory, which the program gets as its first argument.
pub fn program(scratch: &Scratch, name: &str, body: &str) -> Config {
    let dir = scratch.of(name);
    let prelude = fs::read_to_string(support().join("prelude.py")).expect("read the prelude");
    let script = dir.join("program.py");
    fs::write(&script, format!("{prelude}\n{body}")).expect("write the program");
    config(python(), &[&script, &dir])
}

/// The lines a program noted, whole lines only.
pub fn notes(scratch: &Scratch, name: &str) -> Vec<String> {
    let text = fs::read_to_string(scratch.dir.join(name).join("notes")).unwrap_or_default();
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    whole.lines().map(str::to_owned).collect()
}

/// A file a program wrote in one piece, trimmed; `None` while it is not there.
pub fn file(scratch: &Scratch, name: &str, file: &str) -> Option<String> {
    fs::read_to_string(scratch.dir.join(name).join(file))
        .ok()
        .map(|text| text.trim().to_owned())
}

/// How often a program was started.
pub fn runs(scratch: &Scratch, name: &str) -> usize {
    file(scratch, name, "runs")
        .and_then(|text| text.parse().ok())
        .unwrap_or(0)
}

/// The process id a program wrote last.
pub fn pid(scratch: &Scratch, name: &str) -> Option<u32> {
    file(scratch, name, "pid").and_then(|text| text.parse().ok())
}

/// Whether a process exists, be it only as one that has ended and was not waited for.
pub fn exists(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    // No permission to signal it means that it exists.
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// Waits until `condition` holds.
pub async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Bounds for tests: the service asks often whether the program is alive and gives it long
/// to greet and to answer, so that a program is not taken to hang because the machine is busy.
/// A test that is about a time sets that time itself.
pub fn quick() -> Limits {
    Limits {
        ping_interval: Duration::from_millis(100),
        // Long enough for a program on a machine that is busy with other tests.
        hello_timeout: Duration::from_secs(60),
        ping_timeout: Duration::from_secs(30),
        stop_timeout: Duration::from_secs(2),
        ..Limits::default()
    }
}

pub fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

/// A supervisor that starts a failed adapter again soon, so that a test does not wait for
/// the pauses of a service.
pub fn quick_restarts() -> SupervisorOptions {
    SupervisorOptions {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(200),
        ..SupervisorOptions::default()
    }
}

/// A bridge on the fake engine with process adapter instances and, beside them, a mock
/// adapter with one light (`other`): what happens to a program must not show there.
pub struct Harness {
    pub fake: FakeEngine,
    pub supervisor: Supervisor,
    pub mock: MockControl,
    run: JoinHandle<Result<(), matter_rs_adapter_api::Error>>,
}

impl Harness {
    /// Starts the instances, each with its name, its configuration and its bounds.
    pub async fn start(instances: Vec<(&str, Config, Limits)>) -> Self {
        Self::start_with(
            quick_restarts(),
            Options::default().response_timeout,
            instances,
        )
        .await
    }

    pub async fn start_with(
        options: SupervisorOptions,
        response_timeout: Duration,
        instances: Vec<(&str, Config, Limits)>,
    ) -> Self {
        let fake = FakeEngine::new();
        let bridge = Bridge::start_with(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            Arc::new(MemoryStorage::new()),
            Options {
                response_timeout,
                timer: Some(Arc::new(TokioTimer)),
            },
        )
        .await
        .expect("the bridge starts");
        let supervisor = Supervisor::new(bridge, options);
        let mock = MockControl::new();
        supervisor
            .add(AdapterId::new("mock", OTHER), mock.factory())
            .expect("the mock adapter is added");
        for (name, config, limits) in instances {
            let id = AdapterId::new(ProcessAdapter::KIND, name);
            supervisor
                .add_with_own_devices(id.clone(), move || {
                    ProcessAdapter::build_with_limits(id.clone(), config.clone(), limits.clone())
                })
                .expect("the process adapter is added");
        }
        let run = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.run().await }
        });
        mock.wait_until_running().await;
        let other = DeviceSpec::single(
            DeviceKey::new(OTHER).unwrap(),
            "Other",
            DeviceKind::OnOffLight,
        );
        mock.add_device(other, InitialValues::new().value(Attribute::OnOff, false))
            .await
            .expect("the mock adapter adds its light");
        mock.report(Health::Healthy);
        Self {
            fake,
            supervisor,
            mock,
            run,
        }
    }

    /// The health of the process adapter instance `name`.
    pub fn health(&self, name: &str) -> Health {
        self.supervisor
            .health()
            .into_iter()
            .find(|(id, _)| id.kind == ProcessAdapter::KIND && id.instance == name)
            .map(|(_, health)| health)
            .expect("the instance is supervised")
    }

    /// Whether the device is on the node right now.
    pub fn has(&self, key: &str) -> bool {
        self.supervisor
            .bridge()
            .device(&DeviceKey::new(key).unwrap())
            .is_some()
    }

    /// The endpoint of part `part` of a device that is on the node.
    pub fn endpoint_of(&self, key: &str, part: u16) -> EndpointId {
        self.supervisor
            .bridge()
            .device(&DeviceKey::new(key).unwrap())
            .unwrap_or_else(|| panic!("device `{key}` is on the node"))
            .endpoints()
            .expect("the device has endpoints")
            .into_iter()
            .find(|plan| plan.part == Some(part))
            .unwrap_or_else(|| panic!("device `{key}` has part {part}"))
            .endpoint
    }

    /// The endpoint of a device with one part.
    pub fn endpoint(&self, key: &str) -> EndpointId {
        self.endpoint_of(key, 0)
    }

    /// The value the node serves for an attribute of a device with one part.
    pub fn value(&self, key: &str, attribute: Attribute) -> Option<Value> {
        let (cluster, id) = attribute.path();
        self.fake.read(self.endpoint(key), cluster, id)
    }

    /// Whether the node shows a device with one part as reachable; `None` while the device
    /// is not on the node.
    pub fn reachable(&self, key: &str) -> Option<bool> {
        if !self.has(key) {
            return None;
        }
        match self
            .fake
            .read(self.endpoint(key), BRIDGED_DEVICE, REACHABLE)
        {
            Some(Value::Bool(reachable)) => Some(reachable),
            other => panic!("`Reachable` of `{key}` is {other:?}"),
        }
    }

    /// Every change of the reachability of an endpoint that the node reported, in order.
    pub fn reachable_changes(&self, endpoint: EndpointId) -> Vec<bool> {
        self.fake
            .attribute_log()
            .into_iter()
            .filter(|change| {
                change.endpoint == endpoint
                    && change.cluster == BRIDGED_DEVICE
                    && change.attribute == REACHABLE
            })
            .map(|change| change.value == Value::Bool(true))
            .collect()
    }

    /// How often the node reported a change of `On/Off` of an endpoint.
    pub fn on_off_changes(&self, endpoint: EndpointId) -> usize {
        self.fake
            .attribute_log()
            .into_iter()
            .filter(|change| {
                change.endpoint == endpoint
                    && change.cluster == ON_OFF
                    && change.attribute == ON_OFF_VALUE
            })
            .count()
    }

    /// Switches a device with one part as a controller does and gives the status of the answer.
    pub async fn switch(&self, key: &str, on: bool) -> Status {
        let command = if on { ON } else { OFF };
        tokio::time::timeout(
            WAIT,
            self.fake
                .invoke(self.endpoint(key), ON_OFF, command, Value::Null),
        )
        .await
        .expect("the command is answered")
        .expect("the node runs")
        .status
    }

    /// Waits until the program of `name` has its device `key` on the node and is healthy.
    pub async fn until_served(&self, name: &str, key: &str) {
        until(&format!("`{key}` of `{name}` is served"), || {
            self.reachable(key) == Some(true) && self.health(name) == Health::Healthy
        })
        .await;
    }

    /// The light of the mock adapter is as it was added: nothing that happened to a program
    /// made it unreachable, and it still takes a command.
    pub async fn other_is_unharmed(&self) {
        let endpoint = self.endpoint(OTHER);
        assert_eq!(self.reachable_changes(endpoint), Vec::<bool>::new());
        assert_eq!(self.reachable(OTHER), Some(true));
        assert_eq!(self.switch(OTHER, true).await, Status::Success);
        let command = tokio::time::timeout(WAIT, self.mock.next_command())
            .await
            .expect("the mock adapter gets its command")
            .expect("the mock adapter runs");
        assert_eq!(command.key.as_str(), OTHER);
        let health = self
            .supervisor
            .health()
            .into_iter()
            .find(|(id, _)| id.kind == "mock")
            .map(|(_, health)| health);
        assert_eq!(health, Some(Health::Healthy), "the mock adapter is healthy");
        assert_eq!(
            self.mock.status().runs,
            1,
            "the mock adapter was never restarted"
        );
    }

    /// Stops the supervisor and waits for it.
    pub async fn stop(self) {
        self.supervisor.shutdown();
        tokio::time::timeout(WAIT, self.run)
            .await
            .expect("the supervisor stops")
            .expect("the supervisor task ends")
            .expect("the supervisor stops cleanly");
    }
}
