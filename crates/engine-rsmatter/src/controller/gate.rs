//! A bound on how much of the controller's work is in progress at the same time, and the
//! reason the engine's timers fit embassy's timer queue.
//!
//! **The problem.** embassy keeps the timers of a process in one queue of a fixed size, one
//! entry for every waker that waits for a timer. An entry stays until its time has come, even
//! when the future that asked for it is long gone. When the queue is full, a further timer
//! pushes another entry out and wakes its task, which asks again and pushes out the next:
//! the tasks wake each other in a circle and their thread spins. Every task of
//! [`crate::tasks`] has a waker of its own, and everything that talks to a device sleeps on
//! timers (retransmissions, answer timeouts, the look-up of the node). So neither the number
//! of tasks that sleep on a timer at the same moment nor the number of wakers that did so a
//! while ago may depend on how much the product asks for.
//!
//! **The bound.** A [`Gate`] has a fixed number of slots. Work that talks to a device first
//! waits for a slot, in the order of arrival and without a timer, and then runs
//! [in the slot](Permit::run): it is polled with the slot's waker in place of its task's.
//! A slot keeps one waker for its whole life, so a gate with `n` slots puts at most `n`
//! entries into the timer queue, however many requests pass through it and whatever they
//! leave behind there. A wake-up of the slot is passed on to the task that holds it.
//!
//! **Turns of a node.** A [`NodeGate`] bounds something else: how much of that work goes to
//! one and the same node at the same time. It has no slots and no wakers of its own, only a
//! count and a queue for every node that is busy; the work that holds a turn of its node
//! still needs a slot of a [`Gate`] to run.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

/// The waker of one slot: passes a wake-up on to the task that holds the slot.
struct SlotWaker {
    task: Mutex<Option<Waker>>,
}

impl SlotWaker {
    fn set_task(&self, task: Option<&Waker>) {
        let mut held = self.task.lock().unwrap_or_else(PoisonError::into_inner);
        match task {
            Some(task) if held.as_ref().is_some_and(|known| known.will_wake(task)) => {}
            Some(task) => *held = Some(task.clone()),
            None => *held = None,
        }
    }
}

impl Wake for SlotWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Nobody holds the slot: a timer of work that is over.
        if let Some(task) = task {
            task.wake();
        }
    }
}

struct Slot {
    state: Arc<SlotWaker>,
    waker: Waker,
}

/// One request that waits for a slot.
struct Waiting {
    ticket: u64,
    waker: Waker,
    /// The slot it was given and has not picked up yet.
    granted: Option<usize>,
}

struct State {
    /// The free slots, the lowest last: the slots in use are the lowest ones, so the timer
    /// queue sees no more wakers than were ever busy at once.
    free: Vec<usize>,
    /// Who waits, in the order of arrival.
    queue: VecDeque<Waiting>,
    next_ticket: u64,
}

/// A fixed number of slots, given out in the order they are asked for.
pub(crate) struct Gate {
    slots: Vec<Slot>,
    state: RefCell<State>,
}

impl Gate {
    /// A gate with `slots` slots, all free.
    pub(crate) fn new(slots: usize) -> Self {
        Self {
            slots: (0..slots)
                .map(|_| {
                    let state = Arc::new(SlotWaker {
                        task: Mutex::new(None),
                    });
                    Slot {
                        waker: Waker::from(Arc::clone(&state)),
                        state,
                    }
                })
                .collect(),
            state: RefCell::new(State {
                free: (0..slots).rev().collect(),
                queue: VecDeque::new(),
                next_ticket: 0,
            }),
        }
    }

    /// Waits for a slot: at once when one is free and nobody waits, otherwise behind those
    /// who asked before. Dropping the future gives the place in the queue up.
    pub(crate) fn acquire(&self) -> Acquire<'_> {
        Acquire {
            gate: self,
            ticket: None,
        }
    }

    /// Passes `slot` to the one who has waited longest, or frees it.
    fn release(&self, slot: usize) {
        let mut state = self.state.borrow_mut();
        if let Some(next) = state
            .queue
            .iter_mut()
            .find(|waiting| waiting.granted.is_none())
        {
            next.granted = Some(slot);
            next.waker.wake_by_ref();
        } else {
            state.free.push(slot);
            state.free.sort_unstable_by(|a, b| b.cmp(a));
        }
    }

    /// How many slots are in use or on their way to someone who waited.
    #[cfg(test)]
    pub(crate) fn in_use(&self) -> usize {
        self.slots.len() - self.state.borrow().free.len()
    }

    /// How many wait for a slot.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.state.borrow().queue.len()
    }
}

