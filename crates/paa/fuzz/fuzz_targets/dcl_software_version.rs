//! Feeds arbitrary bytes to the reader of one software version of a product as the ledger has it (`GET /dcl/model/versions/{vid}/{pid}/{softwareVersion}`), and to the check of the address of its update file.
//! The reader must return what it could read or an error for every input and never panic.
//!
//! Run with `cargo fuzz run dcl_software_version` from `crates/paa` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_paa::software::fuzz_version(data);
});
