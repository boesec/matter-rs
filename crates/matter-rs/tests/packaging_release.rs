//! Pins what the release packages are: built with the controller, Bluetooth, lent radios, the
//! Thread radio support and the updates of the service itself, the same in the container image, no shipped binary over the size limit, and a pre-release `.deb`
//! whose version sorts before the release. And for which processors: amd64, arm64 and armhf,
//! the last one from `ARMv7` on.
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

/// What `build-deb.sh` made, as far as the stand-in for `dpkg-deb` kept it.
struct Built {
    name: String,
    control: String,
    preinst: Option<String>,
}

/// Builds a package with a stand-in for `dpkg-deb` that keeps the control file in place of the
/// package, and the `preinst` beside it where there is one.
fn built_package(arch: &str, version: &str) -> Built {
    let directory = scratch(&format!("deb-{arch}-{version}"));
    let tools = directory.join("tools");
    fs::create_dir(&tools).expect("create the tool directory");
    let stand_in = tools.join("dpkg-deb");
    // Called as `dpkg-deb --root-owner-group --build STAGE PACKAGE`.
    fs::write(
        &stand_in,
        "#!/bin/sh\ncp \"$3/DEBIAN/control\" \"$4\"\n\
         [ ! -e \"$3/DEBIAN/preinst\" ] || cp \"$3/DEBIAN/preinst\" \"${4%/*}/../preinst\"\n",
    )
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
    let helper = directory.join("matter-rs-update");
    fs::write(&helper, "helper").expect("write a helper");
    let output = run(script("build-deb.sh")
        .arg(&binary)
        .args([arch, version])
        .arg(&out)
        .arg(&helper)
        .env("PATH", path));
    assert!(output.status.success(), "{}", describe(&output));
    let packages: Vec<PathBuf> = fs::read_dir(&out)
        .expect("the output directory")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    assert_eq!(packages.len(), 1, "{packages:?}");
    let control = read(&packages[0]);
    let preinst = directory.join("preinst");
    let preinst = preinst.exists().then(|| read(&preinst));
    let name = packages[0]
        .file_name()
        .expect("a file name")
        .to_string_lossy()
        .into_owned();
    let _ = fs::remove_dir_all(&directory);
    Built {
        name,
        control,
        preinst,
    }
}

/// The value of one field of a control file.
fn field<'a>(control: &'a str, name: &str) -> &'a str {
    control
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}: ")))
        .unwrap_or_else(|| panic!("the control file has no {name}"))
}

/// The file name and the `Version` of the amd64 package of `version`.
fn built_version(version: &str) -> (String, String) {
    let built = built_package("amd64", version);
    let version = field(&built.control, "Version").to_owned();
    (built.name, version)
}

#[test]
fn only_the_armhf_package_has_the_script_that_refuses_older_processors() {
    let script = read(&workspace_root().join("packaging/deb/preinst-armhf"));
    for arch in ["amd64", "arm64", "armhf"] {
        let built = built_package(arch, "1.2.0");
        assert_eq!(field(&built.control, "Architecture"), arch);
        assert_eq!(built.name, format!("matter-rs_1.2.0_{arch}.deb"));
        let expected = (arch == "armhf").then_some(script.as_str());
        assert_eq!(built.preinst.as_deref(), expected, "{arch}");
    }
}

