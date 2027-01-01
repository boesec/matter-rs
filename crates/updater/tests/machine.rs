//! The steps of an update against a machine made for the tests: it keeps its "disk" over a
//! power loss, loses power after any step a test names, and runs a service that behaves as
//! the test says.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::time::Duration;

use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{Architecture, Trust, TrustedKey, software_version_of};
use matter_rs_updater::{
    Alive, Helper, Ineligible, InstallOutcome, Installation, Journal, Outcome, PackageFields,
    PackageSink, PackageState, Phase, Refusal, Service, System, Timing, Which, run,
};

/// The private keys of the tests. Their digits are public: they sign nothing anyone trusts.
const TEST_KEY_1: &str = "00000000000000000000000000000000000000000000000000000000000000a1";
const TEST_KEY_2: &str = "00000000000000000000000000000000000000000000000000000000000000b2";

const FROM: &str = "1.2.3";
const TO: &str = "1.2.4";

fn key(digits: &str) -> SecretKey {
    SecretKey::from_hex(digits).expect("a test key")
}

fn trusted() -> [TrustedKey; 1] {
    [key(TEST_KEY_1).public()]
}

/// The bytes that stand for the package of `version`.
fn package(version: &str) -> Vec<u8> {
    format!("the package of matter-rs {version}\n").into_bytes()
}

/// An image of `version` for `arch`, signed with `signer`.
fn image_with(version: &str, arch: Architecture, floor: u32, signer: &str) -> Vec<u8> {
    let package = package(version);
    let manifest = describe(
        &package,
        version,
        software_version_of(version).expect("a release version"),
        arch,
        floor,
        "2027-01-05T10:00:00Z",
    );
    let mut payload = seal(&manifest, &[&key(signer)]).expect("an envelope");
    payload.extend_from_slice(&package);
    let header = b"an unsigned header";
    let total = 16 + header.len() + payload.len();
    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(&0x1BEE_F11E_u32.to_le_bytes());
    file.extend_from_slice(&(total as u64).to_le_bytes());
    file.extend_from_slice(&u32::try_from(header.len()).expect("short").to_le_bytes());
    file.extend_from_slice(header);
    file.extend_from_slice(&payload);
    file
}

fn image(version: &str) -> Vec<u8> {
    image_with(version, Architecture::Amd64, 1, TEST_KEY_1)
}

/// How a version of the service behaves once it is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    /// Starts, writes its sign of life, stays up.
    Good,
    /// Ends at once, every time.
    Exits,
    /// Ends after a second and is started again by its unit after five, for ever: active
    /// now and then, never alive.
    CrashLoop,
    /// Runs, but never writes its sign of life.
    Silent,
    /// Writes its sign of life, then starts again after half a minute.
    Restarts,
}

/// What the package manager has.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pkg {
    Installed(String),
    /// Files partly replaced; only installing again ends this.
    Unpacking,
    /// Unpacked; configuring ends this.
    Unconfigured(String),
}

#[derive(Debug, Clone)]
struct Running {
    version: String,
    pid: u32,
    since: Duration,
}

/// The loss of power, as the payload of an unwinding that prints nothing.
struct PowerLoss;

struct Machine {
    // -- what survives a power loss
    offer: Option<Vec<u8>>,
    staged: Option<Vec<u8>>,
    package: Option<Vec<u8>>,
    way_back: Option<String>,
    journal: Option<Vec<u8>>,
    failed: Vec<u8>,
    status: Option<String>,
    alive: Option<Vec<u8>>,
    pkg: Pkg,
    /// What the service stored. Nothing in the helper can reach it.
    service_state: &'static str,
    // -- what does not
    clock: Duration,
    running: Option<Running>,
    /// Since when a service that ended by itself waits to be started again by its unit.
    down_since: Option<Duration>,
    next_pid: u32,
    // -- how the test wants the machine to be
    behaviour: BTreeMap<String, Behaviour>,
    ineligible: Option<Ineligible>,
    offer_refusal: Option<Refusal>,
    /// The helper cannot remove an offer; the service takes it back at this time.
    offer_taken_back: Option<Duration>,
    fields_version: Option<String>,
    free: u64,
    way_back_fails: bool,
    preflight_fails: bool,
    update_fails: bool,
    way_back_install_fails: bool,
    new_helper_broken: bool,
    busy: u32,
    journal_unwritable: bool,
    // -- what happened
    steps: usize,
    power_fails_at: Option<usize>,
    installs: Vec<(Which, Option<Vec<u8>>)>,
    preflights: usize,
    phases: Vec<Phase>,
    log: Vec<String>,
    slept: Duration,
}

