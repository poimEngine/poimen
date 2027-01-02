//! Text selection, visual copy-mode cursor motion, and viewport text extraction for PTY panes (#640).

use poimen_domain::session::SessionId;
use poimen_protocol::holder::{ScreenRow, ScreenSnapshot};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

/// Granularity of an active pane selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    /// Character-wise selection between anchor and cursor cells.
    Char,
    /// Whole-line selection between anchor row and cursor row.
    Line,
}

/// 0-based viewport cell coordinates inside a terminal pane's inner area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct CellPos {
    pub row: usize,
    pub col: usize,
}

/// Cursor motion inside `FocusMode::History` visual copy-mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCursorMove {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
    WordForward,
    WordBack,
}

/// Active mouse or keyboard visual selection on a terminal pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneSelection {
    pub session: SessionId,
    pub mode: SelectionMode,
    pub anchor: CellPos,
    pub cursor: CellPos,
    /// True while a mouse drag is still in progress.
    pub active_drag: bool,
}

impl PaneSelection {
    pub fn start_drag(session: SessionId, pos: CellPos) -> Self {
        Self {
            session,
            mode: SelectionMode::Char,
            anchor: pos,
            cursor: pos,
            active_drag: true,
        }
    }

    pub fn start_visual(session: SessionId, mode: SelectionMode, pos: CellPos) -> Self {
        Self {
            session,
            mode,
            anchor: pos,
            cursor: pos,
            active_drag: false,
        }
    }

    /// Return `(start, end)` ordered so `start <= end`.
    pub fn normalized(&self) -> (CellPos, CellPos) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// True if the mouse drag moved away from its anchor (i.e. not a plain click).
    pub fn is_non_empty_drag(&self) -> bool {
        self.mode == SelectionMode::Line || self.anchor != self.cursor
    }

    /// Whether display cell `(row, col)` lies inside the selection.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let (start, end) = self.normalized();
        if row < start.row || row > end.row {
            return false;
        }
        match self.mode {
            SelectionMode::Line => true,
            SelectionMode::Char => {
                if start.row == end.row {
                    col >= start.col && col <= end.col
                } else if row == start.row {
                    col >= start.col
                } else if row == end.row {
                    col <= end.col
                } else {
                    true
                }
            }
        }
    }
}

/// Flatten a `ScreenRow` into `(display_col, display_width, grapheme)` entries.
fn row_cells(row: &ScreenRow) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut col = 0usize;
    for run in &row.runs {
        for g in Span::raw(run.text.as_str()).styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            out.push((col, w, g.symbol.to_owned()));
            col += w;
        }
    }
    out
}

/// Extract plain text for `sel` from `snap`, respecting wide Unicode graphemes and trimming
/// trailing spaces per line.
pub fn extract_text(snap: &ScreenSnapshot, sel: &PaneSelection) -> String {
    let (start, end) = sel.normalized();
    if snap.lines.is_empty() || start.row >= snap.lines.len() {
        return String::new();
    }
    let last_row = end.row.min(snap.lines.len() - 1);
    let mut lines = Vec::with_capacity(last_row - start.row + 1);
    for row_idx in start.row..=last_row {
        let cells = row_cells(&snap.lines[row_idx]);
        let mut line = String::new();
        for (col, width, sym) in cells {
            let end_col = col.saturating_add(width.saturating_sub(1));
            let selected = sel.contains(row_idx, col) || sel.contains(row_idx, end_col);
            if selected {
                line.push_str(&sym);
            }
        }
        lines.push(line.trim_end_matches(' ').to_owned());
    }
    lines.join("\n")
}

/// Plain text of a single row, used for word motions (`w`/`b`/`$`).
fn row_plain_cells(snap: &ScreenSnapshot, row: usize) -> Vec<(usize, String)> {
    snap.lines
        .get(row)
        .map(|r| {
            row_cells(r)
                .into_iter()
                .map(|(col, _, sym)| (col, sym))
                .collect()
        })
        .unwrap_or_default()
}

