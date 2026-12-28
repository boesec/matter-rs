//! What the controller page knows: whether there is a controller, its state, and the
//! commissioning it follows.

use super::{Commissioning, Controller};
use crate::api::{Failure, Status};

/// Whether the service has a controller, as far as it says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Presence {
    /// The service was not asked yet.
    #[default]
    Asking,
    /// The service did not say; why.
    Unknown(Failure),
    /// The service runs as a bridge.
    Bridge,
    /// The service runs in controller mode.
    Controller,
}

impl Presence {
    /// What is known after an answer of `GET /status`. A service that does not say its mode is
    /// a build without the controller or an older one: a bridge. One that does not answer for
    /// a moment is still what it was.
    #[must_use]
    pub fn after(self, answer: &Result<Status, Failure>) -> Self {
        match answer {
            Ok(status) if status.mode.as_deref() == Some("controller") => Self::Controller,
            Ok(_) => Self::Bridge,
            Err(failure)
                if failure.status == 0 && matches!(self, Self::Bridge | Self::Controller) =>
            {
                self
            }
            Err(failure) => Self::Unknown(failure.clone()),
        }
    }

    /// Whether the navigation offers the page: unless the service says that it is a bridge, or
    /// was not asked yet. One that refuses to say, for want of the token, may well have a
    /// controller, and the page then says what is missing.
    #[must_use]
    pub fn is_offered(&self) -> bool {
        matches!(self, Self::Controller | Self::Unknown(_))
    }
}

/// The state of the controller as the page shows it, kept from one answer to the next.
///
/// The page asks for the state again and again, more often while a commissioning runs, and an
/// answer may arrive after a later one or after the answer to something the user did
/// meanwhile. Every question therefore gets a number ([`Board::ask`]), and an answer to a
/// question that was asked before the last thing the page learned is dropped.
#[derive(Debug, Clone, Default)]
pub struct Board {
    asked: u64,
    known: u64,
    controller: Option<Controller>,
    failure: Option<Failure>,
    commissioning: Option<Commissioning>,
    lost: bool,
}

impl Board {
    /// The number of a new question for the state.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// The number of the last question for the state.
    #[must_use]
    pub const fn asked(&self) -> u64 {
        self.asked
    }

    /// The number of the question whose answer is known: what the state says is not older.
    #[must_use]
    pub const fn known(&self) -> u64 {
        self.known
    }

