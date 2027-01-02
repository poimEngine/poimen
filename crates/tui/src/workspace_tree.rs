//! Neo-tree-style collapsible Workspace -> Tab -> Pane tree, Sidebar `02` Presentation × Grouping,
//! Settle/Snooze visibility filters, and Herdr-style live Agents list.

use crate::activity::AgentActivity;
use crate::layout::SessionSummary;
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::TopologyEntry;
use poimen_protocol::v2::Uuid;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Live summary of a `:chat` thread surfaced in `Workspaces` and `Agents` (#644).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatThreadSummary {
    pub thread: Uuid,
    pub workspace: Option<WorkspaceId>,
    pub title: String,
    pub provider: Option<String>,
    pub activity: AgentActivity,
    pub pending_requests: usize,
    pub is_focused: bool,
}

/// Default snooze duration when toggling snooze from the Sidebar (`02 §3.5`).
pub const DEFAULT_SIDEBAR_SNOOZE: Duration = Duration::from_secs(60 * 60);

/// Normalize an AI provider label to its product name (`00` Rule 10).
///
/// Company names (`Anthropic`, `OpenAI`, `Google`) are never displayed; product names
/// (`Claude`, `Codex`, `Gemini`, etc.) are always used. Existing lowercase product labels
/// (`claude`, `codex`, `gemini`) are preserved so callers that display compact lowercase tags
/// remain consistent while stripping any company prefix.
pub fn canonical_provider_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = trimmed
        .strip_prefix("anthropic/")
        .or_else(|| trimmed.strip_prefix("Anthropic/"))
        .or_else(|| trimmed.strip_prefix("openai/"))
        .or_else(|| trimmed.strip_prefix("OpenAI/"))
        .or_else(|| trimmed.strip_prefix("google/"))
        .or_else(|| trimmed.strip_prefix("Google/"))
        .unwrap_or(trimmed);
    match stripped.to_ascii_lowercase().as_str() {
        "anthropic" => "Claude".to_string(),
        "openai" => "Codex".to_string(),
        "google" => "Gemini".to_string(),
        _ => stripped.to_string(),
    }
}

/// Sidebar navigation presentation (`02 §3.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarPresentation {
    /// All visible projects and their sessions/threads.
    #[default]
    AllProjects,
    /// Only the active project's sessions/threads.
    SingleProject,
    /// Compact project icon rail on the left + selected project's threads beside it.
    ProjectRail,
}

impl SidebarPresentation {
    pub fn label(self) -> &'static str {
        match self {
            Self::AllProjects => "All Projects",
            Self::SingleProject => "Single Project",
            Self::ProjectRail => "Project Rail",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::AllProjects => "All",
            Self::SingleProject => "1Proj",
            Self::ProjectRail => "Rail",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::AllProjects => Self::SingleProject,
            Self::SingleProject => Self::ProjectRail,
            Self::ProjectRail => Self::AllProjects,
        }
    }
}

/// Sidebar thread/session grouping (`02 §3.2` — never grouped by AI provider).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarGrouping {
    None,
    #[default]
    Project,
    Host,
    Status,
}

impl SidebarGrouping {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Project => "By Project",
            Self::Host => "By Host",
            Self::Status => "By Status",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::None => "Flat",
            Self::Project => "Proj",
            Self::Host => "Host",
            Self::Status => "Stat",
        }
    }

    /// Valid grouping options for `presentation` (`02 §3.2`).
    ///
    /// Single Project and Project Rail already scope to one project, so `By Project` is omitted
    /// (hidden, never disabled). Grouping by AI provider is intentionally never offered.
    pub fn available_for(presentation: SidebarPresentation) -> &'static [Self] {
        match presentation {
            SidebarPresentation::AllProjects => {
                &[Self::None, Self::Project, Self::Host, Self::Status]
            }
            SidebarPresentation::SingleProject | SidebarPresentation::ProjectRail => {
                &[Self::None, Self::Host, Self::Status]
            }
        }
    }

    /// Default grouping when switching into `presentation` (`02 §3.2`).
    pub fn default_for(presentation: SidebarPresentation) -> Self {
        match presentation {
            SidebarPresentation::AllProjects => Self::Project,
            SidebarPresentation::SingleProject => Self::Status,
            SidebarPresentation::ProjectRail => Self::Host,
        }
    }
}

