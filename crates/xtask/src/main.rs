//! matter-rs-xtask: development tasks of the workspace (layer "tooling").
//!
//! Run as `cargo xtask <task>` through the alias in `.cargo/config.toml`. A task works on the
//! checkout the current directory is in (a subdirectory is fine) and refuses outside of one;
//! where the program was compiled does not matter. It builds and runs the workspace's
//! binaries as processes, so that it measures exactly what a user builds; the only workspace
//! crates it is linked with are the update image and, for the header of a Matter OTA image,
//! the engine facade.
//!
//! # `cargo xtask footprint`
//!
//! Builds every build profile listed in `footprint.toml` with the Cargo profile
//! `release-small` and measures it on Linux:
//!
//! - the size of the stripped service binary, on the host and, with `--cross`, on the cross
//!   targets (built with `cargo zigbuild`);
//! - the resident set size of `matter-rs run` with the starter configuration and no devices;
//! - the engine example with bridged devices: its resident set size once the last device is
//!   served, and the heap peak its counting allocator reports;
//! - the scale case, a bridge with many devices of a mix of kinds: the engine example with
//!   them (resident set size and heap peak, subject `<example>-scale`) and `matter-rs run` of
//!   one profile with them configured for an MQTT adapter whose broker is absent (resident set
//!   size, subject `<profile>-scale`). The configuration is generated for the run.
//!
//! The numbers are compared with the budgets in `footprint.toml` and printed as a Markdown table
//! (also written to `--markdown <path>`, with the raw numbers in `--json <path>`). Both name the
//! tree that was measured: its path, its commit ("unknown" without git or a repository) and
//! whether it had uncommitted changes. `--from-report
//! <report.json>` compares the numbers of an earlier run instead of measuring, on any host.
//! A value more than 10 % above its reference in `footprint.toml` is a jump: marked in the
//! table and printed as a warning (in GitHub Actions an annotation), without failing the run.
//!
//! `--bless-references` writes the measured values as the references. `--bless` writes the
//! measured values plus a margin (`--margin`, 15 % by default) as the budgets of the engine
//! example; the limits of the service are never written. Both refuse to run when the `CI`
//! environment variable is set.
//!
//! Exit codes: 0 when every measurement is within its budget, 1 when a
//! budget is exceeded or the measurement failed, 2 on wrong usage.
//!
//! # `cargo xtask ui`
//!
//! Rebuilds the generated files of the web UI's bundle in `crates/ui/assets/` from the sources
//! of the browser application: it needs the `wasm32-unknown-unknown` target and the
//! `wasm-bindgen` command in the version of the `wasm-bindgen` crate in `Cargo.lock`. With
//! `--check` it compares what the sources build with the committed files and changes nothing.
//!
//! Exit codes: 0 when the bundle was written (or, with `--check`, is current), 1 when the
//! build failed or the committed bundle differs, 2 on wrong usage.
//!
//! # `cargo xtask update-image`
//!
//! `build` wraps a package into a signed update image: a Matter OTA image file whose payload
//! is a manifest, its signature and the package (crate `matter-rs-update-image`). The private
//! key comes from the environment variable `MATTER_RS_UPDATE_SIGNING_KEY`, never from an
//! argument; without it nothing is written. `verify` checks an image against the release keys
//! in the source, or, for a dry run, against a public key file named with `--test-key`.
//!
//! # `cargo xtask update-key`
//!
//! `new <directory>` makes a key pair for signing update images. The directory must be
//! outside of every git repository; the private key is written into a file only its owner
//! can read and is never shown, and no file is overwritten.
//!
//! Exit codes of both: 0 on success, 1 when the task failed or an image is refused, 2 on
//! wrong usage.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod checkout;
mod config;
mod console;
mod measure;
mod report;
mod scale;
mod ui;
mod update;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Args, Parser, Subcommand};

use crate::checkout::{Source, current_root};
use crate::config::Footprint;
use crate::measure::{CARGO_PROFILE, Workspace, measure_all};
use crate::report::{
    Measurement, Metric, Report, any_exceeded, compare, jump_warnings, render_markdown,
};

/// Development tasks of the matter-rs workspace.
#[derive(Debug, Parser)]
#[command(name = "cargo xtask", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Build the profiles of footprint.toml, measure them on Linux and compare the numbers with
    /// the budgets; exit code 1 when a budget is exceeded.
    Footprint(FootprintArgs),
    /// Rebuild the generated files of the web UI's bundle (crates/ui/assets) from the sources
    /// of the browser application; needs the wasm32 target and the wasm-bindgen command.
    Ui(UiArgs),
    /// Build a signed update image from a package, or check one.
    UpdateImage {
        #[command(subcommand)]
        task: update::ImageTask,
    },
    /// Make a key pair for signing update images.
    UpdateKey {
        #[command(subcommand)]
        task: update::KeyTask,
    },
}

