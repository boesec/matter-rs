//! The one HTTP client of the crate, and the limits every request has.
//!
//! | Limit | Value |
//! |---|---|
//! | Transport | HTTPS, verified against the system's root certificates. Plain HTTP only where the address itself was configured that way: a stand-in for the ledger on the loopback interface, for tests |
//! | Redirects | at most [`MAX_REDIRECTS`], and never from HTTPS to plain HTTP |
//! | Time | [`REQUEST_TIMEOUT`] for a request to the ledger; for a file [`DOWNLOAD_TIMEOUT`] in all and [`IDLE_TIMEOUT`] without a byte |
//! | Size | the caller's limit, checked against the announced length and against what arrives |
//!
//! Requests carry no identification of the installation.

use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;

/// The longest one request to a ledger may take.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest the download of one file may take.
pub(crate) const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The longest a download may go without a byte.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The most redirects a request follows.
pub(crate) const MAX_REDIRECTS: usize = 5;

/// The client, built when it is first used.
#[derive(Default)]
pub(crate) struct Http {
    client: tokio::sync::OnceCell<reqwest::Client>,
}

/// What a request for something that may not exist returned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Got {
    /// The body.
    Body(Vec<u8>),
    /// The server has no such thing (404).
    NotFound,
}

impl Http {
    /// The client.
    pub(crate) async fn client(&self) -> Result<&reqwest::Client, String> {
        self.client
            .get_or_try_init(|| async { build_client() })
            .await
    }

    /// One GET; the body, of at most `max` bytes.
    pub(crate) async fn get(&self, url: &str, max: usize) -> Result<Vec<u8>, String> {
        match self.get_optional(url, max).await? {
            Got::Body(body) => Ok(body),
            Got::NotFound => Err(format!("{url} answered {}", StatusCode::NOT_FOUND)),
        }
    }

    /// One GET for something that may not exist; the body, of at most `max` bytes.
    pub(crate) async fn get_optional(&self, url: &str, max: usize) -> Result<Got, String> {
        let client = self.client().await?;
        let mut response = client
            .get(url)
            .send()
            .await
            .map_err(|error| describe(&error))?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(Got::NotFound);
        }
        if !status.is_success() {
            return Err(format!("{url} answered {status}"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| describe(&error))? {
            if body.len() + chunk.len() > max {
                return Err(format!("{url} answered more than {max} bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Got::Body(body))
    }

    /// One GET of a file of at most `max` bytes, handed to `sink` piece by piece; the number
    /// of bytes. Nothing of the file is kept in memory beyond one piece.
    pub(crate) async fn download(
        &self,
        url: reqwest::Url,
        max: u64,
        sink: &mut (dyn FnMut(&[u8]) -> std::io::Result<()> + Send),
    ) -> Result<u64, String> {
        let client = self.client().await?;
        let mut response = client
            .get(url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| describe(&error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("the server answered {status}"));
        }
        if let Some(length) = response.content_length()
            && length > max
        {
            return Err(format!(
                "the file is {length} bytes, more than the limit of {max} bytes"
            ));
        }
        let mut received = 0_u64;
        loop {
            let chunk = tokio::time::timeout(IDLE_TIMEOUT, response.chunk())
                .await
                .map_err(|_| {
                    format!(
                        "no data for {} seconds after {received} bytes",
                        IDLE_TIMEOUT.as_secs()
                    )
                })?
                .map_err(|error| describe(&error))?;
            let Some(chunk) = chunk else {
                return Ok(received);
            };
            received += chunk.len() as u64;
            if received > max {
                return Err(format!("the file is larger than the limit of {max} bytes"));
            }
            sink(&chunk).map_err(|error| format!("the file cannot be written: {error}"))?;
        }
    }
}

/// Whether `host` is the machine itself: `localhost` or a loopback address.
pub(crate) fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The HTTP client: rustls with the ring provider and the system's root certificates, the same
/// setup as the MQTT adapter's TLS.
fn build_client() -> Result<reqwest::Client, String> {
    let mut store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    let (added, _ignored) = store.add_parsable_certificates(native.certs);
    if added == 0 {
        log::warn!(
            "ledger: the system has no usable TLS root certificates; the ledgers cannot be verified"
        );
    }
    let provider = Arc::new(ring_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(store)
        .with_no_client_auth();
    // A request that began over HTTPS stays there; one that began on a configured plain
    // stand-in may stay plain.
    let redirects = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let began_plain = attempt
            .previous()
            .first()
            .is_some_and(|first| first.scheme() == "http");
        match attempt.url().scheme() {
            "https" => attempt.follow(),
            "http" if began_plain && attempt.url().host_str().is_some_and(is_loopback) => {
                attempt.follow()
            }
            _ => attempt.error("a redirect that leaves HTTPS is not followed"),
        }
    });
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(redirects)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())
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

#[cfg(test)]
mod tests {
    use super::is_loopback;

    #[test]
    fn only_the_machine_itself_is_loopback() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.9.9.9",
            "::1",
            "[::1]",
        ] {
            assert!(is_loopback(host), "{host}");
        }
        for host in [
            "example.org",
            "localhost.example.org",
            "192.168.1.1",
            "0.0.0.0",
            "::",
            "fe80::1",
            "",
        ] {
            assert!(!is_loopback(host), "{host}");
        }
    }
}
