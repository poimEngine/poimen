//! Workspace shell layout and VT screen rendering driven by `poimen-config`.

use crate::focus::FocusMode;
use crate::split::PaneLayout;
use poimen_config::{BorderStyle, KeymapConfig, RgbColor, ThemeConfig, ThemePreset, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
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
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub state: StateInfo,
    pub attached_clients: u32,
    pub child_pid: Option<u32>,
    pub workspace: Option<WorkspaceId>,
    pub tab: Option<TabId>,
    pub pane_id: Option<String>,
    /// Live attributed memory (cgroup v2 `memory.current` or summed RSS) in bytes, when reported by the holder.
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ViewState {
    pub host_label: String,
    pub sessions: Vec<SessionSummary>,
    pub selected: usize,
    pub panes: PaneLayout,
    pub focus: FocusMode,
    pub prefix_armed: bool,
    pub sidebar_open: bool,
    pub screens: BTreeMap<SessionId, ScreenSnapshot>,
    pub status_message: Option<String>,
    pub ascii_only: bool,
    pub tui: TuiConfig,
    pub theme: ThemeConfig,
    pub keymap: KeymapConfig,
}

impl ViewState {
    pub fn active_session(&self) -> Option<&SessionSummary> {
        if let Some(focused) = self.panes.focused()
            && let Some(found) = self.sessions.iter().find(|s| s.id == focused)
        {
            return Some(found);
        }
        self.sessions.get(self.selected)
    }

    pub fn session_by_id(&self, id: SessionId) -> Option<&SessionSummary> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn effective_ascii(&self) -> bool {
        self.ascii_only || self.tui.ascii_only
    }
}

struct Palette {
    bar_bg: Color,
    bar_fg: Color,
    accent_pty: Color,
    accent_nav: Color,
    accent_prefix: Color,
    border_inactive: Color,
    selection_bg: Color,
    selection_fg: Color,
}

fn resolve_palette(theme: &ThemeConfig) -> Palette {
    let base = match theme.preset {
        ThemePreset::Dark => Palette {
            bar_bg: Color::Rgb(24, 30, 42),
            bar_fg: Color::Rgb(220, 228, 240),
            accent_pty: Color::Rgb(46, 139, 87),
            accent_nav: Color::Rgb(70, 110, 180),
            accent_prefix: Color::Rgb(210, 150, 40),
            border_inactive: Color::DarkGray,
            selection_bg: Color::Rgb(40, 52, 72),
            selection_fg: Color::White,
        },
        ThemePreset::Light => Palette {
            bar_bg: Color::Rgb(230, 234, 240),
            bar_fg: Color::Rgb(24, 28, 36),
            accent_pty: Color::Rgb(26, 127, 55),
            accent_nav: Color::Rgb(30, 90, 180),
            accent_prefix: Color::Rgb(190, 120, 10),
            border_inactive: Color::Gray,
            selection_bg: Color::Rgb(200, 214, 235),
            selection_fg: Color::Black,
        },
        ThemePreset::Ansi => Palette {
            bar_bg: Color::Black,
            bar_fg: Color::White,
            accent_pty: Color::Green,
            accent_nav: Color::Blue,
            accent_prefix: Color::Yellow,
            border_inactive: Color::DarkGray,
            selection_bg: Color::DarkGray,
            selection_fg: Color::White,
        },
    };
    let ov = |opt: Option<RgbColor>, fallback: Color| {
        opt.map(|c| Color::Rgb(c.r, c.g, c.b)).unwrap_or(fallback)
    };
    Palette {
        bar_bg: ov(theme.bar_bg, base.bar_bg),
        bar_fg: ov(theme.bar_fg, base.bar_fg),
        accent_pty: ov(theme.accent_pty, base.accent_pty),
        accent_nav: ov(theme.accent_nav, base.accent_nav),
        accent_prefix: ov(theme.accent_prefix, base.accent_prefix),
        border_inactive: ov(theme.border_inactive, base.border_inactive),
        selection_bg: ov(theme.selection_bg, base.selection_bg),
        selection_fg: ov(theme.selection_fg, base.selection_fg),
    }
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

fn active_border_set(state: &ViewState) -> border::Set<'static> {
    if state.effective_ascii() {
        return ASCII_BORDER;
    }
    match state.tui.border_style {
        BorderStyle::Rounded => border::ROUNDED,
        BorderStyle::Plain => border::PLAIN,
        BorderStyle::Ascii => ASCII_BORDER,
    }
}

/// Action triggered when clicking a rendered UI region in `poimen tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitAction {
    FocusPane(SessionId),
    SelectSession(usize),
    ToggleFocusMode,
    ToggleSidebar,
    NewSession,
    SplitVertical,
    SplitHorizontal,
    NextPane,
    ToggleZoom,
    ReloadConfig,
    QuitDetach,
    DismissStatus,
}

