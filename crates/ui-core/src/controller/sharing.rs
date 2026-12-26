//! Sharing a device with another ecosystem: the commissioning window with its one-time code,
//! and the administrators the device has.
//!
//! - [`Window`] holds the code of a window for as long as it may be shown: until the window is
//!   closed, until its time is up, or until the page drops it. The service gives a code out
//!   once and nothing here writes it anywhere, so what is dropped is gone.
//! - [`Administrators`] is the list as the device gave it last, and the entry the user is asked
//!   about before it is removed.

use core::ops::RangeInclusive;
use core::time::Duration;

use serde_json::Value;

use super::{Read, member, words};
use crate::api::{Failure, PairingCode, Request};
use crate::text::Tone;

/// How many minutes a commissioning window may stay open.
pub const WINDOW_MINUTES: RangeInclusive<u64> = 3..=15;

/// How many minutes it stays open unless the user chooses otherwise.
pub const DEFAULT_WINDOW_MINUTES: u64 = 15;

/// `POST /controller/nodes/{node}/window`: the window that was opened, with its code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenedWindow {
    /// The code; absent from an answer that does not carry both forms of it.
    pub code: Option<PairingCode>,
    /// How long the window stays open.
    pub minutes: Option<u64>,
}

impl Read for OpenedWindow {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            code: member(json, "manual_code")
                .zip(member(json, "qr_text"))
                .map(|(manual_code, qr_payload)| PairingCode {
                    qr_payload,
                    manual_code,
                }),
            minutes: member(json, "minutes"),
        })
    }
}

/// The commissioning window of one node, as far as the page knows about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Window {
    shown: Option<Shown>,
    may_be_open: bool,
    notice: Option<(String, Tone)>,
}

/// A code that is shown, and for how long.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    code: PairingCode,
    left: Duration,
    /// The clock when `left` was right.
    seen: Duration,
}

impl Window {
    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to the request for a window of `minutes` that was sent at `sent`; the
    /// clock says `now`. The time runs from the moment of the request, so that the code is
    /// never shown for longer than the window is open.
    pub fn opened(
        &mut self,
        minutes: u64,
        sent: Duration,
        now: Duration,
        answer: Result<OpenedWindow, Failure>,
    ) {
        self.shown = None;
        match answer {
            Ok(window) => {
                let minutes = window.minutes.unwrap_or(minutes);
                self.may_be_open = true;
                self.notice = window
                    .code
                    .is_none()
                    .then(|| (String::from(words::WINDOW_WITHOUT_CODE), Tone::Bad));
                self.shown = window.code.map(|code| Shown {
                    code,
                    left: Duration::from_secs(minutes.saturating_mul(60)),
                    seen: sent,
                });
                self.tick(now);
            }
            Err(failure) => {
                // Without an answer in time the window may have been opened all the same. Its
                // code is lost then, and all that can be done is to close it.
                let unanswered = failure.status == 0 || failure.code == "timeout";
                let mut text = words::failure(&failure);
                if unanswered {
                    text.push(' ');
                    text.push_str(words::WINDOW_PERHAPS_OPEN);
                }
                self.may_be_open = unanswered || failure.code == "window_already_open";
                self.notice = Some((text, Tone::Bad));
            }
        }
    }

    /// Takes the answer to the request to close the window. A code is dropped when the window
    /// is closed or the device says that none is open; while neither is known, it stays.
    pub fn closed<T>(&mut self, answer: Result<T, Failure>) {
        let (gone, notice) = match answer {
            Ok(_) => (true, (String::from(words::WINDOW_CLOSED), Tone::Good)),
            Err(failure) => (
                failure.code == "no_window_open",
                (words::failure(&failure), Tone::Bad),
            ),
        };
        if gone {
            self.shown = None;
            self.may_be_open = false;
        }
        self.notice = Some(notice);
    }

    /// The clock says `now`: the time left runs, and at its end the code is dropped. A clock
    /// that was set back does not lengthen the time.
    pub fn tick(&mut self, now: Duration) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        shown.left = shown.left.saturating_sub(now.saturating_sub(shown.seen));
        shown.seen = now;
        if shown.left.is_zero() {
            self.shown = None;
            self.may_be_open = false;
            self.notice = Some((String::from(words::WINDOW_ENDED), Tone::Neutral));
        }
    }

    /// Drops everything that is known, the code first of all.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// The code, while it may be shown.
    #[must_use]
    pub fn code(&self) -> Option<&PairingCode> {
        self.shown.as_ref().map(|shown| &shown.code)
    }

    /// The whole seconds that are left, a begun one included; `None` without a code.
    #[must_use]
    pub fn seconds_left(&self) -> Option<u64> {
        let left = self.shown.as_ref()?.left;
        Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    /// Whether closing is offered: a window is open, or may be.
    #[must_use]
    pub const fn may_be_open(&self) -> bool {
        self.may_be_open
    }

    /// What came of the last request, or that the time is up.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

/// `GET /controller/nodes/{node}/admins`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admins {
    /// The administrators; absent from an answer that does not list any.
    pub admins: Option<Vec<Admin>>,
}

