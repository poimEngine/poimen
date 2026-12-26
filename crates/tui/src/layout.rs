//! Workspace shell layout, clickable Tab bar, Neo-tree Workspace explorer, Herdr-style Agents panel,
//! and VT screen rendering driven by `poimen-config`.

use crate::activity::AgentActivity;
use crate::focus::FocusMode;
use crate::git_changes::{WorktreeChangesGroup, flatten_change_items};
use crate::split::PaneLayout;
use crate::workspace_tree::{
    Directory, TreeRow, build_agents_panel, build_tab_bar, workspace_tree,
};
use poimen_config::{
    BorderStyle, KeymapConfig, MachinePresence, PatternSpec, RgbColor, ThemeConfig, ThemePreset,
    TuiConfig, render_pattern_ascii_tree,
};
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
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::collections::{BTreeMap, BTreeSet};

/// Active interactive modal overlay (`R` Roles, `S` Skills, `G` Changes/Diff, `T` Tasks/lowmem,
/// `M` Remote Machines/WireGuard, `P` Patterns, `?` Help/Shortcuts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    #[default]
    None,
    Roles,
    Skills,
    Changes,
    Tasks,
    Machines,
    /// Local Lua plugins (`:plugins`).
    Plugins,
    Patterns,
    Catalog,
    Work,
    Help,
    /// A terminal on another machine of the network (`:remote`).
    Remote,
}

/// Summary row displayed in the interactive WireGuard Remote Machines overlay (`12`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineOverlayRow {
    pub name: String,
    pub address: String,
    pub port: u16,
    pub role: String,
    pub user: Option<String>,
    pub wireguard_iface: Option<String>,
    pub remote_poimen_bin: String,
    pub presence: MachinePresence,
    pub is_local: bool,
}

/// What the remote-terminal modal draws.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteView {
    pub title: String,
    /// The machine as it was named (an id or the start of one); the status line finds its route.
    pub machine: String,
    pub screen: Option<ScreenSnapshot>,
    /// Shown instead of the screen while connecting, and under it once the stream has ended.
    pub note: String,
    pub writable: bool,
    /// Optional delegated assignment phase (`offered`, `claimed`, `committed`, `cancel_pending`, ...).
    pub assignment_phase: Option<String>,
}

/// What one machine answered when asked which terminals it lets this one open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteListing {
    Loading,
    Ready(Vec<poimen_protocol::terminal::Listed>),
    /// Why it could not be asked (offline, no access at all, timed out).
    Failed(String),
}

/// One online machine of the network in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMachine {
    pub id: String,
    /// `direct` or `relay`.
    pub via: Option<String>,
    pub rtt_ms: Option<u64>,
    pub listing: RemoteListing,
}

/// The sidebar's remote part: machines in the order the fleet lists them, and which are folded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteTree {
    /// Off: no machine is asked and none is shown (the Hosts modal's `m`).
    pub hidden: bool,
    pub machines: Vec<RemoteMachine>,
    pub collapsed: BTreeSet<String>,
}

/// The network fleet as the daemon reports it: one row per other machine, or a note saying why
/// there are none (link off, no network yet). Nothing here can be attached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FleetView {
    pub rows: Vec<poimen_protocol::FleetRowInfo>,
    pub note: Option<String>,
}

/// Summary row displayed in the interactive Roles overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleOverlayRow {
    pub name: String,
    pub vendor: String,
    pub worktree: bool,
    pub resource_role: String,
    pub permission_ceiling: String,
    pub read_only_default: bool,
    pub skills: Vec<String>,
    pub builtin: bool,
}

/// Summary row displayed in the interactive Skills overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillOverlayRow {
    pub name: String,
    pub description: String,
    pub tier: String,
    pub is_global: bool,
    pub is_disabled: bool,
}

/// Display names set with `:rename` or `poimen <workspace|tab|pane> rename`; `None` shows the id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionNames {
    pub workspace: Option<String>,
    pub tab: Option<String>,
    pub pane: Option<String>,
}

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
    /// Registered agent name (from `poimen agent start`, `poimen spawn`, or `:agent <name>`), if any.
    pub agent_name: Option<String>,
    /// Registered agent role (e.g. `coder`, `reviewer`), if any.
    pub agent_role: Option<String>,
    /// Registered agent provider (e.g. `claude`, `codex`, `gemini`), if any.
    pub agent_provider: Option<String>,
    /// Live heuristic activity state (`Working`, `Blocked`, `Idle`, `Done`, `Exited`).
    pub activity: AgentActivity,
    pub names: SessionNames,
    /// ASCII mark of the agent provider or foreground process (`Cl`, `Go`, `Rs`, ...), if recognised.
    pub mark: Option<&'static str>,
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
    pub active_workspace: Option<WorkspaceId>,
    pub active_tab: Option<TabId>,
    pub directory: Directory,
    pub tree_selected: usize,
    /// Other machines of the network and what each lets this one open (the sidebar's lower part).
    pub remote_tree: RemoteTree,
    /// Manual mouse-wheel position. Keyboard focus changes restore automatic tracking.
    pub agent_offset: Option<usize>,
    pub collapsed_workspaces: BTreeSet<WorkspaceId>,
    pub collapsed_tabs: BTreeSet<TabId>,
    pub unseen_attention: BTreeSet<SessionId>,
    pub leader_seq: String,
    pub command_input: String,
    pub filter_input: String,
    pub overlay: OverlayMode,
    pub overlay_selected: usize,
    pub role_rows: Vec<RoleOverlayRow>,
    pub skill_rows: Vec<SkillOverlayRow>,
    /// Panes currently in read-only observation lock (`[RO]`, contracts `06.8` & `06.10`).
    pub read_only_panes: BTreeSet<SessionId>,
    /// Git changes grouped by repository -> worktree for `OverlayMode::Changes` (`06.1`).
    pub change_groups: Vec<WorktreeChangesGroup>,
    /// Unified diff lines for the currently selected file in `OverlayMode::Changes`.
    pub selected_diff_lines: Vec<String>,
    /// Local + configured private WireGuard machines for `OverlayMode::Machines` (`12`).
    pub machine_rows: Vec<MachineOverlayRow>,
    /// The other machines of the poimen network, shown under the WireGuard ones (`12`, #158).
    pub fleet: FleetView,
    /// Machines waiting to join this network, oldest first (`poimen mesh pending`).
    pub pending: Vec<poimen_protocol::PendingJoinInfo>,
    /// The code of the request the user is being asked to approve (`a`, then `y`).
    pub pending_confirm: Option<String>,
    /// Local plugins for `OverlayMode::Plugins`.
    pub plugins: crate::plugins::View,
    /// The terminal on another machine being shown, if any.
    pub remote: RemoteView,
    /// Built-in + custom multi-role Patterns for `OverlayMode::Patterns` (`11 §8`).
    pub pattern_rows: Vec<PatternSpec>,
    pub work: crate::work::Display,
    pub catalog_lines: Vec<String>,
    pub catalog_pending: Option<(Vec<String>, String)>,
}

const HELP_ROWS: &[&str] = &[
    "PTY Escape Hatch (10 §3.5) & Read-Only Lock (06.8/06.10):",
    "  Ctrl-\\               Exit PTY to NAV (keeps Esc & Ctrl-C for vim/k9s)",
    "  :send-sigquit        Send literal Ctrl-\\ (0x1c) to focused PTY",
    "  Ctrl-b l / Space a l Toggle Read-Only lock [RO] (:ro / :intervene)",
    "NAV Modals & LazyVim <Space> Leader:",
    "  R Roles | S Skills | G Git Diff | T Tasks | M Hosts (WG) | P Patterns | ? Help",
    "  F2 / Space r r Rename selected item | Ctrl-u clear | Enter save | Esc cancel",
    "  Space r s/n/l  Roles | Space s n/a/l Skills | Space g d Diff | Space l Tasks",
    "  Space m        Hosts (:hosts): WireGuard machines + the poimen network",
    "  In Hosts       a then y approve the first machine waiting to join | d deny it",
    "  In Hosts       m  show or hide other machines in the sidebar",
    "  :remote ID SESSION [write]   Terminal on another machine (ID: start of its id; Ctrl-\\ leaves)",
    "  :plugins       Local Lua plugins: e approve | r reload | d stop",
    "  Space p        Multi-Role Patterns (:patterns / :pattern run <name> [task])",
    "  :work [workspace] | :work submit FILE REV GOAL  Follow runs and answer",
    "  C / :chat [workspace]   Talk with an agent and answer what it asks (? there for its keys)",
    "  :catalog list | show KIND NAME | import | copy | assign | export",
    "Command Palette (:):",
    "  :spawn <role> | :role new | :skill new | :diff | :commit <msg> | :tasks",
    "  :hosts | :pattern run feature-flow <task> | :ws new | :tabnew | :rename | :q",
];

