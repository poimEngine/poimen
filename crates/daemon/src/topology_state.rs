//! Durable persistence of workspace and tab identities plus monotonic counters (`<state_dir>/topology.json`).

use poimen_domain::topology::{MachineId, Topology, TopologyCounters, WorkspaceId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WorkspaceRecord {
    id: u64,
    tabs: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedTopology {
    pub machine_id: String,
    pub next_session: u64,
    pub next_workspace: u64,
    pub next_tab: u64,
    pub next_pane: u64,
    // Counter-only files predate the directory. Never guess which tab
    // belonged to a workspace from a global counter.
    #[serde(default)]
    workspaces: Vec<WorkspaceRecord>,
}

impl PersistedTopology {
    pub(crate) fn counters(&self) -> TopologyCounters {
        TopologyCounters {
            next_workspace: self.next_workspace.max(1),
            next_tab: self.next_tab.max(1),
            next_pane: self.next_pane.max(1),
        }
    }

    pub(crate) fn from_state(topology: &Topology, next_session: u64) -> Self {
        let counters = topology.counters();
        Self {
            machine_id: topology.machine().to_string(),
            next_session: next_session.max(1),
            next_workspace: counters.next_workspace,
            next_tab: counters.next_tab,
            next_pane: counters.next_pane,
            workspaces: topology
                .workspaces()
                .iter()
                .map(|(workspace, tabs)| WorkspaceRecord {
                    id: workspace.number(),
                    tabs: tabs.iter().map(|tab| tab.number()).collect(),
                })
                .collect(),
        }
    }

    pub(crate) fn restore(&self, topology: &mut Topology) {
        for ws in &self.workspaces {
            topology.restore_workspace(WorkspaceId::new(ws.id), &ws.tabs);
        }
    }

    fn valid(&self) -> bool {
        let mut workspaces = BTreeSet::new();
        let mut tabs = BTreeSet::new();
        self.machine_id.parse::<MachineId>().is_ok()
            && [
                self.next_session,
                self.next_workspace,
                self.next_tab,
                self.next_pane,
            ]
            .into_iter()
            .all(|n| n > 0 && n < u64::MAX)
            && self.workspaces.iter().all(|ws| {
                (1..self.next_workspace).contains(&ws.id)
                    && workspaces.insert(ws.id)
                    && ws
                        .tabs
                        .iter()
                        .all(|id| (1..self.next_tab).contains(id) && tabs.insert(*id))
            })
    }
}

pub(crate) fn topology_path(runtime_dir: &Path) -> PathBuf {
    crate::store::state_db_path(runtime_dir).with_file_name("topology.json")
}

/// Derive a stable, valid machine identifier for the local host.
pub(crate) fn default_machine_id() -> MachineId {
    if let Ok(raw) = fs::read_to_string("/etc/hostname")
        && let Some(sanitized) = sanitize_machine_slug(raw.trim())
        && let Ok(id) = MachineId::parse(&sanitized)
    {
        return id;
    }
    MachineId::local()
}

fn sanitize_machine_slug(raw: &str) -> Option<String> {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            if out.is_empty() && !ch.is_ascii_alphanumeric() {
                continue;
            }
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

pub(crate) fn load_persisted_topology(
    runtime_dir: &Path,
    owner_uid: u32,
) -> Option<PersistedTopology> {
    read_topology(&topology_path(runtime_dir), owner_uid)
}

pub(crate) fn read_topology(path: &Path, owner_uid: u32) -> Option<PersistedTopology> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != owner_uid {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let state: PersistedTopology = serde_json::from_str(&raw).ok()?;
    state.valid().then_some(state)
}

pub(crate) fn save_persisted_topology(
    runtime_dir: &Path,
    state: &PersistedTopology,
) -> io::Result<()> {
    if !state.valid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid workspace directory or counters",
        ));
    }
    let final_path = topology_path(runtime_dir);
    let tmp = final_path.with_extension("json.tmp");
    // Only the daemon holding the state writer lock can be publishing counters.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    serde_json::to_writer(&mut file, state).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &final_path)?;
    fs::File::open(final_path.parent().unwrap())?.sync_all()
}
