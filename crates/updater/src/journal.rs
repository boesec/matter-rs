//! The journal: what the helper is in the middle of, so that it can go on after a power
//! loss.
//!
//! A small text file in the helper's own directory, which only root can write:
//!
//! ```text
//! matter-rs-update journal 1
//! phase=installing
//! nonce=000102030405060708090a0b0c0d0e0f
//! from=1.2.3
//! to=1.2.4
//! end
//! ```
//!
//! and, once the helper goes back, a line `reason=` with the name of what failed before the
//! last line. The reader is strict: a journal it does not understand, or one without its
//! last line, is not guessed at.

use std::fmt;

use crate::text::{is_nonce, is_version, key_values, one_line};

/// The first line of a journal.
const HEADER: &str = "matter-rs-update journal 1";

/// The last line of a journal: a file that was cut off does not have it.
const FOOTER: &[u8] = b"end\n";

/// The longest journal the helper reads.
pub const MAX_JOURNAL_LEN: usize = 1024;

/// The longest reason a journal holds.
pub const MAX_REASON_LEN: usize = 200;

/// How far an update has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The image is copied and verified; nothing else has happened.
    Staged,
    /// The package is cut out of the image and the way back is built.
    Prepared,
    /// The package manager is installing the new version, or is about to.
    Installing,
    /// The new version is installed and is being watched.
    Watching,
    /// The new version stays; only tidying up is left.
    Committed,
    /// The version before is being installed again, or is about to be.
    RollingBack,
    /// The version before is installed again; only tidying up is left.
    RolledBack,
}

impl Phase {
    /// Every phase, in the order an update passes them.
    pub const ALL: [Self; 7] = [
        Self::Staged,
        Self::Prepared,
        Self::Installing,
        Self::Watching,
        Self::Committed,
        Self::RollingBack,
        Self::RolledBack,
    ];

    /// The name of the phase in the journal and the status file.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Prepared => "prepared",
            Self::Installing => "installing",
            Self::Watching => "watching",
            Self::Committed => "committed",
            Self::RollingBack => "rolling-back",
            Self::RolledBack => "rolled-back",
        }
    }

    /// The phase with that name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|phase| phase.name() == name)
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The journal of one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Journal {
    /// How far the update has come.
    pub phase: Phase,
    /// The nonce of this attempt: the new version repeats it in its sign of life.
    pub nonce: String,
    /// The version that was installed when the update began.
    pub from: String,
    /// The version of the image.
    pub to: String,
    /// Why the helper goes back; only from [`Phase::RollingBack`] on.
    pub reason: Option<String>,
}

impl Journal {
    /// The journal as the bytes of its file.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut text = format!(
            "{HEADER}\nphase={}\nnonce={}\nfrom={}\nto={}\n",
            self.phase, self.nonce, self.from, self.to
        );
        if let Some(reason) = &self.reason {
            text.push_str("reason=");
            text.push_str(&one_line(reason, MAX_REASON_LEN));
            text.push('\n');
        }
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice(FOOTER);
        bytes
    }

    /// Reads a journal. `None` for anything that is not exactly a journal of this format:
    /// too long, another first line, a missing, repeated or unknown line, a value that
    /// cannot be one.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_JOURNAL_LEN {
            return None;
        }
        let rest = bytes
            .strip_prefix(HEADER.as_bytes())?
            .strip_prefix(b"\n")?
            .strip_suffix(FOOTER)?;
        if !rest.is_empty() && !rest.ends_with(b"\n") {
            return None;
        }
        let (mut phase, mut nonce, mut from, mut to, mut reason) = (None, None, None, None, None);
        for (key, value) in key_values(rest)? {
            let slot = match key {
                "phase" => &mut phase,
                "nonce" => &mut nonce,
                "from" => &mut from,
                "to" => &mut to,
                "reason" => &mut reason,
                _ => return None,
            };
            if slot.replace(value).is_some() {
                return None;
            }
        }
        let (nonce, from, to) = (nonce?, from?, to?);
        if !is_nonce(nonce) || !is_version(from) || !is_version(to) {
            return None;
        }
        if reason.is_some_and(|reason| {
            reason.len() > MAX_REASON_LEN || one_line(reason, MAX_REASON_LEN) != reason
        }) {
            return None;
        }
        Some(Self {
            phase: Phase::from_name(phase?)?,
            nonce: nonce.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
            reason: reason.map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Journal, MAX_JOURNAL_LEN, Phase};

    fn journal() -> Journal {
        Journal {
            phase: Phase::Installing,
            nonce: "000102030405060708090a0b0c0d0e0f".to_owned(),
            from: "1.2.3".to_owned(),
            to: "1.2.4".to_owned(),
            reason: None,
        }
    }

    #[test]
    fn a_journal_reads_back_as_it_was_written_in_every_phase() {
        for phase in Phase::ALL {
            for reason in [None, Some("did not start".to_owned())] {
                let written = Journal {
                    phase,
                    reason,
                    ..journal()
                };
                assert_eq!(Journal::parse(&written.to_bytes()), Some(written));
            }
        }
    }

    #[test]
    fn the_file_is_the_documented_text() {
        assert_eq!(
            String::from_utf8(journal().to_bytes()).expect("text"),
            "matter-rs-update journal 1\nphase=installing\n\
             nonce=000102030405060708090a0b0c0d0e0f\nfrom=1.2.3\nto=1.2.4\nend\n"
        );
    }

    #[test]
    fn a_reason_of_another_program_is_written_as_one_line() {
        let written = Journal {
            reason: Some("dpkg: error\nphase=committed".to_owned()),
            ..journal()
        };
        let read = Journal::parse(&written.to_bytes()).expect("a journal");
        assert_eq!(read.phase, Phase::Installing);
        assert_eq!(read.reason.as_deref(), Some("dpkg: error?phase=committed"));
    }

    #[test]
    fn anything_else_is_no_journal() {
        let good = String::from_utf8(journal().to_bytes()).expect("text");
        let cases = [
            String::new(),
            good.replace("journal 1", "journal 2"),
            good.replace("phase=installing", "phase=flying"),
            good.replace("phase=installing\n", ""),
            good.replace("from=1.2.3", "from=../../etc"),
            good.replace("to=1.2.4", "to="),
            good.replace("nonce=00", "nonce=0g"),
            good.replace("end\n", "phase=committed\nend\n"),
            good.replace("end\n", "other=1\nend\n"),
            good.replace("end\n", "reason=\u{1b}[0m\nend\n"),
            good.replace("end\n", &format!("reason={}\nend\n", "x".repeat(201))),
            good.replace("end\n", ""),
            good.replace("to=1.2.4\nend\n", "to=1.2.4end\n"),
            format!("{good}end\n"),
            good.replace('\n', "\r\n"),
            format!("{good}{}", "\n".repeat(MAX_JOURNAL_LEN)),
        ];
        for case in cases {
            assert_eq!(Journal::parse(case.as_bytes()), None, "{case:?}");
        }
        // A journal that was cut off anywhere is no journal.
        for cut in 0..good.len() {
            assert_eq!(
                Journal::parse(&good.as_bytes()[..cut]),
                None,
                "cut at {cut}"
            );
        }
    }
}
