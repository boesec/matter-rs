//! The attestation trust roots of the controller.
//!
//! A Matter device proves its origin with a certificate chain that ends in a Product Attestation
//! Authority (PAA). Which PAAs a controller trusts is its own decision. This crate collects them
//! from three places and hands them on as the [`AttestationTrust`] the engine is started with:
//!
//! | Source | When | Note |
//! |---|---|---|
//! | A configured directory | every [`TrustStore::load`] | `*.der` (one certificate) and `*.pem` (one or more); the place for test roots and roots the ledger does not have |
//! | The Distributed Compliance Ledger of the CSA | [`TrustStore::refresh`]; at start and then once per period in [`TrustStore::run`] | the approved root certificates of `MainNet`, and of `TestNet` only when that ledger is switched on |
//! | The cache | every [`TrustStore::load`] | what the last successful refresh of each enabled ledger returned, so that a start without a network still has its roots |
//!
//! Nothing is embedded in the build: without a directory, a cache and a reachable ledger the
//! trust is empty and every device has an unknown root.
//!
//! # What is taken
//!
//! The ledger is public and written to by many parties, so nothing in it is trusted on its
//! word. Only *approved* root certificates are asked for, each is fetched in full, and each is
//! handed to the *inspector* the store was built with. The inspector says whether the bytes are
//! a self-signed attestation authority and returns its subject key identifier; this crate knows
//! nothing about X.509 beyond PEM armour and nothing about the Matter engine, so the product
//! passes the engine's check in. Whatever the inspector refuses is skipped with a warning, in
//! the directory, the cache and the ledger alike. A certificate found twice (same key
//! identifier) is taken once; the directory wins over the cache.
//!
//! The ledger's own root, which signs Certification Declarations and not devices, is left out.
//!
//! # The cache
//!
//! One directory per ledger below the cache directory (`mainnet/`, `testnet/`), one
//! `<key identifier>.der` per root. A refresh replaces a ledger's directory only when the list
//! and every certificate on it were fetched and at least one root was taken; otherwise the old
//! directory stays as it is. The cache of a ledger that is not switched on is not read.
//!
//! # The ledger's interface
//!
//! The REST interface of a ledger observer node, as the Matter SDK's own mirror script uses it
//! (<https://github.com/project-chip/connectedhomeip/blob/master/credentials/fetch_paa_certs_from_dcl.py>;
//! the interface is described in
//! <https://github.com/zigbee-alliance/distributed-compliance-ledger/blob/master/docs/transactions.md>):
//!
//! * `GET /dcl/pki/root-certificates` lists the approved roots by subject and subject key
//!   identifier;
//! * `GET /dcl/pki/certificates/{subject}/{subjectKeyId}` returns the certificates of one entry
//!   in PEM.
//!
//! Every field of both answers is optional to the reader; an entry that lacks what is needed is
//! skipped, unknown fields are ignored.
//!
//! # Secrets
//!
//! There are none here: root certificates, their identifiers and the ledgers' addresses are
//! public. Requests carry no identification of the installation.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod dcl;
mod files;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::controller::AttestationTrust;

pub use dcl::{fuzz_certificates, fuzz_root_list};
pub use files::fuzz_pem;

/// The length of a subject key identifier of an attestation authority.
pub const KEY_ID_LEN: usize = 20;

/// The subject key identifier of an attestation authority.
pub type KeyId = [u8; KEY_ID_LEN];

/// Decides whether DER bytes are a self-signed attestation authority and names its key
/// identifier, or says in words why they are not one.
pub type Inspector = Arc<dyn Fn(&[u8]) -> Result<KeyId, String> + Send + Sync>;

/// The observer node of the production ledger.
pub const MAINNET_URL: &str = "https://on.dcl.csa-iot.org";
/// The observer node of the test ledger.
pub const TESTNET_URL: &str = "https://on.test-net.dcl.csa-iot.org";

/// After a failed refresh the next one is tried this soon (or after the period, if shorter).
pub const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// The longest one request to a ledger may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A ledger to fetch approved roots from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ledger {
    name: String,
    url: String,
}

impl Ledger {
    /// The production ledger.
    #[must_use]
    pub fn mainnet() -> Self {
        Self::at("mainnet", MAINNET_URL)
    }

    /// The test ledger. Roots are approved there for development: switch it on for
    /// development devices only.
    #[must_use]
    pub fn testnet() -> Self {
        Self::at("testnet", TESTNET_URL)
    }

    /// A ledger observer at another address. `name` becomes the name of its cache directory;
    /// characters other than ASCII letters, digits, `-` and `_` are replaced by `_`.
    #[must_use]
    pub fn at(name: &str, url: &str) -> Self {
        let name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Self {
            name: if name.is_empty() {
                String::from("_")
            } else {
                name
            },
            url: url.trim_end_matches('/').to_owned(),
        }
    }

