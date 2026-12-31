//! A headless Firefox for the tests that look at the committed bundle, and the server they
//! open it from.
//!
//! The tests speak Firefox's own remote protocol (Marionette: JSON with its length in front,
//! over a local socket), so they need neither a driver program nor a further crate.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::Secret;
use matter_rs_mgmt_api::{ManagementSource, Server};
use serde_json::{Value, json};

use crate::common::TOKEN;

/// How long the browser may take to start, and the page to show something. The page asks the
/// service every five seconds; the rest is for a busy machine.
const TIMEOUT: Duration = Duration::from_secs(90);

/// The preferences of the browser. It takes a free port for the remote protocol and writes the
/// number into the profile. Whatever a Firefox asks of the internet by itself goes to a proxy
/// that is not there and fails at once: nothing leaves the machine, and the start waits for
/// nothing in a network that leads nowhere. Addresses of this machine take no proxy.
const PREFERENCES: &str = r#"user_pref("marionette.port", 0);
user_pref("network.proxy.type", 1);
user_pref("network.proxy.http", "127.0.0.1");
user_pref("network.proxy.http_port", 9);
user_pref("network.proxy.ssl", "127.0.0.1");
user_pref("network.proxy.ssl_port", 9);
user_pref("network.proxy.failover_direct", false);
user_pref("network.proxy.allow_bypass", false);
user_pref("network.trr.mode", 5);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
"#;

/// Serves `source` with the bundle and the token, for as long as the process runs.
pub fn serve(source: Arc<dyn ManagementSource>) -> SocketAddr {
    let (sender, address) = mpsc::channel();
    thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(async move {
                let listen = "127.0.0.1:0".parse().expect("an address");
                let server = Server::bind(listen, Some(Secret::new(String::from(TOKEN))))
                    .await
                    .expect("bind the server")
                    .with_site(matter_rs_ui::site());
                sender.send(server.local_addr()).expect("the test waits");
                server
                    .serve(source, std::future::pending())
                    .await
                    .expect("serve");
            });
    });
    address.recv().expect("the server is bound")
}

/// Waits until `done` gives a value.
pub fn wait<T>(what: &str, mut done: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match done() {
            Ok(value) => return value,
            Err(seen) => assert!(Instant::now() < deadline, "{what}; last seen: {seen}"),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A headless Firefox with one session, ended with the test.
pub struct Browser {
    process: Child,
    /// Some 40 MB, removed with the browser.
    profile: PathBuf,
    stream: TcpStream,
    id: u64,
}

impl Browser {
    /// `None` when there is no Firefox on this machine.
    fn start(directory: &Path) -> Option<Self> {
        let profile = directory.join("profile");
        fs::create_dir_all(&profile).expect("the profile directory");
        fs::write(profile.join("user.js"), PREFERENCES).expect("write the preferences");
        let process = match Command::new("firefox")
            .args(["--headless", "--no-remote", "--marionette", "--profile"])
            .arg(&profile)
            .env("HOME", directory)
            // The browser loads the smart card module at its start, which would wait for the
            // daemon of this machine, also one that does not answer. There is none here.
            .env("PCSCLITE_CSOCK_NAME", directory.join("no-pcscd"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(process) => process,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("start Firefox: {error}"),
        };
        // From here on the process is ended by the drop, also when a wait fails.
        let mut process = Started(Some(process));
        let stream = wait("Firefox listens", || {
            let port = fs::read_to_string(profile.join("MarionetteActivePort"))
                .map_err(|error| error.to_string())?;
            let port: u16 = port.trim().parse().map_err(|_| port.clone())?;
            TcpStream::connect(("127.0.0.1", port)).map_err(|error| error.to_string())
        });
        stream.set_read_timeout(Some(TIMEOUT)).expect("a timeout");
        let mut browser = Self {
            process: process.0.take().expect("the process"),
            profile,
            stream,
            id: 0,
        };
        let hello = browser.receive();
        assert_eq!(hello["marionetteProtocol"], 3, "{hello}");
        browser.command("WebDriver:NewSession", &json!({}));
        Some(browser)
    }

    fn receive(&mut self) -> Value {
        let mut length = 0_usize;
        loop {
            let mut byte = [0];
            self.stream.read_exact(&mut byte).expect("read the length");
            match byte[0] {
                b':' => break,
                digit => {
                    assert!(digit.is_ascii_digit(), "not a length: {digit}");
                    length = length * 10 + usize::from(digit - b'0');
                }
            }
        }
        let mut text = vec![0; length];
        self.stream.read_exact(&mut text).expect("read the answer");
        serde_json::from_slice(&text).expect("a JSON answer")
    }

    fn try_command(&mut self, name: &str, parameters: &Value) -> Result<Value, String> {
        self.id += 1;
        let text = json!([0, self.id, name, parameters]).to_string();
        write!(self.stream, "{}:{text}", text.len()).expect("send the command");
        let mut answer = self.receive();
        assert_eq!(answer[1], self.id, "{answer}");
        if answer[2].is_null() {
            Ok(answer[3].take())
        } else {
            Err(format!("{name}: {}", answer[2]["message"]))
        }
    }

    pub fn command(&mut self, name: &str, parameters: &Value) -> Value {
        self.try_command(name, parameters)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    pub fn script(&mut self, script: &str) -> Value {
        self.command(
            "WebDriver:ExecuteScript",
            &json!({ "script": script, "args": [] }),
        )["value"]
            .take()
    }

    pub fn try_element(&mut self, xpath: &str) -> Result<String, String> {
        let found = self.try_command(
            "WebDriver:FindElement",
            &json!({ "using": "xpath", "value": xpath }),
        )?;
        found["value"]
            .as_object()
            .and_then(|element| element.values().next()?.as_str().map(str::to_owned))
            .ok_or_else(|| found.to_string())
    }

    pub fn type_into(&mut self, xpath: &str, text: &str) {
        let id = self
            .try_element(xpath)
            .unwrap_or_else(|error| panic!("{error}"));
        self.command(
            "WebDriver:ElementSendKeys",
            &json!({ "id": id, "text": text }),
        );
    }

    /// Clicks the button with this text as a user does: once it is there, shown and enabled.
    pub fn click(&mut self, label: &str) {
        let xpath = format!("//button[normalize-space()='{label}'][not(@disabled)]");
        wait(&format!("the button {label:?}"), || {
            let id = self.try_element(&xpath)?;
            self.try_command("WebDriver:ElementClick", &json!({ "id": id }))
        });
    }

    /// Whether the page is checked at all: without a Firefox on the machine the test says so
    /// and checks nothing, and in the CI, where there is one, that is a failure.
    pub fn open(directory: &Path, address: SocketAddr, fragment: &str) -> Option<Self> {
        let Some(mut browser) = Self::start(directory) else {
            assert!(
                std::env::var_os("CI").is_none(),
                "the CI has no Firefox, so nothing checks the page in a browser"
            );
            eprintln!("skipped: there is no Firefox on this machine");
            return None;
        };
        browser.command(
            "WebDriver:Navigate",
            &json!({ "url": format!("http://{address}/{fragment}") }),
        );
        Some(browser)
    }

    /// The text the page shows; empty until the application has started.
    pub fn text(&mut self) -> String {
        self.script("return document.querySelector('main')?.innerText ?? ''")
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

/// A process that is killed unless it is taken out.
struct Started(Option<Child>);

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(process) = &mut self.0 {
            end(process);
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        end(&mut self.process);
        // The helper processes of the browser end a moment after it and may still write.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn end(process: &mut Child) {
    let _ = process.kill();
    let _ = process.wait();
}