/// Runs the `preinst` of the armhf package as dpkg does, on a machine whose kernel names the
/// processor `machine`.
fn preinst_on(machine: &str, action: &str) -> Output {
    let directory = scratch(&format!("preinst-{machine}-{action}"));
    let uname = directory.join("uname");
    fs::write(&uname, format!("#!/bin/sh\necho {machine}\n")).expect("write the stand-in");
    fs::set_permissions(&uname, fs::Permissions::from_mode(0o755))
        .expect("make the stand-in executable");
    let path = format!(
        "{}:{}",
        directory.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = run(Command::new("sh")
        .arg(workspace_root().join("packaging/deb/preinst-armhf"))
        .arg(action)
        .env("PATH", path));
    let _ = fs::remove_dir_all(&directory);
    output
}

#[test]
fn an_armv6_board_is_refused_with_the_reason() {
    for machine in ["armv6l", "armv5tel"] {
        for action in ["install", "upgrade"] {
            let output = preinst_on(machine, action);
            assert!(!output.status.success(), "{}", describe(&output));
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(
                message.contains(&format!("this processor is {machine}"))
                    && message.contains("ARMv7 or newer")
                    && message.contains("Raspberry Pi 1, Zero, Zero W"),
                "{}",
                describe(&output)
            );
        }
    }
}

#[test]
fn a_processor_of_armv7_or_newer_is_not_refused() {
    // A 32-bit system on a 64-bit kernel is told armv8l, or aarch64.
    for machine in ["armv7l", "armv8l", "aarch64"] {
        let output = preinst_on(machine, "install");
        assert!(output.status.success(), "{}", describe(&output));
    }
    // And what undoes an upgrade that failed never stands in the way.
    let output = preinst_on("armv6l", "abort-upgrade");
    assert!(output.status.success(), "{}", describe(&output));
}

/// A static ELF file that is only its headers, which is what `file` and the check read.
fn elf(directory: &Path, name: &str, wide: bool, machine: u16, flags: u32) -> PathBuf {
    let (header, entry): (u16, u16) = if wide { (64, 56) } else { (52, 32) };
    let mut bytes = vec![0x7f, b'E', b'L', b'F', if wide { 2 } else { 1 }, 1, 1];
    bytes.resize(16, 0);
    // An executable for `machine`.
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&machine.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    let word = |value: u16| {
        let mut word = u64::from(value).to_le_bytes().to_vec();
        word.truncate(if wide { 8 } else { 4 });
        word
    };
    // Entry point, program headers right behind this one, no section headers.
    bytes.extend(word(0));
    bytes.extend(word(header));
    bytes.extend(word(0));
    bytes.extend_from_slice(&flags.to_le_bytes());
    for value in [header, entry, 1, 0, 0, 0] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    assert_eq!(bytes.len(), usize::from(header));
    // One segment to load, and none that names a loader: static.
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.resize(usize::from(header + entry), 0);
    let path = directory.join(name);
    fs::write(&path, bytes).expect("write the file");
    path
}

#[test]
fn a_program_of_a_package_is_of_its_architecture_and_armhf_is_hard_float() {
    let directory = scratch("elf");
    let amd64 = elf(&directory, "amd64", true, 62, 0);
    let arm64 = elf(&directory, "arm64", true, 183, 0);
    // EABI version 5 with the hard-float and with the soft-float calling convention.
    let armhf = elf(&directory, "armhf", false, 40, 0x0500_0400);
    let armel = elf(&directory, "armel", false, 40, 0x0500_0200);
    for (file, arch, refused_as) in [
        (&amd64, "amd64", None),
        (&arm64, "arm64", None),
        (&armhf, "armhf", None),
        (&armel, "armhf", Some("does not use the hard-float ABI")),
        (&armhf, "arm64", Some("is not an ELF 64-bit file")),
        (&armhf, "amd64", Some("is not an ELF 64-bit file")),
        (&arm64, "armhf", Some("is not an ELF 32-bit file")),
        (&arm64, "amd64", Some("is not built for amd64")),
        (&amd64, "arm64", Some("is not built for arm64")),
    ] {
        let output = run(script("check-elf.sh").arg(file).args([arch, "the program"]));
        let case = format!("{} as {arch}: {}", file.display(), describe(&output));
        match refused_as {
            None => assert!(output.status.success(), "{case}"),
            Some(why) => {
                assert!(!output.status.success(), "{case}");
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains(&format!("the program {why}")),
                    "{case}"
                );
            }
        }
    }
    let _ = fs::remove_dir_all(&directory);
}

/// The release builds, checks and publishes three architectures; the border router agent stays
/// at two.
#[test]
fn a_release_has_a_package_a_tarball_and_an_image_for_three_architectures() {
    let workflow = read(&workspace_root().join(".github/workflows/release.yml"));
    let build = job(&workflow, "build");
    let values = |name: &str| -> Vec<&str> {
        let prefix = format!("{name}: ");
        build
            .lines()
            .map(|line| line.trim().trim_start_matches("- "))
            .filter_map(|line| line.strip_prefix(&prefix))
            .filter(|value| !value.starts_with("${{"))
            .collect()
    };
    let targets = values("target");
    assert_eq!(
        targets,
        [
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "armv7-unknown-linux-musleabihf"
        ]
    );
    assert_eq!(values("deb_arch"), ["amd64", "arm64", "armhf"]);
    // The size checks are steps of every entry of the matrix.
    for step in [
        "name: Check the size of the binary\n        run:",
        "name: Check the size of the update helper\n        run:",
    ] {
        assert!(build.contains(step), "no step `{step}`");
    }

    // The job of the images takes the packages of all of them: the name of each artifact
    // matches its pattern, and none of the agent's does.
    assert!(build.contains("name: packages-${{ matrix.target }}\n"));
    assert!(job(&workflow, "images").contains("pattern: packages-*-linux-musl*\n"));
    for target in targets {
        assert!(target.contains("-linux-musl"), "{target}");
    }

    let checksums = job(&workflow, "checksums");
    for expected in [
        "test \"$(ls *.tar.gz | wc -l)\" = 3\n",
        "test \"$(ls matter-rs_*.deb | wc -l)\" = 3\n",
        "test \"$(ls matter-rs-otbr_*.deb | wc -l)\" = 2\n",
        "test \"${#images[@]}\" = 0 || test \"${#images[@]}\" = 3\n",
    ] {
        assert!(checksums.contains(expected), "no `{expected}`");
    }
    assert!(job(&workflow, "otbr-build").contains("deb_arch: [amd64, arm64]\n"));
}

