//! Feeds arbitrary bytes to the reader of the ledger's list of approved root certificates (`GET /dcl/pki/root-certificates`).
//! The reader must return what it could read or an error for every input and never panic.
//!
//! Run with `cargo fuzz run dcl_root_list` from `crates/paa` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_paa::fuzz_root_list(data);
});
