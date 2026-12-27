//! Feeds arbitrary bytes to the readers of the Thread networks: a dataset as octets and as
//! hexadecimal text, the stored record of the networks, the answers of border routers to a
//! DNS-SD search and the route table of the system. Each reader must return what it could
//! read or an error for every input and never panic; a dataset and a record that were read
//! must be read back the same.
//!
//! Run with `cargo fuzz run thread_readers` from `crates/controller` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    matter_rs_controller::thread::fuzz_readers(data);
});