/// The armhf package is installed and its service started, under emulation, in an image that
/// is pinned.
#[test]
fn the_armhf_package_is_started_under_emulation() {
    let workflow = read(&workspace_root().join(".github/workflows/release.yml"));
    let build = job(&workflow, "build");
    let steps: Vec<&str> = build.split("\n      - ").collect();
    let step = |what: &str| {
        steps
            .iter()
            .find(|step| step.contains(what))
            .unwrap_or_else(|| panic!("no step with {what}"))
    };
    for what in ["qemu-user-binfmt", "packaging/deb/test-smoke.sh"] {
        assert!(
            step(what).contains("if: matrix.deb_arch == 'armhf'\n"),
            "{what}"
        );
    }
    let smoke = step("packaging/deb/test-smoke.sh");
    assert!(
        smoke.contains("\"$deb\" linux/arm/v7 \"$ARMHF_IMAGE\""),
        "{smoke}"
    );
    assert!(
        smoke.contains("ARMHF_IMAGE: docker.io/library/debian:trixie@sha256:"),
        "{smoke}"
    );

    let test = read(&workspace_root().join("packaging/deb/test-smoke.sh"));
    for expected in [
        "apt-get install -y -qq --no-install-recommends /pkg/matter-rs.deb",
        "matter-rs --version",
        "matter-rs-update --version",
        "matter-rs features",
        "matter-rs validate",
        "matter-rs run --config",
        "matter-rs nodes --config \"$controller\" status",
    ] {
        assert!(test.contains(expected), "no `{expected}` in the test");
    }
}

#[test]
fn the_public_documents_name_the_architectures_and_the_boards_that_are_left_out() {
    let root = workspace_root();
    for name in ["README.md", "doc/builds.md", "doc/self-update.md"] {
        let text = read(&root.join(name));
        for expected in ["amd64", "arm64", "armhf", "ARMv6"] {
            assert!(text.contains(expected), "{name} does not name {expected}");
        }
    }
}

/// `~` sorts before the end of a version in Debian, so `1.0.0~rc1` is older than `1.0.0`.
#[test]
fn a_pre_release_version_sorts_before_the_release() {
    let (name, version) = built_version("1.0.0-rc1");
    assert_eq!(version, "1.0.0~rc1");
    assert_eq!(name, "matter-rs_1.0.0~rc1_amd64.deb");
    // The spelling the running service names itself with to the update helper, which
    // compares it with the version of the package.
    assert_eq!(
        matter_rs_update_image::package_version_of("1.0.0-rc1"),
        version
    );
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
fn packages_and_image_are_built_with_the_controller_both_radios_and_their_own_updates() {
    let expected = [
        "role-controller",
        "ble",
        "host-wifi",
        "ble-proxy",
        "thread-radio",
        "self-update",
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
        "test-smoke.sh",
        "check-elf.sh",
        "preinst-armhf",
        "build-images.sh",
        "test-update.sh",
        "test-update-inside.sh",
        "matter-rs-update",
    ] {
        let path = workspace_root().join("packaging/deb").join(name);
        let mode = fs::metadata(&path)
            .expect("the script exists")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "{name} is not executable");
    }
}

