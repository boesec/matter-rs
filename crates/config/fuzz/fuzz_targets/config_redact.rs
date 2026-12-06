//! Feeds arbitrary input to the redaction of secrets and to their restoration, the two steps
//! the management API runs on a configuration before it shows or accepts it. Neither may panic,
//! and what the redaction returns must be stable: redacting it again changes nothing.
//!
//! Run with `cargo fuzz run config_redact` from `crates/config` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_config::{redact_secrets, restore_secrets};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // The input is split in two, so that the restoration sees an edited and a current file
    // that differ.
    let middle = (0..=text.len() / 2)
        .rev()
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0);
    let (edited, current) = text.split_at(middle);
    let _ = restore_secrets("fuzz.toml", edited, current);
    let _ = restore_secrets("fuzz.toml", text, text);

    if let Ok(redacted) = redact_secrets("fuzz.toml", text) {
        let again = redact_secrets("fuzz.toml", &redacted.text)
            .expect("a redacted configuration can be redacted again");
        assert_eq!(again.text, redacted.text, "the redaction is not stable");
        let _ = restore_secrets("fuzz.toml", &redacted.text, text);
    }
});
