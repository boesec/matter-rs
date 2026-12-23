//! `cargo xtask ui`: builds the web UI's browser application and writes its bundle.
//!
//! The bundle is committed (`crates/ui/assets/`), so that the service builds from a fresh clone
//! without the WebAssembly toolchain. This task rebuilds its two generated files from the
//! sources: `app_bg.wasm`, the application compiled for `wasm32-unknown-unknown` with the Cargo
//! profile `ui-bundle`, and `app.js`, the JavaScript glue the `wasm-bindgen` command writes for
//! it. With `--check` it builds them into a scratch directory and compares them with the
//! committed files instead, which is what CI does.
//!
//! The build is made reproducible, so that the comparison is byte for byte: the toolchain and
//! every dependency are pinned (`rust-toolchain.toml`, `Cargo.lock`), the `wasm-bindgen`
//! command must have the version of the `wasm-bindgen` crate in the lock file, and the paths of
//! this machine (the workspace, cargo's home, the toolchain) are mapped to fixed names in the
//! compiled code.
//!
//! One name in the module still depends on the machine and is made the same afterwards: a
//! dependency of Leptos (`wasm_split_helpers`) exports a marker whose name ends in a hash of
//! the absolute path of its own manifest, which lies in cargo's home. Nothing refers to the
//! export by its name (code splitting, which would, is not used), so the hash is replaced by
//! zeros in the written module ([`normalize_markers`]).

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::measure::Workspace;

/// The package of the browser application.
const PACKAGE: &str = "matter-rs-ui-app";
/// The target the application is compiled for.
const TARGET: &str = "wasm32-unknown-unknown";
/// The Cargo profile of the bundle.
const PROFILE: &str = "ui-bundle";
/// Where the committed bundle lives, relative to the workspace root.
const ASSETS: &str = "crates/ui/assets";
/// The files this task writes; the other files of the bundle are written by hand.
pub(crate) const GENERATED: [&str; 2] = ["app.js", "app_bg.wasm"];

/// The version of the `wasm-bindgen` crate in a lock file.
pub(crate) fn locked_wasm_bindgen(lock: &str) -> Result<String, String> {
    let lock: toml::Value = toml::from_str(lock).map_err(|error| format!("Cargo.lock: {error}"))?;
    lock.get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .find(|package| package.get("name").and_then(toml::Value::as_str) == Some("wasm-bindgen"))
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| String::from("Cargo.lock names no `wasm-bindgen` package"))
}

/// The version a `wasm-bindgen --version` output names (`wasm-bindgen 0.2.100`).
pub(crate) fn tool_version(output: &str) -> Option<&str> {
    let mut words = output.split_whitespace();
    (words.next() == Some("wasm-bindgen"))
        .then(|| words.next())
        .flatten()
}

fn install_hint(version: &str) -> String {
    format!("install it with `cargo install wasm-bindgen-cli --version {version} --locked`")
}

/// Checks that the `wasm-bindgen` command is installed in the version of the lock file: the
/// JavaScript it writes must fit the crate the application was compiled with.
fn check_tool(version: &str) -> Result<(), String> {
    let output = Command::new("wasm-bindgen")
        .arg("--version")
        .output()
        .map_err(|error| {
            format!(
                "the `wasm-bindgen` command cannot be run ({error}); {}",
                install_hint(version)
            )
        })?;
    let text = String::from_utf8_lossy(&output.stdout);
    match tool_version(&text) {
        Some(found) if found == version => Ok(()),
        Some(found) => Err(format!(
            "the `wasm-bindgen` command has version {found}, Cargo.lock has the crate at \
             {version}; {}",
            install_hint(version)
        )),
        None => Err(format!(
            "`wasm-bindgen --version` answered {:?}; {}",
            text.trim(),
            install_hint(version)
        )),
    }
}

/// Cargo's home directory, where the sources of the dependencies are.
fn cargo_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".cargo"))
}