/// The wait for a slot of a [`Gate`].
pub(crate) struct Acquire<'a> {
    gate: &'a Gate,
    /// The place in the queue, once the wait had to queue.
    ticket: Option<u64>,
}

impl<'a> Future for Acquire<'a> {
    type Output = Permit<'a>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let gate = self.gate;
        let mut state = gate.state.borrow_mut();
        let Some(ticket) = self.ticket else {
            // Whoever still waits without a slot goes first. Those in the queue who were
            // given theirs and have not picked it up yet are no reason to wait.
            let ahead = state.queue.iter().any(|waiting| waiting.granted.is_none());
            if !ahead && let Some(slot) = state.free.pop() {
                return Poll::Ready(Permit { gate, slot });
            }
            let ticket = state.next_ticket;
            state.next_ticket += 1;
            state.queue.push_back(Waiting {
                ticket,
                waker: cx.waker().clone(),
                granted: None,
            });
            self.ticket = Some(ticket);
            return Poll::Pending;
        };
        let Some(place) = state
            .queue
            .iter()
            .position(|waiting| waiting.ticket == ticket)
        else {
            // Not reached: the place is only given up by this future.
            return Poll::Pending;
        };
        if let Some(slot) = state.queue[place].granted {
            state.queue.remove(place);
            self.ticket = None;
            return Poll::Ready(Permit { gate, slot });
        }
        if !state.queue[place].waker.will_wake(cx.waker()) {
            state.queue[place].waker = cx.waker().clone();
        }
        Poll::Pending
    }
}

impl Drop for Acquire<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else {
            return;
        };
        let granted = {
            let mut state = self.gate.state.borrow_mut();
            let place = state
                .queue
                .iter()
                .position(|waiting| waiting.ticket == ticket);
            place
                .and_then(|place| state.queue.remove(place))
                .and_then(|waiting| waiting.granted)
        };
        // Given a slot and gone before picking it up: the next one gets it.
        if let Some(slot) = granted {
            self.gate.release(slot);
        }
    }
}

/// A slot of a [`Gate`], held until it is dropped.
pub(crate) struct Permit<'a> {
    gate: &'a Gate,
    slot: usize,
}

impl Permit<'_> {
    /// Runs `future` in the slot: it is polled with the slot's waker, so every timer it
    /// sleeps on is the slot's one entry in the timer queue.
    pub(crate) async fn run<F: Future>(&self, future: F) -> F::Output {
        let slot = &self.gate.slots[self.slot];
        let mut future = pin!(future);
        poll_fn(|cx| {
            slot.state.set_task(Some(cx.waker()));
            let mut in_slot = Context::from_waker(&slot.waker);
            future.as_mut().poll(&mut in_slot)
        })
        .await
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        // What the work left in the timer queue wakes nobody from now on.
        self.gate.slots[self.slot].state.set_task(None);
        self.gate.release(self.slot);
    }
}

/// One request that waits for a turn of its node.
struct WaitingTurn {
    ticket: u64,
    waker: Waker,
    /// Whether it was given the turn and has not picked it up yet.
    granted: bool,
}

/// A node that work is in progress with.
#[derive(Default)]
struct BusyNode {
    /// The turns in use or on their way to someone who waited.
    in_use: usize,
    /// Who waits, in the order of arrival.
    queue: VecDeque<WaitingTurn>,
}

struct NodeGateState {
    /// The nodes with a turn in use or someone waiting, and no others: a node costs nothing
    /// while nothing is asked of it.
    nodes: BTreeMap<u64, BusyNode>,
    next_ticket: u64,
}

/// A fixed number of turns for every node, given out in the order they are asked for. The
/// turns of one node have nothing to do with those of another.
pub(crate) struct NodeGate {
    turns: usize,
    state: RefCell<NodeGateState>,
}

impl NodeGate {
    /// A gate with `turns` turns for every node.
    pub(crate) fn new(turns: usize) -> Self {
        Self {
            turns,
            state: RefCell::new(NodeGateState {
                nodes: BTreeMap::new(),
                next_ticket: 0,
            }),
        }
    }

