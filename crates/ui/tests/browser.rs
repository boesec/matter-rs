//! The committed bundle in a real browser: the pairing page opens and closes the commissioning
//! window of the bridge and follows what others do with it.
//!
//! The management API serves the bundle over a fake node, and a headless Firefox opens it (see
//! the module `firefox`).

#![cfg(target_os = "linux")]

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;
mod firefox;

use std::sync::Arc;

use common::{FakeSource, MANUAL_CODE, TOKEN, scratch};
use firefox::{Browser, serve, wait};
use matter_rs_engine::Window;
use serde_json::json;

/// What the pairing page shows of the window.
trait PairingPage {
    /// Waits until the page shows the window as `state`, its time left as `left` says, and
    /// `sentence`.
    fn shows(&mut self, state: &str, left: fn(Option<&str>) -> bool, sentence: &str);

    /// Whether the button for opening is shown, and whether it can be pressed.
    fn opening(&mut self) -> (bool, bool);
}

impl PairingPage for Browser {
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

    fn opening(&mut self) -> (bool, bool) {
        let seen = self.script(
            "const button = document.getElementById('open-window');
             return [button.offsetParent !== null, !button.disabled];",
        );
        (seen[0] == true, seen[1] == true)
    }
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
    let address = serve(Arc::<FakeSource>::clone(&source));
    let Some(mut browser) = Browser::open(&directory, address, "#/pairing") else {
        return;
    };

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
