//! Pins what the release packages are: built with the controller, Bluetooth, lent radios and the
//! Thread radio support, the same in the container image, no shipped binary over the size limit, and a pre-release `.deb`
//! whose version sorts before the release.
//!
//! The scripts are run with bash, so the tests are for Linux, where the packages are built.

#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{read, workspace_root};

/// The limit for every shipped binary, in bytes.
const LIMIT: u64 = 30_000_000;

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-release-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

fn script(name: &str) -> Command {
    let mut command = Command::new("bash");
    command
        .arg(workspace_root().join("packaging/deb").join(name))
        .env_remove("GITHUB_ACTIONS");
    command
}

fn run(command: &mut Command) -> Output {
    command.output().expect("run the script")
}

fn describe(output: &Output) -> String {
    format!(
        "exit code {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Builds a package of `version` with a stand-in for `dpkg-deb` that keeps the control file
/// next to the package, and returns the package's file name and its `Version`.
fn built_version(version: &str) -> (String, String) {
    let directory = scratch(&format!("deb-{version}"));
    let tools = directory.join("tools");
    fs::create_dir(&tools).expect("create the tool directory");
    let stand_in = tools.join("dpkg-deb");
    // Called as `dpkg-deb --root-owner-group --build STAGE PACKAGE`.
    fs::write(&stand_in, "#!/bin/sh\ncp \"$3/DEBIAN/control\" \"$4\"\n")
        .expect("write the stand-in");
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755))
        .expect("make the stand-in executable");
    let binary = directory.join("matter-rs");
    fs::write(&binary, "binary").expect("write a binary");
    let out = directory.join("out");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = run(script("build-deb.sh")
        .arg(&binary)
        .args(["amd64", version])
        .arg(&out)
        .env("PATH", path));
    assert!(output.status.success(), "{}", describe(&output));
    let packages: Vec<PathBuf> = fs::read_dir(&out)
        .expect("the output directory")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    assert_eq!(packages.len(), 1, "{packages:?}");
    let control = read(&packages[0]);
    let built = control
        .lines()
        .find_map(|line| line.strip_prefix("Version: "))
        .expect("the control file has a version")
        .to_owned();
    let name = packages[0]
        .file_name()
        .expect("a file name")
        .to_string_lossy()
        .into_owned();
    let _ = fs::remove_dir_all(&directory);
    (name, built)
}

/// `~` sorts before the end of a version in Debian, so `1.0.0~rc1` is older than `1.0.0`.
#[test]
fn a_pre_release_version_sorts_before_the_release() {
    let (name, version) = built_version("1.0.0-rc1");
    assert_eq!(version, "1.0.0~rc1");
    assert_eq!(name, "matter-rs_1.0.0~rc1_amd64.deb");
}

#[test]
fn a_release_version_is_taken_as_it_is() {
    let (name, version) = built_version("1.0.0");
    assert_eq!(version, "1.0.0");
    assert_eq!(name, "matter-rs_1.0.0_amd64.deb");
}

/// A file of `length` bytes that takes no space on the disk.
fn file_of(directory: &Path, name: &str, length: u64) -> PathBuf {
    let path = directory.join(name);
    fs::File::create(&path)
        .and_then(|file| file.set_len(length))
        .expect("write the file");
    path
}

