//! Runs the `matter-rs` binary and checks the command-line contract: the subcommands, their
//! output and their exit codes (0 success, 1 failure, 2 usage).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::workspace_root;

const BINARY: &str = env!("CARGO_BIN_EXE_matter-rs");

/// A fresh, empty scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-cli-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

/// The binary with a predictable environment: no configuration path from the caller's
/// environment.
fn matter_rs() -> Command {
    let mut command = Command::new(BINARY);
    command.env_remove("MATTER_RS_CONFIG");
    command
}

fn run(command: &mut Command) -> Output {
    command.output().expect("run the matter-rs binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

fn describe(output: &Output) -> String {
    format!(
        "exit code {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{}", describe(output));
}

fn init(path: &Path) -> Output {
    run(matter_rs().arg("init").arg("--output").arg(path))
}

fn validate(path: &Path) -> Output {
    run(matter_rs().arg("validate").arg(path))
}

/// Passcode and discriminator of a written configuration.
fn secrets_of(path: &Path) -> (i64, i64) {
    let table: toml::Table = fs::read_to_string(path)
        .expect("read the configuration")
        .parse()
        .expect("the configuration is TOML");
    let node = table["node"].as_table().expect("[node] is a table");
    (
        node["passcode"].as_integer().expect("passcode is a number"),
        node["discriminator"]
            .as_integer()
            .expect("discriminator is a number"),
    )
}

#[test]
fn init_writes_valid_config() {
    let directory = scratch("init-valid");
    let path = directory.join("nested").join("config.toml");

    let output = init(&path);
    assert_exit(&output, 0);
    assert!(path.is_file());
    let (passcode, _) = secrets_of(&path);
    assert!(
        !text(&output.stdout).contains(&passcode.to_string()),
        "init must not print the passcode: {}",
        describe(&output)
    );

    let output = validate(&path);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("valid, 0 warnings"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("state directory: "),
        "{}",
        describe(&output)
    );
    assert!(stdout.contains("sections: "), "{}", describe(&output));
    assert!(
        text(&output.stderr).is_empty(),
        "no errors or warnings expected: {}",
        describe(&output)
    );
    assert!(
        !stdout.contains(&passcode.to_string()),
        "validate must not print the passcode: {}",
        describe(&output)
    );
}

#[cfg(unix)]
#[test]
fn init_writes_a_file_only_the_owner_can_read() {
    use std::os::unix::fs::PermissionsExt;

    let directory = scratch("init-mode");
    let path = directory.join("config.toml");
    assert_exit(&init(&path), 0);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "mode {mode:o}");
}

#[test]
fn init_generates_fresh_secrets() {
    let directory = scratch("init-fresh");
    let secrets: Vec<(i64, i64)> = (0..4)
        .map(|index| {
            let path = directory.join(format!("config-{index}.toml"));
            assert_exit(&init(&path), 0);
            secrets_of(&path)
        })
        .collect();
    assert_ne!(secrets[0].0, secrets[1].0, "passcodes repeat: {secrets:?}");
    // A discriminator has only 4096 values, so two runs may agree by chance; four runs that all
    // agree would mean the value is not random (chance about 1 in 7e10).
    assert!(
        secrets
            .iter()
            .any(|(_, discriminator)| *discriminator != secrets[0].1),
        "discriminators repeat: {secrets:?}"
    );
}

#[test]
fn init_refuses_overwrite() {
    let directory = scratch("init-overwrite");
    let path = directory.join("config.toml");
    assert_exit(&init(&path), 0);
    let first = fs::read_to_string(&path).unwrap();

    let output = init(&path);
    assert_exit(&output, 1);
    assert!(
        text(&output.stderr).contains("--force"),
        "{}",
        describe(&output)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), first);

    let output = run(matter_rs()
        .arg("init")
        .arg("--output")
        .arg(&path)
        .arg("--force"));
    assert_exit(&output, 0);
    assert_ne!(fs::read_to_string(&path).unwrap(), first);
}

