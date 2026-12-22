//! Encode just the primary grid's off-screen cells. Keep the live parser,
//! cursor, current screen and output offsets untouched during recovery.
use super::Screen;
use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::{
    TermMode,
    cell::{Cell, Flags},
};
use std::io::{self, Read, Write};

const PLAIN: u32 = 1 << 31;
const MAGIC: &[u8; 8] = b"PMNGRID1";
const CELL_LIMIT: usize = 64 * 1024;
const MAX_GRID: usize = 64 * 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid or stale VT history")
}

pub struct PreparedHistory {
    grid: Grid<Cell>,
    seq: u64,
    recent: usize,
}

impl Screen {
    pub fn primary_screen(&self) -> bool {
        !self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Keep the newest lines within the cell budget. A zero budget is used
    /// only after publishing and verifying a restorable copy.
    pub fn trim_history(&mut self, bytes: u64) -> io::Result<usize> {
        if !self.primary_screen() {
            return Err(invalid());
        }
        let before = self.scrollback_lines();
        let stride = u64::from(self.cols) * size_of::<Cell>() as u64;
        let keep = (bytes / stride).min(before as u64) as usize;
        let grid = self.term.grid_mut();
        grid.update_history(keep);
        grid.truncate();
        grid.update_history(self.history_limit);
        self.seq = self.seq.saturating_add(1);
        Ok(before - keep)
    }

    fn check_dimensions(&self, lines: usize) -> io::Result<()> {
        // Alacritty allocates at least 1,000 rows when growing the backing store.
        let cells = lines
            .max(1000)
            .saturating_add(self.rows as usize)
            .saturating_mul(self.cols as usize);
        if !self.primary_screen()
            || lines == 0
            || lines > self.history_limit
            || lines > 10_000
            || cells.saturating_mul(size_of::<Cell>()) > MAX_GRID
        {
            return Err(invalid());
        }
        Ok(())
    }

    /// Run-length encoding preserves complete styled cells, including links
    /// and combining characters. Only one encoded cell is buffered at a time.
    pub fn write_history(&self, out: &mut dyn Write) -> io::Result<()> {
        let n = self.scrollback_lines();
        self.check_dimensions(n)?;
        out.write_all(MAGIC)?;
        out.write_all(&self.cols.to_le_bytes())?;
        out.write_all(&(n as u32).to_le_bytes())?;
        let mut encoded = Vec::new();
        for index in -(n as i32)..0 {
            let row = &self.term.grid()[Line(index)];
            let mut start = 0;
            while start < self.cols as usize {
                let cell = &row[Column(start)];
                let mut end = start + 1;
                while end < self.cols as usize && &row[Column(end)] == cell {
                    end += 1;
                }
                out.write_all(&((end - start) as u16).to_le_bytes())?;
                if *cell
                    == (Cell {
                        c: cell.c,
                        ..Cell::default()
                    })
                {
                    out.write_all(&(PLAIN | cell.c as u32).to_le_bytes())?;
                } else {
                    encoded.clear();
                    serde_json::to_writer(LimitedCell(&mut encoded), cell)
                        .map_err(io::Error::other)?;
                    out.write_all(&(encoded.len() as u32).to_le_bytes())?;
                    out.write_all(&encoded)?;
                }
                start = end;
            }
        }
        Ok(())
    }

    /// Stage into the final grid. Dimensions come from the live session and
    /// the in-memory spill receipt, never from untrusted allocation lengths.
    pub fn prepare_history(
        &self,
        input: &mut dyn Read,
        saved: usize,
    ) -> io::Result<PreparedHistory> {
        self.check_dimensions(saved)?;
        let mut header = [0u8; 14];
        input.read_exact(&mut header)?;
        // The saved width may differ from the live one: rows are cut or padded below.
        let saved_cols = u16::from_le_bytes([header[8], header[9]]) as usize;
        if &header[..8] != MAGIC || saved_cols == 0 || header[10..] != (saved as u32).to_le_bytes()
        {
            return Err(invalid());
        }
        let recent = self.scrollback_lines();
        let total = self.history_limit.min(saved + recent);
        self.check_dimensions(total)?;
        let mut grid = Grid::<Cell>::new(self.rows as usize, self.cols as usize, total);
        grid.initialize_all();
        grid.truncate();
        grid.update_history(self.history_limit);
        let mut bytes = Vec::new();
        for index in -(saved as i32)..0 {
            let target = index - recent as i32;
            let mut col = 0;
            while col < saved_cols {
                let mut run = [0u8; 6];
                input.read_exact(&mut run)?;
                let count = u16::from_le_bytes([run[0], run[1]]) as usize;
                let code = u32::from_le_bytes(run[2..].try_into().unwrap());
                if count == 0 || count > saved_cols - col {
                    return Err(invalid());
                }
                let cell: Cell = if code & PLAIN != 0 {
                    Cell {
                        c: char::from_u32(code & !PLAIN).ok_or_else(invalid)?,
                        ..Cell::default()
                    }
                } else {
                    let len = code as usize;
                    if len == 0 || len > CELL_LIMIT {
                        return Err(invalid());
                    }
                    bytes.resize(len, 0);
                    input.read_exact(&mut bytes)?;
                    serde_json::from_slice(&bytes).map_err(|_| invalid())?
                };
                if target >= -(total as i32) {
                    for c in col..(col + count).min(self.cols as usize) {
                        grid[Line(target)][Column(c)] = cell.clone();
                    }
                }
                col += count;
            }
            if saved_cols > self.cols as usize && target >= -(total as i32) {
                // A wide cell cut at the new edge would leave half a character.
                let last = &mut grid[Line(target)][Column(self.cols as usize - 1)];
                if last.flags.contains(Flags::WIDE_CHAR) {
                    *last = Cell::default();
                }
            }
        }
        if input.read(&mut [0])? != 0 {
            return Err(invalid());
        }
        Ok(PreparedHistory {
            grid,
            seq: self.seq,
            recent,
        })
    }

    /// Swap rows instead of cloning an entire decoded history.
    pub fn install_history(&mut self, mut ready: PreparedHistory) -> io::Result<()> {
        if !self.primary_screen()
            || ready.seq != self.seq
            || ready.recent != self.scrollback_lines()
            || ready.grid.columns() != self.cols as usize
            || ready.grid.screen_lines() != self.rows as usize
        {
            return Err(invalid());
        }
        let current = self.term.grid_mut();
        for index in -(ready.recent as i32)..self.rows as i32 {
            std::mem::swap(&mut ready.grid[Line(index)], &mut current[Line(index)]);
        }
        std::mem::swap(&mut ready.grid.cursor, &mut current.cursor);
        std::mem::swap(&mut ready.grid.saved_cursor, &mut current.saved_cursor);
        *current = ready.grid;
        self.seq = self.seq.saturating_add(1);
        Ok(())
    }
}

struct LimitedCell<'a>(&'a mut Vec<u8>);
impl Write for LimitedCell<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0.len().saturating_add(buf.len()) > CELL_LIMIT {
            return Err(invalid());
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bytes(screen: &Screen) -> Vec<u8> {
        let mut out = vec![];
        screen.write_history(&mut out).unwrap();
        out
    }
    fn terminal() -> Screen {
        let mut s = Screen::new(3, 24, 16);
        s.feed("\u{1b}[1;31mα界e\u{301}\u{1b}[m\r\nsecond\r\nthird\r\nfourth\r\nfifth".as_bytes());
        s
    }
    fn width_change(from: u16, to: u16, text: &str) -> (Screen, io::Result<()>, usize) {
        let mut s = Screen::new(3, from, 16);
        s.feed(text.as_bytes());
        let n = s.scrollback_lines();
        let saved = bytes(&s);
        s.trim_history(0).unwrap();
        s.resize(3, to);
        let result = s
            .prepare_history(&mut saved.as_slice(), n)
            .and_then(|ready| s.install_history(ready));
        (s, result, n)
    }
    fn history_text(s: &Screen) -> Vec<String> {
        (-(s.scrollback_lines() as i32)..0)
            .map(|i| {
                let row = &s.term.grid()[Line(i)];
                (0..s.cols as usize)
                    .map(|c| row[Column(c)].c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }
    #[test]
    fn history_is_padded_when_the_terminal_gets_wider() {
        let (s, result, n) = width_change(8, 12, "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix");
        result.unwrap();
        assert_eq!(s.scrollback_lines(), n);
        assert_eq!(history_text(&s), ["one", "two", "three"]);
    }
    #[test]
    fn history_is_cut_when_the_terminal_gets_narrower() {
        let (s, result, _) = width_change(12, 4, "abcdefgh\r\nijklmnop\r\nq\r\nr\r\ns\r\nt");
        result.unwrap();
        assert_eq!(history_text(&s), ["abcd", "ijkl", "q"]);
    }
    #[test]
    fn a_wide_cell_cut_at_the_new_edge_is_dropped() {
        let (s, result, _) = width_change(8, 3, "ab界\r\nx\r\ny\r\nz\r\nw");
        result.unwrap();
        assert_eq!(history_text(&s)[0], "ab");
    }
    #[test]
    fn a_header_with_zero_width_is_rejected() {
        let mut s = terminal();
        let n = s.scrollback_lines();
        let mut saved = bytes(&s);
        saved[8] = 0;
        saved[9] = 0;
        s.trim_history(0).unwrap();
        assert!(s.prepare_history(&mut saved.as_slice(), n).is_err());
    }
    #[test]
    fn history_roundtrip_preserves_grid_and_newer_output() {
        let mut s = terminal();
        let mut reference = terminal();
        let saved = bytes(&s);
        let n = s.scrollback_lines();
        let visible = s.snapshot().lines;
        assert_eq!(s.trim_history(0).unwrap(), n);
        assert_eq!(s.snapshot().lines, visible);
        s.feed(b"\r\nnew");
        reference.feed(b"\r\nnew");
        let ready = s.prepare_history(&mut saved.as_slice(), n).unwrap();
        s.install_history(ready).unwrap();
        assert_eq!(bytes(&s), bytes(&reference));
        assert_eq!(s.snapshot().lines, reference.snapshot().lines);
        s.feed(b" next");
        reference.feed(b" next");
        assert_eq!(s.snapshot().lines, reference.snapshot().lines);
    }
    #[test]
    fn bad_or_stale_history_never_changes_the_live_terminal() {
        let mut s = terminal();
        let mut data = bytes(&s);
        let n = s.trim_history(0).unwrap();
        let before = s.snapshot();
        for end in [0, 14, data.len() - 1] {
            assert!(s.prepare_history(&mut &data[..end], n).is_err());
        }
        let stale = s.prepare_history(&mut data.as_slice(), n).unwrap();
        data[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(s.prepare_history(&mut data.as_slice(), n).is_err());
        assert_eq!(s.snapshot(), before);
        s.feed(b"!");
        assert!(s.install_history(stale).is_err());
        assert_eq!(s.scrollback_lines(), 0);
    }
    #[test]
    fn compact_preserves_visible_and_future_history() {
        let mut s = terminal();
        let visible = s.snapshot().lines;
        assert_eq!(s.trim_history(24 * size_of::<Cell>() as u64).unwrap(), 1);
        assert_eq!(s.scrollback_lines(), 1);
        assert_eq!(s.snapshot().lines, visible);
        s.feed(b"\r\nnext");
        assert_eq!(s.scrollback_lines(), 2);
        s.feed(b"\x1b[?1049h");
        assert!(s.trim_history(0).is_err());
    }
}
