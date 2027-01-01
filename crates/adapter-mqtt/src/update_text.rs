//! What the two `update` items have in common, the one of a node's firmware and the one of
//! the service itself: the version a `set` message names, and a failure in words that hold no
//! address.

use std::net::{IpAddr, SocketAddr};

use serde_json::Value as Json;

use crate::payload;

/// The longest `failure` of an update in characters: what Home Assistant shows of a release
/// summary (<https://developers.home-assistant.io/docs/core/entity/update/>).
pub(crate) const FAILURE_MAX: usize = 255;

/// A text that may come from a device, a ledger or a file as one line of at most `max`
/// characters: without control and direction characters, and with `[removed]` for every
/// word that is an address or a path.
pub(crate) fn plain_text(text: &str, max: usize) -> String {
    let visible: String = text
        .chars()
        .map(|c| match c {
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let line = visible
        .split_whitespace()
        .map(|word| {
            if !is_address(word) {
                word
            } else if word.ends_with(':') {
                "[removed]:"
            } else {
                "[removed]"
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Whether a word names a place: a URL or a path, something with an `@`, an IP address or a
/// host with a port.
fn is_address(word: &str) -> bool {
    if word.contains(['/', '\\', '@']) {
        return true;
    }
    let core = word.trim_matches(|c: char| "()<>{},;.\"'`".contains(c));
    let core = core
        .strip_suffix(':')
        .filter(|c| !c.ends_with(':'))
        .unwrap_or(core);
    let bare = core.trim_start_matches('[').trim_end_matches(']');
    let unzoned = bare.split('%').next().unwrap_or_default();
    unzoned.parse::<IpAddr>().is_ok()
        || core.parse::<SocketAddr>().is_ok()
        || core.rsplit_once(':').is_some_and(|(host, port)| {
            host.contains('.') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The version a `set` message asks to have installed: its number, plain or as
/// `{"val": ...}`, as a number or as its decimal digits.
///
/// Nothing is rounded, clamped or guessed: a payload that is not exactly the number of a
/// version names none, and there is no word for "the newest".
///
/// # Errors
///
/// Why the payload names no version; the reason never repeats the payload.
pub fn version_of(bytes: &[u8]) -> Result<u32, &'static str> {
    const NO_NUMBER: &str = "the payload is not the number of a version";
    let json = payload::parse(bytes)
        .map(payload::unwrap_val)
        .ok_or("the payload is empty")?;
    match &json {
        Json::Number(number) => number.as_u64(),
        Json::String(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    }
    .and_then(|number| u32::try_from(number).ok())
    .ok_or(NO_NUMBER)
}
