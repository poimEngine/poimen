//! Durable persistence of monotonic daemon topology counters (`<state_dir>/topology.json`).

use poimen_domain::topology::{MachineId, TopologyCounters};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedTopology {
    pub machine_id: String,
    pub next_session: u64,
    pub next_workspace: u64,
    pub next_tab: u64,
    pub next_pane: u64,
}

impl PersistedTopology {
    pub(crate) fn counters(&self) -> TopologyCounters {
        TopologyCounters {
            next_workspace: self.next_workspace.max(1),
            next_tab: self.next_tab.max(1),
            next_pane: self.next_pane.max(1),
        }
    }

    pub(crate) fn from_state(
        machine: &MachineId,
        next_session: u64,
        counters: TopologyCounters,
    ) -> Self {
        Self {
            machine_id: machine.to_string(),
            next_session: next_session.max(1),
            next_workspace: counters.next_workspace.max(1),
            next_tab: counters.next_tab.max(1),
            next_pane: counters.next_pane.max(1),
        }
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
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(PersistedTopology {
        machine_id: val.get("machine_id")?.as_str()?.to_string(),
        next_session: val.get("next_session")?.as_u64()?,
        next_workspace: val.get("next_workspace")?.as_u64()?,
        next_tab: val.get("next_tab")?.as_u64()?,
        next_pane: val.get("next_pane")?.as_u64()?,
    })
}

pub(crate) fn save_persisted_topology(
    runtime_dir: &Path,
    state: &PersistedTopology,
) -> io::Result<()> {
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
    let val = serde_json::json!({
        "machine_id": state.machine_id,
        "next_session": state.next_session,
        "next_workspace": state.next_workspace,
        "next_tab": state.next_tab,
        "next_pane": state.next_pane,
    });
    let body = serde_json::to_string_pretty(&val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    file.write_all(body.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &final_path)?;
    fs::File::open(final_path.parent().unwrap())?.sync_all()
}
