//! The few kinds of text the helper reads and writes, and what each may contain.

/// The longest version text the helper accepts.
pub const MAX_VERSION_LEN: usize = 64;

/// The length of a nonce as text: 16 bytes in lower-case hexadecimal digits.
pub const NONCE_LEN: usize = 32;

/// Whether `text` can be the version of a package: 1 to [`MAX_VERSION_LEN`] of the
/// characters a Debian version consists of, beginning with a digit.
#[must_use]
pub fn is_version(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_VERSION_LEN
        && text.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'~' | b':' | b'-')
        })
}

/// Whether `text` is a nonce: [`NONCE_LEN`] lower-case hexadecimal digits.
#[must_use]
pub fn is_nonce(text: &str) -> bool {
    text.len() == NONCE_LEN
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A nonce as text.
#[must_use]
pub fn nonce_text(bytes: [u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(NONCE_LEN);
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// `text` as a single line of printable ASCII of at most `max` characters: every other
/// character becomes `?`, and what is too long is cut. For texts of other programs that end
/// up in the journal, the status file or the log.
#[must_use]
pub fn one_line(text: &str, max: usize) -> String {
    text.trim()
        .chars()
        .take(max)
        .map(|character| {
            if character == ' ' || character.is_ascii_graphic() {
                character
            } else {
                '?'
            }
        })
        .collect()
}

/// The lines `key=value` of a small text file of ours, in their order. `None` when the
/// bytes are no ASCII text, a line has no `=`, or a key is empty. Empty lines are skipped.
#[must_use]
pub fn key_values(bytes: &[u8]) -> Option<Vec<(&str, &str)>> {
    if !bytes.is_ascii() {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut pairs = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        if key.is_empty() {
            return None;
        }
        pairs.push((key, value));
    }
    Some(pairs)
}

#[cfg(test)]
mod tests {
    use super::{is_nonce, is_version, key_values, nonce_text, one_line};

    #[test]
    fn a_version_is_what_a_package_can_have() {
        for good in ["0.0.38", "1.2.3~rc1", "1:2.0-1+b2"] {
            assert!(is_version(good), "{good}");
        }
        for bad in ["", "v1", "1.0 ", "1.0\n", "1/2", &"1".repeat(65), "1.0;rm"] {
            assert!(!is_version(bad), "{bad}");
        }
    }

    #[test]
    fn a_nonce_is_thirty_two_small_hex_digits() {
        let nonce = nonce_text([0xab; 16]);
        assert_eq!(nonce, "ab".repeat(16));
        assert!(is_nonce(&nonce));
        assert!(!is_nonce(&"AB".repeat(16)));
        assert!(!is_nonce("abc"));
    }

    #[test]
    fn a_foreign_text_becomes_one_printable_line() {
        assert_eq!(
            one_line("  dpkg: error\n\tnext\u{1b}[0m ", 40),
            "dpkg: error??next?[0m"
        );
        assert_eq!(one_line("abcdef", 3), "abc");
    }

    #[test]
    fn key_value_lines_are_split_at_the_first_equals_sign() {
        assert_eq!(
            key_values(b"a=1\n\nb=x=y\n"),
            Some(vec![("a", "1"), ("b", "x=y")])
        );
        assert_eq!(key_values(b"a\n"), None);
        assert_eq!(key_values(b"=1\n"), None);
        assert_eq!(key_values("a=\u{e4}\n".as_bytes()), None);
    }
}
