//! The updates of the service itself, as its adapters see them: which version runs, which one
//! is offered, the update in progress and how the last one ended.
//!
//! The host takes the updates, decides about them and carries them out; it feeds a
//! [`ServiceUpdateHub`] (the supervisor's `set_service_updates`). An adapter finds the hub's
//! other side, [`ServiceUpdates`], in its context, shows what is there to its own side, and
//! may ask for the installation of one version when the operator allowed that
//! ([`ServiceUpdates::start_allowed`]). The host installs it only when it is the version
//! that is offered at that moment, for the same reasons and with the same refusals as for
//! the operator's own interfaces. There is nothing here to name a file or an address, to
//! look for updates, or to cancel one.
//!
//! What is here holds no secret: no token of an offer, no key, no address and no path. The
//! text of a version comes from whoever offers the update; a consumer writes it as its own
//! format escapes text.
//!
//! Like the rest of the contract this uses `core::future` only.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::task::{Poll, Waker};

use matter_rs_engine::BoxFuture;

use crate::id::AdapterId;
use crate::sync::Lock;

/// A version of the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SoftwareVersion {
    /// The number versions are compared by.
    pub number: u32,
    /// What people call the version, when that is known.
    pub text: Option<String>,
}

/// The update of the service that is in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningServiceUpdate {
    /// The version that is installed.
    pub version: SoftwareVersion,
    /// What happens right now, as a stable word (`downloading`, `applying`, ...).
    pub step: &'static str,
    /// How much of this step is done, in whole percent, when it can be told.
    pub percent: Option<u8>,
}

/// How the last update of the service ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedServiceUpdate {
    /// The version that was to be installed; `None` when it never came to be known.
    pub version: Option<SoftwareVersion>,
    /// How it ended, as a stable word; `updated` is success.
    pub end: String,
    /// The fixed name of the reason.
    pub reason: Option<String>,
    /// When it ended, in seconds since the Unix epoch.
    pub ended: u64,
}

/// What there is to say about updates of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceUpdate {
    /// Why the service takes no updates, as the fixed name of the reason; `None` when it
    /// takes them.
    pub off: Option<&'static str>,
    /// Whose confirmation an installation needs, as the configuration spells it.
    pub confirm: &'static str,
    /// What runs.
    pub installed: SoftwareVersion,
    /// The version that is offered and waits for a confirmation at this service.
    pub offered: Option<SoftwareVersion>,
    /// The update in progress.
    pub running: Option<RunningServiceUpdate>,
    /// How the last one ended.
    pub last: Option<EndedServiceUpdate>,
}

/// Why the host did not begin an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceUpdateRefused {
    /// The reason in words, for a log.
    pub reason: String,
}

impl fmt::Display for ServiceUpdateRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl core::error::Error for ServiceUpdateRefused {}

/// The host's side of an installation an adapter asks for.
pub trait ServiceUpdateHost: Send + Sync {
    /// Begins the installation of `version` if it is the one that is offered now.
    /// `requester` is the adapter instance that asks, for the host's log. The answer says
    /// that the installation began, not that it ended.
    fn install(
        &self,
        requester: &AdapterId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), ServiceUpdateRefused>>;
}

struct HubInner {
    state: Option<Arc<ServiceUpdate>>,
    host: Option<Arc<dyn ServiceUpdateHost>>,
    /// Counts the changes of `state`.
    version: u64,
    wakers: Vec<Waker>,
}

/// What the host feeds: one per service, shared by every context.
///
/// A host that refers to the supervisor in turn must not be kept alive by the hub, which
/// the supervisor holds: it hands over something that refers to it weakly.
pub struct ServiceUpdateHub {
    start_allowed: bool,
    inner: Lock<HubInner>,
}

impl fmt::Debug for ServiceUpdateHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceUpdateHub")
            .field("start_allowed", &self.start_allowed)
            .field("state", &self.current())
            .finish_non_exhaustive()
    }
}

impl ServiceUpdateHub {
    /// A hub that knows nothing yet. `start_allowed` says whether adapters may ask for an
    /// installation.
    #[must_use]
    pub fn new(start_allowed: bool) -> Arc<Self> {
        Arc::new(Self {
            start_allowed,
            inner: Lock::new(HubInner {
                state: None,
                host: None,
                version: 0,
                wakers: Vec::new(),
            }),
        })
    }

    /// Shows the adapters `state`; they hear of it only when it differs from the last one.
    pub fn set(&self, state: ServiceUpdate) {
        let wakers = self.inner.with(|inner| {
            if inner.state.as_deref() == Some(&state) {
                return Vec::new();
            }
            inner.state = Some(Arc::new(state));
            inner.version += 1;
            core::mem::take(&mut inner.wakers)
        });
        for waker in wakers {
            waker.wake();
        }
    }

    /// Passes the adapters' requests to `host` from now on. Until then they are refused.
    pub fn serve(&self, host: Arc<dyn ServiceUpdateHost>) {
        self.inner.with(|inner| inner.host = Some(host));
    }

    /// What the adapters are shown now.
    #[must_use]
    pub fn current(&self) -> Option<Arc<ServiceUpdate>> {
        self.inner.with(|inner| inner.state.clone())
    }
}

/// Where the host's hub is kept: one per supervisor, shared by every context.
pub(crate) struct ServiceUpdateCell(Lock<Option<Arc<ServiceUpdateHub>>>);

#[cfg_attr(
    not(feature = "std"),
    allow(dead_code, reason = "only the supervisor fills it")
)]
impl ServiceUpdateCell {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Lock::new(None)))
    }

    pub(crate) fn set(&self, hub: Arc<ServiceUpdateHub>) {
        self.0.with(|current| *current = Some(hub));
    }

    pub(crate) fn get(&self) -> Option<Arc<ServiceUpdateHub>> {
        self.0.with(|current| current.clone())
    }
}

