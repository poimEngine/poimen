//! Pin the exact local target and its contents while the user reviews a close.
use super::*;
use poimen_protocol::TopologyEntry;

#[derive(Debug, PartialEq, Eq)]
pub struct ClosePrompt {
    pub target: TopologyEntry,
    name: Option<String>,
    pub tabs: BTreeSet<TabId>,
    pub sessions: BTreeSet<SessionId>,
}

impl ClosePrompt {
    pub fn capture(state: &ViewState, workspace: WorkspaceId, tab: Option<TabId>) -> Self {
        let target = TopologyEntry { workspace, tab };
        let mut tabs = BTreeSet::new();
        let mut sessions = BTreeSet::new();
        let mut name = state.directory.get(&target).cloned().flatten();
        for entry in state.directory.keys() {
            if entry.workspace == workspace
                && let Some(id) = entry.tab
                && tab.is_none_or(|t| t == id)
            {
                tabs.insert(id);
            }
        }
        // Never derive destructive actions from filtered or collapsed rows.
        for s in &state.sessions {
            if s.workspace == Some(workspace) && (tab.is_none() || tab == s.tab) {
                tabs.extend(s.tab);
                sessions.insert(s.id);
                if name.is_none() {
                    name = if tab.is_some() {
                        s.names.tab.clone()
                    } else {
                        s.names.workspace.clone()
                    };
                }
            }
        }
        Self {
            target,
            name,
            tabs,
            sessions,
        }
    }

    pub fn render(&self, frame: &mut Frame<'_>, state: &ViewState, metrics: &mut LayoutMetrics) {
        let title = match self.target.tab {
            Some(tab) => format!(" Close tab {tab}? "),
            None => format!(" Close workspace {}? ", self.target.workspace),
        };
        let count = self.sessions.len();
        let tabs = self.tabs.len();
        let impact = match (count, tabs) {
            (0, 0) => "This workspace is empty.".into(),
            (0, 1) => "Remove 1 empty tab.".into(),
            (0, _) => format!("Remove {tabs} empty tabs."),
            _ => format!(
                "Stop {count} running session{} and remove {tabs} tab{}.",
                if count == 1 { "" } else { "s" },
                if tabs == 1 { "" } else { "s" }
            ),
        };
        let lines = vec![
            Line::from(format!(" {}", self.name.as_deref().unwrap_or_default()))
                .style(Style::default().add_modifier(Modifier::BOLD)),
            Line::from(format!(" {impact}")),
            Line::from(" Files and worktrees will be kept."),
        ];
        dialog::render(
            frame,
            state,
            metrics,
            &title,
            lines,
            &[
                ("[Enter/Esc Cancel]", HitAction::CancelClose),
                ("[y Close]", HitAction::ConfirmClose),
            ],
        );
    }
}
