//! Changes to a worktree. One at a time per worktree, and only when the caller
//! saw the current HEAD and index. Another program can still run Git between
//! that check and ours: `index.lock` then keeps the index whole.
use super::*;
use poimen_protocol::v2::git::{COMMIT_ENV, GitCommitPhase, GitCommitState, MAX_COMMIT_MESSAGE};
use std::collections::VecDeque;
use std::sync::Arc;

/// The end of the output. A failing hook explains itself in its last lines.
const OUTPUT_BYTES: usize = 8 * 1024;
const MAX_COMMITS: usize = 4;
const KEPT_COMMITS: usize = 64;
const COMMIT_TIME: Duration = Duration::from_secs(600);
const MAX_ENV: usize = 16 * 1024;

pub(super) struct Job {
    principal: String,
    workspace: String,
    stop: Arc<AtomicBool>,
    state: GitCommitState,
}

/// Exclusive use of one worktree for as long as this value lives.
pub(crate) struct Writing {
    service: Arc<Service>,
    key: (u64, u64),
}
impl Drop for Writing {
    fn drop(&mut self) {
        lock(&self.service.load).writing.remove(&self.key);
        self.service.freed.notify_all();
    }
}

pub(crate) enum Changed {
    /// The new version, for the caller's next change.
    Done(String),
    /// What Git said.
    Refused(String),
}

pub(crate) struct Commit {
    pub request: Uuid,
    pub message: String,
    pub env: BTreeMap<String, String>,
}

impl Commit {
    pub(crate) fn valid(&self) -> bool {
        let text = self.message.trim();
        self.request.get_version_num() == 7
            && !text.is_empty()
            && text.len() <= MAX_COMMIT_MESSAGE
            && !text.contains('\0')
            && self.env.iter().all(|(name, value)| {
                COMMIT_ENV.contains(&name.as_str())
                    && value.len() <= MAX_ENV
                    && !value.contains('\0')
            })
    }
}

#[derive(Default)]
struct Tail(VecDeque<u8>);
impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.0.extend(bytes);
        let extra = self.0.len().saturating_sub(OUTPUT_BYTES);
        self.0.drain(..extra);
    }
    fn text(self) -> String {
        let bytes: Vec<u8> = self.0.into();
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<String> = text.trim().lines().map(printable).collect();
        lines.join("\n")
    }
}

impl Call<'_> {
    /// Wait for the other writer, then compare what the caller saw.
    pub(crate) fn write(
        &self,
        service: &Arc<Service>,
        worktree: &Path,
        version: &str,
    ) -> Outcome<Writing> {
        let key = identity(worktree).ok_or("not_found")?;
        drop(self.wait(|load| load.writing.insert(key))?);
        let writing = Writing {
            service: Arc::clone(service),
            key,
        };
        if self.version(worktree)? != version {
            return Err("conflict");
        }
        Ok(writing)
    }

    pub(crate) fn change(
        &self,
        _writing: &Writing,
        worktree: &Path,
        stage: bool,
        path: &Path,
        renamed_from: Option<&Path>,
    ) -> Outcome<Changed> {
        let mut command = plain(worktree);
        command.arg("--literal-pathspecs").env("LC_ALL", "C");
        if stage {
            command.arg("add");
        } else {
            // Without a revision this also works before the first commit.
            command.args(["reset", "-q"]);
        }
        command.arg("--").arg(path).args(renamed_from);
        let mut said = Tail::default();
        let done = self.run_with(&mut command, None, true, &mut |bytes| {
            said.push(bytes);
            true
        })?;
        if done {
            self.version(worktree).map(Changed::Done)
        } else {
            Ok(Changed::Refused(said.text()))
        }
    }

    pub(super) fn head(&self, worktree: &Path) -> Outcome<Option<String>> {
        let out = self.output(
            git(worktree).args(["rev-parse", "-q", "--verify", "HEAD"]),
            STATUS_BYTES,
        )?;
        Ok(out.map(|(bytes, _)| String::from_utf8_lossy(&bytes).trim().to_owned()))
    }
}

