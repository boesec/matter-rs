//! Local management API of matter-rs (layer 6, optional).
//!
//! An HTTP interface for scripts and for the web UI: the status of the node and its adapters,
//! the bridged devices, the pairing information, and the configuration file to read, check,
//! write and reload. The public contract is `doc/mgmt-api.md` with the `OpenAPI` document
//! `doc/mgmt-api.openapi.yaml`; a test keeps that document and the routes of this crate in step.
//!
//! - [`ManagementSource`] is what the API serves: the service implements it over its supervisor
//!   and its configuration file. The crate sees the engine facade and the adapter contract only,
//!   never an engine.
//! - [`router`] builds the `axum` router over a source; [`routes`] lists what it serves.
//! - [`Server`] binds the listener and serves the router until it is told to stop.
//! - With the Cargo feature `site`, the server also serves a static site next to the API
//!   (`Site`, `Server::with_site`): that is how the web UI is delivered. Without the feature
//!   nothing of it is compiled.
//!
//! The crate starts no runtime and keeps no global state: the service runs [`Server::serve`] on
//! its own tokio runtime, and everything the API knows lives in the router's state.
//!
//! **Security model.** The API speaks plain HTTP and is meant for the loopback interface or for
//! a TLS proxy in front of it. With a token configured, every request must present it
//! (`Authorization: Bearer <token>`, compared in constant time). Without one the server only
//! binds a loopback address, the read endpoints are open to local clients that address it as
//! `localhost` or by a loopback address, and the endpoints that reveal secrets or change the
//! service (the pairing codes, the commissioning window, writing the configuration, reloading
//! it) answer 403. Secrets never leave through another door: the configuration is shown
//! redacted, and neither log lines nor error bodies contain a token, a passcode, a pairing
//! code or a password.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod auth;
mod config_file;
mod error;
mod router;
mod server;
#[cfg(feature = "site")]
mod site;
mod source;

pub use error::Error;
#[cfg(feature = "ble-proxy")]
pub use router::LENT_RADIO_PATH;
#[cfg(feature = "site")]
pub use router::router_with_site;
pub use router::{API_PREFIX, Access, MAX_BODY_BYTES, Route, router, routes};
pub use server::Server;
#[cfg(feature = "site")]
pub use site::{CONTENT_SECURITY_POLICY, Site, SiteFile};
#[cfg(feature = "self-update")]
pub use source::SelfUpdateFailure;
pub use source::{
    AdapterStatus, BluetoothPairing, Device, DevicePart, FabricConfirmation, FabricRefusal,
    FabricRefusalKind, ManagementSource, NodeFabric, Pairing, PairingCode, ReloadFailure,
    ReloadReport, ReloadResult, Status, Unavailable, WindowRefusal,
};
#[cfg(feature = "controller")]
pub use source::{ControllerFailure, ControllerSummary};