/// Execution host visibility filter (`02 §3.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostFilter {
    #[default]
    All,
    Local,
    Cloud,
}

impl HostFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Local => "Local",
            Self::Cloud => "Cloud",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Local,
            Self::Local => Self::Cloud,
            Self::Cloud => Self::All,
        }
    }
}

/// Sidebar `02` presentation, grouping, filter, Settle, and Snooze state.
#[derive(Debug, Clone, Default)]
pub struct SidebarState {
    pub presentation: SidebarPresentation,
    pub grouping: SidebarGrouping,
    pub host_filter: HostFilter,
    /// When non-empty, only sessions matching one of these canonical statuses are shown.
    pub status_filter: BTreeSet<AgentActivity>,
    pub hide_settled: bool,
    pub hide_snoozed: bool,
    pub settled_sessions: BTreeSet<SessionId>,
    pub snoozed_sessions: BTreeMap<SessionId, Instant>,
    /// Collapsed Host/Status group headers (`key`).
    pub collapsed_groups: BTreeSet<String>,
    /// Live `:chat` thread summaries surfaced in `Workspaces` and `Agents` (#644).
    pub chat_threads: Vec<ChatThreadSummary>,
}

impl SidebarState {
    /// Switch presentation, enforcing `02 §3.2` fallback when `By Project` becomes unavailable.
    pub fn set_presentation(&mut self, presentation: SidebarPresentation) {
        self.presentation = presentation;
        if !SidebarGrouping::available_for(presentation).contains(&self.grouping) {
            self.grouping = SidebarGrouping::default_for(presentation);
        }
    }

    pub fn cycle_presentation(&mut self) {
        self.set_presentation(self.presentation.next());
    }

    pub fn set_grouping(&mut self, grouping: SidebarGrouping) {
        if SidebarGrouping::available_for(self.presentation).contains(&grouping) {
            self.grouping = grouping;
        }
    }

    pub fn cycle_grouping(&mut self) {
        let opts = SidebarGrouping::available_for(self.presentation);
        let idx = opts.iter().position(|g| *g == self.grouping).unwrap_or(0);
        self.grouping = opts[(idx + 1) % opts.len()];
    }

    pub fn cycle_host_filter(&mut self) {
        self.host_filter = self.host_filter.next();
    }

    pub fn toggle_status_filter(&mut self, activity: AgentActivity) {
        if !self.status_filter.remove(&activity) {
            self.status_filter.insert(activity);
        }
    }

    pub fn clear_filters(&mut self) {
        self.host_filter = HostFilter::All;
        self.status_filter.clear();
        self.hide_settled = false;
        self.hide_snoozed = false;
    }

    pub fn has_active_filters(&self) -> bool {
        self.hide_settled
            || self.hide_snoozed
            || self.host_filter != HostFilter::All
            || !self.status_filter.is_empty()
    }

    pub fn is_settled(&self, id: SessionId) -> bool {
        self.settled_sessions.contains(&id)
    }

    /// Toggle `Settle` (`s`) on `id`. Returns `true` if the session is now settled.
    pub fn toggle_settle(&mut self, id: SessionId) -> bool {
        if !self.settled_sessions.remove(&id) {
            self.settled_sessions.insert(id);
            true
        } else {
            false
        }
    }

    pub fn is_snoozed(&self, id: SessionId, now: Instant) -> bool {
        self.snoozed_sessions
            .get(&id)
            .is_some_and(|&until| until > now)
    }

    /// Toggle `Snooze` on `id`. Returns `true` if the session is now snoozed.
    pub fn toggle_snooze(&mut self, id: SessionId, now: Instant, duration: Duration) -> bool {
        if self.is_snoozed(id, now) {
            self.snoozed_sessions.remove(&id);
            false
        } else {
            self.snoozed_sessions.insert(id, now + duration);
            true
        }
    }