#[test]
fn validate_reports_every_error_with_its_location() {
    let directory = scratch("validate-invalid");
    let path = directory.join("config.toml");
    fs::write(
        &path,
        "[node]\npasscode = 11111111\ndiscriminator = 5000\ncolour = \"blue\"\n",
    )
    .unwrap();
    // The file holds a plain passcode. With the default umask it would be readable by other
    // users on Unix, which is a warning of its own; this test counts only the three errors.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let output = validate(&path);
    assert_exit(&output, 1);
    let stderr = text(&output.stderr);
    let name = path.display().to_string();
    for expected in [
        format!("{name}:2:12: error: `node.passcode`"),
        format!("{name}:3:17: error: `node.discriminator` must be between 0 and 4095"),
        format!("{name}:4:1: error: unknown key `colour` in `[node]`"),
    ] {
        assert!(
            stderr.contains(&expected),
            "missing {expected:?}\n{}",
            describe(&output)
        );
    }
    assert!(!stderr.contains("11111111"), "{}", describe(&output));
    assert!(
        text(&output.stdout).contains("invalid, 3 errors, 0 warnings"),
        "{}",
        describe(&output)
    );
}

#[test]
fn validate_reports_warnings_and_still_succeeds() {
    let directory = scratch("validate-warning");
    let path = directory.join("config.toml");
    fs::write(&path, "[node]\npasscode = 20202021\ndiscriminator = 3840\n").unwrap();

    let output = validate(&path);
    assert_exit(&output, 0);
    assert!(
        text(&output.stderr).contains(":2:12: warning: `node.passcode` is the well-known"),
        "{}",
        describe(&output)
    );
    assert!(!text(&output.stderr).contains("20202021"));
}

