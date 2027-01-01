//! Keyboard editing uses UTF-8 boundaries. The scroll and cursor are local to the TUI.
use super::{CanvasView, PatternsStudio, StudioFocus, draft};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    widgets::Paragraph,
};

impl PatternsStudio {
    pub(super) fn begin_source(&mut self) {
        if let Err(e) = self.ensure_writable() {
            self.notice = e;
            return;
        }
        self.focus = StudioFocus::Canvas;
        self.view = CanvasView::Toml;
        self.source_editing = true;
    }

    pub fn paste_source(&mut self, text: &str) {
        if !self.source_editing {
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        if draft.source().len().saturating_add(text.len()) > poimen_domain::flow::MAX_DOCUMENT_BYTES
        {
            self.notice = "Draft exceeds 1 MiB".into();
            return;
        }
        let mut source = draft.source().to_owned();
        let at = draft.cursor();
        source.insert_str(at, text);
        if let Err(e) = draft.edit(source, at + text.len(), &self.config) {
            self.notice = e;
        }
        self.sync_from_draft();
    }

    pub(super) fn source_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.source_editing = false;
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let text = draft.source();
        let cursor = draft.cursor();
        let prev = text[..cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let next = cursor + text[cursor..].chars().next().map_or(0, char::len_utf8);
        let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
        let end = cursor + text[cursor..].find('\n').unwrap_or(text.len() - cursor);
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let offset = match key.code {
            KeyCode::Left => Some(prev),
            KeyCode::Right => Some(next),
            KeyCode::Home => Some(if control { 0 } else { start }),
            KeyCode::End => Some(if control { text.len() } else { end }),
            KeyCode::Up | KeyCode::Down => {
                let line = if key.code == KeyCode::Up {
                    if start == 0 {
                        return;
                    }
                    let stop = start - 1;
                    let begin = text[..stop].rfind('\n').map_or(0, |i| i + 1);
                    begin..stop
                } else {
                    if end == text.len() {
                        return;
                    }
                    let begin = end + 1;
                    begin..text[begin..].find('\n').map_or(text.len(), |i| begin + i)
                };
                let column = text[start..cursor].chars().count();
                Some(
                    text[line.clone()]
                        .char_indices()
                        .nth(column)
                        .map_or(line.end, |(i, _)| line.start + i),
                )
            }
            _ => None,
        };
        if let Some(pos) = offset {
            draft.set_cursor(pos);
            return;
        }
        let (range, insert) = match key.code {
            KeyCode::Enter => (cursor..cursor, "\n".to_owned()),
            KeyCode::Tab => (cursor..cursor, "    ".to_owned()),
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                (cursor..cursor, c.to_string())
            }
            KeyCode::Backspace if prev != cursor => (prev..cursor, String::new()),
            KeyCode::Delete if next != cursor => (cursor..next, String::new()),
            _ => return,
        };
        let offset = range.start + insert.len();
        let mut text = text.to_owned();
        text.replace_range(range, &insert);
        if let Err(e) = draft.edit(text, offset, &self.config) {
            self.notice = e;
        }
        self.sync_from_draft();
    }

    pub(super) fn jump_to_source(&mut self) {
        if let Some(draft) = self.draft.as_mut() {
            let path = self
                .diagnostics
                .iter()
                .find(|d| d.is_error())
                .map(|d| d.path.clone())
                .unwrap_or_else(|| format!("nodes[{}].id", self.selected_node));
            if let Some(span) = draft::field_span(draft.source(), &path) {
                draft.set_cursor(span.start);
                self.scroll_y = draft.source()[..span.start]
                    .lines()
                    .count()
                    .saturating_sub(1);
            }
        }
        self.view = CanvasView::Toml;
    }

    pub(super) fn render_source(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let Some(draft) = self.draft.as_ref() else {
            return;
        };
        let prefix = &draft.source()[..draft.cursor()];
        let line = prefix.bytes().filter(|c| *c == b'\n').count();
        let column = ratatui::text::Line::raw(prefix.rsplit('\n').next().unwrap_or("")).width();
        let mut horizontal = 0;
        if self.source_editing && area.width > 0 && area.height > 0 {
            self.scroll_y = self
                .scroll_y
                .min(line)
                .max((line + 1).saturating_sub(area.height.into()));
            horizontal = (column + 1).saturating_sub(area.width.into());
            frame.set_cursor_position(Position::new(
                area.x + (column - horizontal) as u16,
                area.y + (line - self.scroll_y) as u16,
            ));
        }
        let visible = draft
            .source()
            .split('\n')
            .skip(self.scroll_y)
            .take(area.height.into())
            .map(ratatui::text::Line::raw)
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(visible).scroll((0, horizontal.min(u16::MAX.into()) as u16)),
            area,
        );
    }
}
