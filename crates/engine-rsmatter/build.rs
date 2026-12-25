//! Records when the crate was built, for the controller's check of attestation certificates.
//!
//! A device attestation certificate is only valid from the day it was issued. A board without
//! a battery-backed clock starts in 1970 and would refuse every device as not yet valid, so
//! the controller never takes the time to be earlier than the time of this build. The value
//! is `SOURCE_DATE_EPOCH` when the build environment sets it (reproducible builds), the
//! current time otherwise. Only the `controller` feature reads it, and only that feature
//! makes the build script run again, so a build without the feature is not affected.

use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
    if std::env::var_os("CARGO_FEATURE_CONTROLLER").is_none() {
        return;
    }
    let seconds = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        });
    println!("cargo::rustc-env=MATTER_RS_BUILD_TIME={seconds}");
}
