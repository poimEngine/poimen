//! One task given to several agents (#628). These handlers check and record;
//! the controller in `server/fanout.rs` provisions, follows and runs checks.
//! See `docs/architecture/fanout.md`.
use super::threads::{level, limits, resolve_account};
use super::*;
use crate::server::fanout::{Picking, published, publishing, publishing_attempt};
use crate::store::fanouts::{FanoutRow, NewFanout};
use poimen_protocol::v2::fanout::{
    AttemptInfo, AttemptSpec, AttemptState, ChecksState, DiscardItem, FanoutInfo, FanoutState,
    short_id,
};
use poimen_protocol::v2::git::{COMMIT_ENV, GitCommitPhase};
use poimen_protocol::v2::pulls::PullPublicationPhase as Phase;
use poimen_protocol::v2::pulls::{MAX_PULL_DESCRIPTION, MAX_PULL_TITLE, PULL_ENV};
use poimen_protocol::v2::threads::{ThreadInfo, UsageTotal};
use sha2::Digest;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

const MAX_TASK: usize = 64 * 1024;
const MAX_CHECK_ARGS: usize = 128;

/// What the record says. A read adds the comparison, see `Session::compared`.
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

/// Git's output in `dir`, or `None` when it fails.
fn git_bytes(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // Agents write in these folders: read them as hardened as the Git view does.
    let out = crate::git::git(dir)
        // A read must not take the index lock from an agent at work.
        .arg("--no-optional-locks")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(out.stdout)
}

/// Git's trimmed output in `dir`, or `None` when it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_bytes(dir, args)?;
    Some(String::from_utf8_lossy(&out).trim_end().to_owned())
}

/// Files changed, lines added and lines removed in `worktree` since `base_rev`,
/// untracked files included. `None` when Git cannot say.
// ponytail: runs Git and reads the untracked files on every read; cache the
// counts of ended attempts if listing many fan-outs gets slow.
fn compare(worktree: &Path, base_rev: &str) -> Option<(u32, u64, u64)> {
    let tracked = [
        "diff",
        "--numstat",
        "--no-ext-diff",
        "--no-textconv",
        base_rev,
        "--",
    ];
    let (mut files, mut added, mut removed) = (0, 0, 0);
    for line in git(worktree, &tracked)?.lines() {
        // A binary file has `-` for both counts.
        let mut counts = line.split('\t').map(|n| n.parse().unwrap_or(0));
        files += 1;
        added += counts.next().unwrap_or(0);
        removed += counts.next().unwrap_or(0);
    }
    let untracked = ["ls-files", "-z", "--others", "--exclude-standard"];
    for name in git_bytes(worktree, &untracked)?.split(|b| *b == 0) {
        if !name.is_empty() {
            files += 1;
            added += new_lines(&worktree.join(OsStr::from_bytes(name)));
        }
    }
    Some((files, added, removed))
}

/// The lines Git would count in a new file: none in a binary one, one in a link.
fn new_lines(path: &Path) -> u64 {
    // Never follow a link or open something that could block.
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => return 1,
        Ok(meta) if meta.is_file() => {}
        _ => return 0,
    }
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let (mut lines, mut seen, mut last) = (0, 0, b'\n');
    loop {
        let Ok(chunk) = reader.fill_buf() else {
            return 0;
        };
        let Some(&end) = chunk.last() else {
            return lines + u64::from(last != b'\n');
        };
        // Like Git, a NUL near the start makes it binary.
        if chunk
            .iter()
            .take(8000_usize.saturating_sub(seen))
            .any(|b| *b == 0)
        {
            return 0;
        }
        lines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        last = end;
        let read = chunk.len();
        seen += read;
        reader.consume(read);
    }
}

