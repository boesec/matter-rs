//! Opening and closing a commissioning window of the node from an adapter.
//!
//! A commissioned node needs an open commissioning window before a further controller can
//! join it. An adapter that carries such a request from the outside (a message on a broker, a
//! button on a bus) passes it on through the [`CommissioningControl`] of its context; the
//! host, which runs the node, implements [`CommissioningHost`] and decides what happens.
//!
//! The window is always a basic one: it uses the node's own setup passcode and discriminator,
//! so no new secret comes into being and nothing here ever carries a passcode or a pairing
//! code. The adapter learns the result like every other change of the node, through
//! [`NodeStateWatch`](crate::NodeStateWatch).
//!
//! Like the rest of the context this uses `core::future` only: the control works on any
//! executor.
//!
//! The host side (the cell the host's control is kept in) is crate-private and used by the
//! supervisor, which exists only with `std`; in other builds it is compiled but unused, hence
//! the allowance below.

#![cfg_attr(not(feature = "std"), allow(dead_code))]

use alloc::sync::Arc;
use core::fmt;
use core::time::Duration;

use matter_rs_engine::BoxFuture;

use crate::error::Error;
use crate::id::AdapterId;
use crate::sync::Lock;

/// How long a commissioning window stays open: 180 to 900 seconds, the range Matter allows
/// for a basic window. The default is the longest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowDuration(u16);

impl WindowDuration {
    /// The shortest window, in seconds.
    pub const MIN_SECONDS: u16 = 180;
    /// The longest window, in seconds.
    pub const MAX_SECONDS: u16 = 900;
    /// The duration used when a request names none: the longest.
    pub const DEFAULT: Self = Self(Self::MAX_SECONDS);

    /// A duration of `seconds`.
    ///
    /// # Errors
    ///
    /// [`InvalidWindowDuration`] when `seconds` is outside 180 to 900.
    pub fn from_seconds(seconds: u64) -> Result<Self, InvalidWindowDuration> {
        u16::try_from(seconds)
            .ok()
            .filter(|seconds| (Self::MIN_SECONDS..=Self::MAX_SECONDS).contains(seconds))
            .map(Self)
            .ok_or(InvalidWindowDuration { seconds })
    }

    /// The duration in seconds.
    #[must_use]
    pub const fn seconds(self) -> u16 {
        self.0
    }

    /// The duration.
    #[must_use]
    pub const fn duration(self) -> Duration {
        // Lossless; `u64::from` is not callable in a `const fn`.
        Duration::from_secs(self.0 as u64)
    }
}

impl Default for WindowDuration {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for WindowDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} s", self.0)
    }
}

/// A duration a commissioning window cannot have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidWindowDuration {
    /// The seconds that were asked for.
    pub seconds: u64,
}

impl fmt::Display for InvalidWindowDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a commissioning window stays open for {} to {} seconds, not {}",
            WindowDuration::MIN_SECONDS,
            WindowDuration::MAX_SECONDS,
            self.seconds
        )
    }
}

impl core::error::Error for InvalidWindowDuration {}

/// The host's side of the commissioning control: what opens and closes the window of the node.
///
/// A host that lets adapters control the window implements this over its running node and
/// gives it to whatever builds the adapter contexts (the supervisor's
/// `set_commissioning_host`). `requester` is the adapter instance that asks, for the host's
/// log. Neither method ever returns or logs a passcode or a pairing code.
pub trait CommissioningHost: Send + Sync {
    /// Opens a basic commissioning window for `duration`. A window that is open already is
    /// replaced, so that the new duration counts from now.
    ///
    /// # Errors
    ///
    /// The host's reason when the window was not opened.
    fn open<'a>(
        &'a self,
        requester: &AdapterId,
        duration: WindowDuration,
    ) -> BoxFuture<'a, Result<(), Error>>;

    /// Closes the commissioning window; succeeds when none is open.
    ///
    /// # Errors
    ///
    /// The host's reason when the window was not closed.
    fn close<'a>(&'a self, requester: &AdapterId) -> BoxFuture<'a, Result<(), Error>>;
}

/// Where the host's commissioning control is kept: one per node, shared by every context, so
/// that a host can set it at any time.
pub(crate) struct HostCell {
    host: Lock<Option<Arc<dyn CommissioningHost>>>,
}

impl HostCell {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            host: Lock::new(None),
        })
    }

    pub(crate) fn set(&self, host: Option<Arc<dyn CommissioningHost>>) {
        self.host.with(|current| *current = host);
    }

    fn get(&self) -> Option<Arc<dyn CommissioningHost>> {
        self.host.with(|current| current.clone())
    }
}

impl fmt::Debug for HostCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostCell")
            .field("set", &self.get().is_some())
            .finish()
    }
}

