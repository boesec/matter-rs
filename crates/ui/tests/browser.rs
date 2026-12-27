//! The committed bundle in a real browser: the pairing page opens and closes the commissioning
//! window of the bridge and follows what others do with it.
//!
//! The management API serves the bundle over a fake node, and a headless Firefox opens it. The
//! test speaks Firefox's own remote protocol (Marionette: JSON with its length in front, over a
//! local socket), so it needs neither a driver program nor a further crate. Without a Firefox
//! on the machine it says so and checks nothing; in the CI, where there is one, that is a
//! failure.

#![cfg(target_os = "linux")]

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{FakeSource, MANUAL_CODE, TOKEN, scratch};
use matter_rs_engine::{Secret, Window};
use matter_rs_mgmt_api::Server;
use serde_json::{Value, json};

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
fn serve(source: Arc<FakeSource>) -> SocketAddr {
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
fn wait<T>(what: &str, mut done: impl FnMut() -> Result<T, String>) -> T {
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
struct Browser {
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

    fn command(&mut self, name: &str, parameters: &Value) -> Value {
        self.try_command(name, parameters)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn script(&mut self, script: &str) -> Value {
        self.command(
            "WebDriver:ExecuteScript",
            &json!({ "script": script, "args": [] }),
        )["value"]
            .take()
    }

    fn try_element(&mut self, xpath: &str) -> Result<String, String> {
        let found = self.try_command(
            "WebDriver:FindElement",
            &json!({ "using": "xpath", "value": xpath }),
        )?;
        found["value"]
            .as_object()
            .and_then(|element| element.values().next()?.as_str().map(str::to_owned))
            .ok_or_else(|| found.to_string())
    }

    fn type_into(&mut self, xpath: &str, text: &str) {
        let id = self
            .try_element(xpath)
            .unwrap_or_else(|error| panic!("{error}"));
        self.command(
            "WebDriver:ElementSendKeys",
            &json!({ "id": id, "text": text }),
        );
    }

    /// Clicks the button with this text as a user does: once it is there, shown and enabled.
    fn click(&mut self, label: &str) {
        let xpath = format!("//button[normalize-space()='{label}'][not(@disabled)]");
        wait(&format!("the button {label:?}"), || {
            let id = self.try_element(&xpath)?;
            self.try_command("WebDriver:ElementClick", &json!({ "id": id }))
        });
    }

    /// The text the page shows; empty until the application has started.
    fn text(&mut self) -> String {
        self.script("return document.querySelector('main')?.innerText ?? ''")
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Waits until the page shows the window as `state`, its time left as `left` says, and
    /// `sentence`.
    fn shows(&mut self, state: &str, left: fn(Option<&str>) -> bool, sentence: &str) {
        wait(&format!("a window that is {state}: {sentence}"), || {
            let seen = self.script(
                "const text = (id) => document.getElementById(id)?.textContent ?? null;
                 return [text('window-state'), text('window-left')];",
            );
            let text = self.text();
            if seen[0] == state && left(seen[1].as_str()) && text.contains(sentence) {
                Ok(())
            } else {
                Err(format!("{seen}\n{text}"))
            }
        });
    }

    /// Whether the button for opening is shown, and whether it can be pressed.
    fn opening(&mut self) -> (bool, bool) {
        let seen = self.script(
            "const button = document.getElementById('open-window');
             return [button.offsetParent !== null, !button.disabled];",
        );
        (seen[0] == true, seen[1] == true)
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

/// `m:ss` with at most this many minutes.
fn is_time(text: Option<&str>, minutes: u64) -> bool {
    text.and_then(|text| text.split_once(':'))
        .and_then(|(m, s)| Some(m.parse::<u64>().ok()? * 60 + s.parse::<u64>().ok()?))
        .is_some_and(|seconds| (1..=minutes * 60).contains(&seconds))
}

#[test]
fn the_pairing_page_opens_closes_and_follows_the_window() {
    let directory = scratch("ui-browser");
    let source = Arc::new(FakeSource::new(&directory));
    let address = serve(Arc::clone(&source));
    let Some(mut browser) = Browser::start(&directory) else {
        assert!(
            std::env::var_os("CI").is_none(),
            "the CI has no Firefox, so nothing checks the page in a browser"
        );
        eprintln!("skipped: there is no Firefox on this machine");
        return;
    };
    browser.command(
        "WebDriver:Navigate",
        &json!({ "url": format!("http://{address}/#/pairing") }),
    );

    // Without the token the page shows nothing and opens nothing.
    wait("the page asks for the token", || {
        let text = browser.text();
        text.contains("answers with its management token only")
            .then_some(())
            .ok_or(text)
    });
    assert!(!browser.opening().1);
    browser.type_into("//input[@id='token']", TOKEN);
    browser.click("Use");

    // A bridge in no ecosystem: open by itself, and nobody knows until when.
    let unknown = |left: Option<&str>| left == Some("unknown");
    let none = |left: Option<&str>| left.is_none();
    browser.shows("open", unknown, "opens its commissioning window by itself");
    assert!(!browser.opening().0, "opening is not offered");

    // An ecosystem added it, which closed the window.
    source.set_node(Some(1), None, None);
    browser.shows("closed", none, "The code is not accepted now");
    assert_eq!(browser.opening(), (true, true));

    // Opened on the page: the default is 15 minutes, and the time runs.
    browser.click("Open commissioning window");
    browser.shows("open", |left| is_time(left, 15), "The code is accepted now");
    assert_eq!(source.fake_window().asked, ["open 900"]);
    let left = "return document.getElementById('window-left').textContent";
    let before = browser.script(left);
    wait("the time runs", || {
        let now = browser.script(left);
        (now != before).then_some(()).ok_or(now.to_string())
    });

    // Closed on the page.
    browser.click("Close commissioning window");
    browser.shows("closed", none, "The code is not accepted now");
    assert_eq!(source.fake_window().asked, ["open 900", "close"]);

    // Another time.
    browser.script(
        "document.getElementById('own-window-minutes').value = '3';
         return null;",
    );
    browser.click("Open commissioning window");
    browser.shows("open", |left| is_time(left, 3), "The code is accepted now");
    assert_eq!(source.fake_window().asked.last().unwrap(), "open 180");

    // Closed elsewhere, then opened elsewhere: for this code, and for another one.
    source.set_node(Some(1), None, None);
    browser.shows("closed", none, "The code is not accepted now");
    source.set_node(Some(1), Some(Window::Basic), Some(240));
    browser.shows("open", |left| is_time(left, 4), "The code is accepted now");
    source.set_node(Some(1), Some(Window::Enhanced), None);
    browser.shows("open", unknown, "a code of its own");
    assert_eq!(browser.opening(), (true, true));

    // Every place is taken: the page says so and offers nothing. The number is the node's.
    source.fake_window().max_fabrics = Some(3);
    source.set_node(Some(3), None, None);
    browser.shows("closed", none, "all of its 3 places are taken");
    assert_eq!(browser.opening(), (true, false));

    // The last place goes while the page still offers to open: the service refuses, and its
    // reason is shown.
    source.set_node(Some(2), None, None);
    wait("opening is possible again", || {
        let opening = browser.opening();
        opening.1.then_some(()).ok_or(format!("{opening:?}"))
    });
    source.fake_window().unavailable = Some(String::from("the service is stopping"));
    browser.click("Open commissioning window");
    browser.shows(
        "closed",
        none,
        "The commissioning window was not changed: the service is stopping.",
    );
    source.fake_window().unavailable = None;

    // The node stopped: nothing is known, and nothing is claimed.
    source.set_node(None, None, None);
    browser.shows("unknown", none, "the node is not running");
    assert!(!browser.opening().1);

    // The code was on none of these pages; it comes with its own button only.
    assert!(!browser.text().contains(MANUAL_CODE));
    browser.click("Show the pairing code");
    browser.shows("unknown", none, MANUAL_CODE);

    // Whatever the page loaded came from the service.
    let origins = browser.script(
        "return [...new Set(performance.getEntriesByType('resource')
             .map((entry) => new URL(entry.name).origin))];",
    );
    assert_eq!(origins, json!([format!("http://{address}")]));
}
