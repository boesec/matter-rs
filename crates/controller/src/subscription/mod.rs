//! Subscriptions that survive: a stable handle over the engine's one-shot subscriptions.
//!
//! The engine establishes a subscription once and reports its loss once; subscribing again is
//! left to the product ([`matter_rs_engine::controller`]). This module is that part. A
//! consumer asks once and gets a [`SubscriptionHandle`] that stays the same for as long as it
//! wants the subscription, whatever happens to the device: when the engine reports the
//! subscription lost, the manager subscribes again by the schedule of the Matter SDK
//! ([`backoff`](crate::backoff)), starts the attempt at once when the node announces itself,
//! and delivers no event of the device twice.
//!
//! # The two layers
//!
//! - [`SubscriptionMachine`] is the state machine alone. It performs no input or output and
//!   reads no clock: its driver passes in the time, the engine's events and the results of
//!   the engine calls, and asks for the calls that are due and for the moment to ask again
//!   ([`SubscriptionMachine::next_deadline`]). A product with an event loop of its own drives
//!   it directly.
//! - [`SubscriptionManager`] drives the machine for an async product. It borrows the running
//!   controller and a [`Timer`], the one thing the product injects: the time and a way to
//!   sleep until a moment. Everything happens inside [`SubscriptionManager::next`], which the
//!   consumer awaits in a loop; no task is spawned and no executor is named.
//!
//! The manager is the one consumer of the engine's events
//! ([`ControllerRunning::next_event`](matter_rs_engine::ControllerRunning::next_event)).
//! Events that are not about its subscriptions come out unchanged and in order as
//! [`ManagerEvent::Engine`].
//!
//! # What a handle reports
//!
//! [`SubscriptionEvent`], in the order a consumer meets them:
//!
//! | Event | When |
//! |---|---|
//! | [`Report`](SubscriptionEvent::Report) | The primed values after every establishment, changes afterwards. Events of the device are deduplicated (see below); attributes are passed on as the device reported them. |
//! | [`Established`](SubscriptionEvent::Established) | The device confirmed the subscription, after its primed reports, with the maximum interval it agreed to. |
//! | [`Lost`](SubscriptionEvent::Lost) | The engine reported the subscription lost, with its cause. |
//! | [`Resubscribing`](SubscriptionEvent::Resubscribing) | An attempt was planned: its retry index and the wait before it. After a loss the index is 0 and the wait zero. |
//! | [`AttemptFailed`](SubscriptionEvent::AttemptFailed) | An attempt failed, with the engine's error. |
//! | [`Unreachable`](SubscriptionEvent::Unreachable) | Once, after the first attempt that failed since the handle was last established (or since it was made). |
//! | [`Reachable`](SubscriptionEvent::Reachable) | Once, right after the `Established` that follows an `Unreachable`. |
//!
//! The first attempt of a new handle is announced by no event. A handle whose device is
//! there goes `Report`, `Established`; one that loses its subscription and gets it back at
//! once goes `Lost`, `Resubscribing { attempt: 0, wait: 0 }`, `Report`, `Established`; one
//! whose device stays away goes `Lost`, `Resubscribing`, `AttemptFailed`, `Unreachable`,
//! then `Resubscribing` and `AttemptFailed` in turn until the device is back: `Report`,
//! `Established`, `Reachable`.
//!
//! # The rules
//!
//! - **The schedule.** The wait before the attempt with retry index `n` is
//!   [`resubscribe_delay`](crate::backoff::resubscribe_delay)`(n, ..)`. The index counts the
//!   attempts that failed since the subscription was last established and starts again at 0
//!   with every establishment. The wait grows to at most 5 538 s and stays there: a handle
//!   never gives up.
//! - **A busy device.** [`SubscriptionMachine::attempt_failed`] takes the minimum wait a
//!   device asked for and never plans the next attempt earlier. The engine contract has no
//!   way to report such a wait yet, so the manager passes none.
//! - **Announcements.** [`ControllerEvent::NodeAnnounced`](matter_rs_engine::ControllerEvent)
//!   for a node starts the attempts that wait for that node at once. It changes nothing for a
//!   handle that is established or whose attempt is in flight.
//! - **No event twice.** A handle remembers the highest event number it delivered, its
//!   watermark. Every attempt asks the device for events from the watermark plus one only,
//!   and an event at or below the watermark that arrives anyway is dropped. The watermark
//!   starts below the `event_min` of the consumer's request, if it has one. This relies on
//!   event numbers that only grow, as Matter requires of a device, also across its restarts.
//! - **The ceiling.** A maximum interval above [`MAX_INTERVAL_CEILING`] (300 s) is lowered to
//!   it; a lower one is kept. The device may still settle on another interval, which
//!   `Established` reports.
//! - **The controller's fabric.** While the controller's fabric is missing on its node (the
//!   engine's `FabricMissing`), an attempt says nothing about its device: it is reported as
//!   `AttemptFailed` and, the first time, `Unreachable`, but it is not counted and no wait
//!   is planned. The handle tries again as soon as the engine reports the fabric back
//!   ([`ControllerEvent::FabricRestored`](matter_rs_engine::ControllerEvent)), announced by
//!   `Resubscribing` with the wait zero; so does every handle that waits for another reason.
//! - **Unsubscribing** works in every state and is final: the timer is gone, an attempt in
//!   flight is disowned and its subscription ended as soon as the engine names it, and no
//!   event of the handle follows, not even one that was ready to be handed out.
//! - **Nodes are independent.** Every handle has its own timer and its own attempt; attempts
//!   run at the same time, so a node that does not answer delays nobody else.
//! - **The engine's stop** ends every handle without an event of its own; the stop event is
//!   handed on, and [`SubscriptionManager::next`] fails after it.
//!
//! Several handles on one node must ask the device to keep the other subscriptions
//! (`keep_subscriptions` of the request), on every attempt: a request without it makes the
//! device drop the subscriptions of the other handles, which then subscribe again and drop
//! this one.
//!
//! Subscriptions are not persisted. Re-establishing them after the controller restarted is
//! the part of whoever keeps the list of nodes.

