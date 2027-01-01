//! Whose turn it is: the update of a device, or the update of this service itself.
//!
//! In controller mode one node can be both sides of a Matter update at once. As a provider
//! it hands a device its firmware, a transfer of minutes; as a requestor it takes a release
//! of matter-rs, which ends with the service being replaced and started again. The restart
//! would cut the transfer to the device, so the two never overlap:
//!
//! - no image of the service is handed over to be installed while a device is being updated:
//!   the hand-over waits until that update has ended;
//! - no update of a device begins from the hand-over until the service knows how its own
//!   update ended: whoever asks for one is told that an update is in progress.
//!
//! Looking for an update and downloading it disturbs nobody and is not held back.
//!
//! The two sides share one [`Turn`]. A build with only one of them has a turn nobody else
//! takes.

use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Default, Clone, Copy)]
struct Taken {
    /// A device is being updated.
    device: bool,
    /// The service is being replaced.
    own: bool,
}

/// The turn the two sides of a node's updates take; clones share it.
#[derive(Debug, Default, Clone)]
pub(crate) struct Turn(Arc<Mutex<Taken>>);

#[cfg_attr(
    not(all(feature = "self-update", feature = "role-controller")),
    allow(
        dead_code,
        reason = "a build with one side of the updates only takes that side's turn"
    )
)]
impl Turn {
    fn change<T>(&self, change: impl FnOnce(&mut Taken) -> T) -> T {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The update of a device begins, unless the service is being replaced: whether it may.
    /// Whoever was told `true` says [`device_ended`](Self::device_ended) afterwards.
    pub(crate) fn device_begins(&self) -> bool {
        self.change(|taken| {
            if taken.own {
                return false;
            }
            taken.device = true;
            true
        })
    }

    /// The update of a device has ended.
    pub(crate) fn device_ended(&self) {
        self.change(|taken| taken.device = false);
    }

    /// The service is about to be replaced, unless a device is being updated: whether it
    /// may. Whoever was told `true` says [`own_ended`](Self::own_ended) afterwards.
    pub(crate) fn own_begins(&self) -> bool {
        self.change(|taken| {
            if taken.device {
                return false;
            }
            taken.own = true;
            true
        })
    }

    /// The service knows how its own update ended, or gave it up.
    pub(crate) fn own_ended(&self) {
        self.change(|taken| taken.own = false);
    }

    /// Whether the service is being replaced.
    #[cfg(test)]
    pub(crate) fn is_own(&self) -> bool {
        self.change(|taken| taken.own)
    }
}

#[cfg(test)]
mod tests {
    use super::Turn;

    #[test]
    fn the_two_sides_never_overlap() {
        let turn = Turn::default();
        let other = turn.clone();
        assert!(turn.device_begins());
        assert!(!other.own_begins(), "a device is being updated");
        turn.device_ended();
        assert!(other.own_begins());
        assert!(other.is_own());
        assert!(!turn.device_begins(), "the service is being replaced");
        other.own_ended();
        assert!(!other.is_own());
        assert!(turn.device_begins());
    }

    /// Saying twice that a side ended, or that one ended that never began, changes nothing
    /// for the other side.
    #[test]
    fn an_end_without_a_beginning_is_harmless() {
        let turn = Turn::default();
        turn.own_ended();
        turn.device_ended();
        assert!(turn.own_begins());
        turn.device_ended();
        assert!(turn.is_own());
    }
}