#[test]
fn pairing_info_matches_known_vector() {
    let directory = scratch("pairing-info");
    let path = directory.join("config.toml");
    // The test identity of the reference study: passcode 20202021, discriminator 3840, the
    // default test vendor and product ids.
    fs::write(&path, "[node]\npasscode = 20202021\ndiscriminator = 3840\n").unwrap();

    let output = run(matter_rs().arg("pairing-info").arg(&path));
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("manual pairing code: 34970112332"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("discriminator: 3840"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("qr code text: MT:"),
        "{}",
        describe(&output)
    );
    // The passcode itself is not printed, only the codes derived from it.
    assert!(!stdout.contains("20202021"), "{}", describe(&output));
    // The output of a test is a pipe: no picture of the QR code, only the four lines.
    assert_eq!(stdout.lines().count(), 4, "{}", describe(&output));
    assert!(!stdout.contains('\x1b'), "{}", describe(&output));

    // The file is found like for `validate`, and the same conflict rule applies.
    let output = run(matter_rs()
        .arg("pairing-info")
        .env("MATTER_RS_CONFIG", &path));
    assert_exit(&output, 0);
    assert_exit(
        &run(matter_rs().args(["pairing-info", "a.toml", "--config", "b.toml"])),
        2,
    );
    assert_exit(
        &run(matter_rs()
            .arg("pairing-info")
            .arg(directory.join("missing.toml"))),
        1,
    );
}

/// The ways to find the node that the QR text of `pairing-info` names (the discovery
/// capability bits): 0b100 is the IP network, 0b010 Bluetooth LE. The text is `MT:` and
/// base-38, five characters for three bytes, whose bits are read from the lowest one: 3 bits
/// of version, 16 of vendor id, 16 of product id, 2 of commissioning flow, then these 8.
fn discovery_bits(qr_text: &str) -> u8 {
    const ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-.";
    let payload = qr_text.strip_prefix("MT:").expect("a QR text");
    // The first ten characters are the first six bytes, which hold the bits 0 to 47.
    let mut bytes = [0_u8; 8];
    for (chunk, three) in payload.as_bytes()[..10].chunks(5).zip(bytes.chunks_mut(3)) {
        let value = chunk.iter().rev().fold(0_u32, |value, &character| {
            let digit = ALPHABET
                .find(char::from(character))
                .expect("a base-38 character");
            value * 38 + u32::try_from(digit).expect("a digit")
        });
        three.copy_from_slice(&value.to_le_bytes()[..three.len()]);
    }
    u8::try_from((u64::from_le_bytes(bytes) >> 37) & 0xFF).expect("eight bits")
}

/// Runs `pairing-info` on the test identity with `bluetooth` appended to the file.
fn pairing_info_with(name: &str, bluetooth: &str) -> Output {
    let path = scratch(name).join("config.toml");
    fs::write(
        &path,
        format!("[node]\npasscode = 20202021\ndiscriminator = 3840\n{bluetooth}"),
    )
    .unwrap();
    run(matter_rs().arg("pairing-info").arg(&path))
}

/// The discovery bits of the QR text that `pairing-info` printed.
fn printed_discovery_bits(output: &Output) -> u8 {
    assert_exit(output, 0);
    let stdout = text(&output.stdout);
    let qr_text = stdout
        .lines()
        .find_map(|line| line.strip_prefix("qr code text: "))
        .unwrap_or_else(|| panic!("no QR text: {}", describe(output)));
    discovery_bits(qr_text)
}

#[test]
fn pairing_info_names_the_network_without_advertise() {
    let output = pairing_info_with("no-bluetooth", "");
    assert_eq!(printed_discovery_bits(&output), 0b100);
    // A build with no Bluetooth of any kind refuses the section altogether.
    if cfg!(any(feature = "ble", feature = "ble-proxy")) {
        let output = pairing_info_with("advertise-off", "[bluetooth]\nadvertise = false\n");
        assert_eq!(printed_discovery_bits(&output), 0b100);
    }
}

/// With `advertise` on, a build that can advertise (the feature `ble`, on Linux) names
/// Bluetooth beside the network, as the running node does; one that cannot names the
/// network alone. A radio that is switched off does not advertise. The manual code has no
/// room for any of it.
#[cfg(feature = "ble")]
#[test]
fn pairing_info_names_bluetooth_where_the_node_advertises() {
    let on = pairing_info_with("advertise-on", "[bluetooth]\nadvertise = true\n");
    let expected = if cfg!(target_os = "linux") {
        0b110
    } else {
        0b100
    };
    assert_eq!(printed_discovery_bits(&on), expected);
    assert!(
        text(&on.stdout).contains("manual pairing code: 34970112332"),
        "{}",
        describe(&on)
    );

    let off = pairing_info_with(
        "advertise-radio-off",
        "[bluetooth]\nenabled = false\nadvertise = true\n",
    );
    assert_eq!(printed_discovery_bits(&off), 0b100);
}

/// A build without Bluetooth refuses a file that asks to advertise and shows no code.
#[cfg(not(feature = "ble"))]
#[test]
fn pairing_info_without_bluetooth_refuses_advertise() {
    let output = pairing_info_with("advertise-unbuilt", "[bluetooth]\nadvertise = true\n");
    assert_exit(&output, 1);
    assert!(
        text(&output.stderr).contains("`ble`"),
        "{}",
        describe(&output)
    );
    assert!(text(&output.stdout).is_empty(), "{}", describe(&output));
}

#[test]
fn pairing_info_refuses_an_invalid_file() {
    let directory = scratch("pairing-info-invalid");
    let path = directory.join("config.toml");
    fs::write(&path, "[node]\npasscode = 11111111\ndiscriminator = 3840\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let output = run(matter_rs().arg("pairing-info").arg(&path));
    assert_exit(&output, 1);
    assert!(
        text(&output.stderr).contains("`node.passcode`"),
        "{}",
        describe(&output)
    );
    assert!(
        !text(&output.stderr).contains("11111111"),
        "{}",
        describe(&output)
    );
    assert!(text(&output.stdout).is_empty(), "{}", describe(&output));
}

#[test]
fn validate_unreadable_file_exits_1() {
    let directory = scratch("validate-missing");
    let output = validate(&directory.join("missing.toml"));
    assert_exit(&output, 1);
    assert!(
        text(&output.stderr).contains("cannot read the configuration file"),
        "{}",
        describe(&output)
    );
}

#[test]
fn usage_errors_exit_2() {
    assert_exit(&run(matter_rs().arg("validate").arg("--no-such-option")), 2);
    assert_exit(&run(&mut matter_rs()), 2);
    assert_exit(&run(matter_rs().arg("no-such-command")), 2);
    assert_exit(
        &run(matter_rs().args(["validate", "a.toml", "--config", "b.toml"])),
        2,
    );
}

#[test]
fn validate_finds_the_file_by_option_then_environment() {
    let directory = scratch("validate-lookup");
    let valid = directory.join("valid.toml");
    let invalid = directory.join("invalid.toml");
    assert_exit(&init(&valid), 0);
    fs::write(&invalid, "[node]\n").unwrap();

    let output = run(matter_rs().arg("validate").env("MATTER_RS_CONFIG", &valid));
    assert_exit(&output, 0);
    assert!(
        text(&output.stdout).contains(&valid.display().to_string()),
        "{}",
        describe(&output)
    );

    let output = run(matter_rs()
        .arg("validate")
        .arg("--config")
        .arg(&invalid)
        .env("MATTER_RS_CONFIG", &valid));
    assert_exit(&output, 1);
    assert!(
        text(&output.stderr).contains(&invalid.display().to_string()),
        "{}",
        describe(&output)
    );
}

#[test]
fn features_matches_cfg() {
    let output = run(matter_rs().arg("features"));
    assert_exit(&output, 0);
    let listed: Vec<String> = text(&output.stdout).lines().map(str::to_owned).collect();
    let mut expected = Vec::new();
    if cfg!(feature = "role-bridge") {
        expected.push("role-bridge");
    }
    if cfg!(feature = "role-controller") {
        expected.push("role-controller");
    }
    if cfg!(feature = "adapter-mqtt") {
        expected.push("adapter-mqtt");
    }
    if cfg!(feature = "mqtt-tls") {
        expected.push("mqtt-tls");
    }
    if cfg!(feature = "adapter-process") {
        expected.push("adapter-process");
    }
    if cfg!(feature = "journald") {
        expected.push("journald");
    }
    if cfg!(feature = "log-json") {
        expected.push("log-json");
    }
    if cfg!(feature = "schema") {
        expected.push("schema");
    }
    if cfg!(feature = "mgmt-api") {
        expected.push("mgmt-api");
    }
    if cfg!(feature = "ui") {
        expected.push("ui");
    }
    if cfg!(feature = "z2m-import") {
        expected.push("z2m-import");
    }
    if cfg!(feature = "groups") {
        expected.push("groups");
    }
    if cfg!(feature = "ble") {
        expected.push("ble");
    }
    if cfg!(feature = "host-wifi") {
        expected.push("host-wifi");
    }
    if cfg!(feature = "ble-proxy") {
        expected.push("ble-proxy");
    }
    if cfg!(feature = "thread") {
        expected.push("thread");
    }
    if cfg!(feature = "thread-radio") {
        expected.push("thread-radio");
    }
    if cfg!(feature = "self-update") {
        expected.push("self-update");
    }
    assert_eq!(listed, expected);
}

#[test]
#[cfg_attr(
    not(all(
        feature = "role-bridge",
        feature = "role-controller",
        feature = "adapter-mqtt",
        feature = "adapter-process",
        feature = "schema"
    )),
    ignore = "the committed documents describe a build with every role and adapter"
)]
fn schema_prints_the_committed_documents() {
    let root = workspace_root();
    let output = run(matter_rs().arg("schema"));
    assert_exit(&output, 0);
    let committed = fs::read_to_string(root.join("doc/config.schema.json")).unwrap();
    assert_eq!(text(&output.stdout), committed.replace("\r\n", "\n"));

    let output = run(matter_rs().args(["schema", "--markdown"]));
    assert_exit(&output, 0);
    let committed = fs::read_to_string(root.join("doc/config.md")).unwrap();
    assert_eq!(text(&output.stdout), committed.replace("\r\n", "\n"));
}
