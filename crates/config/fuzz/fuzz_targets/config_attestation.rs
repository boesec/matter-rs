//! Feeds arbitrary text to the configuration loader as the body of the `[controller.attestation]`
//! table of an otherwise valid file. Loading must return a configuration or a
//! report for every input and never panic.
//!
//! Run with `cargo fuzz run config_attestation` from `crates/config` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::io;
use std::path::Path;

use libfuzzer_sys::fuzz_target;
use matter_rs_config::{ConfigSource, Environment, Platform, load_source};

/// An environment with only `HOME` set and no files, so that the input alone decides the outcome
/// and the target never touches the real system.
struct FuzzEnvironment;

impl Environment for FuzzEnvironment {
    fn var(&self, name: &str) -> Option<String> {
        // `HOME` lets the default state directory resolve, so valid inputs load completely.
        (name == "HOME").then(|| String::from("/home/fuzz"))
    }

    fn read_file(&self, _path: &Path) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no files while fuzzing",
        ))
    }

    fn read_credential_file(&self, _path: &Path) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no files while fuzzing",
        ))
    }

    fn file_mode(&self, _path: &Path) -> Option<u32> {
        None
    }

    fn platform(&self) -> Platform {
        Platform::Unix
    }

    fn is_privileged(&self) -> bool {
        false
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // A sub-table header in the input (`[controller.attestation.dcl]`) still lands in the section.
    let text = format!(
        "[node]\npasscode = 13572468\ndiscriminator = 3840\n[controller.attestation]\n{text}"
    );
    let source = ConfigSource {
        name: "fuzz.toml",
        text: &text,
        directory: None,
        mode: Some(0o644),
    };
    let _ = load_source(&source, &FuzzEnvironment);
});
