//! Feeds arbitrary bytes to the device attestation check as what a device answers: its two
//! certificates, the attestation elements with the Certification Declaration inside, and the
//! signature. The check must name findings for every input and never panic.
//!
//! The input is cut into the four answers by a header of three lengths, so that the fuzzer can
//! grow each of them on its own.
//!
//! Run with `cargo fuzz run attestation_response` from `crates/engine-rsmatter` (nightly
//! toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;

/// Takes the next `length` bytes, or what is left.
fn take<'a>(data: &mut &'a [u8], length: usize) -> &'a [u8] {
    let (head, tail) = data.split_at(length.min(data.len()));
    *data = tail;
    head
}

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    let mut length = || {
        let bytes = take(&mut rest, 2);
        bytes.iter().fold(0usize, |n, byte| (n << 8) | usize::from(*byte))
    };
    let (dac, pai, elements) = (length(), length(), length());
    let dac = take(&mut rest, dac);
    let pai = take(&mut rest, pai);
    let elements = take(&mut rest, elements);
    matter_rs_engine_rsmatter::fuzz_attestation_response(dac, pai, elements, rest);
});