/// The tokens and the USD cost of a thread; `None` for what no provider said.
fn spent(totals: &[UsageTotal]) -> (Option<u64>, Option<u64>) {
    let tokens = totals.iter().filter_map(|t| t.usage.total_tokens);
    let costs = totals.iter().filter_map(|t| {
        let usage = &t.usage;
        let cost = usage.session_cost.as_deref()?;
        // Another currency has no micros to give: the whole cost is unknown.
        Some(
            (usage.currency.as_deref() == Some("USD"))
                .then(|| cost.parse::<f64>().ok())
                .flatten(),
        )
    });
    let cost = costs
        .collect::<Option<Vec<_>>>()
        .filter(|costs| !costs.is_empty())
        .map(|costs| (costs.iter().sum::<f64>() * 1e6).round() as u64);
    (tokens.reduce(u64::saturating_add), cost)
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

/// `VENDOR[:ACCOUNT][@ROLE]`, as the attempt was asked for.
fn provider(spec: &AttemptSpec) -> String {
    let mut out = spec.vendor.clone();
    if let Some(account) = &spec.account {
        out = format!("{out}:{account}");
    }
    if let Some(role) = &spec.role {
        out = format!("{out}@{role}");
    }
    out
}

/// One row of the comparison. Nothing here moves once the attempt ended.
fn compared_line(a: &AttemptInfo) -> String {
    let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".into());
    let state = serde_json::to_value(a.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned));
    let changes = a.added.zip(a.removed).map(|(p, m)| format!("+{p}/-{m}"));
    let checks = match a.checks {
        ChecksState::Passed => "pass",
        ChecksState::Failed => "fail",
        ChecksState::Error => "error",
        ChecksState::None | ChecksState::Running => "-",
    };
    let ended = !matches!(a.state, AttemptState::Starting | AttemptState::Running);
    let time = a
        .started_ms
        .zip(a.finished_ms)
        .filter(|_| ended)
        .map(|(from, to)| {
            let secs = (to - from).max(0) / 1000;
            format!("{}m{:02}s", secs / 60, secs % 60)
        });
    let cost = a.cost_micros.map(|c| format!("${:.2}", c as f64 / 1e6));
    format!(
        "| {} | {} | {} | {} | {} | {checks} | {} | {} |",
        a.index,
        provider(&a.spec),
        or_dash(state),
        or_dash(a.files.map(|f| f.to_string())),
        or_dash(changes),
        or_dash(time),
        or_dash(cost),
    )
}

/// The suggested title and description: the task's first line, then the task
/// and every attempt side by side.
fn suggested(info: &FanoutInfo, winner: &AttemptInfo) -> (String, String) {
    let first = info.task.lines().map(str::trim).find(|l| !l.is_empty());
    let title: String = first
        .unwrap_or("fan-out")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_PULL_TITLE)
        .collect();
    let mut table = String::from(
        "\n\n| # | provider | state | files | +/- | checks | time | cost |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    for a in &info.attempts {
        table += &compared_line(a);
        table.push('\n');
    }
    table += &format!(
        "\nPicked attempt {} ({}) of fan-out {}.",
        winner.index,
        provider(&winner.spec),
        info.fanout
    );
    // The table always fits; a long task is cut to make room for it.
    let room = MAX_PULL_DESCRIPTION.saturating_sub(table.len() + 4);
    let mut task = info.task.trim().to_owned();
    if task.len() > room {
        let mut end = room;
        while !task.is_char_boundary(end) {
            end -= 1;
        }
        task.truncate(end);
        task.push_str("...");
    }
    (title.trim().to_owned(), task + &table)
}

/// A pick compares ended attempts only, so the comparison cannot change
/// under the operator's eyes.
fn still_running() -> Reply {
    Reply::Error {
        code: "conflict".into(),
        message: "attempts are still running: wait for them to end, or cancel the fan-out \
                  to stop them, then pick"
            .into(),
        decision: None,
    }
}

/// Only the variables `names` lists.
fn only(env: &BTreeMap<String, String>, names: &[&str]) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(name, _)| names.contains(&name.as_str()))
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect()
}

/// The tree a commit of everything in `worktree` would record, untracked
/// files included. Built in a copy of the index, so the real one is untouched.
fn pending_tree(worktree: &Path) -> Outcome<String> {
    let index = git(worktree, &["rev-parse", "--git-path", "index"]).ok_or("git_failed")?;
    // Beside the real one: Git's own folder, not a shared temporary one.
    let index = worktree.join(index);
    let copy = index.with_file_name(format!("index.poimen-pick-{}", Uuid::now_v7()));
    match std::fs::copy(&index, &copy) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err("internal"),
        _ => {}
    }
    let run = |args: &[&str]| {
        let out = crate::git::git(worktree)
            // After the builder, which clears what the daemon inherited.
            .env("GIT_INDEX_FILE", &copy)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let tree = run(&["add", "-A"]).and_then(|_| run(&["write-tree"]));
    let _ = std::fs::remove_file(&copy);
    tree.filter(|t| !t.is_empty()).ok_or("git_failed")
}

