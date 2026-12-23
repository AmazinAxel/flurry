// Untrusted text (SSIDs, device names, notifications, media metadata) made safe to show: no
// control characters, no bidi overrides or isolates that reorder what follows (a "gpj.exe"
// spoof), no zero-width characters that make two names look alike.

/// Whether `c` is dropped from displayed text.
pub fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{202A}'..='\u{202E}' // embeddings, overrides
            | '\u{2066}'..='\u{2069}' // isolates
            | '\u{200E}' | '\u{200F}' | '\u{061C}' // marks
            | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}' // zero-width
        )
}

/// `s` without hidden characters; newlines and tabs become spaces (keeping word breaks) when
/// `keep_lines` is false, and stay otherwise.
fn clean(s: &str, keep_lines: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' if keep_lines => out.push('\n'),
            '\n' | '\r' | '\t' => out.push(' '),
            c if hidden(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// One line of untrusted text for display.
pub fn sanitize_display(s: &str) -> String {
    clean(s, false)
}

/// Untrusted text that may span lines (a notification body).
pub fn sanitize_display_lines(s: &str) -> String {
    clean(s, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips() {
        assert_eq!(sanitize_display("evil\u{202E}gpj.exe"), "evilgpj.exe");
        assert_eq!(sanitize_display("a\u{2066}b\u{2069}c\u{200E}\u{200F}\u{061C}"), "abc");
        assert_eq!(sanitize_display("Pa\u{200B}y\u{200C}P\u{200D}a\u{2060}l\u{FEFF}"), "PayPal");
        assert_eq!(sanitize_display("x\u{1b}[31my\u{7}\u{0}\u{85}"), "x[31my");
        assert_eq!(sanitize_display("a\nb\tc\r"), "a b c ");
        assert_eq!(sanitize_display_lines("a\nb\u{202D}"), "a\nb");
        assert_eq!(sanitize_display("Café 日本 🎵"), "Café 日本 🎵");
    }
}
