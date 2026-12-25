//! The control socket of the running service and its client (`matter-rs nodes`).
//!
//! The controller is operated through a Unix socket in the state directory: one JSON object
//! per line in each direction ([`protocol`]). The socket is the service's own interface for
//! its own command line, with a version number; it is no public API. The management API
//! offers the same operations to other programs.

#[cfg(unix)]
pub(crate) mod client;
#[cfg(unix)]
mod lines;
pub(crate) mod protocol;
#[cfg(unix)]
pub(crate) mod socket;