/// Return the absolute index for actions and the viewport-relative row for drawing.
fn visible_rows<T>(
    items: &[T],
    selected: usize,
    height: u16,
) -> impl Iterator<Item = (usize, u16, &T)> {
    let start = window_start(items.len(), selected, height);
    items
        .iter()
        .skip(start)
        .take(height as usize)
        .enumerate()
        .map(move |(row, item)| (start + row, row as u16, item))
}

fn window_start(len: usize, selected: usize, height: u16) -> usize {
    let h = height as usize;
    selected.saturating_sub(h / 2).min(len.saturating_sub(h))
}

impl ViewState {
    pub(crate) fn overlay_len(&self) -> usize {
        match self.overlay {
            OverlayMode::Roles => self.role_rows.len(),
            OverlayMode::Skills => self.skill_rows.len(),
            OverlayMode::Tasks => self.sessions.len(),
            OverlayMode::Changes => self.change_groups.iter().map(|g| g.items.len()).sum(),
            OverlayMode::Patterns => self.pattern_rows.len(),
            OverlayMode::Work => self.work.lines.len(),
            OverlayMode::Remote => 0,
            OverlayMode::Catalog => self.catalog_lines.len(),
            OverlayMode::Machines => self.machine_rows.len(),
            OverlayMode::Plugins => self.plugins.rows.len(),
            OverlayMode::Help => HELP_ROWS.len(),
            OverlayMode::None => 0,
        }
    }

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

    pub fn has_topology(&self) -> bool {
        !self.directory.is_empty()
            || self
                .sessions
                .iter()
                .any(|s| s.workspace.is_some() && s.tab.is_some())
    }

    pub(crate) fn selected_label(&self) -> Option<(String, Option<String>)> {
        if !self.sidebar_open {
            return None;
        }
        match self.tree_rows().get(self.tree_selected)? {
            TreeRow::Workspace { id, name, .. } => Some((id.to_string(), name.clone())),
            TreeRow::Tab { id, name, .. } => Some((id.to_string(), name.clone())),
            TreeRow::Pane { session, .. } => {
                let pane = self.session_by_id(*session)?;
                Some((pane.pane_id.clone()?, pane.names.pane.clone()))
            }
            // Another machine's names are not ours to change.
            TreeRow::Machine { .. } | TreeRow::RemotePane { .. } => None,
        }
    }

    pub(crate) fn empty_tree_target(&self) -> bool {
        match self.tree_rows().get(self.tree_selected) {
            Some(TreeRow::Workspace { id, .. }) => {
                !self.sessions.iter().any(|s| s.workspace == Some(*id))
            }
            Some(TreeRow::Tab { id, .. }) => !self.sessions.iter().any(|s| s.tab == Some(*id)),
            _ => false,
        }
    }

    /// The local tree, then one row per online machine with the terminals it lets this one open.
    /// While a filter is typed only local rows stay: the remote ones are not searched.
    pub fn tree_rows(&self) -> Vec<TreeRow> {
        let mut rows = self.local_tree_rows();
        if self.filter_input.is_empty() {
            rows.extend(crate::remote_tree::rows(&self.remote_tree));
        }
        rows
    }

    fn local_tree_rows(&self) -> Vec<TreeRow> {
        workspace_tree(
            &self.sessions,
            &self.directory,
            self.active_tab,
            self.panes.focused(),
            &self.collapsed_workspaces,
            &self.collapsed_tabs,
            &self.filter_input,
        )
    }

    pub(crate) fn effective_ascii(&self) -> bool {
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

pub(crate) fn accent(state: &ViewState) -> Color {
    resolve_palette(&state.theme).accent_nav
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
    ClosePane(SessionId),
    SelectSession(usize),
    ToggleWorkspace(WorkspaceId),
    /// A row of the sidebar that belongs to another machine (by its position in the tree).
    ActivateTreeRow(usize),
    SelectTab(TabId),
    CloseTab(TabId),
    FocusAgent(SessionId),
    ToggleFocusMode,
    ToggleReadOnly,
    ToggleSidebar,
    NewSession,
    NewWorkspace,
    NewTab,
    SplitVertical,
    SplitHorizontal,
    NextPane,
    ToggleZoom,
    JumpNextAttention,
    OpenCommandPalette,
    OpenRolesOverlay,
    OpenSkillsOverlay,
    OpenChangesOverlay,
    OpenTasksOverlay,
    OpenMachinesOverlay,
    OpenPatternsOverlay,
    OpenHelpOverlay,
    CloseOverlay,
    SpawnRoleIndex(usize),
    ToggleSkillIndex(usize),
    SelectChangeIndex(usize),
    FocusTaskSession(SessionId),
    StopTaskSession(SessionId),
    AttachMachineIndex(usize),
    RunPatternIndex(usize),
    PrefillRoleNew,
    PrefillSkillNew,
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
    pub agents_rect: Option<Rect>,
    pub agent_start: usize,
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
    let show_tab_bar = state.tui.show_top_bar && state.has_topology();
    let tab_h = if show_tab_bar { 1 } else { 0 };
    let foot_h = if state.tui.show_footer { 1 } else { 0 };
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_h),
            Constraint::Length(tab_h),
            Constraint::Min(3),
            Constraint::Length(foot_h),
        ])
        .split(area);

    if state.tui.show_top_bar {
        render_top_bar(frame, vertical[0], state, &palette, &mut metrics.regions);
    }
    if show_tab_bar {
        render_tab_bar(frame, vertical[1], state, &palette, &mut metrics.regions);
    }

    let pane_area = if state.sidebar_open && vertical[2].width >= 48 {
        let default_w = if vertical[2].width >= 120 { 30 } else { 22 };
        let sidebar_w = state
            .tui
            .sidebar_width
            .unwrap_or(default_w)
            .min(vertical[2].width.saturating_sub(20));
        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_w), Constraint::Min(20)])
            .split(vertical[2]);
        metrics.sidebar_rect = Some(horiz[0]);
        if state.has_topology() {
            render_workspace_and_agents_sidebar(frame, horiz[0], state, &palette, &mut metrics);
        } else {
            render_legacy_sidebar(frame, horiz[0], state, &palette, &mut metrics.regions);
        }
        horiz[1]
    } else {
        vertical[2]
    };

    metrics.panes = render_panes(frame, pane_area, state, &palette, &mut metrics.regions);
    if state.tui.show_footer {
        render_footer(frame, vertical[3], state, &palette, &mut metrics.regions);
    }
    if state.overlay != OverlayMode::None {
        // Preserve pane geometry for PTY resizes, but only expose modal actions.
        frame
            .buffer_mut()
            .set_style(area, Style::default().add_modifier(Modifier::DIM));
        metrics.regions.clear();
        metrics.sidebar_rect = None;
        metrics.agents_rect = None;
        render_modal_overlay(frame, area, state, &palette, &mut metrics.regions);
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
        Some(s) => {
            let loc = match (s.workspace, s.tab) {
                (Some(w), Some(t)) => format!("{w}:t{} ", t.number()),
                _ => String::new(),
            };
            match s.child_pid {
                Some(pid) => format!("{loc}{} (pid {pid}) [{}]", s.id, short_state(&s.state)),
                None => format!("{loc}{} [{}]", s.id, short_state(&s.state)),
            }
        }
        None => "no active session".to_string(),
    };
    let prefix_label = fmt_prefix(&state.keymap.prefix);
    let mode_label = match (state.focus, state.prefix_armed) {
        (FocusMode::Pty, true) => format!("PREFIX {prefix_label}"),
        (FocusMode::Pty, false) => "PTY".to_string(),
        (FocusMode::Nav, _) if !state.leader_seq.is_empty() => {
            format!("LEADER <Space>{}", state.leader_seq.trim())
        }
        (FocusMode::Nav, _) => "NAV".to_string(),
        (FocusMode::Command, _) => "CMD".to_string(),
        (FocusMode::Filter, _) => "FILTER".to_string(),
    };
    let ascii = state.effective_ascii();
    let bar_style = if ascii {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().bg(palette.bar_bg).fg(palette.bar_fg)
    };
    let mode_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else if state.prefix_armed
        || !state.leader_seq.is_empty()
        || matches!(state.focus, FocusMode::Command | FocusMode::Filter)
    {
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

    if let Some(focused_id) = state.panes.focused() {
        let is_ro = state.read_only_panes.contains(&focused_id);
        let ro_label = if is_ro { " [RO]" } else { " [RW]" };
        let ro_w = ro_label.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, ro_w.min(area_right - cursor_x), 1),
                action: HitAction::ToggleReadOnly,
            });
        }
        let ro_style = if is_ro {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.accent_prefix)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            }
        } else {
            Style::default()
        };
        spans.push(Span::styled(ro_label, ro_style));
        cursor_x = cursor_x.saturating_add(ro_w);
    }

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
        cursor_x = cursor_x.saturating_add(badge_w);
        spans.push(Span::styled(
            badge,
            Style::default().add_modifier(Modifier::BOLD),
        ));
    }

    if !state.unseen_attention.is_empty() {
        let sep = " ";
        cursor_x = cursor_x.saturating_add(1);
        let badge = format!(" !{} ", state.unseen_attention.len());
        let badge_w = badge.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, badge_w.min(area_right - cursor_x), 1),
                action: HitAction::JumpNextAttention,
            });
        }
        let attn_style = if ascii {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
                .bg(palette.accent_prefix)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        };
        spans.push(Span::raw(sep));
        spans.push(Span::styled(badge, attn_style));
    }

    if let Some(bytes) = state.active_session().and_then(|s| s.memory_bytes) {
        spans.push(Span::raw(format!(" | mem: {}", format_bytes_human(bytes))));
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line).style(bar_style), area);
}