/// The updates of the service as an adapter sees them; see
/// [`AdapterContext::service_updates`](crate::AdapterContext::service_updates).
#[derive(Clone)]
pub struct ServiceUpdates {
    id: AdapterId,
    hub: Arc<ServiceUpdateHub>,
    seen: u64,
}

impl fmt::Debug for ServiceUpdates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceUpdates")
            .field("adapter", &self.id)
            .field("hub", &self.hub)
            .finish_non_exhaustive()
    }
}

impl ServiceUpdates {
    pub(crate) const fn new(id: AdapterId, hub: Arc<ServiceUpdateHub>) -> Self {
        Self { id, hub, seen: 0 }
    }

    /// Whether the operator lets adapters start an installation. It does not change while
    /// the service runs. An adapter that may not takes no such request from its side at all.
    #[must_use]
    pub fn start_allowed(&self) -> bool {
        self.hub.start_allowed
    }

    /// What is known now; `None` while the service starts.
    #[must_use]
    pub fn current(&self) -> Option<Arc<ServiceUpdate>> {
        self.hub.current()
    }

    /// Waits until there is something this handle has not seen and returns it. Resolves at
    /// once for what was there before the first call. States that follow each other faster
    /// than they are asked for are left out, the last one never.
    pub async fn changed(&mut self) -> Arc<ServiceUpdate> {
        let (version, state) = core::future::poll_fn(|cx| {
            self.hub.inner.with(|inner| {
                if let Some(state) = inner.state.as_ref().filter(|_| inner.version != self.seen) {
                    return Poll::Ready((inner.version, Arc::clone(state)));
                }
                if !inner.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    inner.wakers.push(cx.waker().clone());
                }
                Poll::Pending
            })
        })
        .await;
        self.seen = version;
        state
    }

    /// Asks the host to install `version`, which it does when it is the version offered now
    /// and everything else allows it. The answer comes when the installation has begun; how
    /// it goes on shows in the state.
    #[must_use]
    pub fn install(&self, version: u32) -> BoxFuture<'static, Result<(), ServiceUpdateRefused>> {
        let refuse = |reason: &str| -> BoxFuture<'static, Result<(), ServiceUpdateRefused>> {
            let refused = ServiceUpdateRefused {
                reason: String::from(reason),
            };
            Box::pin(core::future::ready(Err(refused)))
        };
        if !self.hub.start_allowed {
            return refuse("updates of the service are not started from here");
        }
        match self.hub.inner.with(|inner| inner.host.clone()) {
            Some(host) => host.install(&self.id, version),
            None => refuse("the service is still starting"),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use core::future::Future;
    use core::pin::pin;
    use core::task::Context;

    use super::*;

    fn state(number: u32) -> ServiceUpdate {
        ServiceUpdate {
            off: None,
            confirm: "local",
            installed: SoftwareVersion { number, text: None },
            offered: None,
            running: None,
            last: None,
        }
    }

    fn poll<T>(future: impl Future<Output = T>) -> Poll<T> {
        pin!(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    fn updates(hub: &Arc<ServiceUpdateHub>) -> ServiceUpdates {
        ServiceUpdates::new(AdapterId::new("mqtt", "home"), Arc::clone(hub))
    }

    /// Takes version 7 and nothing else.
    struct Seven;

    impl ServiceUpdateHost for Seven {
        fn install(
            &self,
            requester: &AdapterId,
            version: u32,
        ) -> BoxFuture<'static, Result<(), ServiceUpdateRefused>> {
            let answer = if version == 7 {
                Ok(())
            } else {
                Err(ServiceUpdateRefused {
                    reason: alloc::format!("{requester}: not offered"),
                })
            };
            Box::pin(core::future::ready(answer))
        }
    }

    #[test]
    fn a_watch_sees_what_is_there_and_then_changes_only() {
        let hub = ServiceUpdateHub::new(false);
        let mut early = updates(&hub);
        assert_eq!(early.current(), None);
        assert!(poll(early.changed()).is_pending());

        hub.set(state(1));
        let mut late = updates(&hub);
        for watch in [&mut early, &mut late] {
            assert_eq!(poll(watch.changed()), Poll::Ready(Arc::new(state(1))));
            assert!(poll(watch.changed()).is_pending());
        }
        // The same again is no change, and of several only the last one is seen.
        hub.set(state(1));
        assert!(poll(early.changed()).is_pending());
        hub.set(state(2));
        hub.set(state(3));
        assert_eq!(poll(early.changed()), Poll::Ready(Arc::new(state(3))));
        assert!(poll(early.changed()).is_pending());
    }

    #[test]
    fn an_installation_is_asked_for_only_where_the_operator_allows_it() {
        let hub = ServiceUpdateHub::new(false);
        hub.serve(Arc::new(Seven));
        assert!(!updates(&hub).start_allowed());
        assert!(matches!(
            poll(updates(&hub).install(7)),
            Poll::Ready(Err(_))
        ));

        let hub = ServiceUpdateHub::new(true);
        assert!(updates(&hub).start_allowed());
        let Poll::Ready(Err(starting)) = poll(updates(&hub).install(7)) else {
            panic!("nobody serves the request yet");
        };
        assert_eq!(starting.to_string(), "the service is still starting");
        hub.serve(Arc::new(Seven));
        assert_eq!(poll(updates(&hub).install(7)), Poll::Ready(Ok(())));
        let Poll::Ready(Err(refused)) = poll(updates(&hub).install(8)) else {
            panic!("the host refuses");
        };
        assert_eq!(refused.reason, "mqtt/home: not offered");
    }
}
