//! `matter-rs-update-test-build`: the update helper for the tests of the installation
//! itself. It is the helper with three differences, and exists only where the feature
//! `insecure-test-build` is on, which no release has:
//!
//! - it also trusts the public key its build was given in `MATTER_RS_UPDATE_TEST_KEY` and a
//!   second one in `MATTER_RS_UPDATE_TEST_KEY_2`, constants of this program like the release
//!   keys of the other one, which has two as well while a key is being changed;
//! - it takes shorter waiting times from its environment;
//! - it stops after the step named in the file `test-pause-at` of its directory, so that a
//!   test can take the power away there.
//!
//! It says "TEST BUILD" in its version, its log and its status file. It must never be
//! installed on a machine that is not a test.

#![forbid(unsafe_code)]

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use std::time::Duration;

    use matter_rs_update_image::{RELEASE_KEYS, TrustedKey};
    use matter_rs_updater::Timing;
    use matter_rs_updater::cli::Build;

    let mut keys = RELEASE_KEYS.to_vec();
    for given in [
        option_env!("MATTER_RS_UPDATE_TEST_KEY"),
        option_env!("MATTER_RS_UPDATE_TEST_KEY_2"),
    ] {
        if let Some(key) = given.and_then(TrustedKey::from_hex) {
            keys.push(key);
        }
    }
    let seconds = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|text| text.parse().ok())
            .map(Duration::from_secs)
    };
    let mut timing = Timing::default();
    if let Some(value) = seconds("MATTER_RS_UPDATE_TEST_START_WINDOW") {
        timing.start_window = value;
    }
    if let Some(value) = seconds("MATTER_RS_UPDATE_TEST_STABLE") {
        timing.stable = value;
    }
    if let Some(value) = seconds("MATTER_RS_UPDATE_TEST_BUSY_LIMIT") {
        timing.busy_limit = value;
    }
    if let Some(value) = seconds("MATTER_RS_UPDATE_TEST_BUSY_RETRY") {
        timing.busy_retry = value;
    }
    matter_rs_updater::cli::main(&Build {
        test: true,
        keys: &keys,
        timing,
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("matter-rs-update works on Linux only");
    ExitCode::FAILURE
}
