//! The program itself, as it is built for a release: what it trusts cannot be changed from
//! outside, and not by the feature that builds the program for tests beside it either.

#![cfg(target_os = "linux")]

use std::process::{Command, Output};

use matter_rs_update_image::RELEASE_KEYS;

/// The public key of a private key whose digits are public. No release build may ever
/// trust it.
const TEST_PUBLIC_KEY: &str = "04\
    9d2e1b0a5c3f4e6d7a8b9c0d1e2f30415263748596a7b8c9dae0f1a2b3c4d5e6f\
    0718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f6a";

fn helper(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_matter-rs-update"))
        .args(arguments)
        // Everything a build for tests would listen to, and a few guesses more.
        .env("MATTER_RS_UPDATE_TEST_KEY", TEST_PUBLIC_KEY)
        .env("MATTER_RS_UPDATE_KEY", TEST_PUBLIC_KEY)
        .env("MATTER_RS_UPDATE_TEST_START_WINDOW", "1")
        .env("MATTER_RS_UPDATE_TEST_STABLE", "1")
        .output()
        .expect("the helper starts")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_release_build_trusts_the_release_keys_whatever_its_environment_says() {
    let output = helper(&["--self-test"]);
    let printed = text(&output.stdout);
    let ids: Vec<&str> = printed.lines().collect();
    let expected: Vec<String> = RELEASE_KEYS
        .iter()
        .map(|key| key.id().to_string())
        .collect();
    assert_eq!(
        ids, expected,
        "the helper trusts something else than the release keys"
    );
    assert!(!printed.contains("TEST BUILD"));
    // Without a release key the helper says so and fails; nothing makes up for one.
    assert_eq!(output.status.success(), !RELEASE_KEYS.is_empty());
    if RELEASE_KEYS.is_empty() {
        assert!(text(&output.stderr).contains("this build has no release key"));
    }
}

#[test]
fn the_helper_takes_one_command_and_no_option_that_names_a_key_or_a_file() {
    let version = helper(&["--version"]);
    assert!(version.status.success());
    let printed = text(&version.stdout);
    assert!(printed.starts_with("matter-rs-update "), "{printed}");
    assert!(!printed.contains("TEST BUILD"), "{printed}");

    for arguments in [
        &[][..],
        &["--key", TEST_PUBLIC_KEY],
        &["run", "--key", TEST_PUBLIC_KEY],
        &["run", "/tmp/offer.ota"],
        &["--self-test", "--trust", TEST_PUBLIC_KEY],
        &["install"],
    ] {
        let output = helper(arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(text(&output.stderr).starts_with("usage:"), "{arguments:?}");
    }
}

#[test]
fn what_changes_the_system_needs_root() {
    if rustix::process::geteuid().is_root() {
        // Run as root these would do what they say.
        return;
    }
    for command in ["run", "enable", "disable", "forget-failed"] {
        let output = helper(&[command]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(text(&output.stderr).contains("needs root"), "{command}");
    }
}

/// The program for tests is another one, and says what it is.
#[cfg(feature = "insecure-test-build")]
#[test]
fn the_program_for_tests_says_that_it_is_one() {
    let run = |argument: &str| {
        Command::new(env!("CARGO_BIN_EXE_matter-rs-update-test-build"))
            .arg(argument)
            .output()
            .expect("the helper starts")
    };
    assert!(text(&run("--version").stdout).contains("TEST BUILD"));
    assert!(text(&run("--self-test").stdout).contains("TEST BUILD"));
}