/// What removing `a` would take, and a fingerprint of its work, so that the
/// token changes with the work and not only with the flags.
fn discardable(
    base: &Path,
    base_rev: &str,
    a: &crate::store::fanouts::AttemptRow,
) -> Outcome<(DiscardItem, [Option<String>; 4])> {
    let worktree = a.worktree.clone().unwrap_or_default();
    let branch = a.branch.clone().unwrap_or_default();
    let root = Path::new(&worktree);
    let missing = !worktree.is_empty() && !root.is_dir();
    let since = |dir: &Path, rev: &str| {
        let range = format!("{base_rev}..{rev}");
        git(dir, &["rev-list", "-n1", &range, "--"])
    };
    let name = format!("refs/heads/{branch}");
    let tip = git(base, &["rev-parse", "--verify", "-q", &name]);
    let mut unmerged = match &tip {
        Some(tip) => !since(base, tip).ok_or("git_failed")?.is_empty(),
        None => false,
    };
    let (mut head, mut status, mut tree) = (None, None, None);
    let present = !worktree.is_empty() && !missing;
    if present {
        head = git(root, &["rev-parse", "--verify", "-q", "HEAD"]);
        // The agent may have left the branch: commits only `HEAD` has.
        unmerged |= since(root, "HEAD").is_some_and(|s| !s.is_empty());
        let args = ["status", "--porcelain", "--untracked-files=normal"];
        status = git(root, &args);
    }
    // A worktree Git cannot read counts as dirty.
    let dirty = present && status.as_deref() != Some("");
    if dirty {
        tree = pending_tree(root).ok();
    }
    let item = DiscardItem {
        index: a.index,
        worktree,
        branch,
        dirty,
        unmerged,
        missing,
    };
    Ok((item, [tip, head, status, tree]))
}

/// Run a Git command that removes something; `Some` is its complaint.
fn remove(base: &Path, args: &[&str], path: &str) -> Outcome<Option<String>> {
    let out = crate::git::git(base)
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "git_failed")?;
    let complaint = || String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Ok((!out.status.success()).then(complaint))
}

