//! The broker's answers to the subscriptions of a connection.
//!
//! A `SUBACK` names a packet id and one return code per filter, in the order of the request.
//! The client assigns the id when it sends the request, and reports it then, in the order in
//! which the requests were handed to it. So a request is followed through two queues: handed
//! to the client, then sent under an id and waiting for its answer. A lost connection costs
//! the requests the client had not sent yet: it drops them before the next connection. Those
//! it had sent already but not reported yet are reported late, after the reconnect, and are
//! only counted so that the later ones keep their place.

use std::collections::VecDeque;

use rumqttc::SubscribeReasonCode;

/// How many refused topics the warning names before it only counts the others.
const NAMED: usize = 5;

/// What the broker answered to one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) granted: usize,
    pub(crate) refused: usize,
    /// Topics for which the answer had no code.
    pub(crate) unanswered: usize,
}

/// The subscription requests on their way.
#[derive(Debug, Default)]
pub(crate) struct Subscriptions {
    /// Handed to the client, not reported as sent yet. A request of a lost connection is
    /// empty: it is followed no further.
    queued: VecDeque<Vec<String>>,
    /// Sent under a packet id, not answered yet.
    awaiting: VecDeque<(u16, Vec<String>)>,
    /// The topics the broker refused on this connection that no warning has named yet.
    refused: Vec<String>,
    /// Whether this connection had its warning.
    warned: bool,
}

impl Subscriptions {
    /// The client took a request for these topics.
    pub(crate) fn queued(&mut self, topics: Vec<String>) {
        self.queued.push_back(topics);
    }

    /// The client sent the oldest request that was queued, under `pkid`.
    pub(crate) fn sent(&mut self, pkid: u16) {
        if let Some(topics) = self.queued.pop_front()
            && !topics.is_empty()
        {
            self.awaiting.push_back((pkid, topics));
        }
    }

    /// The broker's answer to the request `pkid`; `None` for one that is not waited for.
    pub(crate) fn answered(&mut self, pkid: u16, codes: &[SubscribeReasonCode]) -> Option<Answer> {
        let position = self.awaiting.iter().position(|(id, _)| *id == pkid)?;
        let (_, topics) = self.awaiting.remove(position)?;
        let mut answer = Answer {
            granted: 0,
            refused: 0,
            unanswered: topics.len().saturating_sub(codes.len()),
        };
        for (topic, code) in topics.into_iter().zip(codes) {
            if matches!(code, SubscribeReasonCode::Failure) {
                answer.refused += 1;
                if !self.warned {
                    self.refused.push(topic);
                }
            } else {
                answer.granted += 1;
            }
        }
        Some(answer)
    }

    /// The topics to warn about, once per connection: what was refused when every request is
    /// answered, so that the requests of a connect are named together.
    pub(crate) fn warning(&mut self) -> Option<String> {
        if !self.queued.is_empty() || !self.awaiting.is_empty() {
            return None;
        }
        self.take_warning()
    }

    fn take_warning(&mut self) -> Option<String> {
        if self.refused.is_empty() {
            return None;
        }
        self.warned = true;
        let mut topics = core::mem::take(&mut self.refused);
        let more = topics.len().saturating_sub(NAMED);
        topics.truncate(NAMED);
        let mut names = topics.join(", ");
        if more > 0 {
            names = format!("{names} and {more} more");
        }
        Some(names)
    }

    /// A new connection: it warns about its own refusals.
    pub(crate) fn connected(&mut self) {
        self.refused.clear();
        self.warned = false;
    }

