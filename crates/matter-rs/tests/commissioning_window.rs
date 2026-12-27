//! The commissioning window of a running service over the management API, together with the
//! command line: each of the two shows and closes what the other opened, on the real engine.

#![cfg(all(unix, feature = "mgmt-api"))]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BINARY: &str = env!("CARGO_BIN_EXE_matter-rs");
const TOKEN: &str = "window-management-token-0123456789";
const PASSCODE: u32 = 73_914_826;
const TIMEOUT: Duration = Duration::from_secs(60);

fn matter_rs(config: &Path) -> Command {
    let mut command = Command::new(BINARY);
    command.env_remove("RUST_LOG").arg("--config").arg(config);
    command
}

/// A running service with its log so far. It is killed when the test ends.
struct Service {
    child: Child,
    lines: mpsc::Receiver<String>,
    log: Vec<String>,
}

impl Service {
    fn start(config: &Path) -> Self {
        let mut child = matter_rs(config)
            .arg("run")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the service");
        let stderr = child.stderr.take().expect("the standard error");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            log: Vec::new(),
        }
    }

    /// The next line that contains `needle`.
    fn next(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|error| {
                panic!("{needle:?}: {error}; log:\n{}", self.log.join("\n"))
            });
            self.log.push(line.clone());
            if line.contains(needle) {
                return line;
            }
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One request with the token: the status code and the JSON body.
fn http(address: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream.set_read_timeout(Some(TIMEOUT)).expect("a timeout");
    write!(
        stream,
        "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("send the request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("read the answer");
    let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    (status, serde_json::from_str(body).expect("a JSON body"))
}

fn command(config: &Path, arguments: &[&str]) -> String {
    let output = matter_rs(config)
        .arg("commissioning")
        .args(arguments)
        .output()
        .expect("run the command");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{output:?}");
    text
}

fn write_config(directory: &Path) -> PathBuf {
    let config = directory.join("config.toml");
    let text = format!(
        "[node]\npasscode = {PASSCODE}\ndiscriminator = 2049\n[network]\nport = 0\n\
         [log]\nlevel = \"debug\"\n[state]\ndir = \"state\"\n[bridge]\n\
         [management]\nenabled = true\nlisten = \"127.0.0.1:0\"\ntoken = \"{TOKEN}\"\n"
    );
    fs::write(&config, text).expect("write the configuration");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("make it private");
    config
}

#[test]
fn the_api_and_the_command_line_share_one_window() {
    let directory =
        std::env::temp_dir().join(format!("matter-rs-window-api-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("a scratch directory");
    let config = write_config(&directory);
    let mut service = Service::start(&config);
    let line = service.next("management API listening");
    let address: SocketAddr = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("address="))
        .and_then(|address| address.parse().ok())
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    service.next("node is running");

    let pairing = || {
        let (status, pairing) = http(address, "GET", "/pairing", "");
        assert_eq!(status, 200, "{pairing}");
        pairing
    };
    let left = |pairing: &Value| pairing["window_seconds_left"].as_u64();

    // The window a bridge without an ecosystem opens by itself: until when is not known.
    let first = pairing();
    assert_eq!(first["commissioned"], false, "{first}");
    assert_eq!(first["window_open"], true, "{first}");
    assert_eq!(first["window_kind"], "basic", "{first}");
    assert_eq!(first["window_seconds_left"], Value::Null, "{first}");
    assert_eq!(first["fabric_count"], 0, "{first}");
    assert!(
        first["max_fabrics"].as_u64().is_some_and(|max| max > 0),
        "{first}"
    );

    // The API closes it, and opens one of its own.
    assert_eq!(
        http(address, "DELETE", "/pairing/window", ""),
        (200, json!({ "closed": true }))
    );
    assert_eq!(pairing()["window_open"], false);
    assert_eq!(
        http(address, "POST", "/pairing/window", r#"{"minutes":5}"#),
        (200, json!({ "minutes": 5, "replaced": false }))
    );
    let line = service.next("commissioning window opened");
    assert!(
        line.contains("route=\"api\"") && line.contains("duration_s=300"),
        "{line}"
    );
    let ours = pairing();
    assert_eq!(ours["window_open"], true, "{ours}");
    assert!(
        left(&ours).is_some_and(|left| (1..=300).contains(&left)),
        "{ours}"
    );

    // The command line replaces it, and the API shows the time of the new one.
    let said = command(&config, &["open"]);
    assert!(said.contains("replaced"), "{said}");
    let theirs = pairing();
    assert!(
        left(&theirs).is_some_and(|left| (301..=900).contains(&left)),
        "{theirs}"
    );
    command(&config, &["close"]);
    let closed = pairing();
    assert_eq!(closed["window_open"], false, "{closed}");
    assert_eq!(closed["window_kind"], Value::Null, "{closed}");
    assert_eq!(closed["window_seconds_left"], Value::Null, "{closed}");

    // And the other way round.
    let (status, opened) = http(address, "POST", "/pairing/window", "");
    assert_eq!((status, &opened["minutes"]), (200, &json!(15)), "{opened}");
    assert_eq!(
        command(&config, &["close"]),
        "commissioning window closed\n"
    );

    // Refused, and nothing opens.
    let (status, refused) = http(address, "POST", "/pairing/window", r#"{"minutes":16}"#);
    assert_eq!(status, 400, "{refused}");
    assert_eq!(pairing()["window_open"], false);

    // Nothing of it brought a code into the log or an answer.
    let (_, code) = http(address, "GET", "/pairing/code", "");
    drop(service.child.kill());
    let mut said = std::mem::take(&mut service.log);
    said.extend(service.lines.iter());
    said.extend([&first, &ours, &theirs, &closed, &opened, &refused].map(Value::to_string));
    let said = said.join("\n");
    for secret in [
        PASSCODE.to_string(),
        code["manual_code"].as_str().expect("a code").to_owned(),
        code["qr_payload"].as_str().expect("a payload").to_owned(),
        String::from(TOKEN),
    ] {
        assert!(!said.contains(&secret), "a secret is in:\n{said}");
    }
    let _ = fs::remove_dir_all(&directory);
}
