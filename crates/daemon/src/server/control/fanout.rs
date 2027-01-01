//! One task given to several agents (#628). These handlers check and record;
//! the controller in `server/fanout.rs` provisions, follows and runs checks.
//! See `docs/architecture/fanout.md`.
use super::threads::{level, limits, resolve_account};
use super::*;
use crate::store::fanouts::{FanoutRow, NewFanout};
use poimen_protocol::v2::fanout::{
    AttemptInfo, AttemptSpec, AttemptState, FanoutInfo, FanoutState,
};
use poimen_protocol::v2::threads::ThreadInfo;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_TASK: usize = 64 * 1024;
const MAX_CHECK_ARGS: usize = 128;

/// What the record says. File, line and usage counts come later (Task 5).
fn info(row: FanoutRow) -> FanoutInfo {
    FanoutInfo {
        fanout: row.fanout,
        workspace: row.workspace,
        base_rev: row.base_rev,
        base_branch: row.base_branch,
        task: row.task,
        checks: row.checks,
        state: row.state,
        winner: row.winner,
        pull_request: row.pull_request,
        created_ms: row.created_ms,
        attempts: row
            .attempts
            .into_iter()
            .map(|a| AttemptInfo {
                index: a.index,
                spec: a.spec,
                thread: a.thread,
                worktree: a.worktree,
                branch: a.branch,
                state: a.state,
                reason: a.reason,
                checks: a.checks,
                checks_exit: a.checks_exit,
                checks_ms: a.checks_ms,
                started_ms: a.started_ms,
                finished_ms: a.finished_ms,
                files: None,
                added: None,
                removed: None,
                tokens: None,
                cost_micros: None,
            })
            .collect(),
    }
}

/// Git's trimmed output in `dir`, or `None` when it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

/// The repository top level, its branch and the full SHA of its `HEAD`.
fn base(cwd: &git::GitPath) -> Outcome<(String, String, String)> {
    let cwd = PathBuf::from(std::ffi::OsString::from_vec(
        cwd.bytes().ok_or("invalid_request")?,
    ));
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("invalid_request");
    }
    let top = git(&cwd, &["rev-parse", "--show-toplevel"]).ok_or("not_a_repository")?;
    let top_dir = Path::new(&top);
    let rev = git(top_dir, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .ok_or("fanout_base_unborn")?;
    let branch =
        git(top_dir, &["symbolic-ref", "-q", "--short", "HEAD"]).ok_or("fanout_base_detached")?;
    let status = git(top_dir, &["status", "--porcelain"]).ok_or("git_failed")?;
    if !status.is_empty() {
        return Err("fanout_base_dirty");
    }
    Ok((top, rev, branch))
}

