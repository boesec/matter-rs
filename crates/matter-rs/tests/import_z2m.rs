//! `matter-rs mqtt import-z2m` from the command line, against an in-process broker that retains
//! an invented `Zigbee2MQTT` device list: the devices file is written and the configuration
//! that includes it is valid, a second run changes nothing, and a hand-edited file only grows.
//!
//! A build without the feature `z2m-import` refuses the command; that half is in
//! `optional_features.rs`.

#![cfg(feature = "z2m-import")]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::broker::{start_broker, try_start_broker};
use common::workspace_root;
use rumqttc::{Client, Event, Incoming, MqttOptions, QoS};

const BINARY: &str = env!("CARGO_BIN_EXE_matter-rs");
const WAIT: Duration = Duration::from_secs(10);

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-import-{}-{name}", std::process::id()));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove an old scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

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

/// The invented device list the importer's own tests use.
fn fixture() -> Vec<u8> {
    fs::read(workspace_root().join("crates/adapter-mqtt/tests/fixtures/z2m/devices.json"))
        .expect("read the device list fixture")
}

/// The helper never hands out a broker whose port another broker holds: tests running in
/// parallel would share a broker and see each other's retained device lists.
#[test]
fn the_helper_refuses_a_broker_that_lost_its_port() {
    let taken = start_broker();
    assert_eq!(try_start_broker(taken, Instant::now() + WAIT), None);
    assert_ne!(start_broker(), taken);
}