    /// The name of the ledger and of its cache directory.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Where the roots come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The configured directory of further roots, if any.
    pub trust_dir: Option<PathBuf>,
    /// The directory the ledgers' roots are cached in. Created when first written.
    pub cache_dir: PathBuf,
    /// The ledgers to fetch from. Empty: no network access at all.
    pub ledgers: Vec<Ledger>,
}

impl Settings {
    /// The ledgers of the two switches of the configuration: none when the ledger is off,
    /// `MainNet` when it is on, and `TestNet` in addition only when asked for.
    #[must_use]
    pub fn ledgers(enabled: bool, testnet: bool) -> Vec<Ledger> {
        match (enabled, testnet) {
            (false, _) => Vec::new(),
            (true, false) => vec![Ledger::mainnet()],
            (true, true) => vec![Ledger::mainnet(), Ledger::testnet()],
        }
    }
}

/// Why a refresh did not replace the cache of a ledger.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A request to the ledger failed or its answer could not be read.
    #[error("ledger {ledger}: {reason}")]
    Fetch {
        /// The name of the ledger.
        ledger: String,
        /// What went wrong.
        reason: String,
    },
    /// The ledger answered, but named no certificate that is an attestation authority.
    #[error("ledger {ledger}: no usable root certificate among {listed} listed")]
    Empty {
        /// The name of the ledger.
        ledger: String,
        /// How many entries its list had.
        listed: usize,
    },
    /// The cache could not be written.
    #[error("cache of ledger {ledger}: {source}")]
    Cache {
        /// The name of the ledger.
        ledger: String,
        /// The file system's error.
        source: std::io::Error,
    },
    /// The HTTP client could not be set up.
    #[error("HTTP client: {0}")]
    Client(String),
}

/// The roots of the configured directory, of the cache and of the ledgers.
pub struct TrustStore {
    settings: Settings,
    inspector: Inspector,
    client: tokio::sync::OnceCell<reqwest::Client>,
}

impl TrustStore {
    /// A store over `settings`; `inspector` decides what a root is.
    #[must_use]
    pub fn new(settings: Settings, inspector: Inspector) -> Self {
        Self {
            settings,
            inspector,
            client: tokio::sync::OnceCell::new(),
        }
    }

    /// The trust as it is on disk: the configured directory, then the cache of every ledger
    /// that is switched on. Reads files and never fails: what cannot be read or is no root is
    /// skipped with a warning.
    #[must_use]
    pub fn load(&self) -> AttestationTrust {
        let mut roots = Roots::new(&self.inspector);
        if let Some(dir) = &self.settings.trust_dir {
            for (origin, der) in files::read_dir(dir) {
                roots.offer(&origin, der);
            }
            log::info!(
                "attestation roots: {} from the directory {}",
                roots.len(),
                dir.display()
            );
        }
        for ledger in &self.settings.ledgers {
            let dir = self.cache_of(ledger);
            if !dir.is_dir() {
                continue;
            }
            let before = roots.len();
            for (origin, der) in files::read_dir(&dir) {
                roots.offer(&origin, der);
            }
            log::info!(
                "attestation roots: {} more from the cache of ledger {}",
                roots.len() - before,
                ledger.name
            );
        }
        roots.into_trust()
    }