impl Machine {
    fn new() -> Self {
        let mut machine = Self {
            offer: None,
            staged: None,
            package: None,
            way_back: None,
            journal: None,
            failed: Vec::new(),
            status: None,
            alive: None,
            pkg: Pkg::Installed(FROM.to_owned()),
            service_state: "fabrics and counters",
            clock: Duration::ZERO,
            running: None,
            down_since: None,
            next_pid: 100,
            behaviour: BTreeMap::new(),
            ineligible: None,
            offer_refusal: None,
            offer_taken_back: None,
            fields_version: None,
            free: 10_000_000_000,
            way_back_fails: false,
            preflight_fails: false,
            update_fails: false,
            way_back_install_fails: false,
            new_helper_broken: false,
            busy: 0,
            journal_unwritable: false,
            steps: 0,
            power_fails_at: None,
            installs: Vec::new(),
            preflights: 0,
            phases: Vec::new(),
            log: Vec::new(),
            slept: Duration::ZERO,
        };
        machine.boot();
        machine
    }

    /// One step that changes something. The power may go right before it.
    fn step(&mut self) {
        self.steps += 1;
        if self.power_fails_at == Some(self.steps) {
            self.power_fails_at = None;
            resume_unwind(Box::new(PowerLoss));
        }
    }

    /// The machine comes up: nothing runs but what starts at boot.
    fn boot(&mut self) {
        self.clock = Duration::ZERO;
        self.running = None;
        self.down_since = None;
        self.busy = 0;
        if let Pkg::Installed(version) = self.pkg.clone() {
            self.start(&version);
        }
    }

    fn start(&mut self, version: &str) {
        self.down_since = None;
        let behaviour = self
            .behaviour
            .get(version)
            .copied()
            .unwrap_or(Behaviour::Good);
        self.running = (behaviour != Behaviour::Exits).then(|| {
            self.next_pid += 1;
            Running {
                version: version.to_owned(),
                pid: self.next_pid,
                since: self.clock,
            }
        });
    }

    /// What the maintainer script does: the service is started again if it runs.
    fn try_restart(&mut self, version: &str) {
        if self.running.is_some() {
            self.start(version);
        }
    }

    /// Lets the service do what it does as time passes.
    fn tick(&mut self) {
        let Some(running) = self.running.clone() else {
            // The unit starts a service again that ended by itself.
            if let Some(since) = self.down_since
                && self.clock.saturating_sub(since) >= Duration::from_secs(5)
                && let Pkg::Installed(version) = self.pkg.clone()
            {
                self.down_since = None;
                self.start(&version);
            }
            return;
        };
        let behaviour = self
            .behaviour
            .get(&running.version)
            .copied()
            .unwrap_or(Behaviour::Good);
        let age = self.clock.saturating_sub(running.since);
        if matches!(behaviour, Behaviour::Good | Behaviour::Restarts)
            && age >= Duration::from_secs(2)
            && let Some(status) = &self.status
        {
            let status: serde_json::Value = serde_json::from_str(status).expect("status is JSON");
            if status["target"] == running.version.as_str()
                && let Some(nonce) = status["nonce"].as_str()
            {
                self.alive = Some(
                    Alive {
                        nonce: nonce.to_owned(),
                        version: running.version.clone(),
                    }
                    .to_bytes(),
                );
            }
        }
        if behaviour == Behaviour::Restarts && age >= Duration::from_secs(30) {
            self.start(&running.version);
        }
        if behaviour == Behaviour::CrashLoop && age >= Duration::from_secs(1) {
            self.running = None;
            self.down_since = Some(self.clock);
        }
    }

    fn version_of(bytes: &[u8]) -> Option<String> {
        let text = std::str::from_utf8(bytes).ok()?;
        Some(
            text.strip_prefix("the package of matter-rs ")?
                .trim_end()
                .to_owned(),
        )
    }

    fn installed(&self) -> Option<&str> {
        match &self.pkg {
            Pkg::Installed(version) => Some(version),
            _ => None,
        }
    }

    fn status(&self) -> serde_json::Value {
        serde_json::from_str(self.status.as_deref().expect("a status file")).expect("JSON")
    }
}

/// The machine as the helper sees it.
#[derive(Clone)]
struct Fake(Rc<RefCell<Machine>>);

