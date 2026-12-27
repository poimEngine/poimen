//! Stable, non-reused workspace, tab and pane topology identifiers and caller context.

use crate::session::SessionId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

/// Current version string exported in `POIMEN_ENV`.
pub const POIMEN_ENV_VERSION: &str = "1";

/// Exact environment variables owned and injected by Poimen into every managed PTY.
pub const POIMEN_ENV_VARS: [&str; 6] = [
    "POIMEN_ENV",
    "POIMEN_MACHINE_ID",
    "POIMEN_WORKSPACE_ID",
    "POIMEN_TAB_ID",
    "POIMEN_PANE_ID",
    "POIMEN_SOCKET",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseTopologyIdError(pub String);

impl fmt::Display for ParseTopologyIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid topology identifier {:?}", self.0)
    }
}

impl std::error::Error for ParseTopologyIdError {}

fn parse_positive_decimal(raw: &str, full: &str) -> Result<u64, ParseTopologyIdError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) || raw.starts_with('0') {
        return Err(ParseTopologyIdError(full.to_owned()));
    }
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| ParseTopologyIdError(full.to_owned()))
}

/// Stable identifier of the machine hosting a daemon (e.g. `local` or a sanitized host slug).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MachineId(String);

impl MachineId {
    pub fn local() -> Self {
        Self("local".to_string())
    }

    pub fn parse(raw: &str) -> Result<Self, ParseTopologyIdError> {
        if raw.is_empty() || raw.len() > 64 {
            return Err(ParseTopologyIdError(raw.to_owned()));
        }
        let mut bytes = raw.bytes();
        let first = bytes.next().unwrap();
        if !first.is_ascii_alphanumeric() {
            return Err(ParseTopologyIdError(raw.to_owned()));
        }
        if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
            return Err(ParseTopologyIdError(raw.to_owned()));
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MachineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for MachineId {
    type Err = ParseTopologyIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Opaque, never-reused workspace identifier (`w<n>`, starting at `w1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(u64);

impl WorkspaceId {
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "w{}", self.0)
    }
}

impl FromStr for WorkspaceId {
    type Err = ParseTopologyIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s
            .strip_prefix('w')
            .ok_or_else(|| ParseTopologyIdError(s.to_owned()))?;
        Ok(Self(parse_positive_decimal(digits, s)?))
    }
}

/// Opaque, never-reused tab identifier scoped to a workspace (`w<w>:t<t>`, e.g. `w1:t1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId {
    workspace: WorkspaceId,
    number: u64,
}

impl TabId {
    pub const fn new(workspace: WorkspaceId, number: u64) -> Self {
        Self { workspace, number }
    }

    pub const fn workspace(self) -> WorkspaceId {
        self.workspace
    }

    pub const fn number(self) -> u64 {
        self.number
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:t{}", self.workspace, self.number)
    }
}

impl FromStr for TabId {
    type Err = ParseTopologyIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ws_raw, tab_raw) = s
            .split_once(':')
            .ok_or_else(|| ParseTopologyIdError(s.to_owned()))?;
        let workspace: WorkspaceId = ws_raw
            .parse()
            .map_err(|_| ParseTopologyIdError(s.to_owned()))?;
        let digits = tab_raw
            .strip_prefix('t')
            .ok_or_else(|| ParseTopologyIdError(s.to_owned()))?;
        let number = parse_positive_decimal(digits, s)?;
        Ok(Self { workspace, number })
    }
}

/// Opaque, never-reused pane identifier scoped to a workspace (`w<w>:p<p>`, e.g. `w1:p1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneId {
    workspace: WorkspaceId,
    number: u64,
}

impl PaneId {
    pub const fn new(workspace: WorkspaceId, number: u64) -> Self {
        Self { workspace, number }
    }

    pub const fn workspace(self) -> WorkspaceId {
        self.workspace
    }

    pub const fn number(self) -> u64 {
        self.number
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:p{}", self.workspace, self.number)
    }
}

impl FromStr for PaneId {
    type Err = ParseTopologyIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ws_raw, pane_raw) = s
            .split_once(':')
            .ok_or_else(|| ParseTopologyIdError(s.to_owned()))?;
        let workspace: WorkspaceId = ws_raw
            .parse()
            .map_err(|_| ParseTopologyIdError(s.to_owned()))?;
        let digits = pane_raw
            .strip_prefix('p')
            .ok_or_else(|| ParseTopologyIdError(s.to_owned()))?;
        let number = parse_positive_decimal(digits, s)?;
        Ok(Self { workspace, number })
    }
}

/// Complete topology address of one managed pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneLocation {
    pub workspace: WorkspaceId,
    pub tab: TabId,
    pub pane: PaneId,
}

/// Caller context injected into a managed PTY as `POIMEN_*` environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneContext {
    pub env_version: String,
    pub machine: MachineId,
    pub workspace: WorkspaceId,
    pub tab: TabId,
    pub pane: PaneId,
    pub socket: String,
}

