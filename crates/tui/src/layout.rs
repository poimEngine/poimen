//! Workspace shell layout, clickable Tab bar, Neo-tree Workspace explorer, Herdr-style Agents panel,
//! and VT screen rendering driven by `poimen-config`.

pub mod actions;
pub mod close;
pub mod dialog;
use crate::activity::AgentActivity;
use crate::focus::FocusMode;
use crate::git_changes::{ChangesView, WorktreeChangesGroup, flatten_change_items};
use crate::split::PaneLayout;
use crate::workspace_tree::{
    Directory, HostFilter, SidebarGrouping, SidebarPresentation, SidebarState, TreeRow,
    build_agents_panel_with_sidebar, build_rail_projects, build_tab_bar,
    workspace_tree_with_sidebar,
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
    Attention,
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
    /// Interactive focus, scroll, loading and base comparison state for `OverlayMode::Changes`.
    pub changes: ChangesView,
    /// Local + configured private WireGuard machines for `OverlayMode::Machines` (`12`).
    pub machine_rows: Vec<MachineOverlayRow>,
    /// The other machines of the poimen network, shown under the WireGuard ones (`12`, #158).
    pub fleet: FleetView,
    /// Machines waiting to join this network, oldest first (`poimen mesh pending`).
    pub pending: Vec<poimen_protocol::PendingJoinInfo>,
    /// Full ID@CODE under review. A row number or a comparison code alone can be reused.
    pub pending_confirm: Option<String>,
    pub network: crate::network::View,
    /// Local plugins for `OverlayMode::Plugins`.
    pub plugins: crate::plugins::View,
    /// The terminal on another machine being shown, if any.
    pub remote: RemoteView,
    /// Built-in + custom multi-role Patterns for `OverlayMode::Patterns` (`11 §8`).
    pub pattern_rows: Vec<PatternSpec>,
    pub work: crate::work::Display,
    pub catalog_lines: Vec<String>,
    pub catalog_pending: Option<(Vec<String>, String)>,
    /// The focused pane's history view (`Ctrl-b /`, #461), while it is open.
    pub history: Option<HistoryView>,
    /// Active mouse-drag or keyboard visual copy selection on a terminal pane (#640).
    pub selection: Option<crate::selection::PaneSelection>,
    /// Unified Global Attention Inbox (`!`, `Ctrl-b !`, `:inbox`, #643).
    pub attention: crate::attention::AttentionInbox,
    /// Sidebar `02` presentation, grouping, filter, Settle, and Snooze state (#645).
    pub sidebar: SidebarState,
    /// Contract `05` Session Summary view (`Ctrl+I`, `Ctrl-b i`, `i`, `:summary`, #647).
    pub summary: crate::summary::SessionSummaryState,
}

/// Scrolled view of one pane's history, with the last search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryView {
    pub sid: SessionId,
    /// Lines up from the live screen; 0 is the live bottom.
    pub scroll: u32,
    pub history_lines: u32,
    /// The search being typed after `/`.
    pub query: Option<String>,
    pub pattern: String,
    /// Matches counted from the oldest retained line, so they survive new output.
    // ponytail: shifts by a few lines once the history is full and trims; recount on `n` if that matters.
    pub matches: Vec<u32>,
    pub current: Option<usize>,
}

impl HistoryView {
    pub fn new(sid: SessionId) -> Self {
        Self {
            sid,
            scroll: 0,
            history_lines: 0,
            query: None,
            pattern: String::new(),
            matches: Vec::new(),
            current: None,
        }
    }

    /// Scroll that puts the match at the top of the pane.
    pub fn scroll_to(&mut self, index: usize) {
        if let Some(&line) = self.matches.get(index) {
            self.current = Some(index);
            self.scroll = self.history_lines.saturating_sub(line);
        }
    }

    /// One-line summary for the footer.
    pub fn summary(&self) -> String {
        self.summary_with_selection(None)
    }

    /// One-line summary for the footer, including active visual copy-mode hints (#640).
    pub fn summary_with_selection(&self, mode: Option<crate::selection::SelectionMode>) -> String {
        let place = if self.scroll == 0 {
            "bottom".to_string()
        } else {
            format!("-{}/{}", self.scroll, self.history_lines)
        };
        let found = match (self.pattern.is_empty(), self.current) {
            (true, _) => String::new(),
            (false, Some(i)) => format!(" | /{} {}/{}", self.pattern, i + 1, self.matches.len()),
            (false, None) => format!(" | /{} no matches", self.pattern),
        };
        match mode {
            Some(crate::selection::SelectionMode::Char) => format!(
                " HIST VISUAL {place}{found} | h/j/k/l w/b 0/$ | V line | y copy | Esc clear"
            ),
            Some(crate::selection::SelectionMode::Line) => {
                format!(" HIST V-LINE {place}{found} | j/k lines | v char | y copy | Esc clear")
            }
            None => format!(
                " HIST {place}{found} | v/V select | PgUp/PgDn j/k g/G | / search n/N | Esc exit"
            ),
        }
    }
}