#[derive(Debug, Args)]
struct UiArgs {
    /// Compare what the sources build with the committed bundle instead of writing it; exit
    /// code 1 when they differ.
    #[arg(long)]
    check: bool,
}

#[derive(Debug, Args)]
struct FootprintArgs {
    /// Also build the profiles for the cross targets (needs cargo-zigbuild and zig).
    #[arg(long)]
    cross: bool,
    /// Write the measured values plus the margin as the budgets of the engine example into the
    /// budget file; the limits of the service are not touched. Refused in CI.
    #[arg(long)]
    bless: bool,
    /// Write the measured values as the references jumps are measured against. Refused in CI.
    #[arg(long)]
    bless_references: bool,
    /// The margin `--bless` adds, in percent.
    #[arg(long, default_value_t = 15, requires = "bless", value_name = "PERCENT")]
    margin: u32,
    /// The budget file [default: footprint.toml in the workspace root].
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Also write the Markdown report to this file (for a CI step summary).
    #[arg(long, value_name = "PATH")]
    markdown: Option<PathBuf>,
    /// Also write the measurements and their comparison as JSON to this file.
    #[arg(long, value_name = "PATH")]
    json: Option<PathBuf>,
    /// Compare the measurements of an earlier JSON report instead of measuring.
    #[arg(long, value_name = "REPORT")]
    from_report: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.task {
        Task::Footprint(args) => match footprint(&args) {
            Ok(Outcome::Passed) => ExitCode::SUCCESS,
            Ok(Outcome::Exceeded) => {
                eprintln!("footprint: a budget is exceeded");
                ExitCode::FAILURE
            }
            Err(message) => {
                eprintln!("footprint: {message}");
                ExitCode::FAILURE
            }
        },
        Task::Ui(args) => match current_root().and_then(|root| ui::run(&root, args.check)) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(message) => {
                eprintln!("ui: {message}");
                ExitCode::FAILURE
            }
        },
        Task::UpdateImage { task } => match update::image(&task) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("update-image: {message}");
                ExitCode::FAILURE
            }
        },
        Task::UpdateKey { task } => match update::key(&task) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("update-key: {message}");
                ExitCode::FAILURE
            }
        },
    }
}

/// The result of a run that completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Passed,
    Exceeded,
}

/// Writing the budget file is a person's decision: `option` refuses to run when `CI` is set to
/// anything.
fn refuse_in_ci(option: &str, ci: Option<&OsStr>) -> Result<(), String> {
    match ci {
        Some(value) if !value.is_empty() => Err(format!(
            "{option} refuses to run in CI (the CI environment variable is set): budgets and \
             references are set by a person from a measurement, never by the pipeline that \
             checks them"
        )),
        _ => Ok(()),
    }
}

/// The checkout the tests were compiled in, which is the one they test.
#[cfg(test)]
pub(crate) fn test_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().unwrap_or(root)
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// What the memory rows of a subject describe, for the table.
fn notes(footprint: &Footprint) -> Vec<(String, String)> {
    let mut notes: Vec<(String, String)> = footprint
        .active_profiles()
        .map(|profile| (profile.name.clone(), String::from("idle")))
        .collect();
    notes.push((
        footprint.example.name.clone(),
        format!("{} devices", footprint.example.devices),
    ));
    if let Some(scale) = &footprint.scale {
        let endpoints = scale::plan(scale, footprint.example.first_endpoint)
            .map(|devices| scale::endpoint_count(&devices))
            .unwrap_or_default();
        let note = format!("{} devices, {endpoints} endpoints", scale.devices);
        notes.push((scale.example_subject(&footprint.example), note.clone()));
        notes.push((scale.profile_subject(), format!("{note}, no broker")));
    }
    notes
}