#[test]
fn a_binary_at_the_limit_passes_the_size_check() {
    let directory = scratch("size-ok");
    let binary = file_of(&directory, "matter-rs", LIMIT);
    let output = run(script("check-size.sh").arg(&binary));
    assert!(output.status.success(), "{}", describe(&output));
    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn a_binary_over_the_limit_fails_the_size_check_and_is_named() {
    let directory = scratch("size-over");
    let small = file_of(&directory, "small", 1);
    let binary = file_of(&directory, "matter-rs", LIMIT + 1);
    let output = run(script("check-size.sh").args([&small, &binary]));
    assert!(!output.status.success(), "{}", describe(&output));
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("matter-rs is 30000001 bytes, over the limit of 30000000 bytes"),
        "{}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn the_size_check_fails_for_a_file_that_is_not_there() {
    let output = run(script("check-size.sh").arg("/nonexistent/matter-rs"));
    assert!(!output.status.success(), "{}", describe(&output));
}

/// The value of `--features` of the one line that builds the service binary.
fn built_features(file: &str, variable: Option<&str>) -> Vec<String> {
    let text = read(&workspace_root().join(file));
    let builds: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("build --release") && line.contains("-p matter-rs "))
        .collect();
    assert_eq!(builds.len(), 1, "{file}: {builds:?}");
    let mut words = builds[0].split_whitespace();
    words
        .find(|word| *word == "--features")
        .unwrap_or_else(|| panic!("{file}: the build names no features"));
    let mut features = words.next().expect("--features has a value").to_owned();
    if let Some(variable) = variable {
        assert_eq!(features, format!("\"${variable}\""), "{file}");
        let prefix = format!("{variable}: ");
        features = text
            .lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("{file}: no {variable}"))
            .to_owned();
    }
    features.split(',').map(str::to_owned).collect()
}

#[test]
fn packages_and_image_are_built_with_the_controller_and_both_radios() {
    let expected = [
        "role-controller",
        "ble",
        "host-wifi",
        "ble-proxy",
        "thread-radio",
    ];
    assert_eq!(
        built_features(".github/workflows/release.yml", Some("FEATURES")),
        expected
    );
    assert_eq!(
        built_features("packaging/container/Dockerfile", None),
        expected
    );
}

/// The footprint profile that stands for the release packages is built with what they are built
/// with, and held to the limits of the service on every platform it lists.
#[test]
fn the_footprint_measures_the_feature_set_of_the_release_packages() {
    let footprint: toml::Table = toml::from_str(&read(&workspace_root().join("footprint.toml")))
        .expect("the footprint file is TOML");
    let profile = footprint["profile"]
        .as_array()
        .expect("profiles")
        .iter()
        .find(|profile| profile["name"].as_str() == Some("release-package"))
        .expect("a profile release-package");
    assert_eq!(profile["default_features"].as_bool(), Some(true));
    assert!(profile.get("planned").is_none(), "the profile is measured");
    let features: Vec<&str> = profile["features"]
        .as_array()
        .expect("features")
        .iter()
        .map(|feature| feature.as_str().expect("a feature is a string"))
        .collect();
    assert_eq!(
        features,
        built_features(".github/workflows/release.yml", Some("FEATURES"))
    );

    let targets = footprint["cross_targets"]
        .as_array()
        .expect("cross targets")
        .iter()
        .chain([&footprint["host_target"]]);
    for target in targets {
        let target = target.as_str().expect("a target is a string");
        let budget = &profile["budget"][target];
        let limit = i64::try_from(LIMIT).expect("the limit fits");
        assert_eq!(
            budget["max_binary_bytes"].as_integer(),
            Some(limit),
            "{target}"
        );
        if target == footprint["host_target"].as_str().expect("a host target") {
            assert_eq!(budget["max_rss_bytes"].as_integer(), Some(limit));
        }
    }
}

#[test]
fn the_release_workflow_and_the_image_check_the_size() {
    let workflow = read(&workspace_root().join(".github/workflows/release.yml"));
    // The service binary, and the binaries of the optional package.
    assert!(workflow.contains("packaging/deb/check-size.sh \"target/$TARGET/release/matter-rs\""));
    assert!(workflow.contains("packaging/deb/check-size.sh dist/*.deb"));
    let image = read(&workspace_root().join("packaging/container/Dockerfile"));
    assert!(image.contains("packaging/deb/check-size.sh target/release/matter-rs"));
}

/// The workflow and the Dockerfile start these by their path; a checkout has the mode that the
/// repository records.
#[test]
fn the_scripts_that_are_started_by_their_path_are_executable() {
    for name in [
        "build-deb.sh",
        "check-package.sh",
        "check-size.sh",
        "test-install.sh",
    ] {
        let path = workspace_root().join("packaging/deb").join(name);
        let mode = fs::metadata(&path)
            .expect("the script exists")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "{name} is not executable");
    }
}
