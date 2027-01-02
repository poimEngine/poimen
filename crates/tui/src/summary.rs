//! Contract `05` Session Summary view (docked Secondary panel on wide terminals, auto-collapsed
//! overlay / full-screen zoom on `< 140` cols or when PTY splits are active, #647).
//!
//! Surfaces all mandatory sections from `05-session-summary-contract.md`:
//! - §3.1 Execution Environment (project, technical IDs, cwd, worktree/branch, host)
//! - §3.2 Repository & Linked Work Items (repo, branch status, PR/issue links)
//! - §3.3 Context Window Breakdown (stacked bar + all 10 itemized categories, honest unknown)
//! - §3.4 Connectors Used (plugins / MCP connectors and status)
//! - §3.5 Agents List (active & previous sessions/threads, trailing status, clickable)
//! - §3.6 & §3.7 Output, Shared & File Activity (no +/- counts, clickable to Changes)

use crate::activity::AgentActivity;
use crate::layout::{HitAction, HitRegion, ViewState};
use crate::workspace_tree::canonical_provider_name;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

/// Minimum terminal width to dock `05 Session Summary` beside Main View (`#647`, `14 §6`).
pub const DOCK_MIN_WIDTH: u16 = 140;

/// Target width of the docked `05 Session Summary` Secondary panel (`14 §10`).
pub const DOCK_WIDTH: u16 = 46;

/// Interactive state for `05 Session Summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummaryState {
    pub open: bool,
    /// Full-screen zoom toggle (`z`), especially useful at `80×24` (`#647`).
    pub zoomed: bool,
    pub scroll: usize,
    /// Optional working directory of the active session/thread.
    pub cwd: Option<String>,
    /// Optional reported context window usage (`used_tokens`, `window_tokens`) from active `:chat`.
    pub context_tokens: Option<(u64, u64)>,
    /// Optional linked PR / Issue labels (`05 §3.2`).
    pub linked_work: Vec<String>,
    /// Attached/touched chat files (`04 §3.7` / `05 §3.7`: `(path, activity_kind, actor)`).
    pub file_activity: Vec<(String, String, String)>,
    /// Active skill names loaded in the current role/session (`05 §3.3`).
    pub active_skills: Vec<String>,
}

impl SessionSummaryState {
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if !self.open {
            self.zoomed = false;
        }
        self.scroll = 0;
    }

    pub fn open_view(&mut self) {
        self.open = true;
        self.scroll = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.zoomed = false;
        self.scroll = 0;
    }

    pub fn toggle_zoom(&mut self) {
        if self.open {
            self.zoomed = !self.zoomed;
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        if delta >= 0 {
            self.scroll = self.scroll.saturating_add(delta as usize);
        } else {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
        }
    }

    /// Whether `Session Summary` can dock beside Main View on `area` (`>= 140` cols, no PTY split,
    /// and not zoomed; `#647`).
    pub fn is_docked(&self, area: Rect, pty_pane_count: usize) -> bool {
        self.open && !self.zoomed && area.width >= DOCK_MIN_WIDTH && pty_pane_count <= 1
    }
}

struct Row {
    left: String,
    trailing: Option<(String, Style)>,
    style: Style,
    action: Option<HitAction>,
}

impl Row {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            left: text.into(),
            trailing: None,
            style: Style::default(),
            action: None,
        }
    }

    fn heading(text: impl Into<String>, accent: Color, ascii: bool) -> Self {
        let style = if ascii {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        };
        Self {
            left: text.into(),
            trailing: None,
            style,
            action: None,
        }
    }
}

fn fmt_bytes(bytes: u64) -> String {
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

fn fit(text: &str, max_cols: usize) -> String {
    if text.chars().count() <= max_cols {
        return text.to_owned();
    }
    if max_cols == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max_cols.saturating_sub(1)).collect();
    out.push('~');
    out
}

fn status_style(activity: AgentActivity, ascii: bool) -> Style {
    if ascii {
        return match activity {
            AgentActivity::Waiting | AgentActivity::Error => {
                Style::default().add_modifier(Modifier::BOLD)
            }
            _ => Style::default(),
        };
    }
    match activity {
        AgentActivity::Waiting => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Error => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        AgentActivity::Working => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Queued => Style::default().fg(Color::Cyan),
        AgentActivity::Done => Style::default().fg(Color::Blue),
        AgentActivity::Ongoing | AgentActivity::Settled | AgentActivity::UnknownStale => {
            Style::default().fg(Color::DarkGray)
        }
    }
}