fn render_tab_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let bar_style = if ascii {
        Style::default()
    } else {
        Style::default().bg(palette.bar_bg).fg(palette.bar_fg)
    };
    let active_ws = state
        .active_workspace
        .or_else(|| state.active_session().and_then(|s| s.workspace));
    let tabs = build_tab_bar(&state.sessions, active_ws, state.active_tab);

    let ws_tag = match active_ws {
        Some(w) => format!(" [{w}] "),
        None => " [ws] ".to_string(),
    };
    let mut cursor_x = area.x;
    let area_right = area.x.saturating_add(area.width);

    let mut spans = vec![Span::styled(
        ws_tag.clone(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    cursor_x = cursor_x.saturating_add(ws_tag.chars().count() as u16);

    let close_glyph = if ascii { "x " } else { "× " };
    let close_w = close_glyph.chars().count() as u16;

    for (idx, item) in tabs.iter().enumerate() {
        let attn = if item.has_attention { "!" } else { "" };
        let star = if item.is_active { "*" } else { "" };
        let pane_tag = if item.pane_count > 1 {
            format!("({})", item.pane_count)
        } else {
            String::new()
        };
        let label = format!(" {}:{}{pane_tag}{attn}{star} ", idx + 1, item.label);
        let w = label.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, w.min(area_right - cursor_x), 1),
                action: HitAction::SelectTab(item.id),
            });
        }
        let tab_style = if item.is_active {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else if item.has_attention && !ascii {
            Style::default()
                .fg(palette.accent_prefix)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let close_style = if ascii {
            tab_style
        } else if item.is_active {
            Style::default()
                .bg(palette.selection_bg)
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.border_inactive)
        };
        spans.push(Span::styled(label, tab_style));
        cursor_x = cursor_x.saturating_add(w);

        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, close_w.min(area_right - cursor_x), 1),
                action: HitAction::CloseTab(item.id),
            });
        }
        spans.push(Span::styled(close_glyph, close_style));
        cursor_x = cursor_x.saturating_add(close_w);

        spans.push(Span::raw(" "));
        cursor_x = cursor_x.saturating_add(1);
    }

    let action_pills: [(&str, HitAction); 9] = [
        ("[+Tab]", HitAction::NewTab),
        ("[+WS]", HitAction::NewWorkspace),
        ("[Roles]", HitAction::OpenRolesOverlay),
        ("[Skills]", HitAction::OpenSkillsOverlay),
        ("[Diff]", HitAction::OpenChangesOverlay),
        ("[Tasks]", HitAction::OpenTasksOverlay),
        ("[Hosts]", HitAction::OpenMachinesOverlay),
        ("[Patterns]", HitAction::OpenPatternsOverlay),
        ("[?]", HitAction::OpenHelpOverlay),
    ];
    let pill_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.accent_pty)
            .add_modifier(Modifier::BOLD)
    };
    for (label, action) in action_pills {
        let w = label.chars().count() as u16;
        if area.height > 0 && cursor_x < area_right {
            regions.push(HitRegion {
                rect: Rect::new(cursor_x, area.y, w.min(area_right - cursor_x), 1),
                action,
            });
        }
        spans.push(Span::styled(label, pill_style));
        cursor_x = cursor_x.saturating_add(w);
        spans.push(Span::raw(" "));
        cursor_x = cursor_x.saturating_add(1);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar_style), area);
}

fn render_workspace_and_agents_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    metrics: &mut LayoutMetrics,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(area);

    render_workspace_tree_panel(frame, chunks[0], state, palette, &mut metrics.regions);
    metrics.agents_rect = Some(chunks[1]);
    metrics.agent_start =
        render_agents_panel(frame, chunks[1], state, palette, &mut metrics.regions);
}

