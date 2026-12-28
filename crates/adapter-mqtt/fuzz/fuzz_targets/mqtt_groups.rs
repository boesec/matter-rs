//! Feeds arbitrary bytes to the readers of a `set` message for a group of the controller,
//! `<name>/set/groups/<group>/<item>`: the part of the topic behind `groups/` and the
//! payload, separated by the first line feed. None of it may panic, a topic that is read
//! names the same topic again, a level that is read is within 1 to 254, every item reads
//! only its own kind of command, and a refusal has a reason.
//!
//! Run with `cargo fuzz run mqtt_groups` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::groups;

fuzz_target!(|data: &[u8]| {
    groups::fuzz_set(data);
});
