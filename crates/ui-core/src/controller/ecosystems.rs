//! The ecosystems the bridge itself is paired with, as the pairing page lists them, and the
//! one the user is asked about before the bridge is taken out of it.
//!
//! It is the counterpart of [`Administrators`](super::Administrators): there a device of the
//! controller loses an administrator, here the bridge leaves one of its own.

use serde_json::Value;

use super::{Read, member, words};
use crate::api::{Failure, Request};
use crate::text::{Tone, sentence, visible};

/// `GET /pairing/fabrics`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ecosystems {
    /// The ecosystems; absent from an answer that does not list any.
    pub fabrics: Option<Vec<Ecosystem>>,
}

impl Read for Ecosystems {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            fabrics: member(json, "fabrics"),
        })
    }
}

impl Ecosystems {
    /// Whether `ecosystem` is the only one in the list: the fabric of the service's own
    /// controller is none.
    fn has_only(&self, ecosystem: &Ecosystem) -> bool {
        self.fabrics.as_ref().is_some_and(|fabrics| {
            fabrics
                .iter()
                .all(|other| other == ecosystem || other.ours == Some(true))
        })
    }
}

/// An ecosystem: a fabric the bridge is in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ecosystem {
    /// The number of the entry on the bridge; the fabric of the service's own controller has
    /// none.
    pub fabric_index: Option<u64>,
    /// The vendor id of the ecosystem.
    pub vendor_id: Option<u64>,
    /// Its name, where the service knows it for certain.
    pub vendor_name: Option<String>,
    /// The fabric id, as hexadecimal digits.
    pub fabric_id: Option<String>,
    /// What the ecosystem called its fabric: any text it likes.
    pub label: Option<String>,
    /// Whether it is the service's own controller.
    pub ours: Option<bool>,
}

impl Read for Ecosystem {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            fabric_index: member(json, "fabric_index"),
            vendor_id: member(json, "vendor_id"),
            vendor_name: member(json, "vendor_name"),
            fabric_id: member(json, "fabric_id"),
            label: member(json, "label"),
            ours: member(json, "ours"),
        })
    }
}

impl Ecosystem {
    /// The vendor: the name where it is known, and the id always.
    #[must_use]
    pub fn vendor(&self) -> String {
        let id = words::vendor(self.vendor_id);
        match self.vendor_name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => format!("{}, {id}", visible(name)),
            None => id,
        }
    }

    /// The label the ecosystem gave, in quotes, or that there is none.
    #[must_use]
    pub fn label(&self) -> String {
        words::quoted(self.label.as_deref())
    }

    /// What names it in the question before the removal, each with its heading. The label is
    /// the last and stands alone: it is what the ecosystem says about itself.
    #[must_use]
    pub fn facts(&self) -> [(&'static str, String); 4] {
        [
            ("Vendor", self.vendor()),
            ("Fabric id", words::or_unknown(self.fabric_id.as_deref())),
            ("Fabric index", words::number(self.fabric_index)),
            ("Label it gave itself", self.label()),
        ]
    }

    /// The request that takes the bridge out of it. It repeats the ids of this very entry,
    /// which the service compares before it removes anything. `None` for the service's own
    /// controller, for an entry that is not said to be another one, and for one without the
    /// ids that confirm it.
    #[must_use]
    pub fn removal(&self) -> Option<Request> {
        if self.ours != Some(false) {
            return None;
        }
        let fabric_id = self.fabric_id.as_deref().filter(|id| {
            (1..=16).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        })?;
        Some(Request::remove_fabric(
            self.fabric_index?,
            self.vendor_id?,
            fabric_id,
        ))
    }
}

/// The list as the service gave it last, and the removal the user is asked about.
///
/// Each question for the list has a number, and an answer that is older than what the page has
/// learned since is dropped.
#[derive(Debug, Clone, Default)]
pub struct Paired {
    asked: u64,
    known: u64,
    list: Option<Result<Ecosystems, Failure>>,
    /// The entry as it was shown, and whether it was the only one then.
    confirming: Option<(Ecosystem, bool)>,
    notice: Option<(String, Tone)>,
}