/// Run hooks and signing with the caller's `PATH` and agent sockets.
fn commit(worktree: &Path, commit: &Commit, stop: &AtomicBool) -> GitCommitState {
    static NEVER: AtomicBool = AtomicBool::new(false);
    let service = Service::default();
    // Asking for HEAD must still work after the commit itself was cancelled.
    let head = || {
        Call {
            service: &service,
            stop: Stop::Flag(&NEVER),
            until: Instant::now() + Duration::from_secs(10),
        }
        .head(worktree)
    };
    let ended = |phase, oid, output| GitCommitState {
        request_id: commit.request,
        phase,
        commit: oid,
        output: Some(output),
    };
    let Ok(before) = head() else {
        return ended(
            GitCommitPhase::Failed,
            None,
            "Git could not read HEAD".into(),
        );
    };
    // `--literal-pathspecs` and `LC_ALL` would leak into the hooks.
    let mut command = plain(worktree);
    for name in COMMIT_ENV {
        match commit.env.get(name) {
            Some(value) => command.env(name, value),
            // The daemon may carry the identity of whoever started it.
            None if name != "PATH" => command.env_remove(name),
            None => &mut command,
        };
    }
    command.args(["commit", "-m", commit.message.trim()]);
    let mut said = Tail::default();
    let result = run_piped(
        &mut command,
        true,
        Instant::now() + COMMIT_TIME,
        &mut || stop.load(Ordering::SeqCst),
        &mut |bytes| {
            said.push(bytes);
            true
        },
    );
    let mut said = said.text();
    match result {
        Ok(end) if end.success => ended(GitCommitPhase::Committed, head().ok().flatten(), said),
        Ok(_) => ended(GitCommitPhase::Failed, None, said),
        Err(e) if e.kind() == io::ErrorKind::NotFound => ended(
            GitCommitPhase::Failed,
            None,
            "the daemon cannot run Git".into(),
        ),
        Err(e) => match head() {
            Ok(after) if after == before => {
                if e.kind() == io::ErrorKind::ConnectionAborted {
                    return ended(GitCommitPhase::Cancelled, None, said);
                }
                said.push_str("\n(stopped before it finished)");
                ended(GitCommitPhase::Failed, None, said)
            }
            // HEAD moved, by this commit or by someone else's.
            after => ended(GitCommitPhase::Unknown, after.ok().flatten(), said),
        },
    }
}

impl Service {
    /// Reserve a place for this commit before anything durable is written.
    pub(crate) fn admit(&self, principal: &str, workspace: &str, request: Uuid) -> Outcome<()> {
        let mut jobs = lock(&self.jobs);
        // The same ID can arrive at once for two worktrees.
        if jobs.contains_key(&request) {
            return Err("idempotency_conflict");
        }
        let running = |j: &Job| j.state.phase == GitCommitPhase::Running;
        if jobs.values().filter(|j| running(j)).count() >= MAX_COMMITS {
            return Err("resource_capacity");
        }
        while jobs.len() >= KEPT_COMMITS {
            let old = jobs.iter().find(|(_, j)| !running(j)).map(|(id, _)| *id);
            jobs.remove(&old.ok_or("resource_capacity")?);
        }
        let job = Job {
            principal: principal.into(),
            workspace: workspace.into(),
            stop: Arc::default(),
            state: GitCommitState {
                request_id: request,
                phase: GitCommitPhase::Running,
                commit: None,
                output: None,
            },
        };
        jobs.insert(request, job);
        Ok(())
    }

    pub(crate) fn forget(&self, request: Uuid) {
        lock(&self.jobs).remove(&request);
    }

    /// `record` must be durable before anyone can see the commit as finished.
    pub(crate) fn start(
        &self,
        writing: Writing,
        worktree: PathBuf,
        asked: Commit,
        record: impl FnOnce(&GitCommitState) + Send + 'static,
    ) -> io::Result<()> {
        let stop = lock(&self.jobs)
            .get(&asked.request)
            .map(|j| Arc::clone(&j.stop))
            .unwrap_or_default();
        std::thread::Builder::new()
            .name("git-commit".into())
            .spawn(move || {
                let state = commit(&worktree, &asked, &stop);
                record(&state);
                // A client that sees the end can write again at once.
                let service = Arc::clone(&writing.service);
                drop(writing);
                if let Some(job) = lock(&service.jobs).get_mut(&asked.request) {
                    job.state = state;
                }
                service.ended.notify_all();
            })
            .map(|_| ())
    }

    /// The commit as this daemon knows it, after waiting for its end.
    pub(crate) fn follow(
        &self,
        principal: &str,
        workspace: &str,
        request: Uuid,
        until: Instant,
        gone: &dyn Fn() -> bool,
    ) -> Option<GitCommitState> {
        let mut jobs = lock(&self.jobs);
        loop {
            let job = jobs
                .get(&request)
                .filter(|j| j.principal == principal && j.workspace == workspace)?;
            let left = until.saturating_duration_since(Instant::now());
            if job.state.phase != GitCommitPhase::Running || left.is_zero() || gone() {
                return Some(job.state.clone());
            }
            (jobs, _) = self
                .ended
                .wait_timeout(jobs, left.min(Duration::from_millis(100)))
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(crate) fn cancel(&self, principal: &str, workspace: &str, request: Uuid) {
        if let Some(job) = lock(&self.jobs)
            .get(&request)
            .filter(|j| j.principal == principal && j.workspace == workspace)
        {
            job.stop.store(true, Ordering::SeqCst);
        }
    }
}
