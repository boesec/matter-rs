//! What became of the parts that are to be bridged on.
//!
//! The settings of a node say which of its parts are to be bridged on; whether a part really
//! is a device of this node is known only to the adapter that bridges them
//! ([`bridged`](super::bridged)). It writes down here what came of every part it tried, and
//! the answers to an operator read it ([`outward`](super::outward)).
//!
//! A part nothing is written down for is [`Outcome::Unknown`]: the adapter has not come to it
//! yet, or its device has not reported what its kind requires. Nothing is assumed about it.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use matter_rs_adapter_api::Error;
use matter_rs_engine::{EndpointId, Error as EngineError, NodeId};

/// What became of a part that is to be bridged on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// It is a bridged device of this node.
    Bridged,
    /// It is not bridged on: this node has no endpoint left for it.
    NoRoom,
    /// It is not bridged on for another reason, which the log names.
    Refused,
    /// Not known yet.
    Unknown,
}

impl Outcome {
    /// The outcome as answers spell it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Bridged => "bridged",
            Self::NoRoom => "no-room",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }

    /// The outcome of a part the bridge refused with `error`.
    pub(crate) const fn of_refusal(error: &Error) -> Self {
        match error {
            Error::Bridge(
                matter_rs_bridge::Error::EndpointsExhausted
                | matter_rs_bridge::Error::Engine(EngineError::CapacityExceeded { .. }),
            ) => Self::NoRoom,
            _ => Self::Refused,
        }
    }
}

/// The outcomes by part, shared by the adapter that bridges the parts on and the answers.
#[derive(Debug, Default)]
pub(crate) struct Outcomes {
    parts: Mutex<BTreeMap<(NodeId, EndpointId), Outcome>>,
    /// The endpoint limit the node runs with, `node.max_endpoints` as it is counted; `None`
    /// when nobody said, and then no number is named to an operator.
    limit: Option<usize>,
}

impl Outcomes {
    /// The outcomes on a node that runs with the endpoint limit `limit`.
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            parts: Mutex::default(),
            limit: Some(limit),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<(NodeId, EndpointId), Outcome>> {
        self.parts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The least `node.max_endpoints` that has room for `waiting` parts that found none: the
    /// node is full then, so it is that many above the limit.
    pub(super) fn limit_for(&self, waiting: usize) -> Option<usize> {
        self.limit.map(|limit| limit.saturating_add(waiting))
    }

    /// [`limit_for`](Self::limit_for) the parts that are without room now.
    pub(super) fn limit_needed(&self) -> Option<usize> {
        let waiting = self
            .lock()
            .values()
            .filter(|outcome| **outcome == Outcome::NoRoom)
            .count();
        self.limit_for(waiting)
    }

    /// What became of the part.
    pub(crate) fn get(&self, node: NodeId, endpoint: EndpointId) -> Outcome {
        self.lock()
            .get(&(node, endpoint))
            .copied()
            .unwrap_or(Outcome::Unknown)
    }

    pub(super) fn set(&self, node: NodeId, endpoint: EndpointId, outcome: Outcome) {
        self.lock().insert((node, endpoint), outcome);
    }

    /// Nothing is known about the part any more.
    pub(super) fn forget(&self, node: NodeId, endpoint: EndpointId) {
        self.lock().remove(&(node, endpoint));
    }

    /// Nothing is known about any part any more.
    pub(super) fn clear(&self) {
        self.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_adapter_api::Error;
    use matter_rs_bridge::Error as BridgeError;
    use matter_rs_engine::{EndpointId, Error as EngineError, NodeId};

    use super::{Outcome, Outcomes};

    #[test]
    fn only_a_lack_of_endpoints_is_no_room() {
        for error in [
            BridgeError::EndpointsExhausted,
            BridgeError::Engine(EngineError::CapacityExceeded { what: "endpoints" }),
        ] {
            assert_eq!(Outcome::of_refusal(&Error::Bridge(error)), Outcome::NoRoom);
        }
        for error in [
            Error::Bridge(BridgeError::Engine(EngineError::NotRunning)),
            Error::Internal(String::from("something else")),
        ] {
            assert_eq!(Outcome::of_refusal(&error), Outcome::Refused);
        }
    }

    #[test]
    fn the_limit_needed_counts_the_parts_without_room() {
        let outcomes = Outcomes::with_limit(50);
        assert_eq!(outcomes.limit_needed(), Some(50));
        for (endpoint, outcome) in [
            (1, Outcome::Bridged),
            (2, Outcome::NoRoom),
            (3, Outcome::NoRoom),
            (4, Outcome::Refused),
        ] {
            outcomes.set(NodeId::new(2), EndpointId::new(endpoint), outcome);
        }
        assert_eq!(outcomes.limit_needed(), Some(52));
        // A limit nobody said is not made up.
        assert_eq!(Outcomes::default().limit_needed(), None);
    }

    #[test]
    fn a_part_nothing_is_known_about_is_unknown() {
        let outcomes = Outcomes::default();
        let (node, endpoint) = (NodeId::new(2), EndpointId::new(1));
        assert_eq!(outcomes.get(node, endpoint), Outcome::Unknown);
        outcomes.set(node, endpoint, Outcome::NoRoom);
        assert_eq!(outcomes.get(node, endpoint), Outcome::NoRoom);
        assert_eq!(outcomes.get(node, EndpointId::new(2)), Outcome::Unknown);
        outcomes.forget(node, endpoint);
        assert_eq!(outcomes.get(node, endpoint), Outcome::Unknown);
        outcomes.set(node, endpoint, Outcome::Bridged);
        outcomes.clear();
        assert_eq!(outcomes.get(node, endpoint), Outcome::Unknown);
    }
}