/// The directory of the toolchain that compiles the workspace.
fn sysroot(root: &Path) -> Option<PathBuf> {
    let output = Command::new("rustc")
        .current_dir(root)
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

/// The compiler flags that replace the paths of this machine by fixed names, so that the
/// compiled code is the same wherever it is built (and names no user).
pub(crate) fn remap_flags(
    root: &Path,
    cargo_home: Option<&Path>,
    sysroot: Option<&Path>,
) -> Vec<String> {
    let mut flags = Vec::new();
    // More specific paths first: cargo's home often lies in the same home directory as the
    // workspace, never the other way round, but the order costs nothing.
    for (path, name) in [
        (cargo_home, "/cargo"),
        (sysroot, "/toolchain"),
        (Some(root), "/matter-rs"),
    ] {
        if let Some(path) = path {
            flags.push(format!("--remap-path-prefix={}={name}", path.display()));
        }
    }
    flags
}

/// Builds the two generated files of the bundle into `out`.
fn build(workspace: &Workspace, out: &Path) -> Result<(), String> {
    let root = &workspace.root;
    let version = locked_wasm_bindgen(&crate::read(&root.join("Cargo.lock"))?)?;
    check_tool(&version)?;

    let flags = remap_flags(root, cargo_home().as_deref(), sysroot(root).as_deref());
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    eprintln!("ui: compiling {PACKAGE} for {TARGET} with the Cargo profile {PROFILE}");
    let status = Command::new(&cargo)
        .current_dir(root)
        .args([
            "build",
            "--locked",
            "--package",
            PACKAGE,
            "--target",
            TARGET,
            "--profile",
            PROFILE,
        ])
        // The flags of the build are these and nothing else, whatever the environment or a
        // personal cargo configuration asks for: the result must not depend on the machine.
        // With `--target` they apply to the application and its dependencies only, not to
        // build scripts and procedural macros.
        .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"))
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .status()
        .map_err(|error| format!("running cargo build: {error}"))?;
    if !status.success() {
        return Err(format!(
            "compiling {PACKAGE} for {TARGET} failed; the target is installed with `rustup \
             target add {TARGET}`"
        ));
    }

    let wasm = workspace
        .target_dir
        .join(TARGET)
        .join(PROFILE)
        .join(format!("{PACKAGE}.wasm"));
    if out.exists() {
        fs::remove_dir_all(out).map_err(|error| format!("clearing {}: {error}", out.display()))?;
    }
    eprintln!("ui: writing the bundle with wasm-bindgen {version}");
    let status = Command::new("wasm-bindgen")
        .args([
            "--target",
            "web",
            "--no-typescript",
            "--remove-name-section",
            "--remove-producers-section",
            "--out-name",
            "app",
            "--out-dir",
        ])
        .arg(out)
        .arg(&wasm)
        .status()
        .map_err(|error| format!("running wasm-bindgen: {error}"))?;
    if !status.success() {
        return Err(String::from("wasm-bindgen failed"));
    }

    let module_path = out.join("app_bg.wasm");
    let mut module =
        fs::read(&module_path).map_err(|error| format!("{}: {error}", module_path.display()))?;
    if normalize_markers(&mut module) > 0 {
        fs::write(&module_path, &module)
            .map_err(|error| format!("{}: {error}", module_path.display()))?;
    }
    Ok(())
}

/// The name of the marker export, up to the hash of a path on the building machine.
const MARKER_PREFIX: &[u8] = b"_WASM_SPLIT_MARKER_";
/// The length of that hash: hexadecimal digits.
const MARKER_HASH_LENGTH: usize = 16;

/// Replaces the machine-dependent hash in the name of every marker export by zeros and
/// returns how many names were changed. The name keeps its length, so the module stays what
/// it was; see the module documentation for why nothing depends on the name.
pub(crate) fn normalize_markers(module: &mut [u8]) -> usize {
    let mut changed = 0;
    let mut position = 0;
    while let Some(found) = module[position..]
        .windows(MARKER_PREFIX.len())
        .position(|window| window == MARKER_PREFIX)
    {
        let start = position + found + MARKER_PREFIX.len();
        position = start;
        let Some(hash) = module.get_mut(start..start + MARKER_HASH_LENGTH) else {
            break;
        };
        let is_hash = hash
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte));
        if is_hash {
            hash.fill(b'0');
            changed += 1;
        }
    }
    changed
}

/// How a built file differs from the committed one; `None` when they are the same.
pub(crate) fn difference(name: &str, built: &[u8], committed: Option<&[u8]>) -> Option<String> {
    match committed {
        None => Some(format!("{name}: not in the committed bundle")),
        Some(committed) if committed == built => None,
        Some(committed) => {
            let first = built
                .iter()
                .zip(committed)
                .position(|(built, committed)| built != committed)
                .unwrap_or_else(|| built.len().min(committed.len()));
            Some(format!(
                "{name}: built {} bytes, committed {} bytes, first difference at byte {first}",
                built.len(),
                committed.len()
            ))
        }
    }
}

