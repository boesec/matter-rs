//! The subscription state machine, without input or output of its own.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use matter_rs_engine::{
    ControllerEvent, EventOutcome, EventReport, NodeId, SubscribeRequest, SubscriptionId,
};

use super::{
    HandleInfo, MAX_INTERVAL_CEILING, ManagerEvent, SubscriptionEvent, SubscriptionHandle,
};
use crate::backoff::{RandomSource, resubscribe_delay};
use crate::error::Error;

/// How many subscriptions the machine ended itself it remembers, to drop what the engine had
/// queued for them before they ended.
const RETIRED_MEMORY: usize = 64;

/// Names one attempt to subscribe, from the [`Action::Subscribe`] that starts it to the call
/// that reports its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttemptId(u64);

impl fmt::Display for AttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An engine call the machine asks its driver for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Call the engine's `subscribe` for `node` with `request` and report the result with
    /// [`SubscriptionMachine::attempt_succeeded`] or [`SubscriptionMachine::attempt_failed`].
    /// The call must run to its end even when its handle is unsubscribed meanwhile: the
    /// machine ends a subscription nobody waits for.
    Subscribe {
        /// The name of the attempt.
        attempt: AttemptId,
        /// The node to subscribe on.
        node: NodeId,
        /// What to subscribe to.
        request: SubscribeRequest,
    },
    /// Call the engine's `unsubscribe`. The result does not matter to the machine.
    Unsubscribe {
        /// The subscription to end.
        subscription: SubscriptionId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The next attempt starts at `until`.
    Waiting { until: Duration },
    /// The next attempt starts when the controller's fabric is back on its node: the last
    /// one failed because it was missing.
    Parked,
    /// An attempt is in flight.
    Attempting { attempt: AttemptId },
    /// The engine holds a subscription for the handle. It is `established` once the engine
    /// said so, which is after the primed reports.
    Live {
        subscription: SubscriptionId,
        established: bool,
    },
}

#[derive(Debug)]
struct Entry {
    node: NodeId,
    /// The consumer's request with the ceiling applied.
    request: SubscribeRequest,
    state: State,
    /// The highest event number delivered.
    watermark: Option<u64>,
    /// The retry index of the next attempt: the attempts that failed since the subscription
    /// was last established.
    retry: u32,
    /// Whether the consumer was told that the node is unreachable.
    unreachable: bool,
}

#[derive(Debug)]
struct Attempt {
    node: NodeId,
    /// The handle the attempt is for; `None` once that handle was unsubscribed.
    handle: Option<SubscriptionHandle>,
    /// How often the controller's fabric had come back when the attempt began.
    restores: u64,
}

/// The subscription state machine, without input or output of its own. The
/// [parent module](super) says what it does.
///
/// The machine decides; it neither talks to an engine nor reads a clock. Whoever drives it
/// tells it what happened and when, and asks it what to do next:
///
/// - what happened: a consumer subscribed or unsubscribed ([`subscribe`](Self::subscribe),
///   [`unsubscribe`](Self::unsubscribe)), the engine produced an event
///   ([`handle_event`](Self::handle_event)), an attempt to subscribe ended
///   ([`attempt_succeeded`](Self::attempt_succeeded),
///   [`attempt_failed`](Self::attempt_failed));
/// - what to do: [`poll_action`](Self::poll_action) hands out the engine calls that are due,
///   [`next_deadline`](Self::next_deadline) says when to ask again,
///   [`poll_event`](Self::poll_event) hands out what the consumer is to see.
///
/// Time is a [`Duration`] on a monotonic clock of the driver's choosing: only differences
/// count. [`SubscriptionManager`](super::SubscriptionManager) is the driver for an async
/// product; a product with a loop of its own drives the machine directly.
#[derive(Debug)]
pub struct SubscriptionMachine<R> {
    random: R,
    next_handle: u64,
    next_attempt: u64,
    entries: BTreeMap<SubscriptionHandle, Entry>,
    /// The handle of every subscription the engine holds for the machine.
    live: BTreeMap<SubscriptionId, SubscriptionHandle>,
    attempts: BTreeMap<AttemptId, Attempt>,
    /// Events of subscriptions the machine does not know, on nodes with an attempt in flight:
    /// the engine queues the primed reports before the attempt's call returns the id.
    early: Vec<ControllerEvent>,
    /// The latest subscriptions the machine ended itself.
    retired: VecDeque<SubscriptionId>,
    actions: VecDeque<Action>,
    output: VecDeque<ManagerEvent>,
    /// How often the engine reported that the controller's fabric is back on its node.
    restores: u64,
    stopped: bool,
}