    /// Expire elapsed snoozes and immediately wake any snoozed (or settled) session that
    /// transitions to `Waiting` (`02 §3.3` & `§3.5`). Returns woken session IDs.
    pub fn prune_and_wake(&mut self, sessions: &[SessionSummary], now: Instant) -> Vec<SessionId> {
        let mut woken = Vec::new();
        self.snoozed_sessions.retain(|_, until| *until > now);
        for s in sessions {
            if s.activity == AgentActivity::Waiting {
                if self.snoozed_sessions.remove(&s.id).is_some() {
                    woken.push(s.id);
                }
                self.settled_sessions.remove(&s.id);
            } else if matches!(s.activity, AgentActivity::Working | AgentActivity::Error) {
                self.settled_sessions.remove(&s.id);
            }
        }
        woken
    }

    /// Effective canonical status incorporating manual `Settle` (`02 §3.5`).
    pub fn effective_activity(&self, id: SessionId, raw: AgentActivity) -> AgentActivity {
        if self.settled_sessions.contains(&id)
            && !matches!(
                raw,
                AgentActivity::Waiting
                    | AgentActivity::Working
                    | AgentActivity::Queued
                    | AgentActivity::Error
            )
        {
            AgentActivity::Settled
        } else {
            raw
        }
    }

    /// Whether a local session should remain visible under current Sidebar filters (`02 §3.3`).
    pub fn should_show_local_session(&self, s: &SessionSummary, now: Instant) -> bool {
        if self.host_filter == HostFilter::Cloud {
            return false;
        }
        let eff = self.effective_activity(s.id, s.activity);
        // Blocking `waiting` sessions never stay hidden behind Hide settled / Hide snoozed.
        if eff != AgentActivity::Waiting {
            if self.hide_settled && eff == AgentActivity::Settled {
                return false;
            }
            if self.hide_snoozed && self.is_snoozed(s.id, now) {
                return false;
            }
        }
        if !self.status_filter.is_empty() && !self.status_filter.contains(&eff) {
            return false;
        }
        true
    }
}

/// One entry in the compact left `ProjectRail` (`02 §3.2`, `§3.7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailProject {
    pub id: WorkspaceId,
    pub initials: String,
    pub is_selected: bool,
    pub has_attention: bool,
}

/// Build the ordered list of projects for `SidebarPresentation::ProjectRail`.
pub fn build_rail_projects(
    sessions: &[SessionSummary],
    directory: &Directory,
    active_workspace: Option<WorkspaceId>,
) -> Vec<RailProject> {
    let mut names: BTreeMap<WorkspaceId, Option<String>> = BTreeMap::new();
    let mut attention: BTreeSet<WorkspaceId> = BTreeSet::new();
    for (node, name) in directory {
        let entry = names.entry(node.workspace).or_insert(None);
        if node.tab.is_none() && entry.is_none() {
            *entry = name.clone();
        }
    }
    for s in sessions {
        if let Some(ws) = s.workspace {
            let entry = names.entry(ws).or_insert(None);
            if entry.is_none() {
                *entry = s.names.workspace.clone();
            }
            if s.activity.needs_attention() {
                attention.insert(ws);
            }
        }
    }
    names
        .into_iter()
        .map(|(id, name)| {
            let initials = match name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                Some(n) => n
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .take(2)
                    .collect::<String>()
                    .to_ascii_uppercase(),
                None => format!("W{}", id.number()),
            };
            RailProject {
                id,
                initials: if initials.is_empty() {
                    format!("W{}", id.number())
                } else {
                    initials
                },
                is_selected: active_workspace == Some(id),
                has_attention: attention.contains(&id),
            }
        })
        .collect()
}