impl Fake {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Machine::new())))
    }

    fn with_offer(offer: Vec<u8>) -> Self {
        let fake = Self::new();
        fake.0.borrow_mut().offer = Some(offer);
        fake
    }

    fn set(&self, change: impl FnOnce(&mut Machine)) -> &Self {
        change(&mut self.0.borrow_mut());
        self
    }

    fn get<T>(&self, read: impl FnOnce(&Machine) -> T) -> T {
        read(&self.0.borrow())
    }

    /// One start of the helper. `None` when the power went.
    fn start_helper(&self) -> Option<Outcome> {
        let keys = trusted();
        let helper = Helper {
            version: "9.9.9",
            test_build: false,
            enabled: true,
            offers: "/var/lib/matter-rs/self-update",
            trust: Trust::new(&keys, &[]),
            timing: Timing::default(),
        };
        let mut system = self.clone();
        match catch_unwind(AssertUnwindSafe(|| run(&mut system, &helper))) {
            Ok(outcome) => Some(outcome),
            Err(payload) if payload.is::<PowerLoss>() => {
                self.0.borrow_mut().boot();
                None
            }
            Err(payload) => resume_unwind(payload),
        }
    }

    /// Starts the helper as its unit would: again while a journal or an offer exists.
    /// `None` when the power went and nothing was left to start the helper for.
    fn run_through(&self) -> Option<Outcome> {
        let mut last = None;
        for _ in 0..8 {
            if let Some(outcome) = self.start_helper() {
                last = Some(outcome);
            }
            if self.get(|machine| machine.journal.is_none() && machine.offer.is_none()) {
                return last;
            }
        }
        panic!(
            "the helper is started again and again: {:?}",
            self.get(|m| m.log.clone())
        );
    }

    /// As [`run_through`](Self::run_through), where the power stays on.
    fn run_to_the_end(&self) -> Outcome {
        self.run_through().expect("the helper ended")
    }
}

struct Sink {
    machine: Rc<RefCell<Machine>>,
    bytes: Vec<u8>,
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PackageSink for Sink {
    fn keep(self: Box<Self>) -> io::Result<()> {
        let mut machine = self.machine.borrow_mut();
        machine.step();
        machine.package = Some(self.bytes);
        Ok(())
    }
}

impl System for Fake {
    fn installation(&mut self) -> Result<Installation, Ineligible> {
        let machine = self.0.borrow();
        if let Some(why) = machine.ineligible {
            return Err(why);
        }
        match machine.installed() {
            Some(version) => Ok(Installation {
                version: version.to_owned(),
                arch: Architecture::Amd64,
            }),
            None => Err(Ineligible::NotFromPackage),
        }
    }

    fn package_state(&mut self) -> PackageState {
        match self.0.borrow().installed() {
            Some(version) => PackageState::Installed(version.to_owned()),
            None => PackageState::Unfinished,
        }
    }

    fn stage_offer(&mut self) -> Result<Option<u64>, Refusal> {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.offer.is_some()
            && let Some(refusal) = machine.offer_refusal.clone()
        {
            return Err(refusal);
        }
        let Some(offer) = machine.offer.clone() else {
            return Ok(None);
        };
        let length = offer.len() as u64;
        machine.staged = Some(offer);
        Ok(Some(length))
    }

    fn remove_offer(&mut self) -> bool {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.offer_taken_back.is_none() {
            machine.offer = None;
        }
        machine.offer.is_none()
    }

    fn offer_lies(&mut self) -> bool {
        let mut machine = self.0.borrow_mut();
        if machine
            .offer_taken_back
            .is_some_and(|at| machine.clock >= at)
        {
            machine.offer = None;
        }
        machine.offer.is_some()
    }

    fn staged(&mut self) -> io::Result<(Box<dyn Read>, u64)> {
        let staged = self
            .0
            .borrow()
            .staged
            .clone()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let length = staged.len() as u64;
        Ok((Box::new(Cursor::new(staged)), length))
    }

    fn package_sink(&mut self) -> io::Result<Box<dyn PackageSink>> {
        Ok(Box::new(Sink {
            machine: Rc::clone(&self.0),
            bytes: Vec::new(),
        }))
    }

    fn package_fields(&mut self) -> Result<PackageFields, String> {
        let machine = self.0.borrow();
        let package = machine.package.as_deref().ok_or("no package")?;
        let version = Machine::version_of(package).ok_or("not a package")?;
        Ok(PackageFields {
            package: "matter-rs".to_owned(),
            version: machine.fields_version.clone().unwrap_or(version),
            architecture: "amd64".to_owned(),
        })
    }

    fn is_newer(&mut self, candidate: &str, installed: &str) -> bool {
        software_version_of(candidate) > software_version_of(installed)
    }

    fn free_space(&mut self) -> io::Result<u64> {
        Ok(self.0.borrow().free)
    }

    fn build_way_back(&mut self) -> Result<(), String> {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.way_back_fails {
            return Err("a file of the package is a link".to_owned());
        }
        machine.way_back = machine.installed().map(str::to_owned);
        Ok(())
    }

    fn preflight(&mut self) -> Result<(), String> {
        let mut machine = self.0.borrow_mut();
        machine.preflights += 1;
        if machine.preflight_fails {
            Err("the new version refuses the configuration".to_owned())
        } else {
            Ok(())
        }
    }