fn render_workspace_tree_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let focused = matches!(state.focus, FocusMode::Nav | FocusMode::Filter);
    let border_style = if ascii {
        Style::default()
    } else if focused {
        Style::default().fg(palette.accent_nav)
    } else {
        Style::default().fg(palette.border_inactive)
    };

    let title = if state.filter_input.is_empty() {
        " Workspaces ".to_string()
    } else {
        format!(" Workspaces [/{}] ", state.filter_input)
    };
    let close_title = if ascii { "[x]" } else { "[×]" };
    let close_title_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
    if area.width >= 16 && area.height >= 2 {
        block = block
            .title_top(Line::from(Span::styled(close_title, close_title_style)).right_aligned());
    }
    let inner = block.inner(area);

    let rows = state.tree_rows();
    let selected_idx = if focused {
        state.tree_selected
    } else {
        rows.iter()
            .position(|row| {
                matches!(
                    row,
                    TreeRow::Pane {
                        is_focused: true,
                        ..
                    }
                )
            })
            .unwrap_or(state.tree_selected)
    }
    .min(rows.len().saturating_sub(1));
    let mut lines = Vec::new();

    if rows.is_empty() {
        lines.push(Line::from(" (no matches)"));
    } else {
        for (idx, y, row) in visible_rows(&rows, selected_idx, inner.height) {
            let is_sel = focused && idx == selected_idx;
            let (text, action, base_style) = match row {
                TreeRow::Workspace {
                    id,
                    name,
                    tab_count,
                    pane_count,
                    collapsed,
                    has_attention,
                } => {
                    let arrow = if *collapsed {
                        if ascii { ">" } else { "▸" }
                    } else if ascii {
                        "v"
                    } else {
                        "▾"
                    };
                    let attn = if *has_attention { " !" } else { "" };
                    let title = match name {
                        Some(n) => format!("{n} {id}"),
                        None => id.to_string(),
                    };
                    let text = format!("{arrow} {title} ({tab_count}t/{pane_count}p){attn}");
                    let style = if *has_attention && !ascii {
                        Style::default()
                            .fg(palette.accent_prefix)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().add_modifier(Modifier::BOLD)
                    };
                    (text, HitAction::ToggleWorkspace(*id), style)
                }
                TreeRow::Tab {
                    id,
                    name,
                    pane_count,
                    collapsed,
                    is_active,
                    ..
                } => {
                    let arrow = if *collapsed {
                        if ascii { ">" } else { "▸" }
                    } else if ascii {
                        "v"
                    } else {
                        "▾"
                    };
                    let star = if *is_active { "*" } else { "" };
                    let title = match name {
                        Some(n) => format!("{n} t{}", id.number()),
                        None => format!("t{}", id.number()),
                    };
                    let text = format!("  {arrow} {title} ({pane_count}){star}");
                    let style = if *is_active && !ascii {
                        Style::default()
                            .fg(palette.accent_pty)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    (text, HitAction::SelectTab(*id), style)
                }
                TreeRow::Pane {
                    session,
                    pane_label,
                    activity,
                    is_focused,
                    mark,
                    ..
                } => {
                    let icon = activity.icon(ascii);
                    let marker = if *is_focused { ">" } else { " " };
                    let mark = mark.map(|m| format!("[{m}] ")).unwrap_or_default();
                    let label = format!("   {marker}{icon} {mark}{pane_label} ({session})");
                    let style = if *is_focused {
                        if ascii {
                            Style::default().add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                                .fg(palette.accent_pty)
                                .add_modifier(Modifier::BOLD)
                        }
                    } else {
                        activity_style(*activity, ascii, palette)
                    };
                    (label, HitAction::FocusPane(*session), style)
                }
                TreeRow::Machine {
                    id,
                    status,
                    collapsed,
                } => {
                    let arrow = if *collapsed {
                        if ascii { ">" } else { "▸" }
                    } else if ascii {
                        "v"
                    } else {
                        "▾"
                    };
                    let name = &id[..id.len().min(8)];
                    let text = format!("{arrow} @{name} ({status})");
                    (
                        text,
                        HitAction::ActivateTreeRow(idx),
                        Style::default().add_modifier(Modifier::BOLD),
                    )
                }
                TreeRow::RemotePane {
                    target,
                    pane,
                    write,
                    ..
                } => {
                    let tag = if *write { "[RW]" } else { "[RO]" };
                    (
                        format!("   {tag} {pane} ({target})"),
                        HitAction::ActivateTreeRow(idx),
                        Style::default(),
                    )
                }
            };

            let row_style = if is_sel {
                if ascii {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(palette.selection_bg)
                        .fg(palette.selection_fg)
                        .add_modifier(Modifier::BOLD)
                }
            } else {
                base_style
            };
            if inner.width > 0 {
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y.saturating_add(y), inner.width, 1),
                    action,
                });
            }
            lines.push(Line::from(Span::styled(text, row_style)));
        }

        // Clickable "[+Tab]" / "[+WS]" quick row beneath the tree when vertical space allows.
        let btn_y = u16::try_from(rows.len())
            .unwrap_or(u16::MAX)
            .saturating_add(1);
        if btn_y < inner.height && inner.width >= 12 {
            lines.push(Line::default());
            let btn_style = if ascii {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(palette.accent_pty)
                    .add_modifier(Modifier::BOLD)
            };
            let t_lbl = " [+Tab]";
            let w_lbl = " [+WS]";
            lines.push(Line::from(vec![
                Span::styled(t_lbl, btn_style),
                Span::styled(w_lbl, btn_style),
            ]));
            let tx = inner.x;
            let tw = (t_lbl.len() as u16).min(inner.width);
            regions.push(HitRegion {
                rect: Rect::new(tx, inner.y.saturating_add(btn_y), tw, 1),
                action: HitAction::NewTab,
            });
            let wx = tx.saturating_add(tw);
            if wx < inner.x.saturating_add(inner.width) {
                let ww = (w_lbl.len() as u16).min(inner.x.saturating_add(inner.width) - wx);
                regions.push(HitRegion {
                    rect: Rect::new(wx, inner.y.saturating_add(btn_y), ww, 1),
                    action: HitAction::NewWorkspace,
                });
            }
        }
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_agents_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) -> usize {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let entries = build_agents_panel(
        &state.sessions,
        state.panes.focused(),
        &state.unseen_attention,
    );
    let active_count = entries
        .iter()
        .filter(|e| matches!(e.activity, AgentActivity::Working | AgentActivity::Blocked))
        .count();
    let title = format!(" Agents ({active_count}/{}) ", entries.len());
    let border_style = if ascii {
        Style::default()
    } else if !state.unseen_attention.is_empty() {
        Style::default().fg(palette.accent_prefix)
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let close_title = if ascii { "[x]" } else { "[×]" };
    let close_title_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
    if area.width >= 16 && area.height >= 2 {
        block = block
            .title_top(Line::from(Span::styled(close_title, close_title_style)).right_aligned());
    }
    let inner = block.inner(area);

    let focus = entries
        .iter()
        .position(|e| e.is_focused)
        .unwrap_or_default();
    let start = state
        .agent_offset
        .unwrap_or_else(|| window_start(entries.len(), focus, inner.height))
        .min(entries.len().saturating_sub(inner.height as usize));
    let mut lines = Vec::new();
    if entries.is_empty() {
        lines.push(Line::from(" (no active agents)"));
    } else {
        for (y, entry) in entries
            .iter()
            .skip(start)
            .take(inner.height as usize)
            .enumerate()
        {
            let icon = entry.activity.icon(ascii);
            let loc = match (entry.workspace, entry.tab) {
                (Some(w), Some(t)) => format!(" {w}:t{}", t.number()),
                _ => String::new(),
            };
            let identity_tag = match (&entry.role, &entry.provider) {
                (Some(r), Some(p)) => format!(" [{r}·{p}]"),
                (Some(r), None) => format!(" [{r}]"),
                (None, Some(p)) => format!(" [{p}]"),
                (None, None) => String::new(),
            };
            let unseen_tag = if entry.unseen { " *" } else { "" };
            let mark = entry.mark.map(|m| format!("[{m}] ")).unwrap_or_default();
            let text = format!(
                "{icon} {mark}{}{identity_tag} [{}]{loc}{unseen_tag}",
                entry.display_name,
                entry.activity.label()
            );
            let style = if entry.is_focused {
                if ascii {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(palette.selection_bg)
                        .fg(palette.selection_fg)
                        .add_modifier(Modifier::BOLD)
                }
            } else {
                activity_style(entry.activity, ascii, palette)
            };
            if inner.width > 0 {
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y.saturating_add(y as u16), inner.width, 1),
                    action: HitAction::FocusAgent(entry.session),
                });
            }
            lines.push(Line::from(Span::styled(text, style)));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
    start
}

fn activity_style(activity: AgentActivity, ascii: bool, palette: &Palette) -> Style {
    if ascii {
        return match activity {
            AgentActivity::Blocked => Style::default().add_modifier(Modifier::BOLD),
            _ => Style::default(),
        };
    }
    match activity {
        AgentActivity::Blocked => Style::default()
            .fg(palette.accent_prefix)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Working => Style::default()
            .fg(palette.accent_pty)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Done => Style::default().fg(palette.accent_nav),
        AgentActivity::Idle | AgentActivity::Exited => Style::default().fg(palette.border_inactive),
    }
}

