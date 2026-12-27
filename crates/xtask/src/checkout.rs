//! The checkout a task works on, and what it is: the tree is found from the current directory
//! when the task runs, never from where this program was compiled. With a target directory that
//! several checkouts share, the program that `cargo run` starts may have been built from another
//! one.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

/// Where this crate lies in a checkout; it is what tells a checkout of this project from any
/// other directory.
const MARKER: &str = "crates/xtask/Cargo.toml";

/// Variables that point git at another repository than the one of the directory it is asked
/// about, as a hook sets them.
const GIT_REDIRECTS: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

/// The root of the checkout that `directory` is in: the nearest of it and its parents that holds
/// this crate. Nested cargo workspaces, such as the fuzz targets, belong to their checkout.
pub(crate) fn root_of(directory: &Path) -> Result<PathBuf, String> {
    directory
        .ancestors()
        .find(|candidate| is_checkout(candidate))
        .map(Path::to_owned)
        .ok_or_else(|| {
            format!(
                "{} is not inside a checkout of this project (neither it nor a parent directory \
                 has this project's {MARKER}); run `cargo xtask` in the checkout to work on",
                directory.display()
            )
        })
}

/// [`root_of`] the current directory.
pub(crate) fn current_root() -> Result<PathBuf, String> {
    let directory = std::env::current_dir()
        .map_err(|error| format!("reading the current directory: {error}"))?;
    root_of(&directory)
}

fn is_checkout(directory: &Path) -> bool {
    fs::read_to_string(directory.join(MARKER))
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|manifest| {
            manifest
                .get("package")?
                .get("name")?
                .as_str()
                .map(|name| name == env!("CARGO_PKG_NAME"))
        })
        .unwrap_or(false)
}

/// The tree a measurement was made of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Source {
    /// The root of the checkout.
    pub(crate) path: String,
    /// The commit checked out; absent when it cannot be told (no git, or no repository).
    #[serde(default)]
    pub(crate) commit: Option<String>,
    /// Whether the tree differs from that commit; absent when it cannot be told.
    #[serde(default)]
    pub(crate) uncommitted_changes: Option<bool>,
}

impl Source {
    /// What the checkout at `root` is, as git says.
    pub(crate) fn of(root: &Path) -> Self {
        Self::with_git(root, OsStr::new("git"))
    }

    /// [`Source::of`] with the git program to ask.
    fn with_git(root: &Path, git: &OsStr) -> Self {
        // A tree without its own `.git` (a source archive) may lie inside some other
        // repository, whose commit says nothing about these files.
        let commit = root
            .join(".git")
            .exists()
            .then(|| ask(root, git, &["rev-parse", "--verify", "HEAD"]))
            .flatten()
            .filter(|commit| !commit.is_empty());
        let uncommitted_changes = commit.as_ref().and_then(|_| {
            ask(
                root,
                git,
                &["status", "--porcelain", "--untracked-files=normal"],
            )
            .map(|status| !status.is_empty())
        });
        Self {
            path: root.display().to_string(),
            commit,
            uncommitted_changes,
        }
    }

    /// The tree in words, for the report and the log.
    pub(crate) fn describe(&self) -> String {
        let commit = match (&self.commit, self.uncommitted_changes) {
            (None, _) => String::from("commit unknown"),
            (Some(commit), Some(false)) => format!("commit `{commit}`"),
            (Some(commit), Some(true)) => {
                format!("commit `{commit}` with uncommitted changes")
            }
            (Some(commit), None) => {
                format!("commit `{commit}`, uncommitted changes unknown")
            }
        };
        format!("`{}`, {commit}", self.path)
    }
}

/// The trimmed output of a git command in `root`; `None` when it cannot be run or fails.
fn ask(root: &Path, git: &OsStr, args: &[&str]) -> Option<String> {
    let mut command = Command::new(git);
    command
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(root);
    for variable in GIT_REDIRECTS {
        command.env_remove(variable);
    }
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{GIT_REDIRECTS, Source, root_of};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "matter-rs-xtask-checkout-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(root)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args);
        for variable in GIT_REDIRECTS {
            command.env_remove(variable);
        }
        let output = command.output().expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn repository(root: &Path) -> String {
        git(root, &["init", "--quiet"]);
        fs::write(root.join("tracked"), "one\n").expect("a file");
        git(root, &["add", "tracked"]);
        git(root, &["commit", "--quiet", "--no-verify", "-m", "one"]);
        git(root, &["rev-parse", "HEAD"])
    }

    fn make_checkout(root: &Path, package: &str) {
        let manifest = root.join("crates/xtask");
        fs::create_dir_all(&manifest).expect("directories");
        fs::write(
            manifest.join("Cargo.toml"),
            format!("[package]\nname = \"{package}\"\n"),
        )
        .expect("the manifest");
    }

    #[test]
    fn the_root_is_found_from_any_directory_of_the_checkout() {
        let dir = scratch("root");
        make_checkout(&dir, env!("CARGO_PKG_NAME"));
        let deep = dir.join("crates/other/fuzz/fuzz_targets");
        fs::create_dir_all(&deep).expect("directories");
        for start in [&dir, &deep, &dir.join("crates/xtask")] {
            assert_eq!(root_of(start).as_ref(), Ok(&dir), "{}", start.display());
        }
        fs::remove_dir_all(&dir).expect("removes the scratch directory");
    }

    #[test]
    fn a_directory_of_something_else_is_refused() {
        let dir = scratch("foreign");
        make_checkout(&dir, "another-xtask");
        let error = root_of(&dir).expect_err("not this project");
        assert!(error.contains("is not inside a checkout"), "{error}");
        fs::remove_dir_all(&dir).expect("removes the scratch directory");
    }

    #[test]
    fn the_commit_is_named_and_changes_are_marked() {
        let dir = scratch("commit");
        let head = repository(&dir);
        let source = Source::of(&dir);
        assert_eq!(source.path, dir.display().to_string());
        assert_eq!(source.commit.as_deref(), Some(head.as_str()));
        assert_eq!(source.uncommitted_changes, Some(false));
        assert_eq!(
            source.describe(),
            format!("`{}`, commit `{head}`", dir.display())
        );

        fs::write(dir.join("untracked"), "new\n").expect("a file");
        assert_eq!(Source::of(&dir).uncommitted_changes, Some(true));
        fs::remove_file(dir.join("untracked")).expect("removed");

        fs::write(dir.join("tracked"), "two\n").expect("a file");
        let changed = Source::of(&dir);
        assert_eq!(changed.uncommitted_changes, Some(true));
        assert!(
            changed.describe().ends_with("with uncommitted changes"),
            "{}",
            changed.describe()
        );
        fs::remove_dir_all(&dir).expect("removes the scratch directory");
    }

    #[test]
    fn without_git_or_a_repository_the_commit_is_unknown() {
        let dir = scratch("unknown");
        repository(&dir);
        let without_git = Source::with_git(&dir, OsStr::new("matter-rs-xtask-no-such-git"));
        assert_eq!(without_git.commit, None);
        assert_eq!(without_git.uncommitted_changes, None);
        assert!(without_git.describe().ends_with("commit unknown"));

        // A source archive unpacked inside some other repository does not take its commit.
        let archive = dir.join("archive");
        fs::create_dir_all(&archive).expect("a directory");
        assert_eq!(Source::of(&archive).commit, None);
        fs::remove_dir_all(&dir).expect("removes the scratch directory");
    }
}
