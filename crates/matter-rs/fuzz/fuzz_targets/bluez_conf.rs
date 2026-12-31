//! Feeds arbitrary bytes to the parser of `main.conf`, the configuration file of BlueZ that
//! `matter-rs bluetooth setup` changes. It must never panic, and what the command promises has
//! to hold for every file: only its own lines change, and `undo` gives the file back.
//!
//! Run with `cargo fuzz run bluez_conf` from `crates/matter-rs` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

/// The parser of the binary, included as the file it is: the binary is no library.
#[allow(dead_code, reason = "the target uses the parser, not what the command prints")]
#[path = "../../src/bluetooth_setup/conf.rs"]
mod conf;

fuzz_target!(|data: &[u8]| {
    conf::check_every_promise(data);
});