impl Read for Admins {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            admins: member(json, "admins"),
        })
    }
}

/// An administrator of a device: a fabric the device is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admin {
    /// The device's own number for the entry.
    pub fabric_index: Option<u64>,
    /// The vendor id of the administrator.
    pub vendor_id: Option<u64>,
    /// The fabric id, as hexadecimal digits.
    pub fabric_id: Option<String>,
    /// The node id the device has there, as hexadecimal digits.
    pub node_id: Option<String>,
    /// What the administrator called its fabric: any text it likes.
    pub label: Option<String>,
    /// Whether it is this controller.
    pub ours: Option<bool>,
}

impl Read for Admin {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            fabric_index: member(json, "fabric_index"),
            vendor_id: member(json, "vendor_id"),
            fabric_id: member(json, "fabric_id"),
            node_id: member(json, "node_id"),
            label: member(json, "label"),
            ours: member(json, "ours"),
        })
    }
}

impl Admin {
    /// The request that takes this administrator off the device of `node`. It repeats the ids
    /// of this very entry, which the service compares with the device's list before it removes
    /// anything. `None` for this controller itself, for an entry that is not said to be
    /// another one, and for one without the ids that confirm it.
    #[must_use]
    pub fn removal(&self, node: u64) -> Option<Request> {
        if self.ours != Some(false) {
            return None;
        }
        let fabric_id = self.fabric_id.as_deref().filter(|id| {
            (1..=16).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        })?;
        Some(Request::remove_admin(
            node,
            self.fabric_index?,
            self.vendor_id?,
            fabric_id,
        ))
    }
}

/// The administrators of one node as the page shows them, and the removal it asks about.
///
/// The list is read from the device, which takes a while; like the questions of
/// [`Board`](super::Board), each question has a number, and an answer that is older than what
/// the page has learned since is dropped.
#[derive(Debug, Clone, Default)]
pub struct Administrators {
    asked: u64,
    known: u64,
    list: Option<Result<Admins, Failure>>,
    confirming: Option<Admin>,
    notice: Option<(String, Tone)>,
}

