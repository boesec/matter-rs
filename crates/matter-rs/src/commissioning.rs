//! The commissioning window of the running node, opened and closed on request.
//!
//! A commissioned node keeps its commissioning window closed, and a further controller can
//! only join while one is open. The service opens and closes a window on two routes:
//!
//! - **by signal** (Unix): `SIGUSR1` opens, `SIGUSR2` closes. `matter-rs commissioning` is the
//!   command for it; it leaves what it was asked for in a request file and reads what the
//!   service did from a result file (see the [`files`] module);
//! - **from an adapter**: the [`Host`] is the commissioning control the adapter contexts
//!   offer. The MQTT adapter passes on what arrives on its `set` item, if the configuration
//!   switches that on;
//! - **from the management API** (Cargo feature `mgmt-api`): through the same [`Host`].
//!
//! All end in [`apply`], one request at a time, on the task that runs the service. The window
//! is always a basic one: it uses the node's own setup passcode and discriminator, so no new
//! code comes into being, and nothing here logs, prints or stores a passcode or a pairing
//! code. A window that is open already is closed first and opened again: the engine refuses a
//! second window, and the new duration is meant to count from the request.
//!
//! The engine does not say when an open window closes. The service knows it for the windows it
//! opened itself and keeps it in a [`WindowEnd`]; for the window of a node that starts without
//! a fabric and for one a controller opened the end is not known, and nothing invents one.

#[cfg(unix)]
pub(crate) mod cli;
#[cfg(unix)]
pub(crate) mod files;

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use matter_rs_adapter_api::{AdapterId, CommissioningHost, Error as AdapterError, WindowDuration};
use matter_rs_bridge::Bridge;
use matter_rs_engine::{BoxFuture, Window};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{info, warn};

use crate::error_chain;

/// How many requests of adapters may wait for the service; further ones are refused.
const QUEUE: usize = 8;

/// What is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Open a basic window for the duration.
    Open(WindowDuration),
    /// Close the window.
    Close,
}

impl Action {
    /// Opening for the seconds a command line gave.
    ///
    /// # Errors
    ///
    /// The message for a duration a window cannot have.
    pub(crate) fn open(seconds: u64) -> Result<Self, String> {
        WindowDuration::from_seconds(seconds)
            .map(Self::Open)
            .map_err(|error| error.to_string())
    }
}

/// Where a request came from, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// `SIGUSR1` or `SIGUSR2`, sent by `matter-rs commissioning`, `systemctl kill` or `kill`.
    #[cfg_attr(not(unix), allow(dead_code))]
    Signal,
    /// An adapter instance, through the commissioning control of its context.
    Adapter(AdapterId),
    /// A client of the management API.
    #[cfg(feature = "mgmt-api")]
    Api,
}

impl Route {
    /// The route's name in the log: `signal`, `api`, or the adapter's kind (`mqtt`).
    fn name(&self) -> &'static str {
        match self {
            Self::Signal => "signal",
            Self::Adapter(id) => id.kind,
            #[cfg(feature = "mgmt-api")]
            Self::Api => "api",
        }
    }

    /// The adapter instance behind the route; the others have none.
    fn adapter(&self) -> Option<&str> {
        match self {
            Self::Adapter(id) => Some(&id.instance),
            _ => None,
        }
    }
}

/// What the node did with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A window is open for the duration. `replaced` says that one was open before and was
    /// closed for it.
    Opened {
        /// How long the window stays open.
        duration: WindowDuration,
        /// Whether an open window was replaced.
        replaced: bool,
    },
    /// The window was closed.
    Closed,
    /// No window was open, so there was nothing to close.
    NotOpen,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Opened {
                duration,
                replaced: false,
            } => write!(
                f,
                "commissioning window open for {} seconds",
                duration.seconds()
            ),
            Self::Opened {
                duration,
                replaced: true,
            } => write!(
                f,
                "commissioning window open for {} seconds; the window that was open was replaced",
                duration.seconds()
            ),
            Self::Closed => f.write_str("commissioning window closed"),
            Self::NotOpen => f.write_str("no commissioning window was open"),
        }
    }
}

