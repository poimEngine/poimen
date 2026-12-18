//! Reconcile surviving holder processes after a daemon restart (see `docs/protocol/holder.md`).

use crate::holder_client::{probe_holder, to_domain_exit};
use crate::server::SessionEntry;
use crate::transport::sessions_dir;
use poimen_domain::session::{Event, Owner, Session, SessionId};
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
/// and a summary report.
pub(crate) fn reconcile_sessions(
    runtime_dir: &Path,
    owner_uid: u32,
) -> io::Result<(BTreeMap<SessionId, SessionEntry>, u64, ReconcileReport)> {
    let dir = sessions_dir(runtime_dir);
    let mut sessions = BTreeMap::new();
    let mut max_seen: u64 = 0;
    let mut report = ReconcileReport::default();

    let entries = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((sessions, 1, report)),
        Err(e) => return Err(e),
    };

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
        max_seen = max_seen.max(id.number());

        let meta_ok = is_owned_regular_or_socket(&path.join("meta.json"), owner_uid);
        let sock_ok = is_owned_regular_or_socket(&path.join("holder.sock"), owner_uid);
        if meta_ok
            && sock_ok
            && let Ok((hmeta, status)) = probe_holder(&path, id)
        {
            let mut session = Session::new(id, Owner(owner_uid));
            let _ = session.apply(Event::Started);
            if let Some(exit) = status.exit {
                let _ = session.apply(Event::ProcessExited(to_domain_exit(exit)));
            }
            sessions.insert(
                id,
                SessionEntry {
                    session,
                    dir: path,
                    child_pid: Some(hmeta.child_pid),
                },
            );
            report.adopted.push(id);
        } else {
            let _ = fs::remove_dir_all(&path);
            report.removed_stale.push(id);
        }
    }

    report.adopted.sort();
    report.removed_stale.sort();
    Ok((sessions, max_seen + 1, report))
}

/// Public helper to inspect/run reconciliation directly against a runtime directory.
pub fn reconcile(runtime_dir: &Path, owner_uid: u32) -> io::Result<ReconcileReport> {
    let (_, _, report) = reconcile_sessions(runtime_dir, owner_uid)?;
    Ok(report)
}
