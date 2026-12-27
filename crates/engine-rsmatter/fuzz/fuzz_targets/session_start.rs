//! Feeds arbitrary bytes to the reader of session starts, as what anybody on the network sends
//! the node to open a session: two bytes of protocol id, one of opcode, the rest is the
//! payload. The reader must tell a start from other messages for every input and never panic.
//!
//! Run with `cargo fuzz run session_start` from `crates/engine-rsmatter` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_engine_rsmatter::fuzz_session_start(data);
});