    fn install(&mut self, which: Which) -> InstallOutcome {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.busy > 0 {
            machine.busy -= 1;
            return InstallOutcome::Busy;
        }
        let (version, fails) = match which {
            Which::Update => {
                let bytes = machine.package.clone();
                machine.installs.push((which, bytes.clone()));
                let Some(version) = bytes.as_deref().and_then(Machine::version_of) else {
                    return InstallOutcome::Failed("dpkg: no such package file".to_owned());
                };
                (version, machine.update_fails)
            }
            Which::WayBack => {
                machine.installs.push((which, None));
                let Some(version) = machine.way_back.clone() else {
                    return InstallOutcome::Failed("dpkg: no such package file".to_owned());
                };
                (version, machine.way_back_install_fails)
            }
        };
        machine.pkg = Pkg::Unpacking;
        machine.step();
        machine.pkg = Pkg::Unconfigured(version.clone());
        if fails {
            return InstallOutcome::Failed("dpkg: the maintainer script failed".to_owned());
        }
        machine.step();
        machine.pkg = Pkg::Installed(version.clone());
        machine.try_restart(&version);
        InstallOutcome::Done
    }

    fn configure(&mut self) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        let fails = machine.update_fails || machine.way_back_install_fails;
        if let Pkg::Unconfigured(version) = machine.pkg.clone()
            && !fails
        {
            machine.pkg = Pkg::Installed(version.clone());
            machine.try_restart(&version);
        }
    }

    fn new_helper_works(&mut self) -> bool {
        !self.0.borrow().new_helper_broken
    }

    fn service(&mut self) -> Service {
        let mut machine = self.0.borrow_mut();
        machine.tick();
        Service {
            active: machine.running.is_some(),
            main_pid: machine.running.as_ref().map_or(0, |running| running.pid),
        }
    }

    fn start_service(&mut self) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.running.is_none()
            && let Some(version) = machine.installed().map(str::to_owned)
        {
            machine.start(&version);
        }
    }

    fn alive(&mut self) -> Option<Alive> {
        let mut machine = self.0.borrow_mut();
        machine.tick();
        Alive::parse(machine.alive.as_deref()?)
    }

    fn clear_alive(&mut self) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        machine.alive = None;
    }

    fn read_journal(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.0.borrow().journal.clone())
    }

    fn write_journal(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut machine = self.0.borrow_mut();
        machine.step();
        if machine.journal_unwritable {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        machine.journal = Some(bytes.to_vec());
        Ok(())
    }

    fn remove_journal(&mut self) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        machine.journal = None;
    }

    fn read_failed(&mut self) -> Vec<u8> {
        self.0.borrow().failed.clone()
    }

    fn write_failed(&mut self, bytes: &[u8]) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        machine.failed = bytes.to_vec();
    }

    fn write_status(&mut self, json: &str) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        machine.status = Some(json.to_owned());
    }

    fn clear_work(&mut self) {
        let mut machine = self.0.borrow_mut();
        machine.step();
        machine.staged = None;
        machine.package = None;
        machine.way_back = None;
    }

    fn nonce(&mut self) -> io::Result<[u8; 16]> {
        let steps = self.0.borrow().steps;
        Ok([u8::try_from(steps % 251).expect("below 251"); 16])
    }

    fn now(&mut self) -> Duration {
        self.0.borrow().clock
    }

    fn wall(&mut self) -> u64 {
        1_798_761_600 + self.0.borrow().clock.as_secs()
    }

    fn sleep(&mut self, duration: Duration) {
        let mut machine = self.0.borrow_mut();
        machine.clock += duration;
        machine.slept += duration;
    }

    fn checkpoint(&mut self, phase: Phase) {
        self.0.borrow_mut().phases.push(phase);
    }

    fn log(&mut self, line: &str) {
        self.0.borrow_mut().log.push(line.to_owned());
    }
}

/// What must hold whenever the helper has ended and is not started again.
fn assert_settled(fake: &Fake, context: &str) {
    assert_settled_with(fake, context, true);
}

/// As [`assert_settled`]. After a power loss right after an offer was refused or given up,
/// the files of the helper may be left (`no_work_left` false): nobody reads them, and the
/// next start removes them.
fn assert_settled_with(fake: &Fake, context: &str, no_work_left: bool) {
    fake.get(|machine| {
        assert!(machine.journal.is_none(), "{context}: a journal is left");
        assert!(machine.offer.is_none(), "{context}: an offer is left");
        let version = machine
            .installed()
            .unwrap_or_else(|| panic!("{context}: the package is left half installed"));
        assert!(
            version == FROM || version == TO,
            "{context}: version {version} is installed"
        );
        let running = machine
            .running
            .as_ref()
            .unwrap_or_else(|| panic!("{context}: the service does not run ({version})"));
        assert_eq!(running.version, version, "{context}: another version runs");
        assert_eq!(
            machine.service_state, "fabrics and counters",
            "{context}: the state of the service"
        );
        let status = machine.status();
        assert!(status["phase"].is_null(), "{context}: {status}");
        assert_eq!(status["installed"], version, "{context}: {status}");
        if no_work_left {
            assert!(
                machine.staged.is_none() && machine.package.is_none() && machine.way_back.is_none(),
                "{context}: work files are left"
            );
        }
        // Nothing but the package of a signed image ever reached the package manager.
        for (which, bytes) in &machine.installs {
            if *which == Which::Update {
                assert_eq!(
                    bytes.as_deref(),
                    Some(package(TO).as_slice()),
                    "{context}: something else was installed"
                );
            }
        }
    });
}