    /// Takes the answer of `GET /controller` to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<Controller, Failure>) {
        if number <= self.known {
            return;
        }
        self.known = number;
        match answer {
            Ok(mut controller) => {
                let commissioning = controller.commissioning.take();
                // A service that no longer knows the commissioning that ran was restarted:
                // how it ended cannot be told.
                self.lost = commissioning.is_none() && (self.lost || self.is_following());
                self.commissioning = commissioning;
                self.controller = Some(controller);
                self.failure = None;
            }
            Err(failure) => {
                if failure.is_not_controller_mode() {
                    self.controller = None;
                    self.commissioning = None;
                }
                self.failure = Some(failure);
            }
        }
    }

    /// Takes a commissioning the service answered with when it was started or cancelled.
    pub fn commissioning_answered(&mut self, commissioning: Commissioning) {
        self.known = self.asked;
        self.lost = false;
        self.commissioning = Some(commissioning);
    }

    /// The last state the service told, without its commissioning.
    #[must_use]
    pub const fn controller(&self) -> Option<&Controller> {
        self.controller.as_ref()
    }

    /// Why the service did not answer the last question; what it told before is still there.
    #[must_use]
    pub const fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// The commissioning that runs, or the last one that ended.
    #[must_use]
    pub const fn commissioning(&self) -> Option<&Commissioning> {
        self.commissioning.as_ref()
    }

    /// Whether a commissioning runs whose progress is worth asking for often.
    #[must_use]
    pub fn is_following(&self) -> bool {
        self.commissioning
            .as_ref()
            .is_some_and(Commissioning::is_running)
    }

    /// Whether the service forgot the commissioning the page followed before it ended.
    #[must_use]
    pub const fn is_lost(&self) -> bool {
        self.lost
    }

    /// Whether the controller takes requests, as far as is known.
    #[must_use]
    pub fn is_operable(&self) -> bool {
        self.controller
            .as_ref()
            .is_some_and(Controller::is_operable)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Board, Presence};
    use crate::api::{Failure, Response, Status, parse};
    use crate::controller::{Commissioning, Controller};

    fn commissioning(id: u64, state: &str, steps: &[&str]) -> Commissioning {
        serde_json::from_value(json!({"id": id, "state": state, "steps": steps})).unwrap()
    }

    fn state(commissioning: &serde_json::Value) -> Controller {
        serde_json::from_value(json!({"state": "running", "commissioning": commissioning})).unwrap()
    }

    fn refused(status: u16, code: &str) -> Failure {
        parse::<Status>(&Response {
            status,
            body: json!({"error": code, "message": "m"}).to_string(),
        })
        .unwrap_err()
    }

    fn status(body: &serde_json::Value) -> Result<Status, Failure> {
        parse(&Response {
            status: 200,
            body: body.to_string(),
        })
    }

    #[test]
    fn the_page_is_there_in_controller_mode_only() {
        let asking = Presence::default();
        assert!(!asking.is_offered());
        let controller = asking
            .clone()
            .after(&status(&json!({"mode": "controller"})));
        assert!(controller.is_offered());
        // A bridge, a service that says no mode, and a mode this version does not know.
        for body in [
            json!({"mode": "bridge", "controller": null}),
            json!({"version": "0.1.0"}),
            json!({"mode": "relay"}),
        ] {
            let bridge = controller.clone().after(&status(&body));
            assert_eq!(bridge, Presence::Bridge);
            assert!(!bridge.is_offered());
        }
        // A service that does not answer for a moment is what it was; one that refuses is not
        // known.
        let down = Err(Failure::unreachable("down"));
        assert!(controller.clone().after(&down).is_offered());
        assert!(matches!(asking.after(&down), Presence::Unknown(_)));
        let unauthorized = refused(401, "unauthorized");
        assert_eq!(
            controller.after(&Err(unauthorized.clone())),
            Presence::Unknown(unauthorized)
        );
    }

    #[test]
    fn a_service_that_wants_a_token_is_offered_the_page_before_it_has_answered() {
        let unauthorized = Err(refused(401, "unauthorized"));
        let locked = Presence::default().after(&unauthorized);
        assert!(
            locked.is_offered(),
            "the page says that the token is missing"
        );
        // The token shows what the service is.
        for (mode, offered) in [("controller", true), ("bridge", false)] {
            let known = locked.clone().after(&status(&json!({"mode": mode})));
            assert_eq!(known.is_offered(), offered, "{mode}");
        }
    }

    #[test]
    fn a_commissioning_is_followed_to_its_end() {
        let mut board = Board::default();
        assert!(!board.is_operable() && !board.is_following());
        let first = board.ask();
        board.answered(first, Ok(state(&json!(null))));
        assert!(board.is_operable() && !board.is_following() && !board.is_lost());

        // The state asked for before the start arrives after it: it says nothing new.
        let early = board.ask();
        board.commissioning_answered(commissioning(1, "running", &[]));
        assert!(board.is_following());
        board.answered(early, Ok(state(&json!(null))));
        assert!(board.is_following() && !board.is_lost());

        let (second, third) = (board.ask(), board.ask());
        board.answered(
            third,
            Ok(state(&json!({"id": 1, "state": "running", "steps": ["discovering", "establishing-pase"]}))),
        );
        board.answered(
            second,
            Ok(state(
                &json!({"id": 1, "state": "running", "steps": ["discovering"]}),
            )),
        );
        assert_eq!(board.commissioning().unwrap().steps.len(), 2);

        // Cancelled: the answer still says running, the next state says how it ended.
        board.commissioning_answered(commissioning(1, "running", &["discovering"]));
        let last = board.ask();
        board.answered(last, Ok(state(&json!({"id": 1, "state": "cancelled"}))));
        assert!(!board.is_following() && !board.is_lost());
        assert_eq!(
            board.commissioning().unwrap().state.as_deref(),
            Some("cancelled")
        );
    }

    #[test]
    fn a_page_that_is_loaded_again_finds_the_running_commissioning() {
        let mut board = Board::default();
        let number = board.ask();
        board.answered(number, Ok(state(&json!({"id": 9, "state": "running"}))));
        assert!(board.is_following());
        assert_eq!(board.commissioning().unwrap().id, Some(9));
    }

    #[test]
    fn a_failed_question_keeps_what_is_known() {
        let mut board = Board::default();
        let number = board.ask();
        board.answered(number, Ok(state(&json!({"id": 9, "state": "running"}))));
        let number = board.ask();
        board.answered(number, Err(Failure::unreachable("down")));
        assert!(board.failure().is_some());
        assert!(board.is_following() && board.controller().is_some());
        let number = board.ask();
        board.answered(number, Ok(state(&json!({"id": 9, "state": "succeeded"}))));
        assert!(board.failure().is_none() && !board.is_following());

        // Restarted as a bridge: nothing of the controller is left.
        let number = board.ask();
        board.answered(number, Err(refused(409, "not_controller_mode")));
        assert!(board.controller().is_none() && board.commissioning().is_none());
        assert!(board.failure().unwrap().is_not_controller_mode());
    }

    #[test]
    fn a_restarted_service_lost_the_commissioning() {
        let mut board = Board::default();
        board.commissioning_answered(commissioning(1, "running", &[]));
        let number = board.ask();
        board.answered(number, Ok(state(&json!(null))));
        assert!(board.is_lost() && !board.is_following());
        // It stays said until another commissioning is there.
        let number = board.ask();
        board.answered(number, Ok(state(&json!(null))));
        assert!(board.is_lost());
        board.commissioning_answered(commissioning(1, "running", &[]));
        assert!(!board.is_lost());
    }

    #[test]
    fn a_controller_that_does_not_run_takes_no_requests() {
        for (state, operable) in [
            ("running", true),
            ("resting", true),
            ("failed", false),
            ("stopping", false),
            ("stopped", false),
        ] {
            let mut board = Board::default();
            let number = board.ask();
            let answer = serde_json::from_value(json!({"state": state})).unwrap();
            board.answered(number, Ok(answer));
            assert_eq!(board.is_operable(), operable, "{state}");
        }
    }
}