fn build_rows(state: &ViewState, inner_w: usize, ascii: bool, accent: Color) -> Vec<Row> {
    let mut rows = Vec::new();
    let sep = if ascii { " | " } else { " · " };
    let bullet = if ascii { "-" } else { "·" };
    let active = state.active_session();
    let focused_thread = state.sidebar.chat_threads.iter().find(|t| t.is_focused);

    // §3.1 Execution Environment (technical IDs live here, keeping primary chrome human-first!)
    rows.push(Row::heading("Environment", accent, ascii));
    let project = active
        .and_then(|s| s.names.workspace.clone())
        .or_else(|| state.active_workspace.map(|w| w.to_string()))
        .unwrap_or_else(|| "default".to_string());
    rows.push(Row::plain(format!("  Project:   {project}")));
    if let Some(t) = focused_thread {
        let prov = t
            .provider
            .as_deref()
            .map(canonical_provider_name)
            .unwrap_or_else(|| "unassigned".into());
        rows.push(Row::plain(format!("  Thread:    {} ({prov})", t.title)));
        let short_id = t.thread.to_string();
        rows.push(Row::plain(format!(
            "  Thread ID: {}",
            &short_id[short_id.len().saturating_sub(12)..]
        )));
    }
    if let Some(s) = active {
        let tab = s
            .tab
            .map(|t| t.to_string())
            .unwrap_or_else(|| "-".to_string());
        let pane = s.pane_id.as_deref().unwrap_or("-");
        let pid = s
            .child_pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let ram = s
            .memory_bytes
            .map(fmt_bytes)
            .unwrap_or_else(|| "unknown".to_string());
        let lock = if state.read_only_panes.contains(&s.id) {
            "RO"
        } else {
            "RW"
        };
        rows.push(Row::plain(format!(
            "  IDs:       {}{sep}{tab}{sep}{pane}{sep}{lock}",
            s.id
        )));
        rows.push(Row::plain(format!("  Process:   pid {pid}{sep}RAM {ram}")));
        if let Some(prov) = s.agent_provider.as_deref() {
            let role = s.agent_role.as_deref().unwrap_or("agent");
            rows.push(Row::plain(format!(
                "  Provider:  {} ({role})",
                canonical_provider_name(prov)
            )));
        }
    }
    if let Some(cwd) = state.summary.cwd.as_deref() {
        rows.push(Row::plain(format!("  Folder:    {cwd}")));
    }
    rows.push(Row::plain(format!(
        "  Host:      Local Machine ({})",
        state.host_label
    )));

    // §3.2 Repository & Linked Work Items (plain text branches/worktrees per 00 Rule 12)
    rows.push(Row::plain(""));
    rows.push(Row::heading("Repository & Work", accent, ascii));
    if let Some(grp) = state.change_groups.first() {
        let detached = if grp.detached_head { " (detached)" } else { "" };
        rows.push(Row::plain(format!("  Repo:      {}", grp.repo_name)));
        rows.push(Row::plain(format!("  Branch:    {}{detached}", grp.branch)));
        let wt = grp.worktree_path.display();
        rows.push(Row::plain(format!("  Worktree:  {wt}")));
        rows.push(Row {
            left: format!("  Changes:   {} file(s)  [Open Diff]", grp.items.len()),
            trailing: None,
            style: if ascii {
                Style::default().add_modifier(Modifier::UNDERLINED)
            } else {
                Style::default().fg(accent)
            },
            action: Some(HitAction::OpenChangesOverlay),
        });
    } else {
        rows.push(Row {
            left: "  Git:       (open Diff to inspect repository)".into(),
            trailing: None,
            style: Style::default(),
            action: Some(HitAction::OpenChangesOverlay),
        });
    }
    if state.summary.linked_work.is_empty() {
        rows.push(Row::plain("  Linked:    none"));
    } else {
        for item in &state.summary.linked_work {
            rows.push(Row::plain(format!("  Linked:    {item}")));
        }
    }

    // §3.3 Context Window Breakdown (all 10 mandatory categories, honest unknown when unreported)
    rows.push(Row::plain(""));
    rows.push(Row::heading("Context Window", accent, ascii));
    let bar_w = inner_w.saturating_sub(14).clamp(10, 28);
    if let Some((used, total)) = state.summary.context_tokens.filter(|(_, t)| *t > 0) {
        let pct = ((used as f64 / total as f64) * 100.0).min(100.0);
        let filled = ((used as f64 / total as f64) * bar_w as f64).round() as usize;
        let filled = filled.min(bar_w);
        let fill_ch = if ascii { "#" } else { "█" };
        let empty_ch = if ascii { "." } else { "░" };
        let bar = format!(
            "[{}{}] {:4.1}%",
            fill_ch.repeat(filled),
            empty_ch.repeat(bar_w.saturating_sub(filled)),
            pct
        );
        rows.push(Row::plain(format!("  {bar}")));
        let free = total.saturating_sub(used);
        rows.push(Row::plain(format!(
            "  Used: {used} / {total}{sep}Free: {free}"
        )));
    } else {
        let empty_ch = if ascii { "." } else { "░" };
        rows.push(Row::plain(format!(
            "  [{}] unknown",
            empty_ch.repeat(bar_w)
        )));
        rows.push(Row::plain("  Usage:     not reported by provider"));
    }
    let skill_count = if state.summary.active_skills.is_empty() {
        state.skill_rows.iter().filter(|s| s.is_global).count()
    } else {
        state.summary.active_skills.len()
    };
    let categories = [
        ("Messages", "reported on turn"),
        ("System Prompts", "harness base"),
        ("System Tools", "built-in"),
        ("MCP Tools", "session catalog"),
        ("MCP Server Instructions", "connected servers"),
        ("Memory Files", "AGENTS.md / project"),
        ("Skills", &format!("{skill_count} active")),
        ("Custom Agents", &format!("{} roles", state.role_rows.len())),
        ("Auto-Compact Buffer", "reserved"),
        ("Free Space", "remaining window"),
    ];
    for (cat, note) in categories {
        rows.push(Row::plain(format!("  {bullet} {cat:<23} {note}")));
    }

    // §3.4 Connectors Used
    rows.push(Row::plain(""));
    rows.push(Row::heading("Connectors", accent, ascii));
    if state.plugins.rows.is_empty() {
        rows.push(Row::plain("  (no active connectors reported)"));
    } else {
        for p in &state.plugins.rows {
            let status = if p.enabled { "active" } else { "disabled" };
            rows.push(Row {
                left: format!("  {}", p.id),
                trailing: Some((status.to_string(), Style::default())),
                style: Style::default(),
                action: None,
            });
        }
    }

    // §3.5 Agents List (Active & Previous — Clickable, trailing status per 00 Rule 9)
    rows.push(Row::plain(""));
    let ws = state.active_workspace;
    let ws_sessions: Vec<_> = state
        .sessions
        .iter()
        .filter(|s| ws.is_none() || s.workspace == ws)
        .collect();
    let ws_threads: Vec<_> = state
        .sidebar
        .chat_threads
        .iter()
        .filter(|t| ws.is_none() || t.workspace == ws)
        .collect();
    rows.push(Row::heading(
        format!("Agents ({})", ws_sessions.len() + ws_threads.len()),
        accent,
        ascii,
    ));
    if ws_sessions.is_empty() && ws_threads.is_empty() {
        rows.push(Row::plain("  (no agents in workspace)"));
    } else {
        for s in ws_sessions {
            let eff = state.sidebar.effective_activity(s.id, s.activity);
            let name = s
                .agent_name
                .as_deref()
                .or(s.names.pane.as_deref())
                .or(s.pane_id.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| s.id.to_string());
            let prov = s
                .agent_provider
                .as_deref()
                .map(|p| format!("{sep}{}", canonical_provider_name(p)))
                .unwrap_or_default();
            let trailing = format!("{} {}", eff.label(), eff.icon(ascii));
            rows.push(Row {
                left: format!("  {name}{prov}"),
                trailing: Some((trailing, status_style(eff, ascii))),
                style: Style::default(),
                action: Some(HitAction::FocusAgent(s.id)),
            });
        }
        for t in ws_threads {
            let prov = t
                .provider
                .as_deref()
                .map(|p| format!("{sep}{}", canonical_provider_name(p)))
                .unwrap_or_default();
            let trailing = format!("{} {}", t.activity.label(), t.activity.icon(ascii));
            rows.push(Row {
                left: format!("  [Ch] {}{prov}", t.title),
                trailing: Some((trailing, status_style(t.activity, ascii))),
                style: Style::default(),
                action: Some(HitAction::FocusThread(t.thread)),
            });
        }
    }

    // §3.6 & §3.7 Output & File Activity (no +/- counts per 05 §3.7)
    rows.push(Row::plain(""));
    rows.push(Row::heading("File Activity", accent, ascii));
    let mut listed_files = 0usize;
    for (path, kind, actor) in &state.summary.file_activity {
        listed_files += 1;
        rows.push(Row {
            left: format!("  {path}"),
            trailing: Some((format!("{kind}{sep}{actor}"), Style::default())),
            style: Style::default(),
            action: Some(HitAction::OpenChangesOverlay),
        });
    }
    for grp in &state.change_groups {
        for item in grp.items.iter().take(12) {
            listed_files += 1;
            let kind = match item.status_letter {
                'A' | 'U' => "created",
                'D' => "deleted",
                _ => "edited",
            };
            rows.push(Row {
                left: format!("  {}", item.display_path()),
                trailing: Some((kind.to_string(), Style::default())),
                style: Style::default(),
                action: Some(HitAction::OpenChangesOverlay),
            });
        }
    }
    if listed_files == 0 {
        rows.push(Row::plain("  (no file activity recorded yet)"));
    }

    rows
}

