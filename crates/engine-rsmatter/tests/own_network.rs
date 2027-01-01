//! The network the quality gate gives the test binaries: `scripts/own-network.sh`, which runs
//! a command in a network of its own, and `scripts/check.sh`, which uses it where it can.
//!
//! The first one needs unprivileged user namespaces. Where the system does not allow them
//! those tests say so and check nothing; the choice `check.sh` makes is tested everywhere,
//! with stand-ins for `cargo` and `unshare`.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Held by every test that writes or starts a program: a program that another thread starts
/// while a stand-in is being written holds that file open for a moment, and the system refuses
/// to run a file that is open for writing.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(name)
}

/// Runs a command through `own-network.sh`; `None` where the system does not allow it.
fn in_own_network(command: &[&str]) -> Option<Output> {
    let _alone = one_at_a_time();
    let runner = script("own-network.sh");
    let probe = Command::new(&runner)
        .arg("--probe")
        .output()
        .expect("bash runs the script");
    if !probe.status.success() {
        eprintln!("skipped: this system allows no network of one's own");
        return None;
    }
    Some(
        Command::new(&runner)
            .args(command)
            .env("MATTER_RS_TEST_INTERFACE", "an-interface-of-the-host")
            .output()
            .expect("bash runs the script"),
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_command_in_its_own_network_has_one_ready_interface() {
    let Some(output) = in_own_network(&["cat", "/proc/self/net/dev", "/proc/self/net/if_inet6"])
    else {
        return;
    };
    assert!(output.status.success(), "{}", text(&output.stderr));
    let output = text(&output.stdout);
    let interfaces: Vec<&str> = output
        .lines()
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
        .collect();
    assert_eq!(interfaces, ["lo", "test0"], "{output}");
    // The flags are the fifth field; 0x40 says that the address is still being checked.
    let addresses: Vec<Vec<&str>> = output
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| fields.len() == 6 && fields[5] == "test0")
        .collect();
    assert_eq!(addresses.len(), 2, "link-local and global: {output}");
    assert!(addresses.iter().any(|fields| fields[0].starts_with("fe80")));
    for fields in addresses {
        let flags = u32::from_str_radix(fields[4], 16).expect("flags in hex");
        assert_eq!(flags & 0x40, 0, "{fields:?}");
    }
}

#[test]
fn a_command_in_its_own_network_is_run_as_it_would_be_directly() {
    let show = r#"printf '%s|' "$@"; id -u; pwd; echo "${MATTER_RS_TEST_INTERFACE-unset}"
        grep CapEff /proc/self/status; exit 7"#;
    let Some(output) = in_own_network(&["bash", "-c", show, "bash", "two words", "", "*"]) else {
        return;
    };
    assert_eq!(output.status.code(), Some(7), "{}", text(&output.stderr));
    let _alone = one_at_a_time();
    let direct = Command::new("id").arg("-u").output().expect("id runs");
    let directory = std::env::current_dir().expect("a directory");
    assert_eq!(
        text(&output.stdout),
        format!(
            "two words||*|{}{}\nunset\nCapEff:\t0000000000000000\n",
            text(&direct.stdout),
            directory.display()
        )
    );
}

/// A directory with stand-ins for programs, removed at the end.
struct StandIns(PathBuf);

impl StandIns {
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("matter-rs-gate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        Self(directory)
    }

    fn add(&self, program: &str, script: &str) {
        let path = self.0.join(program);
        std::fs::write(&path, script).expect("the stand-in is written");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("the stand-in is executable");
    }
}

impl Drop for StandIns {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const RUNNER: &str = "CARGO_TARGET_X86_64_TEST_LINUX_GNU_RUNNER";

/// Runs `check.sh` with a `cargo` that does nothing but print the runner it was given.
fn gate(
    name: &str,
    arguments: &[&str],
    namespaces: bool,
    preset: Option<&str>,
) -> (Output, String) {
    let _alone = one_at_a_time();
    let programs = StandIns::new(name);
    programs.add(
        "cargo",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = -vV ]; then echo 'host: x86_64-test-linux-gnu'; exit; fi\n\
             echo \"step $1 runner=${{{RUNNER}-none}} mode=${{MATTER_RS_TEST_MODE-none}}\"\n"
        ),
    );
    // `check.sh` learns through this program whether namespaces work.
    programs.add(
        "unshare",
        if namespaces {
            "#!/bin/sh\nexit 0\n"
        } else {
            "#!/bin/sh\necho 'unshare: Operation not permitted' >&2\nexit 1\n"
        },
    );
    let path = format!(
        "{}:{}",
        programs.0.display(),
        std::env::var("PATH").expect("a PATH")
    );
    let mut command = Command::new(script("check.sh"));
    command
        .args(arguments)
        .env("PATH", path)
        .env_remove("MATTER_RS_TEST_MODE");
    match preset {
        Some(runner) => command.env(RUNNER, runner),
        None => command.env_remove(RUNNER),
    };
    let output = command.output().expect("bash runs the script");
    let stdout = text(&output.stdout);
    (output, stdout)
}

