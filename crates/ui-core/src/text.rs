//! Words for states and times.

use crate::api::{Device, DevicePart, Health, Node, ReloadReport};

/// How good a state is, for the colour of its badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// As it should be.
    Good,
    /// Working, with a reservation, or on its way.
    Warning,
    /// Not working.
    Bad,
    /// Not known, or neither good nor bad.
    Neutral,
}

impl Tone {
    /// The CSS class of the tone.
    #[must_use]
    pub const fn class(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Warning => "warning",
            Self::Bad => "bad",
            Self::Neutral => "neutral",
        }
    }
}

/// The kind of a part with its label: `on-off-plug-in-unit (left)`.
#[must_use]
pub fn part_kind(part: &DevicePart) -> String {
    match &part.label {
        Some(label) => format!("{} ({label})", part.kind),
        None => part.kind.clone(),
    }
}

/// The kinds of a device's parts in one line.
#[must_use]
pub fn kinds(parts: &[DevicePart]) -> String {
    parts.iter().map(part_kind).collect::<Vec<_>>().join(", ")
}

/// The devices a split device is shown as: the name and the kind of each part. `None` for any
/// other device, also when the service gives no names.
#[must_use]
pub fn split_parts(device: &Device) -> Option<Vec<(String, String)>> {
    if device.layout.as_deref() != Some("split") || device.parts.len() < 2 {
        return None;
    }
    device
        .parts
        .iter()
        .map(|part| Some((part.name.clone()?, part_kind(part))))
        .collect()
}

/// The line under the title of a page that opens a file: `opened` once it is open, and until
/// then that the service is being asked, or nothing when it has `refused`: the refusal is said
/// in its place.
#[must_use]
pub fn opening(opened: Option<String>, refused: bool) -> Option<String> {
    opened.or_else(|| (!refused).then(|| String::from("Asking the service…")))
}

/// `yes`, `no` or `unknown`.
#[must_use]
pub const fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// The node's state in a word and its tone.
#[must_use]
pub fn node_state(node: &Node) -> (&'static str, Tone) {
    if !node.running {
        return ("not running", Tone::Bad);
    }
    match node.commissioned {
        Some(true) => ("running, commissioned", Tone::Good),
        Some(false) => ("running, not commissioned", Tone::Warning),
        None => ("running", Tone::Good),
    }
}

/// The health of an adapter in words and its tone.
#[must_use]
pub fn health(health: &Health) -> (String, Tone) {
    let detail = |text: &str| match &health.detail {
        Some(detail) if !detail.is_empty() => format!("{text}: {detail}"),
        _ => text.to_owned(),
    };
    match health.state.as_str() {
        "healthy" => (String::from("healthy"), Tone::Good),
        "starting" => (String::from("starting"), Tone::Warning),
        "degraded" => (detail("degraded"), Tone::Warning),
        "failed" => (detail("failed"), Tone::Bad),
        "stopped" => (String::from("stopped"), Tone::Neutral),
        "restarting" => {
            let mut text = String::from("restarting");
            if let Some(attempt) = health.attempt {
                text.push_str(&format!(", attempt {attempt}"));
            }
            if let Some(seconds) = health.next_in_seconds {
                text.push_str(&format!(" in {seconds:.0} s"));
            }
            (text, Tone::Bad)
        }
        "" => (String::from("unknown"), Tone::Neutral),
        other => (detail(other), Tone::Neutral),
    }
}

/// Whether a device is reachable, in a word, and its tone.
#[must_use]
pub const fn reachability(reachable: Option<bool>) -> (&'static str, Tone) {
    match reachable {
        Some(true) => ("reachable", Tone::Good),
        Some(false) => ("unreachable", Tone::Bad),
        None => ("not added yet", Tone::Neutral),
    }
}

/// The tone of a reload's result.
#[must_use]
pub fn reload_tone(report: &ReloadReport) -> Tone {
    match report.result.as_str() {
        "applied" if report.restart_required.is_empty() => Tone::Good,
        "applied" | "partial" => Tone::Warning,
        _ => Tone::Bad,
    }
}