/// One visible row in the Neo-tree Workspace explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
    /// Collapsible Host or Status group heading (`02 §3.2`, `§3.7`).
    GroupHeader {
        key: String,
        label: String,
        count: usize,
        collapsed: bool,
        has_attention: bool,
    },
    Workspace {
        id: WorkspaceId,
        name: Option<String>,
        tab_count: usize,
        pane_count: usize,
        collapsed: bool,
        has_attention: bool,
    },
    Tab {
        id: TabId,
        name: Option<String>,
        workspace: WorkspaceId,
        pane_count: usize,
        collapsed: bool,
        is_active: bool,
    },
    Pane {
        session: SessionId,
        workspace: Option<WorkspaceId>,
        tab: Option<TabId>,
        pane_label: String,
        agent_name: Option<String>,
        activity: AgentActivity,
        memory_bytes: Option<u64>,
        is_focused: bool,
        mark: Option<&'static str>,
        /// Optional project name shown when the current scope/group heading omits project context (`02 §3.5`).
        project_context: Option<String>,
        /// Whether this session is currently snoozed (`02 §3.5`).
        snoozed: bool,
    },
    /// A `:chat` thread surfaced directly inside `Workspaces` (#644).
    Thread {
        thread: Uuid,
        workspace: Option<WorkspaceId>,
        title: String,
        provider: Option<String>,
        activity: AgentActivity,
        pending_requests: usize,
        is_focused: bool,
        project_context: Option<String>,
    },
    /// Another machine of the network, below the local workspaces.
    Machine {
        id: String,
        /// How it is reached and what it lets this one open, in a few words (`direct 25ms`).
        status: String,
        collapsed: bool,
    },
    /// A terminal that machine lets this one open.
    RemotePane {
        machine: String,
        target: String,
        workspace: String,
        pane: String,
        /// `true` when typing is allowed (`[RW]`), `false` when only watching (`[RO]`).
        write: bool,
    },
}

/// One entry in the Herdr-style live Agents panel (PTY sessions and `:chat` threads, #644).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPanelEntry {
    pub session: SessionId,
    /// When `Some`, this row represents a `:chat` thread rather than a PTY session.
    pub thread: Option<Uuid>,
    pub display_name: String,
    pub role: Option<String>,
    pub provider: Option<String>,
    pub workspace: Option<WorkspaceId>,
    pub tab: Option<TabId>,
    pub activity: AgentActivity,
    pub unseen: bool,
    pub snoozed: bool,
    pub is_focused: bool,
    pub mark: Option<&'static str>,
}

/// Summary of one tab in the active workspace's top Tab bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarItem {
    pub id: TabId,
    pub workspace: WorkspaceId,
    pub label: String,
    pub pane_count: usize,
    pub is_active: bool,
    pub has_attention: bool,
    pub first_session: SessionId,
}

/// A display label never changes the name used to address the registered agent.
fn display_name(s: &SessionSummary) -> String {
    s.names
        .pane
        .as_ref()
        .or(s.agent_name.as_ref())
        .or(s.pane_id.as_ref())
        .cloned()
        .unwrap_or_else(|| s.id.to_string())
}

fn project_label_for(s: &SessionSummary, directory: &Directory) -> Option<String> {
    if let Some(name) = s.names.workspace.clone() {
        return Some(name);
    }
    let ws = s.workspace?;
    directory
        .get(&TopologyEntry {
            workspace: ws,
            tab: None,
        })
        .cloned()
        .flatten()
        .or_else(|| Some(ws.to_string()))
}

/// Build the flattened visible rows of the Neo-tree Workspace -> Tab -> Pane explorer.
pub fn build_workspace_tree(
    sessions: &[SessionSummary],
    active_tab: Option<TabId>,
    focused_session: Option<SessionId>,
    collapsed_workspaces: &BTreeSet<WorkspaceId>,
    collapsed_tabs: &BTreeSet<TabId>,
    filter: &str,
) -> Vec<TreeRow> {
    workspace_tree(
        sessions,
        &Directory::new(),
        active_tab,
        focused_session,
        collapsed_workspaces,
        collapsed_tabs,
        filter,
    )
}

/// Persisted targets and their optional display names, including empty ones.
pub type Directory = BTreeMap<TopologyEntry, Option<String>>;

