//! The commissioning window of the node itself, as the pairing page shows it, and with
//! [`Paired`] the ecosystems it is paired with.
//!
//! The page asks the service every few seconds and shows what it says: the window may be
//! opened and closed by anybody (the command line, MQTT, a controller, a commissioning that
//! ends), and the page keeps no opinion of its own. Unknown, closed and open are three
//! different things here, and so are "no time left" and "the time left is not known".
//!
//! Nothing of this module ever holds a pairing code.

use core::time::Duration;

use crate::api::{Failure, Pairing, Request};
use crate::text::Tone;

pub use crate::controller::{
    DEFAULT_WINDOW_MINUTES, ECOSYSTEMS_ABOUT, Ecosystem, Ecosystems, LIST_NEEDS_TOKEN,
    NO_ECOSYSTEM, Paired, WINDOW_MINUTES, ecosystem_refusal,
};

/// What is known about the commissioning window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowState {
    /// The service did not say: it did not answer, or the node does not run.
    Unknown,
    /// No window is open: no code is accepted.
    Closed,
    /// A window is open that takes the node's own code.
    Open,
    /// A window is open that takes a code of its own, which only its opener has.
    OpenForAnotherCode,
}

impl WindowState {
    fn of(pairing: &Pairing) -> Self {
        match (pairing.window_open, pairing.window_kind.as_deref()) {
            (None, _) => Self::Unknown,
            (Some(false), _) => Self::Closed,
            (Some(true), Some("enhanced")) => Self::OpenForAnotherCode,
            (Some(true), _) => Self::Open,
        }
    }

    /// The state in a word.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Closed => "closed",
            Self::Open | Self::OpenForAnotherCode => "open",
        }
    }
}

/// The time an open window has left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Left {
    left: Duration,
    /// The clock when `left` was right.
    seen: Duration,
}

/// The pairing page: what the service said last, the time that runs, and what came of the last
/// request.
///
/// Each question has a number, and an answer that is older than what the page has learned
/// since is dropped: one that was under way while the window was opened would show it closed.
#[derive(Debug, Clone, Default)]
pub struct Board {
    asked: u64,
    known: u64,
    answer: Option<Result<Pairing, Failure>>,
    left: Option<Left>,
    notice: Option<String>,
}

impl Board {
    /// The number of a new question for the state.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`, which was sent at `sent`; the clock says
    /// `now`. The time left runs from the moment of the question, so that it is never shown
    /// longer than it is.
    pub fn answered(
        &mut self,
        number: u64,
        sent: Duration,
        now: Duration,
        answer: Result<Pairing, Failure>,
    ) {
        if number <= self.known {
            return;
        }
        self.known = number;
        let before = self.state();
        self.left = answer
            .as_ref()
            .ok()
            .filter(|pairing| pairing.window_open == Some(true))
            .and_then(|pairing| pairing.window_seconds_left)
            .map(|seconds| Left {
                left: Duration::from_secs(seconds),
                seen: sent,
            });
        self.answer = Some(answer);
        self.tick(now);
        // What came of a request is not news any more once the window changed after it.
        if before != self.state() {
            self.notice = None;
        }
    }

    /// The clock says `now`: the time left runs. A clock that was set back does not lengthen
    /// it. At its end the service says what became of the window.
    pub fn tick(&mut self, now: Duration) {
        if let Some(left) = &mut self.left {
            left.left = left.left.saturating_sub(now.saturating_sub(left.seen));
            left.seen = now;
        }
    }

    /// The window is asked to be opened or closed: what was said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to a request to open or close the window. The state from before it no
    /// longer holds and has to be asked for again, however the request ended.
    pub fn acted<T>(&mut self, answer: Result<T, Failure>) {
        self.known = self.asked;
        self.notice = answer.err().map(|failure| {
            if failure.is_token_not_configured() {
                format!(
                    "{} On the machine itself, `matter-rs commissioning open` opens the window.",
                    sentence(&failure.message)
                )
            } else {
                sentence(&failure.message)
            }
        });
    }

    /// What the service said last, or why it did not; `None` before the first answer.
    #[must_use]
    pub const fn answer(&self) -> Option<&Result<Pairing, Failure>> {
        self.answer.as_ref()
    }

    fn pairing(&self) -> Option<&Pairing> {
        self.answer.as_ref()?.as_ref().ok()
    }

