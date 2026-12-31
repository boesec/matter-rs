//! The ecosystems of a running service: the management API and the command line list the same
//! ones and take the bridge out of one, in bridge and in controller mode.
//!
//! The service is the real binary; the ecosystems are controllers of the engine in this process.
//! They meet over the network of this machine.

#![cfg(all(unix, feature = "role-controller", feature = "mgmt-api"))]

mod common;

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::ecosystem::{Ecosystem, Named, STEP, interface};
use matter_rs_engine::Secret;
use serde_json::{Value, json};

const TOKEN: &str = "fabrics-management-token-0123456789";
const PASSCODE: u32 = 73_914_826;

fn matter_rs() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_matter-rs"));
    command
        .env_remove("MATTER_RS_CONFIG")
        .env_remove("RUST_LOG");
    command
}

struct Service {
    child: Child,
    directory: PathBuf,
}

impl Service {
    fn start(directory: &Path, mode: &str) -> Self {
        let interface =
            interface().map_or_else(String::new, |name| format!("interface = \"{name}\"\n"));
        let discriminator = 0x0F00 + std::process::id() % 0x100;
        let config = directory.join("config.toml");
        let controller = if mode == "controller" {
            "[controller.attestation.dcl]\nenabled = false\n"
        } else {
            ""
        };
        fs::write(
            &config,
            format!(
                "mode = \"{mode}\"\n[node]\npasscode = {PASSCODE}\n\
                 discriminator = {discriminator}\n[network]\n{interface}port = 0\n\
                 [state]\ndir = \"state\"\n[log]\nlevel = \"debug\"\n[bridge]\n\
                 [management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n\
                 {controller}"
            ),
        )
        .expect("write the configuration");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("set the mode");
        let log = fs::File::create(directory.join("log")).expect("create the log");
        let child = matter_rs()
            .args(["run", "--config"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start the service");
        let service = Self {
            child,
            directory: directory.to_owned(),
        };
        service.wait_for("node is running");
        service
    }

    fn log(&self) -> String {
        fs::read_to_string(self.directory.join("log")).unwrap_or_default()
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + STEP;
        while !self.log().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in the log:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn address(&self) -> SocketAddr {
        self.log()
            .lines()
            .filter(|line| line.contains("management API listening"))
            .flat_map(str::split_whitespace)
            .find_map(|word| word.strip_prefix("address=")?.parse().ok())
            .expect("the address is logged")
    }

    /// One request with the token: the status code and the JSON body.
    fn http(&self, method: &str, path: &str) -> (u16, Value) {
        let mut stream = TcpStream::connect(self.address()).expect("connect");
        stream.set_read_timeout(Some(STEP)).expect("a timeout");
        write!(
            stream,
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {TOKEN}\r\nContent-Length: 0\r\n\r\n"
        )
        .expect("send the request");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("read the answer");
        let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
        let status = head.split(' ').nth(1).and_then(|code| code.parse().ok());
        (
            status.expect("a status code"),
            serde_json::from_str(body).expect("a JSON body"),
        )
    }

    /// Runs `matter-rs fabrics` without a terminal: the exit code, the standard output and the
    /// standard error.
    fn fabrics(&self, arguments: &[&str]) -> (Option<i32>, String, String) {
        let output = matter_rs()
            .args(["fabrics", "--state-dir"])
            .arg(self.directory.join("state"))
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run matter-rs fabrics");
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("UTF-8"),
            String::from_utf8(output.stderr).expect("UTF-8"),
        )
    }

    /// The list, which both routes give alike.
    fn list(&self) -> Vec<Value> {
        let (status, by_api) = self.http("GET", "/pairing/fabrics");
        assert_eq!(status, 200, "{by_api}");
        let (code, by_command, _) = self.fabrics(&["list", "--json"]);
        assert_eq!(code, Some(0), "{by_command}");
        assert_eq!(
            serde_json::from_str::<Value>(&by_command).expect("JSON"),
            by_api
        );
        by_api["fabrics"].as_array().expect("a list").clone()
    }

    fn wait_for_window(&self, open: bool) {
        let deadline = Instant::now() + STEP;
        while self.http("GET", "/pairing").1["window_open"] != json!(open) {
            assert!(Instant::now() < deadline, "the window is not {open}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The error code of a refused command and that it is said to people as well.
fn refused((code, out, error): (Option<i32>, String, String)) -> String {
    assert_eq!(code, Some(1), "{out}{error}");
    assert!(error.starts_with("error: "), "{error}");
    let answer: Value = serde_json::from_str(&out).expect("JSON");
    answer["error"]["code"].as_str().expect("a code").to_owned()
}

fn both_routes_in(mode: &str) {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-fabrics-{mode}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("create the scratch directory");
    let service = Service::start(&directory, mode);
    let own = usize::from(mode == "controller");
    if own == 1 {
        service.wait_for("control socket listening");
    }
    assert_eq!(service.list().len(), own);

    let (_, code) = service.http("GET", "/pairing/code");
    let qr = code["qr_payload"].as_str().expect("a payload").to_owned();
    let first = Ecosystem::start(Named {
        vendor_id: 0x6006,
        fabric_id: 0x11AA,
        label: "first",
        discriminator: 0x0D04,
    });
    let second = Ecosystem::start(Named {
        vendor_id: 0xFFF1,
        fabric_id: 0x22BB,
        label: "second",
        discriminator: 0x0D05,
    });
    first.commission(Secret::new(qr.clone()));
    service.wait_for_window(false);
    assert_eq!(service.http("POST", "/pairing/window").0, 200);
    second.commission(Secret::new(qr.clone()));

    let listed = service.list();
    assert_eq!(listed.len(), 2 + own, "{listed:?}");
    assert_eq!(listed[0]["vendor_id"], 0x6006);
    assert_eq!(listed[0]["vendor_name"], "Google");
    assert_eq!(listed[0]["fabric_id"], "00000000000011AA");
    assert_eq!(listed[0]["ours"], false);
    assert_eq!(listed[1]["vendor_name"], Value::Null);
    let [google, other] = [0, 1].map(|entry: usize| {
        listed[entry]["fabric_index"]
            .as_u64()
            .expect("an index")
            .to_string()
    });
    let (code, table, _) = service.fabrics(&["list"]);
    assert_eq!(code, Some(0));
    assert!(table.contains("24582 (Google)"), "{table}");

    // Refused on both routes, each with its own reason, and everything stays.
    let api = |path: &str| {
        let (status, answer) = service.http("DELETE", &format!("/pairing/fabrics/{path}"));
        (status, answer["error"].as_str().map(str::to_owned))
    };
    let error = |status: u16, code: &str| (status, Some(code.to_owned()));
    assert_eq!(api(&google), error(400, "confirmation_missing"));
    assert_eq!(
        api(&format!("{google}?vendor_id=24582")),
        error(400, "confirmation_missing")
    );
    assert_eq!(
        api(&format!("{google}?vendor_id=24582&fabric_id=22BB")),
        error(409, "fabric_changed")
    );
    assert_eq!(
        api("200?vendor_id=24582&fabric_id=11AA"),
        error(404, "unknown_fabric")
    );
    let command =
        |arguments: &[&str]| refused(service.fabrics(&[&["--json", "remove"], arguments].concat()));
    assert_eq!(command(&[&google]), "confirmation_missing");
    assert_eq!(command(&["200", "--yes"]), "unknown_fabric");
    assert_eq!(
        command(&[&google, "--fabric-id", "22BB", "--yes"]),
        "fabric_changed"
    );
    if own == 1 {
        let entry = &listed[2];
        assert_eq!(entry["ours"], true, "{entry}");
        assert_eq!(entry["fabric_index"], Value::Null);
        let id = entry["fabric_id"].as_str().expect("an id");
        let vendor = &entry["vendor_id"];
        // Whatever index it is asked for with: the engine's own numbering is not known here.
        for index in 1..=4 {
            assert_eq!(
                api(&format!("{index}?vendor_id={vendor}&fabric_id={id}")),
                error(409, "own_fabric")
            );
        }
        assert_eq!(command(&["200", "--fabric-id", id, "--yes"]), "own_fabric");
    }
    assert_eq!(service.list(), listed);

    // One by the command line, the last one by the API.
    let (code, said, _) = service.fabrics(&["remove", &google, "--yes"]);
    assert_eq!(code, Some(0));
    assert!(said.contains("24582 (Google)"), "{said}");
    assert_eq!(service.list(), listed[1..]);
    let (status, answer) = service.http(
        "DELETE",
        &format!("/pairing/fabrics/{other}?vendor_id=65521&fabric_id=22BB"),
    );
    assert_eq!((status, &answer["removed"]), (200, &listed[1]), "{answer}");
    assert_eq!(service.list(), listed[2..]);
    // In no ecosystem any more: the bridge waits for the next one by itself.
    service.wait_for_window(true);
    assert_eq!(service.http("GET", "/pairing").1["commissioned"], false);

    let log = service.log();
    for route in ["cli", "api"] {
        assert!(
            log.lines().any(|line| {
                line.contains("the node was removed from a fabric")
                    && line.contains(&format!("route=\"{route}\""))
            }),
            "{log}"
        );
    }
    let said = format!("{log}{listed:?}{table}{answer}");
    for secret in [&qr, TOKEN, &PASSCODE.to_string()] {
        assert!(!said.contains(secret), "a secret is in:\n{said}");
    }
    let state = directory.join("state");
    for file in ["fabrics.request", "fabrics.result"] {
        assert!(!state.join(file).exists(), "{file} is left behind");
    }

    first.stop();
    second.stop();
    drop(service);
    let _ = fs::remove_dir_all(&directory);
}

/// One mode after the other: at the same time two bridges with one pairing code would be found.
#[test]
fn both_routes_list_the_ecosystems_and_leave_them_in_both_modes() {
    both_routes_in("bridge");
    both_routes_in("controller");
}

#[test]
fn without_a_service_the_command_says_so() {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-fabrics-none-{}", std::process::id()));
    fs::create_dir_all(&directory).expect("create the scratch directory");
    let output = matter_rs()
        .args(["fabrics", "list", "--state-dir"])
        .arg(&directory)
        .output()
        .expect("run matter-rs fabrics");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("no matter-rs service runs"), "{error}");
    let _ = fs::remove_dir_all(&directory);
}