pub(crate) fn workspace_tree(
    sessions: &[SessionSummary],
    directory: &Directory,
    active_tab: Option<TabId>,
    focused_session: Option<SessionId>,
    collapsed_workspaces: &BTreeSet<WorkspaceId>,
    collapsed_tabs: &BTreeSet<TabId>,
    filter: &str,
) -> Vec<TreeRow> {
    workspace_tree_with_sidebar(
        sessions,
        &[],
        directory,
        None,
        active_tab,
        focused_session,
        collapsed_workspaces,
        collapsed_tabs,
        filter,
        &SidebarState::default(),
        Instant::now(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn workspace_tree_with_sidebar(
    sessions: &[SessionSummary],
    chat_threads: &[ChatThreadSummary],
    directory: &Directory,
    active_workspace: Option<WorkspaceId>,
    active_tab: Option<TabId>,
    focused_session: Option<SessionId>,
    collapsed_workspaces: &BTreeSet<WorkspaceId>,
    collapsed_tabs: &BTreeSet<TabId>,
    filter: &str,
    sidebar: &SidebarState,
    now: Instant,
) -> Vec<TreeRow> {
    let filter_lc = filter.trim().to_ascii_lowercase();
    let scoped_ws = match sidebar.presentation {
        SidebarPresentation::AllProjects => None,
        SidebarPresentation::SingleProject | SidebarPresentation::ProjectRail => active_workspace
            .or_else(|| sessions.iter().find_map(|s| s.workspace))
            .or_else(|| chat_threads.iter().find_map(|t| t.workspace)),
    };
    let matches_filter = |s: &SessionSummary| -> bool {
        if let Some(ws) = scoped_ws
            && s.workspace != Some(ws)
        {
            return false;
        }
        if !sidebar.should_show_local_session(s, now) {
            return false;
        }
        if filter_lc.is_empty() {
            return true;
        }
        s.id.to_string().to_ascii_lowercase().contains(&filter_lc)
            || s.pane_id
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().contains(&filter_lc))
            || [&s.names.workspace, &s.names.tab, &s.names.pane]
                .into_iter()
                .flatten()
                .any(|label| label.to_ascii_lowercase().contains(&filter_lc))
            || s.agent_name
                .as_deref()
                .is_some_and(|n| n.to_ascii_lowercase().contains(&filter_lc))
            || s.workspace
                .is_some_and(|w| w.to_string().to_ascii_lowercase().contains(&filter_lc))
            || s.tab
                .is_some_and(|t| t.to_string().to_ascii_lowercase().contains(&filter_lc))
    };

    let matches_thread = |t: &ChatThreadSummary| -> bool {
        if sidebar.host_filter == HostFilter::Cloud {
            return false;
        }
        if let Some(ws) = scoped_ws
            && t.workspace != Some(ws)
        {
            return false;
        }
        if t.activity != AgentActivity::Waiting {
            if sidebar.hide_settled && t.activity == AgentActivity::Settled {
                return false;
            }
            if !sidebar.status_filter.is_empty() && !sidebar.status_filter.contains(&t.activity) {
                return false;
            }
        }
        if filter_lc.is_empty() {
            return true;
        }
        t.title.to_ascii_lowercase().contains(&filter_lc)
            || t.provider
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().contains(&filter_lc))
            || t.workspace
                .is_some_and(|w| w.to_string().to_ascii_lowercase().contains(&filter_lc))
            || t.thread
                .to_string()
                .to_ascii_lowercase()
                .contains(&filter_lc)
    };

    let ws_name_for = |ws: WorkspaceId| -> Option<String> {
        sessions
            .iter()
            .find(|s| s.workspace == Some(ws))
            .and_then(|s| s.names.workspace.clone())
            .or_else(|| {
                directory
                    .get(&TopologyEntry {
                        workspace: ws,
                        tab: None,
                    })
                    .cloned()
                    .flatten()
            })
            .or_else(|| Some(ws.to_string()))
    };

    let make_thread_row = |t: &ChatThreadSummary, include_project_ctx: bool| -> TreeRow {
        TreeRow::Thread {
            thread: t.thread,
            workspace: t.workspace,
            title: t.title.clone(),
            provider: t
                .provider
                .as_deref()
                .map(canonical_provider_name)
                .filter(|p| !p.is_empty()),
            activity: t.activity,
            pending_requests: t.pending_requests,
            is_focused: t.is_focused,
            project_context: include_project_ctx
                .then(|| t.workspace.and_then(&ws_name_for))
                .flatten(),
        }
    };

    let make_pane_row = |s: &SessionSummary, include_project_ctx: bool| -> TreeRow {
        let eff = sidebar.effective_activity(s.id, s.activity);
        TreeRow::Pane {
            session: s.id,
            workspace: s.workspace,
            tab: s.tab,
            pane_label: display_name(s),
            agent_name: s.agent_name.clone(),
            activity: eff,
            memory_bytes: s.memory_bytes,
            is_focused: focused_session == Some(s.id),
            mark: s.mark,
            project_context: include_project_ctx
                .then(|| project_label_for(s, directory))
                .flatten(),
            snoozed: sidebar.is_snoozed(s.id, now),
        }
    };

    // Non-project groupings (Flat / By Host / By Status) or single-project presentations (`02 §3.2`).
    let effective_grouping =
        if SidebarGrouping::available_for(sidebar.presentation).contains(&sidebar.grouping) {
            sidebar.grouping
        } else {
            SidebarGrouping::default_for(sidebar.presentation)
        };
    let show_project_ctx = sidebar.presentation == SidebarPresentation::AllProjects
        && effective_grouping != SidebarGrouping::Project;

    match effective_grouping {
        SidebarGrouping::None => {
            let mut rows: Vec<TreeRow> = sessions
                .iter()
                .filter(|s| matches_filter(s))
                .map(|s| make_pane_row(s, show_project_ctx))
                .collect();
            rows.extend(
                chat_threads
                    .iter()
                    .filter(|t| matches_thread(t))
                    .map(|t| make_thread_row(t, show_project_ctx)),
            );
            return rows;
        }
        SidebarGrouping::Host => {
            let local: Vec<&SessionSummary> =
                sessions.iter().filter(|s| matches_filter(s)).collect();
            let local_threads: Vec<&ChatThreadSummary> =
                chat_threads.iter().filter(|t| matches_thread(t)).collect();
            if local.is_empty() && local_threads.is_empty() {
                return Vec::new();
            }
            let key = "host:local".to_string();
            let collapsed = sidebar.collapsed_groups.contains(&key) && filter_lc.is_empty();
            let has_attention = local.iter().any(|s| {
                sidebar
                    .effective_activity(s.id, s.activity)
                    .needs_attention()
            }) || local_threads.iter().any(|t| t.activity.needs_attention());
            let mut rows = vec![TreeRow::GroupHeader {
                key,
                label: "Local Machine".to_string(),
                count: local.len() + local_threads.len(),
                collapsed,
                has_attention,
            }];
            if !collapsed {
                rows.extend(
                    local
                        .into_iter()
                        .map(|s| make_pane_row(s, show_project_ctx)),
                );
                rows.extend(
                    local_threads
                        .into_iter()
                        .map(|t| make_thread_row(t, show_project_ctx)),
                );
            }
            return rows;
        }
        SidebarGrouping::Status => {
            let mut by_status: BTreeMap<AgentActivity, Vec<TreeRow>> = BTreeMap::new();
            for s in sessions {
                if !matches_filter(s) {
                    continue;
                }
                let eff = sidebar.effective_activity(s.id, s.activity);
                by_status
                    .entry(eff)
                    .or_default()
                    .push(make_pane_row(s, show_project_ctx));
            }
            for t in chat_threads {
                if !matches_thread(t) {
                    continue;
                }
                by_status
                    .entry(t.activity)
                    .or_default()
                    .push(make_thread_row(t, show_project_ctx));
            }
            let mut rows = Vec::new();
            for (activity, items) in by_status {
                let key = format!("status:{}", activity.label());
                let collapsed = sidebar.collapsed_groups.contains(&key) && filter_lc.is_empty();
                let label = match activity {
                    AgentActivity::Waiting => "Waiting",
                    AgentActivity::Error => "Error",
                    AgentActivity::Working => "Working",
                    AgentActivity::Queued => "Queued",
                    AgentActivity::Done => "Done",
                    AgentActivity::Ongoing => "Ongoing",
                    AgentActivity::Settled => "Settled",
                    AgentActivity::UnknownStale => "Unknown",
                };
                rows.push(TreeRow::GroupHeader {
                    key,
                    label: label.to_string(),
                    count: items.len(),
                    collapsed,
                    has_attention: activity.needs_attention(),
                });
                if !collapsed {
                    rows.extend(items);
                }
            }
            return rows;
        }
        SidebarGrouping::Project => {}
    }

    // Group sessions by Workspace -> Tab; threads attach to their workspace (or ungrouped tail).
    let mut by_ws: BTreeMap<WorkspaceId, BTreeMap<TabId, Vec<&SessionSummary>>> = BTreeMap::new();
    let mut threads_by_ws: BTreeMap<WorkspaceId, Vec<&ChatThreadSummary>> = BTreeMap::new();
    let mut ungrouped: Vec<&SessionSummary> = Vec::new();
    let mut ungrouped_threads: Vec<&ChatThreadSummary> = Vec::new();

    if sidebar.host_filter != HostFilter::Cloud && !sidebar.has_active_filters() {
        for (node, name) in directory {
            let id = node
                .tab
                .map_or_else(|| node.workspace.to_string(), |tab| tab.to_string());
            if !filter_lc.is_empty()
                && !id.contains(&filter_lc)
                && !name
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&filter_lc))
            {
                continue;
            }
            let tabs = by_ws.entry(node.workspace).or_default();
            if let Some(tab) = node.tab {
                tabs.entry(tab).or_default();
            }
        }
    }
    for s in sessions {
        if !matches_filter(s) {
            continue;
        }
        if let (Some(ws), Some(tab)) = (s.workspace, s.tab) {
            by_ws.entry(ws).or_default().entry(tab).or_default().push(s);
        } else {
            ungrouped.push(s);
        }
    }
    for t in chat_threads {
        if !matches_thread(t) {
            continue;
        }
        if let Some(ws) = t.workspace {
            by_ws.entry(ws).or_default();
            threads_by_ws.entry(ws).or_default().push(t);
        } else {
            ungrouped_threads.push(t);
        }
    }

    let mut rows = Vec::new();
    for (ws, tabs) in by_ws {
        let ws_threads = threads_by_ws.get(&ws).map_or(&[][..], Vec::as_slice);
        let pane_count: usize = tabs.values().map(Vec::len).sum::<usize>() + ws_threads.len();
        let has_attention = tabs.values().flatten().any(|s| {
            sidebar
                .effective_activity(s.id, s.activity)
                .needs_attention()
        }) || ws_threads.iter().any(|t| t.activity.needs_attention());
        let ws_collapsed = collapsed_workspaces.contains(&ws) && filter_lc.is_empty();
        rows.push(TreeRow::Workspace {
            id: ws,
            name: tabs
                .values()
                .flatten()
                .find_map(|s| s.names.workspace.clone())
                .or_else(|| {
                    directory
                        .get(&TopologyEntry {
                            workspace: ws,
                            tab: None,
                        })
                        .cloned()
                        .flatten()
                }),
            tab_count: tabs.len(),
            pane_count,
            collapsed: ws_collapsed,
            has_attention,
        });
        if ws_collapsed {
            continue;
        }
        for (tab, panes) in tabs {
            let tab_collapsed = collapsed_tabs.contains(&tab) && filter_lc.is_empty();
            rows.push(TreeRow::Tab {
                id: tab,
                name: panes.iter().find_map(|s| s.names.tab.clone()).or_else(|| {
                    directory
                        .get(&TopologyEntry {
                            workspace: ws,
                            tab: Some(tab),
                        })
                        .cloned()
                        .flatten()
                }),
                workspace: ws,
                pane_count: panes.len(),
                collapsed: tab_collapsed,
                is_active: active_tab == Some(tab),
            });
            if tab_collapsed {
                continue;
            }
            for s in panes {
                rows.push(make_pane_row(s, false));
            }
        }
        for t in ws_threads {
            rows.push(make_thread_row(t, false));
        }
    }

    for s in ungrouped {
        rows.push(make_pane_row(s, false));
    }
    for t in ungrouped_threads {
        rows.push(make_thread_row(t, false));
    }

    rows
}

