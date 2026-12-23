//! Changes to a worktree. One at a time per worktree, and only when the caller
//! saw the current HEAD and index. Another program can still run Git between
//! that check and ours: `index.lock` then keeps the index whole.
use super::*;
use poimen_protocol::v2::git::{COMMIT_ENV, GitCommitPhase, GitCommitState, MAX_COMMIT_MESSAGE};
use std::collections::VecDeque;
use std::sync::Arc;

/// The end of the output. A failing hook explains itself in its last lines.
const OUTPUT_BYTES: usize = 8 * 1024;
const COMMIT_TIME: Duration = Duration::from_secs(600);
const MAX_ENV: usize = 16 * 1024;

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
pub(super) struct Tail(VecDeque<u8>);
impl Tail {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.0.extend(bytes);
        let extra = self.0.len().saturating_sub(OUTPUT_BYTES);
        self.0.drain(..extra);
    }
    pub(super) fn text(self) -> String {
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
    /// `record` must be durable before anyone can see the commit as finished.
    pub(crate) fn start(
        &self,
        writing: Writing,
        worktree: PathBuf,
        asked: Commit,
        stop: Arc<AtomicBool>,
        record: impl FnOnce(&GitCommitState) + Send + 'static,
    ) -> io::Result<()> {
        std::thread::Builder::new()
            .name("git-commit".into())
            .spawn(move || {
                let state = commit(&worktree, &asked, &stop);
                record(&state);
                // A client that sees the end can write again at once.
                let service = Arc::clone(&writing.service);
                drop(writing);
                service.commits.finish(asked.request, state);
            })
            .map(|_| ())
    }
}
