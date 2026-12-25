//! The attestation trust roots of the running controller.
//!
//! The roots come from the configured directory, from the cache in the state directory and
//! from the Distributed Compliance Ledger (`matter-rs-paa`). The controller starts with what
//! is on disk, so a start never waits for the network; a task then fetches the ledgers' roots
//! now and once per period and hands every new set to the running controller. A ledger that
//! cannot be reached leaves the cached roots in use and is reported in the controller's
//! state; it stops neither the controller nor the bridge.
//!
//! Nothing here is a secret: root certificates and the ledgers' names are public.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use matter_rs_config::AttestationConfig;
use matter_rs_engine::{AttestationTrust, BoxFuture, Error};
use matter_rs_paa::{RETRY_AFTER, Settings, TrustStore};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::warn;

use super::unix_seconds;

/// The directory in the state directory the ledgers' roots are cached in. The dot keeps it
/// apart from the keys of the storage, which have none.
pub(crate) const CACHE_DIR: &str = "paa-roots.cache";

/// What the state of the controller says about its trust roots.
#[derive(Debug, Clone, Default)]
pub(crate) struct Status(Arc<Mutex<Inner>>);

#[derive(Debug, Default)]
struct Inner {
    /// How many roots the controller trusts.
    roots: usize,
    /// The ledgers that are fetched from.
    ledgers: Vec<String>,
    /// When the ledgers were last fetched in full.
    refreshed: Option<SystemTime>,
    /// The last failure to fetch, until a fetch succeeds.
    error: Option<(SystemTime, String)>,
}

impl Status {
    fn with<T>(&self, change: impl FnOnce(&mut Inner) -> T) -> T {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The trust as answers carry it.
    pub(crate) fn to_json(&self) -> Value {
        self.with(|inner| {
            json!({
                "roots": inner.roots,
                "ledgers": inner.ledgers,
                "last_refresh": inner.refreshed.map(unix_seconds),
                "last_error": inner.error.as_ref().map(|(time, message)| json!({
                    "time": unix_seconds(*time),
                    "message": message,
                })),
            })
        })
    }
}

/// Hands a new set of roots to the running controller.
pub(crate) type Apply =
    Arc<dyn Fn(AttestationTrust) -> BoxFuture<'static, Result<(), Error>> + Send + Sync>;

/// The trust roots of the service: the store and what is known about it.
pub(crate) struct Trust {
    store: Arc<TrustStore>,
    status: Status,
    refresh: Duration,
    ledgers: bool,
}

impl Trust {
    /// The trust as configured. `inspector` is the engine's check of a root certificate.
    pub(crate) fn new(
        config: &AttestationConfig,
        state_dir: &Path,
        inspector: matter_rs_paa::Inspector,
    ) -> Self {
        let ledgers = Settings::ledgers(config.dcl.enabled, config.dcl.testnet);
        let status = Status::default();
        status.with(|inner| {
            inner.ledgers = ledgers
                .iter()
                .map(|ledger| String::from(ledger.name()))
                .collect();
        });
        Self {
            ledgers: !ledgers.is_empty(),
            store: Arc::new(TrustStore::new(
                Settings {
                    trust_dir: config.trust_dir.clone(),
                    cache_dir: state_dir.join(CACHE_DIR),
                    ledgers,
                },
                inspector,
            )),
            status,
            refresh: config.dcl.refresh,
        }
    }

    /// What the state shows.
    pub(crate) fn status(&self) -> Status {
        self.status.clone()
    }

    /// The trust on disk: the configured directory and the cache. Reads files, no network.
    pub(crate) async fn load(&self) -> AttestationTrust {
        let trust = load(&self.store).await;
        self.status
            .with(|inner| inner.roots = trust.additional_roots.len());
        trust
    }

    /// Keeps the roots of the ledgers current for as long as the returned task runs; `None`
    /// when no ledger is switched on.
    pub(crate) fn follow(self, apply: Apply) -> Option<JoinHandle<()>> {
        if !self.ledgers {
            return None;
        }
        Some(tokio::spawn(async move {
            loop {
                let wait = match self.store.refresh().await {
                    Ok(()) => {
                        self.status.with(|inner| {
                            inner.refreshed = Some(SystemTime::now());
                            inner.error = None;
                        });
                        self.refresh
                    }
                    Err(error) => {
                        // The store logged it; the state keeps it until a fetch succeeds.
                        self.status.with(|inner| {
                            inner.error = Some((SystemTime::now(), error.to_string()));
                        });
                        self.refresh.min(RETRY_AFTER)
                    }
                };
                // A ledger that succeeded has a new cache even when another one failed.
                let trust = load(&self.store).await;
                let roots = trust.additional_roots.len();
                match apply(trust).await {
                    Ok(()) => self.status.with(|inner| inner.roots = roots),
                    // The controller is not running (any more): nothing to hand the roots to.
                    Err(Error::NotRunning) => {}
                    Err(error) => {
                        warn!(%error, "the controller did not take the new attestation roots");
                    }
                }
                tokio::time::sleep(wait).await;
            }
        }))
    }
}

/// Reads the roots on a blocking thread: a cache holds some hundred files.
async fn load(store: &Arc<TrustStore>) -> AttestationTrust {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || store.load())
        .await
        .unwrap_or_default()
}
