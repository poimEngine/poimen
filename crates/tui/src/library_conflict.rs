//! Keyboard review of immutable heads, shared with the CLI's resolution path.
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use poimen_sdk::library_mesh::Review;
use ratatui::{Terminal, backend::CrosstermBackend, widgets::Paragraph};
use std::io;

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Left,
    Right,
    Merged,
}

/// Return the reviewed resolution only after the operator confirms it.
pub fn review(review: &Review, merged: Option<&str>) -> io::Result<Option<Choice>> {
    terminal::enable_raw_mode()?;
    let _guard = Restore;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let diff = review.lines();
    let candidate = merged.map(|text| {
        std::iter::once(format!(
            "Merged source for {} (left name and tags)",
            review.left.revision.name
        ))
        .chain(text.lines().map(|line| {
            line.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        }))
        .collect::<Vec<String>>()
    });
    let mut scroll = 0usize;
    let mut side = None;
    loop {
        let lines = if side == Some(Choice::Merged) {
            candidate.as_ref().unwrap_or(&diff)
        } else {
            &diff
        };
        term.draw(|f| {
            let mut body = f.area();
            body.height = body.height.saturating_sub(1);
            f.render_widget(
                Paragraph::new(
                    lines
                        .iter()
                        .skip(scroll)
                        .take(body.height as usize)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                body,
            );
            body.y += body.height;
            body.height = 1;
            let help = match side {
                Some(Choice::Right) => "Keep + side? Enter confirms, Esc returns",
                Some(Choice::Left) => "Keep - side? Enter confirms, Esc returns",
                Some(Choice::Merged) => "Merge this file? Enter confirms, Esc returns",
                None if candidate.is_some() => {
                    "Up/Down scroll   1 keep -   2 keep +   m merge file   q close"
                }
                None => "Up/Down scroll   1 keep -   2 keep +   q close",
            };
            f.render_widget(Paragraph::new(help), body);
        })?;
        if let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            match k.code {
                KeyCode::Esc if side.is_some() => side = None,
                KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
                KeyCode::Char('1') => side = Some(Choice::Left),
                KeyCode::Char('2') => side = Some(Choice::Right),
                KeyCode::Char('m') if candidate.is_some() => {
                    side = Some(Choice::Merged);
                    scroll = 0;
                }
                KeyCode::Enter if side.is_some() => return Ok(side),
                KeyCode::Up => scroll = scroll.saturating_sub(1),
                KeyCode::Down => scroll = (scroll + 1).min(lines.len().saturating_sub(1)),
                _ => (),
            }
        }
    }
}
