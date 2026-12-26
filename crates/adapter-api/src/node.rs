//! What an adapter learns about the node it feeds: its identity and its commissioning state.
//!
//! The host keeps one [`NodeCell`] per node and hands every adapter context a [`NodeInfo`] on
//! it. Under the supervisor the identity is set by the host before the run and the state is fed
//! from the bridge's events (commissioning changes, fabrics added or removed), so every adapter
//! sees the same, current state without wiring of its own.
//!
//! Like the rest of the context this uses `core::future` only: [`NodeStateWatch::changed`] works
//! on any executor.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::task::{Poll, Waker};

use crate::sync::Lock;

/// The Matter identity of the node: what it announces to controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeIdentity {
    /// The vendor id.
    pub vendor_id: u16,
    /// The product id.
    pub product_id: u16,
}

/// The commissioning state of the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NodeState {
    /// Whether the node is part of at least one fabric.
    pub commissioned: bool,
    /// Whether a commissioning window is open.
    pub window_open: bool,
    /// How many fabrics the node is part of.
    pub fabric_count: u32,
}

/// The node as an adapter sees it; see [`AdapterContext::node`](crate::AdapterContext::node).
#[derive(Clone)]
pub struct NodeInfo {
    cell: Arc<NodeCell>,
}

impl fmt::Debug for NodeInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeInfo")
            .field("identity", &self.identity())
            .field("state", &self.state().current())
            .finish()
    }
}

impl NodeInfo {
    pub(crate) fn new(cell: Arc<NodeCell>) -> Self {
        Self { cell }
    }

    /// The identity the node announces; `None` when the host did not say.
    #[must_use]
    pub fn identity(&self) -> Option<NodeIdentity> {
        self.cell.inner.with(|inner| inner.identity)
    }

    /// A watch on the node's commissioning state. A new watch counts the current state as seen:
    /// [`changed`](NodeStateWatch::changed) waits for the next change.
    #[must_use]
    pub fn state(&self) -> NodeStateWatch {
        let seen = self.cell.inner.with(|inner| inner.version);
        NodeStateWatch {
            cell: Arc::clone(&self.cell),
            seen,
        }
    }
}

/// The node's commissioning state and its changes; see [`NodeInfo::state`].
///
/// `None` means the node is not running yet: the host has not learned its state. Every clone
/// tracks what it has seen on its own.
#[derive(Clone)]
pub struct NodeStateWatch {
    cell: Arc<NodeCell>,
    seen: u64,
}

impl fmt::Debug for NodeStateWatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeStateWatch")
            .field("current", &self.current())
            .field("seen", &self.seen)
            .finish()
    }
}

impl NodeStateWatch {
    /// The state now; `None` while the node is not running.
    #[must_use]
    pub fn current(&self) -> Option<NodeState> {
        self.cell.inner.with(|inner| inner.state)
    }

    /// Waits until the state differs from the one this watch saw last, marks the new one as
    /// seen and returns it. Resolves at once when a change happened since.
    pub async fn changed(&mut self) -> Option<NodeState> {
        core::future::poll_fn(|cx| {
            let ready = self.cell.inner.with(|inner| {
                if inner.version != self.seen {
                    return Some((inner.version, inner.state));
                }
                if !inner.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    inner.wakers.push(cx.waker().clone());
                }
                None
            });
            match ready {
                Some((version, state)) => {
                    self.seen = version;
                    Poll::Ready(state)
                }
                None => Poll::Pending,
            }
        })
        .await
    }
}

/// The host's side of the node information: one per node, shared by every context.
pub(crate) struct NodeCell {
    inner: Lock<CellInner>,
}

struct CellInner {
    identity: Option<NodeIdentity>,
    state: Option<NodeState>,
    /// Counts the changes of `state`.
    version: u64,
    wakers: Vec<Waker>,
}

impl NodeCell {
    // The supervisor, which needs `std`, is the only host; a `no_std` build reads a cell and
    // never fills one.
    #[cfg(any(feature = "std", test))]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Lock::new(CellInner {
                identity: None,
                state: None,
                version: 0,
                wakers: Vec::new(),
            }),
        })
    }

    #[cfg(any(feature = "std", test))]
    pub(crate) fn set_identity(&self, identity: NodeIdentity) {
        self.inner.with(|inner| inner.identity = Some(identity));
    }

    /// Sets the state; the watches are woken only when it changed.
    #[cfg(any(feature = "std", test))]
    pub(crate) fn set_state(&self, state: Option<NodeState>) {
        let wakers = self.inner.with(|inner| {
            if inner.state == state {
                return Vec::new();
            }
            inner.state = state;
            inner.version += 1;
            core::mem::take(&mut inner.wakers)
        });
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn state(&self) -> Option<NodeState> {
        self.inner.with(|inner| inner.state)
    }
}

impl fmt::Debug for NodeCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeCell")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll};

    use super::{NodeCell, NodeIdentity, NodeInfo, NodeState};

    const COMMISSIONED: NodeState = NodeState {
        commissioned: true,
        window_open: false,
        fabric_count: 1,
    };

    #[test]
    fn identity_is_none_until_the_host_sets_it() {
        let cell = NodeCell::new();
        let info = NodeInfo::new(cell.clone());
        assert_eq!(info.identity(), None);
        let identity = NodeIdentity {
            vendor_id: 0xFFF1,
            product_id: 0x8001,
        };
        cell.set_identity(identity);
        assert_eq!(info.identity(), Some(identity));
        assert!(alloc::format!("{info:?}").contains("product_id: 32769"));
    }

    #[test]
    fn watch_sees_changes_only() {
        let cell = NodeCell::new();
        let info = NodeInfo::new(cell.clone());
        let mut watch = info.state();
        assert_eq!(watch.current(), None);
        let mut cx = Context::from_waker(core::task::Waker::noop());
        assert_eq!(pin!(watch.changed()).poll(&mut cx), Poll::Pending);

        cell.set_state(Some(NodeState::default()));
        assert_eq!(
            pin!(watch.changed()).poll(&mut cx),
            Poll::Ready(Some(NodeState::default()))
        );
        // Setting the same state again is no change.
        cell.set_state(Some(NodeState::default()));
        assert_eq!(pin!(watch.changed()).poll(&mut cx), Poll::Pending);

        // A watch made now counts the current state as seen.
        let mut late = info.state();
        cell.set_state(Some(COMMISSIONED));
        assert_eq!(watch.current(), Some(COMMISSIONED));
        assert_eq!(
            pin!(late.changed()).poll(&mut cx),
            Poll::Ready(Some(COMMISSIONED))
        );
        assert_eq!(
            pin!(watch.changed()).poll(&mut cx),
            Poll::Ready(Some(COMMISSIONED))
        );
        assert!(alloc::format!("{watch:?}").contains("commissioned: true"));
    }
}
