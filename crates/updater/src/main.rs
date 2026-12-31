//! `matter-rs-update`: the helper that installs a signed update of matter-rs. See the
//! documentation of the crate `matter_rs_updater` for what it trusts and what it does.
//!
//! ```text
//! matter-rs-update run             take an offer or go on with an update (what its unit runs)
//! matter-rs-update enable          check this installation and switch updates on
//! matter-rs-update disable         switch them off
//! matter-rs-update status          print the status file
//! matter-rs-update forget-failed   allow the versions again that failed here
//! matter-rs-update --self-test     end with 0 when this helper trusts a key
//! matter-rs-update --version
//! ```

#![forbid(unsafe_code)]

use std::process::ExitCode;

/// The helper of a release. No feature of the crate and nothing in its environment changes
/// what this program trusts: the program for tests is another one.
#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    matter_rs_updater::cli::main(&matter_rs_updater::cli::Build::release())
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("matter-rs-update works on Linux only");
    ExitCode::FAILURE
}
