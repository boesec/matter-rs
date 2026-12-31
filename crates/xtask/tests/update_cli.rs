//! `cargo xtask update-image` and `update-key` as a person or a workflow runs them: where
//! the private key comes from, and that it shows up nowhere.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A key for this test only: its digits are public.
const TEST_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000d4";
const SECOND_TEST_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000e5";

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("matter-rs-xtask-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs the program with these arguments and only these signing keys in its environment.
fn xtask(arguments: &[&str], keys: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(arguments)
        .env_remove("MATTER_RS_UPDATE_SIGNING_KEY")
        .env_remove("MATTER_RS_UPDATE_SIGNING_KEY_2")
        .env("SOURCE_DATE_EPOCH", "1800000000");
    for (name, value) in keys {
        command.env(name, value);
    }
    command.output().expect("the program runs")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn build_arguments<'a>(package: &'a str, out: &'a str) -> [&'a str; 12] {
    [
        "update-image",
        "build",
        "--package",
        package,
        "--arch",
        "amd64",
        "--version",
        "1.2.3",
        "--rollback-floor",
        "1.2.0",
        "--out",
        out,
    ]
}

fn path_text(path: &Path) -> &str {
    path.to_str().expect("a path that is text")
}

#[test]
fn without_a_key_in_the_environment_no_image_is_written() {
    let scratch = Scratch::new("no-key");
    let package = scratch.0.join("package.deb");
    let out = scratch.0.join("image.ota");
    fs::write(&package, b"a package").expect("a package");
    let arguments = build_arguments(path_text(&package), path_text(&out));

    let output = xtask(&arguments, &[]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("no signing key"),
        "{}",
        text(&output)
    );
    assert!(!out.exists(), "an unsigned image was written");

    // An empty variable is no key either, and a wrong one is named without being shown.
    for wrong in ["", "  \n", "not-a-key-but-a-secret-all-the-same"] {
        let output = xtask(&arguments, &[("MATTER_RS_UPDATE_SIGNING_KEY", wrong)]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert!(!out.exists(), "an image was written without a key");
        if !wrong.trim().is_empty() {
            assert!(text(&output).contains("MATTER_RS_UPDATE_SIGNING_KEY"));
            assert!(
                !text(&output).contains(wrong),
                "the content of the variable was printed"
            );
        }
    }
    // A key is not taken from the command line: there is no option for it.
    let mut with_option = arguments.to_vec();
    with_option.extend(["--key", TEST_KEY]);
    assert_eq!(xtask(&with_option, &[]).status.code(), Some(2));
    assert!(!out.exists());
}

#[test]
fn an_image_is_built_with_the_keys_of_the_environment_and_checked_with_their_public_files() {
    let scratch = Scratch::new("build");
    let package = scratch.0.join("package.deb");
    let out = scratch.0.join("image.ota");
    fs::write(&package, b"a package").expect("a package");
    let arguments = build_arguments(path_text(&package), path_text(&out));

    let output = xtask(
        &arguments,
        &[
            ("MATTER_RS_UPDATE_SIGNING_KEY", &format!("{TEST_KEY}\n")),
            ("MATTER_RS_UPDATE_SIGNING_KEY_2", SECOND_TEST_KEY),
        ],
    );
    let said = text(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(
        !said.contains(TEST_KEY) && !said.contains(SECOND_TEST_KEY),
        "a key was printed"
    );
    assert!(said.contains("built 2027-01-15T08:00:00Z"), "{said}");
    assert_eq!(said.matches("NOT a release key").count(), 2, "{said}");
    let image = fs::read(&out).expect("the image");
    let needle = TEST_KEY.as_bytes();
    assert!(!image.windows(needle.len()).any(|window| window == needle));

    // The same input gives the same file: nothing random is in an image.
    let first = image;
    let output = xtask(
        &arguments,
        &[
            ("MATTER_RS_UPDATE_SIGNING_KEY", TEST_KEY),
            ("MATTER_RS_UPDATE_SIGNING_KEY_2", SECOND_TEST_KEY),
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        fs::read(&out).expect("the image"),
        first,
        "two builds differ"
    );

    // It is no release: this source does not know the keys.
    let output = xtask(&["update-image", "verify", path_text(&out)], &[]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
}

#[test]
fn a_key_is_made_outside_of_a_repository_only_and_not_shown() {
    let scratch = Scratch::new("key");
    let keys = scratch.0.join("keys");
    let output = xtask(&["update-key", "new", path_text(&keys)], &[]);
    let said = text(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    let secret = fs::read_dir(&keys)
        .expect("the directory")
        .map(|entry| entry.expect("an entry").path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "secret")
        })
        .expect("a private key file");
    let digits = fs::read_to_string(&secret).expect("the private key");
    assert!(!said.contains(digits.trim()), "the private key was printed");

    // Inside a repository: refused, nothing written.
    let repository = scratch.0.join("repository");
    fs::create_dir_all(repository.join(".git")).expect("a repository");
    let inside = repository.join("keys");
    let output = xtask(&["update-key", "new", path_text(&inside)], &[]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("inside the git repository"),
        "{}",
        text(&output)
    );
    assert!(!inside.exists());
}
