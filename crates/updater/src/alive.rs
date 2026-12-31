//! The sign of life of a new version.
//!
//! After an installation the helper waits for the service to say that it runs: a small text
//! file `alive` in the directory of the service, written once the service has loaded its
//! state and its node is up:
//!
//! ```text
//! nonce=000102030405060708090a0b0c0d0e0f
//! version=1.2.4
//! ```
//!
//! The nonce is the one the helper put into its status file for this attempt, so a file left
//! from an earlier update says nothing. The file is written by the service and so read like
//! everything of the service: as hostile bytes. A line the helper does not know is skipped.

use crate::text::{is_nonce, is_version, key_values};

/// The longest sign of life the helper reads.
pub const MAX_ALIVE_LEN: u64 = 512;

/// What a version says about itself when it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alive {
    /// The nonce of the attempt it answers.
    pub nonce: String,
    /// The version that runs.
    pub version: String,
}

impl Alive {
    /// The sign of life as the bytes of its file.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        format!("nonce={}\nversion={}\n", self.nonce, self.version).into_bytes()
    }

    /// Reads a sign of life. `None` for anything that is none: too long, no text, a nonce or
    /// a version that cannot be one, or one of them missing. When a line is repeated the
    /// first one counts.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() as u64 > MAX_ALIVE_LEN {
            return None;
        }
        let pairs = key_values(bytes)?;
        let value = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value)
        };
        let (nonce, version) = (value("nonce")?, value("version")?);
        (is_nonce(nonce) && is_version(version)).then(|| Self {
            nonce: nonce.to_owned(),
            version: version.to_owned(),
        })
    }

    /// Whether this is the answer to the attempt with `nonce` by the version `version`.
    #[must_use]
    pub fn answers(&self, nonce: &str, version: &str) -> bool {
        self.nonce == nonce && self.version == version
    }
}

#[cfg(test)]
mod tests {
    use super::Alive;

    const NONCE: &str = "000102030405060708090a0b0c0d0e0f";

    #[test]
    fn a_sign_of_life_reads_back_and_answers_only_its_own_attempt() {
        let alive = Alive {
            nonce: NONCE.to_owned(),
            version: "1.2.4".to_owned(),
        };
        assert_eq!(Alive::parse(&alive.to_bytes()), Some(alive.clone()));
        assert!(alive.answers(NONCE, "1.2.4"));
        assert!(!alive.answers(NONCE, "1.2.3"));
        assert!(!alive.answers(&"0".repeat(32), "1.2.4"));
    }

    #[test]
    fn unknown_lines_are_skipped_and_anything_else_is_refused() {
        let text = format!(
            "since=12\nnonce={NONCE}\nversion=1.2.4\nnonce={}\n",
            "f".repeat(32)
        );
        assert_eq!(
            Alive::parse(text.as_bytes()).map(|alive| alive.nonce),
            Some(NONCE.to_owned())
        );
        for bad in [
            String::new(),
            format!("nonce={NONCE}\n"),
            "version=1.2.4\n".to_owned(),
            format!("nonce={NONCE}\nversion=../x\n"),
            "nonce=xyz\nversion=1.2.4\n".to_owned(),
            format!("nonce={NONCE}\nversion=1.2.4\n{}", "a=b\n".repeat(200)),
            format!("nonce={NONCE}\nversion\n"),
        ] {
            assert_eq!(Alive::parse(bad.as_bytes()), None, "{bad:?}");
        }
        assert_eq!(Alive::parse(&[0xff, 0xfe]), None);
    }
}
