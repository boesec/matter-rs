//! The software version number of a release.

/// The number Matter compares for the release `version` (`1.2.3`, with or without a
/// pre-release or build suffix after `-`, `~` or `+`): the major version in millions, the
/// minor version in thousands, the patch version, and one more, so that it is never 0. A
/// pre-release has the number of the release it leads to.
///
/// This is the rule the service announces its own version with; an image whose number
/// followed another rule would never compare correctly. `None` for a text that is no such
/// version or whose parts do not fit (major below 4000, minor below 1000, patch below 999).
#[must_use]
pub const fn software_version_of(version: &str) -> Option<u32> {
    let bytes = version.as_bytes();
    // Major, minor and patch: digits only, at most four each, with a dot between them.
    let mut parts = [0_u32; 3];
    let mut part = 0;
    let mut digits = 0;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte.is_ascii_digit() {
            if digits == 4 {
                return None;
            }
            parts[part] = parts[part] * 10 + (byte - b'0') as u32;
            digits += 1;
        } else if byte == b'.' {
            if digits == 0 || part == 2 {
                return None;
            }
            part += 1;
            digits = 0;
        } else if matches!(byte, b'-' | b'~' | b'+') {
            // A pre-release or build suffix: the release ends here.
            break;
        } else {
            return None;
        }
        at += 1;
    }
    let [major, minor, patch] = parts;
    if part != 2 || digits == 0 || major >= 4_000 || minor >= 1_000 || patch >= 999 {
        return None;
    }
    Some(major * 1_000_000 + minor * 1_000 + patch + 1)
}

/// The version of the package that carries the release `version`: the same text, except
/// that the `-` before a pre-release suffix is the package manager's `~`, so that
/// `1.2.3~rc1` sorts before `1.2.3`. This is the text the package is built with, the one a
/// manifest states, and the one a running service names itself with to the update helper.
#[must_use]
pub fn package_version_of(version: &str) -> String {
    version.replacen('-', "~", 1)
}

#[cfg(test)]
mod tests {
    use super::{package_version_of, software_version_of};

    #[test]
    fn a_package_spells_a_pre_release_with_a_tilde() {
        assert_eq!(package_version_of("1.2.3"), "1.2.3");
        assert_eq!(package_version_of("1.2.3-rc1"), "1.2.3~rc1");
        // Only the first: what follows belongs to the suffix.
        assert_eq!(package_version_of("1.2.3-rc1-2"), "1.2.3~rc1-2");
        // Both spellings are the same release to Matter.
        assert_eq!(
            software_version_of(&package_version_of("1.2.3-rc1")),
            software_version_of("1.2.3-rc1")
        );
    }

    #[test]
    fn the_number_rises_with_the_release_and_is_never_zero() {
        assert_eq!(software_version_of("0.0.0"), Some(1));
        assert_eq!(software_version_of("0.0.38"), Some(39));
        assert_eq!(software_version_of("0.1.0"), Some(1_001));
        assert_eq!(software_version_of("1.2.3"), Some(1_002_004));
        assert_eq!(software_version_of("3999.999.998"), Some(3_999_999_999));
        let releases = [
            "0.0.0", "0.0.1", "0.0.998", "0.1.0", "0.999.0", "1.0.0", "2.5.7",
        ];
        let numbers: Vec<u32> = releases
            .iter()
            .map(|release| software_version_of(release).expect("a release"))
            .collect();
        assert!(
            numbers.windows(2).all(|pair| pair[0] < pair[1]),
            "{numbers:?}"
        );
    }

    #[test]
    fn a_pre_release_has_the_number_of_its_release() {
        for version in ["1.2.3-rc1", "1.2.3~rc1", "1.2.3+build.5", "1.2.3-rc1+x"] {
            assert_eq!(software_version_of(version), Some(1_002_004), "{version}");
        }
    }

    #[test]
    fn what_is_no_version_has_no_number() {
        for version in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "a.b.c",
            "1.2.x",
            "-1.2.3",
            "1..3",
            "4000.0.0",
            "0.1000.0",
            "0.0.999",
            "1.2.3 ",
            " 1.2.3",
            "+1.2.3",
            "1.2.00003",
            "1.2.\u{663}",
        ] {
            assert_eq!(software_version_of(version), None, "{version:?}");
        }
    }
}
