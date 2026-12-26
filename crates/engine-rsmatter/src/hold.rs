//! What keeps a node silent while its endpoints are being added.
//!
//! Endpoints are not persisted: a node that starts has none, and the product adds them one
//! after the other. The controllers of a commissioned node know them from before, and one
//! that reads the `PartsList` in between, or gets the first report of its stored subscription
//! then, sees a node that has lost devices. So nothing of a commissioned node goes on the
//! network, and nothing is taken from it, before the product says that the endpoints are there.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::task::{Poll, Waker};
use std::time::Instant;

/// Holds the node's network jobs back until it is released, once and for good.
pub(crate) struct Hold {
    /// Since when the node is held back; `None` once it is not.
    since: Cell<Option<Instant>>,
    waiter: RefCell<Option<Waker>>,
}

impl Hold {
    /// Holds back from now on if `held`; is released from the start otherwise.
    pub(crate) fn new(held: bool) -> Self {
        Self {
            since: Cell::new(held.then(Instant::now)),
            waiter: RefCell::new(None),
        }
    }

    /// Releases what is held back; `endpoints` is how many the node has now, for the log.
    pub(crate) fn release(&self, endpoints: usize) {
        let Some(since) = self.since.take() else {
            return;
        };
        log::info!(
            "node answers controllers with {endpoints} endpoint(s), {:?} after its start",
            since.elapsed()
        );
        if let Some(waker) = self.waiter.take() {
            waker.wake();
        }
    }

    /// Resolves once nothing is held back. It has one waiter.
    pub(crate) fn released(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(move |cx| {
            if self.since.get().is_none() {
                return Poll::Ready(());
            }
            *self.waiter.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    use super::Hold;

    struct Counting(AtomicUsize);

    impl Wake for Counting {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_hold_ends_once_and_wakes_its_waiter() {
        let woken = Arc::new(Counting(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut context = Context::from_waker(&waker);

        let hold = Hold::new(true);
        let mut released = pin!(hold.released());
        assert!(released.as_mut().poll(&mut context).is_pending());
        hold.release(3);
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
        assert!(released.as_mut().poll(&mut context).is_ready());
        hold.release(3);
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
        assert!(pin!(hold.released()).poll(&mut context).is_ready());
    }

    #[test]
    fn a_node_that_is_not_held_back_waits_for_nothing() {
        let hold = Hold::new(false);
        let mut context = Context::from_waker(Waker::noop());
        assert!(pin!(hold.released()).poll(&mut context).is_ready());
    }
}
