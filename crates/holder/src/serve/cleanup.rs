//! Serialize explicit cleanup with the normal PTY reaper. Never send another
//! signal based on an old PID list. A retry observes the same stop attempt.
use super::{Shared, exit_info, lock, record_exit};
use crate::process_scope::CleanupOutcome;
use poimen_local::cleanup::Receipt;
use poimen_protocol::ExitInfo;
use poimen_protocol::holder::HolderResponseBody;
use std::io;
use std::path::Path;
use std::time::Duration;

#[derive(Default)]
pub(super) struct Stop {
    last: Option<Receipt>,
}

impl Stop {
    pub(super) fn started(&self) -> bool {
        self.last.is_some()
    }

    fn has_exit(&self) -> bool {
        self.last.as_ref().is_some_and(|r| r.exit.is_some())
    }

    fn begin(&mut self, child_pid: u32, outcome: CleanupOutcome, exit: Option<ExitInfo>) {
        self.last = Some(Receipt {
            session: outcome.session.to_string(),
            holder_pid: std::process::id(),
            child_pid,
            revision: 1,
            capability: outcome.capability,
            reaped_pids: outcome.reaped_pids,
            surviving_pids: outcome.surviving_pids,
            reclaimed_bytes: outcome.reclaimed_bytes,
            note: outcome.note,
            exit,
        });
    }

    // Only deltas are reported on a new observation. Repeating an unchanged
    // partial result must not count the same processes or memory twice.
    fn observe(&mut self, exit: Option<ExitInfo>, mut live: Vec<u32>, gone: impl Fn(u32) -> bool) {
        let Some(last) = &mut self.last else { return };
        if last.complete() {
            return;
        }
        let exit = last.exit.or(exit);
        for &pid in &last.surviving_pids {
            if !gone(pid) {
                live.push(pid);
            }
        }
        live.sort_unstable();
        live.dedup();
        if live == last.surviving_pids && exit == last.exit {
            return;
        }
        last.reaped_pids = last
            .surviving_pids
            .iter()
            .copied()
            .filter(|pid| live.binary_search(pid).is_err())
            .collect();
        last.surviving_pids = live;
        last.reclaimed_bytes = None;
        last.exit = exit;
        last.revision += 1;
    }

    fn confirm(&self, dir: &Path) -> io::Result<ExitInfo> {
        let last = self.last.as_ref().expect("stop initialized");
        last.publish(dir)?;
        if let Some(exit) = last.exit
            && last.surviving_pids.is_empty()
        {
            return Ok(exit);
        }
        Err(io::Error::other(format!(
            "cleanup incomplete (survivors={}, child_exit={}); retry stop",
            last.surviving_pids.len(),
            last.exit.is_some()
        )))
    }
}

pub(super) fn terminate(shared: &Shared) -> HolderResponseBody {
    let mut stop = lock(&shared.cleanup);
    if !stop.started() {
        // The normal reaper may have won the race during the linger period.
        if lock(&shared.state).exit.is_some() {
            // Background descendants (e.g. `nohup ... &` from a worktree script) may outlive the
            // direct PTY child inside this session's cgroup or POSIX session/process group.
            shared.scope.cleanup_after_exit(Duration::from_secs(2));
            if shared.frames.is_some() {
                return HolderResponseBody::Done;
            }
            return super::error(
                poimen_protocol::ErrorCode::InvalidState,
                "child already exited",
            );
        }
        let (outcome, exit) = shared.scope.cleanup(&shared.pty, Duration::from_secs(2));
        stop.begin(shared.child_pid, outcome, exit.map(exit_info));
    } else {
        shared.scope.retry_kill_cgroup();
        let exit = {
            let mut pty = lock(&shared.pty);
            if !stop.has_exit() {
                let _ = pty.kill();
            }
            pty.try_wait().ok().flatten().map(exit_info)
        };
        stop.observe(
            exit,
            shared.scope.attributable_pids(),
            poimen_local::process_gone,
        );
    }
    match stop.confirm(&shared.dir) {
        Ok(exit) => {
            // An explicit stop kills the session; there is no natural end of output to report.
            record_exit(shared, exit, None);
            HolderResponseBody::Done
        }
        Err(e) => super::error(poimen_protocol::ErrorCode::Internal, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_domain::session::SessionId;
    use poimen_protocol::holder::HolderCleanupCapability;
    use std::fs;

    #[test]
    fn child_exit_with_survivor_holds_ack_until_reconciled() {
        let dir = std::env::temp_dir().join(format!("poimen-receipt-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut stop = Stop::default();
        stop.begin(
            40,
            CleanupOutcome {
                session: SessionId::new(1),
                capability: HolderCleanupCapability::ProcessGroupLimited {
                    reason: "test".into(),
                },
                reaped_pids: vec![40],
                surviving_pids: vec![41],
                reclaimed_bytes: Some(4096),
                note: None,
            },
            Some(ExitInfo::Signal(9)),
        );
        let read = || {
            poimen_local::cleanup::read(&dir, "s1", std::process::id(), 40)
                .unwrap()
                .unwrap()
        };
        assert!(
            stop.confirm(&dir)
                .unwrap_err()
                .to_string()
                .contains("cleanup incomplete")
        );
        assert_eq!(read().surviving_pids, [41]);
        stop.observe(None, vec![], |_| false);
        assert!(stop.confirm(&dir).is_err());
        assert_eq!(read().revision, 1);
        stop.observe(None, vec![], |_| true);
        assert_eq!(stop.confirm(&dir).unwrap(), ExitInfo::Signal(9));
        assert_eq!(read().revision, 2);
        assert_eq!(read().reaped_pids, [41]);
        assert_eq!(read().reclaimed_bytes, None);
        assert!(poimen_local::cleanup::read(&dir, "s2", std::process::id(), 40).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