/// Clickable rectangular region produced during layout rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRegion {
    pub rect: Rect,
    pub action: HitAction,
}

impl HitRegion {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.rect.x
            && col < self.rect.x.saturating_add(self.rect.width)
            && row >= self.rect.y
            && row < self.rect.y.saturating_add(self.rect.height)
    }
}

/// Layout geometry and clickable hit-test regions returned by `render_with_layout`.
#[derive(Debug, Clone, Default)]
pub struct LayoutMetrics {
    pub panes: Vec<(SessionId, Rect)>,
    pub sidebar_rect: Option<Rect>,
    pub regions: Vec<HitRegion>,
}

impl LayoutMetrics {
    pub fn hit_test(&self, col: u16, row: u16) -> Option<HitAction> {
        self.regions
            .iter()
            .rev()
            .find(|r| r.contains(col, row))
            .map(|r| r.action)
    }

    pub fn pane_inner_rect(&self, session: SessionId) -> Option<Rect> {
        self.panes
            .iter()
            .find_map(|&(id, rect)| (id == session).then_some(rect))
    }

    pub fn sidebar_contains(&self, col: u16, row: u16) -> bool {
        self.sidebar_rect.is_some_and(|r| {
            col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }
}

/// Render the full workspace shell and return the inner `Rect` of every visible terminal pane
/// (for per-pane PTY resize).
pub fn render(frame: &mut Frame<'_>, state: &ViewState) -> Vec<(SessionId, Rect)> {
    render_with_layout(frame, state).panes
}

/// Render the full workspace shell and return both inner pane rects and exact clickable hit regions.
pub fn render_with_layout(frame: &mut Frame<'_>, state: &ViewState) -> LayoutMetrics {
    let area = frame.area();
    let palette = resolve_palette(&state.theme);
    let mut metrics = LayoutMetrics::default();

    let top_h = if state.tui.show_top_bar { 1 } else { 0 };
    let foot_h = if state.tui.show_footer { 1 } else { 0 };
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_h),
            Constraint::Min(3),
            Constraint::Length(foot_h),
        ])
        .split(area);

    if state.tui.show_top_bar {
        render_top_bar(frame, vertical[0], state, &palette, &mut metrics.regions);
    }

    let pane_area = if state.sidebar_open && vertical[1].width >= 48 {
        let default_w = if vertical[1].width >= 120 { 28 } else { 22 };
        let sidebar_w = state
            .tui
            .sidebar_width
            .unwrap_or(default_w)
            .min(vertical[1].width.saturating_sub(20));
        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_w), Constraint::Min(20)])
            .split(vertical[1]);
        metrics.sidebar_rect = Some(horiz[0]);
        render_sidebar(frame, horiz[0], state, &palette, &mut metrics.regions);
        horiz[1]
    } else {
        vertical[1]
    };

    metrics.panes = render_panes(frame, pane_area, state, &palette, &mut metrics.regions);
    if state.tui.show_footer {
        render_footer(frame, vertical[2], state, &palette, &mut metrics.regions);
    }
    metrics
}

fn fmt_prefix(prefix: &str) -> String {
    let mut parts = prefix.split('-');
    let first = parts.next().unwrap_or("ctrl");
    let second = parts.next().unwrap_or("b");
    let mut chars = first.chars();
    let cap_first = match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => "Ctrl".to_string(),
    };
    format!("{cap_first}-{second}")
}

