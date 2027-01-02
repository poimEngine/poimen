//! Atomic workspace UI state persistence and dead-entity reconciliation (`14 §8`, #646).
//!
//! Stores split trees & ratios per tab, active workspace/tab, sidebar & collapse state, read-only
//! pane locks, and per-workspace `:chat` presentation (`Terminal`/`Chat`), scroll positions, and
//! unsent drafts as a versioned JSON file with `0600` permissions via temp-file + atomic rename.

use crate::layout::SessionSummary;
use crate::split::{MAX_RATIO, MIN_RATIO, PaneLayout, SplitAxis, SplitNode};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::v2::Uuid;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current on-disk schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Safety cap on persisted UI state file size (2 MiB).
const MAX_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// Unsent composer draft text + UTF-8 byte cursor position.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersistedDraft {
    pub text: String,
    pub at: usize,
}

impl PersistedDraft {
    /// Clamp `at` to a valid UTF-8 char boundary within `text`.
    pub fn clamped_cursor(&self) -> usize {
        let mut idx = self.at.min(self.text.len());
        while idx > 0 && !self.text.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }
}

/// Persisted `:chat` state for one workspace (active thread, presentation, scroll spots, drafts).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersistedChatWorkspace {
    pub workspace: String,
    pub active_thread: Option<Uuid>,
    /// `"terminal"` or `"chat"`.
    pub presentation: String,
    pub shell_hidden: bool,
    pub focused_chat: bool,
    pub spots: BTreeMap<Uuid, (usize, usize)>,
    pub drafts: BTreeMap<Uuid, PersistedDraft>,
}

/// Complete versioned TUI UI state persisted across detach/reattach (`14 §8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiPersistedState {
    pub version: u32,
    pub active_workspace: Option<WorkspaceId>,
    pub active_tab: Option<TabId>,
    pub sidebar_open: bool,
    pub collapsed_workspaces: BTreeSet<WorkspaceId>,
    pub collapsed_tabs: BTreeSet<TabId>,
    pub read_only_panes: BTreeSet<SessionId>,
    pub tab_layouts: BTreeMap<TabId, PaneLayout>,
    pub active_panes: Option<PaneLayout>,
    pub chats: Vec<PersistedChatWorkspace>,
}

impl Default for TuiPersistedState {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            active_workspace: None,
            active_tab: None,
            sidebar_open: true,
            collapsed_workspaces: BTreeSet::new(),
            collapsed_tabs: BTreeSet::new(),
            read_only_panes: BTreeSet::new(),
            tab_layouts: BTreeMap::new(),
            active_panes: None,
            chats: Vec::new(),
        }
    }
}

/// Resolve the persistence file path:
/// 1. `POIMEN_TUI_STATE_FILE` if explicitly set.
/// 2. `$XDG_STATE_HOME/poimen/tui-state.json` (or `$HOME/.local/state/poimen/tui-state.json`) when
///    running against the user's default daemon runtime directory (`14 §8`).
/// 3. `<runtime_dir>/tui-state.json` when running against an isolated custom `--runtime-dir`
///    (e.g. profiles or parallel E2E tests).
pub fn state_path_for(runtime_dir: &Path) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("POIMEN_TUI_STATE_FILE")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if poimen_daemon::default_runtime_dir().is_ok_and(|default_rt| runtime_dir == default_rt) {
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join("poimen").join("tui-state.json"));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Some(
                PathBuf::from(home)
                    .join(".local")
                    .join("state")
                    .join("poimen")
                    .join("tui-state.json"),
            );
        }
    }
    Some(runtime_dir.join("tui-state.json"))
}

