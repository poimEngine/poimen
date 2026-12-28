//! Renderer-independent terminal screen model backed by `alacritty_terminal` and `vte`.

mod history;
pub use history::PreparedHistory;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::{Config as TermConfig, TermMode};
use alacritty_terminal::vte::ansi::{Color as VteColor, NamedColor, Processor, StdSyncHandler};

/// Style attribute bitflags for a terminal run.
pub const FLAG_BOLD: u8 = 1 << 0;
pub const FLAG_DIM: u8 = 1 << 1;
pub const FLAG_ITALIC: u8 = 1 << 2;
pub const FLAG_UNDERLINE: u8 = 1 << 3;
pub const FLAG_INVERSE: u8 = 1 << 4;
pub const FLAG_STRIKEOUT: u8 = 1 << 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub flags: u8,
}

impl Style {
    pub fn is_default(self) -> bool {
        self.fg == Color::Default && self.bg == Color::Default && self.flags == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub style: Style,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub runs: Vec<Run>,
}

impl Row {
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for run in &self.runs {
            out.push_str(&run.text);
        }
        out
    }
}

/// Complete visible terminal state at a monotonic sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub seq: u64,
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cursor_visible: bool,
    pub alt_screen: bool,
    pub mouse_reporting: bool,
    pub mouse_sgr: bool,
    pub scrollback_lines: usize,
    pub lines: Vec<Row>,
}

impl Snapshot {
    /// Visible rows as plain UTF-8 strings (trailing default spaces already trimmed).
    pub fn plain_lines(&self) -> Vec<String> {
        self.lines.iter().map(Row::plain_text).collect()
    }
}

struct TermSize {
    rows: usize,
    cols: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Stateful VT100/xterm terminal emulator exposing only snapshots and monotonic sequence numbers.
pub struct Screen {
    term: Term<VoidListener>,
    parser: Processor<StdSyncHandler>,
    /// Incomplete UTF-8 tail buffered across `feed` calls to work around `vte` 0.15's
    /// `advance_partial_utf8` bug (which skips trailing valid ASCII bytes in the 4-byte scratch buffer).
    pending_utf8: [u8; 3],
    pending_utf8_len: usize,
    rows: u16,
    cols: u16,
    seq: u64,
    history_limit: usize,
}

impl Screen {
    /// Create a screen of `rows x cols` (clamped to at least `1 x 1`) with bounded scrollback history.
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let cfg = TermConfig {
            scrolling_history: scrollback,
            ..TermConfig::default()
        };
        let size = TermSize {
            rows: rows as usize,
            cols: cols as usize,
        };
        Self {
            term: Term::new(cfg, &size, VoidListener),
            parser: Processor::new(),
            pending_utf8: [0; 3],
            pending_utf8_len: 0,
            rows,
            cols,
            seq: 0,
            history_limit: scrollback,
        }
    }

