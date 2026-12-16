//! What the Linux console can draw. Its built-in font has the 256 glyphs of code page 437;
//! anything else shows as a blank or a diamond. Every string from the daemon goes through
//! `clean` before it is drawn.

/// Code page 437 beyond printable ASCII, as Unicode (the kernel's default map).
const CP437: &str = "☺☻♥♦♣♠•◘○◙♂♀♪♫☼►◄↕‼¶§▬↨↑↓→←∟↔▲▼⌂\
ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐\
└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■";

pub fn drawable(c: char) -> bool {
    c == ' ' || c.is_ascii_graphic() || CP437.contains(c)
}

/// `s` with every character the console cannot draw replaced: dashes and quotes by their
/// ASCII forms, an ellipsis by `...`, white space and control characters (escape sequences
/// included) by a space, anything else by `?`.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            c if drawable(c) => out.push(c),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => out.push('"'),
            '\u{2026}' => out.push_str("..."),
            '\u{00D7}' => out.push('x'),
            c if c.is_whitespace() || c.is_control() => out.push(' '),
            _ => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_text_is_drawable_and_cannot_steer_the_terminal() {
        let s =
            clean("Core 7 \u{2014} slows \u{201C}itself\u{201D}\u{2026}\x1b]P0ff0000\n\u{1F600}");
        assert_eq!(s, "Core 7 - slows \"itself\"... ]P0ff0000 ?");
        assert!(s.chars().all(drawable));
        assert_eq!(clean("-30 \u{00B0}C \u{2191}"), "-30 \u{00B0}C \u{2191}");
    }
}