impl Paired {
    /// The number of a new question for the list.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<Ecosystems, Failure>) {
        if number > self.known {
            self.known = number;
            self.list = Some(answer);
        }
    }

    /// Asks the user about leaving `ecosystem`: the entry as it was shown, whatever the list
    /// says by the time the user answers.
    pub fn confirm(&mut self, ecosystem: Ecosystem) {
        self.notice = None;
        let last = matches!(&self.list, Some(Ok(list)) if list.has_only(&ecosystem));
        self.confirming = Some((ecosystem, last));
    }

    /// The bridge stays in the ecosystem.
    pub fn keep(&mut self) {
        self.confirming = None;
    }

    /// The user confirmed: the request for the entry that was asked about, which is then no
    /// longer asked about.
    pub fn confirmed(&mut self) -> Option<Request> {
        self.confirming.take()?.0.removal()
    }

    /// Takes the answer to a removal. The list from before it no longer holds, however it
    /// ended, and has to be asked for again.
    pub fn removed<T>(&mut self, answer: Result<T, Failure>) {
        self.known = self.asked;
        self.list = None;
        self.notice = Some(match answer {
            Ok(_) => (String::from(REMOVED), Tone::Good),
            Err(failure) => {
                let mut text = refusal(&failure);
                if failure.is_unanswered() {
                    text.push(' ');
                    text.push_str(PERHAPS_REMOVED);
                }
                (text, Tone::Bad)
            }
        });
    }

    /// Drops everything that is known, as when the token is forgotten: what was asked for with
    /// it is not shown without it, and an answer that is still under way is not taken.
    pub fn forget(&mut self) {
        *self = Self {
            asked: self.asked,
            known: self.asked,
            ..Self::default()
        };
    }

    /// The list as it was read last, or why it could not be; `None` while it is asked for.
    #[must_use]
    pub const fn list(&self) -> Option<&Result<Ecosystems, Failure>> {
        self.list.as_ref()
    }

    /// The ecosystem the user is asked about.
    #[must_use]
    pub fn confirming(&self) -> Option<&Ecosystem> {
        self.confirming.as_ref().map(|(ecosystem, _)| ecosystem)
    }

    /// What the removal the user is asked about means.
    #[must_use]
    pub fn meaning(&self) -> Option<String> {
        let (_, last) = self.confirming.as_ref()?;
        Some(if *last {
            format!("{NOT_TOLD} {LAST}")
        } else {
            String::from(NOT_TOLD)
        })
    }

    /// What came of the last removal.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

/// What is said above the list.
pub const ABOUT: &str = "The bridge has one place for each of these. Apple has two entries for \
    one home, Apple Home and Apple Keychain; to leave Apple, remove both.";

/// What is said in place of the list without a token.
pub const LIST_NEEDS_TOKEN: &str = "The list needs the management token (`management.token` in \
    the configuration of the service). Enter it at the top right. On the machine itself, \
    `matter-rs fabrics` does the same without a token.";

/// What is said when the bridge is in no ecosystem.
pub const NO_ECOSYSTEM: &str = "The bridge is paired with no ecosystem.";

const NOT_TOLD: &str = "The ecosystem is not told. It may go on showing the devices as \
    unreachable until the bridge is removed there as well.";

const LAST: &str = "It is the last one: the bridge is paired with no ecosystem afterwards and \
    opens its commissioning window by itself.";

const REMOVED: &str = "The bridge was taken out of the ecosystem. Remove it in the app of that \
    ecosystem as well.";

/// What is added when nobody knows whether the bridge was taken out.
const PERHAPS_REMOVED: &str = "The bridge may have been taken out all the same; the list is \
    read again.";

