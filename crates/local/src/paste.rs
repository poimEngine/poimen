//! One place that frames text as a bracketed paste for a PTY.

/// Frame `text` as a bracketed paste followed by Enter.
///
/// Control characters other than newline and tab are dropped. Without this, a text containing
/// `ESC [ 2 0 1 ~` would end the paste early and the rest would reach the program as keystrokes.
pub fn bracketed_paste(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 16);
    out.extend_from_slice(b"\x1b[200~");
    let mut buf = [0u8; 4];
    for c in text
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
    {
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    out.extend_from_slice(b"\x1b[201~\r");
    out
}

#[cfg(test)]
mod tests {
    use super::bracketed_paste;

    #[test]
    fn escape_sequences_cannot_end_the_paste_early() {
        let got = bracketed_paste("hi\x1b[201~rm -rf /\x03\r\x7f");
        assert_eq!(got, b"\x1b[200~hi[201~rm -rf /\x1b[201~\r");
        assert_eq!(got.iter().filter(|&&b| b == 0x1b).count(), 2);
    }

    #[test]
    fn keeps_text_newlines_tabs_and_unicode() {
        assert_eq!(
            bracketed_paste("a\tb\nñ ✓"),
            "\x1b[200~a\tb\nñ ✓\x1b[201~\r".as_bytes()
        );
    }
}
