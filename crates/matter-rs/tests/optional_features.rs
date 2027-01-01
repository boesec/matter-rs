//! The optional parts of the binary that a small build leaves out: JSON log output (feature
//! `log-json`), the schema export (feature `schema`), TLS for the MQTT adapter (feature
//! `mqtt-tls`), the `Zigbee2MQTT` import (feature `z2m-import`) and the management API (feature
//! `mgmt-api`, off by default), the process adapter (feature `adapter-process`, off by
//! default) and Bluetooth (feature `ble`, off by default). A build without them refuses the function clearly, naming the feature, and never falls back silently; a build with them uses
//! it. Which half of each pair runs depends on the features the test build has, so the quality
//! gate runs this file with the default features and with `role-bridge` alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BINARY: &str = env!("CARGO_BIN_EXE_matter-rs");

/// A fresh, empty scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-optional-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

/// The binary with a predictable environment.
fn matter_rs() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG");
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

/// A starter configuration whose log format is JSON.
fn json_log_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let starter = fs::read_to_string(&path).expect("read the starter configuration");
    assert!(starter.contains("format = \"text\""), "{starter}");
    let json = starter.replacen("format = \"text\"", "format = \"json\"", 1);
    fs::write(&path, json).expect("write the configuration");
    path
}

const JSON_REFUSED: &str = "this build has no JSON logging (feature `log-json`)";

#[cfg(not(feature = "log-json"))]
#[test]
fn json_log_format_needs_feature() {
    let directory = scratch("json-refused");
    let path = json_log_config(&directory);

    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(stderr.contains(JSON_REFUSED), "{}", describe(&output));
    assert!(
        stderr.contains("config.toml:"),
        "the error names its location: {}",
        describe(&output)
    );
    assert!(
        text(&output.stdout).contains("invalid, 1 error"),
        "{}",
        describe(&output)
    );

    // `run` loads the same way and refuses to start instead of logging text.
    let output = run(matter_rs().arg("--config").arg(&path).arg("run"));
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains(JSON_REFUSED),
        "{}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(feature = "log-json")]
#[test]
fn json_log_format_is_accepted_with_the_feature() {
    let directory = scratch("json-accepted");
    let path = json_log_config(&directory);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        !text(&output.stderr).contains(JSON_REFUSED),
        "{}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(not(feature = "schema"))]
#[test]
fn schema_export_needs_feature() {
    for args in [&["schema"][..], &["schema", "--markdown"][..]] {
        let output = run(matter_rs().args(args));
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(
            text(&output.stdout).is_empty(),
            "{args:?}: nothing on stdout: {}",
            describe(&output)
        );
        assert!(
            text(&output.stderr).contains("this build has no schema export (feature `schema`)"),
            "{args:?}: {}",
            describe(&output)
        );
    }
}

#[cfg(feature = "schema")]
#[test]
fn schema_export_works_with_the_feature() {
    let output = run(matter_rs().arg("schema"));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let schema: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("the schema is JSON");
    assert_eq!(schema["title"], "matter-rs configuration");

    let output = run(matter_rs().args(["schema", "--markdown"]));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        text(&output.stdout).contains("## `[log]`"),
        "{}",
        describe(&output)
    );
}

/// The `features` subcommand names the optional parts this build has.
#[test]
fn features_list_the_optional_parts() {
    let output = run(matter_rs().arg("features"));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let listed = text(&output.stdout);
    let listed: Vec<&str> = listed.lines().collect();
    assert_eq!(listed.contains(&"log-json"), cfg!(feature = "log-json"));
    assert_eq!(listed.contains(&"schema"), cfg!(feature = "schema"));
    assert_eq!(listed.contains(&"mgmt-api"), cfg!(feature = "mgmt-api"));
    assert_eq!(listed.contains(&"ui"), cfg!(feature = "ui"));
    assert_eq!(listed.contains(&"mqtt-tls"), cfg!(feature = "mqtt-tls"));
    assert_eq!(
        listed.contains(&"adapter-process"),
        cfg!(feature = "adapter-process")
    );
    assert_eq!(listed.contains(&"ble"), cfg!(feature = "ble"));
    assert_eq!(listed.contains(&"host-wifi"), cfg!(feature = "host-wifi"));
    assert_eq!(listed.contains(&"ble-proxy"), cfg!(feature = "ble-proxy"));
    assert_eq!(listed.contains(&"thread"), cfg!(feature = "thread"));
}

/// A starter configuration with a process adapter.
fn process_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let mut text = fs::read_to_string(&path).expect("read the starter configuration");
    // An absolute path, which on Windows has a drive.
    let root = if cfg!(windows) { "C:" } else { "" };
    text.push_str(&format!(
        "\n[adapters.lamp]\nkind = \"process\"\ncommand = \"{root}/opt/lamp/adapter\"\n"
    ));
    fs::write(&path, text).expect("write the configuration");
    path
}