impl TuiPersistedState {
    /// Reconcile saved layout and UI state against currently live daemon sessions (`06 §2.1` #8).
    /// Dead sessions collapse cleanly out of split trees without panics or orphan leaves.
    pub fn reconcile_for_live_sessions(&mut self, sessions: &[SessionSummary]) {
        let live_sessions: BTreeSet<SessionId> = sessions.iter().map(|s| s.id).collect();
        let live_workspaces: BTreeSet<WorkspaceId> =
            sessions.iter().filter_map(|s| s.workspace).collect();
        let live_tabs: BTreeSet<TabId> = sessions.iter().filter_map(|s| s.tab).collect();

        self.collapsed_workspaces
            .retain(|ws| live_workspaces.contains(ws));
        self.collapsed_tabs.retain(|t| live_tabs.contains(t));
        self.read_only_panes
            .retain(|sid| live_sessions.contains(sid));

        let mut reconciled_tabs = BTreeMap::new();
        for (tab, mut layout) in std::mem::take(&mut self.tab_layouts) {
            if !live_tabs.contains(&tab) {
                continue;
            }
            let tab_live: BTreeSet<SessionId> = sessions
                .iter()
                .filter(|s| s.tab == Some(tab))
                .map(|s| s.id)
                .collect();
            layout.retain_sessions(&tab_live);
            if layout.pane_count() > 0 {
                reconciled_tabs.insert(tab, layout);
            }
        }
        self.tab_layouts = reconciled_tabs;

        if let Some(mut panes) = self.active_panes.take() {
            panes.retain_sessions(&live_sessions);
            if panes.pane_count() > 0 {
                self.active_panes = Some(panes);
            }
        }

        if let Some(tab) = self.active_tab
            && !live_tabs.contains(&tab)
        {
            self.active_tab = None;
        }
        if let Some(ws) = self.active_workspace
            && !live_workspaces.contains(&ws)
        {
            self.active_workspace = self.active_tab.map(|t| t.workspace());
        }
    }

    pub fn to_json(&self) -> Value {
        let mut tab_map = Map::new();
        for (tab, layout) in &self.tab_layouts {
            tab_map.insert(tab.to_string(), encode_layout(layout));
        }
        let chats: Vec<Value> = self.chats.iter().map(encode_chat).collect();
        json!({
            "version": self.version,
            "active_workspace": self.active_workspace.map(|w| w.to_string()),
            "active_tab": self.active_tab.map(|t| t.to_string()),
            "sidebar_open": self.sidebar_open,
            "collapsed_workspaces": self.collapsed_workspaces.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "collapsed_tabs": self.collapsed_tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "read_only_panes": self.read_only_panes.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "tab_layouts": tab_map,
            "active_panes": self.active_panes.as_ref().map(encode_layout),
            "chats": chats,
        })
    }

    pub fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let version = obj.get("version")?.as_u64()? as u32;
        if version != SCHEMA_VERSION {
            return None;
        }
        let active_workspace = obj
            .get("active_workspace")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<WorkspaceId>().ok());
        let active_tab = obj
            .get("active_tab")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<TabId>().ok());
        let sidebar_open = obj
            .get("sidebar_open")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let collapsed_workspaces = obj
            .get("collapsed_workspaces")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<WorkspaceId>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let collapsed_tabs = obj
            .get("collapsed_tabs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<TabId>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let read_only_panes = obj
            .get("read_only_panes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<SessionId>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let mut tab_layouts = BTreeMap::new();
        if let Some(tabs) = obj.get("tab_layouts").and_then(Value::as_object) {
            for (k, v) in tabs {
                if let (Ok(tab), Some(layout)) = (k.parse::<TabId>(), decode_layout(v)) {
                    tab_layouts.insert(tab, layout);
                }
            }
        }
        let active_panes = obj.get("active_panes").and_then(decode_layout);
        let chats = obj
            .get("chats")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(decode_chat).collect())
            .unwrap_or_default();

        Some(Self {
            version,
            active_workspace,
            active_tab,
            sidebar_open,
            collapsed_workspaces,
            collapsed_tabs,
            read_only_panes,
            tab_layouts,
            active_panes,
            chats,
        })
    }
}

fn encode_node(node: &SplitNode) -> Value {
    match node {
        SplitNode::Leaf(sid) => json!({ "leaf": sid.to_string() }),
        SplitNode::Split {
            axis,
            ratio,
            first,
            second,
        } => json!({
            "axis": match axis {
                SplitAxis::Vertical => "vertical",
                SplitAxis::Horizontal => "horizontal",
            },
            "ratio": *ratio,
            "first": encode_node(first),
            "second": encode_node(second),
        }),
    }
}