impl Session<'_> {
    /// The record, with what each attempt changed and spent. The changes need
    /// its worktree; the usage only its thread.
    fn compared(&self, row: FanoutRow) -> FanoutInfo {
        let mut info = info(row);
        for a in &mut info.attempts {
            // A discarded attempt's path may be another's by now.
            let worktree = a
                .worktree
                .as_deref()
                .filter(|_| a.state != AttemptState::Discarded);
            if let Some((files, added, removed)) =
                worktree.and_then(|w| compare(Path::new(w), &info.base_rev))
            {
                (a.files, a.added, a.removed) = (Some(files), Some(added), Some(removed));
            }
            let usage = a
                .thread
                .and_then(|t| lock(&self.shared.store).thread_usage(t).ok());
            if let Some(usage) = usage {
                (a.tokens, a.cost_micros) = spent(&usage.totals);
            }
        }
        info
    }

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
        let row = lock(&self.shared.store).fanout(fanout);
        let row = row.map_err(|_| "internal")?.ok_or("not_found")?;
        Ok(Reply::Fanout {
            fanout: Box::new(self.compared(row)),
        })
    }

    pub(super) fn fanout_list(&self, workspace: Option<&str>) -> Outcome<Reply> {
        self.thread_operator()?;
        let rows = lock(&self.shared.store).fanouts(workspace);
        let rows = rows.map_err(|_| "internal")?.into_iter();
        let fanouts = rows.map(|row| self.compared(row));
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

    /// Without `confirm`, the pull request the winner would open and a token
    /// bound to the attempt, its tree, the text, where it goes and the draft
    /// flag. With it, commit exactly that tree and publish it through the
    /// `poimen pr` flow.
    // The controller is not held while Git and GitHub work, which can take
    // minutes: the token and `read-tree` pin what is published, and the
    // store never reopens a picked fan-out. A confirm claims the fan-out
    // (`Picking`), so a second pick is refused before it commits and the
    // controller does not reopen it meanwhile. The publication it starts can
    // outlive the request: `publishing` keeps holding the fan-out against
    // another attempt's pick, a discard and the controller until the pick is
    // recorded. The last write holds `DRIVE` and moves only a done or
    // cancelled fan-out.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn fanout_pick(
        &self,
        conn: &UnixStream,
        deadline: u64,
        fanout: Uuid,
        attempt: u8,
        confirm: Option<&str>,
        title: Option<String>,
        description: Option<String>,
        unfinished: bool,
        env: BTreeMap<String, String>,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        // Before reading the state: the controller does not reopen it now.
        let _picking = match confirm {
            Some(_) => Some(Picking::claim(fanout).ok_or("conflict")?),
            None => None,
        };
        // A publication that outlived its request: only its repeat goes on.
        if confirm.is_some()
            && publishing_attempt(self.shared, fanout).is_some_and(|a| a != attempt)
        {
            return Err("conflict");
        }
        let row = lock(&self.shared.store).fanout(fanout);
        let row = row.map_err(|_| "internal")?.ok_or("not_found")?;
        self.operator(&row.workspace)?;
        match row.state {
            FanoutState::Discarded => return Err("conflict"),
            FanoutState::Picked if row.winner != Some(attempt) => return Err("conflict"),
            FanoutState::Picked if confirm.is_some() => {
                published(fanout);
                let url = row.pull_request.clone().ok_or("internal")?;
                let fanout = Box::new(self.compared(row));
                return Ok(Reply::FanoutPicked { fanout, url });
            }
            FanoutState::Picked | FanoutState::Done | FanoutState::Cancelled => {}
            FanoutState::Running => return Ok(still_running()),
        }
        let busy = |a: &crate::store::fanouts::AttemptRow| {
            matches!(a.state, AttemptState::Starting | AttemptState::Running)
        };
        if row.attempts.iter().any(busy) {
            return Ok(still_running());
        }
        let info = self.compared(row);
        let winner = info.attempts.iter().find(|a| a.index == attempt);
        let winner = winner.ok_or("not_found")?;
        if winner.state == AttemptState::Discarded {
            return Err("conflict");
        }
        let root = winner.worktree.as_deref();
        let root = root.filter(|_| winner.reason != "worktree_missing");
        let root = Path::new(root.ok_or("not_found")?);
        let workspace = info.workspace.clone();
        let opened =
            self.git_call(conn, deadline)?
                .open(&self.principal, &workspace, root, true)?;
        let worktree = opened.first().ok_or("not_found")?.worktree;
        let (title_suggested, description_suggested) = suggested(&info, winner);
        let mut asked = Asked {
            remote: None,
            base: Some(info.base_branch.clone()),
            title: Some(title.unwrap_or(title_suggested)),
            description: Some(description.unwrap_or(description_suggested)),
            env: only(&env, &PULL_ENV),
            pending: true,
        };
        let (shown, ..) = self.draft((conn, deadline), &workspace, worktree, &asked)?;
        let tree = pending_tree(root)?;
        let d = &shown;
        let seen = (
            (fanout, attempt, unfinished, &tree),
            (&d.title, &d.description, &d.base, &d.remote),
            (&d.branch, &d.host, &d.repository),
        );
        let bytes = serde_json::to_vec(&seen).map_err(|_| "internal")?;
        let token = format!("{:x}", sha2::Sha256::digest(bytes));
        let Some(confirm) = confirm else {
            return Ok(Reply::FanoutPickPreview {
                draft: Box::new(shown),
                confirm: token,
            });
        };
        if confirm != token {
            return Err("conflict");
        }
        let message = format!(
            "fanout {}: attempt {attempt} ({})",
            short_id(fanout),
            winner.spec.vendor
        );
        let commit = crate::git::Commit {
            request: Uuid::now_v7(),
            message,
            env: only(&env, &COMMIT_ENV),
        };
        let wait = (conn, deadline);
        if let Some(refused) =
            self.commit_tree(wait, &workspace, (worktree, root), &tree, commit)?
        {
            return Ok(refused);
        }
        asked.remote = Some(shown.remote);
        asked.pending = false;
        let (ready, ..) = self.draft(wait, &workspace, worktree, &asked)?;
        let request = Uuid::now_v7();
        let publication = (request, ready.version, unfinished);
        let mut reply = self.pull_publish(wait, workspace.clone(), worktree, publication, asked)?;
        // Admitted: it holds the fan-out until the pick is recorded.
        if matches!(reply, Reply::PullPublication { .. }) {
            publishing(fanout, attempt, request);
        }
        let until = Instant::now() + Duration::from_millis(deadline.saturating_sub(now()?));
        while let Reply::PullPublication { publication } = &reply
            && publication.phase == Phase::Running
        {
            check(deadline)?;
            if poimen_local::disconnected(conn).unwrap_or(true) {
                return Err("cancelled");
            }
            let known = self.publication_known(&workspace, request, None, (until, conn))?;
            reply = known.ok_or("internal")?;
        }
        let Reply::PullPublication { publication } = reply else {
            return Ok(reply);
        };
        let failed = |message: String| Reply::Error {
            code: "publish_failed".into(),
            message,
            decision: None,
        };
        let url = match (publication.phase, publication.link) {
            (Phase::Published, Some(link)) => link.url,
            (Phase::Cancelled, _) => return Err("cancelled"),
            (Phase::Unknown, _) => {
                return Ok(failed(
                    "it is not known whether the pull request was created: \
                     pick again, it finds it if it exists"
                        .into(),
                ));
            }
            _ => return Ok(failed(publication.output.unwrap_or_default())),
        };
        let drive = lock(&crate::server::fanout::DRIVE);
        let store = lock(&self.shared.store);
        let picked = store.pick_fanout(fanout, attempt, &url);
        if !picked.map_err(|_| "internal")? {
            return Err("conflict");
        }
        published(fanout);
        // So `poimen pr watch` brings CI feedback back to the winner's thread.
        if let Some(thread) = winner.thread {
            let every = crate::store::pr_feedback::DEFAULT_POLL_INTERVAL_SECS;
            store
                .watch_pr_feedback(thread, &url, every)
                .map_err(|_| "internal")?;
        }
        let row = store.fanout(fanout).map_err(|_| "internal")?;
        drop((store, drive));
        self.shared.control.signal();
        let fanout = Box::new(self.compared(row.ok_or("internal")?));
        Ok(Reply::FanoutPicked { fanout, url })
    }

    /// Without `confirm`, what discarding those attempts would remove and a
    /// token bound to it. With it, remove exactly that. No `attempts` means
    /// every one that was not picked.
    pub(super) fn fanout_discard(
        &self,
        deadline: u64,
        fanout: Uuid,
        attempts: &[u8],
        confirm: Option<&str>,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        // Not while a pick publishes; and the controller does not reopen it.
        let _claim = Picking::claim(fanout).ok_or("conflict")?;
        // Nor while a publication that outlived its pick's request goes on.
        if publishing_attempt(self.shared, fanout).is_some() {
            return Err("conflict");
        }
        let row = lock(&self.shared.store).fanout(fanout);
        let row = row.map_err(|_| "internal")?.ok_or("not_found")?;
        self.operator(&row.workspace)?;
        // The controller may still be making or checking a worktree.
        if row.state == FanoutState::Running {
            return Err("conflict");
        }
        if attempts
            .iter()
            .any(|i| row.attempts.iter().all(|a| a.index != *i))
        {
            return Err("not_found");
        }
        let listed = row.attempts.iter().filter(|a| {
            a.state != AttemptState::Discarded
                && match attempts.is_empty() {
                    true => row.winner != Some(a.index),
                    false => attempts.contains(&a.index),
                }
        });
        let base = Path::new(&row.base_cwd);
        let (mut items, mut seen, mut threads) = (Vec::new(), Vec::new(), Vec::new());
        for a in listed {
            // Continued in `:chat` and not yet noticed: it is at work.
            let working = a.thread.is_some_and(|t| {
                lock(&self.shared.store).thread(t).is_ok_and(|r| {
                    matches!(
                        r.resource.status.phase.as_str(),
                        "working" | "cancel_pending"
                    )
                })
            });
            if working && row.state != FanoutState::Cancelled {
                return Err("conflict");
            }
            let (item, work) = discardable(base, &row.base_rev, a)?;
            items.push(item);
            seen.push(work);
            threads.push(a.thread);
        }
        let bytes = serde_json::to_vec(&(fanout, row.winner, &items, &seen));
        let token = format!("{:x}", sha2::Sha256::digest(bytes.map_err(|_| "internal")?));
        let Some(confirm) = confirm else {
            return Ok(Reply::FanoutDiscardPreview {
                items,
                confirm: token,
            });
        };
        if confirm != token {
            return Err("conflict");
        }
        check(deadline)?;
        let failed = |message| Reply::Error {
            code: "git_failed".into(),
            message,
            decision: None,
        };
        for (item, thread) in items.iter().zip(threads) {
            // Its agent stops first; the conversation stays in history.
            if let Some(thread) = thread {
                match self.thread_close(deadline, thread) {
                    Ok(_) | Err("not_found") => {}
                    Err(code) => return Err(code),
                }
            }
            if !item.worktree.is_empty() {
                let args = ["worktree", "remove", "--force", "--"];
                // One already gone, and forgotten by Git, is no failure.
                if let Some(complaint) = remove(base, &args, &item.worktree)?
                    && Path::new(&item.worktree).exists()
                {
                    return Ok(failed(complaint));
                }
            }
            // The winner's branch backs its pull request.
            let name = format!("refs/heads/{}", item.branch);
            if row.winner != Some(item.index)
                && git(base, &["rev-parse", "--verify", "-q", &name]).is_some()
                && let Some(complaint) = remove(base, &["branch", "-D", "--"], &item.branch)?
            {
                return Ok(failed(complaint));
            }
            let discarded = lock(&self.shared.store).discard_attempt(fanout, item.index);
            if !discarded.map_err(|_| "internal")? {
                return Err("conflict");
            }
            self.shared.control.signal();
        }
        self.fanout_get(fanout)
    }

    /// Commit exactly `tree` with `GitCommit`, unless `HEAD` already has it.
    /// `Some` is Git's refusal, for the operator to read.
    fn commit_tree(
        &self,
        (conn, deadline): (&UnixStream, u64),
        workspace: &str,
        (worktree, root): (Uuid, &Path),
        tree: &str,
        commit: crate::git::Commit,
    ) -> Outcome<Option<Reply>> {
        if git(root, &["rev-parse", "HEAD^{tree}"]).as_deref() == Some(tree) {
            return Ok(None);
        }
        let call = self.git_call(conn, deadline)?;
        let seen = call.status(root)?.version;
        {
            let _writing = call.write(&self.shared.git, root, &seen)?;
            // What was staged does not matter: the index becomes what was shown.
            let read = crate::git::git(root)
                .args(["read-tree", tree])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if !read.is_ok_and(|s| s.success()) {
                return Err("git_failed");
            }
        }
        let version = call.status(root)?.version;
        let request = commit.request;
        let mut reply =
            self.git_commit(conn, deadline, workspace.into(), worktree, version, commit)?;
        let until = Instant::now() + Duration::from_millis(deadline.saturating_sub(now()?));
        while let Reply::GitCommit { commit } = &reply
            && commit.phase == GitCommitPhase::Running
        {
            check(deadline)?;
            if poimen_local::disconnected(conn).unwrap_or(true) {
                return Err("cancelled");
            }
            let known = self.git_commit_known(workspace, request, None, (until, conn))?;
            reply = known.ok_or("internal")?;
        }
        let Reply::GitCommit { commit } = reply else {
            return Ok(Some(reply));
        };
        match commit.phase {
            GitCommitPhase::Committed
                if git(root, &["rev-parse", "HEAD^{tree}"]).as_deref() == Some(tree) =>
            {
                Ok(None)
            }
            GitCommitPhase::Committed => Ok(Some(Reply::Error {
                code: "conflict".into(),
                message: "the commit differs from the preview, perhaps because a commit \
                          hook changed files: nothing was published. Preview it again"
                    .into(),
                decision: None,
            })),
            GitCommitPhase::Cancelled => Err("cancelled"),
            _ => Ok(Some(Reply::Error {
                code: "git_failed".into(),
                message: commit.output.unwrap_or_default(),
                decision: None,
            })),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_is_only_what_was_reported_in_usd() {
        let total = |cost: Option<&str>, currency: &str| UsageTotal {
            vendor: None,
            turns: 1,
            usage: poimen_domain::thread::Usage {
                session_cost: cost.map(Into::into),
                currency: cost.map(|_| currency.into()),
                ..Default::default()
            },
        };
        let usd = [total(Some("0.5"), "USD"), total(None, "")];
        assert_eq!(spent(&usd), (None, Some(500_000)));
        let mixed = [total(Some("0.5"), "USD"), total(Some("1"), "EUR")];
        assert_eq!(spent(&mixed), (None, None));
        assert_eq!(spent(&[]), (None, None));
    }
}