/// Render `05 Session Summary` either docked into `area` or as a centered/zoomed modal.
pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    border_set: border::Set<'static>,
    accent: Color,
    docked: bool,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let rect = if docked || state.summary.zoomed {
        area
    } else {
        let w = area.width.saturating_sub(4).clamp(40, 74).min(area.width);
        let h = area.height.saturating_sub(2).clamp(12, 32).min(area.height);
        Rect::new(
            area.x + area.width.saturating_sub(w) / 2,
            area.y + area.height.saturating_sub(h) / 2,
            w,
            h,
        )
    };

    if !docked {
        frame.render_widget(Clear, rect);
    }

    let border_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(accent).add_modifier(Modifier::BOLD)
    };
    let close_lbl = if ascii { "[x]" } else { "[×]" };
    let zoom_lbl = if state.summary.zoomed {
        "[z:restore]"
    } else {
        "[z:zoom]"
    };
    let title = if docked {
        " Session Summary (Ctrl+I) ".to_string()
    } else if ascii {
        format!(" Session Summary | j/k scroll | {zoom_lbl} | Esc close ")
    } else {
        format!(" Session Summary · j/k scroll · {zoom_lbl} · Esc close ")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title)
        .title_top(Line::from(Span::styled(close_lbl, border_style)).right_aligned());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let close_w = close_lbl.chars().count() as u16;
    if rect.width > close_w + 1 {
        regions.push(HitRegion {
            rect: Rect::new(rect.x + rect.width - 1 - close_w, rect.y, close_w, 1),
            action: HitAction::ToggleSummary,
        });
    }

    if inner.width < 10 || inner.height == 0 {
        return;
    }

    let rows = build_rows(state, usize::from(inner.width), ascii, accent);
    let max_scroll = rows.len().saturating_sub(usize::from(inner.height));
    let skip = state.summary.scroll.min(max_scroll);

    let mut lines = Vec::with_capacity(usize::from(inner.height));
    for (y, row) in rows
        .into_iter()
        .skip(skip)
        .take(usize::from(inner.height))
        .enumerate()
    {
        if let Some(action) = row.action {
            regions.push(HitRegion {
                rect: Rect::new(inner.x, inner.y.saturating_add(y as u16), inner.width, 1),
                action,
            });
        }
        let line = if let Some((trailing, t_style)) = row.trailing {
            let t_w = Span::raw(&trailing).width();
            let room = usize::from(inner.width).saturating_sub(t_w + 1);
            let left_fit = fit(&row.left, room);
            let pad = usize::from(inner.width).saturating_sub(Span::raw(&left_fit).width() + t_w);
            Line::from(vec![
                Span::styled(left_fit, row.style),
                Span::raw(" ".repeat(pad)),
                Span::styled(trailing, t_style),
            ])
        } else {
            Line::from(Span::styled(
                fit(&row.left, usize::from(inner.width)),
                row.style,
            ))
        };
        lines.push(line);
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_auto_collapses_below_140_cols_or_when_pty_splits_active() {
        let mut s = SessionSummaryState::default();
        s.open_view();
        assert!(!s.is_docked(Rect::new(0, 0, 80, 24), 1));
        assert!(!s.is_docked(Rect::new(0, 0, 139, 40), 1));
        assert!(s.is_docked(Rect::new(0, 0, 140, 40), 1));
        assert!(!s.is_docked(Rect::new(0, 0, 160, 40), 2));
        s.toggle_zoom();
        assert!(!s.is_docked(Rect::new(0, 0, 160, 40), 1));
    }

    #[test]
    fn scroll_and_toggle_reset_state_cleanly() {
        let mut s = SessionSummaryState::default();
        s.toggle();
        assert!(s.open);
        s.scroll_by(5);
        assert_eq!(s.scroll, 5);
        s.scroll_by(-10);
        assert_eq!(s.scroll, 0);
        s.toggle_zoom();
        assert!(s.zoomed);
        s.toggle();
        assert!(!s.open);
        assert!(!s.zoomed);
    }
}