impl PaneContext {
    pub fn new(
        machine: MachineId,
        workspace: WorkspaceId,
        tab: TabId,
        pane: PaneId,
        socket: impl Into<String>,
    ) -> Self {
        Self {
            env_version: POIMEN_ENV_VERSION.to_string(),
            machine,
            workspace,
            tab,
            pane,
            socket: socket.into(),
        }
    }

    pub fn location(&self) -> PaneLocation {
        PaneLocation {
            workspace: self.workspace,
            tab: self.tab,
            pane: self.pane,
        }
    }

    pub fn to_env_pairs(&self) -> [(&'static str, String); 6] {
        [
            ("POIMEN_ENV", self.env_version.clone()),
            ("POIMEN_MACHINE_ID", self.machine.to_string()),
            ("POIMEN_WORKSPACE_ID", self.workspace.to_string()),
            ("POIMEN_TAB_ID", self.tab.to_string()),
            ("POIMEN_PANE_ID", self.pane.to_string()),
            ("POIMEN_SOCKET", self.socket.clone()),
        ]
    }
}

/// Monotonic counters that guarantee workspace, tab and pane IDs are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopologyCounters {
    pub next_workspace: u64,
    pub next_tab: u64,
    pub next_pane: u64,
}

impl Default for TopologyCounters {
    fn default() -> Self {
        Self {
            next_workspace: 1,
            next_tab: 1,
            next_pane: 1,
        }
    }
}

impl TopologyCounters {
    pub fn advance_past(&mut self, loc: PaneLocation) {
        self.next_workspace = self
            .next_workspace
            .max(loc.workspace.number().saturating_add(1));
        self.next_tab = self.next_tab.max(loc.tab.number().saturating_add(1));
        self.next_pane = self.next_pane.max(loc.pane.number().saturating_add(1));
    }

    pub fn merge_max(&mut self, other: Self) {
        self.next_workspace = self.next_workspace.max(other.next_workspace).max(1);
        self.next_tab = self.next_tab.max(other.next_tab).max(1);
        self.next_pane = self.next_pane.max(other.next_pane).max(1);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyError {
    UnknownWorkspace(WorkspaceId),
    UnknownTab(TabId),
    WorkspaceTabMismatch { workspace: WorkspaceId, tab: TabId },
}

impl fmt::Display for TopologyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownWorkspace(w) => write!(f, "unknown workspace {w}"),
            Self::UnknownTab(t) => write!(f, "unknown tab {t}"),
            Self::WorkspaceTabMismatch { workspace, tab } => {
                write!(f, "tab {tab} does not belong to workspace {workspace}")
            }
        }
    }
}

impl std::error::Error for TopologyError {}

/// Pure in-memory topology registry owned by the daemon.
#[derive(Debug, Clone)]
pub struct Topology {
    machine: MachineId,
    counters: TopologyCounters,
    workspaces: BTreeMap<WorkspaceId, BTreeSet<TabId>>,
    tab_panes: BTreeMap<TabId, BTreeSet<PaneId>>,
    pane_locations: BTreeMap<PaneId, PaneLocation>,
    pane_to_session: BTreeMap<PaneId, SessionId>,
    session_to_pane: BTreeMap<SessionId, PaneId>,
}

impl Topology {
    pub fn new(machine: MachineId, counters: TopologyCounters) -> Self {
        let mut c = TopologyCounters::default();
        c.merge_max(counters);
        Self {
            machine,
            counters: c,
            workspaces: BTreeMap::new(),
            tab_panes: BTreeMap::new(),
            pane_locations: BTreeMap::new(),
            pane_to_session: BTreeMap::new(),
            session_to_pane: BTreeMap::new(),
        }
    }

    pub fn machine(&self) -> &MachineId {
        &self.machine
    }

    pub fn counters(&self) -> TopologyCounters {
        self.counters
    }

    /// Targets are independent of their live pane bindings.
    pub fn workspaces(&self) -> &BTreeMap<WorkspaceId, BTreeSet<TabId>> {
        &self.workspaces
    }

    /// Restore a validated directory before adopting any surviving PTYs.
    pub fn restore_workspace(&mut self, workspace: WorkspaceId, numbers: &[u64]) {
        self.counters.next_workspace = self
            .counters
            .next_workspace
            .max(workspace.number().saturating_add(1));
        let tabs = self.workspaces.entry(workspace).or_default();
        for &number in numbers {
            let id = TabId::new(workspace, number);
            self.counters.next_tab = self.counters.next_tab.max(number.saturating_add(1));
            tabs.insert(id);
            self.tab_panes.entry(id).or_default();
        }
    }

    /// Retire empty targets without recycling IDs. Closing a tab preserves its workspace.
    pub fn close_empty(&mut self, workspace: WorkspaceId, tab: Option<TabId>) -> bool {
        let Some(tabs) = self.workspaces.get_mut(&workspace) else {
            return false;
        };
        let empty = |id: &TabId| self.tab_panes.get(id).is_some_and(BTreeSet::is_empty);
        if let Some(id) = tab {
            if !empty(&id) || !tabs.remove(&id) {
                return false;
            }
            self.tab_panes.remove(&id);
        } else {
            if !tabs.iter().all(empty) {
                return false;
            }
            for id in tabs.iter() {
                self.tab_panes.remove(id);
            }
            self.workspaces.remove(&workspace);
        }
        true
    }

