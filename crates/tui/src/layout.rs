//! Workspace shell layout and VT screen rendering with `ratatui` (supports 80x24, 140x40, TrueColor and plain ASCII).

use crate::focus::FocusMode;
use poimen_domain::session::SessionId;
use poimen_protocol::holder::{
    SCREEN_FLAG_BOLD, SCREEN_FLAG_DIM, SCREEN_FLAG_INVERSE, SCREEN_FLAG_ITALIC,
    SCREEN_FLAG_STRIKEOUT, SCREEN_FLAG_UNDERLINE, ScreenColor, ScreenSnapshot,
};
use poimen_protocol::{ExitInfo, StateInfo};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub state: StateInfo,
    pub attached_clients: u32,
    pub child_pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct ViewState {
    pub host_label: String,
    pub sessions: Vec<SessionSummary>,
    pub selected: usize,
    pub focus: FocusMode,
    pub prefix_armed: bool,
    pub sidebar_open: bool,
    pub screen: Option<ScreenSnapshot>,
    pub status_message: Option<String>,
    pub ascii_only: bool,
}

impl ViewState {
    pub fn active_session(&self) -> Option<&SessionSummary> {
        self.sessions.get(self.selected)
    }
}

/// Render the full workspace shell and return the inner `Rect` of the terminal pane (for PTY resize).
pub fn render(frame: &mut Frame<'_>, state: &ViewState) -> Rect {
    let area = frame.area();
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);

    render_top_bar(frame, vertical[0], state);

    let pane_area = if state.sidebar_open && vertical[1].width >= 48 {
        let sidebar_w = if vertical[1].width >= 120 { 28 } else { 22 };
        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_w), Constraint::Min(20)])
            .split(vertical[1]);
        render_sidebar(frame, horiz[0], state);
        horiz[1]
    } else {
        vertical[1]
    };

    let inner_pane = render_terminal_pane(frame, pane_area, state);
    render_footer(frame, vertical[2], state);
    inner_pane
}

