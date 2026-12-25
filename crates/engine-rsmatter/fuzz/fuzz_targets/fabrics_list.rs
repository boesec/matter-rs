//! Feeds arbitrary bytes to the reader of a device's list of fabrics, as what a device answers
//! when the controller asks which administrators it has: the first byte is the fabric index the
//! device calls the controller's, the rest is the TLV of the list. The reader must return usable
//! entries or none for every input and never panic.
//!
//! Run with `cargo fuzz run fabrics_list` from `crates/engine-rsmatter` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_engine_rsmatter::fuzz_fabrics_list(data);
});