/// When the window the service opened last closes by itself; empty when no window is open and
/// when somebody else opened the one that is.
///
/// The lock is held while a request is applied, so whoever looks at the window sees it before
/// or after the request, never between the old window and the new one.
#[derive(Clone, Default)]
pub(crate) struct WindowEnd(Arc<Mutex<Option<Instant>>>);

impl WindowEnd {
    /// Forgets the end of a window that is closed. Called whenever the commissioning state
    /// changed, so that the end is not taken for that of the next window, which may be a
    /// controller's.
    pub(crate) async fn settle(&self, bridge: &Bridge) {
        let mut end = self.0.lock().await;
        // Asked now: the change that led here may be older than a window opened since.
        if let Ok(state) = bridge.commissioning_state().await
            && state.window.is_none()
        {
            *end = None;
        }
    }

    /// The node's fabrics and window as they are now, and how many whole seconds the window
    /// has left, a begun one included. `None` while the node does not run.
    #[cfg(feature = "mgmt-api")]
    pub(crate) async fn look(&self, bridge: &Bridge) -> Option<Look> {
        let end = self.0.lock().await;
        let state = bridge.commissioning_state().await.ok()?;
        let fabrics = bridge.fabrics().await.ok()?;
        let left = end
            .filter(|_| state.window.is_some())
            .and_then(|end| end.checked_duration_since(Instant::now()));
        Some(Look {
            commissioned: state.commissioned,
            fabrics: count(fabrics.len()),
            window: state.window,
            seconds_left: left.map(|left| left.as_secs() + u64::from(left.subsec_nanos() > 0)),
        })
    }
}

/// What [`WindowEnd::look`] saw.
#[cfg(feature = "mgmt-api")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Look {
    /// Whether the node is part of at least one fabric.
    pub(crate) commissioned: bool,
    /// How many fabrics it is part of.
    pub(crate) fabrics: u32,
    /// The window that is open.
    pub(crate) window: Option<matter_rs_engine::Window>,
    /// How long that window stays open, where the service knows.
    pub(crate) seconds_left: Option<u64>,
}

#[cfg(feature = "mgmt-api")]
fn count(number: usize) -> u32 {
    u32::try_from(number).unwrap_or(u32::MAX)
}

/// How many fabrics the node behind `bridge` has places for, as its engine says; `None`
/// without a limit.
#[cfg(feature = "mgmt-api")]
pub(crate) fn max_fabrics(bridge: &Bridge) -> Option<u32> {
    bridge.capabilities().max_fabrics.map(count)
}

/// Opens or closes the window of the node behind `bridge` and logs what happened, with the
/// route and the duration. The message of an error names what the engine refused; neither it
/// nor the log carries a passcode or a pairing code.
pub(crate) async fn apply(
    bridge: &Bridge,
    action: Action,
    route: &Route,
    end: &WindowEnd,
) -> Result<Outcome, String> {
    let result = {
        let mut end = end.0.lock().await;
        // The time runs from here at the latest: the window never is shown for longer than
        // it is open.
        let asked = Instant::now();
        let result = run(bridge, action).await;
        *end = match &result {
            Ok(Outcome::Opened { duration, .. }) => asked.checked_add(duration.duration()),
            _ => None,
        };
        result
    };
    let (route_name, adapter) = (route.name(), route.adapter());
    match &result {
        Ok(Outcome::Opened { duration, replaced }) => info!(
            route = route_name,
            adapter,
            duration_s = duration.seconds(),
            replaced,
            "commissioning window opened"
        ),
        Ok(Outcome::Closed) => info!(route = route_name, adapter, "commissioning window closed"),
        Ok(Outcome::NotOpen) => info!(
            route = route_name,
            adapter, "no commissioning window is open, nothing to close"
        ),
        Err(error) => warn!(
            route = route_name,
            adapter,
            error = error.as_str(),
            "the commissioning window was not changed"
        ),
    }
    result
}