fn render_top_bar(frame: &mut Frame<'_>, area: Rect, state: &ViewState) {
    let active_label = match state.active_session() {
        Some(s) => match s.child_pid {
            Some(pid) => format!("{} (pid {pid}) [{}]", s.id, short_state(&s.state)),
            None => format!("{} [{}]", s.id, short_state(&s.state)),
        },
        None => "no active session".to_string(),
    };
    let mode_label = match (state.focus, state.prefix_armed) {
        (FocusMode::Pty, true) => "PREFIX Ctrl-b",
        (FocusMode::Pty, false) => "PTY",
        (FocusMode::Nav, _) => "NAV",
    };
    let bar_style = if state.ascii_only {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
            .bg(Color::Rgb(24, 30, 42))
            .fg(Color::Rgb(220, 228, 240))
    };
    let mode_style = if state.ascii_only {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else if state.prefix_armed {
        Style::default()
            .bg(Color::Rgb(210, 150, 40))
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else if state.focus == FocusMode::Pty {
        Style::default()
            .bg(Color::Rgb(46, 139, 87))
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .bg(Color::Rgb(70, 110, 180))
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };

    let line = Line::from(vec![
        Span::styled(" poimen ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!("| {} | {} | ", state.host_label, active_label)),
        Span::styled(format!(" {mode_label} "), mode_style),
    ]);
    frame.render_widget(Paragraph::new(line).style(bar_style), area);
}

const ASCII_BORDER: border::Set<'static> = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

fn render_sidebar(frame: &mut Frame<'_>, area: Rect, state: &ViewState) {
    let border_set = if state.ascii_only {
        ASCII_BORDER
    } else {
        border::ROUNDED
    };
    let focused = state.focus == FocusMode::Nav;
    let border_style = if state.ascii_only {
        Style::default()
    } else if focused {
        Style::default().fg(Color::Rgb(96, 165, 250))
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(format!(" Sessions ({}) ", state.sessions.len()));

    let mut lines = Vec::new();
    if state.sessions.is_empty() {
        lines.push(Line::from(" (none)"));
        lines.push(Line::from(" Ctrl-b n: new"));
    } else {
        for (idx, s) in state.sessions.iter().enumerate() {
            let marker = if idx == state.selected { ">" } else { " " };
            let pid = s
                .child_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let row = format!("{marker} {} [{}] {pid}", s.id, short_state(&s.state));
            let row_style = if idx == state.selected {
                if state.ascii_only {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(Color::Rgb(40, 52, 72))
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                }
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(row, row_style)));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_terminal_pane(frame: &mut Frame<'_>, area: Rect, state: &ViewState) -> Rect {
    let border_set = if state.ascii_only {
        ASCII_BORDER
    } else {
        border::ROUNDED
    };
    let focused = state.focus == FocusMode::Pty;
    let border_style = if state.ascii_only {
        Style::default()
    } else if state.prefix_armed {
        Style::default().fg(Color::Rgb(210, 150, 40))
    } else if focused {
        Style::default().fg(Color::Rgb(74, 222, 128))
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title = match state.active_session() {
        Some(s) => match s.child_pid {
            Some(pid) => format!(" {} (pid {pid}) ", s.id),
            None => format!(" {} ", s.id),
        },
        None => " Terminal ".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);

    if let Some(ref snap) = state.screen {
        let mut lines = Vec::with_capacity(inner.height as usize);
        for row in snap.lines.iter().take(inner.height as usize) {
            if row.runs.is_empty() {
                lines.push(Line::default());
            } else {
                let spans: Vec<Span<'_>> = row
                    .runs
                    .iter()
                    .map(|r| {
                        let style = if state.ascii_only {
                            ascii_style(r.flags)
                        } else {
                            vt_style(r.fg, r.bg, r.flags)
                        };
                        Span::styled(r.text.as_str(), style)
                    })
                    .collect();
                lines.push(Line::from(spans));
            }
        }
        frame.render_widget(Paragraph::new(lines).block(block), area);

        if focused && snap.cursor_visible && inner.width > 0 && inner.height > 0 {
            let cx = inner
                .x
                .saturating_add(snap.cursor_col.min(inner.width.saturating_sub(1)));
            let cy = inner
                .y
                .saturating_add(snap.cursor_row.min(inner.height.saturating_sub(1)));
            frame.set_cursor_position(Position::new(cx, cy));
        }
    } else {
        let msg = if state.sessions.is_empty() {
            "No running sessions. Press Ctrl-b n to start a shell."
        } else {
            "Connecting to session holder..."
        };
        frame.render_widget(Paragraph::new(msg).block(block), area);
    }

    inner
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &ViewState) {
    let text = if let Some(ref msg) = state.status_message {
        format!(" {msg}")
    } else if state.focus == FocusMode::Nav {
        " NAV: up/down select | Enter PTY | n new | x stop | b sidebar | q detach".to_string()
    } else {
        " Ctrl-b: n new | d detach | b sidebar | Tab nav | up/down switch | x stop | Ctrl-b Ctrl-b send"
            .to_string()
    };
    let style = if state.ascii_only {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
            .bg(Color::Rgb(24, 30, 42))
            .fg(Color::Rgb(170, 182, 200))
    };
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn vt_style(fg: ScreenColor, bg: ScreenColor, flags: u8) -> Style {
    let mut style = Style::default();
    if let Some(c) = map_color(fg) {
        style = style.fg(c);
    }
    if let Some(c) = map_color(bg) {
        style = style.bg(c);
    }
    apply_flags(style, flags)
}

fn ascii_style(flags: u8) -> Style {
    apply_flags(Style::default(), flags)
}

fn apply_flags(mut style: Style, flags: u8) -> Style {
    if flags & SCREEN_FLAG_BOLD != 0 {
        style = style.add_modifier(Modifier::BOLD);
    }
    if flags & SCREEN_FLAG_DIM != 0 {
        style = style.add_modifier(Modifier::DIM);
    }
    if flags & SCREEN_FLAG_ITALIC != 0 {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if flags & SCREEN_FLAG_UNDERLINE != 0 {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if flags & SCREEN_FLAG_INVERSE != 0 {
        style = style.add_modifier(Modifier::REVERSED);
    }
    if flags & SCREEN_FLAG_STRIKEOUT != 0 {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    style
}

fn map_color(c: ScreenColor) -> Option<Color> {
    match c {
        ScreenColor::Default => None,
        ScreenColor::Indexed { index } => Some(Color::Indexed(index)),
        ScreenColor::Rgb { r, g, b } => Some(Color::Rgb(r, g, b)),
    }
}

fn short_state(s: &StateInfo) -> String {
    match s {
        StateInfo::Starting => "start".to_string(),
        StateInfo::Running => "run".to_string(),
        StateInfo::Stopping => "stop".to_string(),
        StateInfo::Exited {
            status: ExitInfo::Code(c),
        } => format!("exit:{c}"),
        StateInfo::Exited {
            status: ExitInfo::Signal(sig),
        } => format!("sig:{sig}"),
        StateInfo::Terminated { .. } => "term".to_string(),
        StateInfo::Failed => "fail".to_string(),
    }
}
