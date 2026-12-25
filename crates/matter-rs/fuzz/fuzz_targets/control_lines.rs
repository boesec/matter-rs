//! Feeds arbitrary bytes to the parsers of the control socket: as a request to the service and
//! as an answer to the command line. Both must return a value or an error for every input and
//! never panic; what is read is written and read again.
//!
//! Run with `cargo fuzz run control_lines` from `crates/matter-rs` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

/// The parsers of the binary, included as the file they are: the binary is no library.
#[allow(dead_code, reason = "the target uses the parsers, not what the service does with them")]
#[path = "../../src/control/protocol.rs"]
mod protocol;

fuzz_target!(|data: &[u8]| {
    protocol::fuzz_lines(data);
});