const HELP_ROWS: &[&str] = &[
    "  Palette    Ctrl+Shift+P (anywhere) | Ctrl+K / F1 in NAV | Prefix Space | :actions",
    "  Files      Ctrl+P reserved for Quick File Open (06.2 Files, Contract 10 §3.4)",
    "PTY Escape Hatch (10 §3.5) & Read-Only Lock (06.8/06.10):",
    "  Ctrl-b / or PgUp     Pane history: v/V visual copy (y yank), PgUp/PgDn j/k g/G, / search, Esc",
    "  Mouse drag (or Shift+drag)  Select text in PTY pane and copy to clipboard (OSC 52 + local)",
    "  Ctrl-b < > + - =     Narrower, wider, taller, shorter, equal panes (or drag a border)",
    "  Ctrl-\\               Exit PTY to NAV (keeps Esc & Ctrl-C for vim/k9s)",
    "  :send-sigquit        Send literal Ctrl-\\ (0x1c) to focused PTY",
    "  Ctrl-b l / Space a l Toggle Read-Only lock [RO] (:ro / :intervene)",
    "  Prefix Shift-T rename tab | Shift-X close tab | Shift-D close workspace",
    "  Del on workspace or tab: review close | y confirm | Enter or Esc cancel",
    "  :tab rename [name] | :ws rename [name] | :tab close | :ws close",
    "  Right-click a workspace or tab name to rename it",
    "NAV Modals & LazyVim <Space> Leader:",
    "  R Roles | S Skills | G Git Diff | T Tasks | M Hosts (WG) | P Patterns | ? Help",
    "  F2 / Space r r Rename selected item | Ctrl-u clear | Enter save | Esc cancel",
    "  Space r s/n/l  Roles | Space s n/a/l Skills | Space g d Diff | Space l Tasks",
    "  Space m / M    Hosts (:hosts) | N Network (:mesh) | Tab switch sections",
    "  :ssh [user@host:port]  SSH terminal | s on a peer for SSH over Poimen",
    "  Network        Enter choose | arrows move | Esc back | m toggle sidebar",
    "  In Hosts       a then y approve the first machine waiting to join | d deny it",
    "  In Hosts       m  show or hide other machines in the sidebar",
    "  :remote ID SESSION [write]   Terminal on another machine (ID: start of its id; Ctrl-\\ leaves)",
    "  :plugins       Local Lua plugins: e approve | r reload | d stop",
    "  Space p        Multi-Role Patterns (:patterns / :pattern run <name> [task])",
    "  :work [workspace] | :work submit FILE REV GOAL  Follow runs and answer",
    "  C / :chat      Thread | F1 actions | Tab Terminal/Chat | Ctrl-O files | ? help",
    "  Ctrl-I / Ctrl-b i / i / :summary  Session summary inspector (docked >= 140 cols, z zoom)",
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
            OverlayMode::Attention => self.attention.visible_items().len(),
            OverlayMode::Remote => 0,
            OverlayMode::Catalog => self.catalog_lines.len(),
            OverlayMode::Machines => crate::network::len(self),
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
            // Another machine's names, chat threads, or group headers are not renamed via topology rename.
            TreeRow::GroupHeader { .. }
            | TreeRow::Thread { .. }
            | TreeRow::Machine { .. }
            | TreeRow::RemotePane { .. } => None,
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
        if self.filter_input.is_empty() && self.sidebar.host_filter != HostFilter::Local {
            rows.extend(crate::remote_tree::rows(&self.remote_tree));
        }
        rows
    }

    fn local_tree_rows(&self) -> Vec<TreeRow> {
        workspace_tree_with_sidebar(
            &self.sessions,
            &self.sidebar.chat_threads,
            &self.directory,
            self.active_workspace,
            self.active_tab,
            self.panes.focused(),
            &self.collapsed_workspaces,
            &self.collapsed_tabs,
            &self.filter_input,
            &self.sidebar,
            std::time::Instant::now(),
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
    ToggleGroupHeader(usize),
    CycleSidebarPresentation,
    CycleSidebarGrouping,
    CycleSidebarHostFilter,
    ToggleHideSettled,
    ToggleHideSnoozed,
    SelectRailWorkspace(WorkspaceId),
    /// A row of the sidebar that belongs to another machine (by its position in the tree).
    ActivateTreeRow(usize),
    SelectTab(TabId),
    CloseTab(TabId),
    CloseWorkspace(WorkspaceId),
    RenameTab,
    RenameSelected,
    CloseSelected,
    SaveRename,
    ClearRename,
    CancelRename,
    ConfirmClose,
    CancelClose,
    FocusAgent(SessionId),
    FocusThread(poimen_protocol::v2::Uuid),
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
    OpenActions,
    ActionRow(usize),
    ClearActions,
    OpenCommandPalette,
    OpenRolesOverlay,
    OpenSkillsOverlay,
    OpenChangesOverlay,
    OpenTasksOverlay,
    OpenMachinesOverlay,
    OpenNetwork,
    OpenSsh,
    OpenPatternsOverlay,
    OpenHelpOverlay,
    ToggleSummary,
    CloseOverlay,
    SpawnRoleIndex(usize),
    ToggleSkillIndex(usize),
    SelectChangeIndex(usize),
    FocusChangesDiff,
    FocusTaskSession(SessionId),
    StopTaskSession(SessionId),
    SelectAttentionRow(usize),
    AttentionApprove,
    AttentionReply,
    AttentionSnooze,
    AttentionToggleSnoozed,
    AttachMachineIndex(usize),
    NetworkTab(crate::network::Tab),
    NetworkRow(usize),
    NetworkKey(crossterm::event::KeyCode),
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
    /// The area the pane splits share, for dragging separators.
    pub pane_area: Rect,
    pub sidebar_rect: Option<Rect>,
    pub agents_rect: Option<Rect>,
    pub diff_rect: Option<Rect>,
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

/// Render `05 Session Summary` as a standalone modal over full-screen `:chat` (`05 §2`).
pub(crate) fn render_summary_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    metrics: &mut LayoutMetrics,
) {
    let palette = resolve_palette(&state.theme);
    frame
        .buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
    metrics.regions.clear();
    metrics.sidebar_rect = None;
    metrics.agents_rect = None;
    metrics.diff_rect = None;
    crate::summary::render(
        frame,
        area,
        state,
        active_border_set(state),
        palette.accent_nav,
        false,
        &mut metrics.regions,
    );
}

/// Render the full workspace shell and return both inner pane rects and exact clickable hit regions.
pub fn render_with_layout(frame: &mut Frame<'_>, state: &ViewState) -> LayoutMetrics {
    render_within(frame, frame.area(), state, true)
}

pub(crate) fn render_within(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    shell_focused: bool,
) -> LayoutMetrics {
    let palette = resolve_palette(&state.theme);
    let mut metrics = LayoutMetrics::default();

    let top_h = if state.tui.show_top_bar { 1 } else { 0 };
    // Contract `14 §2`: tab bar is optional; responsive default keeps 80x24 at 2 rows of chrome.
    let show_tab_bar = state.tui.show_top_bar
        && state.has_topology()
        && state.tui.show_tab_bar.unwrap_or(area.width >= 120);
    let tab_h = if show_tab_bar { 1 } else { 0 };
    let foot_h = u16::from(
        state.tui.show_footer
            || state.status_message.is_some()
            || matches!(state.focus, FocusMode::Command | FocusMode::Filter),
    );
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

    let main_area = if state.sidebar_open && vertical[2].width >= 48 {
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

    // Contract `14 §6` & `05`: dock Session Summary on the right when >= 140 cols & single pane.
    let summary_docked = state.overlay == OverlayMode::None
        && state.summary.is_docked(area, state.panes.pane_count())
        && main_area.width >= crate::summary::DOCK_WIDTH + 30;
    let (pane_area, summary_dock_area) = if summary_docked {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(30),
                Constraint::Length(crate::summary::DOCK_WIDTH),
            ])
            .split(main_area);
        (split[0], Some(split[1]))
    } else {
        (main_area, None)
    };

    metrics.pane_area = pane_area;
    metrics.panes = render_panes(
        frame,
        pane_area,
        state,
        &palette,
        &mut metrics.regions,
        shell_focused,
    );
    if let Some(dock_rect) = summary_dock_area {
        crate::summary::render(
            frame,
            dock_rect,
            state,
            active_border_set(state),
            palette.accent_nav,
            true,
            &mut metrics.regions,
        );
    }
    if foot_h > 0 {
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
        metrics.diff_rect = None;
        render_modal_overlay(frame, area, state, &palette, &mut metrics);
    } else if state.summary.open && !summary_docked {
        frame
            .buffer_mut()
            .set_style(area, Style::default().add_modifier(Modifier::DIM));
        metrics.regions.clear();
        metrics.sidebar_rect = None;
        metrics.agents_rect = None;
        metrics.diff_rect = None;
        crate::summary::render(
            frame,
            area,
            state,
            active_border_set(state),
            palette.accent_nav,
            false,
            &mut metrics.regions,
        );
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
        Some(s) => match (s.tab, s.child_pid) {
            (Some(tab), _) => {
                // Human-first top chrome (`14 §2`, `#647`): prefer human names over `w1:t1 s1`.
                let ws_name = s.names.workspace.as_deref().map(|n| fit_label(n, 12));
                let leaf = s
                    .agent_name
                    .as_deref()
                    .or(s.names.pane.as_deref())
                    .or(s.names.tab.as_deref())
                    .map(|n| fit_label(n, 14));
                match (ws_name, leaf) {
                    (Some(w), Some(l)) => format!("{w} / {l}"),
                    (Some(w), None) => w,
                    (None, Some(l)) => l,
                    (None, None) => format!("{tab} {}", s.id),
                }
            }
            (None, Some(pid)) => format!("{} (pid {pid}) [{}]", s.id, short_state(&s.state)),
            (None, None) => format!("{} [{}]", s.id, short_state(&s.state)),
        },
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
        (FocusMode::History, _) => "HIST".to_string(),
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
        || matches!(
            state.focus,
            FocusMode::Command | FocusMode::Filter | FocusMode::History
        )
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
    let info = if state.has_topology() {
        format!("{} / {} ", fit_label(&state.host_label, 12), active_label)
    } else {
        format!("| {} | {} | ", state.host_label, active_label)
    };
    let mode_pill = format!(" {mode_label} ");

    let mut cursor_x = area.x;
    let brand_w = brand.chars().count() as u16;
    let info_w = Span::raw(&info).width() as u16;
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

    let waiting_threads = state
        .sidebar
        .chat_threads
        .iter()
        .filter(|t| t.activity.needs_attention())
        .count();
    let attention_count = state
        .attention
        .active_count()
        .max(state.unseen_attention.len() + waiting_threads);
    if attention_count > 0 {
        let badge = format!(" !{attention_count}");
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
        spans.push(Span::styled(badge, attn_style));
    }

    let mut line = Line::from(spans);
    if !state.has_topology()
        && let Some(bytes) = state.active_session().and_then(|s| s.memory_bytes)
    {
        let size = format_bytes_human(bytes);
        line.push_span(format!(" | mem: {size}"));
    }
    let used = line.width() as u16;
    frame.render_widget(Paragraph::new(line).style(bar_style), area);
    if state.has_topology() {
        let actions = [
            ("[?]", HitAction::OpenHelpOverlay),
            ("[i]", HitAction::ToggleSummary),
            ("[Network]", HitAction::OpenNetwork),
            ("[Hosts]", HitAction::OpenMachinesOverlay),
            ("[SSH]", HitAction::OpenSsh),
            ("[Skills]", HitAction::OpenSkillsOverlay),
            ("[Roles]", HitAction::OpenRolesOverlay),
            ("[Tasks]", HitAction::OpenTasksOverlay),
            ("[Diff]", HitAction::OpenChangesOverlay),
            ("[Patterns]", HitAction::OpenPatternsOverlay),
        ];
        let actions = if area.width < 100 {
            &actions[..5]
        } else {
            &actions[..]
        };
        right_actions(frame, area, used, bar_style, actions, regions);
    }
}

// Reserve space from the right, highest-priority actions first. Never expose a partial button.
fn right_actions(
    frame: &mut Frame<'_>,
    area: Rect,
    reserved: u16,
    style: Style,
    actions: &[(&str, HitAction)],
    regions: &mut Vec<HitRegion>,
) -> u16 {
    let mut end = area.right();
    if area.height == 0 {
        return end;
    }
    for &(label, action) in actions {
        let width = label.len() as u16;
        if end.saturating_sub(area.x) < reserved.saturating_add(width + 1) {
            break;
        }
        let rect = Rect::new(end - width, area.y, width, 1);
        frame.render_widget(Paragraph::new(label).style(style), rect);
        regions.push(HitRegion { rect, action });
        end -= width + 1;
    }
    end
}

fn fit_label(text: &str, width: u16) -> String {
    let span = Span::raw(text);
    if span.width() <= usize::from(width) {
        return text.to_owned();
    }
    let mut result = String::new();
    let mut left = usize::from(width.saturating_sub(1));
    for g in span.styled_graphemes(Style::default()) {
        let w = Span::raw(g.symbol).width();
        if w > left {
            break;
        }
        result.push_str(g.symbol);
        left -= w;
    }
    if width > 0 {
        result.push('~');
    }
    result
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
    frame.render_widget(Paragraph::new("").style(bar_style), area);
    let actions = [
        ("[+WS]", HitAction::NewWorkspace),
        ("[+Tab]", HitAction::NewTab),
        ("[Rename tab]", HitAction::RenameTab),
    ];
    let buttons = if state.active_tab.is_some() {
        &actions[..]
    } else {
        &actions[..2]
    };
    let button_style = if ascii {
        bar_style
    } else {
        bar_style.fg(palette.accent_pty)
    };
    let end = right_actions(
        frame,
        area,
        16,
        button_style.add_modifier(Modifier::BOLD),
        buttons,
        regions,
    );
    let mut cursor_x = area.x + ws_tag.len() as u16;
    let available = end.saturating_sub(cursor_x);
    let mut spans = vec![Span::styled(
        ws_tag,
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let close_glyph = if ascii { "x" } else { "×" };

    // Keep absolute tab numbers and scroll the visible range to follow the active tab.
    let labels: Vec<_> = tabs
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let attn = if item.has_attention { "!" } else { "" };
            let star = if item.is_active { "*" } else { "" };
            let count = if item.pane_count > 1 {
                format!("({})", item.pane_count)
            } else {
                String::new()
            };
            let prefix = format!(" {}:", idx + 1);
            let suffix = format!("{count}{attn}{star} ");
            let room = available
                .saturating_sub((prefix.len() + suffix.len() + 2) as u16)
                .min(20);
            let label = format!("{prefix}{}{suffix}", fit_label(&item.label, room));
            let width = Span::raw(&label).width() as u16;
            (label, width)
        })
        .collect();
    let mut first = tabs
        .iter()
        .position(|tab| tab.is_active)
        .unwrap_or_default();
    let mut used = labels.get(first).map_or(0, |(_, w)| w + 2);
    while first > 0 && used + labels[first - 1].1 + 2 <= available {
        first -= 1;
        used += labels[first].1 + 2;
    }
    for (item, (label, w)) in tabs.iter().zip(labels).skip(first) {
        if cursor_x.saturating_add(w + 2) > end || area.height == 0 {
            break;
        }
        regions.push(HitRegion {
            rect: Rect::new(cursor_x, area.y, w, 1),
            action: HitAction::SelectTab(item.id),
        });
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

        regions.push(HitRegion {
            rect: Rect::new(cursor_x, area.y, 2, 1),
            action: HitAction::CloseTab(item.id),
        });
        spans.push(Span::styled(close_glyph, close_style));
        spans.push(Span::raw(" "));
        cursor_x += 2;
    }
    let strip = Rect::new(area.x, area.y, end.saturating_sub(area.x), area.height);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar_style), strip);
}