/// Every measurement a run produces: binary sizes of the profiles on the host and (with
/// `cross`) the cross targets, idle memory of the profiles, binary, memory and heap peak of
/// the example, and the memory of the scale case on the host (the heap peak of its example).
fn plan(footprint: &Footprint, cross: bool) -> Vec<(String, String, Metric)> {
    let host = &footprint.host_target;
    let example = &footprint.example.name;
    let mut plan = Vec::new();
    for profile in footprint.active_profiles() {
        for metric in [Metric::BinarySize, Metric::Rss, Metric::RssHighWater] {
            plan.push((profile.name.clone(), host.clone(), metric));
        }
        if cross {
            for target in &footprint.cross_targets {
                plan.push((profile.name.clone(), target.clone(), Metric::BinarySize));
            }
        }
    }
    for metric in [
        Metric::BinarySize,
        Metric::Rss,
        Metric::RssHighWater,
        Metric::HeapPeak,
    ] {
        plan.push((example.clone(), host.clone(), metric));
    }
    if let Some(helper) = &footprint.helper {
        plan.push((helper.name.clone(), host.clone(), Metric::BinarySize));
        if cross {
            for target in &footprint.cross_targets {
                plan.push((helper.name.clone(), target.clone(), Metric::BinarySize));
            }
        }
    }
    for (subject, _, heap_peak) in footprint.scale_subjects() {
        plan.push((subject.clone(), host.clone(), Metric::Rss));
        plan.push((subject.clone(), host.clone(), Metric::RssHighWater));
        if heap_peak {
            plan.push((subject, host.clone(), Metric::HeapPeak));
        }
    }
    plan.sort();
    plan
}

/// Fails when a run did not produce exactly the planned measurements.
fn check_plan(footprint: &Footprint, report: &Report, cross: bool) -> Result<(), String> {
    let mut measured: Vec<(String, String, Metric)> = report
        .measurements
        .iter()
        .map(|m| (m.subject.clone(), m.target.clone(), m.metric))
        .collect();
    measured.sort();
    let expected = plan(footprint, cross);
    if measured == expected {
        Ok(())
    } else {
        Err(format!(
            "the run measured {measured:?}, the plan is {expected:?}"
        ))
    }
}

/// Measures the tree at `root` with `measure` and reports it as that tree. The tree is
/// described before the build starts, so that the report names what was there to be built.
fn measured_report(
    root: &Path,
    footprint: &Footprint,
    cross: bool,
    measure: impl FnOnce(&Source) -> Result<Vec<Measurement>, String>,
) -> Result<Report, String> {
    let started = Instant::now();
    let source = Source::of(root);
    let measurements = measure(&source)?;
    let report = Report {
        source: Some(source),
        measurements,
        duration_seconds: started.elapsed().as_secs(),
        rows: Vec::new(),
    };
    check_plan(footprint, &report, cross)?;
    Ok(report)
}