    /// What is known about the window.
    #[must_use]
    pub fn state(&self) -> WindowState {
        self.pairing().map_or(WindowState::Unknown, WindowState::of)
    }

    /// The whole seconds the window has left, a begun one included; `None` without a window
    /// and when the service does not know.
    #[must_use]
    pub fn seconds_left(&self) -> Option<u64> {
        let left = self.left?.left;
        Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    /// The places of the node when every one of them is taken. `None` when one is free and
    /// when that is not known: the service then decides.
    #[must_use]
    pub fn full(&self) -> Option<u64> {
        let pairing = self.pairing()?;
        let max = pairing.max_fabrics?;
        (pairing.fabric_count? >= max).then_some(max)
    }

    /// Whether opening a window is offered: not while the node's own code is accepted already.
    #[must_use]
    pub fn offers_opening(&self) -> bool {
        self.state() != WindowState::Open
    }

    /// Whether a window can be opened now.
    #[must_use]
    pub fn can_open(&self) -> bool {
        self.offers_opening() && self.state() != WindowState::Unknown && self.full().is_none()
    }

    /// Whether there is a window to close.
    #[must_use]
    pub fn can_close(&self) -> bool {
        matches!(
            self.state(),
            WindowState::Open | WindowState::OpenForAnotherCode
        )
    }

    /// What the state of the window means for whoever wants to use the node's code; `None`
    /// before there is an answer and when there is a failure to show instead.
    #[must_use]
    pub fn meaning(&self) -> Option<(&'static str, Tone)> {
        let pairing = self.pairing()?;
        Some(match (WindowState::of(pairing), pairing.commissioned) {
            (WindowState::Unknown, _) => (
                "Whether the code is accepted is not known: the node is not running.",
                Tone::Neutral,
            ),
            (WindowState::Closed, Some(true)) => (
                "The code is not accepted now: the bridge is in an ecosystem already and its \
                 commissioning window is closed. Open the window to add the bridge to another \
                 ecosystem.",
                Tone::Warning,
            ),
            (WindowState::Closed, _) => (
                "The code is not accepted now: the commissioning window is closed. Open it to \
                 add the bridge to an ecosystem.",
                Tone::Warning,
            ),
            (WindowState::Open, Some(false)) => (
                "The code is accepted now. The bridge is in no ecosystem and opens its \
                 commissioning window by itself, when it starts and when the last ecosystem is \
                 removed.",
                Tone::Good,
            ),
            (WindowState::Open, _) => (
                "The code is accepted now: the commissioning window is open. It closes when an \
                 ecosystem has added the bridge or its time is up.",
                Tone::Good,
            ),
            (WindowState::OpenForAnotherCode, _) => (
                "The code of the bridge is not accepted now: an ecosystem opened a commissioning \
                 window with a code of its own, which that ecosystem shows. Opening the window \
                 here replaces it.",
                Tone::Warning,
            ),
        })
    }

    /// Why there is no pairing code to show; `None` when the service has it or does not say.
    #[must_use]
    pub fn no_code(&self) -> Option<&'static str> {
        (self.pairing()?.code_known == Some(false)).then_some(
            "This bridge does not know its pairing code: its configuration has only the \
             verifier of the passcode (`[node.passcode_verifier]`). The code is where the \
             passcode was made, for example on the label of the device.",
        )
    }

    /// Why no window can be opened, when every place is taken.
    #[must_use]
    pub fn no_place(&self) -> Option<String> {
        self.full().map(|max| {
            format!(
                "No further ecosystem can add the bridge: all of its {max} places are taken. \
                 Take the bridge out of one of the ecosystems listed below first."
            )
        })
    }

    /// Why the last request changed nothing.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
}

/// The request for a window of `minutes`, as chosen on the page; `None` for a time a window
/// cannot have.
#[must_use]
pub fn open_request(minutes: &str) -> Option<Request> {
    minutes
        .parse()
        .ok()
        .filter(|minutes| WINDOW_MINUTES.contains(minutes))
        .map(Request::open_own_window)
}

