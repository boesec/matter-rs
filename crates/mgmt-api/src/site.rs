//! A static site served next to the API (Cargo feature `site`): how the web UI is delivered.
//!
//! The files are handed over as data; this crate knows nothing about what they are. It serves
//! each under its path, with headers that keep a browser from doing anything with the page
//! but what the page itself is: scripts and styles from this server only, no inline script,
//! WebAssembly compiled from this server's files, requests to this server only.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_SECURITY_POLICY as CSP_HEADER, CONTENT_TYPE, REFERRER_POLICY};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::auth::check_site;
use crate::router::{AppState, method_not_allowed, peer_of, refused};

/// The content security policy of every file of a site.
///
/// Everything comes from the server itself and nothing is inline: no inline script or style,
/// no `eval`. `'wasm-unsafe-eval'` allows exactly one thing more, compiling a WebAssembly
/// module, which the page fetches from this server like any script. The page may talk to this
/// server only (`connect-src`), cannot be framed, and its forms and `<base>` lead nowhere.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' \
     'wasm-unsafe-eval'; object-src 'none'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";

/// One file of a static site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteFile {
    /// The path the file is served under, starting with `/`; `/` itself is the index.
    pub path: &'static str,
    /// Its media type, for the `Content-Type` header.
    pub content_type: &'static str,
    /// Its content.
    pub body: &'static [u8],
}

/// A static site: files that are the same for every client and hold no secret.
///
/// **Who may fetch it.** A browser cannot present a bearer token when it loads a page. With a
/// token configured the files are therefore served to whoever reaches the server, and
/// everything the page then asks the API for needs the token. Without a token the rule for
/// reading applies: clients on the same machine that address the server as `localhost` or by
/// a loopback address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    files: &'static [SiteFile],
}

impl Site {
    /// A site of `files`. A path must start with `/`, must not lie below the API's prefix and
    /// must not appear twice; a file that breaks these rules is not served.
    #[must_use]
    pub const fn new(files: &'static [SiteFile]) -> Self {
        Self { files }
    }

    /// The files of the site.
    #[must_use]
    pub const fn files(&self) -> &'static [SiteFile] {
        self.files
    }
}

/// Whether a file can be served: its path and media type are usable and the path is free.
fn is_servable(file: &SiteFile, earlier: &[SiteFile]) -> bool {
    let api = crate::router::API_PREFIX;
    file.path.starts_with('/')
        && !file.path.contains(['{', '}', '*', '?', '#'])
        && file.path != api
        && !file.path.starts_with(&format!("{api}/"))
        && HeaderValue::from_str(file.content_type).is_ok()
        && !earlier.iter().any(|other| other.path == file.path)
}

/// Adds the files of `site` to `router`, each behind the site's gate.
pub(crate) fn mount(
    mut router: Router<AppState>,
    state: &AppState,
    site: Site,
) -> Router<AppState> {
    for (index, file) in site.files.iter().enumerate() {
        if !is_servable(file, &site.files[..index]) {
            log::error!(
                "management API: the site file {:?} cannot be served and is left out",
                file.path
            );
            continue;
        }
        let file = *file;
        let handler = get(move || async move { serve(&file) })
            .fallback(method_not_allowed)
            .layer(middleware::from_fn_with_state(Arc::clone(state), gate));
        router = router.route(file.path, handler);
    }
    router
}

/// The gate in front of every file of the site.
async fn gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    match check_site(
        state.verifier.is_some(),
        request.headers(),
        peer_of(&request),
    ) {
        Ok(()) => next.run(request).await,
        Err(refusal) => refused(&request, refusal),
    }
}

/// Answers with a file.
fn serve(file: &SiteFile) -> Response {
    let mut response = (StatusCode::OK, Body::from(file.body)).into_response();
    let headers = response.headers_mut();
    if let Ok(content_type) = HeaderValue::from_str(file.content_type) {
        headers.insert(CONTENT_TYPE, content_type);
    }
    headers.insert(
        CSP_HEADER,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

#[cfg(test)]
mod tests {
    use super::{SiteFile, is_servable};

    const fn file(path: &'static str) -> SiteFile {
        SiteFile {
            path,
            content_type: "text/plain",
            body: b"",
        }
    }

    #[test]
    fn only_usable_free_paths_outside_the_api_are_served() {
        for path in ["/", "/app.js", "/assets/app_bg.wasm", "/api", "/api/v2/x"] {
            assert!(is_servable(&file(path), &[]), "{path}");
        }
        for path in [
            "",
            "app.js",
            "/api/v1",
            "/api/v1/status",
            "/{capture}",
            "/*rest",
            "/a?b",
            "/a#b",
        ] {
            assert!(!is_servable(&file(path), &[]), "{path}");
        }
        assert!(!is_servable(
            &file("/app.js"),
            &[file("/"), file("/app.js")]
        ));
        let odd = SiteFile {
            content_type: "text/plain\n",
            ..file("/x")
        };
        assert!(!is_servable(&odd, &[]));
    }
}