fn is_word_char(sym: &str) -> bool {
    sym.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Move a visual copy-mode cursor within `snap`, returning `(new_pos, scroll_delta)` where
/// positive `scroll_delta` means scroll up into older history and negative means scroll down.
pub fn move_cursor(
    snap: &ScreenSnapshot,
    pos: CellPos,
    motion: HistoryCursorMove,
) -> (CellPos, i32) {
    let max_row = usize::from(snap.rows).saturating_sub(1);
    let max_col = usize::from(snap.cols).saturating_sub(1);
    let row = pos.row.min(max_row);
    let col = pos.col.min(max_col);

    match motion {
        HistoryCursorMove::Left => (
            CellPos {
                row,
                col: col.saturating_sub(1),
            },
            0,
        ),
        HistoryCursorMove::Right => (
            CellPos {
                row,
                col: (col + 1).min(max_col),
            },
            0,
        ),
        HistoryCursorMove::Up => {
            if row == 0 {
                (CellPos { row: 0, col }, 1)
            } else {
                (CellPos { row: row - 1, col }, 0)
            }
        }
        HistoryCursorMove::Down => {
            if row >= max_row {
                (CellPos { row: max_row, col }, -1)
            } else {
                (CellPos { row: row + 1, col }, 0)
            }
        }
        HistoryCursorMove::LineStart => (CellPos { row, col: 0 }, 0),
        HistoryCursorMove::LineEnd => {
            let cells = row_plain_cells(snap, row);
            let last_non_space = cells
                .iter()
                .rev()
                .find(|(_, s)| !s.trim().is_empty())
                .map(|(c, _)| (*c).min(max_col))
                .unwrap_or(0);
            (
                CellPos {
                    row,
                    col: last_non_space,
                },
                0,
            )
        }
        HistoryCursorMove::WordForward => {
            let cells = row_plain_cells(snap, row);
            let idx = cells
                .iter()
                .position(|(c, _)| *c >= col)
                .unwrap_or(cells.len());
            if idx >= cells.len() {
                return (CellPos { row, col }, 0);
            }
            let start_word = is_word_char(&cells[idx].1);
            let mut i = idx;
            while i < cells.len()
                && !cells[i].1.trim().is_empty()
                && is_word_char(&cells[i].1) == start_word
            {
                i += 1;
            }
            while i < cells.len() && cells[i].1.trim().is_empty() {
                i += 1;
            }
            let next_col = cells
                .get(i)
                .map(|(c, _)| (*c).min(max_col))
                .unwrap_or_else(|| cells.last().map_or(col, |(c, _)| (*c).min(max_col)));
            (CellPos { row, col: next_col }, 0)
        }
        HistoryCursorMove::WordBack => {
            let cells = row_plain_cells(snap, row);
            let mut i = cells.iter().rposition(|(c, _)| *c < col).unwrap_or(0);
            if cells.is_empty() || col == 0 {
                return (CellPos { row, col: 0 }, 0);
            }
            while i > 0 && cells[i].1.trim().is_empty() {
                i -= 1;
            }
            let target_word = is_word_char(&cells[i].1);
            while i > 0
                && !cells[i - 1].1.trim().is_empty()
                && is_word_char(&cells[i - 1].1) == target_word
            {
                i -= 1;
            }
            let next_col = cells[i].0.min(max_col);
            (CellPos { row, col: next_col }, 0)
        }
    }
}

/// Build styled spans for one screen row, applying selection and optional visual cursor highlight.
pub fn styled_row_spans(
    row: &ScreenRow,
    row_idx: usize,
    sel: Option<&PaneSelection>,
    cursor: Option<CellPos>,
    style_of: impl Fn(&poimen_protocol::holder::ScreenRun) -> Style,
    selection_style: Style,
) -> Vec<Span<'static>> {
    if sel.is_none() && cursor.is_none() {
        return row
            .runs
            .iter()
            .map(|r| Span::styled(r.text.clone(), style_of(r)))
            .collect();
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    let cursor_col = cursor.and_then(|c| (c.row == row_idx).then_some(c.col));
    for run in &row.runs {
        let base = style_of(run);
        let mut buf = String::new();
        let mut cur_style: Option<Style> = None;
        for g in Span::raw(run.text.as_str()).styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            let end_col = col.saturating_add(w.saturating_sub(1));
            let is_cursor = cursor_col.is_some_and(|cc| cc >= col && cc <= end_col);
            let is_selected =
                sel.is_some_and(|s| s.contains(row_idx, col) || s.contains(row_idx, end_col));
            let st = if is_cursor {
                selection_style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else if is_selected {
                selection_style
            } else {
                base
            };
            if cur_style == Some(st) {
                buf.push_str(g.symbol);
            } else {
                if let Some(prev) = cur_style.take() {
                    spans.push(Span::styled(std::mem::take(&mut buf), prev));
                }
                buf.push_str(g.symbol);
                cur_style = Some(st);
            }
            col += w;
        }
        if let Some(prev) = cur_style {
            spans.push(Span::styled(buf, prev));
        }
    }
    // If cursor sits past the end of a short/empty row, render a visible cursor block.
    if let Some(cc) = cursor_col
        && cc >= col
    {
        if cc > col {
            spans.push(Span::raw(" ".repeat(cc - col)));
        }
        spans.push(Span::styled(
            " ",
            selection_style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::holder::{ScreenColor, ScreenRun};

    fn make_snap(lines: &[&str], cols: u16) -> ScreenSnapshot {
        ScreenSnapshot {
            seq: 1,
            output_offset: 0,
            rows: lines.len() as u16,
            cols,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            alt_screen: false,
            mouse_reporting: false,
            mouse_sgr: false,
            lines: lines
                .iter()
                .map(|text| ScreenRow {
                    runs: vec![ScreenRun {
                        text: (*text).to_string(),
                        fg: ScreenColor::Default,
                        bg: ScreenColor::Default,
                        flags: 0,
                    }],
                })
                .collect(),
        }
    }

    #[test]
    fn extracts_single_multi_line_reversed_and_wide_unicode_selections() {
        let sid = SessionId::new(1);
        let snap = make_snap(&["hello world   ", "cargo test --lib", "日本語 abc"], 24);

        // Single-line char selection (reversed drag from col 10 back to col 6).
        let sel = PaneSelection {
            session: sid,
            mode: SelectionMode::Char,
            anchor: CellPos { row: 0, col: 10 },
            cursor: CellPos { row: 0, col: 6 },
            active_drag: false,
        };
        assert_eq!(extract_text(&snap, &sel), "world");

        // Multi-line char selection trims trailing spaces.
        let multi = PaneSelection {
            session: sid,
            mode: SelectionMode::Char,
            anchor: CellPos { row: 0, col: 6 },
            cursor: CellPos { row: 1, col: 9 },
            active_drag: false,
        };
        assert_eq!(extract_text(&snap, &multi), "world\ncargo test");

        // Line-wise selection grabs entire rows cleanly.
        let lines = PaneSelection {
            session: sid,
            mode: SelectionMode::Line,
            anchor: CellPos { row: 2, col: 2 },
            cursor: CellPos { row: 1, col: 0 },
            active_drag: false,
        };
        assert_eq!(extract_text(&snap, &lines), "cargo test --lib\n日本語 abc");

        // Wide CJK graphemes (2 display columns each): cols 0..=5 cover "日本語".
        let wide = PaneSelection {
            session: sid,
            mode: SelectionMode::Char,
            anchor: CellPos { row: 2, col: 0 },
            cursor: CellPos { row: 2, col: 5 },
            active_drag: false,
        };
        assert_eq!(extract_text(&snap, &wide), "日本語");
    }

    #[test]
    fn visual_cursor_motions_move_by_word_line_and_scroll_edges() {
        let snap = make_snap(&["cargo test --lib  ", "second line"], 20);
        let (p, d) = move_cursor(
            &snap,
            CellPos { row: 0, col: 0 },
            HistoryCursorMove::WordForward,
        );
        assert_eq!((p, d), (CellPos { row: 0, col: 6 }, 0));
        let (p, d) = move_cursor(&snap, p, HistoryCursorMove::WordForward);
        assert_eq!((p, d), (CellPos { row: 0, col: 11 }, 0));
        let (p, d) = move_cursor(&snap, p, HistoryCursorMove::WordBack);
        assert_eq!((p, d), (CellPos { row: 0, col: 6 }, 0));
        let (p, d) = move_cursor(&snap, p, HistoryCursorMove::LineEnd);
        assert_eq!((p, d), (CellPos { row: 0, col: 15 }, 0));
        let (p, d) = move_cursor(&snap, p, HistoryCursorMove::LineStart);
        assert_eq!((p, d), (CellPos { row: 0, col: 0 }, 0));
        // Crossing top/bottom returns scroll deltas.
        let (p, d) = move_cursor(&snap, CellPos { row: 0, col: 3 }, HistoryCursorMove::Up);
        assert_eq!((p, d), (CellPos { row: 0, col: 3 }, 1));
        let (p, d) = move_cursor(&snap, CellPos { row: 1, col: 3 }, HistoryCursorMove::Down);
        assert_eq!((p, d), (CellPos { row: 1, col: 3 }, -1));
    }
}