/// Build the top Tab bar items for `active_workspace`.
pub fn build_tab_bar(
    sessions: &[SessionSummary],
    active_workspace: Option<WorkspaceId>,
    active_tab: Option<TabId>,
) -> Vec<TabBarItem> {
    let target_ws = active_workspace.or_else(|| sessions.iter().find_map(|s| s.workspace));
    let Some(ws) = target_ws else {
        return Vec::new();
    };

    let mut grouped: BTreeMap<TabId, Vec<&SessionSummary>> = BTreeMap::new();
    for s in sessions {
        if s.workspace == Some(ws)
            && let Some(tab) = s.tab
        {
            grouped.entry(tab).or_default().push(s);
        }
    }

    grouped
        .into_iter()
        .map(|(tab, panes)| {
            let first_session = panes[0].id;
            let agent_label = panes.iter().find_map(|s| s.agent_name.as_deref());
            let short_tab = panes
                .iter()
                .find_map(|s| s.names.tab.clone())
                .unwrap_or_else(|| format!("t{}", tab.number()));
            let label = match agent_label {
                Some(name) => format!("{short_tab}:{name}"),
                None => short_tab,
            };
            let has_attention = panes.iter().any(|s| s.activity.needs_attention());
            TabBarItem {
                id: tab,
                workspace: ws,
                label,
                pane_count: panes.len(),
                is_active: active_tab == Some(tab),
                has_attention,
                first_session,
            }
        })
        .collect()
}

