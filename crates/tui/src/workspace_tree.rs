//! Neo-tree-style collapsible Workspace -> Tab -> Pane tree and Herdr-style live Agents list.

use crate::activity::AgentActivity;
use crate::layout::SessionSummary;
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::TopologyEntry;
use std::collections::{BTreeMap, BTreeSet};

/// One visible row in the Neo-tree Workspace explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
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

/// One entry in the Herdr-style live Agents panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPanelEntry {
    pub session: SessionId,
    pub display_name: String,
    pub role: Option<String>,
    pub provider: Option<String>,
    pub workspace: Option<WorkspaceId>,
    pub tab: Option<TabId>,
    pub activity: AgentActivity,
    pub unseen: bool,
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
    let filter_lc = filter.trim().to_ascii_lowercase();
    let matches_filter = |s: &SessionSummary| -> bool {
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

    // Group sessions by Workspace -> Tab; sessions without topology fall under a virtual ungrouped tail.
    let mut by_ws: BTreeMap<WorkspaceId, BTreeMap<TabId, Vec<&SessionSummary>>> = BTreeMap::new();
    let mut ungrouped: Vec<&SessionSummary> = Vec::new();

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

    let mut rows = Vec::new();
    for (ws, tabs) in by_ws {
        let pane_count: usize = tabs.values().map(Vec::len).sum();
        let has_attention = tabs
            .values()
            .flatten()
            .any(|s| s.activity.needs_attention());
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
                rows.push(TreeRow::Pane {
                    session: s.id,
                    workspace: s.workspace,
                    tab: s.tab,
                    pane_label: display_name(s),
                    agent_name: s.agent_name.clone(),
                    activity: s.activity,
                    memory_bytes: s.memory_bytes,
                    is_focused: focused_session == Some(s.id),
                    mark: s.mark,
                });
            }
        }
    }

    for s in ungrouped {
        rows.push(TreeRow::Pane {
            session: s.id,
            workspace: s.workspace,
            tab: s.tab,
            pane_label: display_name(s),
            agent_name: s.agent_name.clone(),
            activity: s.activity,
            memory_bytes: s.memory_bytes,
            is_focused: focused_session == Some(s.id),
            mark: s.mark,
        });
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

/// Build the Herdr-style live Agents panel sorted by urgency (`Blocked` -> `Working` -> `Idle` -> `Done`).
pub fn build_agents_panel(
    sessions: &[SessionSummary],
    focused_session: Option<SessionId>,
    unseen_attention: &BTreeSet<SessionId>,
) -> Vec<AgentPanelEntry> {
    let mut entries: Vec<AgentPanelEntry> = sessions
        .iter()
        .map(|s| AgentPanelEntry {
            session: s.id,
            display_name: display_name(s),
            role: s.agent_role.clone(),
            provider: s.agent_provider.clone(),
            workspace: s.workspace,
            tab: s.tab,
            activity: s.activity,
            unseen: unseen_attention.contains(&s.id),
            is_focused: focused_session == Some(s.id),
            mark: s.mark,
        })
        .collect();

    // Named agents and blocked/working sessions surface to the top.
    entries.sort_by(|a, b| {
        a.activity
            .cmp(&b.activity)
            .then_with(|| b.unseen.cmp(&a.unseen))
            .then_with(|| a.session.cmp(&b.session))
    });
    entries
}