fn refused(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Refused(refusal) => refusal.name,
        other => panic!("not refused: {other:?}"),
    }
}

// ---- the good case ---------------------------------------------------------------------

#[test]
fn a_signed_newer_image_is_installed_watched_and_committed() {
    let fake = Fake::with_offer(image(TO));
    let outcome = fake.start_helper().expect("no power loss");
    assert_eq!(
        outcome,
        Outcome::Installed {
            from: FROM.to_owned(),
            to: TO.to_owned()
        }
    );
    assert_settled(&fake, "good");
    fake.get(|machine| {
        assert_eq!(machine.installed(), Some(TO));
        assert_eq!(
            machine.phases,
            [
                Phase::Staged,
                Phase::Prepared,
                Phase::Installing,
                Phase::Watching,
                Phase::Committed
            ]
        );
        assert_eq!(machine.installs.len(), 1);
        assert_eq!(machine.preflights, 1);
        let status = machine.status();
        assert_eq!(status["last"]["result"], "installed");
        assert_eq!(status["last"]["from"], FROM);
        assert_eq!(status["last"]["to"], TO);
        assert_eq!(status["failed"], serde_json::json!([]));
        assert_eq!(status["ready"], true);
        // Two seconds until the sign of life, then the full minute.
        assert!(
            machine.slept >= Duration::from_secs(62),
            "{:?}",
            machine.slept
        );
    });
}

#[test]
fn the_status_names_the_nonce_before_the_new_version_is_started() {
    // The service of the test reads the nonce from the status file, as the real one does.
    // It can only answer if the file had it when the package manager started it.
    let fake = Fake::with_offer(image(TO));
    fake.start_helper().expect("no power loss");
    let alive = fake.get(|machine| Alive::parse(machine.alive.as_deref().expect("alive")));
    let alive = alive.expect("a sign of life");
    assert_eq!(alive.version, TO);
    assert_eq!(alive.nonce.len(), 32);
}

#[test]
fn without_offer_and_journal_nothing_happens_but_the_helper_lingers() {
    let fake = Fake::new();
    assert_eq!(fake.start_helper(), Some(Outcome::Nothing));
    fake.get(|machine| {
        assert!(machine.status.is_none());
        assert!(machine.installs.is_empty());
        assert_eq!(machine.slept, Duration::from_secs(3));
    });
}

/// A helper that can neither read nor remove an offer, as on a kernel without `openat2`,
/// says so once and stays until the service has taken the offer back: its unit would start
/// it again for as long as the offer lies there.
#[test]
fn an_offer_that_cannot_be_removed_is_waited_for_once() {
    let refusal = || Refusal::new("helper failed", "this kernel has no openat2");
    for (taken_back, waited) in [(40, 40), (100_000, 15 * 60)] {
        let fake = Fake::with_offer(image(TO));
        fake.set(|machine| {
            machine.offer_refusal = Some(refusal());
            machine.offer_taken_back = Some(Duration::from_secs(taken_back));
        });
        assert_eq!(fake.start_helper(), Some(Outcome::Refused(refusal())));
        fake.get(|machine| {
            assert_eq!(machine.status()["last"]["reason"], "helper failed");
            assert!(machine.installs.is_empty());
            assert_eq!(machine.slept, Duration::from_secs(waited));
        });
    }
}

// ---- never installed -------------------------------------------------------------------

/// Offers `offer`, expects the refusal `name` and that the package manager was never
/// asked.
fn assert_refused(fake: &Fake, name: &str) {
    let outcome = fake.run_to_the_end();
    assert_eq!(refused(&outcome), name);
    fake.get(|machine| {
        assert!(
            machine.installs.is_empty(),
            "{name}: the package manager was asked"
        );
        assert_eq!(machine.installed(), Some(FROM));
        assert!(machine.offer.is_none(), "{name}: the offer is left");
        assert!(machine.journal.is_none(), "{name}: a journal is left");
        assert!(
            machine.staged.is_none() && machine.package.is_none(),
            "{name}: work is left"
        );
        let status = machine.status();
        assert_eq!(status["last"]["result"], "refused");
        assert_eq!(status["last"]["reason"], name);
        assert!(status["phase"].is_null());
        // A refusal takes its time, so that the unit is not started in a tight loop.
        assert!(
            machine.slept >= Duration::from_secs(3),
            "{name}: {:?}",
            machine.slept
        );
    });
}