fn render_top_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let active_label = match state.active_session() {
        Some(s) => match s.child_pid {
            Some(pid) => format!("{} (pid {pid}) [{}]", s.id, short_state(&s.state)),
            None => format!("{} [{}]", s.id, short_state(&s.state)),
        },
        None => "no active session".to_string(),
    };
    let prefix_label = fmt_prefix(&state.keymap.prefix);
    let mode_label = match (state.focus, state.prefix_armed) {
        (FocusMode::Pty, true) => format!("PREFIX {prefix_label}"),
        (FocusMode::Pty, false) => "PTY".to_string(),
        (FocusMode::Nav, _) => "NAV".to_string(),
    };
    let ascii = state.effective_ascii();
    let bar_style = if ascii {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().bg(palette.bar_bg).fg(palette.bar_fg)
    };
    let mode_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else if state.prefix_armed {
        Style::default()
            .bg(palette.accent_prefix)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else if state.focus == FocusMode::Pty {
        Style::default()
            .bg(palette.accent_pty)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .bg(palette.accent_nav)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };

    let brand = " poimen ";
    let info = format!("| {} | {} | ", state.host_label, active_label);
    let mode_pill = format!(" {mode_label} ");

    let mut cursor_x = area.x;
    let brand_w = brand.chars().count() as u16;
    let info_w = info.chars().count() as u16;
    let mode_w = mode_pill.chars().count() as u16;
    cursor_x = cursor_x.saturating_add(brand_w).saturating_add(info_w);

    let area_right = area.x.saturating_add(area.width);
    if area.height > 0 && cursor_x < area_right {
        regions.push(HitRegion {
            rect: Rect::new(cursor_x, area.y, mode_w.min(area_right - cursor_x), 1),
            action: HitAction::ToggleFocusMode,
        });
    }
    cursor_x = cursor_x.saturating_add(mode_w);

    let mut spans = vec![
        Span::styled(brand, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(info),
        Span::styled(mode_pill, mode_style),
    ];
    let pane_count = state.panes.pane_count();
    if pane_count > 1 {
        let badge = if state.panes.is_zoomed() {
            format!(" | panes:{pane_count} [ZOOM]")
        } else {
            format!(" | panes:{pane_count}")
        };
        let badge_w = badge.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, badge_w.min(area_right - cursor_x), 1),
                action: HitAction::ToggleZoom,
            });
        }
        spans.push(Span::styled(
            badge,
            Style::default().add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(bytes) = state.active_session().and_then(|s| s.memory_bytes) {
        spans.push(Span::raw(format!(" | mem: {}", format_bytes_human(bytes))));
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line).style(bar_style), area);
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.0} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn render_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let focused = state.focus == FocusMode::Nav;
    let border_style = if ascii {
        Style::default()
    } else if focused {
        Style::default().fg(palette.accent_nav)
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(format!(" Sessions ({}) ", state.sessions.len()));
    let inner = block.inner(area);

    let mut lines = Vec::new();
    if state.sessions.is_empty() {
        lines.push(Line::from(" (none)"));
        lines.push(Line::from(format!(
            " {} {}: new",
            fmt_prefix(&state.keymap.prefix),
            state.keymap.new_session
        )));
        if inner.height >= 2 && inner.width > 0 {
            regions.push(HitRegion {
                rect: Rect::new(inner.x, inner.y.saturating_add(1), inner.width, 1),
                action: HitAction::NewSession,
            });
        }
    } else {
        for (idx, s) in state.sessions.iter().enumerate() {
            let marker = if idx == state.selected { ">" } else { " " };
            let pid = s
                .child_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let row = format!("{marker} {} [{}] {pid}", s.id, short_state(&s.state));
            let row_style = if idx == state.selected {
                if ascii {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(palette.selection_bg)
                        .fg(palette.selection_fg)
                        .add_modifier(Modifier::BOLD)
                }
            } else {
                Style::default()
            };
            if (idx as u16) < inner.height && inner.width > 0 {
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y.saturating_add(idx as u16), inner.width, 1),
                    action: HitAction::SelectSession(idx),
                });
            }
            lines.push(Line::from(Span::styled(row, row_style)));
        }
        // Add a clickable "[+ New session]" button beneath the list when vertical space permits.
        let new_row_idx = state.sessions.len() as u16 + 1;
        if new_row_idx < inner.height && inner.width > 0 {
            lines.push(Line::default());
            let btn_style = if ascii {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(palette.accent_pty)
                    .add_modifier(Modifier::BOLD)
            };
            lines.push(Line::from(Span::styled(" [+ New session]", btn_style)));
            regions.push(HitRegion {
                rect: Rect::new(inner.x, inner.y.saturating_add(new_row_idx), inner.width, 1),
                action: HitAction::NewSession,
            });
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_panes(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) -> Vec<(SessionId, Rect)> {
    let visible = state.panes.visible_rects(area);
    if visible.is_empty() {
        let border_set = active_border_set(state);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(border_set)
            .title(" Terminal ");
        let msg = format!(
            "No running sessions. Press {} {} or click [+New] to start a shell.",
            fmt_prefix(&state.keymap.prefix),
            state.keymap.new_session
        );
        frame.render_widget(Paragraph::new(msg).block(block), area);
        return Vec::new();
    }

    let focused_id = state.panes.focused();
    let mut inner_rects = Vec::with_capacity(visible.len());
    for (sid, rect) in visible {
        let is_focused = focused_id == Some(sid);
        regions.push(HitRegion {
            rect,
            action: HitAction::FocusPane(sid),
        });
        let inner = render_terminal_pane(frame, rect, sid, is_focused, state, palette);
        inner_rects.push((sid, inner));
    }
    inner_rects
}

fn render_terminal_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    session_id: SessionId,
    is_focused_pane: bool,
    state: &ViewState,
    palette: &Palette,
) -> Rect {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let focused = is_focused_pane && state.focus == FocusMode::Pty;
    let border_style = if ascii {
        Style::default()
    } else if focused && state.prefix_armed {
        Style::default().fg(palette.accent_prefix)
    } else if focused {
        Style::default().fg(palette.accent_pty)
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let zoom_tag = if is_focused_pane && state.panes.is_zoomed() {
        " [ZOOM]"
    } else {
        ""
    };
    let title = match state.session_by_id(session_id) {
        Some(s) => {
            let pane_part = s
                .pane_id
                .as_deref()
                .map(|p| format!(" [{p}]"))
                .unwrap_or_default();
            match s.child_pid {
                Some(pid) => format!(" {}{pane_part} (pid {pid}){zoom_tag} ", s.id),
                None => format!(" {}{pane_part}{zoom_tag} ", s.id),
            }
        }
        None => format!(" {session_id}{zoom_tag} "),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);

    if let Some(snap) = state.screens.get(&session_id) {
        let mut lines = Vec::with_capacity(inner.height as usize);
        for row in snap.lines.iter().take(inner.height as usize) {
            if row.runs.is_empty() {
                lines.push(Line::default());
            } else {
                let spans: Vec<Span<'_>> = row
                    .runs
                    .iter()
                    .map(|r| {
                        let style = if ascii {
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
        let msg = "Connecting to session holder...".to_string();
        frame.render_widget(Paragraph::new(msg).block(block), area);
    }

    inner
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let style = if ascii {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().bg(palette.bar_bg).fg(palette.bar_fg)
    };

    if let Some(ref msg) = state.status_message {
        if area.height > 0 && area.width > 0 {
            regions.push(HitRegion {
                rect: area,
                action: HitAction::DismissStatus,
            });
        }
        frame.render_widget(Paragraph::new(format!(" {msg}")).style(style), area);
        return;
    }

    let km = &state.keymap;
    let pfx = fmt_prefix(&km.prefix);
    let lead = if state.focus == FocusMode::Nav {
        " NAV: ".to_string()
    } else {
        format!(" {pfx}: ")
    };

    let wide = area.width >= 96;
    let buttons: Vec<(String, HitAction)> = vec![
        (format!("[{} new]", km.new_session), HitAction::NewSession),
        (
            if wide {
                format!("[{} vsplit]", km.split_vertical)
            } else {
                format!("[{}|]", km.split_vertical)
            },
            HitAction::SplitVertical,
        ),
        (
            if wide {
                format!("[{} hsplit]", km.split_horizontal)
            } else {
                format!("[{}-]", km.split_horizontal)
            },
            HitAction::SplitHorizontal,
        ),
        (format!("[{} pane]", km.next_pane), HitAction::NextPane),
        (format!("[{} zoom]", km.zoom_pane), HitAction::ToggleZoom),
        (
            format!("[{} side]", km.toggle_sidebar),
            HitAction::ToggleSidebar,
        ),
        (
            format!("[{} reload]", km.reload_config),
            HitAction::ReloadConfig,
        ),
        (format!("[{} detach]", km.detach), HitAction::QuitDetach),
    ];

    let btn_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        Style::default()
            .bg(palette.selection_bg)
            .fg(palette.selection_fg)
            .add_modifier(Modifier::BOLD)
    };

    let mut spans = vec![Span::raw(lead.clone())];
    let mut cursor_x = area.x.saturating_add(lead.chars().count() as u16);
    let area_right = area.x.saturating_add(area.width);

    for (idx, (label, action)) in buttons.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" "));
            cursor_x = cursor_x.saturating_add(1);
        }
        let w = label.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, w.min(area_right - cursor_x), 1),
                action,
            });
        }
        spans.push(Span::styled(label, btn_style));
        cursor_x = cursor_x.saturating_add(w);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(style), area);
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