fn invalid(reason: &str) -> Error {
    Error::Engine(matter_rs_engine::Error::InvalidRequest {
        reason: String::from(reason),
    })
}

/// The subscription and the node an engine event is about, when it is about a subscription.
fn subscription_of(event: &ControllerEvent) -> Option<(SubscriptionId, NodeId)> {
    match event {
        ControllerEvent::Report {
            subscription, node, ..
        }
        | ControllerEvent::SubscriptionEstablished {
            subscription, node, ..
        }
        | ControllerEvent::SubscriptionLost {
            subscription, node, ..
        } => Some((*subscription, *node)),
        _ => None,
    }
}

/// Keeps the events above the watermark and raises it; a status in place of an event has no
/// number and is kept.
fn fresh_events(watermark: &mut Option<u64>, events: Vec<EventReport>) -> Vec<EventReport> {
    events
        .into_iter()
        .filter(|report| match &report.outcome {
            EventOutcome::Event(record) => {
                if watermark.is_some_and(|seen| record.number <= seen) {
                    false
                } else {
                    *watermark = Some(record.number);
                    true
                }
            }
            EventOutcome::Status(_) => true,
        })
        .collect()
}

impl<R: RandomSource> SubscriptionMachine<R> {
    /// A machine without subscriptions. `random` spreads the waits of the resubscription
    /// schedule; it needs to be uniform, not secret.
    pub const fn new(random: R) -> Self {
        Self {
            random,
            next_handle: 1,
            next_attempt: 1,
            entries: BTreeMap::new(),
            live: BTreeMap::new(),
            attempts: BTreeMap::new(),
            early: Vec::new(),
            retired: VecDeque::new(),
            actions: VecDeque::new(),
            output: VecDeque::new(),
            restores: 0,
            stopped: false,
        }
    }

    /// Takes a subscription on `node` under the machine's care and returns its handle. The
    /// first attempt is due at once.
    ///
    /// A maximum interval above [`MAX_INTERVAL_CEILING`] is lowered to it, and the minimum
    /// interval with it where it would exceed the maximum. `event_min` of the request is
    /// where the handle's event watermark starts.
    ///
    /// # Errors
    ///
    /// [`Error::Engine`] with the engine's `InvalidRequest` for a request without any path or
    /// with a minimum interval above its maximum interval, and with `NotRunning` once the
    /// engine's stop event has been handled.
    pub fn subscribe(
        &mut self,
        now: Duration,
        node: NodeId,
        mut request: SubscribeRequest,
    ) -> Result<SubscriptionHandle, Error> {
        if self.stopped {
            return Err(Error::Engine(matter_rs_engine::Error::NotRunning));
        }
        if request.attributes.is_empty() && request.events.is_empty() {
            return Err(invalid("the request names no path"));
        }
        if request.min_interval > request.max_interval {
            return Err(invalid("the minimum interval exceeds the maximum interval"));
        }
        request.max_interval = request.max_interval.min(MAX_INTERVAL_CEILING);
        request.min_interval = request.min_interval.min(request.max_interval);
        let handle = SubscriptionHandle(self.next_handle);
        self.next_handle += 1;
        self.entries.insert(
            handle,
            Entry {
                node,
                watermark: request.event_min.and_then(|first| first.checked_sub(1)),
                request,
                state: State::Waiting { until: now },
                retry: 0,
                unreachable: false,
            },
        );
        Ok(handle)
    }

    /// Ends the handle in whatever state it is: its timer is gone, an attempt in flight is
    /// disowned (its subscription is ended as soon as the engine reports it), an established
    /// subscription is ended, and events of the handle that were not handed out yet are
    /// dropped. No event of the handle follows.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSubscriptionHandle`] when the handle is not, or no longer, the
    /// machine's.
    pub fn unsubscribe(&mut self, handle: SubscriptionHandle) -> Result<(), Error> {
        let entry = self
            .entries
            .remove(&handle)
            .ok_or(Error::UnknownSubscriptionHandle(handle))?;
        match entry.state {
            State::Waiting { .. } | State::Parked => {}
            State::Attempting { attempt } => {
                if let Some(attempt) = self.attempts.get_mut(&attempt) {
                    attempt.handle = None;
                }
            }
            State::Live { subscription, .. } => {
                self.live.remove(&subscription);
                self.retire(subscription);
            }
        }
        self.output.retain(|event| {
            !matches!(event, ManagerEvent::Subscription { handle: of, .. } if *of == handle)
        });
        Ok(())
    }

