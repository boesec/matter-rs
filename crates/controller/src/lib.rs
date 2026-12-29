//! Controller role of matter-rs (layer 2).
//!
//! The controller commissions Matter devices into a fabric of its own and controls them. It
//! sees the Matter engine only through the controller contract of the engine facade
//! ([`matter_rs_engine::controller`]) and never names an engine implementation.
//!
//! The crate is `no_std` with `alloc` unless the default `std` feature is enabled, and
//! runtime-neutral: it names no executor and no clock.
//!
//! # What is here
//!
//! The parts of the role that are decisions rather than machinery, each a small, pure piece
//! that the later parts build on:
//!
//! - **Node ids** ([`NodeIdAllocator`]): the engine leaves the node id of a commissioned
//!   device to the product. The allocator hands them out in ascending order, never twice and
//!   never the controller's own, and records each one in the storage before it is used.
//! - **The resubscription schedule** ([`backoff`]): how long to wait before the attempt with
//!   a given retry index, as a pure function of the index and a random source. It is the
//!   schedule of the Matter SDK; its source is cited in the module.
//! - **The attestation policy** ([`attestation`]): the mapping from the terms a configuration
//!   uses to the [`AttestationPolicy`](matter_rs_engine::AttestationPolicy) a commissioning is
//!   run with, which refuses terms that no configuration may accept.
//! - **Subscriptions that survive** ([`subscription`]): a stable handle over the engine's
//!   one-shot subscriptions. The [`SubscriptionManager`] subscribes again by the schedule
//!   when a subscription is lost, at once when the node announces itself, and delivers no
//!   event of a device twice. Time and sleeping are injected through its [`Timer`]; the state
//!   machine underneath ([`SubscriptionMachine`]) does no input or output at all.
//! - **The registry of commissioned nodes** ([`registry`]): for every node its structure and
//!   the last value of every attribute, from one subscription per node to everything it has.
//!   The [`Registry`] writes both to the storage, serves them after a restart before any
//!   device has answered, says of every value whether it is current or last known, follows
//!   changes of structure, and removes a node also when its device is gone. It also keeps
//!   the settings the operator makes per node: how the node is shown to the outside
//!   ([`registry::exposure`]). On request it names the controller's fabric on every node
//!   ([`Registry::set_fabric_label`]).
//! - **Other administrators** ([`admin`]): what removing another administrator from a device
//!   needs before the device is told: a confirmation that names the entry by more than its
//!   index, a list read just now, and that the entry is not the controller's own.
//! - **Firmware updates** ([`updates`]): which update there is for a device, from what the
//!   ledger lists for its product and what the operator's folder holds: every newer version
//!   that applies is looked at, the folder wins for the same version, and a product nobody
//!   says anything about is never called up to date.
//! - **Groups** ([`groups`], Cargo feature `groups`): groups of endpoints of the
//!   controller's nodes that one message switches: what every member device is to have
//!   against what it was given, the steps that give and take it, and the record of both.
//! - **Thread networks** ([`thread`], Cargo feature `thread`): the datasets of the Thread
//!   networks the operator imported, kept as secrets, the border routers that announce
//!   themselves, and why a device that joined a Thread network is not reached.
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use matter_rs_controller::backoff::resubscribe_delay;
//! use matter_rs_controller::{attestation, NodeIdAllocator};
//! use matter_rs_engine::{AttestationFindingKind, MemoryStorage, NodeId};
//!
//! // Node ids for the devices to commission; the controller itself is node 1.
//! let mut ids = NodeIdAllocator::load(Arc::new(MemoryStorage::new()), NodeId::new(1))?;
//! assert_eq!(ids.allocate()?, NodeId::new(2));
//! assert_eq!(ids.allocate()?, NodeId::new(3));
//!
//! // The policy for a configuration that admits development devices.
//! let policy = attestation::attestation_policy(["unknown-root", "test-declaration-signer"])?;
//! assert!(policy.accepts(AttestationFindingKind::UnknownRoot));
//! assert!(attestation::attestation_policy(["nonce-mismatch"]).is_err());
//!
//! // The wait before the third resubscription attempt (index 2): between 3 s and 10 s.
//! let mut random = || 4_000_u32;
//! let wait = resubscribe_delay(2, &mut random, Duration::ZERO);
//! assert_eq!(wait, Duration::from_secs(7));
//! # Ok::<(), matter_rs_controller::Error>(())
//! ```
//!
//! Unsafe code is forbidden in every crate of this workspace, twice over: by the workspace lint
//! and by the attribute at the crate root; doc tests inherit the rule through
//! `#![doc(test(attr(forbid(unsafe_code))))]`.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

extern crate alloc;

pub mod admin;
pub mod attestation;
pub mod backoff;
mod error;
#[cfg(feature = "groups")]
pub mod groups;
mod node_id;
pub mod registry;
pub mod subscription;
#[cfg(feature = "thread")]
pub mod thread;
pub mod updates;

pub use admin::AdminConfirmation;
pub use error::Error;
pub use node_id::{NODE_ID_KEY, NodeIdAllocator};
pub use registry::{
    Bridged, Exposure, ExposureChange, FabricRemoval, Freshness, NodeState, NodeStructure,
    NodeView, Registry, RegistryConfig, RegistryEvent,
};
pub use subscription::{
    ManagerEvent, SubscriptionEvent, SubscriptionHandle, SubscriptionMachine, SubscriptionManager,
    Timer,
};