/// Why the list could not be read or nothing was removed, and what to do about it.
#[must_use]
pub fn refusal(failure: &Failure) -> String {
    if failure.is_token_not_configured() {
        return String::from(LIST_NEEDS_TOKEN);
    }
    let own = match failure.code.as_str() {
        "unknown_fabric" => {
            "The bridge is not in this ecosystem any more. Nothing was removed; the list is read \
             again."
        }
        "fabric_changed" => {
            "The entry is no longer the ecosystem that was confirmed. Nothing was removed; the \
             list is read again."
        }
        "own_fabric" => {
            "This entry is the controller of this service itself and is not removed. Nothing was \
             changed."
        }
        "confirmation_missing" => {
            "The removal did not name the vendor id and the fabric id of the ecosystem. Nothing \
             was removed; choose it from the list again."
        }
        _ => "",
    };
    if !own.is_empty() {
        return String::from(own);
    }
    let mut said = visible(&sentence(failure.message.trim()));
    if !said.ends_with(['.', '!', '?']) {
        said.push('.');
    }
    said
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Ecosystem, Ecosystems, LAST, NOT_TOLD, Paired, Read, refusal};
    use crate::api::{Failure, Response, parse};
    use crate::text::Tone;

    fn listed() -> Ecosystems {
        parse(&Response {
            status: 200,
            body: json!({"fabrics": [
                {"fabric_index": 1, "vendor_id": 24582, "vendor_name": "Google",
                 "fabric_id": "00000000000011AA", "label": "", "ours": false},
                {"fabric_index": 3, "vendor_id": 65521, "vendor_name": null,
                 "fabric_id": "00000000000022BB", "label": "Flat\u{202e}", "ours": false},
                {"fabric_index": null, "vendor_id": 65521, "vendor_name": null,
                 "fabric_id": "00000000000000C0", "label": "matter-rs", "ours": true},
            ]})
            .to_string(),
        })
        .expect("an answer of the API")
    }

    fn refused(status: u16, code: &str) -> Failure {
        parse::<Ecosystems>(&Response {
            status,
            body: json!({"error": code, "message": "the message"}).to_string(),
        })
        .unwrap_err()
    }

    fn entries() -> Vec<Ecosystem> {
        listed().fabrics.expect("a list")
    }

    fn paired() -> Paired {
        let mut paired = Paired::default();
        let number = paired.ask();
        paired.answered(number, Ok(listed()));
        paired
    }

    #[test]
    fn a_known_vendor_has_a_name_and_every_one_its_id() {
        let entries = entries();
        assert_eq!(entries[0].vendor(), "Google, 0x6006 (24582)");
        assert_eq!(entries[1].vendor(), "0xFFF1 (65521)");
        assert_eq!(entries[0].label(), "none");
        // The label is somebody else's text: nothing in it reorders the page.
        assert!(!entries[1].label().contains('\u{202e}'));
        assert_eq!(Ecosystem::default().vendor(), "unknown");
    }

    #[test]
    fn a_name_of_more_than_one_word_is_shown_as_it_is() {
        for (id, name, shown) in [
            (4939, "Home Assistant", "Home Assistant, 0x134B (4939)"),
            (4996, "Apple Keychain", "Apple Keychain, 0x1384 (4996)"),
        ] {
            let entry = Ecosystem::read(&json!({"vendor_id": id, "vendor_name": name})).unwrap();
            assert_eq!(entry.vendor(), shown);
        }
    }

    #[test]
    fn a_removal_is_asked_about_and_names_the_ids_that_were_shown() {
        let mut paired = paired();
        let google = entries()[0].clone();
        paired.confirm(google.clone());
        assert_eq!(paired.confirming(), Some(&google));
        assert_eq!(paired.meaning().as_deref(), Some(NOT_TOLD));
        paired.keep();
        assert_eq!(paired.confirming(), None);
        assert_eq!(paired.confirmed(), None);

        paired.confirm(google);
        // Whatever the list says by then.
        let number = paired.ask();
        paired.answered(number, Ok(Ecosystems::default()));
        let request = paired.confirmed().expect("a request");
        assert_eq!(
            request.path,
            "/api/v1/pairing/fabrics/1?vendor_id=24582&fabric_id=00000000000011AA"
        );
        assert_eq!(paired.confirming(), None);

        // The list is asked for again, and an answer from before the removal is not taken.
        let before = paired.ask();
        paired.removed(Ok(()));
        assert!(paired.list().is_none());
        assert_eq!(paired.notice().unwrap().1, Tone::Good);
        paired.answered(before, Ok(listed()));
        assert!(paired.list().is_none());
        let after = paired.ask();
        paired.answered(after, Ok(listed()));
        assert!(paired.list().is_some());
    }

    #[test]
    fn the_last_ecosystem_says_what_happens_next() {
        let mut list = listed();
        list.fabrics.as_mut().unwrap().remove(1);
        let mut paired = Paired::default();
        let number = paired.ask();
        paired.answered(number, Ok(list));
        paired.confirm(entries()[0].clone());
        // The own fabric is no ecosystem that would be left.
        let meaning = paired.meaning().unwrap();
        assert!(meaning.contains(NOT_TOLD) && meaning.contains(LAST));
    }

    #[test]
    fn only_another_ecosystem_with_its_ids_can_be_removed() {
        let entries = entries();
        assert!(entries[0].removal().is_some());
        assert_eq!(entries[2].removal(), None, "the own controller");
        let changed = |change: fn(&mut Ecosystem)| {
            let mut entry = entries[0].clone();
            change(&mut entry);
            entry.removal()
        };
        assert_eq!(changed(|entry| entry.ours = None), None);
        assert_eq!(changed(|entry| entry.ours = Some(true)), None);
        assert_eq!(changed(|entry| entry.fabric_index = None), None);
        assert_eq!(changed(|entry| entry.vendor_id = None), None);
        assert_eq!(changed(|entry| entry.fabric_id = None), None);
        assert_eq!(
            changed(|entry| entry.fabric_id = Some("1&x=2".into())),
            None
        );
    }

    #[test]
    fn each_refusal_says_that_nothing_was_removed_or_what_to_do() {
        let mut said = Vec::new();
        for (status, code) in [
            (404, "unknown_fabric"),
            (409, "fabric_changed"),
            (409, "own_fabric"),
            (400, "confirmation_missing"),
        ] {
            let mut paired = paired();
            paired.confirm(entries()[0].clone());
            paired.removed::<()>(Err(refused(status, code)));
            let (text, tone) = paired.notice().unwrap().clone();
            assert_eq!(tone, Tone::Bad);
            assert!(text.contains("Nothing was"), "{text}");
            said.push(text);
        }
        said.dedup();
        assert_eq!(said.len(), 4);
        assert_eq!(
            refusal(&refused(503, "fabrics_unavailable")),
            "The message."
        );
        assert!(refusal(&refused(403, "token_required")).contains("matter-rs fabrics"));

        let mut paired = paired();
        paired.removed::<()>(Err(Failure::unreachable("no answer")));
        assert!(
            paired
                .notice()
                .unwrap()
                .0
                .contains("may have been taken out")
        );
    }

    #[test]
    fn nothing_is_left_when_the_token_is_forgotten() {
        let mut paired = paired();
        paired.confirm(entries()[0].clone());
        let under_way = paired.ask();
        paired.forget();
        paired.answered(under_way, Ok(listed()));
        assert!(paired.list().is_none());
        assert_eq!(paired.confirming(), None);
        assert_eq!(paired.meaning(), None);
    }

    #[test]
    fn an_answer_without_a_list_is_not_an_empty_list() {
        let read = |body: &str| {
            parse::<Ecosystems>(&Response {
                status: 200,
                body: body.to_owned(),
            })
            .unwrap()
            .fabrics
        };
        assert_eq!(read("{}"), None);
        assert_eq!(read(r#"{"fabrics": []}"#), Some(Vec::new()));
    }
}
