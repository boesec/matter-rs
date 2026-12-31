//! Reading what `dpkg` and `systemctl` print. Their output is not ours: every reader here
//! takes any text and says what it found in it, or that it found nothing.

use crate::system::{InstallOutcome, PackageFields, PackageState, Service};
use crate::text::{MAX_VERSION_LEN, is_version, one_line};

/// The most versions the list of failed versions holds; the oldest goes first.
pub const MAX_FAILED: usize = 32;

/// How much of what a program printed is kept for a person.
const MAX_SAID: usize = 300;

/// How a run of `dpkg --install` ended, from its exit status and what it wrote to its
/// error stream (with the locale `C`).
///
/// `dpkg` ends with status 2 for every fatal error. A lock held by another program is the
/// one of them after which nothing was changed and trying again later is right; it is told
/// from the others by the message.
#[must_use]
pub fn install_outcome(status: Option<i32>, stderr: &str) -> InstallOutcome {
    match status {
        Some(0) => InstallOutcome::Done,
        Some(2) if says_locked(stderr) => InstallOutcome::Busy,
        Some(code) => InstallOutcome::Failed(format!(
            "dpkg ended with status {code}: {}",
            last_line(stderr)
        )),
        None => InstallOutcome::Failed(format!("dpkg was killed: {}", last_line(stderr))),
    }
}

/// Whether `dpkg` says that another process holds one of its locks. Its messages, over the
/// versions: "dpkg frontend lock was locked by another process with pid 42", "dpkg database
/// lock was locked by /usr/bin/apt process with pid 42", "dpkg status database is locked by
/// another process".
fn says_locked(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.starts_with("dpkg: error:")
            && ((line.contains(" lock ") && line.contains(" locked by "))
                || line.contains(" is locked by another process"))
    })
}

/// The last line of `text` that says something, as one printable line.
#[must_use]
pub fn last_line(text: &str) -> String {
    one_line(
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(""),
        MAX_SAID,
    )
}

/// The state of a package from the output of
/// `dpkg-query -W -f '${db:Status-Abbrev}\t${Version}\t${Architecture}\n'`, with its
/// architecture when it is installed.
#[must_use]
pub fn package_state(output: &str) -> (PackageState, Option<&str>) {
    let mut lines = output.lines();
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return (PackageState::Unfinished, None);
    };
    let mut fields = line.split('\t');
    let (Some(abbrev), Some(version), Some(architecture), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return (PackageState::Unfinished, None);
    };
    // Wanted `i`nstalled, state `i`nstalled, and no error flag after them.
    if abbrev.trim_end() == "ii" && is_version(version) {
        (
            PackageState::Installed(version.to_owned()),
            Some(architecture),
        )
    } else {
        (PackageState::Unfinished, None)
    }
}

/// The fields `Package`, `Version` and `Architecture` from the output of `dpkg-deb -f`.
#[must_use]
pub fn package_fields(output: &str) -> Option<PackageFields> {
    let field = |name: &str| {
        let mut found = output
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim);
        match (found.next(), found.next()) {
            (Some(value), None) if !value.is_empty() && value.len() <= MAX_VERSION_LEN => {
                Some(value.to_owned())
            }
            _ => None,
        }
    };
    Some(PackageFields {
        package: field("Package")?,
        version: field("Version")?,
        architecture: field("Architecture")?,
    })
}

/// The state of a unit from the output of `systemctl show -p ActiveState -p MainPID`.
#[must_use]
pub fn service(output: &str) -> Service {
    let value = |name: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    Service {
        active: value("ActiveState") == Some("active"),
        main_pid: value("MainPID")
            .and_then(|pid| pid.parse().ok())
            .unwrap_or(0),
    }
}

/// The programs a unit starts, from the output of `systemctl show -p ExecStart`: the `path=`
/// of every command.
#[must_use]
pub fn exec_start_paths(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("ExecStart="))
        .filter_map(|command| {
            let rest = command.split_once("path=")?.1;
            Some(rest.split_once(" ;").map_or(rest, |(path, _)| path).trim())
        })
        .collect()
}

/// The paths of a package from the output of `dpkg-query -L`. `None` when a line is no
/// absolute path, as the lines about diversions are: such a package is not rebuilt.
#[must_use]
pub fn listed_paths(output: &str) -> Option<Vec<&str>> {
    output
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            (line.starts_with('/') && !line.split('/').any(|part| part == ".." || part == "."))
                .then_some(line)
                .or((line == "/.").then_some("/"))
        })
        .collect()
}