    /// Fetches the approved roots of every ledger and replaces its cache. Each ledger stands
    /// for itself: one that fails keeps its old cache and does not stop the next. The first
    /// failure is returned after all were tried.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub async fn refresh(&self) -> Result<(), Error> {
        let mut first = None;
        for ledger in &self.settings.ledgers {
            match self.refresh_ledger(ledger).await {
                Ok(count) => {
                    log::info!(
                        "attestation roots: {count} approved root(s) from ledger {}",
                        ledger.name
                    );
                }
                Err(error) => {
                    log::warn!("attestation roots: {error}; the cached roots stay in use");
                    first.get_or_insert(error);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Publishes the trust on disk at once, then refreshes from the ledgers now and once per
    /// `period`, publishing again after every refresh. After a failed refresh the next one
    /// comes after [`RETRY_AFTER`] if that is sooner. Returns after the first publication when
    /// no ledger is switched on, and otherwise never.
    pub async fn run(&self, period: Duration, mut publish: impl FnMut(AttestationTrust)) {
        publish(self.load());
        if self.settings.ledgers.is_empty() {
            return;
        }
        loop {
            let wait = match self.refresh().await {
                Ok(()) => period,
                Err(_) => period.min(RETRY_AFTER),
            };
            // A ledger that succeeded has a new cache even when another one failed.
            publish(self.load());
            tokio::time::sleep(wait).await;
        }
    }

    fn cache_of(&self, ledger: &Ledger) -> PathBuf {
        self.settings.cache_dir.join(&ledger.name)
    }

    async fn refresh_ledger(&self, ledger: &Ledger) -> Result<usize, Error> {
        let fetch = |reason: String| Error::Fetch {
            ledger: ledger.name.clone(),
            reason,
        };
        let client = self
            .client
            .get_or_try_init(|| async { build_client() })
            .await?;
        let body = get(client, &format!("{}/dcl/pki/root-certificates", ledger.url))
            .await
            .map_err(fetch)?;
        let list = dcl::parse_root_list(&body).map_err(fetch)?;
        if list.skipped > 0 {
            log::warn!(
                "attestation roots: ledger {} listed {} entries without subject or key identifier; skipped",
                ledger.name,
                list.skipped
            );
        }

        let mut roots = Roots::new(&self.inspector);
        for id in &list.ids {
            if id.is_declaration_authority() {
                continue;
            }
            let url = format!(
                "{}/dcl/pki/certificates/{}/{}",
                ledger.url,
                dcl::path_segment(&id.subject),
                dcl::path_segment(&id.subject_key_id)
            );
            let body = get(client, &url).await.map_err(fetch)?;
            let certificates = dcl::parse_certificates(&body).map_err(fetch)?;
            let origin = format!("ledger {} entry {}", ledger.name, id.subject_key_id);
            if certificates.is_empty() {
                log::warn!("attestation roots: {origin} is skipped: no readable certificate");
            }
            for der in certificates {
                roots.offer(&origin, der);
            }
        }
        if roots.len() == 0 {
            return Err(Error::Empty {
                ledger: ledger.name.clone(),
                listed: list.ids.len(),
            });
        }

        let count = roots.len();
        files::replace_dir(&self.cache_of(ledger), &roots.by_id).map_err(|source| {
            Error::Cache {
                ledger: ledger.name.clone(),
                source,
            }
        })?;
        Ok(count)
    }
}

/// The roots taken so far, by key identifier and in the order they were taken.
struct Roots<'a> {
    inspector: &'a Inspector,
    by_id: BTreeMap<KeyId, Vec<u8>>,
    order: Vec<KeyId>,
}

impl<'a> Roots<'a> {
    fn new(inspector: &'a Inspector) -> Self {
        Self {
            inspector,
            by_id: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.order.len()
    }

    /// Takes `der` if the inspector says it is a root and it is not there yet.
    fn offer(&mut self, origin: &str, der: Vec<u8>) {
        match (self.inspector)(&der) {
            Ok(id) => {
                if let std::collections::btree_map::Entry::Vacant(slot) = self.by_id.entry(id) {
                    slot.insert(der);
                    self.order.push(id);
                }
            }
            Err(reason) => {
                log::warn!("attestation roots: {origin} is skipped: {reason}");
            }
        }
    }

    fn into_trust(mut self) -> AttestationTrust {
        let additional_roots = self
            .order
            .iter()
            .filter_map(|id| self.by_id.remove(id))
            .collect();
        AttestationTrust {
            // Nothing is embedded in any build: every root is handed over explicitly.
            built_in_roots: false,
            additional_roots,
        }
    }
}

/// The HTTP client: rustls with the ring provider and the system's root certificates, the same
/// setup as the MQTT adapter's TLS.
fn build_client() -> Result<reqwest::Client, Error> {
    let mut store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    let (added, _ignored) = store.add_parsable_certificates(native.certs);
    if added == 0 {
        log::warn!(
            "attestation roots: the system has no usable TLS root certificates; the ledgers cannot be verified"
        );
    }
    let provider = Arc::new(ring_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Client(error.to_string()))?
        .with_root_certificates(store)
        .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| Error::Client(error.to_string()))
}

/// The `ring` crypto provider of rustls, as the MQTT adapter uses it.
///
/// rustls marks this constructor deprecated because *ring* offers no post-quantum key exchange;
/// the provider itself is maintained as before. The alternative, `aws-lc-rs`, needs a C
/// toolchain for every cross target and makes the binary considerably larger; what is fetched
/// here is public, so post-quantum key exchange is not a goal.
#[expect(
    deprecated,
    reason = "the ring provider is chosen deliberately; it lacks post-quantum key exchange only"
)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// One GET; the body, bounded by [`dcl::MAX_BODY`].
async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| describe(&error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("{url} answered {status}"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| describe(&error))? {
        if body.len() + chunk.len() > dcl::MAX_BODY {
            return Err(format!("{url} answered more than {} bytes", dcl::MAX_BODY));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A request error with its causes; reqwest's own text stops at "error sending request".
fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
