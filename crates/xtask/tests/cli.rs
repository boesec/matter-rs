//! Runs the built `xtask` binary: the exit code follows the budgets, the reports are written,
//! `--bless` writes the example's budgets with the margin, `--bless-references` the references,
//! both refuse to run in CI, and a measurement off Linux says that it measures on Linux.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FIXTURE_BUDGETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/footprint.toml");
const FIXTURE_REPORT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/report.json");

/// A fresh, empty scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("matter-rs-xtask-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

fn xtask(args: &[&str], config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .arg("footprint")
        .args(args)
        .arg("--config")
        .arg(config);
    command.env_remove("CI");
    command
}

fn run(mut command: Command) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().expect("the xtask runs");
    (
        status.code(),
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

#[test]
fn exceeded_budget_exits_with_1() {
    let (code, stdout, stderr) = run(xtask(
        &["--from-report", FIXTURE_REPORT],
        Path::new(FIXTURE_BUDGETS),
    ));
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("**Failed**: 11 within budget, 1 exceeded"),
        "{stdout}"
    );
    assert!(
        stdout.contains("| full-bridge | x86_64-unknown-linux-gnu | stripped binary |"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "| onoff_node-scale | x86_64-unknown-linux-gnu | heap peak (250 devices, 350 endpoints) |"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "| full-bridge-scale | x86_64-unknown-linux-gnu | RSS (250 devices, 350 endpoints, no broker) |"
        ),
        "{stdout}"
    );
    assert!(stderr.contains("a budget is exceeded"), "{stderr}");
}

