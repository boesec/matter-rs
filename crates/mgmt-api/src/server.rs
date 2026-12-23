//! The server: a bound listener that serves the router.

use core::fmt;
use core::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use matter_rs_engine::Secret;
use tokio::net::TcpListener;

use crate::error::Error;
use crate::router::router;
use crate::source::ManagementSource;

/// The management API bound to its address, ready to serve.
///
/// Binding and serving are two steps so that the service can fail at start-up when the address
/// is taken, before it has anything to serve.
pub struct Server {
    listener: TcpListener,
    address: SocketAddr,
    token: Option<Secret<String>>,
    #[cfg(feature = "site")]
    site: Option<crate::site::Site>,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("address", &self.address)
            .field("token", &self.token.is_some())
            .finish()
    }
}

impl Server {
    /// Binds `listen`. With a `token` every request must present it; without one the address
    /// must be a loopback address.
    ///
    /// # Errors
    ///
    /// [`Error::TokenRequired`] for an address that is not a loopback address without a token,
    /// [`Error::Bind`] when the address cannot be bound.
    pub async fn bind(listen: SocketAddr, token: Option<Secret<String>>) -> Result<Self, Error> {
        if token.is_none() && !listen.ip().is_loopback() {
            return Err(Error::TokenRequired { address: listen });
        }
        let bind_error = |source| Error::Bind {
            address: listen,
            source,
        };
        let listener = TcpListener::bind(listen).await.map_err(bind_error)?;
        let address = listener.local_addr().map_err(bind_error)?;
        Ok(Self {
            listener,
            address,
            token,
            #[cfg(feature = "site")]
            site: None,
        })
    }

    /// Also serves `site` next to the API, under `/`.
    #[cfg(feature = "site")]
    #[must_use]
    pub fn with_site(mut self, site: crate::site::Site) -> Self {
        self.site = Some(site);
        self
    }

    /// The address the server listens on; with port `0` configured, the port it got.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Whether clients must present a token.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Serves `source` until `shutdown` completes, then lets the requests in flight finish.
    ///
    /// # Errors
    ///
    /// [`Error::Serve`] when the server stops with an I/O error.
    pub async fn serve<F>(self, source: Arc<dyn ManagementSource>, shutdown: F) -> Result<(), Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        #[cfg(feature = "site")]
        let app = match self.site {
            Some(site) => crate::router::router_with_site(source, self.token, site),
            None => router(source, self.token),
        };
        #[cfg(not(feature = "site"))]
        let app = router(source, self.token);
        axum::serve(
            self.listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(Error::Serve)
    }
}
