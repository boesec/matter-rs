//! Who may call what: the bearer token and the rules for a server without one.

use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;
use axum::http::header::{AUTHORIZATION, HOST};
use matter_rs_engine::Secret;
use subtle::ConstantTimeEq;

/// What a route demands of its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// Reading: needs the token when one is configured; open to local clients otherwise.
    Read,
    /// Revealing or changing secrets: always needs the token. A server without a token
    /// refuses these routes.
    Token,
    /// The path itself ends in a secret that is given out for a limited time. The token is
    /// not used, and without the secret the path answers as one that does not exist.
    #[cfg(feature = "ble-proxy")]
    Secret,
}

/// Why a request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// No token, or not the right one.
    Unauthorized,
    /// The route needs a token and the server has none.
    TokenNotConfigured,
    /// The server has no token and the request does not address it as a local server.
    HostNotLocal,
    /// The server has no token and the request does not come from the machine itself.
    PeerNotLocal,
}

/// Compares presented tokens with the configured one in constant time.
///
/// Comparing the tokens byte by byte would take longer the longer they agree in length, so
/// the comparison first runs on a keyed hash of both (the key is random per process, the time
/// depends on the presented token alone) and looks at the tokens themselves only when the
/// hashes agree.
pub(crate) struct TokenVerifier {
    key: RandomState,
    digest: u64,
    token: Secret<String>,
}

impl TokenVerifier {
    pub(crate) fn new(token: Secret<String>) -> Self {
        let key = RandomState::new();
        let digest = key.hash_one(token.expose().as_bytes());
        Self { key, digest, token }
    }

    pub(crate) fn verify(&self, presented: &[u8]) -> bool {
        let digest = self.key.hash_one(presented);
        let same_digest = digest.to_ne_bytes().ct_eq(&self.digest.to_ne_bytes());
        if !bool::from(same_digest) {
            return false;
        }
        presented.ct_eq(self.token.expose().as_bytes()).into()
    }
}

/// The token of an `Authorization: Bearer <token>` header, if the request carries one.
fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(AUTHORIZATION)?.as_bytes();
    let (scheme, rest) = value.split_at_checked(6)?;
    if !scheme.eq_ignore_ascii_case(b"bearer") {
        return None;
    }
    let token = rest.strip_prefix(b" ")?.trim_ascii();
    (!token.is_empty()).then_some(token)
}

