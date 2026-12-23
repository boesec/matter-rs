//! Feeds arbitrary bytes to the reader of the bridge's own `set` item,
//! `<name>/set/commissioning/window_open`: the payload is a request to open the commissioning
//! window, a request to close it, or refused. None of it may panic, a window that is asked
//! for stays within the 180 to 900 seconds a basic window may last, a refusal has a message,
//! and the object form `{"val": ...}` reads like the plain payload.
//!
//! Run with `cargo fuzz run mqtt_commissioning` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::commissioning::{WindowRequest, parse};
use matter_rs_adapter_mqtt::payload;

fn check(bytes: &[u8]) -> Option<WindowRequest> {
    match parse(bytes) {
        Ok(request) => {
            if let WindowRequest::Open(duration) = request {
                assert!((180..=900).contains(&duration.seconds()));
                assert_eq!(duration.duration().as_secs(), u64::from(duration.seconds()));
            }
            Some(request)
        }
        Err(refused) => {
            assert!(!refused.to_string().is_empty());
            None
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let plain = check(data);

    // A scalar that is a request stays the same request inside the object form.
    if let Some(value) = payload::parse(data) {
        if !value.is_object() {
            let wrapped = payload::encode_val(value);
            assert_eq!(check(wrapped.as_bytes()), plain);
        }
    }
});