#[test]
fn an_image_that_is_not_ours_is_never_installed() {
    let unsigned = {
        let mut bytes = image(TO);
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        bytes
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("not an image", b"just bytes, no image at all".to_vec()),
        ("not an image", Vec::new()),
        ("digest mismatch", unsigned),
        (
            "unknown key",
            image_with(TO, Architecture::Amd64, 1, TEST_KEY_2),
        ),
        (
            "wrong architecture",
            image_with(TO, Architecture::Arm64, 1, TEST_KEY_1),
        ),
        ("not newer", image(FROM)),
        ("not newer", image("1.2.2")),
        (
            "no way back",
            image_with(
                TO,
                Architecture::Amd64,
                software_version_of(TO).expect("number"),
                TEST_KEY_1,
            ),
        ),
        ("size mismatch", {
            let mut bytes = image(TO);
            bytes.truncate(bytes.len() - 3);
            bytes
        }),
    ];
    for (name, offer) in cases {
        assert_refused(&Fake::with_offer(offer), name);
    }
}

#[test]
fn every_single_changed_bit_is_refused_or_changes_nothing_that_is_signed() {
    let genuine = image(TO);
    for index in 0..genuine.len() {
        for bit in [0, 3, 7] {
            let mut offer = genuine.clone();
            offer[index] ^= 1 << bit;
            let fake = Fake::with_offer(offer);
            let outcome = fake.run_to_the_end();
            match outcome {
                Outcome::Refused(_) => fake.get(|machine| {
                    assert!(machine.installs.is_empty(), "byte {index} bit {bit}");
                    assert_eq!(machine.installed(), Some(FROM));
                }),
                // The header of the image file is not signed and not read; a change in it
                // leaves manifest, signature and package as they were.
                Outcome::Installed { .. } => {
                    assert!((16..16 + 18).contains(&index), "byte {index} bit {bit}");
                    assert_settled(&fake, "a changed header");
                }
                other => panic!("byte {index} bit {bit}: {other:?}"),
            }
        }
    }
}

#[test]
fn a_helper_without_a_key_trusts_nothing() {
    let fake = Fake::with_offer(image(TO));
    let helper = Helper {
        version: "9.9.9",
        test_build: false,
        enabled: true,
        offers: "/var/lib/matter-rs/self-update",
        trust: Trust::release(),
        timing: Timing::default(),
    };
    // The list of release keys is empty until the first release is signed; when it no
    // longer is, the test keys are still not in it.
    let outcome = run(&mut fake.clone(), &helper);
    let expected = if Trust::release().is_empty() {
        "not eligible"
    } else {
        "unknown key"
    };
    assert_eq!(refused(&outcome), expected);
    fake.get(|machine| {
        assert!(machine.installs.is_empty());
        assert!(machine.offer.is_none());
        if expected == "not eligible" {
            assert_eq!(
                machine.status()["not_ready"],
                "this build has no release key"
            );
            assert_eq!(machine.status()["ready"], false);
        }
    });
}

#[test]
fn what_the_machine_refuses_before_anything_is_installed() {
    let offer = || Fake::with_offer(image(TO));

    let fake = offer();
    fake.set(|m| m.ineligible = Some(Ineligible::NoSystemd));
    assert_refused(&fake, "not eligible");
    assert_eq!(fake.get(|m| m.status()["not_ready"].clone()), "no systemd");

    let fake = offer();
    fake.set(|m| m.pkg = Pkg::Installed("0.0.0".to_owned()));
    let outcome = fake.run_to_the_end();
    assert_eq!(refused(&outcome), "not eligible");
    assert_eq!(
        fake.get(|m| m.status()["not_ready"].clone()),
        "development build"
    );

    let fake = offer();
    fake.set(|m| {
        m.offer_refusal = Some(Refusal::new("unsafe file", "a symbolic link"));
    });
    assert_refused(&fake, "unsafe file");

    let fake = offer();
    fake.set(|m| m.failed = format!("{TO}\n").into_bytes());
    assert_refused(&fake, "failed before");

    let fake = offer();
    fake.set(|m| m.running = None);
    assert_refused(&fake, "service not running");

    let fake = offer();
    fake.set(|m| m.fields_version = Some("9.9.9".to_owned()));
    assert_refused(&fake, "package mismatch");

    let fake = offer();
    fake.set(|m| m.free = 1_000_000);
    assert_refused(&fake, "no space");

    let fake = offer();
    fake.set(|m| m.way_back_fails = true);
    assert_refused(&fake, "cannot build the way back");

    let fake = offer();
    fake.set(|m| m.preflight_fails = true);
    assert_refused(&fake, "pre-flight failed");

    let fake = offer();
    fake.set(|m| m.journal_unwritable = true);
    assert_refused(&fake, "helper failed");
}