fn footprint(args: &FootprintArgs) -> Result<Outcome, String> {
    for (option, chosen) in [
        ("--bless", args.bless),
        ("--bless-references", args.bless_references),
    ] {
        if chosen {
            refuse_in_ci(option, std::env::var_os("CI").as_deref())?;
        }
    }
    // The tree of the current directory, needed to measure it and for its budget file.
    let config_path = match &args.config {
        Some(path) => path.clone(),
        None => current_root()?.join("footprint.toml"),
    };
    let mut footprint = Footprint::parse(&read(&config_path)?)
        .map_err(|error| format!("{}: {error}", config_path.display()))?;

    let report = match &args.from_report {
        Some(path) => serde_json::from_str::<Report>(&read(path)?)
            .map_err(|error| format!("{}: {error}", path.display()))?,
        None => {
            let root = current_root()?;
            measured_report(&root, &footprint, args.cross, |source| {
                let workspace = Workspace::locate(&root)?;
                eprintln!(
                    "footprint: measuring {} with the Cargo profile {CARGO_PROFILE} in {}",
                    source.describe(),
                    workspace.target_dir.display()
                );
                measure_all(&workspace, &footprint, args.cross)
            })?
        }
    };

    let rows = compare(&footprint, &report.measurements);
    let mut markdown = render_markdown(&rows, &notes(&footprint));
    if report.duration_seconds > 0 {
        markdown.push_str(&format!(
            "\nMeasured in {} s with the Cargo profile `{CARGO_PROFILE}`.\n",
            report.duration_seconds
        ));
    }
    match &report.source {
        Some(source) => markdown.push_str(&format!("\nMeasured tree: {}.\n", source.describe())),
        None => markdown.push_str("\nMeasured tree: not named in the report.\n"),
    }
    print!("{markdown}");
    if let Some(path) = &args.markdown {
        write(path, &markdown)?;
    }
    if let Some(path) = &args.json {
        let full = Report {
            rows: rows.clone(),
            ..report.clone()
        };
        let text = serde_json::to_string_pretty(&full).map_err(|error| error.to_string())?;
        write(path, &text)?;
    }

    let annotations = std::env::var_os("GITHUB_ACTIONS").is_some_and(|value| value == "true");
    for warning in jump_warnings(&rows, annotations) {
        println!("{warning}");
    }

    if args.bless || args.bless_references {
        if args.bless {
            footprint.bless(&rows, args.margin);
        }
        if args.bless_references {
            footprint.bless_references(&rows);
        }
        write(&config_path, &footprint.render())?;
        eprintln!("footprint: wrote {}", config_path.display());
    }
    // A blessed file is compared again: a limit that stays exceeded still fails the run.
    Ok(
        if any_exceeded(&compare(&footprint, &report.measurements)) {
            Outcome::Exceeded
        } else {
            Outcome::Passed
        },
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;

    use clap::CommandFactory as _;

    use super::{Cli, FootprintArgs, Outcome, footprint, measured_report, plan, refuse_in_ci};
    use crate::config::{COMMITTED, Footprint};
    use crate::report::{Measurement, Metric};
    use crate::test_root;

    #[test]
    fn a_measured_report_names_the_tree_that_was_measured() {
        let footprint = Footprint::parse(COMMITTED).expect("footprint.toml is valid");
        let root = test_root();
        let report = measured_report(&root, &footprint, false, |source| {
            assert_eq!(source.path, root.display().to_string());
            Ok(plan(&footprint, false)
                .into_iter()
                .map(|(subject, target, metric)| Measurement {
                    subject,
                    target,
                    metric,
                    value: 1,
                })
                .collect())
        })
        .expect("measured");
        let source = report.source.clone().expect("the tree is named");
        assert_eq!(source.path, root.display().to_string());
        let json = serde_json::to_string(&report).expect("JSON");
        let read: crate::report::Report = serde_json::from_str(&json).expect("read back");
        assert_eq!(read.source, Some(source));
    }

    #[test]
    fn command_line_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bless_refuses_to_run_in_ci() {
        for option in ["--bless", "--bless-references"] {
            let error = refuse_in_ci(option, Some(OsStr::new("true"))).expect_err("CI is set");
            assert!(
                error.starts_with(&format!("{option} refuses to run in CI")),
                "{error}"
            );
            assert!(refuse_in_ci(option, Some(OsStr::new("1"))).is_err());
            assert_eq!(refuse_in_ci(option, None), Ok(()));
            assert_eq!(refuse_in_ci(option, Some(OsStr::new(""))), Ok(()));
        }
    }

    /// A whole run over a stored report: a jump leaves it successful, a value above its limit
    /// fails it.
    #[test]
    fn a_jump_passes_and_an_exceeded_limit_fails() {
        let directory =
            std::env::temp_dir().join(format!("matter-rs-xtask-jump-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("a temporary directory");
        let run = |value: u64| {
            let config = directory.join("footprint.toml");
            let text = include_str!("../fixtures/footprint.toml").replacen(
                "max_binary_bytes = 4_000_000",
                "max_binary_bytes = 4_000_000\nreference_binary_bytes = 1_000_000",
                1,
            );
            fs::write(&config, text).expect("the budget file");
            let report = directory.join("report.json");
            fs::write(
                &report,
                format!(
                    r#"{{"measurements":[{{"subject":"minimal-bridge",
                        "target":"x86_64-unknown-linux-gnu","metric":"binary_size",
                        "value":{value}}}]}}"#
                ),
            )
            .expect("the report");
            let markdown = directory.join("report.md");
            let outcome = footprint(&FootprintArgs {
                cross: false,
                bless: false,
                bless_references: false,
                margin: 15,
                config: Some(config),
                markdown: Some(markdown.clone()),
                json: None,
                from_report: Some(report),
            });
            (outcome, fs::read_to_string(markdown).expect("the table"))
        };

        let (outcome, table) = run(2_000_000);
        assert_eq!(outcome, Ok(Outcome::Passed));
        assert!(table.contains("**jump** +100.0 %"), "{table}");
        let (outcome, table) = run(4_000_001);
        assert_eq!(outcome, Ok(Outcome::Exceeded));
        assert!(table.contains("**exceeded**"), "{table}");
        fs::remove_dir_all(&directory).expect("removes the temporary directory");
    }

    /// The committed budget file lists the profiles that were decided, with the feature sets
    /// that exist on the binary, every cross target of the toolchain, and a plan that measures
    /// every profile on every target.
    #[test]
    fn profile_matrix_is_complete() {
        let footprint = Footprint::parse(COMMITTED).expect("footprint.toml is valid");
        let profiles: Vec<(&str, bool, bool, Vec<&str>)> = footprint
            .profiles
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.planned,
                    p.default_features,
                    p.features.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            profiles,
            vec![
                ("minimal-bridge", false, false, vec!["role-bridge"]),
                ("minimal-controller", false, false, vec!["role-controller"]),
                ("full-bridge", false, true, vec![]),
                ("controller", false, true, vec!["role-controller"]),
                (
                    "release-package",
                    false,
                    true,
                    vec![
                        "role-controller",
                        "ble",
                        "host-wifi",
                        "ble-proxy",
                        "thread-radio",
                        "self-update",
                    ]
                ),
            ]
        );

        // The features exist on the service binary.
        let manifest: toml::Table =
            std::fs::read_to_string(test_root().join("crates/matter-rs/Cargo.toml"))
                .expect("the binary's manifest")
                .parse()
                .expect("valid TOML");
        let features = manifest["features"].as_table().expect("[features]");
        for profile in footprint.active_profiles() {
            for feature in &profile.features {
                assert!(
                    features.contains_key(feature),
                    "{}: no feature {feature}",
                    profile.name
                );
            }
        }

        // The cross targets are installed with the pinned toolchain.
        let toolchain: toml::Table =
            std::fs::read_to_string(test_root().join("rust-toolchain.toml"))
                .expect("rust-toolchain.toml")
                .parse()
                .expect("valid TOML");
        let targets: Vec<&str> = toolchain["toolchain"]["targets"]
            .as_array()
            .expect("targets")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(footprint.host_target, "x86_64-unknown-linux-gnu");
        assert_eq!(
            footprint.cross_targets,
            [
                "aarch64-unknown-linux-musl",
                "armv7-unknown-linux-musleabihf"
            ]
        );
        for target in &footprint.cross_targets {
            assert!(
                targets.contains(&target.as_str()),
                "{target} is not in rust-toolchain.toml"
            );
        }

        // Every active profile is measured on every target; the example on the host.
        let plan = plan(&footprint, true);
        for profile in [
            "minimal-bridge",
            "minimal-controller",
            "full-bridge",
            "controller",
            "release-package",
        ] {
            for target in std::iter::once(&footprint.host_target).chain(&footprint.cross_targets) {
                assert!(
                    plan.contains(&(profile.to_owned(), target.clone(), Metric::BinarySize)),
                    "{profile} on {target}"
                );
            }
            assert!(plan.contains(&(
                profile.to_owned(),
                footprint.host_target.clone(),
                Metric::Rss
            )));
        }
        for metric in [Metric::Rss, Metric::HeapPeak] {
            assert!(plan.contains(&(
                String::from("onoff_node"),
                footprint.host_target.clone(),
                metric
            )));
        }
        // The update helper: its binary on every target, and nothing else of it.
        let helper: Vec<(&str, Metric)> = plan
            .iter()
            .filter(|(subject, ..)| subject == "matter-rs-update")
            .map(|(_, target, metric)| (target.as_str(), *metric))
            .collect();
        let mut expected: Vec<(&str, Metric)> = std::iter::once(&footprint.host_target)
            .chain(&footprint.cross_targets)
            .map(|target| (target.as_str(), Metric::BinarySize))
            .collect();
        expected.sort();
        assert_eq!(helper, expected);
        let helper = footprint.helper.as_ref().expect("the update helper");
        for target in std::iter::once(&footprint.host_target).chain(&footprint.cross_targets) {
            assert_eq!(
                helper.budget[target].max_binary_bytes,
                Some(2_000_000),
                "{target}"
            );
        }
        // The controller is measured as what it is: in controller mode.
        let modes: Vec<Option<&str>> = footprint
            .profiles
            .iter()
            .map(|profile| profile.mode.as_deref())
            .collect();
        assert_eq!(
            modes,
            [
                None,
                Some("controller"),
                None,
                Some("controller"),
                Some("controller")
            ]
        );

        // The scale case: memory of the example and of the full bridge, on the host only.
        let host = &footprint.host_target;
        let scale: Vec<(&str, &str, Metric)> = plan
            .iter()
            .filter(|(subject, ..)| subject.ends_with("-scale"))
            .map(|(subject, target, metric)| (subject.as_str(), target.as_str(), *metric))
            .collect();
        assert_eq!(
            scale,
            [
                ("full-bridge-scale", host.as_str(), Metric::Rss),
                ("full-bridge-scale", host.as_str(), Metric::RssHighWater),
                ("onoff_node-scale", host.as_str(), Metric::Rss),
                ("onoff_node-scale", host.as_str(), Metric::RssHighWater),
                ("onoff_node-scale", host.as_str(), Metric::HeapPeak),
            ]
        );
        // The update helper: its size on every target.
        assert_eq!(plan.len(), 5 * 3 + 5 * 2 + 4 + 5 + 3);
        assert_eq!(super::plan(&footprint, false).len(), 5 * 3 + 4 + 5 + 1);
    }
}
