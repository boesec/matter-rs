//! A dynamic set of local tasks for the engine thread.
//!
//! rs-matter's futures are not `Send` and borrow the `Matter` object, which lives on the
//! engine thread's stack. The node's own jobs are a fixed set of futures the thread polls
//! together. The controller's work is not fixed: a commissioning takes tens of seconds, and
//! reads, writes and invokes to several devices are in flight at once. Each of them is a task
//! in a [`LocalTasks`] set, which the thread polls as one more future next to the node's jobs,
//! so a long task never holds up the node's traffic or another task.
//!
//! A task is polled when it was woken, not on every turn of the thread: every task has a waker
//! of its own that notes the wake-up and passes it on to the thread's waker.
//!
//! A task's waker is its own, and embassy's timer queue has one entry for every waker that
//! sleeps on a timer; the queue is small and overruns badly. A task therefore never sleeps
//! on a timer itself: what needs timers runs in a slot of a gate (see the controller's
//! module `gate`), whose few wakers stand in for the wakers of all tasks.
//!
//! Tasks belong to a group, a number the spawner chooses. [`LocalTasks::abort`] drops every
//! task of a group; what a dropped task was doing ends where it stood, and whoever waits for
//! its answer learns that from the dropped reply.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

/// The waker of one task: remembers that the task was woken and wakes the thread.
struct TaskWaker {
    woken: AtomicBool,
    thread: Mutex<Option<Waker>>,
}

impl TaskWaker {
    fn new() -> Self {
        Self {
            // A new task is polled once without being woken.
            woken: AtomicBool::new(true),
            thread: Mutex::new(None),
        }
    }

    fn set_thread(&self, waker: &Waker) {
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if !thread.as_ref().is_some_and(|known| known.will_wake(waker)) {
            *thread = Some(waker.clone());
        }
    }
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(thread) = thread {
            thread.wake();
        }
    }
}

struct Task<'a> {
    group: u64,
    future: Pin<Box<dyn Future<Output = ()> + 'a>>,
    state: Arc<TaskWaker>,
    waker: Waker,
}

/// A set of tasks that borrow for `'a`, polled by [`run`](LocalTasks::run).
pub(crate) struct LocalTasks<'a> {
    /// The tasks being run. Taken out of the cell while they are polled.
    tasks: RefCell<Vec<Task<'a>>>,
    /// Tasks spawned since the last poll, and while tasks are polled.
    spawned: RefCell<Vec<Task<'a>>>,
    /// Groups aborted while their tasks were out of the cell being polled.
    aborted: RefCell<Vec<u64>>,
    /// The waker of the future that runs the set, to pick up a spawned task.
    runner: RefCell<Option<Waker>>,
    /// How often a task was polled.
    #[cfg(test)]
    polls: std::cell::Cell<u64>,
}

impl<'a> LocalTasks<'a> {
    /// An empty set.
    pub(crate) fn new() -> Self {
        Self {
            tasks: RefCell::new(Vec::new()),
            spawned: RefCell::new(Vec::new()),
            aborted: RefCell::new(Vec::new()),
            runner: RefCell::new(None),
            #[cfg(test)]
            polls: std::cell::Cell::new(0),
        }
    }

    /// Adds a task to `group`. It is first polled by the next poll of
    /// [`run`](LocalTasks::run).
    pub(crate) fn spawn(&self, group: u64, future: impl Future<Output = ()> + 'a) {
        let state = Arc::new(TaskWaker::new());
        self.spawned.borrow_mut().push(Task {
            group,
            future: Box::pin(future),
            waker: Waker::from(Arc::clone(&state)),
            state,
        });
        if let Some(runner) = self.runner.borrow().as_ref() {
            runner.wake_by_ref();
        }
    }

    /// Drops every task of `group`, those spawned and not yet polled included.
    pub(crate) fn abort(&self, group: u64) {
        self.spawned.borrow_mut().retain(|task| task.group != group);
        match self.tasks.try_borrow_mut() {
            Ok(mut tasks) => tasks.retain(|task| task.group != group),
            // The tasks are being polled; the poll loop drops the group when it is done.
            Err(_) => self.aborted.borrow_mut().push(group),
        }
    }