/// Whether a `Host` header names this machine: `localhost` or a loopback address, with or
/// without a port.
fn is_local_host(host: &[u8]) -> bool {
    let Ok(host) = core::str::from_utf8(host) else {
        return false;
    };
    let name = if let Some(rest) = host.strip_prefix('[') {
        // An IPv6 address in brackets, optionally followed by a port.
        let Some((address, port)) = rest.split_once(']') else {
            return false;
        };
        if !(port.is_empty() || port.starts_with(':')) {
            return false;
        }
        address
    } else {
        host.rsplit_once(':').map_or(host, |(name, _port)| name)
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Decides whether a request may reach a route with the given demand.
///
/// With a token: the request must present it. Without one: routes that need a token are
/// refused, and reading is open to requests that come from this machine and address the
/// server as `localhost` or by a loopback address; a request whose peer address is unknown is
/// refused (fail closed). The `Host` check is what stops a web page
/// from reading the API through a host name it points at the loopback address (DNS
/// rebinding).
pub(crate) fn check(
    verifier: Option<&TokenVerifier>,
    access: Access,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<(), Refusal> {
    match verifier {
        Some(verifier) => match bearer(headers) {
            Some(presented) if verifier.verify(presented) => Ok(()),
            _ => Err(Refusal::Unauthorized),
        },
        None => {
            if access == Access::Token {
                return Err(Refusal::TokenNotConfigured);
            }
            check_local(headers, peer)
        }
    }
}

/// Whether a request comes from this machine and addresses the server as a local one: the
/// rule for a server without a token.
fn check_local(headers: &HeaderMap, peer: Option<SocketAddr>) -> Result<(), Refusal> {
    // An unknown peer is not known to be local: fail closed.
    if !peer.is_some_and(|peer| peer.ip().is_loopback()) {
        return Err(Refusal::PeerNotLocal);
    }
    if headers
        .get(HOST)
        .is_some_and(|host| !is_local_host(host.as_bytes()))
    {
        return Err(Refusal::HostNotLocal);
    }
    Ok(())
}

/// Decides whether a request may fetch a file of the static site served next to the API.
///
/// The files are the same for everyone and hold no secret, and a browser cannot present a
/// token when it loads a page. So with a token the site is open to whoever reaches the
/// server: everything the page then asks the API for needs the token. Without a token the
/// rule for reading applies: the same machine, addressed as a local server.
#[cfg(feature = "site")]
pub(crate) fn check_site(
    has_token: bool,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<(), Refusal> {
    if has_token {
        Ok(())
    } else {
        check_local(headers, peer)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::header::{AUTHORIZATION, HOST};
    use axum::http::{HeaderMap, HeaderValue};
    use matter_rs_engine::Secret;

    use super::{Access, Refusal, TokenVerifier, bearer, check, is_local_host};

    const TOKEN: &str = "t0ken-0123456789-abcdef";

    fn verifier() -> TokenVerifier {
        TokenVerifier::new(Secret::new(String::from(TOKEN)))
    }

    fn headers(pairs: &[(axum::http::HeaderName, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn only_the_exact_token_verifies() {
        let verifier = verifier();
        assert!(verifier.verify(TOKEN.as_bytes()));
        for wrong in [
            "",
            "t0ken-0123456789-abcde",
            "t0ken-0123456789-abcdef0",
            "t0ken-0123456789-abcdeg",
            "T0KEN-0123456789-ABCDEF",
        ] {
            assert!(!verifier.verify(wrong.as_bytes()), "{wrong:?}");
        }
    }

    #[test]
    fn bearer_token_is_read_from_the_header() {
        let token = |value: &str| {
            let headers = headers(&[(AUTHORIZATION, value)]);
            bearer(&headers).map(<[u8]>::to_vec)
        };
        assert_eq!(token("Bearer abc"), Some(b"abc".to_vec()));
        assert_eq!(token("bearer abc"), Some(b"abc".to_vec()));
        assert_eq!(token("BEARER   abc  "), Some(b"abc".to_vec()));
        for none in ["", "Bearer", "Bearer ", "Bearerabc", "Basic abc", "abc"] {
            assert_eq!(token(none), None, "{none:?}");
        }
        assert_eq!(bearer(&HeaderMap::new()), None);
    }

    #[test]
    fn local_hosts_are_localhost_and_loopback_addresses() {
        for local in [
            "localhost",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.1:8080",
            "127.9.9.9:1",
            "[::1]",
            "[::1]:8080",
        ] {
            assert!(is_local_host(local.as_bytes()), "{local}");
        }
        for remote in [
            "",
            "example.org",
            "example.org:8080",
            "localhost.example.org",
            "192.168.1.20:8080",
            "[2001:db8::1]:8080",
            "[::1",
            "[::1]x",
            "::1",
        ] {
            assert!(!is_local_host(remote.as_bytes()), "{remote}");
        }
        assert!(!is_local_host(&[0xFF, 0xFE]));
    }

    #[test]
    fn with_a_token_every_access_needs_it() {
        let verifier = verifier();
        let good = headers(&[(AUTHORIZATION, &format!("Bearer {TOKEN}"))]);
        let bad = headers(&[(AUTHORIZATION, "Bearer nope")]);
        let remote = Some("192.168.1.20:5000".parse().unwrap());
        for access in [Access::Read, Access::Token] {
            assert_eq!(check(Some(&verifier), access, &good, remote), Ok(()));
            assert_eq!(
                check(Some(&verifier), access, &bad, remote),
                Err(Refusal::Unauthorized)
            );
            assert_eq!(
                check(Some(&verifier), access, &HeaderMap::new(), None),
                Err(Refusal::Unauthorized)
            );
        }
    }

    #[cfg(feature = "site")]
    #[test]
    fn the_site_is_open_with_a_token_and_local_without() {
        use super::check_site;

        let local = Some("127.0.0.1:5000".parse().unwrap());
        let remote = Some("192.168.1.20:5000".parse().unwrap());
        let none = HeaderMap::new();
        // With a token: the page loads from anywhere, without presenting anything.
        assert_eq!(check_site(true, &none, remote), Ok(()));
        assert_eq!(check_site(true, &none, None), Ok(()));
        // Without: as for reading.
        assert_eq!(check_site(false, &none, local), Ok(()));
        assert_eq!(check_site(false, &none, remote), Err(Refusal::PeerNotLocal));
        assert_eq!(check_site(false, &none, None), Err(Refusal::PeerNotLocal));
        assert_eq!(
            check_site(false, &headers(&[(HOST, "evil.example")]), local),
            Err(Refusal::HostNotLocal)
        );
    }

    #[test]
    fn without_a_token_only_local_reads_pass() {
        let local = Some("127.0.0.1:5000".parse().unwrap());
        let remote = Some("192.168.1.20:5000".parse().unwrap());
        let none = HeaderMap::new();
        assert_eq!(check(None, Access::Read, &none, local), Ok(()));
        assert_eq!(
            check(None, Access::Read, &none, None),
            Err(Refusal::PeerNotLocal)
        );
        assert_eq!(
            check(
                None,
                Access::Read,
                &headers(&[(HOST, "localhost:8080")]),
                local
            ),
            Ok(())
        );
        assert_eq!(
            check(None, Access::Read, &none, remote),
            Err(Refusal::PeerNotLocal)
        );
        assert_eq!(
            check(
                None,
                Access::Read,
                &headers(&[(HOST, "evil.example")]),
                local
            ),
            Err(Refusal::HostNotLocal)
        );
        // A token in the request does not help: there is nothing to compare it with.
        let presented = headers(&[(AUTHORIZATION, "Bearer anything")]);
        assert_eq!(
            check(None, Access::Token, &presented, local),
            Err(Refusal::TokenNotConfigured)
        );
    }
}
