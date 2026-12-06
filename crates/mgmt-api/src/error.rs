//! The error type of the management API crate.

use std::net::SocketAddr;

/// Error of the management API: why the server could not start or stopped.
///
/// What goes wrong while a request is served is answered to the client and is not an error of
/// this type.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The listen address cannot be bound.
    #[error("cannot listen on {address}")]
    Bind {
        /// The address.
        address: SocketAddr,
        /// Why it cannot be bound.
        source: std::io::Error,
    },
    /// The listen address is not a loopback address and no token is configured. The
    /// configuration refuses this already; the server checks it again because serving without
    /// any protection must not depend on one check.
    #[error(
        "{address} is not a loopback address; the management API needs a token to listen there"
    )]
    TokenRequired {
        /// The address.
        address: SocketAddr,
    },
    /// The server stopped with an I/O error.
    #[error("the management API server failed")]
    Serve(#[source] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn error_is_core_error() {
        fn assert_error<E: core::error::Error + Send + Sync + 'static>() {}
        assert_error::<Error>();
    }

    #[test]
    fn bind_error_names_the_address_and_keeps_the_cause() {
        let error = Error::Bind {
            address: "127.0.0.1:8080".parse().unwrap(),
            source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
        };
        assert_eq!(error.to_string(), "cannot listen on 127.0.0.1:8080");
        let source = core::error::Error::source(&error).expect("the cause is the source");
        assert_eq!(source.to_string(), "in use");
    }
}