    /// Undo only the empty targets added during the failed save. Keep the
    /// high watermarks so an ambiguous disk write cannot recycle an ID.
    pub fn discard_unpublished(&mut self, before: TopologyCounters) {
        self.tab_panes
            .retain(|tab, panes| tab.number() < before.next_tab || !panes.is_empty());
        self.workspaces.retain(|ws, tabs| {
            tabs.retain(|tab| self.tab_panes.contains_key(tab));
            ws.number() < before.next_workspace || !tabs.is_empty()
        });
    }

    pub fn allocate_workspace(&mut self) -> WorkspaceId {
        let id = WorkspaceId::new(self.counters.next_workspace);
        self.counters.next_workspace += 1;
        self.workspaces.entry(id).or_default();
        id
    }

    pub fn allocate_tab(&mut self, workspace: WorkspaceId) -> Result<TabId, TopologyError> {
        let tabs = self
            .workspaces
            .get_mut(&workspace)
            .ok_or(TopologyError::UnknownWorkspace(workspace))?;
        let id = TabId::new(workspace, self.counters.next_tab);
        self.counters.next_tab += 1;
        tabs.insert(id);
        self.tab_panes.entry(id).or_default();
        Ok(id)
    }

    /// Ensure at least one workspace and tab exist, returning the default `(workspace, tab)`.
    pub fn ensure_default_target(&mut self) -> (WorkspaceId, TabId) {
        if let Some((&ws, tabs)) = self.workspaces.iter().next()
            && let Some(&tab) = tabs.iter().next()
        {
            return (ws, tab);
        }
        let ws = if let Some(&existing) = self.workspaces.keys().next() {
            existing
        } else {
            self.allocate_workspace()
        };
        let tab = self
            .allocate_tab(ws)
            .expect("workspace was just ensured to exist");
        (ws, tab)
    }

    /// Allocate a fresh never-reused pane bound to `session`.
    pub fn allocate_pane(
        &mut self,
        workspace: Option<WorkspaceId>,
        tab: Option<TabId>,
        session: SessionId,
    ) -> Result<PaneLocation, TopologyError> {
        let (ws, target_tab) = match (workspace, tab) {
            (Some(w), Some(t)) => {
                if t.workspace() != w {
                    return Err(TopologyError::WorkspaceTabMismatch {
                        workspace: w,
                        tab: t,
                    });
                }
                if !self.workspaces.contains_key(&w) {
                    return Err(TopologyError::UnknownWorkspace(w));
                }
                if !self.tab_panes.contains_key(&t) {
                    return Err(TopologyError::UnknownTab(t));
                }
                (w, t)
            }
            (None, Some(t)) => {
                if !self.tab_panes.contains_key(&t) {
                    return Err(TopologyError::UnknownTab(t));
                }
                (t.workspace(), t)
            }
            (Some(w), None) => {
                let tabs = self
                    .workspaces
                    .get(&w)
                    .ok_or(TopologyError::UnknownWorkspace(w))?;
                let t = if let Some(&first) = tabs.iter().next() {
                    first
                } else {
                    self.allocate_tab(w)?
                };
                (w, t)
            }
            (None, None) => self.ensure_default_target(),
        };

        let pane = PaneId::new(ws, self.counters.next_pane);
        self.counters.next_pane += 1;
        let loc = PaneLocation {
            workspace: ws,
            tab: target_tab,
            pane,
        };
        self.tab_panes.entry(target_tab).or_default().insert(pane);
        self.pane_locations.insert(pane, loc);
        self.pane_to_session.insert(pane, session);
        self.session_to_pane.insert(session, pane);
        Ok(loc)
    }

    /// Record an adopted surviving holder during daemon startup reconciliation.
    pub fn register_adopted(&mut self, loc: PaneLocation, session: SessionId) {
        self.counters.advance_past(loc);
        self.workspaces
            .entry(loc.workspace)
            .or_default()
            .insert(loc.tab);
        self.tab_panes.entry(loc.tab).or_default().insert(loc.pane);
        self.pane_locations.insert(loc.pane, loc);
        self.pane_to_session.insert(loc.pane, session);
        self.session_to_pane.insert(session, loc.pane);
    }

    /// Remove a closed pane's live bindings without ever decrementing or reusing its ID.
    pub fn close_pane(&mut self, pane: PaneId) -> Option<SessionId> {
        let loc = self.pane_locations.remove(&pane)?;
        if let Some(panes) = self.tab_panes.get_mut(&loc.tab) {
            panes.remove(&pane);
        }
        let session = self.pane_to_session.remove(&pane);
        if let Some(s) = session {
            self.session_to_pane.remove(&s);
        }
        session
    }

    pub fn location_for_session(&self, session: SessionId) -> Option<PaneLocation> {
        let pane = self.session_to_pane.get(&session)?;
        self.pane_locations.get(pane).copied()
    }

    pub fn session_for_pane(&self, pane: PaneId) -> Option<SessionId> {
        self.pane_to_session.get(&pane).copied()
    }
}
