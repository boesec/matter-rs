//! Change detection for the node's commissioning state and fabric table.
//!
//! rs-matter offers no notification the product could wait on for these, so the engine thread
//! compares what the node shows with the last [`Snapshot`] and reports the differences as
//! events. What matters is *when* it compares. The node's state is only ever changed on the
//! engine thread, either while one of rs-matter's jobs is polled (a commissioner adds a fabric,
//! commissioning completes, a window expires) or while a request of the product is handled.
//! [`ChangeWatch::after_every_poll`] therefore compares after every poll of the thread's
//! futures: a change is reported by the very poll that made it, before the thread goes back to
//! sleep, and never waits for a timer. A commissioner that has its answer and looks at what the
//! product publishes does not find the state from before its request.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::pin::pin;

use matter_rs_engine::{CommissioningState, Event, FabricIndex, FabricInfo};

use crate::channel::Shared;

/// What the product sees of the node's commissioning and fabrics, for change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) state: CommissioningState,
    pub(crate) fabrics: BTreeMap<u8, FabricInfo>,
}

/// Reports the differences between two snapshots as events.
fn report_changes(shared: &Shared, before: &Snapshot, after: &Snapshot) {
    for (index, info) in &after.fabrics {
        if !before.fabrics.contains_key(index) {
            log::info!("fabric {index} added");
            shared.push_event(Event::FabricAdded(info.clone()));
        }
    }
    for index in before.fabrics.keys() {
        if !after.fabrics.contains_key(index) {
            log::info!("fabric {index} removed");
            shared.push_event(Event::FabricRemoved(FabricIndex::new(*index)));
        }
    }
    if before.state != after.state {
        log::info!(
            "commissioning state: commissioned {}, window {:?}",
            after.state.commissioned,
            after.state.window
        );
        shared.push_event(Event::CommissioningChanged(after.state));
    }
}

/// Watches the node through `observe` and reports every change as events on `shared`.
pub(crate) struct ChangeWatch<'a, O> {
    shared: &'a Shared,
    observe: O,
    last: RefCell<Snapshot>,
}

impl<'a, O> ChangeWatch<'a, O>
where
    O: Fn() -> Snapshot,
{
    /// A watch that starts from what `observe` shows now.
    pub(crate) fn new(shared: &'a Shared, observe: O) -> Self {
        let last = RefCell::new(observe());
        Self {
            shared,
            observe,
            last,
        }
    }

    /// Reports what changed since the last call.
    pub(crate) fn report(&self) {
        let now = (self.observe)();
        let mut last = self.last.borrow_mut();
        if *last != now {
            report_changes(self.shared, &last, &now);
            *last = now;
        }
    }

    /// Runs `future` and reports the changes after every poll of it, so that a change is
    /// reported by the poll that made it.
    pub(crate) async fn after_every_poll<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        poll_fn(|cx| {
            let poll = future.as_mut().poll(cx);
            self.report();
            poll
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use matter_rs_engine::{CommissioningState, Event, FabricIndex, FabricInfo, VendorId, Window};

    use super::{ChangeWatch, Snapshot};
    use crate::channel::Shared;

    fn fabric(index: u8) -> FabricInfo {
        FabricInfo {
            index: FabricIndex::new(index),
            vendor_id: VendorId::new(0xFFF1),
            fabric_id: 7,
            node_id: 31,
            label: String::new(),
        }
    }

    /// A node in the middle of commissioning: the fabric is added, the window is still open.
    fn commissioning() -> Snapshot {
        Snapshot {
            state: CommissioningState {
                commissioned: true,
                window: Some(Window::Basic),
            },
            fabrics: BTreeMap::from([(1, fabric(1))]),
        }
    }

    /// The events queued for the product, in order.
    fn events(shared: &Shared) -> Vec<Event> {
        let mut cx = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        while let Poll::Ready(Ok(event)) = shared.poll_event(&mut cx) {
            events.push(event);
        }
        events
    }

    /// The commissioner's last step closes the window inside a poll of one of rs-matter's
    /// jobs; nothing wakes the thread afterwards. The event must be queued by that poll: an
    /// event that waits for a later wake-up leaves the product with the open window while the
    /// commissioner already has its answer.
    #[test]
    fn a_change_made_by_a_job_is_reported_by_the_poll_that_made_it() {
        let shared = Shared::new();
        let node = RefCell::new(commissioning());
        let watch = ChangeWatch::new(&shared, || node.borrow().clone());
        // The job: completes commissioning on its first poll, then waits for a wake-up that
        // never comes.
        let job = poll_fn(|_| {
            node.borrow_mut().state.window = None;
            Poll::<()>::Pending
        });
        let mut run = pin!(watch.after_every_poll(job));
        let mut cx = Context::from_waker(Waker::noop());

        assert_eq!(run.as_mut().poll(&mut cx), Poll::Pending);

        assert_eq!(
            events(&shared),
            [Event::CommissioningChanged(CommissioningState {
                commissioned: true,
                window: None,
            })]
        );
    }

    #[test]
    fn a_poll_that_changes_nothing_reports_nothing() {
        let shared = Shared::new();
        let node = RefCell::new(commissioning());
        let watch = ChangeWatch::new(&shared, || node.borrow().clone());
        let mut run = pin!(watch.after_every_poll(poll_fn(|_| Poll::<()>::Pending)));
        let mut cx = Context::from_waker(Waker::noop());

        assert_eq!(run.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(run.as_mut().poll(&mut cx), Poll::Pending);

        assert_eq!(events(&shared), []);
    }

    #[test]
    fn the_last_poll_reports_too_and_passes_the_output_on() {
        let shared = Shared::new();
        let node = RefCell::new(commissioning());
        let watch = ChangeWatch::new(&shared, || node.borrow().clone());
        let job = poll_fn(|_| {
            node.borrow_mut().state.window = None;
            Poll::Ready(7)
        });
        let mut run = pin!(watch.after_every_poll(job));
        let mut cx = Context::from_waker(Waker::noop());

        assert_eq!(run.as_mut().poll(&mut cx), Poll::Ready(7));
        assert_eq!(events(&shared).len(), 1);
    }

    #[test]
    fn fabrics_are_reported_before_the_commissioning_state_and_only_once() {
        let shared = Shared::new();
        let node = RefCell::new(Snapshot {
            state: CommissioningState {
                commissioned: false,
                window: Some(Window::Basic),
            },
            fabrics: BTreeMap::new(),
        });
        let watch = ChangeWatch::new(&shared, || node.borrow().clone());

        *node.borrow_mut() = commissioning();
        watch.report();
        watch.report();
        assert_eq!(
            events(&shared),
            [
                Event::FabricAdded(fabric(1)),
                Event::CommissioningChanged(commissioning().state),
            ]
        );

        *node.borrow_mut() = Snapshot {
            state: CommissioningState {
                commissioned: false,
                window: None,
            },
            fabrics: BTreeMap::new(),
        };
        watch.report();
        assert_eq!(
            events(&shared),
            [
                Event::FabricRemoved(FabricIndex::new(1)),
                Event::CommissioningChanged(CommissioningState {
                    commissioned: false,
                    window: None,
                }),
            ]
        );
    }
}