/// Where a path of an installed package may be missing: the places that minimal systems
/// keep the package manager from installing at all (`path-exclude` in the configuration of
/// `dpkg`, as container and cloud images of Debian and Ubuntu have it). The package manager
/// still lists such a path. Nothing there is needed to run.
const MAY_BE_MISSING: [&str; 4] = [
    "/usr/share/doc/",
    "/usr/share/man/",
    "/usr/share/locale/",
    "/usr/share/lintian/",
];

/// Whether `path`, listed for an installed package but not on the system, may be left out
/// of a package built from the installed files: only below the directories of
/// documentation, manual pages, translations and lintian overrides, and only when the path
/// does not leave them again.
#[must_use]
pub fn may_be_missing(path: &str) -> bool {
    MAY_BE_MISSING.iter().any(|place| path.starts_with(place))
        && !path.split('/').any(|part| part == ".." || part == ".")
}

/// The versions in the list of failed versions. A line that is no version is skipped; the
/// file is the helper's own, but nothing depends on every line of it being right.
#[must_use]
pub fn failed_versions(bytes: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = Vec::new();
    for line in text.lines().filter(|line| is_version(line)) {
        if !versions.iter().any(|version| version == line) {
            versions.push(line.to_owned());
        }
    }
    let surplus = versions.len().saturating_sub(MAX_FAILED);
    versions.split_off(surplus)
}