    /// How many tasks the set holds.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.tasks.borrow().len() + self.spawned.borrow().len()
    }

    /// How often a task of the set was polled so far.
    #[cfg(test)]
    pub(crate) fn polls(&self) -> u64 {
        self.polls.get()
    }

    /// Runs the tasks; never completes. Every poll polls the tasks that were woken since the
    /// last one, and the tasks spawned meanwhile.
    pub(crate) async fn run(&self) {
        poll_fn(|cx| {
            self.poll(cx);
            Poll::<()>::Pending
        })
        .await;
    }

    fn poll(&self, cx: &mut Context<'_>) {
        *self.runner.borrow_mut() = Some(cx.waker().clone());
        // One pass. A task that is woken or spawned while the pass runs has woken the thread,
        // so the next poll takes it up; the node's own jobs get their turn in between.
        let mut tasks = std::mem::take(&mut *self.tasks.borrow_mut());
        tasks.append(&mut self.spawned.borrow_mut());
        tasks.retain_mut(|task| {
            task.state.set_thread(cx.waker());
            if !task.state.woken.swap(false, Ordering::AcqRel) {
                return true;
            }
            #[cfg(test)]
            self.polls.set(self.polls.get() + 1);
            let mut context = Context::from_waker(&task.waker);
            task.future.as_mut().poll(&mut context).is_pending()
        });
        let aborted = std::mem::take(&mut *self.aborted.borrow_mut());
        tasks.retain(|task| !aborted.contains(&task.group));
        // Nothing else holds the cell here: `abort` only borrows it for its own call.
        *self.tasks.borrow_mut() = tasks;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use super::LocalTasks;

    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A future that is pending until its flag is set, and counts its polls. It keeps the
    /// waker of its last poll in `waker`.
    fn gate<'a>(
        open: &'a Cell<bool>,
        polls: &'a Cell<usize>,
        waker: &'a RefCell<Option<Waker>>,
    ) -> impl Future<Output = ()> + 'a {
        poll_fn(move |cx| {
            polls.set(polls.get() + 1);
            if open.get() {
                Poll::Ready(())
            } else {
                *waker.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
    }

    fn poll_once(tasks: &LocalTasks<'_>, waker: &Waker) {
        let mut run = pin!(tasks.run());
        let mut cx = Context::from_waker(waker);
        assert!(run.as_mut().poll(&mut cx).is_pending());
    }

    #[test]
    fn a_task_is_polled_when_woken_and_not_otherwise() {
        let thread = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let thread_waker = Waker::from(Arc::clone(&thread));
        let (open_a, polls_a, waker_a) = (Cell::new(false), Cell::new(0), RefCell::new(None));
        let (open_b, polls_b, waker_b) = (Cell::new(false), Cell::new(0), RefCell::new(None));
        let tasks = LocalTasks::new();
        tasks.spawn(1, gate(&open_a, &polls_a, &waker_a));
        tasks.spawn(1, gate(&open_b, &polls_b, &waker_b));
        assert_eq!(tasks.len(), 2);

        poll_once(&tasks, &thread_waker);
        assert_eq!(
            (polls_a.get(), polls_b.get()),
            (1, 1),
            "new tasks are polled"
        );
        poll_once(&tasks, &thread_waker);
        assert_eq!((polls_a.get(), polls_b.get()), (1, 1), "nobody was woken");

        // Waking one task wakes the thread and gets that task polled, not the other.
        open_a.set(true);
        let woken = thread.0.load(Ordering::SeqCst);
        waker_a.borrow().as_ref().unwrap().wake_by_ref();
        assert_eq!(thread.0.load(Ordering::SeqCst), woken + 1);
        poll_once(&tasks, &thread_waker);
        assert_eq!((polls_a.get(), polls_b.get()), (2, 1));
        assert_eq!(tasks.len(), 1, "a finished task leaves the set");
    }

    #[test]
    fn a_long_task_does_not_hold_up_a_short_one() {
        let thread_waker = Waker::noop();
        let (open, polls, waker) = (Cell::new(false), Cell::new(0), RefCell::new(None));
        let done = Rc::new(Cell::new(false));
        let tasks = LocalTasks::new();
        tasks.spawn(1, gate(&open, &polls, &waker));
        poll_once(&tasks, thread_waker);

        let flag = Rc::clone(&done);
        tasks.spawn(2, async move { flag.set(true) });
        poll_once(&tasks, thread_waker);
        assert!(done.get(), "the short task ran while the long one waits");
        assert_eq!(tasks.len(), 1);
    }

    #[test]
    fn spawning_wakes_the_runner() {
        let thread = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let thread_waker = Waker::from(Arc::clone(&thread));
        let tasks = LocalTasks::new();
        poll_once(&tasks, &thread_waker);
        assert_eq!(thread.0.load(Ordering::SeqCst), 0);
        tasks.spawn(1, async {});
        assert_eq!(
            thread.0.load(Ordering::SeqCst),
            1,
            "the thread is woken to poll the new task"
        );
        poll_once(&tasks, &thread_waker);
        assert_eq!(tasks.len(), 0);
    }

    #[test]
    fn abort_drops_a_group_and_leaves_the_others() {
        struct Flag(Rc<Cell<bool>>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let dropped = Rc::new(Cell::new(false));
        let (open, polls, waker) = (Cell::new(false), Cell::new(0), RefCell::new(None));
        let tasks = LocalTasks::new();
        let flag = Flag(Rc::clone(&dropped));
        tasks.spawn(7, async move {
            let _held = flag;
            std::future::pending::<()>().await;
        });
        tasks.spawn(8, gate(&open, &polls, &waker));
        poll_once(&tasks, Waker::noop());

        tasks.abort(7);
        assert!(dropped.get(), "the aborted task was dropped");
        assert_eq!(tasks.len(), 1);

        // A task spawned and aborted before it was ever polled is dropped too.
        let never_polled = Rc::new(Cell::new(false));
        let flag = Flag(Rc::clone(&never_polled));
        tasks.spawn(9, async move {
            let _held = flag;
        });
        tasks.abort(9);
        assert!(never_polled.get());
        assert_eq!(tasks.len(), 1);
    }
}