/// What a reload did, in a few sentences: its own message, what changed and what failed.
#[must_use]
pub fn reload_summary(report: &ReloadReport) -> String {
    let mut text = if report.message.is_empty() {
        format!("Reload: {}", report.result)
    } else {
        let mut message = report.message.clone();
        if let Some(first) = message.get(..1) {
            let upper = first.to_uppercase();
            message.replace_range(..1, &upper);
        }
        message
    };
    if !text.ends_with('.') {
        text.push('.');
    }
    let mut changes = Vec::new();
    for (what, ids) in [
        ("adapters added", &report.adapters.added),
        ("adapters removed", &report.adapters.removed),
        ("adapters restarted", &report.adapters.restarted),
        ("devices added", &report.devices.added),
        ("devices removed", &report.devices.removed),
        ("devices replaced", &report.devices.replaced),
    ] {
        if !ids.is_empty() {
            changes.push(format!("{what}: {}", ids.join(", ")));
        }
    }
    if !changes.is_empty() {
        text.push_str(&format!(" {}.", sentence(&changes.join("; "))));
    }
    if !report.restart_required.is_empty() && !text.contains("restart required") {
        text.push_str(&format!(
            " Waiting for a restart: {}.",
            report.restart_required.join(", ")
        ));
    }
    for failure in &report.failed {
        text.push_str(&format!(
            " Failed: {}: {}.",
            failure.subject, failure.message
        ));
    }
    text
}

/// The text with a capital at the front.
pub(crate) fn sentence(text: &str) -> String {
    let mut text = text.to_owned();
    if let Some(first) = text.get(..1) {
        let upper = first.to_uppercase();
        text.replace_range(..1, &upper);
    }
    text
}

/// The offset of a position in `text`, in UTF-16 code units as a browser counts a text
/// field's content. `line` and `column` count from 1, the column in characters, as the
/// loader's diagnostics do; a position past the end of its line or of the text is moved back
/// to that end.
#[must_use]
pub fn utf16_offset(text: &str, line: usize, column: usize) -> usize {
    let mut offset = 0;
    let mut lines = text.split_inclusive('\n');
    for _ in 1..line {
        match lines.next() {
            Some(skipped) => offset += skipped.encode_utf16().count(),
            None => return offset,
        }
    }
    let current = lines.next().unwrap_or("");
    let current = current.strip_suffix('\n').unwrap_or(current);
    let current = current.strip_suffix('\r').unwrap_or(current);
    offset
        + current
            .chars()
            .take(column.saturating_sub(1))
            .map(char::len_utf16)
            .sum::<usize>()
}

