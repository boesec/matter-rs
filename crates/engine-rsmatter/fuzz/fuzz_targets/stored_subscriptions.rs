//! Feeds arbitrary bytes to a starting node as the records it keeps of its subscriptions: what
//! a state directory holds after a crash in the middle of a write, after a disk fault or from
//! another version. The node must start with every input and never panic; records it cannot
//! read are skipped.
//!
//! The input is a sequence of records, each a length of two bytes (little endian) followed by
//! that many bytes.
//!
//! Run with `cargo fuzz run stored_subscriptions` from `crates/engine-rsmatter` (nightly
//! toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_engine_rsmatter::fuzz_stored_subscriptions(data);
});