/// Plays `Zigbee2MQTT`: publishes `payload` retained on `topic` and returns once the broker has
/// acknowledged it.
fn retain(port: u16, topic: &str, payload: Vec<u8>) {
    let mut options = MqttOptions::new("zigbee2mqtt", "127.0.0.1", port);
    options.set_keep_alive(Duration::from_secs(5));
    options.set_max_packet_size(1024 * 1024, 1024 * 1024);
    let (client, mut connection) = Client::new(options, 16);
    let (acknowledged_tx, acknowledged) = mpsc::channel();
    thread::spawn(move || {
        for event in connection.iter() {
            match event {
                Ok(Event::Incoming(Incoming::PubAck(_))) => {
                    let _ = acknowledged_tx.send(());
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
    client
        .publish(topic, QoS::AtLeastOnce, true, payload)
        .expect("queue the device list");
    acknowledged
        .recv_timeout(WAIT)
        .expect("the broker acknowledges the retained device list");
    client.disconnect().expect("disconnect");
}

/// A starter configuration with an MQTT adapter on the broker at `port`; `head` goes before the
/// first section.
fn config(directory: &Path, port: u16, head: &str) -> PathBuf {
    let path = directory.join("config.toml");
    let output = run(matter_rs().arg("init").arg("--output").arg(&path));
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let starter = fs::read_to_string(&path).expect("read the starter configuration");
    let text = format!(
        "{head}{starter}\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:{port}\"\n"
    );
    fs::write(&path, text).expect("write the configuration");
    path
}

fn import(config: &Path) -> Command {
    let mut command = matter_rs();
    command
        .arg("--config")
        .arg(config)
        .args(["mqtt", "import-z2m"]);
    command
}

#[test]
fn import_writes_the_devices_file_the_configuration_includes() {
    let directory = scratch("first");
    let port = start_broker();
    retain(port, "zigbee2mqtt/bridge/devices", fixture());
    // The configuration names the file before it exists; the first import creates it, next to
    // the configuration file.
    let path = config(&directory, port, "devices_file = \"devices.toml\"\n\n");
    let devices = directory.join("devices.toml");

    let output = import(&path).output().expect("run the import");
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = text(&output.stdout);
    let written = fs::read_to_string(&devices).expect("the devices file is written");

    // Every supported kind arrives, each table with a comment that says what was mapped.
    for kind in [
        "on-off-light",
        "dimmable-light",
        "color-temperature-light",
        "extended-color-light",
        "on-off-plug-in-unit",
        "contact-sensor",
        "occupancy-sensor",
        "temperature-sensor",
        "humidity-sensor",
        "pressure-sensor",
        "light-sensor",
        "thermostat",
    ] {
        assert!(
            written.contains(&format!("kind = \"{kind}\"")),
            "no device of kind {kind}:\n{written}"
        );
    }
    assert!(
        written.contains("[devices.z2m-0x0000000000000a01]"),
        "{written}"
    );
    assert!(written.contains("\n# "), "{written}");
    assert!(written.contains("adapter = \"home\""), "{written}");

    // What cannot be mapped is not written, and listed with its reason.
    assert!(stdout.contains("Added ("), "{stdout}");
    assert!(stdout.contains("Not imported ("), "{stdout}");
    for unsupported in ["cover", "lock"] {
        assert!(stdout.contains(unsupported), "{unsupported}: {stdout}");
        assert!(
            !written.contains(&format!("kind = \"{unsupported}\"")),
            "{written}"
        );
    }
    assert!(stdout.contains("Wrote "), "{stdout}");
    assert!(
        !stdout.contains("does not include this file"),
        "the configuration includes the file: {stdout}"
    );
    // The devices read the availability topics of Zigbee2MQTT, so nothing asks the owner to
    // publish an mqtt-smarthome `connected` item for it.
    assert!(!stdout.contains("zigbee2mqtt/connected"), "{stdout}");
    assert!(stdout.contains("zigbee2mqtt/bridge/state"), "{stdout}");
    assert!(
        written.contains(
            "source_availability = { topic = \"zigbee2mqtt/bridge/state\", path = \"/state\", \
             map = { offline = false, online = true } }"
        ),
        "{written}"
    );
    assert!(
        written.contains("availability = { topic = \"zigbee2mqtt/"),
        "{written}"
    );
    // No bridge information was retained: both levels are written, with a clear warning.
    assert!(
        stdout.contains("warning: the import could not read"),
        "{stdout}"
    );
    assert!(stdout.contains("stay unreachable"), "{stdout}");

    // The configuration with the imported devices is valid.
    let validate = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(validate.status.code(), Some(0), "{}", describe(&validate));

    // A second import has nothing to add and leaves the file as it is.
    let again = import(&path).output().expect("run the import again");
    assert_eq!(again.status.code(), Some(0), "{}", describe(&again));
    let stdout = text(&again.stdout);
    assert!(stdout.contains("is unchanged"), "{stdout}");
    assert!(!stdout.contains("Added ("), "{stdout}");
    assert_eq!(
        fs::read_to_string(&devices).expect("read the devices file"),
        written
    );
    let _ = fs::remove_dir_all(&directory);
}

/// `--layout split` writes `layout = "split"` into the tables of devices with several parts,
/// and the configuration that includes them is valid.
#[test]
fn import_with_the_split_layout_writes_the_layout_the_configuration_accepts() {
    let directory = scratch("split");
    let port = start_broker();
    retain(port, "zigbee2mqtt/bridge/devices", fixture());
    let path = config(&directory, port, "devices_file = \"devices.toml\"\n\n");
    let output = import(&path)
        .args(["--layout", "split"])
        .output()
        .expect("run the import");
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let written = fs::read_to_string(directory.join("devices.toml")).expect("the file is written");
    let parts = written.matches("\nparts = [").count();
    assert!(parts > 0, "{written}");
    assert_eq!(
        written.matches("\nlayout = \"split\"\n").count(),
        parts,
        "{written}"
    );
    let validate = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(validate.status.code(), Some(0), "{}", describe(&validate));
    assert!(
        text(&validate.stdout).contains("valid, 0 warnings"),
        "{}",
        describe(&validate)
    );

    // Anything but the two layouts is wrong usage.
    let wrong = import(&path)
        .args(["--layout", "separate"])
        .output()
        .expect("run the import");
    assert_eq!(wrong.status.code(), Some(2), "{}", describe(&wrong));
    let _ = fs::remove_dir_all(&directory);
}

fn bridge_info(name: &str) -> Vec<u8> {
    fs::read(workspace_root().join(format!(
        "crates/adapter-mqtt/tests/fixtures/z2m/{name}.json"
    )))
    .expect("read the bridge information fixture")
}

/// Imports the device list with the retained bridge information `info` (none when `None`) and
/// returns what the run printed and the devices file it wrote.
fn import_with(name: &str, info: Option<&str>) -> (String, String) {
    let directory = scratch(name);
    let port = start_broker();
    retain(port, "zigbee2mqtt/bridge/devices", fixture());
    if let Some(info) = info {
        retain(port, "zigbee2mqtt/bridge/info", bridge_info(info));
    }
    let path = config(&directory, port, "devices_file = \"devices.toml\"\n\n");
    let output = import(&path).output().expect("run the import");
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let written = fs::read_to_string(directory.join("devices.toml")).expect("the file is written");
    let _ = fs::remove_dir_all(&directory);
    (text(&output.stdout), written)
}

#[test]
fn import_with_availability_on_writes_both_levels_without_a_warning() {
    let (stdout, written) = import_with("info-on", Some("bridge-info-enabled"));
    assert!(
        stdout.contains("its availability feature is on"),
        "{stdout}"
    );
    assert!(!stdout.contains("warning"), "{stdout}");
    assert!(written.contains("\navailability = { topic = "), "{written}");
    assert!(written.contains("\nsource_availability = "), "{written}");
}

#[test]
fn import_with_availability_off_writes_the_instance_level_only() {
    let (stdout, written) = import_with("info-off", Some("bridge-info-disabled"));
    assert!(stdout.contains("availability feature is off"), "{stdout}");
    assert!(!stdout.contains("warning"), "{stdout}");
    assert!(written.contains("\nsource_availability = "), "{written}");
    assert!(!written.contains("\navailability = "), "{written}");
    assert!(
        written.contains("availability feature was off"),
        "{written}"
    );
}

#[test]
fn import_with_information_that_does_not_say_warns_and_writes_both_levels() {
    let (stdout, written) = import_with("info-unknown", Some("bridge-info-unknown"));
    assert!(
        stdout.contains("warning: the import could not read"),
        "{stdout}"
    );
    assert!(written.contains("\navailability = { topic = "), "{written}");
}

/// Imports the invented list of covers with the retained bridge information `info` (none when
/// `None`) and returns the devices file the run wrote.
fn import_covers(name: &str, info: Option<&str>) -> String {
    let directory = scratch(name);
    let port = start_broker();
    let covers =
        fs::read(workspace_root().join("crates/adapter-mqtt/tests/fixtures/z2m/covers.json"))
            .expect("read the covers fixture");
    retain(port, "zigbee2mqtt/bridge/devices", covers);
    if let Some(info) = info {
        retain(port, "zigbee2mqtt/bridge/info", bridge_info(info));
    }
    let path = config(&directory, port, "devices_file = \"devices.toml\"\n\n");
    let output = import(&path).output().expect("run the import");
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let written = fs::read_to_string(directory.join("devices.toml")).expect("the file is written");
    let _ = fs::remove_dir_all(&directory);
    written
}

/// What the file says about the device with `address`: its comment, with the wrapped lines
/// joined, and its table, up to the comment of the next device.
fn section(written: &str, address: &str) -> String {
    let start = written
        .lines()
        .position(|line| line.starts_with("# ") && line.contains(&format!("({address})")))
        .unwrap_or_else(|| panic!("no device {address} in the file:\n{written}"));
    let lines: Vec<&str> = written
        .lines()
        .skip(start)
        .enumerate()
        .take_while(|(index, line)| {
            *index == 0 || !(line.starts_with("# ") && line.contains("(0x"))
        })
        .map(|(_, line)| line)
        .collect();
    lines.join("\n").replace("\n# ", " ")
}

const SHUTTER: &str = "0x0000000000000b01";
const INVERTED_BLIND: &str = "0x0000000000000b04";

#[test]
fn import_reads_the_direction_of_a_cover_from_the_bridge_information() {
    let written = import_covers("covers-info", Some("bridge-info-covers"));

    // `invert_cover` is set for this blind: it counts 0 as open, as Matter does, so its
    // positions are taken as they are.
    let inverted = section(&written, INVERTED_BLIND);
    assert!(
        inverted.contains("`invert_cover` option is set in Zigbee2MQTT: 0 is open"),
        "{inverted}"
    );
    assert!(inverted.contains("scale = [0, 100]"), "{inverted}");
    assert!(!inverted.contains("invert = true\n"), "{inverted}");
    assert!(!inverted.contains("invert = true }"), "{inverted}");

    // The shutter is listed without the option, so it has the default: 100 is open, and the
    // mapping reverses it.
    let shutter = section(&written, SHUTTER);
    assert!(
        shutter.contains("`invert_cover` option is not set in Zigbee2MQTT: 100 is open"),
        "{shutter}"
    );
    assert!(shutter.contains("invert = true"), "{shutter}");
}

#[test]
fn import_without_bridge_information_assumes_the_default_direction_and_says_so() {
    let written = import_covers("covers-no-info", None);
    for address in [SHUTTER, INVERTED_BLIND] {
        let cover = section(&written, address);
        assert!(
            cover.contains("could not read the cover's `invert_cover` option and assumes"),
            "{cover}"
        );
        assert!(cover.contains("invert = true"), "{cover}");
        assert!(!cover.contains("option is set in Zigbee2MQTT"), "{cover}");
    }
}

#[test]
fn import_writes_thermostats_the_service_accepts() {
    let directory = scratch("climates");
    let port = start_broker();
    let climates =
        fs::read(workspace_root().join("crates/adapter-mqtt/tests/fixtures/z2m/climates.json"))
            .expect("read the climates fixture");
    retain(port, "zigbee2mqtt/bridge/devices", climates);
    let path = config(&directory, port, "devices_file = \"devices.toml\"\n\n");

    let output = import(&path).output().expect("run the import");
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = text(&output.stdout);
    let written = fs::read_to_string(directory.join("devices.toml")).expect("the file is written");

    // The radiator valve heats: its setpoint in hundredths of a degree, with the limits of
    // the exposed range.
    let valve = section(&written, "0x0000000000000c01");
    for expected in [
        "kind = \"thermostat\"",
        "path = \"/current_heating_setpoint\"\nfactor = 100",
        "mapping.items.heating-setpoint-min]\nvalue = 500",
        "mapping.items.heating-setpoint-max]\nvalue = 3500",
        "map = { \"heat\" = \"heat\", \"off\" = \"off\" }",
    ] {
        assert!(valve.contains(expected), "missing {expected:?} in\n{valve}");
    }
    assert!(!valve.contains("cooling-setpoint"), "{valve}");
    // The thermostat with an auto mode reads its dead band from the device.
    let office = section(&written, "0x0000000000000c03");
    assert!(
        office.contains("path = \"/min_setpoint_deadband\"\nfactor = 10"),
        "{office}"
    );
    // What is no thermostat is reported with its reason and not written.
    assert!(stdout.contains("Added (5):"), "{stdout}");
    assert!(stdout.contains("Not imported (4):"), "{stdout}");
    assert!(
        stdout.contains("it exposes no setpoint") && stdout.contains("no `local_temperature`"),
        "{stdout}"
    );
    assert!(!written.contains("0x0000000000000c06"), "{written}");

    // The file is a configuration the service takes.
    let validate = run(matter_rs().arg("validate").arg(&path));
    assert_eq!(validate.status.code(), Some(0), "{}", describe(&validate));
    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn reimport_appends_and_keeps_a_hand_edited_file_byte_for_byte() {
    let directory = scratch("reimport");
    let port = start_broker();
    retain(port, "z2m/bridge/devices", fixture());
    let path = config(&directory, port, "");
    let devices = directory.join("lists").join("zigbee.toml");

    // The first import, into a file the configuration does not include yet.
    let first = import(&path)
        .args(["--base-topic", "z2m", "--output"])
        .arg(&devices)
        .output()
        .expect("run the import");
    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));
    assert!(
        text(&first.stdout).contains("does not include this file"),
        "{}",
        describe(&first)
    );
    let written = fs::read_to_string(&devices).expect("the devices file is written");
    assert!(written.contains("source = \"z2m/"), "{written}");

    // The owner edits it: a comment of their own, another name, odd spacing, and one imported
    // table removed.
    let removed = "[devices.z2m-0x0000000000000a01]";
    let start = written.find(removed).expect("the table is in the file");
    let comment_start = written[..start].rfind("\n\n").map_or(0, |at| at + 1);
    let end = written[start..]
        .find("\n\n#")
        .map_or(written.len(), |at| start + at + 1);
    let mut edited = String::from("# My Zigbee devices.   Do not reorder!\n\n");
    edited.push_str(&written[..comment_start]);
    edited.push_str(&written[end..]);
    let edited = edited.replacen("name = \"", "name    =   \"Mine: ", 1);
    assert!(!edited.contains(removed), "{edited}");
    fs::write(&devices, &edited).expect("write the edited file");

    let second = import(&path)
        .args(["--base-topic", "z2m", "--output"])
        .arg(&devices)
        .output()
        .expect("run the import again");
    assert_eq!(second.status.code(), Some(0), "{}", describe(&second));
    let stdout = text(&second.stdout);
    assert!(stdout.contains("Added (1)"), "{stdout}");
    assert!(stdout.contains("Appended 1 device to "), "{stdout}");

    let after = fs::read_to_string(&devices).expect("read the devices file");
    assert!(
        after.starts_with(&edited),
        "what was in the file is byte for byte what it was"
    );
    assert!(after[edited.len()..].contains(removed), "{after}");
    assert_eq!(after.matches(removed).count(), 1);
    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn import_fails_clearly_without_a_device_list_or_an_adapter() {
    let directory = scratch("failures");
    let port = start_broker();
    let path = config(&directory, port, "");

    // Nothing is retained on the topic.
    let output = import(&path)
        .args(["--timeout", "1"])
        .output()
        .expect("run the import");
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("zigbee2mqtt/bridge/devices"),
        "{}",
        describe(&output)
    );
    assert!(!directory.join("devices.toml").exists());

    // A base topic of more than one level, and an adapter the configuration does not have.
    for arguments in [["--base-topic", "a/b"], ["--adapter", "other"]] {
        let output = import(&path).args(arguments).output().expect("run");
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        assert!(
            text(&output.stderr).contains("error:"),
            "{}",
            describe(&output)
        );
    }

    // A payload that is no device list.
    retain(
        port,
        "zigbee2mqtt/bridge/devices",
        b"{\"no\": \"list\"}".to_vec(),
    );
    let output = import(&path).output().expect("run the import");
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("is no device list of Zigbee2MQTT"),
        "{}",
        describe(&output)
    );
    assert!(!directory.join("devices.toml").exists());
    let _ = fs::remove_dir_all(&directory);
}