/// The list of failed versions as the bytes of its file.
#[must_use]
pub fn failed_bytes(versions: &[String]) -> Vec<u8> {
    let mut text = String::new();
    for version in versions {
        text.push_str(version);
        text.push('\n');
    }
    text.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_FAILED, exec_start_paths, failed_bytes, failed_versions, install_outcome, listed_paths,
        package_fields, package_state, service,
    };
    use crate::system::{InstallOutcome, PackageState};

    #[test]
    fn a_held_lock_is_busy_and_every_other_failure_is_a_failure() {
        assert_eq!(install_outcome(Some(0), "anything"), InstallOutcome::Done);
        for locked in [
            "dpkg: error: dpkg frontend lock was locked by another process with pid 42\n\
             Note: removing the lock file is always wrong\n",
            "dpkg: error: dpkg database lock was locked by another process with pid 42\n",
            "dpkg: error: dpkg frontend lock was locked by /usr/bin/perl process with pid 507\n\
             Note: removing the lock file is always wrong, can damage the locked area\n\
             and the entire system. See <https://wiki.debian.org/Teams/Dpkg/FAQ#db-lock>.\n",
            "dpkg: error: dpkg status database is locked by another process\n",
        ] {
            assert_eq!(
                install_outcome(Some(2), locked),
                InstallOutcome::Busy,
                "{locked}"
            );
        }
        // The same words with another status, or not said by dpkg itself, are no lock.
        let other = "dpkg: error: dpkg frontend lock was locked by another process with pid 42\n";
        assert!(matches!(
            install_outcome(Some(1), other),
            InstallOutcome::Failed(_)
        ));
        assert!(matches!(
            install_outcome(Some(2), "postinst: the lock is locked by another process\n"),
            InstallOutcome::Failed(_)
        ));
        assert_eq!(
            install_outcome(Some(1), "first\ndpkg: error processing package\n\n"),
            InstallOutcome::Failed(
                "dpkg ended with status 1: dpkg: error processing package".to_owned()
            )
        );
        assert!(matches!(
            install_outcome(None, ""),
            InstallOutcome::Failed(_)
        ));
    }

    #[test]
    fn only_a_fully_installed_package_counts_as_installed() {
        assert_eq!(
            package_state("ii \t1.2.3\tamd64\n"),
            (PackageState::Installed("1.2.3".to_owned()), Some("amd64"))
        );
        for unfinished in [
            "",
            "iF \t1.2.4\tamd64\n",
            "iU \t1.2.4\tamd64\n",
            "iHR\t1.2.4\tamd64\n",
            "rc \t1.2.3\tamd64\n",
            "un \t\t\n",
            "iiR\t1.2.3\tamd64\n",
            "ii \t1.2.3\n",
            "ii \t1.2.3\tamd64\textra\n",
            "ii \t1.2.3\tamd64\nii \t1.2.3\tarm64\n",
            "ii \t$(reboot)\tamd64\n",
        ] {
            assert_eq!(
                package_state(unfinished).0,
                PackageState::Unfinished,
                "{unfinished:?}"
            );
        }
    }

    #[test]
    fn the_fields_of_a_package_are_read_once_each() {
        let fields = package_fields("Package: matter-rs\nVersion: 1.2.4\nArchitecture: amd64\n")
            .expect("fields");
        assert_eq!(
            (
                fields.package.as_str(),
                fields.version.as_str(),
                fields.architecture.as_str()
            ),
            ("matter-rs", "1.2.4", "amd64")
        );
        assert_eq!(package_fields("Package: matter-rs\nVersion: 1.2.4\n"), None);
        assert_eq!(
            package_fields("Package: matter-rs\nVersion: 1.2.4\nVersion: 9\nArchitecture: amd64\n"),
            None
        );
        assert_eq!(
            package_fields("Package:\nVersion: 1\nArchitecture: amd64\n"),
            None
        );
    }

    #[test]
    fn the_state_of_the_service_is_read_from_systemctl() {
        let state = service("MainPID=4711\nActiveState=active\n");
        assert!(state.active);
        assert_eq!(state.main_pid, 4711);
        for other in [
            "ActiveState=activating\nMainPID=1\n",
            "ActiveState=failed\n",
            "",
            "x",
        ] {
            assert!(!service(other).active, "{other:?}");
        }
        assert_eq!(service("ActiveState=active\nMainPID=many\n").main_pid, 0);
    }

    #[test]
    fn the_program_of_a_unit_is_found_in_its_exec_start() {
        let shown = "ExecStart={ path=/usr/bin/matter-rs ; argv[]=/usr/bin/matter-rs run \
                     --config /etc/matter-rs/config.toml ; ignore_errors=no ; \
                     start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n";
        assert_eq!(exec_start_paths(shown), vec!["/usr/bin/matter-rs"]);
        let two = format!("{shown}ExecStart={{ path=/opt/other ; argv[]=/opt/other }}\n");
        assert_eq!(
            exec_start_paths(&two),
            vec!["/usr/bin/matter-rs", "/opt/other"]
        );
        assert!(exec_start_paths("ExecStart=\n").is_empty());
    }

    #[test]
    fn the_paths_of_a_package_are_absolute_or_the_list_is_refused() {
        assert_eq!(
            listed_paths("/.\n/usr\n/usr/bin\n/usr/bin/matter-rs\n\n"),
            Some(vec!["/", "/usr", "/usr/bin", "/usr/bin/matter-rs"])
        );
        assert_eq!(
            listed_paths("/usr\npackage diverts others to: /usr/bin/x\n"),
            None
        );
        assert_eq!(listed_paths("/usr/../etc/shadow\n"), None);
        assert_eq!(listed_paths("usr/bin\n"), None);
    }

    #[test]
    fn only_documentation_may_be_missing_from_an_installed_package() {
        for path in [
            "/usr/share/doc/matter-rs",
            "/usr/share/doc/matter-rs/README.md",
            "/usr/share/man/man1/matter-rs.1.gz",
            "/usr/share/locale/de/LC_MESSAGES/matter-rs.mo",
            "/usr/share/lintian/overrides/matter-rs",
        ] {
            assert!(super::may_be_missing(path), "{path}");
        }
        for path in [
            "/usr/bin/matter-rs",
            "/usr/share/doc",
            "/usr/share/docs/matter-rs",
            "/usr/share/matter-rs/file",
            "/usr/share/doc/../../bin/matter-rs",
            "/usr/share/doc/./x",
            "usr/share/doc/matter-rs",
            "/lib/systemd/system/matter-rs.service",
            "/etc/matter-rs/config.toml",
            "",
        ] {
            assert!(!super::may_be_missing(path), "{path}");
        }
    }

    #[test]
    fn the_list_of_failed_versions_keeps_versions_only_and_stays_short() {
        assert_eq!(
            failed_versions(b"1.2.4\n\nnot a version\n1.2.4\n1.2.5\n"),
            vec!["1.2.4".to_owned(), "1.2.5".to_owned()]
        );
        assert!(failed_versions(&[0xff]).is_empty());
        let many: Vec<String> = (0..40).map(|patch| format!("1.0.{patch}")).collect();
        let kept = failed_versions(&failed_bytes(&many));
        assert_eq!(kept.len(), MAX_FAILED);
        assert_eq!(kept.last().map(String::as_str), Some("1.0.39"));
        assert_eq!(kept.first().map(String::as_str), Some("1.0.8"));
    }
}