async fn run(bridge: &Bridge, action: Action) -> Result<Outcome, String> {
    let failed =
        |what: &str, error: &matter_rs_bridge::Error| format!("{what}: {}", error_chain(error));
    let open = bridge
        .commissioning_state()
        .await
        .map_err(|error| failed("the commissioning state cannot be read", &error))?
        .window
        .is_some();
    match action {
        Action::Close if !open => Ok(Outcome::NotOpen),
        Action::Close => bridge
            .close_commissioning_window()
            .await
            .map(|()| Outcome::Closed)
            .map_err(|error| failed("the commissioning window cannot be closed", &error)),
        Action::Open(duration) => {
            if open {
                // The engine refuses a window while one is open; the new one replaces it.
                bridge.close_commissioning_window().await.map_err(|error| {
                    failed("the open commissioning window cannot be closed", &error)
                })?;
            }
            bridge
                .open_commissioning_window(Window::Basic, duration.duration())
                .await
                .map(|()| Outcome::Opened {
                    duration,
                    replaced: open,
                })
                .map_err(|error| failed("the commissioning window cannot be opened", &error))
        }
    }
}

/// A request of an adapter or the management API on its way to the task that runs the service.
pub(crate) struct Request {
    action: Action,
    route: Route,
    reply: oneshot::Sender<Result<Outcome, String>>,
}

impl Request {
    /// Applies the request to the node behind `bridge` and answers whoever asked.
    pub(crate) async fn serve(self, bridge: &Bridge, end: &WindowEnd) {
        let result = apply(bridge, self.action, &self.route, end).await;
        // The requester may have stopped meanwhile; then nobody waits for the answer.
        let _ = self.reply.send(result);
    }
}

/// The commissioning control the adapters and the management API get: it hands every request to the task that runs
/// the service and waits for its answer. It holds no handle on the supervisor or the bridge,
/// so the supervisor can keep it without keeping itself alive.
pub(crate) struct Host {
    requests: mpsc::Sender<Request>,
}

/// The host for the supervisor and the requests it passes on, for the service's main loop.
/// Once the receiver is dropped every request is refused.
pub(crate) fn channel() -> (Arc<Host>, mpsc::Receiver<Request>) {
    let (requests, receiver) = mpsc::channel(QUEUE);
    (Arc::new(Host { requests }), receiver)
}

impl Host {
    /// Asks the service for `action` and waits for what the node did with it.
    pub(crate) async fn request(&self, route: Route, action: Action) -> Result<Outcome, String> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .try_send(Request {
                action,
                route,
                reply,
            })
            .map_err(|error| {
                String::from(match error {
                    mpsc::error::TrySendError::Full(_) => {
                        "too many commissioning requests are waiting"
                    }
                    mpsc::error::TrySendError::Closed(_) => "the service is stopping",
                })
            })?;
        answer
            .await
            .unwrap_or_else(|_| Err(String::from("the service is stopping")))
    }

    async fn adapter(&self, requester: AdapterId, action: Action) -> Result<(), AdapterError> {
        self.request(Route::Adapter(requester), action)
            .await
            .map(|_| ())
            .map_err(AdapterError::Internal)
    }
}

impl CommissioningHost for Host {
    fn open<'a>(
        &'a self,
        requester: &AdapterId,
        duration: WindowDuration,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.adapter(requester.clone(), Action::Open(duration)))
    }

    fn close<'a>(&'a self, requester: &AdapterId) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.adapter(requester.clone(), Action::Close))
    }
}

