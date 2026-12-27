//! Feeds arbitrary bytes to the reader of the route tables the kernel prints. It must find a
//! name an interface can have, or nothing, for every input and never panic.
//!
//! Run with `cargo fuzz run default_route` from `crates/thread-radio` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_thread_radio::{default_route_interface, is_interface_name};

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    // The first half as the IPv6 table and the second as the IPv4 table, and each as both.
    let middle = text
        .char_indices()
        .nth(text.chars().count() / 2)
        .map_or(0, |(index, _)| index);
    let (first, second) = text.split_at(middle);
    for (ipv6, ipv4) in [(first, second), (&*text, ""), ("", &*text), (&*text, &*text)] {
        if let Some(interface) = default_route_interface(ipv6, ipv4) {
            assert!(is_interface_name(&interface), "{interface:?}");
        }
    }
});