    /// Feed raw PTY bytes (UTF-8 and VT escape sequences, arbitrarily fragmented).
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.pending_utf8_len == 0 {
            let tail = incomplete_utf8_tail(bytes);
            let complete = &bytes[..bytes.len() - tail];
            if !complete.is_empty() {
                self.parser.advance(&mut self.term, complete);
            }
            if tail > 0 {
                self.pending_utf8[..tail].copy_from_slice(&bytes[bytes.len() - tail..]);
                self.pending_utf8_len = tail;
            }
        } else {
            let mut combined = Vec::with_capacity(self.pending_utf8_len + bytes.len());
            combined.extend_from_slice(&self.pending_utf8[..self.pending_utf8_len]);
            combined.extend_from_slice(bytes);
            self.pending_utf8_len = 0;
            let tail = incomplete_utf8_tail(&combined);
            let complete = &combined[..combined.len() - tail];
            if !complete.is_empty() {
                self.parser.advance(&mut self.term, complete);
            }
            if tail > 0 {
                self.pending_utf8[..tail].copy_from_slice(&combined[combined.len() - tail..]);
                self.pending_utf8_len = tail;
            }
        }
        self.seq = self.seq.saturating_add(1);
    }

    /// Resize the visible grid (clamped to at least `1 x 1`).
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if self.rows == rows && self.cols == cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        self.term.resize(TermSize {
            rows: rows as usize,
            cols: cols as usize,
        });
        self.seq = self.seq.saturating_add(1);
    }

    pub fn size(&self) -> (u16, u16) {
        (self.rows, self.cols)
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn scrollback_lines(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Estimated heap bytes occupied by the retained VT scrollback grid cells.
    pub fn estimated_scrollback_bytes(&self) -> u64 {
        let cell_bytes = std::mem::size_of::<alacritty_terminal::term::cell::Cell>() as u64;
        (self.scrollback_lines() as u64)
            .saturating_mul(self.cols as u64)
            .saturating_mul(cell_bytes)
    }

    /// Extract the current visible screen as styled runs plus cursor and mode metadata.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_at(0)
    }

    /// Like [`Screen::snapshot`], but `scroll` lines up into the history (clamped to it).
    /// The cursor is hidden whenever the view is scrolled.
    pub fn snapshot_at(&self, scroll: usize) -> Snapshot {
        let grid = self.term.grid();
        let mode = *self.term.mode();
        let scroll = scroll.min(grid.history_size());
        let mut lines = Vec::with_capacity(self.rows as usize);

        for row_idx in 0..self.rows {
            let line = Line(row_idx as i32 - scroll as i32);
            let mut runs: Vec<Run> = Vec::new();
            for col_idx in 0..self.cols {
                let cell = &grid[line][Column(col_idx as usize)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let style = cell_style(cell.fg, cell.bg, cell.flags);
                let mut glyph = String::new();
                if cell.flags.contains(Flags::HIDDEN) {
                    glyph.push(' ');
                } else {
                    glyph.push(cell.c);
                    if let Some(zw) = cell.zerowidth() {
                        for &ch in zw {
                            glyph.push(ch);
                        }
                    }
                }
                if let Some(last) = runs.last_mut()
                    && last.style == style
                {
                    last.text.push_str(&glyph);
                } else {
                    runs.push(Run { text: glyph, style });
                }
            }
            trim_trailing_default_spaces(&mut runs);
            lines.push(Row { runs });
        }

        let cursor = grid.cursor.point;
        let cursor_row = cursor.line.0.clamp(0, self.rows.saturating_sub(1) as i32) as u16;
        let cursor_col = cursor.column.0.min(self.cols.saturating_sub(1) as usize) as u16;

        Snapshot {
            seq: self.seq,
            rows: self.rows,
            cols: self.cols,
            cursor_row,
            cursor_col,
            cursor_visible: scroll == 0 && mode.contains(TermMode::SHOW_CURSOR),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            mouse_reporting: mode.intersects(TermMode::MOUSE_MODE),
            mouse_sgr: mode.contains(TermMode::SGR_MOUSE),
            scrollback_lines: grid.history_size(),
            lines,
        }
    }
}

impl Screen {
    /// Lines (0 = top visible row, negative = history) holding a match for `pattern`,
    /// oldest first, at most `max` of them. A pattern without capitals ignores case.
    pub fn find(&self, pattern: &str, max: usize) -> Result<Vec<i32>, String> {
        let mut regex = RegexSearch::new(pattern).map_err(|e| e.to_string())?;
        let grid = self.term.grid();
        let last = Point::new(Line(self.rows as i32 - 1), Column(self.cols as usize - 1));
        let mut start = Point::new(Line(-(grid.history_size() as i32)), Column(0));
        let mut out = Vec::new();
        while out.len() < max && start.line <= last.line {
            let Some(m) = self.term.regex_search_right(&mut regex, start, last) else {
                break;
            };
            // regex_search_right wraps to the top when nothing is left below.
            if m.start().line < start.line {
                break;
            }
            out.push(m.start().line.0);
            start = Point::new(m.end().line + 1, Column(0));
        }
        Ok(out)
    }
}

fn incomplete_utf8_tail(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let max_check = len.min(3);
    for tail in 1..=max_check {
        let b = bytes[len - tail];
        let expected = if (0xC2..=0xDF).contains(&b) {
            2
        } else if (0xE0..=0xEF).contains(&b) {
            3
        } else if (0xF0..=0xF4).contains(&b) {
            4
        } else {
            continue;
        };
        if tail < expected
            && bytes[len - tail + 1..]
                .iter()
                .all(|&c| (0x80..=0xBF).contains(&c))
        {
            return tail;
        }
    }
    0
}

fn trim_trailing_default_spaces(runs: &mut Vec<Run>) {
    while let Some(last) = runs.last_mut() {
        if !last.style.is_default() {
            break;
        }
        let trimmed_len = last.text.trim_end_matches(' ').len();
        last.text.truncate(trimmed_len);
        if last.text.is_empty() {
            runs.pop();
        } else {
            break;
        }
    }
}

fn cell_style(fg: VteColor, bg: VteColor, flags: Flags) -> Style {
    let mut out_flags = 0u8;
    if flags.contains(Flags::BOLD) {
        out_flags |= FLAG_BOLD;
    }
    if flags.contains(Flags::DIM)
        || matches!(
            fg,
            VteColor::Named(
                NamedColor::DimBlack
                    | NamedColor::DimRed
                    | NamedColor::DimGreen
                    | NamedColor::DimYellow
                    | NamedColor::DimBlue
                    | NamedColor::DimMagenta
                    | NamedColor::DimCyan
                    | NamedColor::DimWhite
                    | NamedColor::DimForeground
            )
        )
    {
        out_flags |= FLAG_DIM;
    }
    if flags.contains(Flags::ITALIC) {
        out_flags |= FLAG_ITALIC;
    }
    if flags.intersects(Flags::ALL_UNDERLINES) {
        out_flags |= FLAG_UNDERLINE;
    }
    if flags.contains(Flags::INVERSE) {
        out_flags |= FLAG_INVERSE;
    }
    if flags.contains(Flags::STRIKEOUT) {
        out_flags |= FLAG_STRIKEOUT;
    }
    Style {
        fg: map_color(fg, true),
        bg: map_color(bg, false),
        flags: out_flags,
    }
}

fn map_color(c: VteColor, is_fg: bool) -> Color {
    match c {
        VteColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        VteColor::Indexed(idx) => Color::Indexed(idx),
        VteColor::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => Color::Indexed(0),
            NamedColor::Red | NamedColor::DimRed => Color::Indexed(1),
            NamedColor::Green | NamedColor::DimGreen => Color::Indexed(2),
            NamedColor::Yellow | NamedColor::DimYellow => Color::Indexed(3),
            NamedColor::Blue | NamedColor::DimBlue => Color::Indexed(4),
            NamedColor::Magenta | NamedColor::DimMagenta => Color::Indexed(5),
            NamedColor::Cyan | NamedColor::DimCyan => Color::Indexed(6),
            NamedColor::White | NamedColor::DimWhite => Color::Indexed(7),
            NamedColor::BrightBlack => Color::Indexed(8),
            NamedColor::BrightRed => Color::Indexed(9),
            NamedColor::BrightGreen => Color::Indexed(10),
            NamedColor::BrightYellow => Color::Indexed(11),
            NamedColor::BrightBlue => Color::Indexed(12),
            NamedColor::BrightMagenta => Color::Indexed(13),
            NamedColor::BrightCyan => Color::Indexed(14),
            NamedColor::BrightWhite => Color::Indexed(15),
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground
                if is_fg =>
            {
                Color::Default
            }
            NamedColor::Background if !is_fg => Color::Default,
            _ => Color::Default,
        },
    }
}

#[cfg(test)]
mod palette_tests {
    use super::*;
    #[test]
    fn dim_colors_keep_the_base_palette_and_attenuation() {
        let dim = [
            NamedColor::DimBlack,
            NamedColor::DimRed,
            NamedColor::DimGreen,
            NamedColor::DimYellow,
            NamedColor::DimBlue,
            NamedColor::DimMagenta,
            NamedColor::DimCyan,
            NamedColor::DimWhite,
        ];
        for (index, color) in dim.into_iter().enumerate() {
            let style = cell_style(
                VteColor::Named(color),
                VteColor::Named(NamedColor::Background),
                Flags::empty(),
            );
            assert_eq!(style.fg, Color::Indexed(index as u8));
            assert_ne!(style.flags & FLAG_DIM, 0);
        }
        assert_eq!(
            map_color(VteColor::Named(NamedColor::BrightWhite), true),
            Color::Indexed(15)
        );
    }
}
