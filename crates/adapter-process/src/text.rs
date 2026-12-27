//! Text of a program on its way into a log line, a health report or an answer: cut to a
//! length and free of anything that could change what a terminal or a log reader shows.

/// What marks a text that was cut.
const CUT: char = '…';

/// `text` in at most `max` characters, a cut marked at its end. Letters, digits, ASCII
/// punctuation and the space stay as they are; every other character (control characters,
/// line ends, escape sequences, invisible and direction-changing characters) is written as
/// its code point, `\u{1b}`.
#[must_use]
pub fn excerpt(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut length = 0;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        let plain = character == ' ' || character.is_ascii_graphic() || character.is_alphanumeric();
        let width = if plain {
            1
        } else {
            character.escape_unicode().len()
        };
        // While more follows, room is kept for the mark of the cut.
        let room = width + usize::from(characters.peek().is_some());
        if length + room > max {
            if length < max {
                out.push(CUT);
            }
            return out;
        }
        if plain {
            out.push(character);
        } else {
            out.extend(character.escape_unicode());
        }
        length += width;
    }
    out
}

/// [`excerpt`] of bytes that need not be UTF-8: what is no text is shown as the replacement
/// character's code point.
#[cfg(feature = "role-bridge")]
#[must_use]
pub fn excerpt_bytes(bytes: &[u8], max: usize) -> String {
    // Never more than `max` characters are looked at, and a character has at most four bytes.
    let end = bytes.len().min(max.saturating_mul(4));
    let cut = end < bytes.len();
    let mut text = excerpt(&String::from_utf8_lossy(&bytes[..end]), max);
    if cut && !text.ends_with(CUT) {
        if text.chars().count() >= max {
            text.pop();
        }
        text.push(CUT);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::excerpt;

    #[test]
    fn plain_text_stays_and_long_text_is_cut() {
        assert_eq!(
            excerpt("Lampe im Büro, 20 °C?", 100),
            "Lampe im Büro, 20 \\u{b0}C?"
        );
        assert_eq!(excerpt("", 10), "");
        assert_eq!(excerpt("abcdefg", 6), "abcde…");
        assert_eq!(excerpt("abcdef", 6), "abcdef");
        assert_eq!(excerpt("abc", 0), "");
        assert_eq!(excerpt("abc", 1), "…");
    }

    #[test]
    fn nothing_that_steers_a_terminal_or_a_log_gets_through() {
        let hostile = "ok\nFAKE LINE\r\u{1b}[2J\u{0}\u{7f}\u{202e}reversed\u{feff}\t";
        let shown = excerpt(hostile, 500);
        assert!(shown.chars().all(|c| !c.is_control()), "{shown:?}");
        for hidden in ['\u{202e}', '\u{feff}', '\n', '\r', '\t'] {
            assert!(!shown.contains(hidden), "{shown:?}");
        }
        assert!(
            shown.starts_with("ok\\u{a}FAKE LINE\\u{d}\\u{1b}[2J"),
            "{shown}"
        );
    }

    #[test]
    fn an_escape_is_never_cut_in_half() {
        for max in 0..40 {
            let shown = excerpt("a\n\n\nb\u{1b}c", max);
            assert!(shown.chars().count() <= max, "{max}: {shown}");
            let body = shown.trim_end_matches('…');
            assert_eq!(
                body.matches("\\u{").count(),
                body.matches('}').count(),
                "{shown}"
            );
        }
    }

    #[cfg(feature = "role-bridge")]
    #[test]
    fn bytes_that_are_no_text_are_shown_all_the_same() {
        use super::excerpt_bytes;
        assert_eq!(excerpt_bytes(b"plain", 10), "plain");
        let shown = excerpt_bytes(b"a\xff\xfeb", 50);
        assert!(shown.starts_with('a') && shown.ends_with('b'), "{shown}");
        assert!(shown.contains("\\u{fffd}"), "{shown}");
        let long = [b'x'; 10_000];
        let shown = excerpt_bytes(&long, 20);
        assert_eq!(shown.chars().count(), 20);
        assert!(shown.ends_with('…'));
        // Cut by bytes at exactly the length that fits: the cut is still marked.
        let shown = excerpt_bytes(&[b'y'; 81], 20);
        assert_eq!(shown.chars().count(), 20);
        assert!(shown.ends_with('…'), "{shown}");
    }
}