#[test]
fn budgets_that_hold_exit_with_0_and_write_both_reports() {
    let dir = scratch("within");
    let config = dir.join("footprint.toml");
    let text = fs::read_to_string(FIXTURE_BUDGETS).expect("the fixture");
    // The full bridge's x86_64 binary budget is the first 5_000_000 in the fixture.
    fs::write(
        &config,
        text.replacen(
            "max_binary_bytes = 5_000_000",
            "max_binary_bytes = 5_200_000",
            1,
        ),
    )
    .expect("write");
    let markdown = dir.join("report.md");
    let json = dir.join("report.json");
    let (code, stdout, stderr) = run(xtask(
        &[
            "--from-report",
            FIXTURE_REPORT,
            "--markdown",
            markdown.to_str().expect("utf-8 path"),
            "--json",
            json.to_str().expect("utf-8 path"),
        ],
        &config,
    ));
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.starts_with("## Footprint\n\nPassed: 12 within budget"),
        "{stdout}"
    );
    assert!(stdout.contains("Measured in 412 s"), "{stdout}");
    assert_eq!(
        fs::read_to_string(&markdown).expect("markdown report"),
        stdout
    );
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&json).expect("json report")).expect("JSON");
    assert_eq!(report["measurements"].as_array().map(Vec::len), Some(18));
    assert_eq!(report["rows"].as_array().map(Vec::len), Some(19));
    assert_eq!(report["rows"][18]["verdict"], "not_measured");
    // The rows of the scale case, in the JSON report too.
    let scale_rows: Vec<(&str, &str, &str)> = report["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .filter(|row| {
            row["subject"]
                .as_str()
                .is_some_and(|s| s.ends_with("-scale"))
        })
        .map(|row| {
            (
                row["subject"].as_str().unwrap_or_default(),
                row["metric"].as_str().unwrap_or_default(),
                row["verdict"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        scale_rows,
        [
            ("onoff_node-scale", "rss", "within"),
            ("onoff_node-scale", "rss_high_water", "measure_only"),
            ("onoff_node-scale", "heap_peak", "within"),
            ("full-bridge-scale", "rss", "within"),
            ("full-bridge-scale", "rss_high_water", "measure_only"),
        ]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bless_writes_the_example_budgets_with_the_margin() {
    let dir = scratch("bless");
    let config = dir.join("footprint.toml");
    fs::copy(FIXTURE_BUDGETS, &config).expect("copy");
    let (code, stdout, stderr) = run(xtask(
        &["--from-report", FIXTURE_REPORT, "--bless"],
        &config,
    ));
    // The service's limit that the report exceeds is not written, so the run still fails.
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    let written = fs::read_to_string(&config).expect("the budget file");
    assert!(
        written.contains("max_binary_bytes = 5_000_000"),
        "{written}"
    );
    assert!(!written.contains("3_450_880"), "{written}");
    assert!(
        written.contains("[scale.profile_budget]\nmax_rss_bytes = 14_000_000\n"),
        "{written}"
    );
    // The example's binary had no budget and gets one; 2_500_000 + 15 % -> 2_875_392.
    assert!(
        written.contains("max_binary_bytes = 2_875_392"),
        "{written}"
    );
    // The example of the scale case: 6_000_000 + 15 % -> 6_900_736.
    assert!(
        written.contains("[scale.example_budget]\nmax_rss_bytes = 6_900_736\n"),
        "{written}"
    );
    assert!(!written.contains("reference_binary_bytes ="), "{written}");

    // With another margin.
    fs::copy(FIXTURE_BUDGETS, &config).expect("copy");
    let (code, _, stderr) = run(xtask(
        &["--from-report", FIXTURE_REPORT, "--bless", "--margin", "0"],
        &config,
    ));
    assert_eq!(code, Some(1), "{stderr}");
    let written = fs::read_to_string(&config).expect("the budget file");
    assert!(
        written.contains("max_binary_bytes = 2_500_608"),
        "{written}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bless_references_writes_the_values_a_later_run_compares_with() {
    let dir = scratch("references");
    let config = dir.join("footprint.toml");
    fs::copy(FIXTURE_BUDGETS, &config).expect("copy");
    let (_, stdout, _) = run(xtask(&["--from-report", FIXTURE_REPORT], &config));
    assert!(stdout.contains("| no reference |"), "{stdout}");
    let (code, stdout, stderr) = run(xtask(
        &["--from-report", FIXTURE_REPORT, "--bless-references"],
        &config,
    ));
    // A limit that is exceeded stays exceeded.
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    let written = fs::read_to_string(&config).expect("the budget file");
    assert!(
        written.contains("reference_binary_bytes = 3_000_000"),
        "{written}"
    );
    assert!(
        written.contains("max_binary_bytes = 4_000_000"),
        "{written}"
    );
    let (_, stdout, _) = run(xtask(&["--from-report", FIXTURE_REPORT], &config));
    assert!(
        stdout.contains("0 jumps of more than 10 %, 0 without a reference"),
        "{stdout}"
    );
    assert!(stdout.contains("+0.0 %"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bless_refuses_to_run_in_ci() {
    let dir = scratch("bless-ci");
    let config = dir.join("footprint.toml");
    fs::copy(FIXTURE_BUDGETS, &config).expect("copy");
    for option in ["--bless", "--bless-references"] {
        let mut command = xtask(&["--from-report", FIXTURE_REPORT, option], &config);
        command.env("CI", "true");
        let (code, stdout, stderr) = run(command);
        assert_eq!(code, Some(1), "{stdout}\n{stderr}");
        assert!(
            stderr.contains(&format!("{option} refuses to run in CI")),
            "{stderr}"
        );
        assert_eq!(
            fs::read_to_string(&config).expect("the budget file"),
            fs::read_to_string(FIXTURE_BUDGETS).expect("the fixture"),
            "the budget file is unchanged"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn margin_needs_bless() {
    let (code, _, stderr) = run(xtask(
        &["--from-report", FIXTURE_REPORT, "--margin", "5"],
        Path::new(FIXTURE_BUDGETS),
    ));
    assert_eq!(code, Some(2), "{stderr}");
}

#[cfg(not(target_os = "linux"))]
#[test]
fn measuring_off_linux_says_it_measures_on_linux() {
    let (code, stdout, stderr) = run(xtask(&[], Path::new(FIXTURE_BUDGETS)));
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains("measures on Linux only"), "{stderr}");
    assert!(stderr.contains("--from-report"), "{stderr}");
}

/// A second checkout, as far as the xtask looks: the marker of this project, a workspace and a
/// budget file of its own, in which the full bridge's `x86_64` binary limit holds.
fn second_checkout(name: &str) -> PathBuf {
    let dir = scratch(name);
    let xtask = dir.join("crates/xtask");
    fs::create_dir_all(xtask.join("src")).expect("directories");
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/xtask\"]\n",
    )
    .expect("the workspace manifest");
    fs::write(
        xtask.join("Cargo.toml"),
        "[package]\nname = \"matter-rs-xtask\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .expect("the manifest");
    fs::write(xtask.join("src/main.rs"), "fn main() {}\n").expect("a source file");
    let budgets = fs::read_to_string(FIXTURE_BUDGETS).expect("the fixture");
    fs::write(
        dir.join("footprint.toml"),
        budgets.replacen(
            "max_binary_bytes = 5_000_000",
            "max_binary_bytes = 5_200_000",
            1,
        ),
    )
    .expect("the budget file");
    dir
}

/// This xtask, compiled in this checkout, run in `directory` without naming a budget file.
fn xtask_in(directory: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command.args(args).current_dir(directory);
    command.env_remove("CI").env_remove("CARGO_TARGET_DIR");
    command
}

#[test]
fn the_budgets_are_those_of_the_checkout_it_runs_in() {
    let other = second_checkout("other-budgets");
    let (code, stdout, stderr) = run(xtask_in(
        &other.join("crates/xtask/src"),
        &["footprint", "--from-report", FIXTURE_REPORT],
    ));
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("Passed: 12 within budget"), "{stdout}");
    let _ = fs::remove_dir_all(&other);
}

#[test]
fn a_measurement_from_a_subdirectory_measures_that_checkout() {
    let other = second_checkout("other-measured");
    // The other checkout has no service to build, so the run ends at its first build: what it
    // said before and what cargo said are about that tree.
    let (code, stdout, stderr) = run(xtask_in(&other.join("crates"), &["footprint"]));
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    if cfg!(target_os = "linux") {
        // The path as the process sees it: the temporary directory may be a link.
        let root = other.canonicalize().expect("the checkout");
        assert!(
            stderr.contains(&format!(
                "footprint: measuring `{}`, commit unknown",
                root.display()
            )),
            "{stderr}"
        );
        assert!(stderr.contains("building"), "{stderr}");
    } else {
        assert!(stderr.contains("measures on Linux only"), "{stderr}");
    }
    let _ = fs::remove_dir_all(&other);
}

#[test]
fn outside_a_checkout_every_task_refuses() {
    let dir = scratch("outside");
    for args in [
        &["footprint"][..],
        &["footprint", "--from-report", FIXTURE_REPORT],
        &["ui", "--check"],
    ] {
        let (code, stdout, stderr) = run(xtask_in(&dir, args));
        assert_eq!(code, Some(1), "{args:?}: {stdout}\n{stderr}");
        assert!(
            stderr.contains("is not inside a checkout of this project"),
            "{args:?}: {stderr}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_report_names_the_tree_it_was_made_of() {
    let dir = scratch("source");
    let stored = dir.join("stored.json");
    let mut report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(FIXTURE_REPORT).expect("the fixture"))
            .expect("JSON");
    report["source"] = serde_json::json!({
        "path": "/somewhere/matter-rs",
        "commit": "0123456789abcdef",
        "uncommitted_changes": true,
    });
    fs::write(&stored, report.to_string()).expect("write");
    let json = dir.join("report.json");
    let (_, stdout, stderr) = run(xtask(
        &[
            "--from-report",
            stored.to_str().expect("utf-8 path"),
            "--json",
            json.to_str().expect("utf-8 path"),
        ],
        Path::new(FIXTURE_BUDGETS),
    ));
    assert!(
        stdout.contains(
            "Measured tree: `/somewhere/matter-rs`, commit `0123456789abcdef` with uncommitted \
             changes."
        ),
        "{stdout}\n{stderr}"
    );
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&json).expect("json report")).expect("JSON");
    assert_eq!(written["source"], report["source"]);

    // A report that names no tree is not given one.
    let (_, stdout, _) = run(xtask(
        &["--from-report", FIXTURE_REPORT],
        Path::new(FIXTURE_BUDGETS),
    ));
    assert!(
        stdout.contains("Measured tree: not named in the report."),
        "{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}
