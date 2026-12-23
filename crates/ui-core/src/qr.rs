//! The pairing QR code.
//!
//! The service hands out the payload of the QR code (`MT:...`), not a picture. This module
//! computes the modules of the code from the payload; the application draws them as SVG.

use qrcodegen::{QrCode, QrCodeEcc};

/// The quiet zone around a QR code, in modules, as the QR standard demands it.
pub const QUIET_ZONE: usize = 4;

/// The modules of a QR code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Modules {
    size: usize,
    dark: Vec<bool>,
}

impl Modules {
    /// The QR code of `payload`, with medium error correction. `None` when the payload is too
    /// long for a QR code, which no Matter payload is.
    #[must_use]
    pub fn encode(payload: &str) -> Option<Self> {
        let code = QrCode::encode_text(payload, QrCodeEcc::Medium).ok()?;
        let side = code.size();
        let size = usize::try_from(side).ok()?;
        let mut dark = Vec::with_capacity(size * size);
        for y in 0..side {
            for x in 0..side {
                dark.push(code.get_module(x, y));
            }
        }
        Some(Self { size, dark })
    }

    /// The number of modules along one side, without the quiet zone.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Whether the module in column `x` of row `y` is dark; outside the code nothing is.
    #[must_use]
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.dark[y * self.size + x]
    }

    /// The side of the picture in modules, with the quiet zone on both sides.
    #[must_use]
    pub fn view_size(&self) -> usize {
        self.size + 2 * QUIET_ZONE
    }

    /// The dark modules as the data of one SVG path, in a coordinate system of
    /// [`view_size`](Self::view_size) units a side: one horizontal bar per run of dark modules.
    #[must_use]
    pub fn svg_path(&self) -> String {
        let mut path = String::new();
        for y in 0..self.size {
            let mut x = 0;
            while x < self.size {
                if !self.is_dark(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while self.is_dark(x, y) {
                    x += 1;
                }
                path.push_str(&format!(
                    "M{},{}h{}v1h-{}z",
                    start + QUIET_ZONE,
                    y + QUIET_ZONE,
                    x - start,
                    x - start
                ));
            }
        }
        path
    }
}

#[cfg(test)]
mod tests {
    use super::{Modules, QUIET_ZONE};

    /// The QR payload of the Matter SDK's example applications (passcode 20202021,
    /// discriminator 3840).
    const PAYLOAD: &str = "MT:Y.K9042C00KA0648G00";

    /// A finder pattern: a dark 7x7 square with a light ring and a dark 3x3 centre.
    fn is_finder(modules: &Modules, left: usize, top: usize) -> bool {
        (0..7).all(|dy| {
            (0..7).all(|dx| {
                let ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                let centre = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                modules.is_dark(left + dx, top + dy) == (ring || centre)
            })
        })
    }

    #[test]
    fn a_matter_payload_fits_a_small_code() {
        let modules = Modules::encode(PAYLOAD).expect("a QR code");
        // 22 alphanumeric characters with medium error correction: version 2, 25 modules.
        assert_eq!(modules.size(), 25);
        assert_eq!(modules.view_size(), 25 + 2 * QUIET_ZONE);
        let far = modules.size() - 7;
        assert!(is_finder(&modules, 0, 0));
        assert!(is_finder(&modules, far, 0));
        assert!(is_finder(&modules, 0, far));
        assert!(!is_finder(&modules, far, far));
        assert!(!modules.is_dark(modules.size(), 0));
    }

    #[test]
    fn the_path_covers_exactly_the_dark_modules() {
        let modules = Modules::encode(PAYLOAD).expect("a QR code");
        let path = modules.svg_path();
        // Read the bars back: `M<x>,<y>h<width>v1h-<width>z`.
        let mut covered = vec![false; modules.size() * modules.size()];
        for bar in path.split('M').filter(|bar| !bar.is_empty()) {
            let (start, rest) = bar.split_once('h').expect("a bar");
            let (x, y) = start.split_once(',').expect("a start");
            let width: usize = rest.split_once('v').expect("a width").0.parse().unwrap();
            let x: usize = x.parse().unwrap();
            let y: usize = y.parse().unwrap();
            assert!(bar.ends_with(&format!("v1h-{width}z")), "{bar}");
            for column in x..x + width {
                let index = (y - QUIET_ZONE) * modules.size() + (column - QUIET_ZONE);
                assert!(!covered[index], "module covered twice");
                covered[index] = true;
            }
        }
        for y in 0..modules.size() {
            for x in 0..modules.size() {
                assert_eq!(covered[y * modules.size() + x], modules.is_dark(x, y));
            }
        }
    }

    #[test]
    fn different_payloads_give_different_codes() {
        let one = Modules::encode(PAYLOAD).unwrap();
        let other = Modules::encode("MT:Y.K9042C00KA0648G01").unwrap();
        assert_ne!(one, other);
        assert_eq!(one, Modules::encode(PAYLOAD).unwrap());
    }

    #[test]
    fn a_payload_that_is_too_long_is_no_code() {
        assert_eq!(Modules::encode(&"A".repeat(8000)), None);
    }
}