fn decode_node(val: &Value, depth: usize) -> Option<SplitNode> {
    if depth > 32 {
        return None;
    }
    let obj = val.as_object()?;
    if let Some(s) = obj.get("leaf").and_then(Value::as_str) {
        return s.parse::<SessionId>().ok().map(SplitNode::Leaf);
    }
    let axis = match obj.get("axis")?.as_str()? {
        "vertical" => SplitAxis::Vertical,
        "horizontal" => SplitAxis::Horizontal,
        _ => return None,
    };
    let ratio = (obj.get("ratio")?.as_u64()? as u16).clamp(MIN_RATIO, MAX_RATIO);
    let first = decode_node(obj.get("first")?, depth + 1)?;
    let second = decode_node(obj.get("second")?, depth + 1)?;
    Some(SplitNode::Split {
        axis,
        ratio,
        first: Box::new(first),
        second: Box::new(second),
    })
}

fn encode_layout(layout: &PaneLayout) -> Value {
    json!({
        "root": layout.root().map(encode_node),
        "focused": layout.focused().map(|s| s.to_string()),
        "zoomed": layout.is_zoomed(),
    })
}

fn decode_layout(val: &Value) -> Option<PaneLayout> {
    let obj = val.as_object()?;
    let root = obj.get("root").and_then(|v| decode_node(v, 0));
    let focused = obj
        .get("focused")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<SessionId>().ok());
    let zoomed = obj.get("zoomed").and_then(Value::as_bool).unwrap_or(false);
    Some(PaneLayout::from_parts(root, focused, zoomed))
}

fn encode_chat(chat: &PersistedChatWorkspace) -> Value {
    let mut spots = Map::new();
    for (id, (item, row)) in &chat.spots {
        spots.insert(id.to_string(), json!([*item, *row]));
    }
    let mut drafts = Map::new();
    for (id, draft) in &chat.drafts {
        if !draft.text.is_empty() {
            drafts.insert(
                id.to_string(),
                json!({ "text": draft.text, "at": draft.clamped_cursor() }),
            );
        }
    }
    json!({
        "workspace": chat.workspace,
        "active_thread": chat.active_thread.map(|u| u.to_string()),
        "presentation": chat.presentation,
        "shell_hidden": chat.shell_hidden,
        "focused_chat": chat.focused_chat,
        "spots": spots,
        "drafts": drafts,
    })
}