impl Session<'_> {
    /// Every check runs before anything is created.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn fanout_start(
        &self,
        deadline: u64,
        workspace: &str,
        request: Uuid,
        cwd: &git::GitPath,
        task: &str,
        attempts: Vec<AttemptSpec>,
        checks: Vec<String>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        self.thread_operator()?;
        if let Some(row) = lock(&self.shared.store)
            .fanout(request)
            .map_err(|_| "internal")?
        {
            return Ok(Reply::Fanout {
                fanout: Box::new(info(row)),
            });
        }
        // It is also the fan-out's uid, and its time is in the attempts' ids.
        if request.get_version_num() != 7 {
            return Err("invalid_request");
        }
        if !(2..=8).contains(&attempts.len()) {
            return Err("fanout_attempts");
        }
        if task.trim().is_empty() || task.len() > MAX_TASK {
            return Err("invalid_request");
        }
        // Each attempt gets it as its first message.
        crate::server::conversation::check_text(task)?;
        if !checks.is_empty()
            && (checks.len() > MAX_CHECK_ARGS
                || checks[0].trim().is_empty()
                || checks.iter().any(|a| a.contains('\0')))
        {
            return Err("invalid_request");
        }
        let (base_cwd, base_rev, base_branch) = base(cwd)?;
        let uid = self.shared.cfg.owner_uid;
        for spec in &attempts {
            let limits = limits(uid, spec.role.as_deref(), Path::new(&base_cwd))?;
            let vendor = limits.config.vendors.get(&spec.vendor);
            let vendor = vendor.filter(|v| !v.disabled).ok_or("unknown_vendor")?;
            vendor.mode(spec.mode.map(level), limits.ceiling)?;
            spec.account.as_deref().map(resolve_account).transpose()?;
        }
        check(deadline)?;
        let new = NewFanout {
            uid: request,
            workspace: workspace.to_owned(),
            base_cwd,
            base_rev,
            base_branch,
            task: task.to_owned(),
            checks,
            attempts,
        };
        let store = lock(&self.shared.store);
        store.create_fanout(&new).map_err(|_| "internal")?;
        let row = store.fanout(request).map_err(|_| "internal")?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::Fanout {
            fanout: Box::new(info(row.ok_or("internal")?)),
        })
    }

    pub(super) fn fanout_get(&self, fanout: Uuid) -> Outcome<Reply> {
        self.thread_operator()?;
        let read = || lock(&self.shared.store).fanout(fanout);
        let mut row = read().map_err(|_| "internal")?.ok_or("not_found")?;
        if crate::server::fanout::reopen(self.shared, &row) {
            row = read().map_err(|_| "internal")?.ok_or("not_found")?;
        }
        Ok(Reply::Fanout {
            fanout: Box::new(info(row)),
        })
    }

    pub(super) fn fanout_list(&self, workspace: Option<&str>) -> Outcome<Reply> {
        self.thread_operator()?;
        let read = || lock(&self.shared.store).fanouts(workspace);
        let mut rows = read().map_err(|_| "internal")?;
        let mut reopened = false;
        for row in &rows {
            reopened |= crate::server::fanout::reopen(self.shared, row);
        }
        if reopened {
            rows = read().map_err(|_| "internal")?;
        }
        let fanouts = rows.into_iter().map(info);
        Ok(Reply::Fanouts {
            fanouts: fanouts.collect(),
        })
    }

    /// Interrupt what still runs. Worktrees and threads are kept.
    pub(super) fn fanout_cancel(&self, deadline: u64, fanout: Uuid) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        // The controller sends nothing new while this holds it.
        let _drive = lock(&crate::server::fanout::DRIVE);
        let row = lock(&self.shared.store).fanout(fanout);
        let row = row.map_err(|_| "internal")?.ok_or("not_found")?;
        match row.state {
            FanoutState::Running => {}
            FanoutState::Cancelled => return self.fanout_get(fanout),
            _ => return Err("conflict"),
        }
        let now = crate::server::conversation::wall_ms();
        for attempt in &row.attempts {
            if !matches!(
                attempt.state,
                AttemptState::Starting | AttemptState::Running
            ) {
                continue;
            }
            if let Some(thread) = attempt.thread {
                self.interrupt_active(thread);
            }
            let stopped = crate::store::fanouts::AttemptChange::State {
                state: AttemptState::Stopped,
                reason: "cancelled".into(),
                at_ms: now,
            };
            let store = lock(&self.shared.store);
            store
                .update_attempt(fanout, attempt.index, stopped)
                .map_err(|_| "internal")?;
        }
        lock(&self.shared.store)
            .set_fanout(fanout, FanoutState::Cancelled, None, None)
            .map_err(|_| "internal")?;
        self.shared.control.signal();
        self.fanout_get(fanout)
    }

    /// Interrupt the turn the thread is in, if any.
    fn interrupt_active(&self, thread: Uuid) {
        let turn = lock(&self.shared.store).active_turn(thread);
        if let (Ok(Some(turn)), Ok(deadline)) = (turn, Client::deadline()) {
            let _ = self.thread_interrupt(deadline, thread, turn);
        }
    }
}

/// What the controller does, as the operator.
impl Client<'_> {
    fn deadline() -> Outcome<u64> {
        Ok(now()?.saturating_add(30_000))
    }

    /// Create the attempt's thread. A repeated request returns the same one.
    pub(in crate::server) fn attempt_thread(
        &self,
        workspace: &str,
        request: Uuid,
        title: &str,
        cwd: &Path,
        spec: &AttemptSpec,
    ) -> Outcome<()> {
        let cwd = git::GitPath::new(cwd.as_os_str().as_encoded_bytes());
        self.0
            .thread_create(
                Self::deadline()?,
                workspace,
                request,
                title,
                &cwd,
                spec.role.as_deref(),
                spec.mode,
                spec.account.as_deref(),
            )
            .map(|_| ())
    }

    /// Send the task once: the request id makes a repeat a no-op.
    pub(in crate::server) fn attempt_send(
        &self,
        thread: Uuid,
        request: Uuid,
        vendor: &str,
        task: &str,
    ) -> Outcome<()> {
        let deadline = Self::deadline()?;
        let sent = self
            .0
            .thread_send(deadline, thread, request, Some(vendor), task, None);
        sent.map(|_| ())
    }

    pub(in crate::server) fn attempt_thread_info(&self, thread: Uuid) -> Outcome<ThreadInfo> {
        match self.0.thread_get(thread)? {
            Reply::Thread { thread } => Ok(thread),
            _ => Err("internal"),
        }
    }

    pub(in crate::server) fn attempt_interrupt(&self, thread: Uuid) {
        self.0.interrupt_active(thread);
    }
}
