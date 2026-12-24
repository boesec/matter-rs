//! A one-shot signal between tasks of the engine thread: set once, awaited by any number of
//! waiters, each of which finds it set from then on.
//!
//! It is how a commissioning is cancelled and how the watch of a subscription is ended:
//! the task that owns the work waits on the signal next to the work itself.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::task::{Poll, Waker};

/// A signal that is raised once and stays raised.
#[derive(Default)]
pub(crate) struct Signal {
    raised: Cell<bool>,
    waiters: RefCell<Vec<Waker>>,
}

impl Signal {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Raises the signal and wakes everyone who waits for it.
    pub(crate) fn raise(&self) {
        self.raised.set(true);
        for waker in self.waiters.take() {
            waker.wake();
        }
    }

    /// Whether the signal was raised.
    pub(crate) fn is_raised(&self) -> bool {
        self.raised.get()
    }

    /// Resolves once the signal is raised; at once when it is already.
    pub(crate) fn wait(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(move |cx| {
            if self.raised.get() {
                return Poll::Ready(());
            }
            let mut waiters = self.waiters.borrow_mut();
            if !waiters.iter().any(|known| known.will_wake(cx.waker())) {
                waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Waker};

    use super::Signal;

    #[test]
    fn a_raised_signal_stays_raised_for_every_waiter() {
        let signal = Signal::new();
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = pin!(signal.wait());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(!signal.is_raised());
        signal.raise();
        assert!(signal.is_raised());
        assert!(first.as_mut().poll(&mut cx).is_ready());
        let mut late = pin!(signal.wait());
        assert!(late.as_mut().poll(&mut cx).is_ready());
    }
}