/// Build the Herdr-style live Agents panel sorted by urgency (`Waiting` -> `Error` -> `Working` -> ...).
pub fn build_agents_panel(
    sessions: &[SessionSummary],
    focused_session: Option<SessionId>,
    unseen_attention: &BTreeSet<SessionId>,
) -> Vec<AgentPanelEntry> {
    build_agents_panel_with_sidebar(
        sessions,
        &[],
        focused_session,
        unseen_attention,
        &SidebarState::default(),
        Instant::now(),
    )
}

pub(crate) fn build_agents_panel_with_sidebar(
    sessions: &[SessionSummary],
    chat_threads: &[ChatThreadSummary],
    focused_session: Option<SessionId>,
    unseen_attention: &BTreeSet<SessionId>,
    sidebar: &SidebarState,
    now: Instant,
) -> Vec<AgentPanelEntry> {
    let mut entries: Vec<AgentPanelEntry> = sessions
        .iter()
        .filter(|s| sidebar.should_show_local_session(s, now))
        .map(|s| AgentPanelEntry {
            session: s.id,
            thread: None,
            display_name: display_name(s),
            role: s.agent_role.clone(),
            provider: s
                .agent_provider
                .as_deref()
                .map(canonical_provider_name)
                .filter(|p| !p.is_empty()),
            workspace: s.workspace,
            tab: s.tab,
            activity: sidebar.effective_activity(s.id, s.activity),
            unseen: unseen_attention.contains(&s.id),
            snoozed: sidebar.is_snoozed(s.id, now),
            is_focused: focused_session == Some(s.id),
            mark: s.mark,
        })
        .collect();

    if sidebar.host_filter != HostFilter::Cloud {
        for t in chat_threads {
            if t.activity != AgentActivity::Waiting {
                if sidebar.hide_settled && t.activity == AgentActivity::Settled {
                    continue;
                }
                if !sidebar.status_filter.is_empty() && !sidebar.status_filter.contains(&t.activity)
                {
                    continue;
                }
            }
            entries.push(AgentPanelEntry {
                session: SessionId::new(0),
                thread: Some(t.thread),
                display_name: t.title.clone(),
                role: Some("chat".to_string()),
                provider: t
                    .provider
                    .as_deref()
                    .map(canonical_provider_name)
                    .filter(|p| !p.is_empty()),
                workspace: t.workspace,
                tab: None,
                activity: t.activity,
                unseen: t.pending_requests > 0,
                snoozed: false,
                is_focused: t.is_focused,
                mark: Some("Ch"),
            });
        }
    }

    // Named agents and blocked/working sessions surface to the top.
    entries.sort_by(|a, b| {
        a.activity
            .cmp(&b.activity)
            .then_with(|| b.unseen.cmp(&a.unseen))
            .then_with(|| a.thread.is_some().cmp(&b.thread.is_some()))
            .then_with(|| a.session.cmp(&b.session))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    entries
}
