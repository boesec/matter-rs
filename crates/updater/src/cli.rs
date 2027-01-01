//! The commands of the helper, as the program `matter-rs-update` runs them.

use std::process::{Command, ExitCode, Stdio};

use matter_rs_update_image::{REVOKED_KEYS, Trust, TrustedKey};

use crate::real::{Layout, RealSystem};
use crate::{Helper, Ineligible, Outcome, Status, System, Timing, run, tools};

/// The unit that starts the helper when the service has put an offer down.
const PATH_UNIT: &str = "matter-rs-update.path";

/// The unit that runs the helper.
const SERVICE_UNIT: &str = "matter-rs-update.service";

/// What a program built from this crate is: which keys it trusts and how long it waits. A
/// release is [`Build::release`], and nothing read at run time changes any of it.
#[derive(Debug, Clone, Copy)]
pub struct Build<'a> {
    /// Whether the program is one for tests; it says so wherever it says anything.
    pub test: bool,
    /// The keys images must be signed with.
    pub keys: &'a [TrustedKey],
    /// How long the helper waits.
    pub timing: Timing,
}

impl Build<'static> {
    /// The helper of a release: it trusts the release keys and nothing else.
    #[must_use]
    pub fn release() -> Self {
        Self {
            test: false,
            keys: matter_rs_update_image::RELEASE_KEYS,
            timing: Timing::default(),
        }
    }
}

/// Runs the command the program was started with.
#[must_use]
pub fn main(build: &Build<'_>) -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [command] = arguments.as_slice() else {
        return usage();
    };
    let layout = Layout::system();
    let offers = layout.state.join(layout.offers);
    let helper = Helper {
        version: env!("CARGO_PKG_VERSION"),
        offers: offers.to_str().unwrap_or_default(),
        test_build: build.test,
        // Asked only by the commands that write the status file.
        enabled: matches!(command.as_str(), "run" | "forget-failed") && path_unit_enabled(),
        trust: Trust::new(build.keys, REVOKED_KEYS),
        timing: build.timing,
    };
    match command.as_str() {
        "--version" => {
            let mark = if build.test { " TEST BUILD" } else { "" };
            println!("matter-rs-update {}{mark}", helper.version);
            ExitCode::SUCCESS
        }
        "--self-test" => self_test(&helper),
        "status" => status(),
        "run" => as_root(|| update(&helper)),
        "enable" => as_root(|| enable(&helper)),
        "disable" => as_root(|| disable(&helper)),
        "forget-failed" => as_root(|| forget_failed(&helper)),
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: matter-rs-update run | enable | disable | status | forget-failed | --self-test \
         | --version"
    );
    ExitCode::from(2)
}

fn as_root(command: impl FnOnce() -> ExitCode) -> ExitCode {
    if rustix::process::geteuid().is_root() {
        command()
    } else {
        eprintln!("matter-rs-update: this needs root");
        ExitCode::FAILURE
    }
}

/// Ends with 0 when this helper trusts at least one key, and prints their ids. The helper
/// of the version before runs this after an installation: a release whose helper trusts no
/// key could never be updated again.
fn self_test(helper: &Helper<'_>) -> ExitCode {
    if helper.test_build {
        println!("TEST BUILD");
    }
    for key in helper.trust.keys() {
        println!("{}", key.id());
    }
    if helper.trust.is_empty() {
        eprintln!("matter-rs-update: this build has no release key");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn status() -> ExitCode {
    match std::fs::read_to_string(Layout::system().status()) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("no status yet: the helper has not run");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "matter-rs-update: the status file cannot be read: {}",
                error.kind()
            );
            ExitCode::FAILURE
        }
    }
}

/// The machine. A build for tests can be stopped at a step.
fn system(helper: &Helper<'_>) -> RealSystem {
    let system = RealSystem::new(Layout::system());
    #[cfg(feature = "insecure-test-build")]
    let system = if helper.test_build {
        system.with_test_pause()
    } else {
        system
    };
    #[cfg(not(feature = "insecure-test-build"))]
    let _ = helper;
    system
}