    /// Waits for a turn of `node`: at once when one is free and nobody waits for that node,
    /// otherwise behind those who asked before. Dropping the future gives the place in the
    /// queue up.
    pub(crate) fn acquire(&self, node: u64) -> AcquireTurn<'_> {
        AcquireTurn {
            gate: self,
            node,
            ticket: None,
        }
    }

    /// Passes a turn of `node` to the one who has waited longest for that node, or frees it.
    fn release(&self, node: u64) {
        let mut state = self.state.borrow_mut();
        let Some(busy) = state.nodes.get_mut(&node) else {
            return;
        };
        if let Some(next) = busy.queue.iter_mut().find(|waiting| !waiting.granted) {
            next.granted = true;
            next.waker.wake_by_ref();
            return;
        }
        busy.in_use = busy.in_use.saturating_sub(1);
        if busy.in_use == 0 && busy.queue.is_empty() {
            state.nodes.remove(&node);
        }
    }

    /// How many turns of `node` are in use or on their way to someone who waited.
    #[cfg(test)]
    pub(crate) fn in_use(&self, node: u64) -> usize {
        self.state
            .borrow()
            .nodes
            .get(&node)
            .map_or(0, |busy| busy.in_use)
    }

    /// How many wait for a turn of `node`.
    #[cfg(test)]
    pub(crate) fn waiting(&self, node: u64) -> usize {
        self.state
            .borrow()
            .nodes
            .get(&node)
            .map_or(0, |busy| busy.queue.len())
    }

    /// How many nodes the gate keeps anything for.
    #[cfg(test)]
    pub(crate) fn busy_nodes(&self) -> usize {
        self.state.borrow().nodes.len()
    }
}

/// The wait for a turn of a node at a [`NodeGate`].
pub(crate) struct AcquireTurn<'a> {
    gate: &'a NodeGate,
    node: u64,
    /// The place in the queue, once the wait had to queue.
    ticket: Option<u64>,
}

impl<'a> Future for AcquireTurn<'a> {
    type Output = Turn<'a>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let gate = self.gate;
        let node = self.node;
        let mut state = gate.state.borrow_mut();
        let Some(ticket) = self.ticket else {
            let ticket = state.next_ticket;
            let busy = state.nodes.entry(node).or_default();
            // Whoever still waits without a turn goes first.
            let ahead = busy.queue.iter().any(|waiting| !waiting.granted);
            if !ahead && busy.in_use < gate.turns {
                busy.in_use += 1;
                return Poll::Ready(Turn { gate, node });
            }
            busy.queue.push_back(WaitingTurn {
                ticket,
                waker: cx.waker().clone(),
                granted: false,
            });
            state.next_ticket += 1;
            self.ticket = Some(ticket);
            return Poll::Pending;
        };
        let place = state.nodes.get_mut(&node).and_then(|busy| {
            let place = busy
                .queue
                .iter()
                .position(|waiting| waiting.ticket == ticket)?;
            Some((busy, place))
        });
        let Some((busy, place)) = place else {
            // Not reached: the place is only given up by this future.
            return Poll::Pending;
        };
        if busy.queue[place].granted {
            busy.queue.remove(place);
            self.ticket = None;
            return Poll::Ready(Turn { gate, node });
        }
        if !busy.queue[place].waker.will_wake(cx.waker()) {
            busy.queue[place].waker = cx.waker().clone();
        }
        Poll::Pending
    }
}

impl Drop for AcquireTurn<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else {
            return;
        };
        let granted = {
            let mut state = self.gate.state.borrow_mut();
            let Some(busy) = state.nodes.get_mut(&self.node) else {
                return;
            };
            let waiting = busy
                .queue
                .iter()
                .position(|waiting| waiting.ticket == ticket)
                .and_then(|place| busy.queue.remove(place));
            let granted = waiting.is_some_and(|waiting| waiting.granted);
            if !granted && busy.in_use == 0 && busy.queue.is_empty() {
                state.nodes.remove(&self.node);
            }
            granted
        };
        // Given a turn and gone before picking it up: the next one gets it.
        if granted {
            self.gate.release(self.node);
        }
    }
}