fn decode_chat(val: &Value) -> Option<PersistedChatWorkspace> {
    let obj = val.as_object()?;
    let workspace = obj.get("workspace")?.as_str()?.to_string();
    let active_thread = obj
        .get("active_thread")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok());
    let presentation = match obj.get("presentation").and_then(Value::as_str) {
        Some("chat") => "chat".to_string(),
        _ => "terminal".to_string(),
    };
    let shell_hidden = obj
        .get("shell_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let focused_chat = obj
        .get("focused_chat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut spots = BTreeMap::new();
    if let Some(map) = obj.get("spots").and_then(Value::as_object) {
        for (k, v) in map {
            if let (Ok(id), Some(arr)) = (k.parse::<Uuid>(), v.as_array())
                && arr.len() == 2
                && let (Some(item), Some(row)) = (arr[0].as_u64(), arr[1].as_u64())
            {
                spots.insert(id, (item as usize, row as usize));
            }
        }
    }
    let mut drafts = BTreeMap::new();
    if let Some(map) = obj.get("drafts").and_then(Value::as_object) {
        for (k, v) in map {
            if let (Ok(id), Some(d)) = (k.parse::<Uuid>(), v.as_object())
                && let Some(text) = d.get("text").and_then(Value::as_str)
            {
                let at = d.get("at").and_then(Value::as_u64).unwrap_or(0) as usize;
                let draft = PersistedDraft {
                    text: text.to_string(),
                    at,
                };
                let at = draft.clamped_cursor();
                drafts.insert(
                    id,
                    PersistedDraft {
                        text: draft.text,
                        at,
                    },
                );
            }
        }
    }
    Some(PersistedChatWorkspace {
        workspace,
        active_thread,
        presentation,
        shell_hidden,
        focused_chat,
        spots,
        drafts,
    })
}

/// Atomically persist `state` to `path` with `0600` file permissions (temp file + sync + rename).
pub fn save_state_atomic(path: &Path, state: &TuiPersistedState) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to write TUI state through a symlink",
        ));
    }
    let bytes = serde_json::to_vec_pretty(&state.to_json())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tui-state.json");
    let tmp = path.with_file_name(format!(".{file_name}.{}.{nanos}.tmp", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Load persisted state from `path`, returning `None` on missing, symlinked, oversized, corrupt,
/// or incompatible-version files.
pub fn load_state(path: &Path) -> Option<TuiPersistedState> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_STATE_BYTES {
        return None;
    }
    let raw = fs::read(path).ok()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    TuiPersistedState::from_json(&val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::AgentActivity;
    use poimen_protocol::StateInfo;
    use std::os::unix::fs::PermissionsExt;

    fn session(id: u64, ws: u64, tab: u64) -> SessionSummary {
        let w = WorkspaceId::new(ws);
        let t = TabId::new(w, tab);
        SessionSummary {
            id: SessionId::new(id),
            state: StateInfo::Running,
            attached_clients: 0,
            child_pid: Some(1000 + id as u32),
            workspace: Some(w),
            tab: Some(t),
            pane_id: Some(format!("w{ws}:p{id}")),
            memory_bytes: None,
            agent_name: None,
            agent_role: None,
            agent_provider: None,
            names: Default::default(),
            mark: None,
            activity: AgentActivity::Ongoing,
        }
    }

    #[test]
    fn atomic_save_and_load_preserves_splits_ratios_drafts_spots_and_0600_mode() {
        let dir = std::env::temp_dir().join(format!("poimen-persist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("tui-state.json");

        let w1 = WorkspaceId::new(1);
        let t1 = TabId::new(w1, 1);
        let s1 = SessionId::new(1);
        let s2 = SessionId::new(2);
        let s3 = SessionId::new(3);
        let mut panes = PaneLayout::single(s1);
        panes.split_focused(SplitAxis::Vertical, s2);
        panes.resize_focused(SplitAxis::Vertical, true); // ratio changes from 50 to 45/55
        panes.split_focused(SplitAxis::Horizontal, s3);

        let thread_id = Uuid::now_v7();
        let mut spots = BTreeMap::new();
        spots.insert(thread_id, (4, 12));
        let mut drafts = BTreeMap::new();
        drafts.insert(
            thread_id,
            PersistedDraft {
                text: "Revisar envío".into(),
                at: 10,
            },
        );

        let mut saved = TuiPersistedState {
            version: SCHEMA_VERSION,
            active_workspace: Some(w1),
            active_tab: Some(t1),
            sidebar_open: false,
            collapsed_workspaces: BTreeSet::new(),
            collapsed_tabs: BTreeSet::new(),
            read_only_panes: [s2].into_iter().collect(),
            tab_layouts: [(t1, panes.clone())].into_iter().collect(),
            active_panes: Some(panes.clone()),
            chats: vec![PersistedChatWorkspace {
                workspace: "w1".into(),
                active_thread: Some(thread_id),
                presentation: "chat".into(),
                shell_hidden: false,
                focused_chat: true,
                spots,
                drafts,
            }],
        };

        save_state_atomic(&path, &saved).expect("save state");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = load_state(&path).expect("load state");
        assert_eq!(loaded, saved);

        // Reconcile when s2 died while TUI was closed: split collapses cleanly, s1 & s3 survive.
        let mut reconciled = loaded;
        reconciled.reconcile_for_live_sessions(&[session(1, 1, 1), session(3, 1, 1)]);
        let surviving = reconciled.tab_layouts.get(&t1).expect("tab t1 survives");
        assert_eq!(surviving.leaves(), vec![s1, s3]);
        assert!(reconciled.read_only_panes.is_empty());

        // Unsupported version is ignored cleanly without panicking.
        saved.version = 999;
        save_state_atomic(&path, &saved).expect("write future version");
        assert!(load_state(&path).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_and_save_reject_symlinks_and_corrupt_json() {
        let dir = std::env::temp_dir().join(format!("poimen-persist-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.json");
        let link = dir.join("link.json");
        fs::write(&target, "{not valid json").unwrap();
        assert!(load_state(&target).is_none());

        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(load_state(&link).is_none());
        assert!(save_state_atomic(&link, &TuiPersistedState::default()).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
