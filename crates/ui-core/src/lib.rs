//! The logic of the matter-rs web UI (layer 6, optional), in plain Rust.
//!
//! The UI is a browser application that talks to the management API and to nothing else. What
//! it decides lives in this crate, which names no browser type and is tested natively; the
//! application itself (`matter-rs-ui-app`) only draws what this crate computes and carries its
//! requests to the server.
//!
//! - [`api`] is the client side of the management API: the requests the UI sends, as plain
//!   data, and the typed answers it reads.
//! - [`editor`] is the state of the configuration editor: what is loaded, what was changed,
//!   what the service said about it.
//! - [`qr`] turns the pairing payload into the modules of a QR code.
//! - [`route`] names the pages and their addresses.
//! - [`text`] words states and times for people.
//!
//! **Secrets.** The management token and the pairing codes pass through this crate. Their types
//! ([`api::Token`], [`api::PairingCode`]) and a request that carries the token do not show them
//! in their `Debug` output, and nothing here writes a log.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

pub mod api;
pub mod editor;
pub mod qr;
pub mod route;
pub mod text;