#[test]
fn a_busy_package_manager_is_waited_for_and_then_given_up_without_blame() {
    // Busy for a while: the update goes through.
    let fake = Fake::with_offer(image(TO));
    fake.set(|m| m.busy = 5);
    assert!(matches!(fake.run_to_the_end(), Outcome::Installed { .. }));
    assert_settled(&fake, "busy for a while");

    // Busy for more than ten minutes: given up, nothing changed, not marked as failed.
    let fake = Fake::with_offer(image(TO));
    fake.set(|m| m.busy = 1_000);
    let outcome = fake.run_to_the_end();
    assert_eq!(refused(&outcome), "package manager busy");
    fake.get(|machine| {
        assert_eq!(machine.installed(), Some(FROM));
        assert!(machine.failed.is_empty());
        assert!(machine.slept >= Duration::from_secs(600));
        assert!(machine.slept < Duration::from_secs(700));
    });
    assert_settled(&fake, "busy for too long");
}

// ---- the way back ----------------------------------------------------------------------

/// A machine with an offer whose new version behaves as `change` says.
fn failing(change: impl FnOnce(&mut Machine)) -> Fake {
    let fake = Fake::with_offer(image(TO));
    fake.set(change);
    fake
}

fn assert_rolled_back(fake: &Fake, reason: &str) {
    let outcome = fake.run_to_the_end();
    assert_eq!(
        outcome,
        Outcome::RolledBack {
            from: FROM.to_owned(),
            to: TO.to_owned(),
            reason: reason.to_owned()
        }
    );
    assert_settled(fake, reason);
    fake.get(|machine| {
        assert_eq!(machine.installed(), Some(FROM));
        assert_eq!(machine.failed, format!("{TO}\n").into_bytes());
        let status = machine.status();
        assert_eq!(status["last"]["result"], "rolled back");
        assert_eq!(status["last"]["reason"], reason);
        assert_eq!(status["last"]["from"], FROM);
        assert_eq!(status["last"]["to"], TO);
        assert_eq!(status["failed"], serde_json::json!([TO]));
    });
}

#[test]
fn a_version_that_ends_at_once_is_replaced_by_the_one_before() {
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::Exits);
    });
    assert_rolled_back(&fake, "did not start");
    assert!(fake.get(|m| m.slept) >= Duration::from_secs(120));
}

#[test]
fn a_version_that_ends_and_is_started_again_for_ever_did_not_start() {
    // Whether it happens to be active at the moment the helper gives up does not matter.
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::CrashLoop);
    });
    assert_rolled_back(&fake, "did not start");
}

#[test]
fn a_version_that_runs_but_gives_no_sign_of_life_is_replaced() {
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::Silent);
    });
    assert_rolled_back(&fake, "did not report alive");
}

#[test]
fn a_version_that_starts_again_while_watched_is_replaced() {
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::Restarts);
    });
    assert_rolled_back(&fake, "did not stay up");
}

#[test]
fn a_package_that_does_not_install_is_replaced() {
    let fake = failing(|m| m.update_fails = true);
    assert_rolled_back(&fake, "installation failed");
}

#[test]
fn a_new_helper_that_does_not_work_is_replaced() {
    let fake = failing(|m| m.new_helper_broken = true);
    assert_rolled_back(&fake, "helper self-test failed");
}

#[test]
fn a_failed_version_is_not_tried_again_until_it_is_forgotten() {
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::Exits);
    });
    assert_rolled_back(&fake, "did not start");
    let installs = fake.get(|m| m.installs.len());

    fake.set(|m| m.offer = Some(image(TO)));
    assert_eq!(refused(&fake.run_to_the_end()), "failed before");
    assert_eq!(fake.get(|m| m.installs.len()), installs);
    assert_eq!(
        fake.get(|m| m.status()["failed"].clone()),
        serde_json::json!([TO])
    );

    // What `matter-rs-update forget-failed` does; and the version is good now.
    fake.set(|m| {
        m.failed.clear();
        m.behaviour.clear();
        m.offer = Some(image(TO));
    });
    assert!(matches!(fake.run_to_the_end(), Outcome::Installed { .. }));
}

#[test]
fn when_the_way_back_does_not_install_either_the_state_is_named_broken() {
    let fake = failing(|m| {
        m.behaviour.insert(TO.to_owned(), Behaviour::Exits);
        m.way_back_install_fails = true;
    });
    let outcome = fake.run_to_the_end();
    assert!(matches!(outcome, Outcome::Broken { .. }), "{outcome:?}");
    fake.get(|machine| {
        assert!(
            machine.journal.is_none(),
            "the helper would be started for ever"
        );
        assert_eq!(machine.way_back.as_deref(), Some(FROM), "kept for a person");
        let status = machine.status();
        assert_eq!(status["last"]["result"], "broken");
        assert!(status["installed"].is_null());
        assert_eq!(status["failed"], serde_json::json!([TO]));
    });
}

// ---- the journal -----------------------------------------------------------------------