/// The runner each step was given: of the test steps, and of all others.
fn runners(stdout: &str) -> (Vec<&str>, Vec<&str>) {
    let of = |tests: bool| {
        stdout
            .lines()
            .filter_map(|line| line.strip_prefix("step "))
            .filter(|step| step.starts_with("test ") == tests)
            .filter_map(|step| step.split_once("runner=")?.1.split_once(' '))
            .map(|(runner, _)| runner)
            .collect()
    };
    (of(true), of(false))
}

#[test]
fn the_gate_runs_only_the_tests_in_a_network_of_their_own() {
    let (output, stdout) = gate("own", &[], true, None);
    assert!(output.status.success(), "{stdout}{}", text(&output.stderr));
    assert!(
        stdout.contains("The tests run on: a network of its own"),
        "{stdout}"
    );
    let (tests, others) = runners(&stdout);
    assert_eq!(tests.len(), 10, "{stdout}");
    for runner in tests {
        assert!(runner.ends_with("/scripts/own-network.sh"), "{runner}");
        assert!(Path::new(runner).is_absolute(), "{runner}");
    }
    assert!(others.len() > 10, "{stdout}");
    assert!(others.iter().all(|runner| *runner == "none"), "{stdout}");
    // The mode of the last test step still reaches it.
    assert!(
        stdout.contains("own-network.sh mode=controller"),
        "{stdout}"
    );
}

#[test]
fn the_gate_falls_back_to_the_network_of_the_host() {
    for (name, arguments, namespaces, reason) in [
        ("fallback", &[][..], false, "this system allows no network"),
        ("switch", &["--host-network"][..], true, "--host-network"),
    ] {
        let (output, stdout) = gate(name, arguments, namespaces, None);
        assert!(output.status.success(), "{stdout}{}", text(&output.stderr));
        let said = stdout
            .lines()
            .find(|line| line.starts_with("The tests run on: the network of the host"))
            .unwrap_or_else(|| panic!("the gate says what it does: {stdout}"));
        assert!(said.contains(reason), "{said}");
        let (tests, _) = runners(&stdout);
        assert_eq!(tests, ["none"; 10], "{stdout}");
    }
}

#[test]
fn the_gate_keeps_a_runner_the_caller_chose() {
    let (output, stdout) = gate("preset", &[], true, Some("/my/runner"));
    assert!(output.status.success(), "{stdout}{}", text(&output.stderr));
    assert_eq!(runners(&stdout).0, ["/my/runner"; 10], "{stdout}");
    assert!(stdout.contains(RUNNER), "{stdout}");
}

#[test]
fn the_gate_refuses_an_unknown_argument() {
    let (output, _) = gate("unknown", &["--host-networks"], true, None);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("usage:"));
}