fn render_legacy_sidebar(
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
        for (idx, y, s) in visible_rows(&state.sessions, state.selected, inner.height) {
            let marker = if idx == state.selected { ">" } else { " " };
            let pid = s
                .child_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let mark = s.mark.map(|m| format!(" [{m}]")).unwrap_or_default();
            let row = format!("{marker} {}{mark} [{}] {pid}", s.id, short_state(&s.state));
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
            if inner.width > 0 {
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y.saturating_add(y), inner.width, 1),
                    action: HitAction::SelectSession(idx),
                });
            }
            lines.push(Line::from(Span::styled(row, row_style)));
        }
        let new_row_idx = u16::try_from(state.sessions.len())
            .unwrap_or(u16::MAX)
            .saturating_add(1);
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
            "No running sessions. Press {} {} or click [+Tab] to start a shell.",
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
        // Clickable close button `[×]` / `[x]` rendered at the top-right corner of the pane border.
        if rect.width >= 16 && rect.height >= 2 {
            let btn_w = 3u16;
            let btn_x = rect.x.saturating_add(rect.width.saturating_sub(btn_w + 1));
            regions.push(HitRegion {
                rect: Rect::new(btn_x, rect.y, btn_w, 1),
                action: HitAction::ClosePane(sid),
            });
        }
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
    let ro_tag = if state.read_only_panes.contains(&session_id) {
        " [RO]"
    } else {
        ""
    };
    let title = match state.session_by_id(session_id) {
        Some(s) => {
            let pane_part = match (s.names.pane.as_deref(), s.pane_id.as_deref()) {
                (Some(n), Some(p)) => format!(" {n} [{p}]"),
                (Some(n), None) => format!(" {n}"),
                (None, Some(p)) => format!(" [{p}]"),
                (None, None) => String::new(),
            };
            let mark_part = s.mark.map(|m| format!("[{m}] ")).unwrap_or_default();
            let agent_part = s
                .agent_name
                .as_deref()
                .map(|a| format!(" @{a}"))
                .unwrap_or_default();
            match s.child_pid {
                Some(pid) => {
                    format!(
                        " {mark_part}{}{agent_part}{pane_part} (pid {pid}){ro_tag}{zoom_tag} ",
                        s.id
                    )
                }
                None => format!(
                    " {mark_part}{}{agent_part}{pane_part}{ro_tag}{zoom_tag} ",
                    s.id
                ),
            }
        }
        None => format!(" {session_id}{ro_tag}{zoom_tag} "),
    };
    let close_title = if ascii { "[x]" } else { "[×]" };
    let close_title_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
    if area.width >= 16 && area.height >= 2 {
        block = block
            .title_top(Line::from(Span::styled(close_title, close_title_style)).right_aligned());
    }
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

    if state.focus == FocusMode::Command {
        let prompt = format!(
            " :{}  (ws new | tabnew | agent <name> | vs | sp | nb | zoom | reload | q)",
            state.command_input
        );
        frame.render_widget(Paragraph::new(prompt).style(style), area);
        if area.width > 2 && area.height > 0 {
            let cx = area
                .x
                .saturating_add(2 + state.command_input.chars().count() as u16)
                .min(area.x.saturating_add(area.width.saturating_sub(1)));
            frame.set_cursor_position(Position::new(cx, area.y));
        }
        return;
    }

    if state.focus == FocusMode::Filter {
        let prompt = format!(" /{}  (Enter keep | Esc clear)", state.filter_input);
        frame.render_widget(Paragraph::new(prompt).style(style), area);
        if area.width > 2 && area.height > 0 {
            let cx = area
                .x
                .saturating_add(2 + state.filter_input.chars().count() as u16)
                .min(area.x.saturating_add(area.width.saturating_sub(1)));
            frame.set_cursor_position(Position::new(cx, area.y));
        }
        return;
    }

    if !state.leader_seq.is_empty() {
        let hint = match state.leader_seq.as_str() {
            " " => " <Space>: e explorer | w window/ws | t tab | a agent | c config",
            " r" => " <Space>r: r rename | l roles | n new-role | s spawn",
            " w" => " <Space>w: v vsplit | s hsplit | w next-pane | z zoom | n new-ws | q stop",
            " t" => " <Space>t: n new-tab | l next-tab | h prev-tab",
            " a" => " <Space>a: n next-blocked-agent",
            " c" => " <Space>c: r reload-config",
            _ => " <Space>: Esc cancel",
        };
        frame.render_widget(Paragraph::new(hint).style(style), area);
        return;
    }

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
    let mut buttons: Vec<(String, HitAction)> = vec![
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
    if wide {
        buttons.push(("[: cmd]".to_string(), HitAction::OpenCommandPalette));
        buttons.push(("[R roles]".to_string(), HitAction::OpenRolesOverlay));
        buttons.push(("[S skills]".to_string(), HitAction::OpenSkillsOverlay));
        buttons.push(("[? help]".to_string(), HitAction::OpenHelpOverlay));
    }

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

/// The screen of a terminal as lines to draw, as many as fit.
fn screen_lines(snap: &ScreenSnapshot, height: usize, ascii: bool) -> Vec<Line<'_>> {
    snap.lines
        .iter()
        .take(height)
        .map(|row| {
            if row.runs.is_empty() {
                return Line::default();
            }
            Line::from(
                row.runs
                    .iter()
                    .map(|r| {
                        let style = if ascii {
                            ascii_style(r.flags)
                        } else {
                            vt_style(r.fg, r.bg, r.flags)
                        };
                        Span::styled(r.text.as_str(), style)
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

/// The body of the remote-terminal modal: the other machine's screen, and a note line under it
/// while connecting or after it ended.
fn render_remote_body(frame: &mut Frame<'_>, inner: Rect, state: &ViewState, ascii: bool) {
    let remote = &state.remote;
    // Two lines at the bottom: the note (why it ended, when it did) and the status line.
    let status_h = u16::from(inner.height >= 4);
    let note_h = u16::from(!remote.note.is_empty());
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(note_h + status_h),
    );
    match &remote.screen {
        Some(snap) => {
            frame.render_widget(
                Paragraph::new(screen_lines(snap, body.height as usize, ascii)),
                body,
            );
            if remote.writable && snap.cursor_visible && remote.note.is_empty() {
                let cx = body
                    .x
                    .saturating_add(snap.cursor_col.min(body.width.saturating_sub(1)));
                let cy = body
                    .y
                    .saturating_add(snap.cursor_row.min(body.height.saturating_sub(1)));
                frame.set_cursor_position(Position::new(cx, cy));
            }
        }
        None => frame.render_widget(Paragraph::new("Connecting..."), body),
    }
    if note_h == 1 {
        let style = Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED);
        frame.render_widget(
            Paragraph::new(Line::from(remote.note.as_str()).style(style)),
            Rect::new(inner.x, inner.y + body.height, inner.width, 1),
        );
    }
    if status_h == 1 {
        let text = remote_status(state);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(&text, inner.width as usize),
                Style::default().add_modifier(Modifier::DIM),
            ))),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}

/// The status line under a remote terminal: which machine, how it is reached, whether this
/// side may type, and how to leave. ASCII only, so it reads the same everywhere.
pub fn remote_status(state: &ViewState) -> String {
    remote_status_for(&state.remote, &state.remote_tree)
}

pub fn remote_status_for(r: &RemoteView, tree: &RemoteTree) -> String {
    let found = (r.machine.len() >= 4)
        .then(|| tree.machines.iter().find(|m| m.id.starts_with(&r.machine)))
        .flatten();
    let name: String = found
        .map_or(r.machine.as_str(), |m| m.id.as_str())
        .chars()
        .take(12)
        .collect();
    let route = match found {
        Some(m) => match (&m.via, m.rtt_ms) {
            (Some(v), Some(ms)) => format!("{v} {ms}ms"),
            (Some(v), None) => v.clone(),
            _ => "route unknown".into(),
        },
        None => "route unknown".into(),
    };
    let mode = if r.screen.is_none() {
        "connecting"
    } else if r.writable {
        "WRITE"
    } else {
        "WATCH"
    };
    match r.assignment_phase.as_deref() {
        Some("cancel_pending") => {
            let full = format!(" @{name} | {route} | {mode} | CANCEL_PENDING | Ctrl-\\ leaves");
            if full.len() <= 80 {
                full
            } else {
                let short_name: String = name.chars().take(8).collect();
                format!(" @{short_name} | {mode} | CANCEL_PENDING | Ctrl-\\ leaves")
            }
        }
        Some(phase) if !phase.is_empty() => {
            let full = format!(" @{name} | {route} | {mode} | {phase} | Ctrl-\\ leaves");
            if full.len() <= 80 {
                full
            } else {
                let short_name: String = name.chars().take(8).collect();
                format!(" @{short_name} | {mode} | {phase} | Ctrl-\\ leaves")
            }
        }
        _ => format!(" @{name} | {route} | {mode} | Ctrl-\\ leaves"),
    }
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

/// The columns and rows a remote terminal gets inside the modal for a window of this size: what
/// `render_modal_overlay` leaves after its borders, the note line and the status line.
pub fn remote_fit(width: u16, height: u16) -> (u16, u16) {
    let modal_w = width.saturating_sub(4).clamp(40, 112).min(width);
    let modal_h = height.saturating_sub(4).clamp(14, 30).min(height);
    (modal_w.saturating_sub(2), modal_h.saturating_sub(4))
}

fn render_modal_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let modal_w = area.width.saturating_sub(4).clamp(40, 112).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(14, 30).min(area.height);
    let modal_x = area
        .x
        .saturating_add(area.width.saturating_sub(modal_w) / 2);
    let modal_y = area
        .y
        .saturating_add(area.height.saturating_sub(modal_h) / 2);
    let rect = Rect::new(modal_x, modal_y, modal_w, modal_h);

    frame.render_widget(Clear, rect);

    let title = match state.overlay {
        OverlayMode::Roles => format!(
            " Roles ({}) — Enter/click [Spawn] | Esc close ",
            state.role_rows.len()
        ),
        OverlayMode::Skills => format!(
            " Skills ({}) — Space/click toggle global | Esc close ",
            state.skill_rows.len()
        ),
        OverlayMode::Changes => {
            let count = flatten_change_items(&state.change_groups).len();
            format!(" Git Changes ({count}) — s stage | u unstage | r refresh | :commit <msg> ")
        }
        OverlayMode::Tasks => {
            let total_mem: u64 = state.sessions.iter().filter_map(|s| s.memory_bytes).sum();
            // A sum that leaves someone out says so.
            let unknown = state
                .sessions
                .iter()
                .filter(|s| {
                    s.memory_bytes.is_none()
                        && matches!(
                            s.state,
                            StateInfo::Starting | StateInfo::Running | StateInfo::Stopping
                        )
                })
                .count();
            let mem_tag = match (total_mem, unknown) {
                (0, 0) => String::new(),
                (0, _) => " | RAM: unknown".to_string(),
                (_, 0) => format!(" | RAM: {}", format_bytes_human(total_mem)),
                _ => format!(
                    " | RAM: {} + {unknown} unknown",
                    format_bytes_human(total_mem)
                ),
            };
            format!(
                " Tasks / lowmem ({}){} — Enter Focus | x Stop | Esc close ",
                state.sessions.len(),
                mem_tag
            )
        }
        OverlayMode::Machines => format!(
            " Remote Machines / WireGuard ({}) — Enter/click [Attach] | Esc close ",
            state.machine_rows.len()
        ),
        OverlayMode::Plugins => format!(
            " Plugins ({}) | e enable | r reload | d disable | Esc close ",
            state.plugins.rows.len()
        ),
        OverlayMode::Patterns => format!(
            " Multi-Role Patterns ({}) — Enter/click [Run] | Esc close ",
            state.pattern_rows.len()
        ),
        OverlayMode::Work => format!(" Work {} | {} ", state.work.workspace, state.work.title),
        OverlayMode::Remote => format!(" {} ", state.remote.title),
        OverlayMode::Catalog if state.catalog_pending.is_some() => {
            " Catalog review | y save | Esc cancel ".into()
        }
        OverlayMode::Catalog => " Catalog | j/k scroll | Esc close ".into(),
        OverlayMode::Help => " Poimen Help & Shortcuts (?) — Esc close ".to_string(),
        OverlayMode::None => return,
    };
    let close_lbl = if ascii { "[x]" } else { "[×]" };
    let border_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.accent_nav)
            .add_modifier(Modifier::BOLD)
    };
    let close_style = if ascii {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title)
        .title_top(Line::from(Span::styled(close_lbl, close_style)).right_aligned());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    // Clickable `[×]` close button in top-right border of the modal.
    let close_w = close_lbl.chars().count() as u16;
    if rect.width > close_w + 1 {
        regions.push(HitRegion {
            rect: Rect::new(rect.x + rect.width - 1 - close_w, rect.y, close_w, 1),
            action: HitAction::CloseOverlay,
        });
    }

    if inner.height < 2 || inner.width < 10 {
        return;
    }

    if state.overlay == OverlayMode::Remote {
        render_remote_body(frame, inner, state, ascii);
        return;
    }

    if state.overlay == OverlayMode::Work {
        let prompt = Line::from(state.work.prompt.as_str()).style(border_style);
        frame.render_widget(
            Paragraph::new(prompt),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let body = Rect::new(
            inner.x,
            inner.y + 1,
            inner.width,
            inner.height.saturating_sub(1),
        );
        let lines: Vec<_> = visible_rows(&state.work.lines, state.overlay_selected, body.height)
            .map(|(i, _, line)| {
                if i == state.overlay_selected {
                    Line::from(format!("> {line}"))
                        .style(border_style.add_modifier(Modifier::REVERSED))
                } else {
                    Line::from(format!("  {line}"))
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), body);
        return;
    }

    // Header pill bar inside modal: [Roles] [Skills] [? Help] [+New Role] [+New Skill]
    let mut header_spans = Vec::new();
    let mut cx = inner.x;
    let right = inner.x.saturating_add(inner.width);
    let pills: [(&str, HitAction, bool); 9] = [
        (
            "[Roles]",
            HitAction::OpenRolesOverlay,
            state.overlay == OverlayMode::Roles,
        ),
        (
            "[Skills]",
            HitAction::OpenSkillsOverlay,
            state.overlay == OverlayMode::Skills,
        ),
        (
            "[Diff]",
            HitAction::OpenChangesOverlay,
            state.overlay == OverlayMode::Changes,
        ),
        (
            "[Tasks]",
            HitAction::OpenTasksOverlay,
            state.overlay == OverlayMode::Tasks,
        ),
        (
            "[Hosts]",
            HitAction::OpenMachinesOverlay,
            state.overlay == OverlayMode::Machines,
        ),
        (
            "[Patterns]",
            HitAction::OpenPatternsOverlay,
            state.overlay == OverlayMode::Patterns,
        ),
        (
            "[?]",
            HitAction::OpenHelpOverlay,
            state.overlay == OverlayMode::Help,
        ),
        ("[+Role]", HitAction::PrefillRoleNew, false),
        ("[+Skill]", HitAction::PrefillSkillNew, false),
    ];
    for (label, action, active) in pills {
        let w = label.chars().count() as u16;
        if cx < right {
            regions.push(HitRegion {
                rect: Rect::new(cx, inner.y, w.min(right - cx), 1),
                action,
            });
        }
        let st = if active {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else if ascii {
            Style::default()
        } else {
            Style::default().fg(palette.accent_pty)
        };
        header_spans.push(Span::styled(label, st));
        header_spans.push(Span::raw(" "));
        cx = cx.saturating_add(w + 1);
    }
    frame.render_widget(
        Paragraph::new(Line::from(header_spans)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    let len = state.overlay_len();
    if len != 0 && state.overlay != OverlayMode::Help {
        let hint = format!(" j/k  {}/{} ", (state.overlay_selected + 1).min(len), len);
        frame.render_widget(
            Paragraph::new(Line::from(hint).right_aligned())
                .style(Style::default().add_modifier(Modifier::DIM)),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }

    let body_area = Rect::new(
        inner.x,
        inner.y.saturating_add(2),
        inner.width,
        inner.height.saturating_sub(2),
    );
    if body_area.height == 0 {
        return;
    }

    let mut lines: Vec<Line<'_>> = Vec::new();
    match state.overlay {
        OverlayMode::Roles => {
            for (idx, y, r) in
                visible_rows(&state.role_rows, state.overlay_selected, body_area.height)
            {
                let selected = idx == state.overlay_selected;
                let wt = if r.worktree { "wt" } else { "-" };
                let ro = if r.read_only_default { "RO" } else { "RW" };
                let marker = if selected { ">" } else { " " };
                let row_text = format!(
                    "{marker} [Spawn] {:<10} {:<7} perm:{:<4} {ro} {wt:<2} sk:{}",
                    r.name,
                    r.vendor,
                    r.permission_ceiling,
                    r.skills.len()
                );
                let st = if selected {
                    if ascii {
                        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
                    } else {
                        Style::default()
                            .bg(palette.selection_bg)
                            .fg(palette.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    }
                } else {
                    Style::default()
                };
                regions.push(HitRegion {
                    rect: Rect::new(body_area.x, body_area.y + y, body_area.width, 1),
                    action: HitAction::SpawnRoleIndex(idx),
                });
                lines.push(Line::from(Span::styled(row_text, st)));
            }
        }
        OverlayMode::Skills => {
            for (idx, y, s) in
                visible_rows(&state.skill_rows, state.overlay_selected, body_area.height)
            {
                let selected = idx == state.overlay_selected;
                let marker = if selected { ">" } else { " " };
                let flags = match (s.is_global, s.is_disabled) {
                    (_, true) => "[off]   ",
                    (true, false) => "[global]",
                    (false, false) => "[role]  ",
                };
                let row_text = format!(
                    "{marker} {flags} {:<20} ({:<8}) {}",
                    s.name, s.tier, s.description
                );
                let st = if selected {
                    if ascii {
                        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
                    } else {
                        Style::default()
                            .bg(palette.selection_bg)
                            .fg(palette.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    }
                } else if s.is_disabled && !ascii {
                    Style::default().fg(palette.border_inactive)
                } else {
                    Style::default()
                };
                regions.push(HitRegion {
                    rect: Rect::new(body_area.x, body_area.y + y, body_area.width, 1),
                    action: HitAction::ToggleSkillIndex(idx),
                });
                lines.push(Line::from(Span::styled(row_text, st)));
            }
        }
        OverlayMode::Changes => {
            render_changes_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Tasks => {
            render_tasks_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Machines => {
            render_machines_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Patterns => {
            render_patterns_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Work | OverlayMode::Remote => unreachable!(),
        OverlayMode::Plugins => {
            let (text, selected) = state.plugins.lines(
                state.overlay_selected,
                body_area.width as usize,
                body_area.height as usize,
            );
            for (i, row) in text.into_iter().enumerate() {
                let st = if i == selected && !state.plugins.rows.is_empty() {
                    Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(row, st)));
            }
        }
        OverlayMode::Catalog => {
            for (_, _, row) in visible_rows(
                &state.catalog_lines,
                state.overlay_selected,
                body_area.height,
            ) {
                lines.push(Line::from(row.as_str()));
            }
        }
        OverlayMode::Help => {
            for (_, _, &row) in visible_rows(HELP_ROWS, state.overlay_selected, body_area.height) {
                lines.push(Line::from(row));
            }
        }
        OverlayMode::None => {}
    }
    frame.render_widget(Paragraph::new(lines), body_area);
}

fn render_changes_modal_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    let split_horiz = area.width >= 96;
    let chunks = if split_horiz {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(area)
    };

    let list_area = chunks[0];
    let diff_area = chunks[1];

    let mut list_lines: Vec<Line<'_>> = Vec::new();
    let mut flat_idx: usize = 0;
    // A worktree header and a clean-worktree note consume screen rows,
    // but neither is a selectable file. Keep their two indices separate.
    let mut selected_row = 0;
    let mut total_rows = 0;
    let mut first_file = 0;
    for group in &state.change_groups {
        let end = first_file + group.items.len();
        if (first_file..end).contains(&state.overlay_selected) {
            selected_row = total_rows + 1 + state.overlay_selected - first_file;
        }
        first_file = end;
        total_rows += 1 + group.items.len().max(1);
    }
    let mut skip = window_start(total_rows, selected_row, list_area.height);
    let mut row_y: u16 = 0;
    if state.change_groups.is_empty() {
        list_lines.push(Line::from(if state.selected_diff_lines.is_empty() {
            " (not inside a git repository)"
        } else {
            " (cannot read Git changes)"
        }));
    } else {
        for grp in &state.change_groups {
            if row_y >= list_area.height {
                break;
            }
            let partial = if grp.truncated { "[partial] " } else { "" };
            let detached = if grp.detached_head { " [detached]" } else { "" };
            let wt_dir = grp
                .worktree_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(".");
            let hdr = format!(
                "{partial}{} / {} ({}{detached}) [{}]",
                grp.repo_name,
                wt_dir,
                grp.branch,
                grp.items.len()
            );
            let hdr_style = if ascii {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(palette.accent_nav)
                    .add_modifier(Modifier::BOLD)
            };
            if skip > 0 {
                skip -= 1;
            } else {
                list_lines.push(Line::from(Span::styled(hdr, hdr_style)));
                row_y += 1;
            }

            if grp.items.is_empty() && row_y < list_area.height {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                list_lines.push(Line::from("   (clean worktree)"));
                row_y += 1;
                continue;
            }
            for item in &grp.items {
                if skip > 0 {
                    skip -= 1;
                    flat_idx += 1;
                    continue;
                }
                if row_y >= list_area.height {
                    break;
                }
                let selected = flat_idx == state.overlay_selected;
                let marker = if selected { ">" } else { " " };
                let bin_tag = if item.binary { " [bin]" } else { "" };
                let row_text = format!(
                    " {marker}[{}] {:<9} {}{bin_tag}",
                    item.status_letter,
                    item.section.short_tag(),
                    item.display_path()
                );
                let st = if selected {
                    if ascii {
                        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
                    } else {
                        Style::default()
                            .bg(palette.selection_bg)
                            .fg(palette.selection_fg)
                            .add_modifier(Modifier::BOLD)
                    }
                } else if !ascii && item.status_letter == '!' {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                regions.push(HitRegion {
                    rect: Rect::new(list_area.x, list_area.y + row_y, list_area.width, 1),
                    action: HitAction::SelectChangeIndex(flat_idx),
                });
                list_lines.push(Line::from(Span::styled(row_text, st)));
                row_y += 1;
                flat_idx += 1;
            }
        }
    }
    frame.render_widget(Paragraph::new(list_lines), list_area);

    let mut diff_lines: Vec<Line<'_>> = Vec::new();
    if state.selected_diff_lines.is_empty() {
        diff_lines.push(Line::from(" Select a changed file to view unified diff."));
    } else {
        for raw in state
            .selected_diff_lines
            .iter()
            .take(diff_area.height as usize)
        {
            let st = if ascii {
                Style::default()
            } else if raw.starts_with('+') && !raw.starts_with("+++") {
                Style::default().fg(Color::Green)
            } else if raw.starts_with('-') && !raw.starts_with("---") {
                Style::default().fg(Color::Red)
            } else if raw.starts_with("@@") {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            diff_lines.push(Line::from(Span::styled(raw.as_str(), st)));
        }
    }
    let diff_block = Block::default()
        .borders(if split_horiz {
            Borders::LEFT
        } else {
            Borders::TOP
        })
        .border_set(active_border_set(state))
        .title(" Unified Diff ");
    frame.render_widget(Paragraph::new(diff_lines).block(diff_block), diff_area);
}

fn render_tasks_modal_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    let mut lines: Vec<Line<'_>> = Vec::new();
    let hdr = format!(
        " {:<3} {:<7} {:<16} {:<6} {:<8} {:<7} {:<2} ACTION",
        "SID", "PID", "AGENT/ROLE", "LOC", "RAM", "STATE", "LK"
    );
    lines.push(Line::from(Span::styled(
        hdr,
        Style::default().add_modifier(Modifier::BOLD),
    )));

    for (idx, y, s) in visible_rows(
        &state.sessions,
        state.overlay_selected,
        area.height.saturating_sub(1),
    ) {
        let y_off = y + 1;
        let selected = idx == state.overlay_selected;
        let marker = if selected { ">" } else { " " };
        let pid = s
            .child_pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let who = match (&s.agent_name, &s.agent_role) {
            (Some(a), Some(r)) => format!("@{a}[{r}]"),
            (Some(a), None) => format!("@{a}"),
            (None, _) => s.pane_id.clone().unwrap_or_else(|| "shell".to_string()),
        };
        let loc = match (s.workspace, s.tab) {
            (Some(w), Some(t)) => format!("{w}:t{}", t.number()),
            _ => "-".to_string(),
        };
        let ram = s
            .memory_bytes
            .map(format_bytes_human)
            .unwrap_or_else(|| "-".to_string());
        let lock = if state.read_only_panes.contains(&s.id) {
            "RO"
        } else {
            "RW"
        };
        let row_prefix = format!(
            "{marker}{:<3} {:<7} {:<16} {:<6} {:<8} {:<7} {:<2} ",
            s.id,
            pid,
            truncate_chars(&who, 16),
            truncate_chars(&loc, 6),
            truncate_chars(&ram, 8),
            truncate_chars(s.activity.label(), 7),
            lock
        );
        let focus_lbl = "[Focus]";
        let stop_lbl = " [Stop]";
        let base_st = if selected {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else {
            Style::default()
        };
        let stop_st = if ascii {
            base_st
        } else {
            base_st.fg(Color::Red)
        };

        let row_y = area.y + y_off;
        let prefix_w = row_prefix.chars().count() as u16;
        let focus_w = focus_lbl.chars().count() as u16;
        let stop_w = stop_lbl.chars().count() as u16;
        let right = area.x.saturating_add(area.width);
        let fx = area.x.saturating_add(prefix_w);
        regions.push(HitRegion {
            rect: Rect::new(area.x, row_y, (prefix_w + focus_w).min(area.width), 1),
            action: HitAction::FocusTaskSession(s.id),
        });
        let sx = fx.saturating_add(focus_w);
        if sx < right {
            regions.push(HitRegion {
                rect: Rect::new(sx, row_y, stop_w.min(right - sx), 1),
                action: HitAction::StopTaskSession(s.id),
            });
        }
        lines.push(Line::from(vec![
            Span::styled(row_prefix, base_st),
            Span::styled(focus_lbl, base_st),
            Span::styled(stop_lbl, stop_st),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_machines_modal_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    let mut lines: Vec<Line<'_>> = vec![Line::from(Span::styled(
        format!(
            " {:<12} {:<6} {:<16} {:<6} {:<10} ACTION",
            "MACHINE", "ROLE", "WG ADDRESS", "IFACE", "PRESENCE"
        ),
        Style::default().add_modifier(Modifier::BOLD),
    ))];
    for (idx, y, m) in visible_rows(
        &state.machine_rows,
        state.overlay_selected,
        area.height.saturating_sub(1),
    ) {
        let y_off = y + 1;
        let selected = idx == state.overlay_selected;
        let marker = if selected { ">" } else { " " };
        let iface = m.wireguard_iface.as_deref().unwrap_or("-");
        let action_lbl = if m.is_local { "[Local]" } else { "[Attach]" };
        let row = format!(
            "{marker}{:<12} {:<6} {:<16} {:<6} {:<10} {action_lbl}",
            truncate_chars(&m.name, 12),
            truncate_chars(&m.role, 6),
            truncate_chars(&m.address, 16),
            truncate_chars(iface, 6),
            m.presence.badge(),
        );
        let st = if selected {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else {
            Style::default()
        };
        regions.push(HitRegion {
            rect: Rect::new(area.x, area.y + y_off, area.width, 1),
            action: HitAction::AttachMachineIndex(idx),
        });
        lines.push(Line::from(Span::styled(row, st)));
    }
    render_fleet(&mut lines, area, state);
    render_pending(&mut lines, area, state);
    if (state.machine_rows.len() as u16
        + 2
        + fleet_height(&state.fleet)
        + 2
        + state.pending.len() as u16)
        < area.height
    {
        lines.push(Line::default());
        lines.push(Line::from(
            " Configure WireGuard peers under [machines.<name>] in ~/.config/poimen/config.toml (private VPN IPs only).",
        ));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// Lines the fleet section needs: a blank, a title, and a header plus a row each (or one note).
fn fleet_height(fleet: &FleetView) -> u16 {
    let body = match &fleet.note {
        Some(_) => 1,
        None => 1 + fleet.rows.len(),
    };
    (2 + body) as u16
}

fn fleet_presence(state: &str) -> &'static str {
    match state {
        "online" => MachinePresence::Online,
        "offline" => MachinePresence::Offline,
        _ => MachinePresence::Unknown,
    }
    .badge()
}

/// The network machines under the WireGuard table. ASCII only and within 60 columns, so it reads
/// the same at 80x24, in a plain terminal and over SSH (`09`).
fn render_fleet(lines: &mut Vec<Line<'static>>, area: Rect, state: &ViewState) {
    // The network section comes after the machine rows that fit; never push them out of the modal.
    let used = lines.len() as u16;
    if used + 3 > area.height {
        return;
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        " NETWORK (poimen mesh)".to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(format!(
        " m: other machines in the sidebar are {}",
        if state.remote_tree.hidden {
            "OFF"
        } else {
            "ON"
        }
    )));
    if let Some(note) = &state.fleet.note {
        lines.push(Line::from(format!(
            " {}",
            truncate_chars(note, area.width.saturating_sub(2) as usize)
        )));
        return;
    }
    lines.push(Line::from(Span::styled(
        format!(
            " {:<12} {:<10} {:<7} {:>6} {:>6} {:>4} {:>8}",
            "MACHINE", "STATE", "VIA", "RTT", "AGE", "SESS", "FREE"
        ),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let room = area.height.saturating_sub(lines.len() as u16) as usize;
    for r in state.fleet.rows.iter().take(room) {
        let dash = || "-".to_string();
        let free = r
            .mem_available_mib
            .map_or_else(dash, |m| format!("{:.1}G", m as f64 / 1024.0));
        lines.push(Line::from(format!(
            " {:<12} {:<10} {:<7} {:>6} {:>6} {:>4} {:>8}",
            // The fingerprint: the first 12 characters of the id, the same as `poimen mesh fleet`.
            r.id.chars().take(12).collect::<String>(),
            fleet_presence(&r.state),
            r.transport.clone().unwrap_or_else(dash),
            r.rtt_ms.map_or_else(dash, |v| format!("{v}ms")),
            r.age_secs.map_or_else(dash, |v| format!("{v}s")),
            r.sessions.map_or_else(dash, |v| v.to_string()),
            free,
        )));
    }
}

/// The machines asking to join, with the code to compare with the one on their own screen. Only the
/// oldest can be answered (`a` approve, `d` deny), so the code on screen is the code acted on.
fn render_pending(lines: &mut Vec<Line<'static>>, area: Rect, state: &ViewState) {
    if state.pending.is_empty() || lines.len() as u16 + 3 > area.height {
        return;
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        " WAITING TO JOIN - compare the code with the other screen".to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let room = area.height.saturating_sub(lines.len() as u16) as usize;
    for (n, p) in state
        .pending
        .iter()
        .take(room.saturating_sub(1))
        .enumerate()
    {
        let id: String = p.member.chars().take(12).collect();
        let mark = if n == 0 { ">" } else { " " };
        lines.push(Line::from(format!(
            "{mark}{}  {id}  {}s ago",
            p.code, p.age_secs
        )));
    }
    if lines.len() < area.height as usize {
        let hint = match (&state.pending_confirm, state.pending.first()) {
            (Some(code), Some(first)) if *code == first.code => {
                format!(" Approve {code}? y = yes, n = no")
            }
            _ => " a approve first | d deny first".to_string(),
        };
        lines.push(Line::from(hint));
    }
}

fn render_patterns_modal_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    let split_horiz = area.width >= 96;
    let chunks = if split_horiz {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area)
    };
    let list_area = chunks[0];
    let tree_area = chunks[1];

    let mut list_lines: Vec<Line<'_>> = Vec::new();
    for (idx, y, p) in visible_rows(
        &state.pattern_rows,
        state.overlay_selected,
        list_area.height,
    ) {
        let selected = idx == state.overlay_selected;
        let marker = if selected { ">" } else { " " };
        let chain: Vec<&str> = p.steps.iter().map(|s| s.role.as_str()).collect();
        let row = format!("{marker} [Run] {:<15} {}", p.name, chain.join("->"));
        let st = if selected {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else {
            Style::default()
        };
        regions.push(HitRegion {
            rect: Rect::new(list_area.x, list_area.y + y, list_area.width, 1),
            action: HitAction::RunPatternIndex(idx),
        });
        list_lines.push(Line::from(Span::styled(row, st)));
    }
    frame.render_widget(Paragraph::new(list_lines), list_area);

    let tree_lines: Vec<Line<'_>> = state
        .pattern_rows
        .get(state.overlay_selected)
        .map(render_pattern_ascii_tree)
        .unwrap_or_else(|| vec![" (no patterns configured)".to_string()])
        .into_iter()
        .map(Line::from)
        .collect();
    let tree_block = Block::default()
        .borders(if split_horiz {
            Borders::LEFT
        } else {
            Borders::TOP
        })
        .border_set(active_border_set(state))
        .title(" Delegation Tree (11 §8) ");
    frame.render_widget(Paragraph::new(tree_lines).block(tree_block), tree_area);
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('~');
        out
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

#[cfg(test)]
mod remote_intervention_tests {
    use super::*;

    fn sample_screen() -> ScreenSnapshot {
        ScreenSnapshot {
            seq: 1,
            output_offset: 0,
            rows: 24,
            cols: 80,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            alt_screen: false,
            mouse_reporting: false,
            mouse_sgr: false,
            lines: vec![],
        }
    }

    #[test]
    fn remote_status_shows_fleet_watch_write_cancel_pending_within_80_ascii_cols() {
        let mut tree = RemoteTree::default();
        tree.machines.push(RemoteMachine {
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            via: Some("direct".into()),
            rtt_ms: Some(14),
            listing: RemoteListing::Loading,
        });
        let mut remote = RemoteView {
            title: "remote".into(),
            machine: "aaaa".into(),
            screen: Some(sample_screen()),
            note: String::new(),
            writable: false,
            assignment_phase: None,
        };
        let watch = remote_status_for(&remote, &tree);
        assert!(watch.is_ascii() && watch.len() <= 80, "{watch:?}");
        assert!(watch.contains("WATCH"), "{watch:?}");
        assert!(watch.contains("Ctrl-\\ leaves"), "{watch:?}");

        remote.writable = true;
        remote.assignment_phase = Some("cancel_pending".into());
        let cancel = remote_status_for(&remote, &tree);
        assert!(cancel.is_ascii() && cancel.len() <= 80, "{cancel:?}");
        assert!(cancel.contains("WRITE"), "{cancel:?}");
        assert!(cancel.contains("CANCEL_PENDING"), "{cancel:?}");
        assert!(cancel.contains("Ctrl-\\ leaves"), "{cancel:?}");
    }
}
