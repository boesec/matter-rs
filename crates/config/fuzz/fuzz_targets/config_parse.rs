//! Feeds arbitrary input to the configuration loader, and to the reader of the radio table
//! that the unit of the border router agent uses. Loading must return a configuration or a
//! report for every input and never panic; a radio that is read must be one the agent may be
//! given.
//!
//! Run with `cargo fuzz run config_parse` from `crates/config` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::io;
use std::path::Path;

use libfuzzer_sys::fuzz_target;
use matter_rs_config::{ConfigSource, Environment, Platform, load_source, thread_radio_from_text};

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
    let source = ConfigSource {
        name: "fuzz.toml",
        text,
        directory: None,
        mode: Some(0o644),
    };
    let _ = load_source(&source, &FuzzEnvironment);
    if let Ok(Some(radio)) = thread_radio_from_text(text) {
        let arguments = radio
            .agent_arguments("eth0")
            .expect("a radio that was read has its form");
        // Nothing but the serial device of a radio is ever the radio the agent is given.
        assert!(arguments[4].starts_with("spinel+hdlc+uart:///dev/"));
        assert!(!arguments.iter().any(|argument| argument.contains(char::is_whitespace)));
    }
});