/// A build without the process adapter cannot be told by its configuration to start a
/// program: the table is refused, naming the feature, by `validate` and by `run`.
#[cfg(not(feature = "adapter-process"))]
#[test]
fn a_program_needs_the_process_adapter_feature() {
    let directory = scratch("process-refused");
    let path = process_config(&directory);
    let validate = run(matter_rs().arg("validate").arg(&path));
    let start = run(matter_rs().arg("--config").arg(&path).arg("run"));
    for output in [validate, start] {
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("`process`") && stderr.contains("`adapter-process`"),
            "{}",
            describe(&output)
        );
    }
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(feature = "adapter-process")]
#[test]
fn a_program_is_accepted_with_the_process_adapter_feature() {
    let directory = scratch("process-accepted");
    let path = process_config(&directory);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let _ = fs::remove_dir_all(&directory);
}

/// A starter configuration with an MQTT adapter on an `mqtts://` broker.
#[cfg(feature = "adapter-mqtt")]
fn mqtts_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let mut text = fs::read_to_string(&path).expect("read the starter configuration");
    text.push_str(
        "
[adapters.home]
kind = \"mqtt\"
url = \"mqtts://broker.example\"
",
    );
    fs::write(&path, text).expect("write the configuration");
    path
}

/// A build with the MQTT adapter but without TLS refuses `mqtts://`, naming the feature, instead
/// of connecting in the clear.
#[cfg(all(feature = "adapter-mqtt", not(feature = "mqtt-tls")))]
#[test]
fn mqtts_needs_the_tls_feature() {
    let directory = scratch("mqtts-refused");
    let path = mqtts_config(&directory);
    let validate = run(matter_rs().arg("validate").arg(&path));
    let start = run(matter_rs().arg("--config").arg(&path).arg("run"));
    for output in [validate, start] {
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("`mqtts://` needs TLS") && stderr.contains("`mqtt-tls`"),
            "{}",
            describe(&output)
        );
    }
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(feature = "mqtt-tls")]
#[test]
fn mqtts_is_accepted_with_the_tls_feature() {
    let directory = scratch("mqtts-accepted");
    let path = mqtts_config(&directory);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let _ = fs::remove_dir_all(&directory);
}

const MANAGEMENT_REFUSED: &str =
    "the `[management]` section: this build has no management API (Cargo feature `mgmt-api`)";

/// A starter configuration with the management API enabled on a loopback address.
fn management_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let mut text = fs::read_to_string(&path).expect("read the starter configuration");
    text.push_str("\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n");
    fs::write(&path, text).expect("write the configuration");
    path
}