/// One job of the release workflow.
fn job<'a>(workflow: &'a str, name: &str) -> &'a str {
    let start = workflow
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("no job {name}"));
    let rest = &workflow[start + 1..];
    // The next line with two spaces of indentation and a name begins the next job.
    let end = rest
        .match_indices("\n  ")
        .map(|(at, _)| at)
        .find(|at| {
            rest[at + 3..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && *at > 0
        })
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The signing key of the releases is named in one step of one job, which runs for a pushed
/// tag only, restores no cache and uses no action but the checkout and the artefacts.
#[test]
fn the_signing_key_is_used_in_one_step_of_a_pushed_tag() {
    let workflow = read(&workspace_root().join(".github/workflows/release.yml"));
    assert_eq!(workflow.matches("secrets.UPDATE_SIGNING_KEY").count(), 1);
    assert_eq!(workflow.matches("UPDATE_SIGNING_KEY").count(), 2);
    let images = job(&workflow, "images");
    assert!(images.contains("secrets.UPDATE_SIGNING_KEY"));
    // The secret is in an environment that only runs for a tag may use. The job names it for
    // a pushed tag and for nothing else, and no other job names an environment at all.
    assert_eq!(workflow.matches("\n    environment:").count(), 1);
    assert!(
        images.contains("\n    environment: ${{ github.ref_type == 'tag' && 'release' || '' }}\n"),
        "the job does not name the environment for a tag only"
    );

    let actions: Vec<&str> = images
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- uses: "))
        .collect();
    assert_eq!(
        actions,
        [
            "actions/checkout@v7",
            "actions/download-artifact@v8",
            "actions/upload-artifact@v7"
        ]
    );
    assert!(!images.contains("cache"), "the job restores a cache");

    // The step with the key: only for a tag, and it runs the one script.
    let step = images
        .split("\n      - ")
        .find(|step| step.contains("secrets.UPDATE_SIGNING_KEY"))
        .expect("the step");
    assert!(step.contains("if: github.ref_type == 'tag'"), "{step}");
    assert!(
        step.contains("MATTER_RS_UPDATE_SIGNING_KEY: ${{ secrets.UPDATE_SIGNING_KEY }}"),
        "{step}"
    );
    assert!(
        step.contains("run: packaging/deb/build-images.sh dist \"$VERSION\"\n")
            || step.ends_with("run: packaging/deb/build-images.sh dist \"$VERSION\""),
        "{step}"
    );
    // The dry run is the other step, and it is not given the key.
    let dry = images
        .split("\n      - ")
        .find(|step| step.contains("--dry-run"))
        .expect("the dry run");
    assert!(dry.contains("if: github.ref_type != 'tag'"), "{dry}");
    assert!(!dry.contains("secrets."), "{dry}");
    assert!(
        dry.contains("$RUNNER_TEMP/"),
        "the key of a dry run is made outside the checkout"
    );

    // The images are part of what the checksums and the release are made of.
    let checksums = job(&workflow, "checksums");
    assert!(checksums.contains("needs: [build, otbr-test, images]"));
}

/// The script that builds the images: the key comes from its environment and from nowhere
/// else, nothing is written without one, and what was written is verified.
#[test]
fn update_images_are_signed_from_the_environment_and_verified() {
    let directory = scratch("images");
    // Without a key, and for a pre-release: nothing is written, and that is no failure.
    for (version, said) in [
        ("1.2.3", "no signing key: no update images"),
        ("1.2.3-rc1", "pre-release 1.2.3-rc1: no update images"),
    ] {
        let mut command = script("build-images.sh");
        command
            .arg(&directory)
            .arg(version)
            .env_remove("MATTER_RS_UPDATE_SIGNING_KEY")
            .env_remove("MATTER_RS_UPDATE_SIGNING_KEY_2");
        if version.contains('-') {
            // A key changes nothing for a pre-release.
            command.env("MATTER_RS_UPDATE_SIGNING_KEY", "00");
        }
        let output = run(&mut command);
        assert!(output.status.success(), "{}", describe(&output));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(said),
            "{}",
            describe(&output)
        );
        assert_eq!(
            fs::read_dir(&directory).expect("the directory").count(),
            0,
            "something was written"
        );
    }
    // An image that is already there is not mixed with those of this run.
    fs::write(directory.join("old.ota"), "old").expect("write a file");
    let output = run(script("build-images.sh").arg(&directory).arg("1.2.3"));
    assert!(!output.status.success(), "{}", describe(&output));
    let _ = fs::remove_dir_all(&directory);

    let text = read(&workspace_root().join("packaging/deb/build-images.sh"));
    // Never as an argument: the tool is called without the key on its command line.
    for line in text
        .lines()
        .filter(|line| line.contains("xtask update-image"))
    {
        assert!(!line.contains("SIGNING_KEY"), "{line}");
    }
    assert!(text.contains("xtask update-image verify \"$image\""));
    assert!(text.contains("TEST-KEY.ota"));
}