use core::fmt;
use core::time::Duration;

use alloc::vec::Vec;
use matter_rs_engine::{
    AttributeReport, ControllerEvent, EventReport, NodeId, SubscriptionLossCause,
};

mod machine;
mod manager;

pub use machine::{Action, AttemptId, SubscriptionMachine};
pub use manager::{SubscriptionManager, Timer};

/// The longest maximum interval a handle asks a device for. A device that stops reporting is
/// noticed after this time plus the engine's allowance for a report on its way.
pub const MAX_INTERVAL_CEILING: Duration = Duration::from_secs(300);

/// Names one subscription a consumer asked for, for as long as the consumer wants it. It does
/// not change when the subscription is lost and established again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriptionHandle(pub(crate) u64);

impl SubscriptionHandle {
    /// The handle as a number, for logs and messages. Unique within its manager.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SubscriptionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What happened to the subscription of a handle. The [module documentation](self) has the
/// order of the events.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SubscriptionEvent {
    /// The device confirmed the subscription; its primed reports came before.
    Established {
        /// The longest time without a report the device agreed to.
        max_interval: Duration,
    },
    /// What the device reported: the primed values after an establishment, changes
    /// afterwards. Never empty.
    Report {
        /// The reported attributes, as the device reported them.
        attributes: Vec<AttributeReport>,
        /// The reported events, without those the handle delivered before.
        events: Vec<EventReport>,
    },
    /// The subscription was lost. The manager subscribes again.
    Lost {
        /// Why the engine gave it up.
        cause: SubscriptionLossCause,
    },
    /// An attempt to subscribe again was planned.
    Resubscribing {
        /// The retry index of the attempt: how many attempts failed since the subscription
        /// was last established.
        attempt: u32,
        /// How long the manager waits before the attempt, from now. An announcement of the
        /// node cuts the wait short.
        wait: Duration,
    },
    /// An attempt failed; the next one is planned.
    AttemptFailed {
        /// The retry index of the attempt that failed.
        attempt: u32,
        /// The engine's error.
        error: matter_rs_engine::Error,
    },
    /// The node does not answer: the first attempt since the last establishment failed. The
    /// manager goes on trying.
    Unreachable,
    /// The node answers again: the subscription is established after it was unreachable.
    Reachable,
}

/// What a [`SubscriptionManager`] or a [`SubscriptionMachine`] hands to its consumer.
#[derive(Debug, Clone, PartialEq)]
pub enum ManagerEvent {
    /// An event of a handle.
    Subscription {
        /// The handle.
        handle: SubscriptionHandle,
        /// What happened to its subscription.
        event: SubscriptionEvent,
    },
    /// An event of the engine that is not about a subscription of the manager, unchanged.
    Engine(ControllerEvent),
}

/// What is known about a handle at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleInfo {
    /// The node the subscription is on.
    pub node: NodeId,
    /// Whether the subscription is established right now.
    pub established: bool,
    /// Whether no attempt failed since the subscription was last established.
    pub reachable: bool,
    /// The highest event number the handle delivered, when it delivered one or the request
    /// set a start.
    pub watermark: Option<u64>,
}
