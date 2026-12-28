//! Feeds arbitrary bytes to the reader of the stored record of the controller's groups. It
//! must return what it could read or an error for every input and never panic, and what it
//! read must be read back the same after it was written again.
//!
//! Run with `cargo fuzz run group_records` from `crates/controller` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_controller::groups::record::fuzz(data);
});
