//! Text in the columns of a terminal.
use ratatui::text::Span;
use std::ops::Range;

/// What the agent or the user wrote, without anything that a terminal obeys.
pub(super) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\r' | '\u{61c}' | '\u{200e}' | '\u{200f}' => {}
            '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The same in one line.
pub(super) fn line(text: &str) -> String {
    clean(text).replace('\n', " ")
}

pub(super) fn width(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        Span::raw(text).width()
    }
}

/// The part that fits, with a mark if there is more.
pub(super) fn fit(text: &str, most: usize) -> String {
    if width(text) <= most {
        return text.into();
    }
    let mut out = String::new();
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += width(&text[at..at + c.len_utf8()]);
        if used + 3 > most {
            break;
        }
        out.push(c);
    }
    out + "..."
}

/// The rows of a text, each one as its place in it. They break after a space
/// when there is one.
pub(super) fn rows(text: &str, most: usize) -> Vec<Range<usize>> {
    let (mut out, mut start, mut used, mut space) = (vec![], 0, 0, None);
    for (at, c) in text.char_indices() {
        if c == '\n' {
            out.push(start..at);
            (start, used, space) = (at + 1, 0, None);
            continue;
        }
        let wide = width(&text[at..at + c.len_utf8()]);
        // A space at the end of a row does not need a column.
        if used + wide > most && c != ' ' && at > start {
            let cut = space.unwrap_or(at);
            out.push(start..cut);
            (start, used, space) = (cut, width(&text[cut..at]), None);
        }
        used += wide;
        if c == ' ' {
            space = Some(at + 1);
        }
    }
    out.push(start..text.len());
    out
}

/// A message that the user is writing.
#[derive(Clone, Debug, Default)]
pub(super) struct Draft {
    pub text: String,
    /// The cursor, in bytes.
    pub at: usize,
}
impl Draft {
    pub fn insert(&mut self, text: &str) {
        let text = clean(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.text.insert_str(self.at, &text);
        self.at += text.len();
    }
    pub fn erase(&mut self) {
        if let Some(c) = self.text[..self.at].chars().next_back() {
            self.at -= c.len_utf8();
            self.text.remove(self.at);
        }
    }
    pub fn delete(&mut self) {
        if self.at < self.text.len() {
            self.text.remove(self.at);
        }
    }
    pub fn left(&mut self) {
        let before = self.text[..self.at].chars().next_back();
        self.at -= before.map_or(0, char::len_utf8);
    }
    pub fn right(&mut self) {
        let after = self.text[self.at..].chars().next();
        self.at += after.map_or(0, char::len_utf8);
    }
    /// The row and the column of the cursor.
    pub fn place(&self, most: usize) -> (usize, usize) {
        let rows = rows(&self.text, most);
        let row = rows.iter().rposition(|r| r.start <= self.at).unwrap_or(0);
        (row, width(&self.text[rows[row].start..self.at]))
    }
    /// To the same column of another row, or to its start or end.
    pub fn go(&mut self, most: usize, down: isize, column: Option<usize>) {
        let rows = rows(&self.text, most);
        let (row, now) = self.place(most);
        let row = row.saturating_add_signed(down).min(rows.len() - 1);
        let (range, column) = (rows[row].clone(), column.unwrap_or(now));
        // The end of a row that goes on is the start of the next one.
        let goes_on = rows.get(row + 1).is_some_and(|r| r.start == range.end);
        self.at = range.start;
        while self.at < range.end && self.place(most).1 < column {
            let before = self.at;
            self.right();
            if goes_on && self.at == range.end {
                self.at = before;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_fit_and_lose_nothing() {
        let text = "one two  three\n\n日本語日本語 abcdefghijklm e\u{301}🙂";
        for most in 2..20 {
            let rows = rows(text, most);
            let mut end = 0;
            for row in &rows {
                assert!(
                    width(text[row.clone()].trim_end()) <= most,
                    "{most} {row:?}"
                );
                assert!(row.start == end || &text[end..row.start] == "\n");
                end = row.end;
            }
            assert_eq!(end, text.len());
        }
        let words: Vec<_> = rows(text, 8).into_iter().map(|r| &text[r]).collect();
        assert_eq!(words[..3], ["one two  ", "three", ""]);
        assert_eq!(rows("", 5).len(), 1);
        assert_eq!(fit("abcdef", 5), "ab...");
    }

    #[test]
    fn nothing_that_a_terminal_obeys_is_left() {
        let text = clean("a\u{1b}[2J\t\u{9b}\u{7f}\r\n\u{202e}\u{2066}\u{200f}b");
        assert_eq!(text, "a [2J      \nb");
        assert_eq!(line("a\nb"), "a b");
    }

    #[test]
    fn a_draft_is_edited_in_any_place() {
        let mut d = Draft::default();
        d.insert("uno dos\r\ntrés\u{1b}");
        assert_eq!(d.text, "uno dos\ntrés ");
        d.erase();
        d.left();
        d.left();
        d.insert("X");
        d.delete();
        assert_eq!(d.text, "uno dos\ntrXs");
        assert_eq!(d.place(20), (1, 3));
        d.go(20, -1, None);
        assert_eq!(d.at, 3);
        d.go(20, 0, Some(usize::MAX));
        assert_eq!(d.at, 7);
        d.go(20, 1, Some(0));
        assert_eq!(d.at, 8);
        d.go(20, 9, Some(usize::MAX));
        d.right();
        assert_eq!(d.at, d.text.len());
        // In a row that goes on in the next one.
        let mut long = Draft::default();
        long.insert("abcdefgh");
        assert_eq!(long.place(4), (1, 4));
        long.go(4, -1, None);
        assert_eq!((long.at, long.place(4)), (3, (0, 3)));
    }
}
