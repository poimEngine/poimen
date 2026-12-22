//! Reconcile surviving holder processes after a daemon restart (see `docs/protocol/holder.md`).

use crate::holder_client::{probe_holder, to_domain_exit};
use crate::server::SessionEntry;
use crate::topology_state::{
    PersistedTopology, default_machine_id, load_persisted_topology, save_persisted_topology,
};
use crate::transport::sessions_dir;
use poimen_domain::session::{Event, Owner, Session, SessionId};
use poimen_domain::topology::{MachineId, PaneLocation, Topology};
use poimen_protocol::SessionTopology;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub adopted: Vec<SessionId>,
    pub removed_stale: Vec<SessionId>,
}

fn is_owned_regular_or_socket(path: &Path, owner_uid: u32) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.uid() == owner_uid,
        Err(_) => false,
    }
}

/// Scan `<runtime_dir>/sessions/` and adopt every verifiable live holder.
///
/// Unverifiable or stale session directories owned by `owner_uid` are removed and never cause
/// a new shell to be started. Returns the reconciled session map, the next unused session number,
/// the recovered monotonic topology registry, and a summary report.
pub(crate) fn reconcile_sessions(
    runtime_dir: &Path,
    owner_uid: u32,
) -> io::Result<(
    BTreeMap<SessionId, SessionEntry>,
    u64,
    Topology,
    ReconcileReport,
)> {
    let persisted = load_persisted_topology(runtime_dir, owner_uid);
    let machine = persisted
        .as_ref()
        .and_then(|p| p.machine_id.parse::<MachineId>().ok())
        .unwrap_or_else(default_machine_id);
    let initial_counters = persisted
        .as_ref()
        .map(PersistedTopology::counters)
        .unwrap_or_default();
    let mut next_session = persisted
        .as_ref()
        .map(|p| p.next_session.max(1))
        .unwrap_or(1);

    let mut topology = Topology::new(machine.clone(), initial_counters);
    let dir = sessions_dir(runtime_dir);
    let mut sessions = BTreeMap::new();
    let mut report = ReconcileReport::default();

    let entries = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok((sessions, next_session, topology, report));
        }
        Err(e) => return Err(e),
    };

    let mut legacy_adopted: Vec<SessionId> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != owner_uid {
            continue;
        }
        let Ok(id) = entry.file_name().to_string_lossy().parse::<SessionId>() else {
            continue;
        };
        next_session = next_session.max(id.number().saturating_add(1));

        let meta_ok = is_owned_regular_or_socket(&path.join("meta.json"), owner_uid);
        let sock_ok = is_owned_regular_or_socket(&path.join("holder.sock"), owner_uid);
        let verified = if meta_ok && sock_ok {
            match probe_holder(&path, id) {
                Ok(pair) => Some(pair),
                // A live holder from a previous build may not have a key.
                // Authentication failure is never proof that the PTY is dead.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("cannot authenticate {id}, preserving session directory: {e}"),
                    ));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::UnexpectedEof
                    ) && crate::read_meta(&path)
                        .is_ok_and(|m| still_running_after_disconnect(m.holder_pid)) =>
                {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("holder {id} unavailable, preserving its directory"),
                    ));
                }
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some((hmeta, status)) = verified {
            let mut session = Session::new(id, Owner(owner_uid));
            let _ = session.apply(Event::Started);
            if let Some(exit) = status.exit {
                let _ = session.apply(Event::ProcessExited(to_domain_exit(exit)));
            }
            let session_topo = if let Some(t) = hmeta.topology {
                topology.register_adopted(
                    PaneLocation {
                        workspace: t.workspace,
                        tab: t.tab,
                        pane: t.pane,
                    },
                    id,
                );
                Some(t)
            } else {
                legacy_adopted.push(id);
                None
            };
            sessions.insert(
                id,
                SessionEntry {
                    session,
                    dir: path,
                    reservation: crate::admission::estimate(poimen_sdk::ResourceRole::Active),
                    child_pid: Some(hmeta.child_pid),
                    holder_pid: Some(hmeta.holder_pid),
                    topology: session_topo,
                },
            );
            report.adopted.push(id);
        } else {
            let _ = fs::remove_dir_all(&path);
            report.removed_stale.push(id);
        }
    }

    // Assign monotonic topology locations to any legacy holders that lacked topology fields.
    legacy_adopted.sort();
    for id in legacy_adopted {
        if let Ok(loc) = topology.allocate_pane(None, None, id)
            && let Some(entry) = sessions.get_mut(&id)
        {
            entry.topology = Some(SessionTopology {
                machine: machine.clone(),
                workspace: loc.workspace,
                tab: loc.tab,
                pane: loc.pane,
            });
        }
    }

    if runtime_dir.is_dir() {
        let state = PersistedTopology::from_state(&machine, next_session, topology.counters());
        save_persisted_topology(runtime_dir, &state)?;
    }

    report.adopted.sort();
    report.removed_stale.sort();
    Ok((sessions, next_session, topology, report))
}

/// Public helper to inspect/run reconciliation directly against a runtime directory.
pub fn reconcile(runtime_dir: &Path, owner_uid: u32) -> io::Result<ReconcileReport> {
    let _writer = crate::Store::open(runtime_dir)?;
    let (_, _, _, report) = reconcile_sessions(runtime_dir, owner_uid)?;
    Ok(report)
}

// A freshly stopped holder can close its listener just before it exits.
// Restarting the daemon in this window must not turn a clean stop into a
// failed startup. A timeout alone still cannot justify deleting the directory.
fn still_running_after_disconnect(pid: u32) -> bool {
    for _ in 0..25 {
        if poimen_local::process_gone(pid) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    !poimen_local::process_gone(pid)
}
