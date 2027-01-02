//! Reconcile surviving holder processes after a daemon restart (see `docs/protocol/holder.md`).

use crate::Store;
use crate::holder_client::probe_with_timeout;
use crate::holder_client::{probe_holder, to_domain_exit};
use crate::server::SessionEntry;
use crate::store::attempts::Process;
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

fn restore_binding(topology: &mut Topology, session: &Session, t: &SessionTopology) {
    // An exited holder can outlive a deliberately closed directory entry.
    if session.state().is_final()
        && !topology
            .workspaces()
            .get(&t.workspace)
            .is_some_and(|tabs| tabs.contains(&t.tab))
    {
        return;
    }
    topology.register_adopted(
        PaneLocation {
            workspace: t.workspace,
            tab: t.tab,
            pane: t.pane,
        },
        session.id(),
    );
}

/// Scan `<runtime_dir>/sessions/` and adopt every verifiable live holder.
///
/// Live but unverifiable attempts keep their directory and reservation. Recovery never causes
/// a new shell to be started. Returns the reconciled session map, the next unused session number,
/// the recovered monotonic topology registry, and a summary report.
pub(crate) fn reconcile_sessions(
    runtime_dir: &Path,
    owner_uid: u32,
    store: &Store,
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
    if let Some(state) = &persisted {
        state.restore(&mut topology);
    }
    let dir = sessions_dir(runtime_dir);
    let mut sessions = BTreeMap::new();
    let mut report = ReconcileReport::default();

    store.expire_queue()?;
    // The durable intent may precede creation of the directory itself.
    // Always recover these first, even after losing the runtime directory.
    for attempt in store.attempts()? {
        let id = attempt.session;
        next_session = next_session.max(id.number().saturating_add(1));
        let path = dir.join(id.to_string());
        let Some(holder) = attempt.holder.filter(|process| {
            !process.gone() || !crate::cleanup::may_retire(&path, id, process.pid, attempt.child)
        }) else {
            // With no binding the private launch gate was never opened.
            store.release(attempt.uid, None)?;
            continue;
        };
        let t = attempt.topology;
        let mut session = Session::new(id, Owner(owner_uid));
        let mut child_pid = None;
        let mut child_birth = None;
        let mut drain = None;
        if is_owned_regular_or_socket(&path, owner_uid)
            && is_owned_regular_or_socket(&path.join("meta.json"), owner_uid)
            && is_owned_regular_or_socket(&path.join("holder.sock"), owner_uid)
            && let Ok((meta, status)) =
                probe_with_timeout(&path, id, std::time::Duration::from_millis(250))
            && holder.verify(meta.holder_pid).is_ok()
            && attempt.child.is_none_or(|pid| pid == meta.child_pid)
            && meta.topology.as_ref().is_none_or(|reported| reported == &t)
        {
            store.confirm(attempt.uid, &holder, meta.child_pid)?;
            session.apply(Event::Started).expect("starting");
            child_pid = Some(meta.child_pid);
            child_birth = poimen_local::process_birth(meta.child_pid).ok();
            if crate::cleanup::pending(&path, id, holder.pid, meta.child_pid) {
                let _ = session.apply(Event::TerminateRequested);
            } else if let Some(exit) = status.exit {
                let _ = session.apply(Event::ProcessExited(to_domain_exit(exit)));
                drain = status.drain;
                store.release(attempt.uid, None)?;
            }
            report.adopted.push(id);
        } else if let Some(child) = attempt.child
            && holder.gone()
            && !crate::cleanup::may_retire(&path, id, holder.pid, Some(child))
        {
            child_pid = Some(child);
            child_birth = poimen_local::process_birth(child).ok();
            let _ = session.apply(Event::Started);
            let _ = session.apply(Event::TerminateRequested);
        }
        restore_binding(&mut topology, &session, &t);
        sessions.insert(
            id,
            SessionEntry {
                session,
                dir: path,
                reservation: attempt.reservation,
                attempt: Some(attempt.uid),
                child_pid,
                child_birth,
                holder: Some(holder),
                topology: Some(t),
                seen_at_ms: None,
                drain,
                activity: None,
            },
        );
    }

    let entries = match fs::read_dir(&dir) {
        Ok(rd) => Some(rd),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut legacy_adopted: Vec<SessionId> = Vec::new();
    for entry in entries.into_iter().flatten().flatten() {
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

        if sessions.contains_key(&id) {
            continue;
        }
        if store.released(id)? {
            // A late directory or a reused numeric PID cannot reopen a closed attempt.
            if safe_to_remove(&path) {
                fs::remove_dir_all(&path)?;
                report.removed_stale.push(id);
            }
            continue;
        }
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
            let mut drain = None;
            if crate::cleanup::pending(&path, id, hmeta.holder_pid, hmeta.child_pid) {
                let _ = session.apply(Event::TerminateRequested);
            } else if let Some(exit) = status.exit {
                let _ = session.apply(Event::ProcessExited(to_domain_exit(exit)));
                drain = status.drain;
            }
            let session_topo = if let Some(t) = hmeta.topology {
                restore_binding(&mut topology, &session, &t);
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
                    child_birth: poimen_local::process_birth(hmeta.child_pid).ok(),
                    attempt: None,
                    holder: Some(Process {
                        pid: hmeta.holder_pid,
                        birth: poimen_local::process_birth(hmeta.holder_pid)?,
                    }),
                    topology: session_topo,
                    seen_at_ms: None,
                    drain,
                    activity: status.activity,
                },
            );
            report.adopted.push(id);
        } else if safe_to_remove(&path) {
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
        let state = PersistedTopology::from_state(&topology, next_session);
        save_persisted_topology(runtime_dir, &state)?;
    }

    report.adopted.sort();
    report.removed_stale.sort();
    Ok((sessions, next_session, topology, report))
}

/// Public helper to inspect/run reconciliation directly against a runtime directory.
pub fn reconcile(runtime_dir: &Path, owner_uid: u32) -> io::Result<ReconcileReport> {
    let writer = crate::Store::open(runtime_dir)?;
    let (_, _, _, report) = reconcile_sessions(runtime_dir, owner_uid, &writer)?;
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

fn safe_to_remove(path: &Path) -> bool {
    if crate::read_meta(path).is_ok_and(|m| !poimen_local::process_gone(m.holder_pid)) {
        return false;
    }
    match std::os::unix::net::UnixStream::connect(path.join("holder.sock")) {
        Err(e) => matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
        Ok(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exited_holder_does_not_reopen_a_closed_workspace() {
        let machine = MachineId::local();
        let mut topology = Topology::new(machine.clone(), Default::default());
        let id = SessionId::new(1);
        let loc = topology.allocate_pane(None, None, id).unwrap();
        let t = SessionTopology {
            machine,
            workspace: loc.workspace,
            tab: loc.tab,
            pane: loc.pane,
        };
        topology.close_pane(loc.pane);
        assert!(topology.close_empty(loc.workspace, None));
        let mut session = Session::new(id, Owner(42));
        session.apply(Event::Started).unwrap();
        let live = session.clone();
        session
            .apply(Event::ProcessExited(
                poimen_domain::session::ExitStatus::Code(0),
            ))
            .unwrap();
        restore_binding(&mut topology, &session, &t);
        assert!(topology.workspaces().is_empty());
        restore_binding(&mut topology, &live, &t);
        assert_eq!(topology.location_for_session(id), Some(loc));
    }
}