impl Administrators {
    /// The number of a new question for the list.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<Admins, Failure>) {
        if number > self.known {
            self.known = number;
            self.list = Some(answer);
        }
    }

    /// Asks the user about removing `admin`: the entry as it was shown, whatever the list says
    /// by the time the user answers.
    pub fn confirm(&mut self, admin: Admin) {
        self.notice = None;
        self.confirming = Some(admin);
    }

    /// The user keeps the administrator.
    pub fn keep(&mut self) {
        self.confirming = None;
    }

    /// The user confirmed: the request for the entry that was asked about, which is then no
    /// longer asked about.
    pub fn confirmed(&mut self, node: u64) -> Option<Request> {
        self.confirming.take()?.removal(node)
    }

    /// Takes the answer to a removal. The list from before it no longer holds, however it
    /// ended, and has to be asked for again.
    pub fn removed<T>(&mut self, answer: Result<T, Failure>) {
        self.known = self.asked;
        self.list = None;
        self.notice = Some(match answer {
            Ok(_) => (String::from(words::ADMIN_REMOVED), Tone::Good),
            Err(failure) => (words::failure(&failure), Tone::Bad),
        });
    }

    /// The list as it was read last, or why it could not be; `None` while it is asked for.
    #[must_use]
    pub const fn list(&self) -> Option<&Result<Admins, Failure>> {
        self.list.as_ref()
    }

    /// The administrator the user is asked about.
    #[must_use]
    pub const fn confirming(&self) -> Option<&Admin> {
        self.confirming.as_ref()
    }

    /// What came of the last removal.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use serde_json::json;

    use super::{Admin, Administrators, Admins, OpenedWindow, Window};
    use crate::api::{Failure, Response, parse};
    use crate::controller::words;
    use crate::text::Tone;

    const MANUAL_CODE: &str = "34970112332";
    const QR_TEXT: &str = "MT:Y.K9042C00KA0648G00";
    /// Some time after the epoch, as the browser's clock gives it.
    const START: Duration = Duration::from_millis(1_798_243_200_250);

    fn at(seconds: u64) -> Duration {
        START + Duration::from_secs(seconds)
    }

    fn answer<T: serde::de::DeserializeOwned>(status: u16, body: &serde_json::Value) -> T {
        parse(&Response {
            status,
            body: body.to_string(),
        })
        .expect("an answer of the API")
    }

    fn refused(status: u16, code: &str) -> Failure {
        parse::<OpenedWindow>(&Response {
            status,
            body: json!({"error": code, "message": "the message"}).to_string(),
        })
        .unwrap_err()
    }

    fn opened(minutes: u64) -> OpenedWindow {
        answer(
            200,
            &json!({"node": 2, "manual_code": MANUAL_CODE, "qr_text": QR_TEXT,
                    "minutes": minutes}),
        )
    }

    fn open_window(minutes: u64) -> Window {
        let mut window = Window::default();
        window.asking();
        window.opened(minutes, START, at(2), Ok(opened(minutes)));
        window
    }

    fn assert_gone(window: &Window) {
        assert_eq!(window.code(), None);
        assert_eq!(window.seconds_left(), None);
        assert!(!format!("{window:?}").contains("PairingCode"), "{window:?}");
    }

    #[test]
    fn a_code_is_shown_with_the_time_left_until_the_window_ends() {
        let mut window = open_window(15);
        let code = window.code().expect("the code");
        assert_eq!(code.manual_code, MANUAL_CODE);
        assert_eq!(code.qr_payload, QR_TEXT);
        assert!(window.may_be_open());
        // Counted from the request, not from the answer two seconds later.
        assert_eq!(window.seconds_left(), Some(15 * 60 - 2));
        window.tick(at(15 * 60 - 1));
        assert_eq!(window.seconds_left(), Some(1));
        assert!(window.code().is_some());
        window.tick(at(15 * 60));
        assert_gone(&window);
        assert!(!window.may_be_open());
        assert_eq!(window.notice().unwrap().0, words::WINDOW_ENDED);
    }

    #[test]
    fn a_clock_that_jumps_never_lengthens_the_time() {
        let mut window = open_window(3);
        window.tick(at(60));
        assert_eq!(window.seconds_left(), Some(120));
        // Set back by an hour: the time goes on from there.
        let back = at(60).saturating_sub(Duration::from_secs(3600));
        window.tick(back);
        assert_eq!(window.seconds_left(), Some(120));
        window.tick(back + Duration::from_secs(119));
        assert_eq!(window.seconds_left(), Some(1));
        // The machine slept: the code is gone when it wakes up.
        window.tick(at(86_400));
        assert_gone(&window);

        // An answer that took longer than the window is open brings no code.
        let mut late = Window::default();
        late.opened(3, START, at(180), Ok(opened(3)));
        assert_gone(&late);
    }

    #[test]
    fn closing_the_window_and_leaving_the_page_drop_the_code() {
        let mut window = open_window(15);
        window.asking();
        window.closed(Ok(()));
        assert_gone(&window);
        assert!(!window.may_be_open());
        assert_eq!(window.notice().unwrap().1, Tone::Good);

        // The device has none open any more: used, or closed elsewhere.
        let mut window = open_window(15);
        window.closed::<()>(Err(refused(409, "no_window_open")));
        assert_gone(&window);
        assert!(!window.may_be_open());

        // Not closed as far as is known: the code still opens the device, and stays.
        let mut window = open_window(15);
        window.closed::<()>(Err(refused(504, "node_unreachable")));
        assert!(window.code().is_some() && window.may_be_open());
        assert_eq!(window.notice().unwrap().1, Tone::Bad);

        window.forget();
        assert_eq!(window, Window::default());
    }

    #[test]
    fn a_window_that_was_open_can_be_closed_and_has_no_code() {
        let mut window = Window::default();
        window.opened(15, START, at(1), Err(refused(409, "window_already_open")));
        assert_gone(&window);
        assert!(window.may_be_open(), "closing is offered");
        assert!(window.notice().unwrap().0.contains("cannot be shown"));

        // Whether these opened one is not known.
        for failure in [Failure::unreachable("down"), refused(504, "timeout")] {
            let mut window = Window::default();
            window.opened(15, START, at(1), Err(failure));
            assert_gone(&window);
            assert!(window.may_be_open());
            assert!(
                window
                    .notice()
                    .unwrap()
                    .0
                    .ends_with(words::WINDOW_PERHAPS_OPEN)
            );
        }
        for (status, code) in [(504, "node_unreachable"), (502, "device_refused")] {
            let mut window = Window::default();
            window.opened(15, START, at(1), Err(refused(status, code)));
            assert_gone(&window);
            assert!(!window.may_be_open(), "{code}");
        }
        // An answer without a code is not shown as if it had one.
        let mut window = Window::default();
        let without: OpenedWindow = answer(200, &json!({"node": 2, "manual_code": MANUAL_CODE}));
        window.opened(15, START, at(1), Ok(without));
        assert_gone(&window);
        assert!(window.may_be_open());
        assert_eq!(window.notice().unwrap().0, words::WINDOW_WITHOUT_CODE);
        // One that does not say how long counts what was asked for.
        let mut window = Window::default();
        let without: OpenedWindow = answer(
            200,
            &json!({"manual_code": MANUAL_CODE, "qr_text": QR_TEXT}),
        );
        window.opened(5, START, START, Ok(without));
        assert_eq!(window.seconds_left(), Some(300));
    }

    #[test]
    fn debug_output_never_shows_the_code_of_a_window() {
        let response = Response {
            status: 200,
            body: json!({"manual_code": MANUAL_CODE, "qr_text": QR_TEXT, "minutes": 15})
                .to_string(),
        };
        let read: OpenedWindow = parse(&response).unwrap();
        let shown = format!("{response:?} {read:?} {:?}", open_window(15));
        for secret in [MANUAL_CODE, QR_TEXT] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    fn admins() -> Admins {
        answer(
            200,
            &json!({"node": 2, "admins": [
                {"fabric_index": 1, "vendor_id": 65521, "fabric_id": "5A1C0F3E9B2D4471",
                 "node_id": "0000000000000002", "label": "", "root_public_key": "04",
                 "ours": true},
                {"fabric_index": 3, "vendor_id": 24582, "fabric_id": "00000000000011AA",
                 "node_id": "89ABCDEF01234567", "label": "Google Home", "ours": false},
                7,
            ]}),
        )
    }

    #[test]
    fn only_another_administrator_with_its_ids_can_be_removed() {
        let list = admins().admins.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].removal(2), None, "our own entry");
        let request = list[1].removal(2).expect("another one");
        assert_eq!(
            (request.method.name(), request.path.as_str()),
            (
                "DELETE",
                "/api/v1/controller/nodes/2/admins/3?vendor_id=24582&fabric_id=00000000000011AA"
            )
        );
        for odd in [
            json!({"ours": null}),
            json!({"vendor_id": null}),
            json!({"fabric_index": null}),
            json!({"fabric_id": null}),
            json!({"fabric_id": ""}),
            json!({"fabric_id": "1&fabric_id=2"}),
            json!({"fabric_id": "00000000000011AA0"}),
        ] {
            let mut entry = json!({"fabric_index": 3, "vendor_id": 24582,
                                   "fabric_id": "00000000000011AA", "ours": false});
            for (key, value) in odd.as_object().unwrap() {
                entry[key] = value.clone();
            }
            let read: Admins = answer(200, &json!({"admins": [entry]}));
            assert_eq!(read.admins.unwrap()[0].removal(2), None, "{odd}");
        }
        // An answer without a list is not one with an empty list.
        assert_eq!(answer::<Admins>(200, &json!({})).admins, None);
        assert_eq!(answer::<Admins>(200, &json!({"admins": null})).admins, None);
        assert_eq!(
            answer::<Admins>(200, &json!({"admins": []})).admins,
            Some(Vec::new())
        );
    }

    #[test]
    fn a_removal_names_the_entry_the_user_saw() {
        let mut page = Administrators::default();
        assert_eq!(page.confirmed(2), None);
        let number = page.ask();
        page.answered(number, Ok(admins()));
        let google = admins().admins.unwrap().remove(1);
        page.confirm(google.clone());

        // The index went to another administrator while the user was reading.
        let number = page.ask();
        page.answered(
            number,
            Ok(Admins {
                admins: Some(vec![Admin {
                    fabric_id: Some(String::from("00000000000022BB")),
                    ..google.clone()
                }]),
            }),
        );
        assert_eq!(page.confirming(), Some(&google));
        let request = page.confirmed(2).expect("the request");
        assert!(request.path.ends_with("fabric_id=00000000000011AA"));
        assert_eq!(page.confirming(), None);

        page.confirm(google);
        page.keep();
        assert_eq!(page.confirmed(2), None);
    }

    #[test]
    fn a_list_that_changed_is_asked_for_again() {
        let mut page = Administrators::default();
        let number = page.ask();
        page.answered(number, Ok(admins()));
        let early = page.ask();
        page.removed::<()>(Err(refused(409, "admin_changed")));
        assert!(page.list().is_none(), "the old list is not shown any more");
        assert!(page.notice().unwrap().0.contains("Nothing was removed"));
        // The answer to a question from before the removal says nothing new.
        page.answered(early, Ok(admins()));
        assert!(page.list().is_none());
        let number = page.ask();
        page.answered(number, Ok(Admins::default()));
        assert!(page.list().is_some());

        page.removed(Ok(()));
        assert!(page.list().is_none());
        assert_eq!(page.notice().unwrap().1, Tone::Good);
    }
}