/// The version the update images of a release name as the oldest one to go back to is a
/// version, and not a newer one than the release itself.
#[test]
fn the_oldest_version_to_go_back_to_is_no_newer_than_the_release() {
    let text = read(&workspace_root().join("packaging/deb/rollback-floor"));
    let versions: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(versions.len(), 1, "{versions:?}");
    let floor = matter_rs_update_image::software_version_of(versions[0])
        .expect("the floor is a version of a release");
    let release = matter_rs_update_image::software_version_of(env!("CARGO_PKG_VERSION"))
        .expect("the workspace version is one");
    assert!(
        floor <= release,
        "{} is newer than this source",
        versions[0]
    );
}

/// The two tests that need a machine with systemd run in CI, in a container: the helper
/// against every kind of file, power loss and a change of the key, and an update over Matter
/// from one end to the other on both architectures of the packages. Both make their keys
/// themselves: no workflow but the release names a secret.
#[test]
fn the_container_tests_of_the_updates_run_in_ci() {
    let root = workspace_root();
    let workflow = read(&root.join(".github/workflows/ci.yml"));
    assert!(job(&workflow, "update-helper").contains("run: crates/updater/tests/container/run.sh"));
    let chain = job(&workflow, "update-chain");
    assert!(chain.contains("run: packaging/deb/test-update.sh"));
    for runner in ["runner: ubuntu-24.04\n", "runner: ubuntu-24.04-arm\n"] {
        assert!(
            chain.contains(runner),
            "the chain does not run on `{runner}`"
        );
    }
    assert!(!workflow.contains("secrets."), "CI names a secret");

    // The test of the helper: a change of the key from A over B to C, and C straight after A.
    let helper = read(&root.join("crates/updater/tests/container/run.sh"));
    for expected in [
        "helper helper-both trusted next",
        "helper helper-next next",
        "update 1.9.2.ota refused \"unknown key\"",
        "update 1.9.1.ota installed \"\" 1.9.1",
        "update 1.9.2.ota installed \"\" 1.9.2",
    ] {
        assert!(helper.contains(expected), "no `{expected}` in the test");
    }

    // The chain: what takes part is the package of the release and its units, not copies.
    let chain = read(&root.join("packaging/deb/test-update.sh"));
    let inside = read(&root.join("packaging/deb/test-update-inside.sh"));
    assert!(chain.contains(".github/workflows/release.yml"));
    assert!(inside.contains("packaging/deb/build-deb.sh"));
    for expected in [
        "takes_none not-configured",
        "takes_none helper-not-installed",
        "takes_none helper-not-enabled",
        "\"rolled back\"",
        "\"700 matter-rs matter-rs\"",
        "runuser -u matter-rs -- cat \"$home/status.json\"",
    ] {
        assert!(inside.contains(expected), "no `{expected}` in the scenario");
    }
    let container = root.join("crates/updater/tests/container");
    for unit in ["matter-rs-update.path", "matter-rs-update.service"] {
        assert!(
            !container.join(unit).exists(),
            "the test of the helper has a unit of its own again: {unit}"
        );
    }
    let stub = read(&container.join("stub-package.sh"));
    assert!(stub.contains("/repo/packaging/systemd/matter-rs-update.service"));
}

/// No key is made trusted at run time: the helper of a release reads no variable that could
/// name one, and the program that does is never put into a package.
#[test]
fn only_the_program_for_tests_reads_a_key_from_its_build() {
    let root = workspace_root();
    let sources = root.join("crates/updater/src");
    for entry in fs::read_dir(&sources).expect("the sources of the helper") {
        let path = entry.expect("an entry").path();
        let text = read(&path);
        let named = text.contains("MATTER_RS_UPDATE_TEST_KEY");
        let is_test_program = path.file_name().is_some_and(|name| name == "test_build.rs");
        assert_eq!(
            named,
            is_test_program,
            "{} and the key of a build for tests",
            path.display()
        );
        assert!(
            !text.contains("env::var(\"MATTER_RS_UPDATE_TEST_KEY")
                && !text.contains("var_os(\"MATTER_RS_UPDATE_TEST_KEY"),
            "{} reads a key at run time",
            path.display()
        );
    }
    let test_program = read(&sources.join("test_build.rs"));
    assert_eq!(
        test_program
            .matches("option_env!(\"MATTER_RS_UPDATE_TEST_KEY")
            .count(),
        2
    );
    for script in ["build-deb.sh", "build-images.sh"] {
        let text = read(&root.join("packaging/deb").join(script));
        assert!(
            !text.contains("test-build") && !text.contains("insecure-test-build"),
            "{script} knows the program for tests"
        );
    }
    let workflow = read(&root.join(".github/workflows/release.yml"));
    assert!(!workflow.contains("insecure-test-build"));
}
