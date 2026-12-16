//! The pairing URL as a QR code in half blocks (two module rows per text row).

use qrcode::{Color, EcLevel, QrCode};

/// Light modules around the code, so phone cameras find it.
const QUIET: usize = 4;

/// `url` as rows of `█ ▀ ▄` and spaces: light modules drawn (a light field on the dark
/// background), dark modules left blank. Empty when it does not fit a QR code.
pub fn rows(url: &str) -> Vec<String> {
    let Ok(code) = QrCode::with_error_correction_level(url, EcLevel::L) else {
        return Vec::new();
    };
    let w = code.width();
    let colors = code.to_colors();
    let n = w + 2 * QUIET;
    let light = |x: usize, y: usize| -> bool {
        if y >= n {
            return false;
        }
        let inside = (QUIET..QUIET + w).contains(&x) && (QUIET..QUIET + w).contains(&y);
        !inside || colors.get((y - QUIET) * w + (x - QUIET)) == Some(&Color::Light)
    };
    (0..n)
        .step_by(2)
        .map(|y| {
            (0..n)
                .map(|x| match (light(x, y), light(x, y + 1)) {
                    (true, true) => '\u{2588}',
                    (true, false) => '\u{2580}',
                    (false, true) => '\u{2584}',
                    (false, false) => ' ',
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The longest pairing URL (any IPv4 address, a port) fits the left half of 80x25
    /// with a header and a help line.
    #[test]
    fn the_longest_pairing_url_fits_beside_the_status_at_80_by_25() {
        let rows = rows("http://255.255.255.255:65535/#pair=ABCDEFGHIJKLMNOPQRST");
        assert!(!rows.is_empty());
        assert!(rows.len() <= 21, "{} rows", rows.len());
        assert!(rows[0].chars().count() <= 40);
    }
}