fn update(helper: &Helper<'_>) -> ExitCode {
    let mut system = system(helper);
    match run(&mut system, helper) {
        Outcome::Broken { .. } => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    }
}

/// The status of a helper that is doing nothing, with whether updates can be installed.
fn idle_status(system: &mut RealSystem, helper: &Helper<'_>) -> Status {
    let found = if helper.trust.is_empty() {
        Err(Ineligible::NoReleaseKey)
    } else {
        system.installation()
    };
    Status {
        helper: helper.version.to_owned(),
        test_build: helper.test_build,
        enabled: helper.enabled,
        keys: helper
            .trust
            .keys()
            .iter()
            .map(|key| key.id().to_string())
            .collect(),
        not_ready: found.as_ref().err().map(|why| why.name().to_owned()),
        installed: found.ok().map(|installation| installation.version),
        failed: tools::failed_versions(&system.read_failed()),
        offers: helper.offers.to_owned(),
        ..Status::default()
    }
}

fn systemctl(arguments: &[&str]) -> bool {
    Command::new("/usr/bin/systemctl")
        .args(arguments)
        .env_clear()
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether the unit that starts the helper for an offer is switched on.
fn path_unit_enabled() -> bool {
    systemctl(&["is-enabled", "--quiet", PATH_UNIT])
}

fn enable(helper: &Helper<'_>) -> ExitCode {
    let mut system = RealSystem::new(Layout::system());
    let mut status = idle_status(&mut system, helper);
    if let Some(why) = &status.not_ready {
        status.enabled = path_unit_enabled();
        system.write_status(&status.to_json());
        eprintln!("matter-rs-update: this installation takes no updates: {why}");
        return ExitCode::FAILURE;
    }
    let enabled = systemctl(&["enable", "--now", PATH_UNIT]);
    // What the unit is now, whatever the command said: the service goes by this.
    status.enabled = path_unit_enabled();
    system.write_status(&status.to_json());
    if !enabled {
        eprintln!("matter-rs-update: {PATH_UNIT} cannot be enabled");
        return ExitCode::FAILURE;
    }
    println!(
        "updates are switched on; the service offers them from its next start on, when its \
         configuration says so"
    );
    ExitCode::SUCCESS
}

/// Whether the unit of the helper waits to start it again after a failure.
fn starts_again_later() -> bool {
    Command::new("/usr/bin/systemctl")
        .args(["show", "--property=SubState", "--value", SERVICE_UNIT])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.stdout.trim_ascii() == b"auto-restart")
}

fn disable(helper: &Helper<'_>) -> ExitCode {
    let mut system = RealSystem::new(Layout::system());
    // The watch first and by itself: disabling reloads the units, and a watch that runs
    // would use the occasion to start the helper for the offer that lies there.
    systemctl(&["stop", PATH_UNIT]);
    // A helper that failed would be started once more, for an offer nobody wants any more.
    // An update it is in the middle of still goes to its end.
    if matches!(system.read_journal(), Ok(None)) && starts_again_later() {
        systemctl(&["stop", SERVICE_UNIT]);
    }
    let disabled = systemctl(&["disable", "--now", PATH_UNIT]);
    let mut status = idle_status(&mut system, helper);
    status.enabled = path_unit_enabled();
    system.write_status(&status.to_json());
    if disabled {
        println!("updates are switched off; the service stops offering them at its next start");
        ExitCode::SUCCESS
    } else {
        eprintln!("matter-rs-update: {PATH_UNIT} cannot be disabled");
        ExitCode::FAILURE
    }
}

fn forget_failed(helper: &Helper<'_>) -> ExitCode {
    let mut system = RealSystem::new(Layout::system());
    let known = tools::failed_versions(&system.read_failed());
    if let Err(error) = std::fs::remove_file(Layout::system().failed())
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "matter-rs-update: the list cannot be removed: {}",
            error.kind()
        );
        return ExitCode::FAILURE;
    }
    let status = idle_status(&mut system, helper);
    system.write_status(&status.to_json());
    if known.is_empty() {
        println!("no version had failed");
    } else {
        println!("allowed again: {}", known.join(", "));
    }
    ExitCode::SUCCESS
}