    /// The connection is lost. `unreported` requests were sent but not reported as sent yet;
    /// the `discarded` ones after them were never sent. Returns a warning that was still
    /// waiting for other answers.
    pub(crate) fn lost(&mut self, unreported: usize, discarded: usize) -> Option<String> {
        let warning = self.take_warning();
        self.awaiting.clear();
        let unreported = unreported.min(self.queued.len());
        for topics in self.queued.iter_mut().take(unreported) {
            topics.clear();
        }
        let end = unreported.saturating_add(discarded).min(self.queued.len());
        self.queued.drain(unreported..end);
        warning
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rumqttc::{QoS, SubscribeReasonCode};

    use super::{Answer, Subscriptions};

    const OK: SubscribeReasonCode = SubscribeReasonCode::Success(QoS::AtMostOnce);
    const NO: SubscribeReasonCode = SubscribeReasonCode::Failure;

    fn topics(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn answer(granted: usize, refused: usize, unanswered: usize) -> Answer {
        Answer {
            granted,
            refused,
            unanswered,
        }
    }

    #[test]
    fn answers_are_matched_by_packet_id_and_the_warning_waits_for_all() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.queued(topics(&["a", "b"]));
        subscriptions.queued(topics(&["c"]));
        subscriptions.sent(1);
        subscriptions.sent(2);
        assert_eq!(subscriptions.answered(2, &[NO]), Some(answer(0, 1, 0)));
        assert_eq!(subscriptions.warning(), None);
        assert_eq!(subscriptions.answered(1, &[NO, OK]), Some(answer(1, 1, 0)));
        assert_eq!(subscriptions.warning().as_deref(), Some("c, a"));
    }

    #[test]
    fn one_warning_per_connection_names_a_few_and_counts_the_rest() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.queued(topics(&["a", "b", "c", "d", "e", "f", "g"]));
        subscriptions.sent(1);
        subscriptions.answered(1, &[NO; 7]);
        assert_eq!(
            subscriptions.warning().as_deref(),
            Some("a, b, c, d, e and 2 more")
        );
        subscriptions.queued(topics(&["h"]));
        subscriptions.sent(2);
        assert_eq!(subscriptions.answered(2, &[NO]), Some(answer(0, 1, 0)));
        assert_eq!(subscriptions.warning(), None);
        subscriptions.connected();
        subscriptions.queued(topics(&["h"]));
        subscriptions.sent(3);
        subscriptions.answered(3, &[NO]);
        assert_eq!(subscriptions.warning().as_deref(), Some("h"));
    }

    #[test]
    fn an_answer_with_an_unexpected_number_of_codes_is_taken_as_far_as_it_goes() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.queued(topics(&["a", "b", "c"]));
        subscriptions.sent(1);
        assert_eq!(subscriptions.answered(1, &[OK]), Some(answer(1, 0, 2)));
        subscriptions.queued(topics(&["d"]));
        subscriptions.sent(2);
        assert_eq!(subscriptions.answered(2, &[OK, NO]), Some(answer(1, 0, 0)));
        assert_eq!(subscriptions.answered(2, &[NO]), None);
        assert_eq!(subscriptions.answered(9, &[]), None);
        assert_eq!(subscriptions.warning(), None);
    }

    #[test]
    fn a_lost_connection_drops_the_unsent_requests_and_keeps_the_order() {
        let mut subscriptions = Subscriptions::default();
        for name in ["answered never", "unreported", "discarded", "later"] {
            subscriptions.queued(topics(&[name]));
        }
        subscriptions.sent(1);
        assert_eq!(subscriptions.lost(1, 1), None);
        subscriptions.connected();
        // The late report of the unreported one, then the one queued after the loss.
        subscriptions.sent(2);
        subscriptions.sent(3);
        assert_eq!(subscriptions.answered(1, &[NO]), None);
        assert_eq!(subscriptions.answered(2, &[NO]), None);
        assert_eq!(subscriptions.answered(3, &[NO]), Some(answer(0, 1, 0)));
        assert_eq!(subscriptions.warning().as_deref(), Some("later"));
    }

    #[test]
    fn a_loss_reports_a_warning_that_still_waited() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.queued(topics(&["a"]));
        subscriptions.queued(topics(&["b"]));
        subscriptions.sent(1);
        subscriptions.sent(2);
        subscriptions.answered(1, &[NO]);
        assert_eq!(subscriptions.lost(0, 0).as_deref(), Some("a"));
    }

    proptest! {
        #[test]
        fn no_sequence_of_events_panics(
            steps in prop::collection::vec((0_u8..5, 0_u16..4, 0_usize..6), 0..60)
        ) {
            let mut subscriptions = Subscriptions::default();
            for (step, pkid, count) in steps {
                match step {
                    0 => subscriptions.queued(vec![String::from("t"); count]),
                    1 => subscriptions.sent(pkid),
                    2 => {
                        subscriptions.answered(pkid, &vec![NO; count]);
                    }
                    3 => {
                        subscriptions.lost(usize::from(pkid), count);
                    }
                    _ => subscriptions.connected(),
                }
                subscriptions.warning();
            }
        }
    }
}