/// A build without the management API refuses the section instead of ignoring it: a user who
/// configured the API must not believe it is served.
#[cfg(not(feature = "mgmt-api"))]
#[test]
fn management_section_needs_feature() {
    let directory = scratch("management-refused");
    let path = management_config(&directory);

    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(stderr.contains(MANAGEMENT_REFUSED), "{}", describe(&output));
    assert!(
        stderr.contains("config.toml:"),
        "the error names its location: {}",
        describe(&output)
    );
    assert!(
        text(&output.stdout).contains("invalid, 1 error"),
        "{}",
        describe(&output)
    );

    // `run` loads the same way and refuses to start without the API.
    let output = run(matter_rs().arg("--config").arg(&path).arg("run"));
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains(MANAGEMENT_REFUSED),
        "{}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

#[cfg(feature = "mgmt-api")]
#[test]
fn management_section_is_accepted_with_the_feature() {
    let directory = scratch("management-accepted");
    let path = management_config(&directory);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        !text(&output.stderr).contains(MANAGEMENT_REFUSED),
        "{}",
        describe(&output)
    );
    assert!(
        text(&output.stdout).contains("management"),
        "the section is listed: {}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

/// A build without the `Zigbee2MQTT` import keeps the subcommand and refuses it with the name
/// of the feature, before it reads a configuration or opens a connection.
#[cfg(not(feature = "z2m-import"))]
#[test]
fn import_z2m_needs_feature() {
    let directory = scratch("import-refused");
    let output = run(matter_rs()
        .current_dir(&directory)
        .args(["mqtt", "import-z2m"]));
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(
        text(&output.stderr)
            .contains("this build has no Zigbee2MQTT import (feature `z2m-import`)"),
        "{}",
        describe(&output)
    );
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        fs::read_dir(&directory)
            .expect("list the directory")
            .next()
            .is_none(),
        "nothing is written"
    );
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(!listed.contains("z2m-import"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the subcommand exists and is listed; what it does is in `import_z2m.rs`.
#[cfg(feature = "z2m-import")]
#[test]
fn import_z2m_is_listed_with_the_feature() {
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "z2m-import"), "{listed}");
    let help = run(matter_rs().args(["mqtt", "import-z2m", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    assert!(
        text(&help.stdout).contains("--base-topic"),
        "{}",
        describe(&help)
    );
}

/// A starter configuration in controller mode.
fn controller_mode_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let text = fs::read_to_string(&path).expect("read the starter configuration");
    fs::write(&path, format!("mode = \"controller\"\n\n{text}")).expect("write the configuration");
    path
}

/// A build without the controller refuses the mode with the name of the feature, and keeps
/// the name of the command that operates the controller, which answers the same.
#[cfg(not(feature = "role-controller"))]
#[test]
fn controller_mode_and_its_command_need_the_feature() {
    let directory = scratch("controller-refused");
    let path = controller_mode_config(&directory);

    for command in ["validate", "run"] {
        let output = if command == "validate" {
            run(matter_rs().arg("validate").arg(&path))
        } else {
            run(matter_rs().arg("--config").arg(&path).arg("run"))
        };
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("`mode = \"controller\"`") && stderr.contains("`role-controller`"),
            "{command}: {}",
            describe(&output)
        );
    }

    for arguments in [
        &["nodes"][..],
        &["nodes", "list"],
        &["nodes", "--json", "show", "7"],
    ] {
        let output = run(matter_rs().current_dir(&directory).args(arguments));
        assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
        assert!(
            text(&output.stderr)
                .contains("this build has no controller (feature `role-controller`)"),
            "{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{}", describe(&output));
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(!listed.contains("role-controller"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the mode is accepted and the command exists; what they do is in
/// `service.rs`.
#[cfg(feature = "role-controller")]
#[test]
fn controller_mode_is_accepted_with_the_feature() {
    let directory = scratch("controller-accepted");
    let path = controller_mode_config(&directory);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(
        listed.lines().any(|line| line == "role-controller"),
        "{listed}"
    );
    let help = run(matter_rs().args(["nodes", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let help = text(&help.stdout);
    for command in [
        "status",
        "discover",
        "commission",
        "list",
        "show",
        "label",
        "remove",
    ] {
        assert!(help.contains(command), "{command}: {help}");
    }
    let _ = fs::remove_dir_all(&directory);
}

/// A starter configuration in controller mode with what `tables` adds.
#[cfg(feature = "role-controller")]
fn bluetooth_config(directory: &Path, tables: &str) -> PathBuf {
    let path = controller_mode_config(directory);
    let text = fs::read_to_string(&path).expect("read the configuration");
    fs::write(&path, format!("{text}\n{tables}")).expect("write the configuration");
    path
}

/// A build without Bluetooth refuses the section and the default network, each by the name
/// of the feature, and never shows the password. It still has the options of the command
/// line, which the running service answers.
#[cfg(all(
    feature = "role-controller",
    not(feature = "ble"),
    not(feature = "ble-proxy")
))]
#[test]
fn bluetooth_needs_the_feature() {
    for (directory, tables, named) in [
        (
            scratch("bluetooth-refused"),
            "[bluetooth]\n",
            "the `[bluetooth]` section needs the Cargo feature `ble` or `ble-proxy`",
        ),
        (
            scratch("wifi-refused"),
            "[controller.wifi]\nssid = \"home\"\npassword = \"a-password-in-the-file\"\n",
            "`[controller.wifi]` needs the Cargo feature `ble` or `ble-proxy`",
        ),
    ] {
        let path = bluetooth_config(&directory, tables);
        for command in ["validate", "run"] {
            let output = if command == "validate" {
                run(matter_rs().arg("validate").arg(&path))
            } else {
                run(matter_rs().arg("--config").arg(&path).arg("run"))
            };
            assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
            let shown = describe(&output);
            assert!(shown.contains(named), "{command}: {shown}");
            assert!(!shown.contains("a-password-in-the-file"), "{shown}");
        }
        let _ = fs::remove_dir_all(&directory);
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(
        !listed.lines().any(|line| line.starts_with("ble")),
        "{listed}"
    );
}

/// Each of the two radios is refused by the name of its own feature in a build that has
/// only the other one: the radio of this machine without `ble`, radios lent by other
/// machines without `ble-proxy`.
#[cfg(any(feature = "ble", feature = "ble-proxy"))]
#[test]
fn each_radio_needs_its_own_feature() {
    let (tables, named) = if cfg!(all(feature = "ble", feature = "ble-proxy")) {
        return;
    } else if cfg!(feature = "ble") {
        (
            "[bluetooth.proxy]\n",
            "`[bluetooth.proxy]` needs the Cargo feature `ble-proxy`",
        )
    } else {
        (
            "[bluetooth]\nadapter = \"hci0\"\n",
            "needs the Cargo feature `ble`,",
        )
    };
    let directory = scratch("radio-refused");
    let path = bluetooth_config(&directory, tables);
    for command in ["validate", "run"] {
        let output = if command == "validate" {
            run(matter_rs().arg("validate").arg(&path))
        } else {
            run(matter_rs().arg("--config").arg(&path).arg("run"))
        };
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        assert!(describe(&output).contains(named), "{}", describe(&output));
    }
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature for lent radios the table is accepted together with the management
/// API that carries their connections, the default network too, and refused without the
/// API, which it names.
#[cfg(feature = "ble-proxy")]
#[test]
fn lent_radios_are_accepted_with_the_feature() {
    let directory = scratch("lent-radios-accepted");
    let tables = "[bluetooth.proxy]\nurl = \"wss://matter.example.net\"\n\n[controller.wifi]\n\
                  ssid = \"home\"\npassword = \"a-password-in-the-file\"\n";
    let path = bluetooth_config(&directory, tables);
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        describe(&output).contains("[management]"),
        "{}",
        describe(&output)
    );

    let text_of_file = fs::read_to_string(&path).expect("read the configuration");
    fs::write(
        &path,
        format!("{text_of_file}\n[management]\nenabled = true\nlisten = \"127.0.0.1:0\"\n"),
    )
    .expect("write the configuration");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        !describe(&output).contains("a-password-in-the-file"),
        "{}",
        describe(&output)
    );
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "ble-proxy"), "{listed}");
    let help = text(&run(matter_rs().args(["nodes", "radio", "--help"])).stdout);
    for command in ["open", "close"] {
        assert!(help.contains(command), "{help}");
    }
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the section and the default network are accepted.
#[cfg(feature = "ble")]
#[test]
fn bluetooth_is_accepted_with_the_feature() {
    let directory = scratch("bluetooth-accepted");
    let path = bluetooth_config(
        &directory,
        "[bluetooth]\nadapter = \"hci0\"\n\n[controller.wifi]\nssid = \"home\"\n\
         password = \"a-password-in-the-file\"\n",
    );
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        !describe(&output).contains("a-password-in-the-file"),
        "{}",
        describe(&output)
    );
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "ble"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
}

/// A build that has Bluetooth and cannot set up the Wi-Fi of its machine refuses the key by
/// the name of the feature, in `validate` and in `run`, and accepts a node that only
/// advertises, with the warning about what that leads to.
#[cfg(all(feature = "ble", not(feature = "host-wifi")))]
#[test]
fn the_wifi_of_the_machine_needs_the_feature() {
    let directory = scratch("host-wifi-refused");
    let path = bluetooth_config(
        &directory,
        "[bluetooth]\nadvertise = true\nhost_wifi = \"auto\"\n",
    );
    for command in ["validate", "run"] {
        let output = if command == "validate" {
            run(matter_rs().arg("validate").arg(&path))
        } else {
            run(matter_rs().arg("--config").arg(&path).arg("run"))
        };
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let shown = describe(&output);
        assert!(
            shown.contains("needs the Cargo feature `host-wifi`"),
            "{command}: {shown}"
        );
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(!listed.lines().any(|line| line == "host-wifi"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
    let directory = scratch("host-wifi-unasked");
    let path = bluetooth_config(&directory, "[bluetooth]\nadvertise = true\n");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        describe(&output).contains("`bluetooth.advertise` without `bluetooth.host_wifi`"),
        "{}",
        describe(&output)
    );
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the key is accepted without a word, the build says that it has the
/// feature, and a node that advertises without it is warned.
#[cfg(feature = "host-wifi")]
#[test]
fn the_wifi_of_the_machine_is_accepted_with_the_feature() {
    for backend in ["auto", "network-manager", "wpa-supplicant"] {
        let directory = scratch(&format!("host-wifi-{backend}"));
        let path = bluetooth_config(
            &directory,
            &format!("[bluetooth]\nadvertise = true\nhost_wifi = \"{backend}\"\n"),
        );
        let output = run(matter_rs().arg("validate").arg(&path));
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        assert!(
            describe(&output).contains("valid, 0 warnings"),
            "{backend}: {}",
            describe(&output)
        );
        let _ = fs::remove_dir_all(&directory);
    }
    let directory = scratch("host-wifi-left-out");
    let path = bluetooth_config(&directory, "[bluetooth]\nadvertise = true\n");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let shown = describe(&output);
    assert!(
        shown.contains("`bluetooth.advertise` without `bluetooth.host_wifi`"),
        "{shown}"
    );
    assert!(shown.contains("gives up"), "{shown}");
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "host-wifi"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
}

/// A build without Thread networks refuses the section with the name of the feature, keeps
/// the name of the command, which answers the same, and has no option that names a Thread
/// network.
#[cfg(not(feature = "thread"))]
#[test]
fn thread_networks_need_the_feature() {
    let directory = scratch("thread-refused");
    let path = controller_mode_config(&directory);
    let text_of = fs::read_to_string(&path).expect("read the configuration");
    fs::write(&path, format!("{text_of}\n[thread]\n")).expect("write the configuration");
    // A build without the controller refuses the mode first; the section is refused by
    // every build without the feature.
    #[cfg(feature = "role-controller")]
    for command in ["validate", "run"] {
        let output = if command == "validate" {
            run(matter_rs().arg("validate").arg(&path))
        } else {
            run(matter_rs().arg("--config").arg(&path).arg("run"))
        };
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        assert!(
            describe(&output).contains("the `[thread]` section needs the Cargo feature `thread`"),
            "{command}: {}",
            describe(&output)
        );
    }
    for arguments in [
        &["thread"][..],
        &["thread", "list"],
        &["thread", "--json", "show", "home"],
        &["thread", "import", "--file", "-"],
    ] {
        let output = run(matter_rs()
            .current_dir(&directory)
            .args(arguments)
            .stdin(std::process::Stdio::null()));
        assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
        assert!(
            text(&output.stderr).contains("this build keeps no Thread networks (feature `thread`)"),
            "{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{}", describe(&output));
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(!listed.lines().any(|line| line == "thread"), "{listed}");
    let help = text(&run(matter_rs().arg("--help")).stdout);
    assert!(!help.to_lowercase().contains("thread"), "{help}");
    #[cfg(all(feature = "role-controller", unix))]
    {
        let help = text(&run(matter_rs().args(["nodes", "commission", "--help"])).stdout);
        assert!(!help.contains("--thread-network"), "{help}");
    }
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the section is accepted, the build says that it has the feature, and
/// the command exists; what it does is in `service.rs`.
#[cfg(feature = "thread")]
#[test]
fn thread_networks_are_accepted_with_the_feature() {
    let directory = scratch("thread-accepted");
    let path = controller_mode_config(&directory);
    let text_of = fs::read_to_string(&path).expect("read the configuration");
    fs::write(&path, format!("{text_of}\n[thread]\n")).expect("write the configuration");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "thread"), "{listed}");
    let help = run(matter_rs().args(["thread", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let help = text(&help.stdout);
    for command in ["list", "show", "import", "forget", "default", "routers"] {
        assert!(help.contains(command), "{command}: {help}");
    }
    assert!(help.contains("never an argument"), "{help}");
    #[cfg(unix)]
    {
        let help = text(&run(matter_rs().args(["nodes", "commission", "--help"])).stdout);
        assert!(help.contains("--thread-network <NAME>"), "{help}");
    }
    let _ = fs::remove_dir_all(&directory);
}

/// The command for the groups of the controller is there with both features, and says what a
/// group is and what its members' states mean.
#[cfg(all(feature = "role-controller", feature = "groups"))]
#[test]
fn the_groups_command_is_in_a_build_with_groups() {
    let help = run(matter_rs().args(["groups", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let help = text(&help.stdout);
    for said in [
        "list",
        "show",
        "create",
        "change",
        "delete",
        "add",
        "remove",
        "on",
        "off",
        "toggle",
        "level",
        "`pending`",
        "`refused`",
        "new key",
        "/api/v1/controller/groups",
    ] {
        assert!(help.contains(said), "{said}: {help}");
    }
    // What is no group, no level and no name is refused before anything is asked.
    #[cfg(unix)]
    for arguments in [
        &["groups", "level", "1", "0"][..],
        &["groups", "level", "1", "255"],
        &["groups", "show", "0"],
        &["groups", "show", "a/b"],
        &["groups", "create", ""],
        &["groups", "create", "x", "--topic", "a#"],
        &["groups", "add", "1", "0x10"],
    ] {
        let output = run(matter_rs().args(arguments));
        assert_eq!(
            output.status.code(),
            Some(2),
            "{arguments:?}: {}",
            describe(&output)
        );
    }
}

/// A build without groups has nothing of the command.
#[cfg(not(all(feature = "role-controller", feature = "groups")))]
#[test]
fn a_build_without_groups_has_no_groups_command() {
    let output = run(matter_rs().args(["groups", "list"]));
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let help = text(&run(matter_rs().arg("--help")).stdout);
    assert!(!help.contains("groups  "), "{help}");
}

/// Where to look and which network to give are options of every build with the controller;
/// the password of the network is never one of them.
#[cfg(all(feature = "role-controller", unix))]
#[test]
fn the_command_line_has_no_argument_for_a_password() {
    for command in ["discover", "commission"] {
        let help = run(matter_rs().args(["nodes", command, "--help"]));
        assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
        let help = text(&help.stdout);
        assert!(help.contains("--over <WHERE>"), "{command}: {help}");
    }
    let help = text(&run(matter_rs().args(["nodes", "commission", "--help"])).stdout);
    assert!(help.contains("--wifi-ssid <NAME>"), "{help}");
    assert!(help.contains("--wifi-password-file <PATH>"), "{help}");
    let options: Vec<&str> = help
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("--"))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    for option in &options {
        assert!(
            !option.contains("password") || *option == "--wifi-password-file",
            "an option takes a password: {option}"
        );
        assert!(*option != "--code" && *option != "--passcode", "{option}");
    }

    let directory = scratch("bluetooth-usage");
    for (arguments, named) in [
        (
            &["nodes", "discover", "--over", "radio"][..],
            "`network`, `bluetooth` or `both`",
        ),
        (
            &["nodes", "commission", "--wifi-password-file", "x"],
            "--wifi-ssid",
        ),
        (
            &[
                "nodes",
                "commission",
                "--over",
                "network",
                "--wifi-ssid",
                "home",
            ],
            "with `--over network` no device is given one",
        ),
        (&["nodes", "commission", "--wifi-ssid", ""], "1 to 32 bytes"),
        (
            &[
                "nodes",
                "commission",
                "--wifi-ssid",
                "home",
                "--code-file",
                "-",
                "--wifi-password-file",
                "-",
            ],
            "cannot both come from standard input",
        ),
    ] {
        let output = run(matter_rs().current_dir(&directory).args(arguments));
        assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
        assert!(
            text(&output.stderr).contains(named),
            "{arguments:?}: {}",
            describe(&output)
        );
    }
    let _ = fs::remove_dir_all(&directory);
}

/// A build without the Thread radio refuses its table with the name of the feature, has none
/// of its commands and says nothing about it.
#[cfg(not(feature = "thread-radio"))]
#[test]
fn the_thread_radio_needs_the_feature() {
    let directory = scratch("thread-radio-refused");
    let path = controller_mode_config(&directory);
    let text_of = fs::read_to_string(&path).expect("read the configuration");
    fs::write(
        &path,
        format!("{text_of}\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n"),
    )
    .expect("write the configuration");
    #[cfg(feature = "role-controller")]
    {
        let output = run(matter_rs().arg("validate").arg(&path));
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        // A build without Thread networks refuses the section the table is in.
        let expected = if cfg!(feature = "thread") {
            "`[thread.radio]` needs the Cargo feature `thread-radio`"
        } else {
            "the `[thread]` section needs the Cargo feature `thread`"
        };
        assert!(
            describe(&output).contains(expected),
            "{}",
            describe(&output)
        );
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(
        !listed.lines().any(|line| line == "thread-radio"),
        "{listed}"
    );
    #[cfg(feature = "thread")]
    {
        let help = text(&run(matter_rs().args(["thread", "--help"])).stdout);
        assert!(help.contains("has no Thread radio"), "{help}");
        for word in ["thread-radio", "[thread.radio]", "matter-rs-otbr"] {
            assert!(!help.contains(word), "{word}: {help}");
        }
        for command in ["radio", "form", "join", "leave", "agent"] {
            let output = run(matter_rs()
                .current_dir(&directory)
                .args(["thread", command])
                .stdin(std::process::Stdio::null()));
            assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
            assert!(output.stdout.is_empty(), "{}", describe(&output));
        }
    }
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the table is accepted, the build says that it has the feature, and the
/// commands exist; what they do is in the tests of the controller.
#[cfg(feature = "thread-radio")]
#[test]
fn the_thread_radio_is_accepted_with_the_feature() {
    let directory = scratch("thread-radio-accepted");
    let path = controller_mode_config(&directory);
    let text_of = fs::read_to_string(&path).expect("read the configuration");
    fs::write(
        &path,
        format!("{text_of}\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n"),
    )
    .expect("write the configuration");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(
        listed.lines().any(|line| line == "thread-radio"),
        "{listed}"
    );
    let help = run(matter_rs().args(["thread", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let help = text(&help.stdout);
    for command in ["radio", "form", "join", "leave", "agent"] {
        assert!(help.contains(command), "{command}: {help}");
    }
    assert!(help.contains("Nothing is formed by itself"), "{help}");
    let _ = fs::remove_dir_all(&directory);
}

/// The command the unit of the border router agent runs: it turns the table into the
/// arguments of the agent and becomes the agent, and what is missing has its exit code.
#[cfg(all(feature = "thread-radio", unix))]
#[test]
fn the_agent_is_started_with_what_the_table_says() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = scratch("thread-agent");
    let config = directory.join("config.toml");
    // A device node every machine has stands for the radio.
    let table = "[thread.radio]\ndevice = \"/dev/null\"\nbaudrate = 115200\n\
                 backbone = \"lo\"\nforwarding = false\n";
    fs::write(&config, table).expect("write the configuration");
    let said = directory.join("said");
    let agent = directory.join("agent");
    fs::write(
        &agent,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
            said.display()
        ),
    )
    .expect("write the agent");
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).expect("make it a program");
    let command = |config: &Path, agent: &Path| {
        let mut command = matter_rs();
        command
            .arg("--config")
            .arg(config)
            .args(["thread", "agent", "--agent"])
            .arg(agent)
            .stdin(std::process::Stdio::null());
        command
    };
    let arguments = "-I\nwpan0\n-B\nlo\nspinel+hdlc+uart:///dev/null?uart-baudrate=115200\n";

    // Printed, nothing is started.
    let output = run(command(&config, &agent).arg("--print"));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(
        text(&output.stdout),
        format!("{}\n{arguments}", agent.display())
    );
    assert!(!said.exists());

    // Started: the command becomes the agent, so the exit code is the agent's.
    let output = run(&mut command(&config, &agent));
    assert_eq!(output.status.code(), Some(7), "{}", describe(&output));
    assert_eq!(fs::read_to_string(&said).expect("the agent ran"), arguments);

    // The agent is not installed.
    let output = run(&mut command(&config, &directory.join("no-agent")));
    assert_eq!(output.status.code(), Some(69), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("is not installed"),
        "{}",
        describe(&output)
    );

    // The radio is not plugged in.
    fs::write(
        &config,
        "[thread.radio]\ndevice = \"/dev/no-such-radio\"\nbackbone = \"lo\"\n",
    )
    .expect("write the configuration");
    let output = run(&mut command(&config, &agent));
    assert_eq!(output.status.code(), Some(66), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("plugged in"),
        "{}",
        describe(&output)
    );

    // No radio is configured, and a file that is not there.
    fs::write(&config, "mode = \"controller\"\n").expect("write the configuration");
    for config in [config.clone(), directory.join("no-config.toml")] {
        let output = run(&mut command(&config, &agent));
        assert_eq!(output.status.code(), Some(78), "{}", describe(&output));
    }
    let _ = fs::remove_dir_all(&directory);
}

/// A build without Bluetooth has nothing of the command that prepares `BlueZ` but the answer
/// which feature is missing.
#[cfg(not(feature = "ble"))]
#[test]
fn the_bluetooth_command_needs_the_feature() {
    for arguments in [
        &["bluetooth"][..],
        &["bluetooth", "show"],
        &["bluetooth", "setup", "--dry-run"],
    ] {
        let output = run(matter_rs()
            .args(arguments)
            .stdin(std::process::Stdio::null()));
        assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
        assert!(
            text(&output.stderr).contains("this build has no Bluetooth (feature `ble`)"),
            "{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{}", describe(&output));
    }
    let help = text(&run(matter_rs().arg("--help")).stdout);
    assert!(!help.contains("bluetooth"), "{help}");
}

/// With the feature the command is there. What it does is tested beside its code, on files of
/// the tests: here the file would be the one of the machine, so nothing but the help is run.
#[cfg(feature = "ble")]
#[test]
fn the_bluetooth_command_explains_itself_with_the_feature() {
    let help = |arguments: &[&str]| {
        let output = run(matter_rs().args(arguments));
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        text(&output.stdout)
    };
    assert!(help(&["--help"]).contains("bluetooth"));
    let about = help(&["bluetooth", "--help"]);
    for part in [
        "ReverseServiceDiscovery = false",
        "ConnectionSupervisionTimeout = 400",
        "/etc/bluetooth/main.conf",
        "disconnects",
        "Exit codes",
    ] {
        assert!(about.contains(part), "{part} is not in {about}");
    }
    for command in ["setup", "undo"] {
        let options = help(&["bluetooth", command, "--help"]);
        assert!(
            options.contains("--yes") && options.contains("--dry-run"),
            "{options}"
        );
    }
    let output = run(matter_rs().args(["bluetooth", "show", "--yes"]));
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
}

/// A starter configuration with a `[self_update]` section of these lines.
fn self_update_config(directory: &Path, lines: &str) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().args(["init", "--force", "--output"]).arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let text = fs::read_to_string(&path).expect("read the starter configuration");
    fs::write(&path, format!("{text}\n[self_update]\n{lines}\n")).expect("write the configuration");
    path
}

/// A build that cannot take updates of itself refuses to be told to, with the name of the
/// feature, and keeps the name of the command, which answers the same. A section that
/// switches nothing on is read like everywhere.
#[cfg(not(feature = "self-update"))]
#[test]
fn updates_of_the_service_and_their_command_need_the_feature() {
    let directory = scratch("self-update-refused");
    let path = self_update_config(&directory, "enabled = true");
    for command in ["validate", "run"] {
        let output = if command == "validate" {
            run(matter_rs().arg("validate").arg(&path))
        } else {
            run(matter_rs().arg("--config").arg(&path).arg("run"))
        };
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("`self_update.enabled = true`") && stderr.contains("`self-update`"),
            "{command}: {}",
            describe(&output)
        );
    }
    let off = self_update_config(&directory, "enabled = false\nconfirm = \"local\"");
    let output = run(matter_rs().arg("validate").arg(&off));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));

    for arguments in [
        &["self-update"][..],
        &["self-update", "status"],
        &["self-update", "--json", "install", "1.2.3"],
    ] {
        let output = run(matter_rs().current_dir(&directory).args(arguments));
        assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
        assert!(
            text(&output.stderr)
                .contains("this build takes no updates of itself (feature `self-update`)"),
            "{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{}", describe(&output));
    }
    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(!listed.contains("self-update"), "{listed}");
    let _ = fs::remove_dir_all(&directory);
}

/// With the feature the section is accepted and the command exists; what they do with a
/// running service is in `self_update.rs`.
#[cfg(feature = "self-update")]
#[test]
fn updates_of_the_service_are_accepted_with_the_feature() {
    let directory = scratch("self-update-accepted");
    let path = self_update_config(&directory, "enabled = true\nconfirm = \"local\"");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));

    // Starting over MQTT is a switch that is read and does nothing yet: said, not hidden.
    let path = self_update_config(&directory, "enabled = true\nmqtt_start = true");
    let output = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("`self_update.mqtt_start` has no effect yet"),
        "{}",
        describe(&output)
    );
    // What is no such setting is refused.
    for lines in [
        "confirm = \"nobody\"",
        "max_image_size = 0",
        "install = true",
    ] {
        let path = self_update_config(&directory, lines);
        let output = run(matter_rs().arg("validate").arg(&path));
        assert_eq!(
            output.status.code(),
            Some(1),
            "{lines}: {}",
            describe(&output)
        );
    }

    let listed = text(&run(matter_rs().arg("features")).stdout);
    assert!(listed.lines().any(|line| line == "self-update"), "{listed}");
    let help = run(matter_rs().args(["self-update", "--help"]));
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let help = text(&help.stdout);
    for part in [
        "status",
        "check",
        "allow",
        "install",
        "cancel",
        "Exit codes",
    ] {
        assert!(help.contains(part), "{part}: {help}");
    }
    let _ = fs::remove_dir_all(&directory);
}