    /// Takes in an event of the engine. Events of the machine's subscriptions become events
    /// of their handles; every other event is handed on unchanged, in order
    /// ([`ManagerEvent::Engine`]). An announcement of a node starts the attempts that wait
    /// for it; the stop event ends every handle.
    pub fn handle_event(&mut self, now: Duration, event: ControllerEvent) {
        if self.stopped {
            self.output.push_back(ManagerEvent::Engine(event));
            return;
        }
        self.route(now, event);
    }

    fn route(&mut self, now: Duration, event: ControllerEvent) {
        if let Some((subscription, node)) = subscription_of(&event) {
            if let Some(handle) = self.live.get(&subscription).copied() {
                self.apply(now, handle, event);
            } else if self.retired.contains(&subscription) {
                // Queued by the engine before the machine ended the subscription.
            } else if self.attempts.values().any(|attempt| attempt.node == node) {
                self.early.push(event);
            } else {
                self.output.push_back(ManagerEvent::Engine(event));
            }
            return;
        }
        match &event {
            ControllerEvent::NodeAnnounced { node } => {
                for entry in self.entries.values_mut() {
                    if entry.node == *node
                        && let State::Waiting { until } = &mut entry.state
                    {
                        *until = (*until).min(now);
                    }
                }
            }
            ControllerEvent::FabricRestored => {
                self.restores += 1;
                let mut resumed = Vec::new();
                for (handle, entry) in &mut self.entries {
                    match &mut entry.state {
                        State::Parked => {
                            entry.state = State::Waiting { until: now };
                            resumed.push((*handle, entry.retry));
                        }
                        // Whatever the attempt failed for while the fabric was missing,
                        // the node may answer now.
                        State::Waiting { until } => *until = (*until).min(now),
                        _ => {}
                    }
                }
                for (handle, attempt) in resumed {
                    self.emit(
                        handle,
                        SubscriptionEvent::Resubscribing {
                            attempt,
                            wait: Duration::ZERO,
                        },
                    );
                }
            }
            ControllerEvent::Stopped(_) => {
                self.stopped = true;
                self.entries.clear();
                self.live.clear();
                self.attempts.clear();
                self.early.clear();
                self.actions.clear();
            }
            _ => {}
        }
        self.output.push_back(ManagerEvent::Engine(event));
    }

    /// Turns an engine event of the subscription that `handle` holds into the handle's.
    fn apply(&mut self, now: Duration, handle: SubscriptionHandle, event: ControllerEvent) {
        let Some(entry) = self.entries.get_mut(&handle) else {
            return;
        };
        match event {
            ControllerEvent::Report {
                attributes, events, ..
            } => {
                let events = fresh_events(&mut entry.watermark, events);
                if !attributes.is_empty() || !events.is_empty() {
                    self.emit(handle, SubscriptionEvent::Report { attributes, events });
                }
            }
            ControllerEvent::SubscriptionEstablished { max_interval, .. } => {
                if let State::Live { established, .. } = &mut entry.state {
                    *established = true;
                }
                entry.retry = 0;
                let was_unreachable = core::mem::take(&mut entry.unreachable);
                self.emit(handle, SubscriptionEvent::Established { max_interval });
                if was_unreachable {
                    self.emit(handle, SubscriptionEvent::Reachable);
                }
            }
            ControllerEvent::SubscriptionLost {
                subscription,
                cause,
                ..
            } => {
                self.live.remove(&subscription);
                self.emit(handle, SubscriptionEvent::Lost { cause });
                self.schedule(now, handle, Duration::ZERO);
            }
            _ => {}
        }
    }

    fn emit(&mut self, handle: SubscriptionHandle, event: SubscriptionEvent) {
        self.output
            .push_back(ManagerEvent::Subscription { handle, event });
    }

    fn retire(&mut self, subscription: SubscriptionId) {
        self.actions.push_back(Action::Unsubscribe { subscription });
        self.retired.push_back(subscription);
        if self.retired.len() > RETIRED_MEMORY {
            self.retired.pop_front();
        }
    }

    /// Plans the next attempt of `handle` by the schedule and tells the consumer.
    fn schedule(&mut self, now: Duration, handle: SubscriptionHandle, minimum: Duration) {
        let Some(entry) = self.entries.get_mut(&handle) else {
            return;
        };
        let attempt = entry.retry;
        let wait = resubscribe_delay(attempt, &mut self.random, minimum);
        entry.state = State::Waiting {
            until: now.saturating_add(wait),
        };
        self.emit(handle, SubscriptionEvent::Resubscribing { attempt, wait });
    }

    /// Takes in events that arrived before the attempt that explains them had ended.
    fn replay(&mut self, now: Duration) {
        for event in core::mem::take(&mut self.early) {
            self.route(now, event);
        }
    }

