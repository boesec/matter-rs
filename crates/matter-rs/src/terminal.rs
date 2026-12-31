//! What the commands that talk to the running service print, and how they ask.
//!
//! Text from elsewhere (the name of a device, the label of a fabric, a quoted error) never
//! reaches a terminal as it came.

use serde_json::Value;

/// Whether an answer to a yes-or-no question is a yes.
pub(crate) fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether a character changes what a terminal shows instead of being shown: the control
/// characters (C0, DEL, C1), and the invisible format characters of Unicode, among them
/// the ones that reorder text (bidirectional marks, embeddings, overrides and isolates),
/// zero-width characters, line and paragraph separators and tags.
pub(crate) fn is_unsafe_to_show(character: char) -> bool {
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

/// Text that did not come from this program, as it is safe to show on a terminal.
///
/// A device chooses its names, another administrator the label of its fabric, and an error
/// may quote either. Shown as they come, an escape sequence, a carriage return or a line
/// break in them could overwrite or imitate a row of a table or the question before a
/// removal, and a bidirectional override could reorder what is read. Every character that
/// is not shown as itself is therefore written as a visible escape such as `\u{1b}`; a
/// column is as wide as what is shown.
pub(crate) fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if is_unsafe_to_show(character) {
            out.push_str(&format!("\\u{{{:x}}}", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

/// What this program wrote for people, line by line, as it goes to the terminal. Text from
/// elsewhere is made safe where it is put in ([`shown`], [`text`]), line breaks included;
/// this is the last look at everything else on the way out, and it keeps the line breaks,
/// which by then are only ours.
pub(crate) fn lines(text: &str) -> String {
    text.split('\n').map(shown).collect::<Vec<_>>().join("\n")
}

/// A value of an answer as text for people: a string without its quotes, anything else as
/// JSON, and nothing in it that a terminal would act on.
pub(crate) fn text(value: &Value) -> String {
    match value {
        Value::Null => String::from("-"),
        Value::String(text) => shown(text),
        // JSON escapes the C0 characters of the strings inside itself, and nothing else.
        other => shown(&other.to_string()),
    }
}

/// An answer or an error as one line of JSON for scripts. It is the same JSON, whatever
/// reads it gets the same strings: the characters JSON leaves as they are and a terminal
/// acts on (DEL, C1, invisible format characters) are written as JSON's own `\uXXXX`
/// escapes. Outside its strings JSON is ASCII, so only strings are touched.
pub(crate) fn json_line(value: &Value) -> String {
    let line = value.to_string();
    let mut out = String::with_capacity(line.len());
    for character in line.chars() {
        if is_unsafe_to_show(character) {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(character);
        }
    }
    out
}

/// Rows as a table with the columns as wide as their widest cell.
pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index > 0 {
                text.push_str("  ");
            }
            text.push_str(cell);
            if index + 1 < cells.len() {
                let pad = widths[index].saturating_sub(cell.chars().count());
                text.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
    out
}

/// The label of an administrator's fabric; many leave it empty.
pub(crate) fn label(value: &Value) -> String {
    match value.as_str() {
        Some("") => String::from("-"),
        _ => text(value),
    }
}
