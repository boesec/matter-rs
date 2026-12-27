//! What the service counts about itself, for adapters that show it to their side.
//!
//! Counts only: no id of a node or a fabric, no address, no name and no reason of a failure is
//! in it, so an adapter may publish all of it. A count the service does not know is `None`,
//! never zero. What the operating system knows about the process (memory, processor time) is
//! not here: an adapter that shows it reads it itself, at the interval it publishes at.

use core::time::Duration;

/// What the service counts about itself at one moment; see
/// [`AdapterContext::statistics`](crate::AdapterContext::statistics).
///
/// Counts only: no id, no address, no name and no reason of a failure is in it. A count the
/// service does not know is `None`, never zero.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServiceStatistics {
    /// How long the service has been running, measured from the moment it had started its node.
    pub uptime: Duration,
    /// How many fabrics the node is part of; `None` while the node's state is not known.
    pub fabrics: Option<u32>,
    /// How many endpoints the bridged devices take on the node, the parent endpoints of
    /// composed devices included.
    pub endpoints: usize,
    /// How many endpoints bridged devices can take at most; `None` when the engine has no
    /// limit.
    pub max_endpoints: Option<usize>,
    /// The devices the service controls itself; `None` without a controller, and until the
    /// controller has loaded its devices.
    pub nodes: Option<NodeCounts>,
    /// The adapter instances of the configuration.
    pub adapters: AdapterCounts,
}

/// How many devices the service controls itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct NodeCounts {
    /// All of them, reachable or not.
    pub total: usize,
    /// Those that answer.
    pub reachable: usize,
}

/// How many adapter instances the service has. What the service runs under the supervisor for
/// itself ([`Supervisor::add_built_in`](crate::Supervisor::add_built_in)) is not counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdapterCounts {
    /// All of them, whatever their health.
    pub total: usize,
    /// Those that are [`Healthy`](crate::Health::Healthy).
    pub healthy: usize,
}

#[cfg(feature = "role-controller")]
impl NodeCounts {
    pub(crate) const fn new(total: usize, reachable: usize) -> Self {
        Self { total, reachable }
    }
}