/// A time in seconds since the Unix epoch as `YYYY-MM-DD hh:mm:ss UTC`.
#[must_use]
pub fn utc(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The date of a day counted from 1970-01-01, in the proleptic Gregorian calendar. The
/// arithmetic is the one of Howard Hinnant's `civil_from_days`
/// (<https://howardhinnant.github.io/date_algorithms.html>), for days at or after the epoch.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Whether a character does not show as itself: it moves or reorders what is around it, or
/// is not seen at all.
fn is_unseen(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Text that a device or somebody else chose, as it can be shown next to ours.
///
/// A right-to-left override in a name could reorder the words of a question, and a character
/// without a width could make two names look the same. Every character that does not show as
/// itself is written as a visible escape such as `\u{202e}`; the command line writes the same
/// characters the same way.
#[must_use]
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if is_unseen(character) {
            out.push_str(&format!("\\u{{{:x}}}", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        Tone, health, kinds, node_state, opening, reachability, reload_summary, reload_tone,
        split_parts, utc, utf16_offset, visible, yes_no,
    };
    use crate::api::{
        AdapterChanges, DeviceChanges, Devices, Health, Node, ReloadFailure, ReloadReport,
        Response, parse,
    };

    /// The devices of an answer of `GET /devices` with this body.
    fn devices(body: &str) -> Devices {
        parse(&Response {
            status: 200,
            body: body.to_owned(),
        })
        .expect("an answer of the API")
    }

    #[test]
    fn a_split_device_lists_its_parts_with_their_names() {
        let answer = devices(
            r#"{"devices":[
                {"key":"remote","layout":"split","parts":[
                    {"kind":"generic-switch","label":"up","name":"Remote up"},
                    {"kind":"generic-switch","label":null,"name":"Hall dimmer"}]},
                {"key":"strip","layout":"composed","parts":[
                    {"kind":"on-off-plug-in-unit","label":"left"},
                    {"kind":"on-off-plug-in-unit","label":"right"}]},
                {"key":"lamp","layout":"split","parts":[{"kind":"on-off-light","label":null}]}
            ]}"#,
        );
        let [remote, strip, lamp] = answer.devices.as_slice() else {
            panic!("three devices");
        };
        assert_eq!(
            split_parts(remote),
            Some(vec![
                (
                    String::from("Remote up"),
                    String::from("generic-switch (up)")
                ),
                (String::from("Hall dimmer"), String::from("generic-switch")),
            ])
        );
        assert_eq!(split_parts(strip), None);
        assert_eq!(
            kinds(&strip.parts),
            "on-off-plug-in-unit (left), on-off-plug-in-unit (right)"
        );
        assert_eq!(split_parts(lamp), None);
        assert_eq!(kinds(&lamp.parts), "on-off-light");
    }

    #[test]
    fn an_answer_without_layout_and_part_names_still_reads() {
        let answer = devices(
            r#"{"devices":[{"key":"strip","name":"Strip","adapter":"home","reachable":true,
                "parts":[{"kind":"on-off-plug-in-unit","label":"left"},
                         {"kind":"on-off-plug-in-unit","label":"right"}]}]}"#,
        );
        let strip = &answer.devices[0];
        assert_eq!(strip.layout, None);
        assert_eq!(strip.parts[0].name, None);
        assert_eq!(split_parts(strip), None);
    }

    #[test]
    fn times_are_utc_dates() {
        for (seconds, expected) in [
            (0, "1970-01-01 00:00:00 UTC"),
            (951_782_400, "2000-02-29 00:00:00 UTC"),
            (1_765_800_000, "2025-12-15 12:00:00 UTC"),
            (1_798_761_599, "2026-12-31 23:59:59 UTC"),
            (4_102_444_800, "2100-01-01 00:00:00 UTC"),
        ] {
            assert_eq!(utc(seconds), expected);
        }
    }

    #[test]
    fn positions_are_counted_as_a_text_field_counts() {
        let text = "a = 1\nname = \"Küche 🏠\"\r\nlast";
        assert_eq!(utf16_offset(text, 1, 1), 0);
        assert_eq!(utf16_offset(text, 1, 5), 4);
        assert_eq!(utf16_offset(text, 2, 1), 6);
        // `ü` is one unit, the house two.
        assert_eq!(utf16_offset(text, 2, 15), 6 + 14);
        assert_eq!(utf16_offset(text, 2, 16), 6 + 16);
        // Past the end of the line: its end, before the line break.
        assert_eq!(utf16_offset(text, 2, 99), 6 + 17);
        assert_eq!(utf16_offset(text, 3, 3), 6 + 19 + 2);
        // Past the end of the text: its end.
        assert_eq!(utf16_offset(text, 9, 1), text.encode_utf16().count());
        assert_eq!(utf16_offset("", 1, 1), 0);
        assert_eq!(utf16_offset(text, 0, 0), 0);
    }

    #[test]
    fn node_states_have_words() {
        let node = |running, commissioned| Node {
            running,
            commissioned,
            window_open: None,
            fabric_count: None,
        };
        assert_eq!(node_state(&node(false, None)), ("not running", Tone::Bad));
        assert_eq!(
            node_state(&node(true, Some(false))),
            ("running, not commissioned", Tone::Warning)
        );
        assert_eq!(
            node_state(&node(true, Some(true))),
            ("running, commissioned", Tone::Good)
        );
        assert_eq!(yes_no(None), "unknown");
        assert_eq!(yes_no(Some(true)), "yes");
        assert_eq!(yes_no(Some(false)), "no");
    }

    #[test]
    fn health_has_words_for_every_state() {
        let of = |state: &str, detail: Option<&str>| {
            health(&Health {
                state: state.to_owned(),
                detail: detail.map(str::to_owned),
                attempt: Some(2),
                next_in_seconds: Some(1.5),
            })
        };
        assert_eq!(of("healthy", None), (String::from("healthy"), Tone::Good));
        assert_eq!(
            of("degraded", Some("broker unreachable")),
            (String::from("degraded: broker unreachable"), Tone::Warning)
        );
        assert_eq!(of("failed", None), (String::from("failed"), Tone::Bad));
        assert_eq!(
            of("restarting", None),
            (String::from("restarting, attempt 2 in 2 s"), Tone::Bad)
        );
        assert_eq!(of("", None), (String::from("unknown"), Tone::Neutral));
        // A state a later service adds is shown as it is.
        assert_eq!(
            of("paused", Some("by hand")),
            (String::from("paused: by hand"), Tone::Neutral)
        );
        assert_eq!(reachability(Some(false)), ("unreachable", Tone::Bad));
        assert_eq!(reachability(None).1.class(), "neutral");
    }

    #[test]
    fn a_reload_is_summed_up() {
        let report = ReloadReport {
            result: String::from("partial"),
            message: String::from("the configuration was reloaded in part"),
            restart_required: vec![String::from("network.port")],
            adapters: AdapterChanges {
                restarted: vec![String::from("home")],
                ..AdapterChanges::default()
            },
            devices: DeviceChanges {
                added: vec![String::from("porch"), String::from("hall")],
                ..DeviceChanges::default()
            },
            failed: vec![ReloadFailure {
                subject: String::from("adapter `cellar`"),
                message: String::from("no broker"),
            }],
            ..ReloadReport::default()
        };
        assert_eq!(
            reload_summary(&report),
            "The configuration was reloaded in part. Adapters restarted: home; devices added: \
             porch, hall. Waiting for a restart: network.port. Failed: adapter `cellar`: no \
             broker."
        );
        assert_eq!(reload_tone(&report), Tone::Warning);

        let plain = ReloadReport {
            result: String::from("applied"),
            ..ReloadReport::default()
        };
        assert_eq!(reload_summary(&plain), "Reload: applied.");
        assert_eq!(reload_tone(&plain), Tone::Good);
        let invalid = ReloadReport {
            result: String::from("invalid"),
            ..ReloadReport::default()
        };
        assert_eq!(reload_tone(&invalid), Tone::Bad);
    }

    #[test]
    fn a_page_is_no_longer_asking_when_the_service_has_refused() {
        assert_eq!(opening(None, false).as_deref(), Some("Asking the service…"));
        assert_eq!(opening(None, true), None);
        // What is open stays open when a later question is refused.
        for refused in [false, true] {
            assert_eq!(
                opening(Some("config.toml".into()), refused).as_deref(),
                Some("config.toml")
            );
        }
    }

    #[test]
    fn what_does_not_show_as_itself_is_made_visible() {
        for plain in ["", "Hall", "Küche 灯 💡", "a\\b “c”", "מטבח"] {
            assert_eq!(visible(plain), plain);
        }
        assert_eq!(
            visible("a\u{1b}[2K\rb\nc\u{7f}\u{9b}d\u{202e}e\u{200b}f"),
            "a\\u{1b}[2K\\u{d}b\\u{a}c\\u{7f}\\u{9b}d\\u{202e}e\\u{200b}f"
        );
        // The first and the last of every range, and what stands alone.
        for character in [
            '\0',
            '\u{1f}',
            '\u{7f}',
            '\u{9f}',
            '\u{ad}',
            '\u{61c}',
            '\u{180e}',
            '\u{200b}',
            '\u{200f}',
            '\u{2028}',
            '\u{202e}',
            '\u{2060}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{fffb}',
            '\u{e0000}',
            '\u{e007f}',
        ] {
            assert_eq!(
                visible(&character.to_string()),
                format!("\\u{{{:x}}}", u32::from(character))
            );
        }
        for character in [
            ' ',
            '\u{a0}',
            '\u{2010}',
            '\u{202f}',
            '\u{fffc}',
            '\u{e0080}',
        ] {
            assert_eq!(visible(&character.to_string()), character.to_string());
        }
    }
}