    /// The attempt `attempt` ended with a subscription. The handle is established when the
    /// engine's event says so, which may have been taken in already.
    pub fn attempt_succeeded(
        &mut self,
        now: Duration,
        attempt: AttemptId,
        subscription: SubscriptionId,
    ) {
        let Some(Attempt { handle, .. }) = self.attempts.remove(&attempt) else {
            return;
        };
        match handle.and_then(|handle| Some((handle, self.entries.get_mut(&handle)?))) {
            Some((handle, entry)) => {
                entry.state = State::Live {
                    subscription,
                    established: false,
                };
                self.live.insert(subscription, handle);
            }
            // Nobody waits for it any more.
            None => self.retire(subscription),
        }
        self.replay(now);
    }

    /// The attempt `attempt` failed with `error`. The next attempt is planned by the
    /// schedule and is never earlier than `minimum_wait` from now: the wait a busy device
    /// asked for, [`Duration::ZERO`] when it asked for none.
    ///
    /// An attempt that failed with the engine's `FabricMissing` says nothing about the
    /// device and is not counted. Its handle waits for the engine to report the fabric back
    /// and tries then, or at once when that report came while the attempt was in flight.
    pub fn attempt_failed(
        &mut self,
        now: Duration,
        attempt: AttemptId,
        error: matter_rs_engine::Error,
        minimum_wait: Duration,
    ) {
        let Some(Attempt {
            handle, restores, ..
        }) = self.attempts.remove(&attempt)
        else {
            return;
        };
        let restored = self.restores > restores;
        if let Some((handle, entry)) =
            handle.and_then(|handle| Some((handle, self.entries.get_mut(&handle)?)))
        {
            let without_fabric = matches!(error, matter_rs_engine::Error::FabricMissing);
            let failed = entry.retry;
            if !without_fabric {
                entry.retry = entry.retry.saturating_add(1);
            }
            let first = !core::mem::replace(&mut entry.unreachable, true);
            if without_fabric {
                entry.state = if restored {
                    State::Waiting { until: now }
                } else {
                    State::Parked
                };
            }
            self.emit(
                handle,
                SubscriptionEvent::AttemptFailed {
                    attempt: failed,
                    error,
                },
            );
            if first {
                self.emit(handle, SubscriptionEvent::Unreachable);
            }
            if !without_fabric {
                self.schedule(now, handle, minimum_wait);
            } else if restored {
                self.emit(
                    handle,
                    SubscriptionEvent::Resubscribing {
                        attempt: failed,
                        wait: Duration::ZERO,
                    },
                );
            }
        }
        self.replay(now);
    }

    /// The next engine call that is due at `now`, if any. The driver calls it until it
    /// returns `None`.
    pub fn poll_action(&mut self, now: Duration) -> Option<Action> {
        if let Some(action) = self.actions.pop_front() {
            return Some(action);
        }
        let (handle, entry) = self
            .entries
            .iter_mut()
            .find(|(_, entry)| matches!(entry.state, State::Waiting { until } if until <= now))?;
        let attempt = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        entry.state = State::Attempting { attempt };
        let mut request = entry.request.clone();
        if let Some(seen) = entry.watermark {
            request.event_min = Some(seen.saturating_add(1));
        }
        self.attempts.insert(
            attempt,
            Attempt {
                node: entry.node,
                handle: Some(*handle),
                restores: self.restores,
            },
        );
        Some(Action::Subscribe {
            attempt,
            node: entry.node,
            request,
        })
    }

    /// The earliest moment at which [`poll_action`](Self::poll_action) has more to hand out
    /// than now; `None` while nothing waits. It changes with every call that takes something
    /// in, so the driver asks again after each.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.entries
            .values()
            .filter_map(|entry| match entry.state {
                State::Waiting { until } => Some(until),
                _ => None,
            })
            .min()
    }

    /// The next event for the consumer, if any.
    pub fn poll_event(&mut self) -> Option<ManagerEvent> {
        self.output.pop_front()
    }

    /// What the machine knows about `handle`; `None` when the handle is not the machine's.
    #[must_use]
    pub fn info(&self, handle: SubscriptionHandle) -> Option<HandleInfo> {
        self.entries.get(&handle).map(|entry| HandleInfo {
            node: entry.node,
            established: matches!(
                entry.state,
                State::Live {
                    established: true,
                    ..
                }
            ),
            reachable: !entry.unreachable,
            watermark: entry.watermark,
        })
    }

    /// The handles in the machine's care, in the order they were handed out.
    pub fn handles(&self) -> impl Iterator<Item = SubscriptionHandle> + '_ {
        self.entries.keys().copied()
    }

    /// Whether the engine's stop event has been handled: every handle is gone and none can
    /// be made.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }
}

#[cfg(test)]
mod tests;
