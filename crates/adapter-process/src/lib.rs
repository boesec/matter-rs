//! Process adapter of matter-rs (layer 4): adapters in other languages.
//!
//! An instance of this adapter is a program the service starts and supervises. The program
//! announces devices, reports their values and takes their commands as JSON objects, one per
//! line, on its standard input and output; whatever language it is written in, it needs
//! nothing but that. The contract a program is written against is `doc/process-adapter.md` in
//! the repository; a reference program in Python is in `examples/process-adapter`.
//!
//! - [`Config`] is the `[adapters.<id>]` table with `kind = "process"`: the absolute path of
//!   the program, its arguments, its environment and its working directory. The program is
//!   started without a shell, with no environment besides the variables named there and with
//!   no open file besides its standard streams.
//! - [`ProcessAdapter`] (feature `role-bridge`) is the adapter and its factory. One run of
//!   the adapter is one run of the program: when the program ends, hangs or breaks the rules
//!   of the protocol, the run fails, and the supervisor of the adapter contract marks its
//!   devices unreachable and starts it again after a growing pause.
//! - [`protocol`] (feature `role-bridge`) parses what a program sends and writes what the
//!   service sends. Everything from a program is external input: every line has a size limit
//!   ([`protocol::MAX_LINE_BYTES`]), unknown fields and message types are ignored, and what is
//!   logged of it is cut and escaped. [`Limits`] holds the other bounds of a session.
//!
//! The devices of an instance are those its program announces; the configuration defines
//! none for it. The adapter trait is used as it is.
//!
//! Unsafe code is forbidden in every crate of this workspace, twice over: by the workspace
//! lint and by the attribute at the crate root; doc tests inherit the rule through
//! `#![doc(test(attr(forbid(unsafe_code))))]`.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

#[cfg(feature = "role-bridge")]
mod adapter;
mod config;
#[cfg(feature = "role-bridge")]
mod lines;
#[cfg(feature = "role-bridge")]
mod process;
#[cfg(feature = "role-bridge")]
pub mod protocol;
#[cfg(feature = "role-bridge")]
mod text;

#[cfg(feature = "role-bridge")]
pub use adapter::{Limits, ProcessAdapter};
pub use config::{Config, ConfigIssue, MAX_ARGS, MAX_ENV, MAX_TEXT_BYTES, SecretValue};