#[test]
fn a_journal_that_cannot_be_read_is_removed_and_reported() {
    let fake = Fake::new();
    fake.set(|m| m.journal = Some(b"phase=installing\nend\n".to_vec()));
    let outcome = fake.run_to_the_end();
    assert!(matches!(outcome, Outcome::Broken { .. }), "{outcome:?}");
    fake.get(|machine| {
        assert!(machine.journal.is_none());
        assert!(machine.installs.is_empty());
        assert_eq!(machine.status()["last"]["reason"], "journal unreadable");
    });
}

#[test]
fn an_interrupted_update_is_left_alone_when_someone_else_changed_the_package() {
    for phase in [Phase::Staged, Phase::Prepared, Phase::Watching] {
        let fake = Fake::new();
        fake.set(|m| {
            m.journal = Some(
                Journal {
                    phase,
                    nonce: "0".repeat(32),
                    from: FROM.to_owned(),
                    to: TO.to_owned(),
                    reason: None,
                }
                .to_bytes(),
            );
            m.pkg = Pkg::Installed("1.3.0".to_owned());
            m.boot();
        });
        let outcome = fake.run_to_the_end();
        assert!(
            matches!(outcome, Outcome::Abandoned { .. }),
            "{phase}: {outcome:?}"
        );
        fake.get(|machine| {
            assert!(machine.journal.is_none());
            assert!(machine.installs.is_empty(), "{phase}");
            assert_eq!(machine.installed(), Some("1.3.0"));
            assert_eq!(machine.status()["last"]["result"], "abandoned");
        });
    }
}

// ---- power loss ------------------------------------------------------------------------

/// A name, how the machine is set up, and the version the update must end in.
type Scenario = (&'static str, fn(&mut Machine), &'static str);

/// The machines whose update is run with a power loss before every step.
fn scenarios() -> Vec<Scenario> {
    vec![
        ("good", |_| {}, TO),
        ("busy for a while", |m| m.busy = 3, TO),
        (
            "ends at once",
            |m| {
                m.behaviour.insert(TO.to_owned(), Behaviour::Exits);
            },
            FROM,
        ),
        (
            "silent",
            |m| {
                m.behaviour.insert(TO.to_owned(), Behaviour::Silent);
            },
            FROM,
        ),
        (
            "starts again",
            |m| {
                m.behaviour.insert(TO.to_owned(), Behaviour::Restarts);
            },
            FROM,
        ),
        (
            "ends again and again",
            |m| {
                m.behaviour.insert(TO.to_owned(), Behaviour::CrashLoop);
            },
            FROM,
        ),
        ("helper broken", |m| m.new_helper_broken = true, FROM),
        (
            "refused before the installation",
            |m| m.preflight_fails = true,
            FROM,
        ),
    ]
}

/// How many steps the update of `setup` takes without a power loss.
fn steps_of(setup: fn(&mut Machine)) -> usize {
    let fake = Fake::with_offer(image(TO));
    fake.set(setup);
    fake.run_to_the_end();
    fake.get(|machine| machine.steps)
}

#[test]
fn a_power_loss_before_any_step_ends_in_the_old_or_the_new_version_working() {
    for (name, setup, ends_in) in scenarios() {
        let steps = steps_of(setup);
        assert!(steps >= 8, "{name}: only {steps} steps");
        for at in 1..=steps {
            let fake = Fake::with_offer(image(TO));
            fake.set(setup);
            fake.set(|m| m.power_fails_at = Some(at));
            fake.run_through();
            let context = format!("{name}, power loss before step {at} of {steps}");
            assert_settled_with(&fake, &context, false);
            fake.get(|machine| {
                assert_eq!(machine.installed(), Some(ends_in), "{context}");
                if name != "refused before the installation" {
                    let failed = !machine.failed.is_empty();
                    assert_eq!(
                        failed,
                        ends_in == FROM,
                        "{context}: the list of failed versions"
                    );
                }
            });
            // Whatever a power loss left of the helper's files, the next start removes it.
            fake.set(|m| m.offer = Some(b"no image".to_vec()));
            assert_eq!(refused(&fake.run_to_the_end()), "not an image");
            assert_settled(&fake, &context);
        }
    }
}

#[test]
fn two_power_losses_in_one_update_end_the_same_way() {
    for (name, setup, ends_in) in scenarios() {
        let steps = steps_of(setup);
        for first in 1..=steps {
            // The second loss falls on a step counted from the first one; every third is
            // enough to reach every phase after every first loss.
            for second in (1..=steps).step_by(3) {
                let fake = Fake::with_offer(image(TO));
                fake.set(setup);
                fake.set(|m| m.power_fails_at = Some(first));
                assert_eq!(fake.start_helper(), None);
                fake.set(|m| m.power_fails_at = Some(m.steps + second));
                fake.run_through();
                let context = format!("{name}, power losses before steps {first} and +{second}");
                assert_settled_with(&fake, &context, false);
                let installed = fake.get(|m| m.installed().map(str::to_owned));
                assert_eq!(installed.as_deref(), Some(ends_in), "{context}");
            }
        }
    }
}
