//! The pairing QR code as a picture in a terminal, for `pairing-info`. The picture is the
//! pairing code, a secret like its text: it goes to the terminal and nowhere else.

use qrcodegen::{QrCode, QrCodeEcc};

/// The quiet zone around the code, in modules, as the QR standard demands it.
const QUIET_ZONE: i32 = 4;

/// Black on bright white, so that the code is dark on light whatever the colours of the
/// terminal are.
const COLOURS: &str = "\x1b[30;107m";

const RESET: &str = "\x1b[0m";

/// The picture of the QR code of `qr_text`, when it is for a terminal; a pipe or a file gets
/// none. `None` as well for a text too long for a QR code, which no Matter payload is.
pub(crate) fn picture(qr_text: &str, to_terminal: bool) -> Option<String> {
    if !to_terminal {
        return None;
    }
    let code = QrCode::encode_text(qr_text, QrCodeEcc::Medium).ok()?;
    Some(draw(&code))
}

/// Draws the code with its quiet zone, two rows of modules in one line of text: a character
/// is about twice as high as it is wide, and its halves are the two modules.
fn draw(code: &QrCode) -> String {
    let range = -QUIET_ZONE..code.size() + QUIET_ZONE;
    let mut picture = String::new();
    for top in range.clone().step_by(2) {
        picture.push_str(COLOURS);
        for x in range.clone() {
            // Outside the code every module is light.
            picture.push(
                match (code.get_module(x, top), code.get_module(x, top + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                },
            );
        }
        picture.push_str(RESET);
        picture.push('\n');
    }
    picture
}

#[cfg(test)]
mod tests {
    use qrcodegen::{QrCode, QrCodeEcc};

    use super::{COLOURS, RESET, picture};

    /// The text of the standard test device; no real pairing code.
    const QR_TEXT: &str = "MT:Y.K9042C00KA0648G00";

    #[test]
    fn a_pipe_or_a_file_gets_no_picture() {
        assert_eq!(picture(QR_TEXT, false), None);
    }

    /// Read back half by half, the picture is the modules of the code of this text, dark on
    /// light, with four light modules on every side.
    #[test]
    fn the_picture_on_a_terminal_is_the_code_of_the_text() {
        let drawn = picture(QR_TEXT, true).expect("a picture for a terminal");
        let code = QrCode::encode_text(QR_TEXT, QrCodeEcc::Medium).expect("a QR code");
        let side = usize::try_from(code.size()).expect("a size") + 8;

        let mut rows: Vec<Vec<bool>> = Vec::new();
        for line in drawn.lines() {
            let blocks = line
                .strip_prefix(COLOURS)
                .and_then(|line| line.strip_suffix(RESET))
                .expect("every line sets its colours and resets them");
            let halves: Vec<(bool, bool)> = blocks
                .chars()
                .map(|block| match block {
                    '█' => (true, true),
                    '▀' => (true, false),
                    '▄' => (false, true),
                    ' ' => (false, false),
                    other => panic!("not a block: {other:?}"),
                })
                .collect();
            assert_eq!(halves.len(), side);
            rows.push(halves.iter().map(|half| half.0).collect());
            rows.push(halves.iter().map(|half| half.1).collect());
        }
        // The side is odd, so the last line has one more light row under the quiet zone.
        assert_eq!(rows.len(), side + 1);

        for (y, row) in rows.iter().enumerate() {
            for (x, &dark) in row.iter().enumerate() {
                let module = |at: usize| i32::try_from(at).expect("small") - 4;
                assert_eq!(
                    dark,
                    code.get_module(module(x), module(y)),
                    "column {x}, row {y}"
                );
                let quiet = x < 4 || y < 4 || x >= side - 4 || y >= side - 4;
                assert!(!(quiet && dark), "dark in the quiet zone at {x}, {y}");
            }
        }
    }
}