/// A message of the API as a sentence.
fn sentence(message: &str) -> String {
    let mut letters = message.chars();
    let first: String = letters
        .next()
        .map(|first| first.to_uppercase().collect())
        .unwrap_or_default();
    let end = if message.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    format!("{first}{}{end}", letters.as_str())
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use super::{Board, WindowState, open_request};
    use crate::api::{Failure, Pairing, Response, parse};
    use crate::text::Tone;

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn pairing(json: &str) -> Result<Pairing, Failure> {
        parse(&Response {
            status: 200,
            body: json.to_owned(),
        })
    }

    fn failure(status: u16, code: &str, message: &str) -> Failure {
        parse::<Pairing>(&Response {
            status,
            body: format!(r#"{{ "error": "{code}", "message": "{message}" }}"#),
        })
        .unwrap_err()
    }

    /// A board that was told `json` at second 100.
    fn told(json: &str) -> Board {
        let mut board = Board::default();
        let number = board.ask();
        board.answered(number, at(100), at(100), pairing(json));
        board
    }

    const CLOSED: &str = r#"{ "commissioned": true, "window_open": false, "window_kind": null,
        "window_seconds_left": null, "fabric_count": 1, "max_fabrics": 7 }"#;
    const OPEN: &str = r#"{ "commissioned": true, "window_open": true, "window_kind": "basic",
        "window_seconds_left": 900, "fabric_count": 1, "max_fabrics": 7 }"#;

    /// A bridge with only a verifier has no code to show, which is said in place of the button;
    /// its window works like any other.
    #[test]
    fn a_bridge_with_a_verifier_says_that_it_has_no_code() {
        let board = told(&OPEN.replace("{ ", r#"{ "code_known": false, "#));
        assert!(board.no_code().unwrap().contains("does not know"));
        assert!(board.can_close());
        for known in ["", r#""code_known": true, "#] {
            let board = told(&OPEN.replace("{ ", &format!("{{ {known}")));
            assert_eq!(board.no_code(), None);
        }
        assert_eq!(Board::default().no_code(), None);
    }

    #[test]
    fn a_closed_window_of_a_commissioned_bridge_says_that_the_code_is_not_accepted() {
        let board = told(CLOSED);
        assert_eq!(board.state(), WindowState::Closed);
        let (text, tone) = board.meaning().unwrap();
        assert!(text.starts_with("The code is not accepted now"), "{text}");
        assert_eq!(tone, Tone::Warning);
        assert!(board.can_open() && !board.can_close());
        assert_eq!(board.seconds_left(), None);
    }

    #[test]
    fn a_bridge_without_an_ecosystem_opens_its_window_by_itself() {
        let board = told(
            r#"{ "commissioned": false, "window_open": true, "window_kind": "basic",
                 "window_seconds_left": null, "fabric_count": 0, "max_fabrics": 7 }"#,
        );
        assert_eq!(board.state(), WindowState::Open);
        let (text, tone) = board.meaning().unwrap();
        // True of a node nobody added yet and of one whose last ecosystem just left it.
        assert!(
            text.ends_with(
                "The bridge is in no ecosystem and opens its commissioning window by itself, \
                 when it starts and when the last ecosystem is removed."
            ),
            "{text}"
        );
        assert_eq!(tone, Tone::Good);
        // How long it stays open is not known, and nothing is made up.
        assert_eq!(board.seconds_left(), None);
        assert!(board.can_close() && !board.offers_opening());

        // Its time is up, and nobody added it.
        let board = told(r#"{ "commissioned": false, "window_open": false }"#);
        let (text, _) = board.meaning().unwrap();
        assert!(text.starts_with("The code is not accepted now"), "{text}");
        assert!(!text.contains("already"), "{text}");
        assert!(board.can_open());
    }

    #[test]
    fn unknown_is_neither_open_nor_closed() {
        let board = Board::default();
        assert_eq!(board.state(), WindowState::Unknown);
        assert_eq!(board.state().word(), "unknown");
        assert_eq!(board.meaning(), None);
        assert!(!board.can_open() && !board.can_close());

        // The node does not run.
        let board = told(r#"{ "commissioned": null, "window_open": null }"#);
        assert_eq!(board.state(), WindowState::Unknown);
        assert_eq!(board.meaning().unwrap().1, Tone::Neutral);
        assert!(!board.can_open() && !board.can_close());

        // The service stopped answering: what it said before is not said on.
        let mut board = told(OPEN);
        let number = board.ask();
        board.answered(number, at(105), at(105), Err(Failure::unreachable("gone")));
        assert_eq!(board.state(), WindowState::Unknown);
        assert_eq!(board.seconds_left(), None);
        assert_eq!(board.meaning(), None);
        assert!(!board.can_open() && !board.can_close());
    }

    #[test]
    fn the_time_left_runs_and_is_corrected_by_the_service() {
        let mut board = told(OPEN);
        assert_eq!(board.seconds_left(), Some(900));
        board.tick(at(101) + Duration::from_millis(500));
        assert_eq!(board.seconds_left(), Some(899));
        // A clock that is set back gives no time.
        board.tick(at(50));
        assert_eq!(board.seconds_left(), Some(899));
        // The time the answer took counts.
        let number = board.ask();
        let shorter = OPEN.replace("900", "180");
        board.answered(number, at(60), at(63), pairing(&shorter));
        assert_eq!(board.seconds_left(), Some(177));
        board.tick(at(1000));
        assert_eq!(board.seconds_left(), Some(0));
        // Until the service says so the window is not said to be closed.
        assert_eq!(board.state(), WindowState::Open);
    }

    #[test]
    fn the_page_follows_what_somebody_else_does() {
        let mut board = told(CLOSED);
        let mut say = |json: &str| {
            let number = board.ask();
            board.answered(number, at(110), at(110), pairing(json));
            (board.state(), board.seconds_left())
        };
        assert_eq!(say(OPEN), (WindowState::Open, Some(900)));
        assert_eq!(say(CLOSED), (WindowState::Closed, None));
        let theirs = OPEN.replace("basic", "enhanced").replace("900", "null");
        assert_eq!(say(&theirs), (WindowState::OpenForAnotherCode, None));
        let (text, tone) = board.meaning().unwrap();
        assert!(
            text.starts_with("The code of the bridge is not accepted now"),
            "{text}"
        );
        assert_eq!(tone, Tone::Warning);
        assert!(board.can_open() && board.can_close());
    }

    #[test]
    fn an_answer_from_before_a_request_is_dropped() {
        let mut board = told(CLOSED);
        let early = board.ask();
        board.acted(Ok(()));
        let late = board.ask();
        board.answered(late, at(111), at(111), pairing(OPEN));
        board.answered(early, at(110), at(112), pairing(CLOSED));
        assert_eq!(board.state(), WindowState::Open);
        assert_eq!(board.notice(), None);
    }

    #[test]
    fn a_full_bridge_offers_no_window_and_says_why() {
        for places in [1, 5, 16] {
            let full = CLOSED
                .replace(
                    "\"fabric_count\": 1",
                    &format!("\"fabric_count\": {places}"),
                )
                .replace("\"max_fabrics\": 7", &format!("\"max_fabrics\": {places}"));
            let board = told(&full);
            assert!(!board.can_open());
            let text = board.no_place().unwrap();
            assert!(
                text.contains(&format!("all of its {places} places")),
                "{text}"
            );
            assert!(text.contains("listed below"), "{text}");
        }
        // Not known is not full: the service decides then.
        for json in [
            r#"{ "commissioned": true, "window_open": false, "fabric_count": 9 }"#,
            r#"{ "commissioned": true, "window_open": false, "max_fabrics": 0 }"#,
            CLOSED,
        ] {
            let board = told(json);
            assert_eq!(board.no_place(), None);
            assert!(board.can_open());
        }
    }

    #[test]
    fn a_refusal_is_said_until_something_changes() {
        let mut board = told(CLOSED);
        board.acted::<()>(Err(failure(
            409,
            "no_free_fabric",
            "the commissioning window was not opened: no place",
        )));
        assert_eq!(
            board.notice(),
            Some("The commissioning window was not opened: no place.")
        );
        // The same state again leaves it, a change takes it away, and so does a new request.
        let number = board.ask();
        board.answered(number, at(105), at(105), pairing(CLOSED));
        assert!(board.notice().is_some());
        let number = board.ask();
        board.answered(number, at(110), at(110), pairing(OPEN));
        assert_eq!(board.notice(), None);

        board.acted::<()>(Err(failure(403, "token_required", "it needs a token")));
        let text = board.notice().unwrap().to_owned();
        assert!(text.starts_with("It needs a token. "), "{text}");
        assert!(text.contains("`matter-rs commissioning open`"), "{text}");
        board.asking();
        assert_eq!(board.notice(), None);
    }

    #[test]
    fn only_times_a_window_can_have_are_asked_for() {
        for minutes in ["3", "15"] {
            let request = open_request(minutes).unwrap();
            assert_eq!(request.path, "/api/v1/pairing/window");
        }
        for minutes in ["2", "16", "", "-3", "five", "3.5"] {
            assert_eq!(open_request(minutes), None, "{minutes}");
        }
    }
}