/// A turn of a node at a [`NodeGate`], held until it is dropped.
pub(crate) struct Turn<'a> {
    gate: &'a NodeGate,
    node: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.gate.release(self.node);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use super::{Gate, NodeGate};

    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn slots_are_given_out_in_the_order_of_arrival() {
        let gate = Gate::new(2);
        let first = poll(pin!(gate.acquire()));
        let second = poll(pin!(gate.acquire()));
        let (Poll::Ready(first), Poll::Ready(_second)) = (first, second) else {
            panic!("two free slots are given out at once");
        };
        let mut third = pin!(gate.acquire());
        let mut fourth = pin!(gate.acquire());
        // The later one asks first again and again; it still gets its slot second.
        assert!(poll(fourth.as_mut()).is_pending());
        assert!(poll(third.as_mut()).is_pending());
        assert_eq!((gate.in_use(), gate.waiting()), (2, 2));

        drop(first);
        assert!(poll(third.as_mut()).is_pending(), "the fourth asked first");
        let Poll::Ready(held) = poll(fourth.as_mut()) else {
            panic!("the freed slot goes to the one who has waited longest");
        };
        assert!(poll(third.as_mut()).is_pending());
        drop(held);
        assert!(poll(third.as_mut()).is_ready());
    }

    #[test]
    fn a_newcomer_does_not_pass_those_who_wait() {
        let gate = Gate::new(1);
        let Poll::Ready(held) = poll(pin!(gate.acquire())) else {
            panic!("the slot is free");
        };
        let mut waiting = pin!(gate.acquire());
        assert!(poll(waiting.as_mut()).is_pending());
        drop(held);
        // The slot is on its way to the one who waits, not free for whoever asks now.
        let mut newcomer = pin!(gate.acquire());
        assert!(poll(newcomer.as_mut()).is_pending());
        assert!(poll(waiting.as_mut()).is_ready());
    }

    /// A slot that is free is given out even while someone who was given another slot has
    /// not picked it up yet.
    #[test]
    fn a_free_slot_is_given_out_while_another_is_on_its_way() {
        let gate = Gate::new(2);
        let (Poll::Ready(first), Poll::Ready(second)) =
            (poll(pin!(gate.acquire())), poll(pin!(gate.acquire())))
        else {
            panic!("two free slots are given out at once");
        };
        let mut waiting = pin!(gate.acquire());
        assert!(poll(waiting.as_mut()).is_pending());
        // One slot goes to the one who waits, the other is free.
        drop(first);
        drop(second);
        assert_eq!((gate.in_use(), gate.waiting()), (1, 1));
        let newcomer = poll(pin!(gate.acquire()));
        assert!(newcomer.is_ready(), "the free slot is given out");
        assert!(poll(waiting.as_mut()).is_ready());
    }

    #[test]
    fn a_wait_that_is_given_up_frees_its_place() {
        let gate = Gate::new(1);
        let Poll::Ready(held) = poll(pin!(gate.acquire())) else {
            panic!("the slot is free");
        };
        let mut last = pin!(gate.acquire());
        {
            let mut gives_up = pin!(gate.acquire());
            let mut granted_then_gone = pin!(gate.acquire());
            assert!(poll(gives_up.as_mut()).is_pending());
            assert!(poll(granted_then_gone.as_mut()).is_pending());
            assert!(poll(last.as_mut()).is_pending());
            assert_eq!(gate.waiting(), 3);
            // Given up while it waits: the place is gone.
            gives_up.set(gate.acquire());
            assert_eq!(gate.waiting(), 2);
            // Given the slot and dropped before it picked the slot up.
            drop(held);
        }
        assert_eq!(gate.waiting(), 1);
        assert!(poll(last.as_mut()).is_ready(), "the slot was passed on");
        assert_eq!((gate.in_use(), gate.waiting()), (0, 0));
    }

    #[test]
    fn a_freed_slot_wakes_the_one_who_gets_it() {
        let gate = Gate::new(1);
        let Poll::Ready(held) = poll(pin!(gate.acquire())) else {
            panic!("the slot is free");
        };
        let woken = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut waiting = pin!(gate.acquire());
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!(woken.0.load(Ordering::SeqCst), 0);
        drop(held);
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
    }

    /// The wakers the work in the slots is polled with: as many as there are slots, however
    /// many pieces of work pass through, and that is what bounds the entries in the timer
    /// queue.
    #[test]
    fn work_in_a_slot_sees_the_wakers_of_the_slots_only() {
        let gate = Gate::new(3);
        let seen: RefCell<Vec<Waker>> = RefCell::new(Vec::new());
        let note = || {
            poll_fn(|cx| {
                let mut seen = seen.borrow_mut();
                if !seen.iter().any(|known| known.will_wake(cx.waker())) {
                    seen.push(cx.waker().clone());
                }
                Poll::Ready(())
            })
        };
        for round in 0..100 {
            // Every piece of work comes with a task waker of its own.
            let task = Waker::from(Arc::new(CountingWaker(AtomicUsize::new(0))));
            let mut cx = Context::from_waker(&task);
            let held: Vec<_> = (0..=round % 3)
                .map(|_| {
                    let Poll::Ready(permit) = pin!(gate.acquire()).poll(&mut cx) else {
                        panic!("a slot is free");
                    };
                    permit
                })
                .collect();
            for permit in &held {
                assert!(pin!(permit.run(note())).poll(&mut cx).is_ready());
            }
        }
        assert_eq!(seen.borrow().len(), 3);
    }

    #[test]
    fn a_wake_up_of_the_slot_reaches_the_task_that_holds_it_and_nobody_after() {
        let gate = Gate::new(1);
        let task = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let task_waker = Waker::from(Arc::clone(&task));
        let mut cx = Context::from_waker(&task_waker);
        let slot_waker: RefCell<Option<Waker>> = RefCell::new(None);
        let Poll::Ready(permit) = pin!(gate.acquire()).poll(&mut cx) else {
            panic!("the slot is free");
        };
        {
            let mut work = pin!(permit.run(poll_fn(|cx| {
                *slot_waker.borrow_mut() = Some(cx.waker().clone());
                Poll::<()>::Pending
            })));
            assert!(work.as_mut().poll(&mut cx).is_pending());
        }
        let slot_waker = slot_waker.take().expect("the work was polled");
        slot_waker.wake_by_ref();
        assert_eq!(task.0.load(Ordering::SeqCst), 1);
        // The work is over: what it left behind wakes nobody.
        drop(permit);
        slot_waker.wake_by_ref();
        assert_eq!(task.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_turns_of_a_node_are_given_out_in_order_and_those_of_another_node_are_its_own() {
        let gate = NodeGate::new(2);
        let Poll::Ready(first) = poll(pin!(gate.acquire(7))) else {
            panic!("a free turn is given out at once");
        };
        let Poll::Ready(_second) = poll(pin!(gate.acquire(7))) else {
            panic!("a free turn is given out at once");
        };
        let mut third = pin!(gate.acquire(7));
        let mut fourth = pin!(gate.acquire(7));
        assert!(poll(fourth.as_mut()).is_pending());
        assert!(poll(third.as_mut()).is_pending());
        assert_eq!((gate.in_use(7), gate.waiting(7)), (2, 2));
        // Another node has its turns to itself.
        let Poll::Ready(other) = poll(pin!(gate.acquire(8))) else {
            panic!("a busy node holds up no other");
        };
        assert_eq!(gate.busy_nodes(), 2);

        drop(first);
        assert!(poll(third.as_mut()).is_pending(), "the fourth asked first");
        let Poll::Ready(held) = poll(fourth.as_mut()) else {
            panic!("the freed turn goes to the one who has waited longest");
        };
        assert_eq!((gate.in_use(7), gate.waiting(7)), (2, 1));
        drop(held);
        assert!(poll(third.as_mut()).is_ready());
        drop(other);
        assert_eq!(gate.busy_nodes(), 1);
    }

    #[test]
    fn a_node_gate_wakes_the_next_one_and_keeps_nothing_of_an_idle_node() {
        let gate = NodeGate::new(1);
        let Poll::Ready(held) = poll(pin!(gate.acquire(7))) else {
            panic!("a free turn is given out at once");
        };
        let woken = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut given_up = Box::pin(gate.acquire(7));
        let mut waiting = pin!(gate.acquire(7));
        assert!(poll(given_up.as_mut()).is_pending());
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );

        // A turn that was passed on and never picked up goes to the next one.
        drop(held);
        assert_eq!(woken.0.load(Ordering::SeqCst), 0);
        drop(given_up);
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
        let Poll::Ready(turn) = poll(waiting.as_mut()) else {
            panic!("the turn was passed on");
        };
        assert_eq!((gate.in_use(7), gate.waiting(7)), (1, 0));
        drop(turn);
        assert_eq!(gate.busy_nodes(), 0);

        // Someone who waits and gives up before a turn is free leaves nothing either.
        let Poll::Ready(held) = poll(pin!(gate.acquire(9))) else {
            panic!("a free turn is given out at once");
        };
        let mut gone = Box::pin(gate.acquire(9));
        assert!(poll(gone.as_mut()).is_pending());
        drop(gone);
        assert_eq!((gate.in_use(9), gate.waiting(9)), (1, 0));
        drop(held);
        assert_eq!(gate.busy_nodes(), 0);
    }
}