/// Opens or closes the window after a signal. `SIGUSR1` opens for the duration the request
/// file names, or for the default when there is none; `SIGUSR2` closes. What happened goes to
/// the result file, with the token of the request if there was one, where `matter-rs
/// commissioning` waits for the result that carries its token.
#[cfg(unix)]
pub(crate) async fn on_signal(
    bridge: &Bridge,
    state_dir: &std::path::Path,
    signal: crate::signals::WindowSignal,
    end: &WindowEnd,
) {
    use crate::signals::WindowSignal;
    use files::{Asked, Taken};

    let (asked, plain) = match signal {
        WindowSignal::Open => (Asked::Open, Action::Open(WindowDuration::DEFAULT)),
        WindowSignal::Close => (Asked::Close, Action::Close),
    };
    let (token, action) = match files::take_request(state_dir, asked, files::unix_seconds()) {
        Taken::Plain => (None, Ok(plain)),
        Taken::Outdated => {
            info!(
                max_age_s = files::REQUEST_MAX_AGE.as_secs(),
                "an old commissioning request file was ignored: its command is gone"
            );
            (None, Ok(plain))
        }
        Taken::Request { token, action } => (token, action),
    };
    let result = match action {
        Ok(action) => apply(bridge, action, &Route::Signal, end).await,
        Err(reason) => {
            warn!(
                route = "signal",
                error = reason.as_str(),
                "the commissioning request was refused"
            );
            Err(reason)
        }
    };
    // The token of the request goes into the result: the command takes no other answer.
    if let Err(error) = files::write_result(state_dir, token.as_ref(), &result) {
        warn!(
            %error,
            "the result of the commissioning request cannot be written; `matter-rs \
             commissioning` will not see it"
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use matter_rs_adapter_api::{AdapterId, CommissioningHost, TokioTimer, WindowDuration};
    use matter_rs_bridge::{Bridge, Options};
    use matter_rs_engine::testing::FakeEngine;
    use matter_rs_engine::{
        Attestation, CommissioningState, MemoryStorage, NetworkConfig, NodeIdentity, ProductId,
        Secret, VendorId, Window,
    };

    use super::{Action, Outcome, Route, WindowEnd, apply, channel};

    pub(crate) async fn bridge(fake: &FakeEngine) -> Bridge {
        let identity = NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: "matter-rs".into(),
            product_name: "Bridge".into(),
            node_label: "Bridge".into(),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: "0.1.0".into(),
            unique_id: "bridge-1".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        };
        Bridge::start_with(
            Box::new(fake.clone()),
            identity,
            NetworkConfig::default(),
            Attestation::Test,
            Arc::new(MemoryStorage::new()),
            Options {
                timer: Some(Arc::new(TokioTimer)),
                ..Options::default()
            },
        )
        .await
        .expect("the bridge starts")
    }

    fn seconds(seconds: u64) -> WindowDuration {
        WindowDuration::from_seconds(seconds).unwrap()
    }

    async fn window(bridge: &Bridge) -> Option<Window> {
        bridge.commissioning_state().await.unwrap().window
    }

    #[tokio::test]
    async fn open_replaces_an_open_window_and_close_is_a_no_op_when_closed() {
        let fake = FakeEngine::new();
        let bridge = bridge(&fake).await;
        let route = Route::Signal;
        let end = WindowEnd::default();
        // A fresh node has its basic window open: an open replaces it.
        assert_eq!(window(&bridge).await, Some(Window::Basic));
        assert_eq!(
            apply(&bridge, Action::Open(seconds(300)), &route, &end).await,
            Ok(Outcome::Opened {
                duration: seconds(300),
                replaced: true
            })
        );
        assert_eq!(window(&bridge).await, Some(Window::Basic));

        assert_eq!(
            apply(&bridge, Action::Close, &route, &end).await,
            Ok(Outcome::Closed)
        );
        assert_eq!(window(&bridge).await, None);
        assert_eq!(
            apply(&bridge, Action::Close, &route, &end).await,
            Ok(Outcome::NotOpen)
        );

        assert_eq!(
            apply(&bridge, Action::Open(WindowDuration::DEFAULT), &route, &end).await,
            Ok(Outcome::Opened {
                duration: seconds(900),
                replaced: false
            })
        );
        assert_eq!(window(&bridge).await, Some(Window::Basic));
        bridge.stop().await.unwrap();
    }

    /// A window a controller opened (an enhanced one) is replaced by a basic one as well.
    #[tokio::test]
    async fn open_replaces_a_window_a_controller_opened() {
        let fake = FakeEngine::new();
        let bridge = bridge(&fake).await;
        fake.set_commissioning_state(CommissioningState {
            commissioned: true,
            window: Some(Window::Enhanced),
        })
        .unwrap();
        assert_eq!(
            apply(
                &bridge,
                Action::Open(seconds(180)),
                &Route::Signal,
                &WindowEnd::default()
            )
            .await,
            Ok(Outcome::Opened {
                duration: seconds(180),
                replaced: true
            })
        );
        assert_eq!(window(&bridge).await, Some(Window::Basic));
        bridge.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_stopped_node_refuses_with_a_reason() {
        let fake = FakeEngine::new();
        let bridge = bridge(&fake).await;
        bridge.stop().await.unwrap();
        let error = apply(
            &bridge,
            Action::Open(seconds(300)),
            &Route::Signal,
            &WindowEnd::default(),
        )
        .await
        .unwrap_err();
        assert!(
            error.starts_with("the commissioning state cannot be read: "),
            "{error}"
        );
    }

    /// The host passes an adapter's request to whoever serves the channel, returns the node's
    /// answer, and refuses once nobody serves any more.
    #[tokio::test]
    async fn host_hands_requests_to_the_service_loop() {
        let fake = FakeEngine::new();
        let bridge = bridge(&fake).await;
        let (host, mut requests) = channel();
        let id = AdapterId::new("mqtt", "home");

        let served = async {
            requests
                .recv()
                .await
                .expect("a request")
                .serve(&bridge, &WindowEnd::default())
                .await;
            requests
                .recv()
                .await
                .expect("a request")
                .serve(&bridge, &WindowEnd::default())
                .await;
        };
        let asked = async {
            host.close(&id).await.expect("the window is closed");
            host.open(&id, seconds(600))
                .await
                .expect("the window is opened");
        };
        tokio::join!(served, asked);
        assert_eq!(window(&bridge).await, Some(Window::Basic));

        // The node stops: its refusal is the adapter's error.
        bridge.stop().await.unwrap();
        let (refused, ()) = tokio::join!(host.close(&id), async {
            requests
                .recv()
                .await
                .expect("a request")
                .serve(&bridge, &WindowEnd::default())
                .await;
        });
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("cannot be read"), "{refused}");

        // The service leaves its loop: nothing is served any more.
        drop(requests);
        let stopping = host.open(&id, seconds(600)).await.unwrap_err().to_string();
        assert!(stopping.contains("the service is stopping"), "{stopping}");
    }

    #[tokio::test]
    async fn a_full_queue_refuses_instead_of_waiting() {
        let (host, _requests) = channel();
        let id = AdapterId::new("mqtt", "home");
        // Nobody serves: the first requests wait in the queue, the next one is refused.
        let mut waiting = Vec::new();
        for _ in 0..super::QUEUE {
            let host = Arc::clone(&host);
            let id = id.clone();
            waiting.push(tokio::spawn(async move { host.close(&id).await }));
        }
        // Each task has queued its request once the queue is full.
        while host.requests.capacity() > 0 {
            tokio::task::yield_now().await;
        }
        let refused = host.close(&id).await.unwrap_err().to_string();
        assert!(
            refused.contains("too many commissioning requests"),
            "{refused}"
        );
        for task in waiting {
            task.abort();
        }
    }

    #[test]
    fn open_takes_a_duration_within_the_bounds() {
        for duration in [180, 300, 900] {
            assert_eq!(Action::open(duration), Ok(Action::Open(seconds(duration))));
        }
        for duration in [0, 1, 179, 901, 3600, u64::MAX] {
            assert_eq!(
                Action::open(duration).unwrap_err(),
                format!("a commissioning window stays open for 180 to 900 seconds, not {duration}")
            );
        }
    }

    #[test]
    fn outcomes_read_as_sentences() {
        assert_eq!(
            Outcome::Opened {
                duration: seconds(900),
                replaced: false
            }
            .to_string(),
            "commissioning window open for 900 seconds"
        );
        assert!(
            Outcome::Opened {
                duration: seconds(300),
                replaced: true
            }
            .to_string()
            .ends_with("the window that was open was replaced")
        );
        assert_eq!(Outcome::Closed.to_string(), "commissioning window closed");
        assert_eq!(
            Outcome::NotOpen.to_string(),
            "no commissioning window was open"
        );
    }

    /// What the management API is told about the window.
    #[cfg(feature = "mgmt-api")]
    mod look {
        use matter_rs_engine::{Capabilities, FabricIndex, FabricInfo};

        use super::*;
        use crate::commissioning::{Look, max_fabrics};

        fn commissioned(window: Option<Window>) -> CommissioningState {
            CommissioningState {
                commissioned: true,
                window,
            }
        }

        #[tokio::test]
        async fn the_time_left_is_that_of_a_window_of_the_service() {
            let fake = FakeEngine::new();
            let bridge = bridge(&fake).await;
            let end = WindowEnd::default();
            // The window a node without fabrics opens by itself: nobody said until when.
            assert_eq!(
                end.look(&bridge).await,
                Some(Look {
                    commissioned: false,
                    fabrics: 0,
                    window: Some(Window::Basic),
                    seconds_left: None,
                })
            );

            for route in [
                Route::Signal,
                Route::Adapter(AdapterId::new("mqtt", "home")),
                Route::Api,
            ] {
                apply(&bridge, Action::Open(seconds(300)), &route, &end)
                    .await
                    .unwrap();
                let look = end.look(&bridge).await.unwrap();
                assert_eq!(look.window, Some(Window::Basic));
                let left = look.seconds_left.expect("the end is known");
                assert!((200..=300).contains(&left), "{left}");
            }
            // The news of the replaced window arrive after the new one is open.
            end.settle(&bridge).await;
            assert!(end.look(&bridge).await.unwrap().seconds_left.is_some());

            apply(&bridge, Action::Close, &Route::Api, &end)
                .await
                .unwrap();
            let look = end.look(&bridge).await.unwrap();
            assert_eq!((look.window, look.seconds_left), (None, None));
            bridge.stop().await.unwrap();
            assert_eq!(end.look(&bridge).await, None, "a stopped node");
        }

        /// A commissioning closes the window of the service, then a controller opens one: its
        /// end is not that of the first.
        #[tokio::test]
        async fn the_window_of_a_controller_has_no_known_end() {
            let fake = FakeEngine::new();
            let bridge = bridge(&fake).await;
            let end = WindowEnd::default();
            apply(&bridge, Action::Open(seconds(900)), &Route::Api, &end)
                .await
                .unwrap();
            fake.set_commissioning_state(commissioned(None)).unwrap();
            let look = end.look(&bridge).await.unwrap();
            assert_eq!((look.window, look.seconds_left), (None, None));
            end.settle(&bridge).await;
            for window in [Window::Basic, Window::Enhanced] {
                fake.set_commissioning_state(commissioned(Some(window)))
                    .unwrap();
                let look = end.look(&bridge).await.unwrap();
                assert_eq!((look.window, look.seconds_left), (Some(window), None));
            }
            bridge.stop().await.unwrap();
        }

        #[tokio::test]
        async fn the_places_are_those_of_the_engine() {
            let limited = |max_fabrics| Capabilities {
                max_fabrics,
                ..Capabilities::unbounded()
            };
            let fake = FakeEngine::with_capabilities(limited(None));
            let unlimited = bridge(&fake).await;
            assert_eq!(max_fabrics(&unlimited), None);
            unlimited.stop().await.unwrap();

            let fake = FakeEngine::with_capabilities(limited(Some(7)));
            let bridge = bridge(&fake).await;
            assert_eq!(max_fabrics(&bridge), Some(7));
            fake.add_fabric(FabricInfo {
                index: FabricIndex::new(1),
                vendor_id: VendorId::new(0xFFF1),
                fabric_id: 1,
                node_id: 1,
                label: String::from("Home"),
            })
            .unwrap();
            assert_eq!(WindowEnd::default().look(&bridge).await.unwrap().fabrics, 1);
            bridge.stop().await.unwrap();
        }
    }
}