/// Opens and closes the commissioning window of the node; see
/// [`AdapterContext::commissioning`](crate::AdapterContext::commissioning).
#[derive(Clone)]
pub struct CommissioningControl {
    id: AdapterId,
    cell: Arc<HostCell>,
}

impl fmt::Debug for CommissioningControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommissioningControl")
            .field("adapter", &self.id)
            .field("available", &self.is_available())
            .finish()
    }
}

impl CommissioningControl {
    pub(crate) fn new(id: AdapterId, cell: Arc<HostCell>) -> Self {
        Self { id, cell }
    }

    /// Whether the host lets adapters control the window at all.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.cell.get().is_some()
    }

    /// Opens a basic commissioning window for `duration`; a window that is open already is
    /// replaced. The window closes by itself when the duration is over or a commissioning
    /// completes.
    ///
    /// # Errors
    ///
    /// [`Error::NoCommissioningControl`] when the host offers no control; otherwise the host's
    /// reason.
    pub async fn open(&self, duration: WindowDuration) -> Result<(), Error> {
        let host = self.cell.get().ok_or(Error::NoCommissioningControl)?;
        host.open(&self.id, duration).await
    }

    /// Closes the commissioning window; succeeds when none is open.
    ///
    /// # Errors
    ///
    /// [`Error::NoCommissioningControl`] when the host offers no control; otherwise the host's
    /// reason.
    pub async fn close(&self) -> Result<(), Error> {
        let host = self.cell.get().ok_or(Error::NoCommissioningControl)?;
        host.close(&self.id).await
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::string::ToString;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use core::time::Duration;

    use matter_rs_engine::BoxFuture;

    use super::{
        CommissioningControl, CommissioningHost, HostCell, InvalidWindowDuration, WindowDuration,
    };
    use crate::error::Error;
    use crate::id::AdapterId;
    use crate::sync::Lock;

    #[test]
    fn duration_keeps_the_bounds_of_a_basic_window() {
        assert_eq!(WindowDuration::default().seconds(), 900);
        assert_eq!(WindowDuration::from_seconds(180).unwrap().seconds(), 180);
        assert_eq!(
            WindowDuration::from_seconds(900).unwrap().duration(),
            Duration::from_secs(900)
        );
        assert_eq!(
            WindowDuration::from_seconds(300).unwrap().to_string(),
            "300 s"
        );
        for seconds in [0, 1, 179, 901, 65_536 + 300, u64::MAX] {
            assert_eq!(
                WindowDuration::from_seconds(seconds),
                Err(InvalidWindowDuration { seconds }),
            );
        }
        assert_eq!(
            InvalidWindowDuration { seconds: 60 }.to_string(),
            "a commissioning window stays open for 180 to 900 seconds, not 60"
        );
    }

    /// Records what it is asked to do.
    struct Recorder(Lock<Vec<alloc::string::String>>);

    impl CommissioningHost for Recorder {
        fn open<'a>(
            &'a self,
            requester: &AdapterId,
            duration: WindowDuration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            let line = alloc::format!("{requester} opens for {duration}");
            Box::pin(async move {
                self.0.with(|lines| lines.push(line));
                Ok(())
            })
        }

        fn close<'a>(&'a self, requester: &AdapterId) -> BoxFuture<'a, Result<(), Error>> {
            let line = alloc::format!("{requester} closes");
            Box::pin(async move {
                self.0.with(|lines| lines.push(line));
                Ok(())
            })
        }
    }

    fn now<T>(future: impl Future<Output = T>) -> T {
        let mut cx = Context::from_waker(Waker::noop());
        match pin!(future).poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the future is not ready"),
        }
    }

    #[test]
    fn control_reaches_the_host_once_one_is_set() {
        let cell = HostCell::new();
        let control = CommissioningControl::new(AdapterId::new("mqtt", "home"), cell.clone());
        assert!(!control.is_available());
        assert_eq!(
            now(control.open(WindowDuration::DEFAULT)),
            Err(Error::NoCommissioningControl)
        );
        assert_eq!(now(control.close()), Err(Error::NoCommissioningControl));

        let recorder = Arc::new(Recorder(Lock::new(Vec::new())));
        cell.set(Some(recorder.clone()));
        assert!(control.is_available());
        assert!(alloc::format!("{control:?}").contains("available: true"));
        now(control.open(WindowDuration::from_seconds(300).unwrap())).unwrap();
        now(control.close()).unwrap();
        assert_eq!(
            recorder.0.with(|lines| lines.clone()),
            ["mqtt/home opens for 300 s", "mqtt/home closes"]
        );

        cell.set(None);
        assert_eq!(now(control.close()), Err(Error::NoCommissioningControl));
    }
}