fn render_workspace_and_agents_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    metrics: &mut LayoutMetrics,
) {
    let body_area =
        if state.sidebar.presentation == SidebarPresentation::ProjectRail && area.width >= 18 {
            let horiz = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(5), Constraint::Min(13)])
                .split(area);
            render_project_rail(frame, horiz[0], state, palette, &mut metrics.regions);
            horiz[1]
        } else {
            area
        };

    let total_agents = state.sessions.len() + state.sidebar.chat_threads.len();
    let agents = (total_agents.min(u16::MAX as usize) as u16)
        .saturating_add(2)
        .max(3)
        .min(body_area.height.saturating_mul(2) / 5);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(agents)])
        .split(body_area);

    render_workspace_tree_panel(frame, chunks[0], state, palette, &mut metrics.regions);
    metrics.agents_rect = Some(chunks[1]);
    metrics.agent_start =
        render_agents_panel(frame, chunks[1], state, palette, &mut metrics.regions);
}

fn render_project_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    regions: &mut Vec<HitRegion>,
) {
    let ascii = state.effective_ascii();
    let border_set = active_border_set(state);
    let border_style = if ascii {
        Style::default()
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style);
    let inner = block.inner(area);
    let active_ws = state
        .active_workspace
        .or_else(|| state.active_session().and_then(|s| s.workspace));
    let projects = build_rail_projects(&state.sessions, &state.directory, active_ws);
    let mut lines = Vec::new();
    for (idx, proj) in projects.iter().take(inner.height as usize).enumerate() {
        let dot = if proj.has_attention { "!" } else { " " };
        let label = format!("{:<2}{dot}", proj.initials);
        let style = if proj.is_selected {
            if ascii {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
                    .bg(palette.selection_bg)
                    .fg(palette.selection_fg)
                    .add_modifier(Modifier::BOLD)
            }
        } else if proj.has_attention && !ascii {
            Style::default()
                .fg(palette.accent_prefix)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        if inner.width > 0 {
            regions.push(HitRegion {
                rect: Rect::new(inner.x, inner.y.saturating_add(idx as u16), inner.width, 1),
                action: HitAction::SelectRailWorkspace(proj.id),
            });
        }
        lines.push(Line::from(Span::styled(
            fit_label(&label, inner.width),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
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

    let mut title_tags = Vec::new();
    if state.sidebar.presentation != SidebarPresentation::AllProjects {
        title_tags.push(state.sidebar.presentation.short_label().to_string());
    }
    if state.sidebar.grouping != SidebarGrouping::default_for(state.sidebar.presentation) {
        title_tags.push(state.sidebar.grouping.short_label().to_string());
    }
    if state.sidebar.host_filter != HostFilter::All {
        title_tags.push(state.sidebar.host_filter.label().to_string());
    }
    if state.sidebar.hide_settled {
        title_tags.push("-set".to_string());
    }
    if state.sidebar.hide_snoozed {
        title_tags.push("-snz".to_string());
    }
    let title = if !state.filter_input.is_empty() {
        format!(" Workspaces [/{}] ", state.filter_input)
    } else if title_tags.is_empty() {
        " Workspaces ".to_string()
    } else {
        format!(" Workspaces [{}] ", title_tags.join("·"))
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);

    // Compact clickable presentation/grouping/filter triggers on the top border (`02 §3.1`).
    let ctrl_style = if ascii {
        Style::default()
    } else {
        Style::default().fg(palette.accent_pty)
    };
    let show_controls = area.width >= 20 && state.filter_input.is_empty() && title_tags.is_empty();
    if show_controls {
        let mut ctrl_spans = Vec::new();
        let mut buttons: Vec<(&str, HitAction)> = vec![
            ("[v]", HitAction::CycleSidebarPresentation),
            ("[g]", HitAction::CycleSidebarGrouping),
        ];
        if area.width >= 26 {
            buttons.push(("[f]", HitAction::ToggleHideSettled));
        }
        let total_w: u16 = buttons.iter().map(|(l, _)| l.len() as u16).sum();
        let mut bx = area.right().saturating_sub(1 + total_w);
        for (lbl, act) in buttons {
            let w = lbl.len() as u16;
            regions.push(HitRegion {
                rect: Rect::new(bx, area.y, w, 1),
                action: act,
            });
            ctrl_spans.push(Span::styled(lbl, ctrl_style));
            bx = bx.saturating_add(w);
        }
        block = block.title_top(Line::from(ctrl_spans).right_aligned());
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
    let flat_or_grouped = !(state.sidebar.presentation == SidebarPresentation::AllProjects
        && state.sidebar.grouping == SidebarGrouping::Project);

    if rows.is_empty() {
        lines.push(Line::from(" (no matches)"));
    } else {
        for (idx, y, row) in visible_rows(&rows, selected_idx, inner.height) {
            let is_sel = focused && idx == selected_idx;
            let mut trailing_status: Option<(String, Style)> = None;
            let (text, action, base_style) = match row {
                TreeRow::GroupHeader {
                    label,
                    count,
                    collapsed,
                    has_attention,
                    ..
                } => {
                    let arrow = if *collapsed {
                        if ascii { ">" } else { "▸" }
                    } else if ascii {
                        "v"
                    } else {
                        "▾"
                    };
                    let attn = if *has_attention { " !" } else { "" };
                    let text = format!("{arrow} {label} ({count}){attn}");
                    let style = if *has_attention && !ascii {
                        Style::default()
                            .fg(palette.accent_prefix)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().add_modifier(Modifier::BOLD)
                    };
                    (text, HitAction::ToggleGroupHeader(idx), style)
                }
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
                    let counts = format!(" ({tab_count}t/{pane_count}p)");
                    let title =
                        fit_label(&title, inner.width.saturating_sub(5 + attn.len() as u16));
                    let counts = if Span::raw(&title).width() + counts.len() + 5 + attn.len()
                        <= usize::from(inner.width)
                    {
                        &counts
                    } else {
                        ""
                    };
                    let text = format!("{arrow} {title}{attn}{counts}");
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
                    project_context,
                    snoozed,
                    ..
                } => {
                    // Contract `00` Rule 9: identity on the left, status icon trailing on the right.
                    let icon = activity.icon(ascii);
                    let marker = if *is_focused { ">" } else { " " };
                    let indent = if flat_or_grouped { " " } else { "   " };
                    let mark = mark.map(|m| format!("[{m}] ")).unwrap_or_default();
                    let proj = project_context
                        .as_deref()
                        .map(|p| format!(" · {p}"))
                        .unwrap_or_default();
                    let label = format!("{indent}{marker}{mark}{pane_label}{proj} ({session})");
                    let snooze_tag = if *snoozed { "z" } else { "" };
                    let status_text = format!("{snooze_tag}{icon}");
                    let style = if *is_focused {
                        if ascii {
                            Style::default().add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                                .fg(palette.accent_pty)
                                .add_modifier(Modifier::BOLD)
                        }
                    } else if *snoozed && !ascii {
                        Style::default().fg(palette.border_inactive)
                    } else {
                        Style::default()
                    };
                    trailing_status =
                        Some((status_text, activity_style(*activity, ascii, palette)));
                    (label, HitAction::FocusPane(*session), style)
                }
                TreeRow::Thread {
                    thread,
                    title,
                    provider,
                    activity,
                    pending_requests,
                    is_focused,
                    project_context,
                    ..
                } => {
                    // Contract `00` Rules 9 & 10: identity + product name on the left, status trailing on the right.
                    let icon = activity.icon(ascii);
                    let marker = if *is_focused { ">" } else { " " };
                    let indent = if flat_or_grouped { " " } else { "  " };
                    let prov = provider
                        .as_deref()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    let proj = project_context
                        .as_deref()
                        .map(|p| format!(" · {p}"))
                        .unwrap_or_default();
                    let label = format!("{indent}{marker}[Ch] {title}{prov}{proj}");
                    let status_text = if *pending_requests > 1 {
                        format!("{pending_requests}{icon}")
                    } else {
                        icon.to_string()
                    };
                    let style = if *is_focused {
                        if ascii {
                            Style::default().add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                                .fg(palette.accent_pty)
                                .add_modifier(Modifier::BOLD)
                        }
                    } else {
                        Style::default()
                    };
                    trailing_status =
                        Some((status_text, activity_style(*activity, ascii, palette)));
                    (label, HitAction::FocusThread(*thread), style)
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
            let close = match row {
                TreeRow::Workspace { id, .. } => Some(HitAction::CloseWorkspace(*id)),
                TreeRow::Tab { id, .. } => Some(HitAction::CloseTab(*id)),
                _ => None,
            }
            .filter(|_| inner.width >= 10);
            let width = inner
                .width
                .saturating_sub(if close.is_some() { 3 } else { 0 });
            if width > 0 {
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y + y, width, 1),
                    action,
                });
            }
            let mut line = if let Some((trailing, st_style)) = trailing_status {
                let trailing_w = Span::raw(&trailing).width() as u16;
                let left_room = width.saturating_sub(trailing_w.saturating_add(1));
                let left_fit = fit_label(&text, left_room);
                let pad = usize::from(width)
                    .saturating_sub(Span::raw(&left_fit).width() + usize::from(trailing_w));
                let end_style = if is_sel { row_style } else { st_style };
                Line::from(vec![
                    Span::styled(left_fit, row_style),
                    Span::styled(" ".repeat(pad), row_style),
                    Span::styled(trailing, end_style),
                ])
            } else {
                let mut l = Line::styled(fit_label(&text, width), row_style);
                if is_sel || close.is_some() {
                    l.push_span(Span::styled(
                        " ".repeat(usize::from(width).saturating_sub(l.width())),
                        row_style,
                    ));
                }
                l
            };
            if let Some(action) = close {
                let glyph = if ascii { "[x]" } else { "[×]" };
                let style = if ascii || is_sel {
                    row_style
                } else {
                    Style::default().fg(palette.border_inactive)
                };
                line.push_span(Span::styled(glyph, style));
                regions.push(HitRegion {
                    rect: Rect::new(inner.x + width, inner.y + y, 3, 1),
                    action,
                });
            }
            lines.push(line);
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
    let entries = build_agents_panel_with_sidebar(
        &state.sessions,
        &state.sidebar.chat_threads,
        state.panes.focused(),
        &state.unseen_attention,
        &state.sidebar,
        std::time::Instant::now(),
    );
    let active_count = entries
        .iter()
        .filter(|e| {
            matches!(
                e.activity,
                AgentActivity::Working | AgentActivity::Queued | AgentActivity::Waiting
            )
        })
        .count();
    let title = format!(" Agents ({active_count}/{}) ", entries.len());
    let border_style = if ascii {
        Style::default()
    } else if !state.unseen_attention.is_empty() {
        Style::default().fg(palette.accent_prefix)
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border_set)
        .border_style(border_style)
        .title(title);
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
            // Contract `00` Rules 9 & 10: identity (with product name only) on the left,
            // canonical status label + icon trailing on the right.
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
            let unseen_tag = if entry.unseen { "*" } else { "" };
            let snooze_tag = if entry.snoozed { "z " } else { "" };
            let mark = entry.mark.map(|m| format!("[{m}] ")).unwrap_or_default();
            let activity = entry.activity.label();
            let full_trailing = format!("{snooze_tag}{activity}{unseen_tag} {icon}");
            let compact_trailing = format!("{snooze_tag}{unseen_tag}{icon}");
            let full_w = Span::raw(&full_trailing).width();
            let compact_w = Span::raw(&compact_trailing).width();
            let base_left = format!("{mark}{}", entry.display_name);
            let with_id = format!("{base_left}{identity_tag}");

            // Prefer full `[role·provider]` identity on wide sidebars (`>= 26`), falling back to
            // a compact trailing icon when the full status word would crowd out identity.
            let (mut left, trailing) = if inner.width >= 26
                && !identity_tag.is_empty()
                && Span::raw(&with_id).width() + 1 + full_w <= usize::from(inner.width)
            {
                (with_id, full_trailing)
            } else if inner.width >= 26
                && !identity_tag.is_empty()
                && Span::raw(&with_id).width() + 1 + compact_w <= usize::from(inner.width)
            {
                (with_id, compact_trailing)
            } else {
                (base_left, full_trailing)
            };
            let trailing_w = Span::raw(&trailing).width();
            let room = usize::from(inner.width).saturating_sub(trailing_w + 1);
            if inner.width >= 26
                && !loc.is_empty()
                && Span::raw(&left).width() + Span::raw(&loc).width() <= room
            {
                left.push_str(&loc);
            }
            let left_fit = fit_label(&left, room as u16);
            let pad =
                usize::from(inner.width).saturating_sub(Span::raw(&left_fit).width() + trailing_w);

            let row_style = if entry.is_focused {
                if ascii {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(palette.selection_bg)
                        .fg(palette.selection_fg)
                        .add_modifier(Modifier::BOLD)
                }
            } else if entry.snoozed && !ascii {
                Style::default().fg(palette.border_inactive)
            } else {
                Style::default()
            };
            let status_style = if entry.is_focused {
                row_style
            } else {
                activity_style(entry.activity, ascii, palette)
            };
            if inner.width > 0 {
                let action = match entry.thread {
                    Some(tid) => HitAction::FocusThread(tid),
                    None => HitAction::FocusAgent(entry.session),
                };
                regions.push(HitRegion {
                    rect: Rect::new(inner.x, inner.y.saturating_add(y as u16), inner.width, 1),
                    action,
                });
            }
            lines.push(Line::from(vec![
                Span::styled(left_fit, row_style),
                Span::styled(" ".repeat(pad), row_style),
                Span::styled(trailing, status_style),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
    start
}

fn activity_style(activity: AgentActivity, ascii: bool, palette: &Palette) -> Style {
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
            .fg(palette.accent_prefix)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Error => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        AgentActivity::Working => Style::default()
            .fg(palette.accent_pty)
            .add_modifier(Modifier::BOLD),
        AgentActivity::Queued => Style::default().fg(palette.accent_pty),
        AgentActivity::Done => Style::default().fg(palette.accent_nav),
        AgentActivity::Ongoing | AgentActivity::Settled | AgentActivity::UnknownStale => {
            Style::default().fg(palette.border_inactive)
        }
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
    shell_focused: bool,
) -> Vec<(SessionId, Rect)> {
    let visible = state.panes.visible_rects(area);
    if visible.is_empty() {
        let border_set = active_border_set(state);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(border_set)
            .title(" Terminal ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height >= 3 && inner.width >= 17 {
            let y = inner.y + inner.height / 2;
            let label = "[+ New workspace]";
            let rect = Rect::new(
                inner.x + (inner.width - label.len() as u16) / 2,
                y,
                label.len() as u16,
                1,
            );
            frame.render_widget(
                Paragraph::new("No running sessions").centered(),
                Rect::new(inner.x, y - 1, inner.width, 1),
            );
            frame.render_widget(
                Paragraph::new(label).style(Style::default().add_modifier(Modifier::REVERSED)),
                rect,
            );
            regions.push(HitRegion {
                rect,
                action: HitAction::NewWorkspace,
            });
        }
        return Vec::new();
    }

    let focused_id = state.panes.focused();
    let mut inner_rects = Vec::with_capacity(visible.len());
    for (sid, rect) in visible {
        let is_focused = shell_focused && focused_id == Some(sid);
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
    let focused = is_focused_pane && matches!(state.focus, FocusMode::Pty | FocusMode::History);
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
            // Human-first terminal header (`#647`): move technical IDs & PID to `05 Session Summary`.
            let sep = if ascii { " - " } else { " · " };
            let mark_part = s.mark.map(|m| format!("[{m}] ")).unwrap_or_default();
            let human_name = match (s.agent_name.as_deref(), s.names.pane.as_deref()) {
                (Some(a), Some(p)) if a != p => Some(format!("@{a}{sep}{p}")),
                (Some(a), _) => Some(format!("@{a}")),
                (None, Some(p)) => Some(p.to_string()),
                (None, None) => s.names.tab.clone(),
            };
            match human_name {
                Some(name) => {
                    let prov = s
                        .agent_provider
                        .as_deref()
                        .map(|p| {
                            format!("{sep}{}", crate::workspace_tree::canonical_provider_name(p))
                        })
                        .unwrap_or_default();
                    format!(" {mark_part}{name}{prov}{ro_tag}{zoom_tag} ")
                }
                None => {
                    let fallback = s
                        .pane_id
                        .as_deref()
                        .map(str::to_owned)
                        .unwrap_or_else(|| s.id.to_string());
                    format!(" {mark_part}{fallback}{ro_tag}{zoom_tag} ")
                }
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
        let active_sel = state.selection.as_ref().filter(|s| s.session == session_id);
        let visual_cursor = if focused && state.focus == FocusMode::History {
            active_sel.map(|s| s.cursor)
        } else {
            None
        };
        let selection_style = if ascii {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
                .bg(palette.selection_bg)
                .fg(palette.selection_fg)
        };
        let mut lines = Vec::with_capacity(inner.height as usize);
        for (row_idx, row) in snap.lines.iter().take(inner.height as usize).enumerate() {
            if active_sel.is_some() || visual_cursor.is_some() {
                let spans = crate::selection::styled_row_spans(
                    row,
                    row_idx,
                    active_sel,
                    visual_cursor,
                    |r| {
                        if ascii {
                            ascii_style(r.flags)
                        } else {
                            vt_style(r.fg, r.bg, r.flags)
                        }
                    },
                    selection_style,
                );
                lines.push(Line::from(spans));
            } else if row.runs.is_empty() {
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

        if focused
            && visual_cursor.is_none()
            && snap.cursor_visible
            && inner.width > 0
            && inner.height > 0
        {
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

fn summary_height(area: Rect, state: &ViewState) -> u16 {
    u16::from(state.tui.show_footer && area.height >= 20 && area.width >= 40)
}

/// Full-screen tools have their own shortcut row. Keep the same session
/// summary outside their content, without changing the underlying PTY size.
pub(crate) fn tool_area(frame: &mut Frame<'_>, state: &ViewState, active_thread: bool) -> Rect {
    tool_area_within(frame, frame.area(), state, active_thread)
}

pub(crate) fn tool_area_within(
    frame: &mut Frame<'_>,
    mut area: Rect,
    state: &ViewState,
    active_thread: bool,
) -> Rect {
    if summary_height(area, state) > 0 {
        area.height -= 1;
        render_summary(
            frame,
            Rect::new(area.x, area.bottom(), area.width, 1),
            state,
            active_thread,
        );
    }
    area
}

fn telemetry_counts(state: &ViewState) -> (usize, String, String) {
    // The daemon supplies one row per live terminal session, independent of
    // the selected workspace, panes and the presentation of a conversation.
    let mut sessions = BTreeSet::new();
    let mut pids = BTreeSet::new();
    let mut missing_pid = false;
    let mut memory = 0u64;
    let mut reported = 0;
    for session in &state.sessions {
        if !matches!(
            session.state,
            StateInfo::Starting | StateInfo::Running | StateInfo::Stopping
        ) || !sessions.insert(session.id)
        {
            continue;
        }
        match session.child_pid.filter(|pid| *pid != 0) {
            Some(pid) => {
                pids.insert(pid);
            }
            None => missing_pid = true,
        }
        if let Some(bytes) = session.memory_bytes {
            memory = memory.saturating_add(bytes);
            reported += 1;
        }
    }
    let count = sessions.len();
    let processes = match (pids.len(), missing_pid) {
        (0, true) => "?".into(),
        (n, true) => format!("{n}+?"),
        (n, false) => n.to_string(),
    };
    let ram = match reported {
        0 => "?".into(),
        n if n < count => format!("{} + ?", format_bytes_human(memory)),
        _ => format_bytes_human(memory),
    };
    (count, processes, ram)
}

fn footer_telemetry(
    state: &ViewState,
    active_thread: bool,
    max_width: u16,
    allow_wide: bool,
) -> Option<String> {
    let (count, processes, ram) = telemetry_counts(state);
    let threads = state
        .sidebar
        .chat_threads
        .len()
        .max(usize::from(active_thread));
    let wide = if threads > 0 {
        format!("Threads {threads} | PTY {count} | PID {processes} | RAM {ram}")
    } else {
        format!("Sessions {count} | PIDs {processes} | RAM {ram}")
    };
    if allow_wide && wide.len() <= usize::from(max_width) {
        return Some(wide);
    }
    let compact = if threads > 0 {
        format!("{threads}t PTY {count} | PID {processes} | RAM {ram}")
    } else {
        format!("PTY {count} | PID {processes} | RAM {ram}")
    };
    (compact.len() <= usize::from(max_width)).then_some(compact)
}

fn render_summary(frame: &mut Frame<'_>, area: Rect, state: &ViewState, active_thread: bool) {
    let (count, processes, ram) = telemetry_counts(state);
    let text = if active_thread && area.width >= 64 {
        format!(" Open thread 1 | PTY sessions {count} | PIDs {processes} | RAM {ram}")
    } else if area.width >= 64 {
        format!(" All PTYs | Sessions {count} | PIDs {processes} | RAM {ram}")
    } else if active_thread {
        format!(" 1 thread PTY {count} PID {processes} RAM {ram}")
    } else {
        format!(" PTY {count} | PID {processes} | RAM {ram}")
    };
    frame.render_widget(
        Paragraph::new(text).style(Style::default().add_modifier(Modifier::BOLD)),
        area,
    );
}

fn draw_footer_telemetry(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    style: Style,
    regions: &mut Vec<HitRegion>,
) {
    if area.height == 0 || text.is_empty() {
        return;
    }
    let w = (text.len() as u16).min(area.width);
    let rect = Rect::new(area.right().saturating_sub(w), area.y, w, 1);
    frame.render_widget(
        Paragraph::new(text).style(style.add_modifier(Modifier::BOLD)),
        rect,
    );
    regions.push(HitRegion {
        rect,
        action: HitAction::ToggleSummary,
    });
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
        let base = format!(" :{}", state.command_input);
        let base_w = Span::raw(&base).width() as u16;
        let telem = if state.tui.show_footer && area.width >= 40 {
            let budget = area.width.saturating_sub(base_w.saturating_add(2));
            footer_telemetry(state, false, budget, area.width >= 76)
        } else {
            None
        };
        let left_w = area
            .width
            .saturating_sub(telem.as_ref().map_or(0, |t| t.len() as u16 + 2));
        let hint = if state.command_input.starts_with("rename ") {
            "Enter save | Ctrl-u clear | Esc cancel"
        } else {
            "actions | summary | ws new | tab rename | help"
        };
        let prompt = if usize::from(left_w) > usize::from(base_w) + 6 {
            fit_label(&format!("{base}  {hint}"), left_w)
        } else {
            fit_label(&base, left_w)
        };
        frame.render_widget(Paragraph::new(prompt).style(style), area);
        if let Some(telem) = telem {
            draw_footer_telemetry(frame, area, &telem, style, regions);
        }
        if area.width > 2 && area.height > 0 {
            let cx = area
                .x
                .saturating_add(2 + Span::raw(&state.command_input).width() as u16)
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

    if state.focus == FocusMode::History
        && let Some(view) = &state.history
    {
        if let Some(query) = &view.query {
            let prompt = format!(" /{query}  (Enter search | Esc cancel; capitals match case)");
            frame.render_widget(Paragraph::new(prompt).style(style), area);
            if area.width > 2 && area.height > 0 {
                let cx = area
                    .x
                    .saturating_add(2 + Span::raw(query.as_str()).width() as u16)
                    .min(area.x.saturating_add(area.width.saturating_sub(1)));
                frame.set_cursor_position(Position::new(cx, area.y));
            }
        } else {
            let sel_mode = state
                .selection
                .as_ref()
                .filter(|s| s.session == view.sid)
                .map(|s| s.mode);
            let text = state
                .status_message
                .clone()
                .unwrap_or_else(|| view.summary_with_selection(sel_mode));
            frame.render_widget(Paragraph::new(text).style(style), area);
        }
        return;
    }

    if !state.leader_seq.is_empty() {
        let hint = match state.leader_seq.as_str() {
            " " => " <Space>: e explorer | i summary | w window/ws | t tab | a agent | c config",
            " r" => " <Space>r: r rename | l roles | n new-role | s spawn",
            " w" => " <Space>w: v/s split | w pane | z zoom | n new-ws | x close-ws | q stop",
            " t" => " <Space>t: n new | r rename | x close | l next | h prev",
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
        if state.has_topology() {
            right_actions(
                frame,
                area,
                (Span::raw(msg).width().min(usize::from(area.width)) as u16).saturating_add(1),
                style.add_modifier(Modifier::BOLD),
                &[
                    ("[Actions]", HitAction::OpenActions),
                    ("[Dismiss]", HitAction::DismissStatus),
                ],
                regions,
            );
        }
        return;
    }

    let km = &state.keymap;
    let pfx = fmt_prefix(&km.prefix);
    let lead = if state.focus == FocusMode::Nav && !state.prefix_armed {
        " NAV: ".to_string()
    } else {
        format!(" {pfx}: ")
    };

    let modern = state.has_topology() || state.sessions.is_empty();
    let nav = state.focus == FocusMode::Nav && !state.prefix_armed;
    let mut buttons: Vec<(String, HitAction)> = Vec::new();
    if modern {
        let shortcut = if nav { "F1" } else { "Space" };
        buttons.push((format!("[{shortcut} Actions]"), HitAction::OpenActions));
    }
    if state.prefix_armed
        && let Some(tab) = state.active_tab
    {
        buttons.extend([
            ("[T Rename]".into(), HitAction::RenameTab),
            ("[X Close tab]".into(), HitAction::CloseTab(tab)),
            (
                "[D Close workspace]".into(),
                HitAction::CloseWorkspace(tab.workspace()),
            ),
            (format!("[{} Detach]", km.detach), HitAction::QuitDetach),
        ]);
    } else if modern && nav {
        buttons.extend([
            ("[: Cmd]".into(), HitAction::OpenCommandPalette),
            (format!("[{} Detach]", km.detach), HitAction::QuitDetach),
            ("[i Info]".into(), HitAction::ToggleSummary),
        ]);
        if state.sidebar_open {
            let rows = state.tree_rows();
            let row = rows.get(state.tree_selected);
            if matches!(
                row,
                Some(TreeRow::Workspace { .. } | TreeRow::Tab { .. } | TreeRow::Pane { .. })
            ) {
                buttons.push(("[F2 Rename]".into(), HitAction::RenameSelected));
            }
            if matches!(row, Some(TreeRow::Workspace { .. } | TreeRow::Tab { .. })) {
                buttons.push(("[Del Close]".into(), HitAction::CloseSelected));
            }
        }
        buttons.extend([
            ("[? Help]".into(), HitAction::OpenHelpOverlay),
            (
                format!("[{} Side]", km.toggle_sidebar),
                HitAction::ToggleSidebar,
            ),
        ]);
    } else if modern {
        buttons.extend([
            (
                format!("[{} Nav]", km.focus_nav),
                HitAction::ToggleFocusMode,
            ),
            (format!("[{} detach]", km.detach), HitAction::QuitDetach),
            ("[i info]".into(), HitAction::ToggleSummary),
            (format!("[{} new]", km.new_session), HitAction::NewSession),
            (
                format!("[{} | split]", km.split_vertical),
                HitAction::SplitVertical,
            ),
            (
                format!("[{} - split]", km.split_horizontal),
                HitAction::SplitHorizontal,
            ),
            (format!("[{} pane]", km.next_pane), HitAction::NextPane),
            (format!("[{} zoom]", km.zoom_pane), HitAction::ToggleZoom),
            (
                format!("[{} side]", km.toggle_sidebar),
                HitAction::ToggleSidebar,
            ),
            ("[: cmd]".into(), HitAction::OpenCommandPalette),
            ("[? help]".into(), HitAction::OpenHelpOverlay),
        ]);
    } else {
        let wide = area.width >= 125;
        let (vertical, horizontal) = if wide {
            (" vsplit", " hsplit")
        } else {
            ("|", "-")
        };
        buttons.extend([
            (format!("[{} new]", km.new_session), HitAction::NewSession),
            (
                format!("[{}{vertical}]", km.split_vertical),
                HitAction::SplitVertical,
            ),
            (
                format!("[{}{horizontal}]", km.split_horizontal),
                HitAction::SplitHorizontal,
            ),
            (format!("[{} detach]", km.detach), HitAction::QuitDetach),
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
        ]);
    }

    // Reserve space for right-aligned global telemetry (Contract `08 §1.1 & §3`) while
    // guaranteeing primary buttons up through Detach always remain visible.
    let mandatory_end = buttons
        .iter()
        .position(|(_, a)| *a == HitAction::QuitDetach)
        .unwrap_or(buttons.len().saturating_sub(1));
    let mut mandatory_w = lead.chars().count()
        + mandatory_end
        + buttons[..=mandatory_end]
            .iter()
            .map(|(s, _)| s.chars().count())
            .sum::<usize>();
    if mandatory_w > usize::from(area.width) {
        for (label, action) in &mut buttons[..=mandatory_end] {
            match action {
                HitAction::SplitVertical => *label = format!("[{}|]", km.split_vertical),
                HitAction::SplitHorizontal => *label = format!("[{}-]", km.split_horizontal),
                HitAction::CloseWorkspace(_) => *label = "[D Close WS]".into(),
                HitAction::ToggleSidebar => *label = format!("[{}]", km.toggle_sidebar),
                _ => {}
            }
        }
        mandatory_w = lead.chars().count()
            + mandatory_end
            + buttons[..=mandatory_end]
                .iter()
                .map(|(s, _)| s.chars().count())
                .sum::<usize>();
    }

    let telem = if state.tui.show_footer && area.width >= 40 {
        let budget = area
            .width
            .saturating_sub((mandatory_w as u16).saturating_add(1));
        footer_telemetry(state, false, budget, area.width >= 76)
    } else {
        None
    };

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
    let area_right = area
        .x
        .saturating_add(area.width)
        .saturating_sub(telem.as_ref().map_or(0, |t| t.len() as u16 + 1));

    for (idx, (label, action)) in buttons.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" "));
            cursor_x = cursor_x.saturating_add(1);
        }
        let w = label.chars().count() as u16;
        if cursor_x.saturating_add(w) > area_right {
            if idx > 0 {
                spans.pop();
            }
            break;
        }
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
    if let Some(telem) = telem {
        draw_footer_telemetry(frame, area, &telem, style, regions);
    }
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
    metrics: &mut LayoutMetrics,
) {
    let regions = &mut metrics.regions;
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
            let sep = if ascii { "-" } else { "—" };
            if let Some(rev) = state.changes.base_rev.as_deref() {
                let short = rev.get(..7).unwrap_or(rev);
                format!(" Git Changes vs {short} ({count}) {sep} Tab diff | ]/[ hunk | Esc ")
            } else {
                format!(" Git Changes ({count}) {sep} Tab diff | ]/[ | s/u | r | :commit ")
            }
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
        OverlayMode::Machines if state.network.tab == crate::network::Tab::Hosts => {
            " Remote Machines / WireGuard + Poimen Network ".into()
        }
        OverlayMode::Machines if state.network.tab == crate::network::Tab::Ssh => {
            " SSH terminals ".into()
        }
        OverlayMode::Machines => " Poimen Network ".into(),
        OverlayMode::Plugins => format!(
            " Plugins ({}) | e enable | r reload | d disable | Esc close ",
            state.plugins.rows.len()
        ),
        OverlayMode::Patterns => format!(
            " Multi-Role Patterns ({}) — Enter/click [Run] | Esc close ",
            state.pattern_rows.len()
        ),
        OverlayMode::Work => format!(" Work {} | {} ", state.work.workspace, state.work.title),
        OverlayMode::Attention => {
            let active = state.attention.active_count();
            let snoozed = state.attention.snoozed_count();
            if snoozed > 0 {
                format!(" Attention Inbox ({active} pending, {snoozed} snoozed) ")
            } else {
                format!(" Attention Inbox ({active} pending) ")
            }
        }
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

    if state.overlay == OverlayMode::Machines {
        machines::draw(frame, inner, state, palette, ascii, regions);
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
            render_changes_modal_body(frame, body_area, state, palette, ascii, metrics);
            return;
        }
        OverlayMode::Tasks => {
            render_tasks_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Machines => unreachable!(),
        OverlayMode::Patterns => {
            render_patterns_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
        OverlayMode::Work | OverlayMode::Remote => unreachable!(),
        OverlayMode::Attention => {
            render_attention_modal_body(frame, body_area, state, palette, ascii, regions);
            return;
        }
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
    metrics: &mut LayoutMetrics,
) {
    let regions = &mut metrics.regions;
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
    metrics.diff_rect = Some(diff_area);
    regions.push(HitRegion {
        rect: diff_area,
        action: HitAction::FocusChangesDiff,
    });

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
        list_lines.push(Line::from(if state.changes.loading {
            " (loading Git changes...)"
        } else if state.selected_diff_lines.is_empty() {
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
            let base = grp
                .base_rev
                .as_deref()
                .map(|r| format!(" vs {}", r.get(..7).unwrap_or(r)))
                .unwrap_or_default();
            let wt_dir = grp
                .worktree_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(".");
            let hdr = format!(
                "{partial}{} / {} ({}{detached}{base}) [{}]",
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
                let empty_msg = if grp.base_rev.is_some() {
                    "   (no changes from base)"
                } else {
                    "   (clean worktree)"
                };
                list_lines.push(Line::from(empty_msg));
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
                let tag = if item.base_rev.is_some()
                    && item.section != crate::git_changes::ChangeSection::Untracked
                {
                    "changed"
                } else {
                    item.section.short_tag()
                };
                // Contract `00` Rule 9: file path on the left, change status trailing on the right.
                let left_raw = format!(" {marker} {}{bin_tag}", item.display_path());
                let trailing = format!("{tag} [{}]", item.status_letter);
                let trailing_w = Span::raw(&trailing).width();
                let left_room = usize::from(list_area.width).saturating_sub(trailing_w + 1);
                let left_fit = fit_label(&left_raw, left_room as u16);
                let pad = usize::from(list_area.width)
                    .saturating_sub(Span::raw(&left_fit).width() + trailing_w);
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
                list_lines.push(Line::from(vec![
                    Span::styled(left_fit, st),
                    Span::styled(" ".repeat(pad), st),
                    Span::styled(trailing, st),
                ]));
                row_y += 1;
                flat_idx += 1;
            }
        }
    }
    frame.render_widget(Paragraph::new(list_lines), list_area);

    let total_diff = state.selected_diff_lines.len();
    let diff_border_style = if ascii {
        if state.changes.diff_focused {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }
    } else if state.changes.diff_focused {
        Style::default()
            .fg(palette.accent_nav)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.border_inactive)
    };
    let diff_inner_h = diff_area
        .height
        .saturating_sub(if split_horiz { 0 } else { 1 }) as usize;
    let max_scroll = total_diff.saturating_sub(diff_inner_h.max(1));
    let scroll = state.changes.diff_scroll.min(max_scroll);
    let diff_title = if state.changes.diff_loading {
        " Unified Diff (loading...) ".to_string()
    } else if total_diff > 0 {
        let start = scroll + 1;
        let end = (scroll + diff_inner_h.max(1)).min(total_diff);
        let focus = if state.changes.diff_focused {
            " [FOCUS]"
        } else {
            ""
        };
        format!(" Unified Diff ({start}-{end}/{total_diff}){focus} ")
    } else if state.changes.diff_focused {
        " Unified Diff [FOCUS] ".to_string()
    } else {
        " Unified Diff ".to_string()
    };

    let mut diff_lines: Vec<Line<'_>> = Vec::new();
    if state.changes.diff_loading && state.selected_diff_lines.is_empty() {
        diff_lines.push(Line::from(" Loading diff..."));
    } else if state.selected_diff_lines.is_empty() {
        diff_lines.push(Line::from(" Select a changed file to view unified diff."));
    } else {
        for raw in state
            .selected_diff_lines
            .iter()
            .skip(scroll)
            .take(diff_inner_h.max(1))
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
        .border_style(diff_border_style)
        .title(diff_title);
    frame.render_widget(Paragraph::new(diff_lines).block(diff_block), diff_area);
}

fn render_attention_modal_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let footer_h = u16::from(area.height >= 3);
    let list_area = Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(footer_h),
    );
    let visible = state.attention.visible_items();
    let selected_idx = state.overlay_selected.min(visible.len().saturating_sub(1));

    let mut lines = Vec::new();
    if visible.is_empty() {
        let msg = if state.attention.snoozed_count() > 0 && !state.attention.show_snoozed {
            format!(
                " No active attention items ({} snoozed; press S to show).",
                state.attention.snoozed_count()
            )
        } else {
            " All clear: no agents, chats, workflows, or joins waiting for attention.".to_string()
        };
        lines.push(Line::from(msg));
    } else {
        for (idx, row_y, item) in visible_rows(&visible, selected_idx, list_area.height) {
            let is_sel = idx == selected_idx;
            let (left, trailing) = crate::attention::format_attention_row(
                item,
                is_sel,
                list_area.width as usize,
                ascii,
            );
            let left_w = Span::raw(&left).width();
            let trailing_w = Span::raw(&trailing).width();
            let pad = (list_area.width as usize).saturating_sub(left_w + trailing_w);
            let row_style = if is_sel {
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
            let status_style = if is_sel {
                row_style
            } else {
                activity_style(item.status, ascii, palette)
            };
            let row_rect = Rect::new(list_area.x, list_area.y + row_y, list_area.width, 1);
            regions.push(HitRegion {
                rect: row_rect,
                action: HitAction::SelectAttentionRow(idx),
            });
            lines.push(Line::from(vec![
                Span::styled(left, row_style),
                Span::styled(" ".repeat(pad), row_style),
                Span::styled(trailing, status_style),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    if footer_h > 0 {
        let foot_y = list_area.y + list_area.height;
        let snooze_toggle_lbl = if state.attention.show_snoozed {
            "[S Hide snoozed]"
        } else {
            "[S Show snoozed]"
        };
        let buttons: &[(&str, HitAction)] = &[
            ("[Enter Open]", HitAction::SelectAttentionRow(selected_idx)),
            ("[a Approve]", HitAction::AttentionApprove),
            ("[r Reply]", HitAction::AttentionReply),
            ("[s Snooze]", HitAction::AttentionSnooze),
            (snooze_toggle_lbl, HitAction::AttentionToggleSnoozed),
        ];
        let mut x = area.x;
        let mut spans = Vec::new();
        let btn_style = if ascii {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(palette.accent_pty)
                .add_modifier(Modifier::BOLD)
        };
        for (i, &(label, action)) in buttons.iter().enumerate() {
            let w = label.chars().count() as u16;
            if x.saturating_add(w) > area.right() {
                break;
            }
            if i > 0 {
                spans.push(Span::raw(" "));
                x = x.saturating_add(1);
                if x.saturating_add(w) > area.right() {
                    break;
                }
            }
            regions.push(HitRegion {
                rect: Rect::new(x, foot_y, w, 1),
                action,
            });
            spans.push(Span::styled(label, btn_style));
            x = x.saturating_add(w);
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, foot_y, area.width, 1),
        );
    }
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
        " {:<3} {:<7} {:<16} {:<6} {:<8} {:<9} {:<2} ACTION",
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
        let eff_activity = state.sidebar.effective_activity(s.id, s.activity);
        let state_cell = format!("{} {}", eff_activity.label(), eff_activity.icon(ascii));
        let row_prefix = format!(
            "{marker}{:<3} {:<7} {:<16} {:<6} {:<8} {:<9} {:<2} ",
            s.id,
            pid,
            truncate_chars(&who, 16),
            truncate_chars(&loc, 6),
            truncate_chars(&ram, 8),
            truncate_chars(&state_cell, 9),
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

mod machines;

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

#[cfg(test)]
mod history_view_tests {
    use super::*;

    #[test]
    fn matches_scroll_to_the_top_of_the_pane_and_summarise() {
        let mut view = HistoryView::new(SessionId::new(1));
        view.history_lines = 100;
        assert!(view.summary().starts_with(" HIST bottom |"));
        view.pattern = "err".into();
        view.matches = vec![10, 100, 105];
        view.scroll_to(0);
        assert_eq!((view.scroll, view.current), (90, Some(0)));
        assert!(view.summary().contains("-90/100 | /err 1/3"));
        // A match on the live screen, below the history, needs no scroll.
        view.scroll_to(2);
        assert_eq!(view.scroll, 0);
        view.scroll_to(9);
        assert_eq!(view.current, Some(2));
        view.matches.clear();
        view.current = None;
        assert!(view.summary().contains("/err no matches"));
    }
}