/// Runs the task. `check` compares instead of writing.
pub(crate) fn run(root: &Path, check: bool) -> Result<bool, String> {
    let workspace = Workspace::locate(root)?;
    let scratch = workspace.target_dir.join("ui-bundle");
    build(&workspace, &scratch)?;
    let assets = root.join(ASSETS);

    let mut differences = Vec::new();
    for name in GENERATED {
        let built_path = scratch.join(name);
        let built =
            fs::read(&built_path).map_err(|error| format!("{}: {error}", built_path.display()))?;
        let committed_path = assets.join(name);
        if check {
            let committed = fs::read(&committed_path).ok();
            differences.extend(difference(name, &built, committed.as_deref()));
        } else {
            fs::write(&committed_path, &built)
                .map_err(|error| format!("{}: {error}", committed_path.display()))?;
            eprintln!(
                "ui: wrote {} ({} bytes)",
                committed_path.display(),
                built.len()
            );
        }
    }
    if !check {
        return Ok(true);
    }
    if differences.is_empty() {
        eprintln!("ui: the committed bundle in {ASSETS} is what the sources build");
        return Ok(true);
    }
    eprintln!("ui: the committed bundle in {ASSETS} is not what the sources build:");
    for difference in &differences {
        eprintln!("  {difference}");
    }
    eprintln!("ui: run `cargo xtask ui` and commit the result");
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        GENERATED, difference, locked_wasm_bindgen, normalize_markers, remap_flags, tool_version,
    };

    #[test]
    fn the_hash_of_a_marker_name_is_made_the_same_on_every_machine() {
        let mut module = b"\x2a_WASM_SPLIT_MARKER_9a850d531534495eversion\x03\x03 other \
                           _WASM_SPLIT_MARKER_60ca729de25dcdad"
            .to_vec();
        let length = module.len();
        assert_eq!(normalize_markers(&mut module), 2);
        assert_eq!(
            module,
            b"\x2a_WASM_SPLIT_MARKER_0000000000000000version\x03\x03 other \
              _WASM_SPLIT_MARKER_0000000000000000"
        );
        assert_eq!(module.len(), length);
        // Done once, nothing is left to change in the name, and the module stays the same.
        let normalized = module.clone();
        normalize_markers(&mut module);
        assert_eq!(module, normalized);

        // What is not such a hash stays: another name, a name cut off at the end.
        for other in [
            &b"_WASM_SPLIT_MARKER_not-a-hash-at-all"[..],
            b"_WASM_SPLIT_MARKER_9a85",
            b"_WASM_SPLIT_MARKER_",
            b"",
        ] {
            let mut module = other.to_vec();
            assert_eq!(normalize_markers(&mut module), 0);
            assert_eq!(module, other);
        }
    }

    #[test]
    fn the_locked_version_is_read_from_the_lock_file() {
        let lock = "version = 4\n\n[[package]]\nname = \"wasm-bindgen-futures\"\nversion = \
                    \"0.4.1\"\n\n[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.100\"\n";
        assert_eq!(locked_wasm_bindgen(lock).as_deref(), Ok("0.2.100"));
        assert!(locked_wasm_bindgen("version = 4\n").is_err());
        assert!(locked_wasm_bindgen("not toml [").is_err());
    }

    #[test]
    fn the_workspace_lock_pins_the_version_the_manifest_names() {
        let root = crate::workspace_root();
        let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
        let locked = locked_wasm_bindgen(&lock).expect("the lock names wasm-bindgen");
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");
        assert!(
            manifest.contains(&format!("wasm-bindgen = \"={locked}\"")),
            "the workspace manifest must pin wasm-bindgen exactly to the locked {locked}: the \
             command that writes the bundle is installed in that version"
        );
    }

    #[test]
    fn the_tool_version_is_read_from_its_output() {
        assert_eq!(tool_version("wasm-bindgen 0.2.100\n"), Some("0.2.100"));
        assert_eq!(
            tool_version("wasm-bindgen 0.2.100 (abc 2026-01-01)"),
            Some("0.2.100")
        );
        assert_eq!(tool_version("something else 1.0"), None);
        assert_eq!(tool_version(""), None);
    }

    #[test]
    fn paths_of_the_machine_are_mapped_to_fixed_names() {
        let flags = remap_flags(
            Path::new("/home/someone/src/matter-rs"),
            Some(Path::new("/home/someone/.cargo")),
            None,
        );
        assert_eq!(
            flags,
            [
                "--remap-path-prefix=/home/someone/.cargo=/cargo",
                "--remap-path-prefix=/home/someone/src/matter-rs=/matter-rs",
            ]
        );
    }

    #[test]
    fn a_difference_names_the_file_and_where() {
        assert_eq!(difference("app.js", b"abc", Some(b"abc")), None);
        assert_eq!(
            difference("app.js", b"abd", Some(b"abc")).as_deref(),
            Some("app.js: built 3 bytes, committed 3 bytes, first difference at byte 2")
        );
        assert_eq!(
            difference("app.js", b"abcd", Some(b"abc")).as_deref(),
            Some("app.js: built 4 bytes, committed 3 bytes, first difference at byte 3")
        );
        assert_eq!(
            difference("app.js", b"abc", None).as_deref(),
            Some("app.js: not in the committed bundle")
        );
    }

    #[test]
    fn the_generated_files_are_committed() {
        let assets = crate::workspace_root().join(super::ASSETS);
        for name in GENERATED {
            let path = assets.join(name);
            assert!(
                path.is_file(),
                "{} is missing: the bundle is committed so that a fresh clone builds without \
                 the WebAssembly toolchain",
                path.display()
            );
        }
    }
}
