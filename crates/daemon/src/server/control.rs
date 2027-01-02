//! Authenticated local v2. Each connection owns at most one SQLite snapshot.
//! Replies, waits and cursor checks never hold the writer across socket I/O.
use super::{Shared, handle_resolve_pane, lock, peer_pane};
use crate::{
    ResourceCommand,
    store::ledger::{Ledger, Recorded},
    watch::{self, Scope, Source},
};
use poimen_domain::{
    lifecycle::{Action, Command},
    topology::{MachineId, PaneId, WorkspaceId},
};
use poimen_local::deadline::monotonic_ms;
use poimen_protocol::{
    ErrorCode, FrameError, HelloResponse, ResponseBody, read_frame,
    v2::{self, Operation, Reply, Response, Selector, git},
    write_frame,
};
use std::{
    collections::BTreeMap,
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

mod fanout;
mod files;
mod library;
mod native;
mod pulls;
mod threads;
use crate::git::Asked;
pub(super) use threads::{level, limits, threads_quota, user_config};

type Key = (String, String, Uuid);
#[derive(Default)]
struct Waits {
    generation: u64,
    active: BTreeMap<Key, bool>,
}

#[derive(Default)]
pub(super) struct Hub {
    state: Mutex<Waits>,
    changed: Condvar,
}

impl Hub {
    pub(super) fn signal(&self) {
        let mut state = lock(&self.state);
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    fn cancel(&self, key: &Key) -> bool {
        let mut state = lock(&self.state);
        let Some(cancelled) = state.active.get_mut(key) else {
            return false;
        };
        *cancelled = true;
        self.changed.notify_all();
        true
    }

    fn wait(
        &self,
        conn: &UnixStream,
        key: Key,
        until: Instant,
        mut read: impl FnMut() -> Outcome<Option<Reply>>,
    ) -> Outcome<Option<Reply>> {
        let mut state = lock(&self.state);
        if state.active.len() >= 64 {
            return Err("resource_capacity");
        }
        if state.active.contains_key(&key) {
            return Err("conflict");
        }
        state.active.insert(key.clone(), false);
        // Observe the generation before reading the cursor. A commit between
        // read and sleep forces a fresh read without a periodic SQL query.
        let result = loop {
            let before = state.generation;
            drop(state);
            let result = read();
            state = lock(&self.state);
            if state.active[&key] {
                break Err("watch_cancelled");
            }
            match result {
                Err(code) => break Err(code),
                Ok(Some(reply)) => break Ok(Some(reply)),
                Ok(None) => {}
            }
            if Instant::now() >= until {
                break Ok(None);
            }
            while before == state.generation && !state.active[&key] && Instant::now() < until {
                if poimen_local::disconnected(conn).unwrap_or(true) {
                    break;
                }
                let remaining = until.saturating_duration_since(Instant::now());
                (state, _) = self
                    .changed
                    .wait_timeout(state, remaining.min(Duration::from_millis(100)))
                    .unwrap_or_else(|e| e.into_inner());
            }
            if poimen_local::disconnected(conn).unwrap_or(true) {
                break Err("watch_cancelled");
            }
            if state.active[&key] {
                break Err("watch_cancelled");
            }
        };
        state.active.remove(&key);
        result
    }
}

type Outcome<T> = Result<T, &'static str>;

fn map_read(err: watch::Error) -> &'static str {
    match err {
        watch::Error::Forbidden => "forbidden",
        watch::Error::CursorExpired => "cursor_expired",
        watch::Error::TooLarge => "frame_too_large",
        watch::Error::Storage | watch::Error::InvalidDocument => "internal",
    }
}

fn now() -> Outcome<u64> {
    monotonic_ms().map_err(|_| "internal")
}
pub(super) fn check(deadline: u64) -> Outcome<()> {
    let left = deadline.saturating_sub(now()?);
    if left == 0 {
        return Err("deadline_expired");
    }
    if left > v2::MAX_DEADLINE_MS {
        return Err("invalid_request");
    }
    Ok(())
}

struct Session<'a> {
    shared: &'a Arc<Shared>,
    lineage: &'a [u32],
    pane: Option<PaneId>,
    principal: String,
    machine: MachineId,
    reader: Option<(Scope, watch::Reader)>,
    git: Option<Kept>,
    library_upload: Option<library::Pending>,
    /// A paired client: no local process to verify, its grant was checked instead.
    client: bool,
}

/// One Git or files answer kept between pages. A new request replaces it.
struct Kept {
    id: Uuid,
    since: Instant,
    worktree: Uuid,
    body: KeptBody,
}
enum KeptBody {
    Status(crate::git::Status),
    Diff(Box<DiffKey>, crate::git::Diff),
    Files(files::Files),
}
type DiffKey = (
    git::GitPath,
    Option<git::GitPath>,
    git::GitSection,
    Option<String>,
    u32,
);

impl Session<'_> {
    fn authorize(&self, workspace: &str) -> Outcome<()> {
        let id = workspace
            .parse::<WorkspaceId>()
            .map_err(|_| "invalid_request")?;
        if id.to_string() != workspace {
            return Err("invalid_request");
        }
        if self.pane.is_some_and(|p| p.workspace() != id)
            || !self.client && peer_pane(self.shared, self.lineage) != Ok(self.pane)
        {
            return Err("forbidden");
        }
        if !lock(&self.shared.registry)
            .topology
            .workspaces()
            .contains_key(&id)
        {
            return Err("not_found");
        }
        Ok(())
    }

    /// The daemon chose this directory at launch. An agent cannot name another.
    fn agent_root(&self, pane: PaneId) -> Outcome<std::path::PathBuf> {
        let (session, attempt) = lock(&self.shared.registry)
            .sessions
            .iter()
            .find_map(|(&id, e)| {
                e.topology
                    .as_ref()
                    .filter(|t| t.pane == pane && !e.session.state().is_final())
                    .and_then(|_| e.attempt.map(|attempt| (id, attempt)))
            })
            .ok_or("forbidden")?;
        let scope = lock(&self.shared.store)
            .scope(pane, session, attempt)
            .map_err(|_| "internal")?
            .ok_or("forbidden")?;
        Ok(scope.policy.worktree_path.unwrap_or(scope.cwd).into())
    }

    fn git_call<'b>(&self, conn: &'b UnixStream, deadline: u64) -> Outcome<crate::git::Call<'b>>
    where
        Self: 'b,
    {
        Ok(crate::git::Call {
            service: &self.shared.git,
            stop: crate::git::Stop::Client(conn),
            until: Instant::now() + Duration::from_millis(deadline.saturating_sub(now()?)),
        })
    }

    fn kept(&self, page: git::GitPage, worktree: Uuid) -> Outcome<&Kept> {
        self.git
            .as_ref()
            .filter(|k| {
                k.id == page.snapshot
                    && k.worktree == worktree
                    && k.since.elapsed() < Duration::from_secs(30)
            })
            .ok_or("cursor_expired")
    }

    fn git_status(
        &mut self,
        conn: &UnixStream,
        deadline: u64,
        workspace: &str,
        worktree: Uuid,
        base_rev: Option<String>,
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let page = match page {
            Some(page) => page,
            None => {
                self.git = None;
                let status = self
                    .git_call(conn, deadline)?
                    .status_since(&root, base_rev.as_deref())?;
                self.keep(worktree, KeptBody::Status(status))
            }
        };
        let kept = self.kept(page, worktree)?;
        let KeptBody::Status(status) = &kept.body else {
            return Err("cursor_expired");
        };
        let rest = status
            .entries
            .get(page.offset as usize..)
            .ok_or("invalid_request")?;
        // Leave room for the header, whose branch name is bounded below.
        let mut room = 48 * 1024usize;
        let count = rest
            .iter()
            .take_while(|e| {
                let size = 128
                    + e.path.encoded_len()
                    + e.renamed_from.as_ref().map_or(0, |p| p.encoded_len());
                let fits = size <= room;
                room = room.saturating_sub(size);
                fits
            })
            .count();
        let reply = git::GitStatus {
            worktree,
            branch: status.branch.chars().take(512).collect(),
            detached: status.detached,
            version: status.version.clone(),
            truncated: status.truncated,
            entries: rest[..count].to_vec(),
            next: (count < rest.len()).then_some(git::GitPage {
                snapshot: page.snapshot,
                offset: page.offset + count as u32,
            }),
        };
        if reply.next.is_none() {
            self.git = None;
        }
        Ok(Reply::GitStatus { status: reply })
    }

    fn git_diff(
        &mut self,
        conn: &UnixStream,
        deadline: u64,
        workspace: &str,
        worktree: Uuid,
        key: DiffKey,
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let page = match page {
            Some(page) => page,
            None => {
                self.git = None;
                let (path, old, section, base_rev, max) = &key;
                let path = crate::git::relative(path)?;
                let old = old.as_ref().map(crate::git::relative).transpose()?;
                let limit = (*max).clamp(1, git::MAX_DIFF_BYTES) as usize;
                let diff = self.git_call(conn, deadline)?.diff(
                    &root,
                    &path,
                    old.as_deref(),
                    *section,
                    base_rev.as_deref(),
                    limit,
                )?;
                self.keep(worktree, KeptBody::Diff(Box::new(key.clone()), diff))
            }
        };
        let kept = self.kept(page, worktree)?;
        let KeptBody::Diff(asked, diff) = &kept.body else {
            return Err("cursor_expired");
        };
        if **asked != key {
            return Err("cursor_expired");
        }
        let start = page.offset as usize;
        let rest = diff.bytes.get(start..).ok_or("invalid_request")?;
        let count = rest.len().min(git::DIFF_PAGE_BYTES);
        let reply = git::GitDiff {
            worktree,
            binary: diff.binary,
            truncated: diff.truncated,
            data: git::GitDiff::encode(&rest[..count]),
            next: (count < rest.len()).then_some(git::GitPage {
                snapshot: page.snapshot,
                offset: (start + count) as u32,
            }),
        };
        if reply.next.is_none() {
            self.git = None;
        }
        Ok(Reply::GitDiff { diff: reply })
    }

    fn operator(&self, workspace: &str) -> Outcome<()> {
        if self.pane.is_some() {
            return Err("forbidden");
        }
        self.authorize(workspace)
    }

    #[allow(clippy::too_many_arguments)]
    fn git_change(
        &self,
        conn: &UnixStream,
        deadline: u64,
        stage: bool,
        workspace: &str,
        worktree: Uuid,
        version: &str,
        path: &git::GitPath,
        renamed_from: Option<&git::GitPath>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let service = &self.shared.git;
        let root = service.locate(&self.principal, workspace, worktree)?;
        let path = crate::git::relative(path)?;
        let old = renamed_from.map(crate::git::relative).transpose()?;
        let call = self.git_call(conn, deadline)?;
        let writing = call.write(service, &root, version)?;
        Ok(
            match call.change(&writing, &root, stage, &path, old.as_deref())? {
                crate::git::Changed::Done(version) => Reply::GitChanged { worktree, version },
                crate::git::Changed::Refused(message) => Reply::Error {
                    code: "git_failed".into(),
                    message,
                    decision: None,
                },
            },
        )
    }

    /// The stored record of a request, if it is this caller's.
    fn recorded(
        &self,
        ledger: Ledger,
        workspace: &str,
        request: Uuid,
        digest: Option<&str>,
    ) -> Outcome<Option<Recorded>> {
        let found = lock(&self.shared.store)
            .job(ledger, &request.to_string())
            .map_err(|_| "internal")?;
        let Some(found) = found else {
            return Ok(None);
        };
        let own = found.principal == self.principal && found.workspace == workspace;
        match digest {
            Some(d) if !own || found.digest != d => Err("idempotency_conflict"),
            None if !own => Ok(None),
            _ => Ok(Some(found)),
        }
    }

    /// What is known about a commit, in memory first because it has the output.
    fn git_commit_known(
        &self,
        workspace: &str,
        request: Uuid,
        digest: Option<&str>,
        wait: (Instant, &UnixStream),
    ) -> Outcome<Option<Reply>> {
        let Some(found) = self.recorded(Ledger::Commits, workspace, request, digest)? else {
            return Ok(None);
        };
        let gone = || poimen_local::disconnected(wait.1).unwrap_or(true);
        let live =
            self.shared
                .git
                .commits
                .follow(&self.principal, workspace, request, wait.0, &gone);
        let commit = live.unwrap_or(git::GitCommitState {
            request_id: request,
            phase: match found.phase.as_str() {
                "running" => git::GitCommitPhase::Running,
                "committed" => git::GitCommitPhase::Committed,
                "failed" => git::GitCommitPhase::Failed,
                "cancelled" => git::GitCommitPhase::Cancelled,
                _ => git::GitCommitPhase::Unknown,
            },
            commit: found.result,
            output: None,
        });
        Ok(Some(Reply::GitCommit { commit }))
    }

    fn git_commit(
        &self,
        conn: &UnixStream,
        deadline: u64,
        workspace: String,
        worktree: Uuid,
        version: String,
        asked: crate::git::Commit,
    ) -> Outcome<Reply> {
        use sha2::Digest;
        self.operator(&workspace)?;
        if !asked.valid() {
            return Err("invalid_request");
        }
        let request = asked.request;
        // The environment is left out: a retry can come from another terminal.
        let bytes = serde_json::to_vec(&(worktree, &version, asked.message.trim()))
            .map_err(|_| "internal")?;
        let digest = format!("{:x}", sha2::Sha256::digest(bytes));
        let known =
            || self.git_commit_known(&workspace, request, Some(&digest), (Instant::now(), conn));
        // Before the worktree: its ID does not survive a restart, a retry does.
        if let Some(reply) = known()? {
            return Ok(reply);
        }
        let service = &self.shared.git;
        let root = service.locate(&self.principal, &workspace, worktree)?;
        let writing = self
            .git_call(conn, deadline)?
            .write(service, &root, &version);
        // The same request may have been the writer we waited for.
        if let Some(reply) = known()? {
            return Ok(reply);
        }
        let writing = writing?;
        check(deadline)?;
        let running = git::GitCommitState {
            request_id: request,
            phase: git::GitCommitPhase::Running,
            commit: None,
            output: None,
        };
        let stop = service
            .commits
            .admit(&self.principal, &workspace, request, None, running)?;
        let key = request.to_string();
        let begun = lock(&self.shared.store).begin_job(
            Ledger::Commits,
            &key,
            &self.principal,
            &workspace,
            &digest,
        );
        if begun.is_err() {
            service.commits.forget(request);
            return Err("internal");
        }
        let shared = Arc::clone(self.shared);
        let record = move |state: &git::GitCommitState| {
            let phase = match state.phase {
                git::GitCommitPhase::Committed => "committed",
                git::GitCommitPhase::Failed => "failed",
                git::GitCommitPhase::Cancelled => "cancelled",
                git::GitCommitPhase::Running | git::GitCommitPhase::Unknown => "unknown",
            };
            let saved =
                lock(&shared.store).end_job(Ledger::Commits, &key, phase, state.commit.as_deref());
            if let Err(e) = saved {
                eprintln!("poimen could not record the end of a commit: {e}");
            }
        };
        if service.start(writing, root, asked, stop, record).is_err() {
            service.commits.forget(request);
            let _ = lock(&self.shared.store).end_job(
                Ledger::Commits,
                &request.to_string(),
                "failed",
                None,
            );
            return Err("internal");
        }
        known()?.ok_or("internal")
    }

    fn keep(&mut self, worktree: Uuid, body: KeptBody) -> git::GitPage {
        let id = Uuid::now_v7();
        self.git = Some(Kept {
            id,
            since: Instant::now(),
            worktree,
            body,
        });
        git::GitPage {
            snapshot: id,
            offset: 0,
        }
    }

    fn select(&mut self, selector: Selector) -> Outcome<(&Scope, &mut watch::Reader)> {
        self.authorize(&selector.workspace)?;
        let scope = Scope {
            origin: self.machine.to_string(),
            workspace: selector.workspace,
            kind: selector.kind,
            target: selector.target,
            phase: selector.phase,
            threads: self.pane.is_none(),
            permission_epoch: 0,
            principal: self.principal.clone(),
        };
        if self.reader.as_ref().is_none_or(|(s, _)| s != &scope) {
            let next = lock(&self.shared.store)
                .watch_reader(scope.clone())
                .map_err(map_read)?;
            self.reader = Some((scope, next));
        }
        let (scope, reader) = self.reader.as_mut().ok_or("internal")?;
        Ok((scope, reader))
    }

    fn commit(
        &self,
        workspace: String,
        request_id: Uuid,
        command: Command,
        deadline: u64,
    ) -> Outcome<Reply> {
        if self.pane.is_some() {
            return Err("forbidden");
        }
        self.authorize(&workspace)?;
        let receipt = lock(&self.shared.store)
            .commit_checked(
                &self.principal,
                request_id,
                &self.machine,
                ResourceCommand::Execution { workspace, command },
                None,
                || check(deadline).is_ok(),
            )
            .map_err(|e| e.code())?;
        self.shared.control.signal();
        let _ = self.shared.patterns.try_send(());
        Ok(Reply::Committed {
            uid: receipt.uid,
            resource_version: receipt.resource_version,
            generation: receipt.generation,
        })
    }

    fn consult(
        &self,
        attempt_uid: Uuid,
        request_id: Uuid,
        action: Action,
        deadline: u64,
    ) -> Outcome<Reply> {
        let pane = self.pane.ok_or("forbidden")?;
        let workspace = pane.workspace().to_string();
        self.authorize(&workspace)?;
        let store = lock(&self.shared.store);
        let (run_uid, expected_version) = store
            .pattern_actor(pane, attempt_uid)
            .map_err(|e| e.code())?;
        self.advance_work(
            store,
            workspace,
            request_id,
            Command::Advance {
                run_uid,
                expected_version,
                action,
            },
            deadline,
        )
    }

    fn advance_work(
        &self,
        mut store: std::sync::MutexGuard<'_, crate::Store>,
        workspace: String,
        request_id: Uuid,
        command: Command,
        deadline: u64,
    ) -> Outcome<Reply> {
        let receipt = store
            .commit_checked(
                &self.principal,
                request_id,
                &self.machine,
                ResourceCommand::Execution { workspace, command },
                None,
                || check(deadline).is_ok(),
            )
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        let _ = self.shared.patterns.try_send(());
        Ok(Reply::Committed {
            uid: receipt.uid,
            resource_version: receipt.resource_version,
            generation: receipt.generation,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_pattern(
        &self,
        request_id: Uuid,
        workspace: String,
        cwd: String,
        flow: poimen_domain::flow::Flow,
        input_revision: String,
        goal: String,
        source_revision: Option<Uuid>,
        deadline: u64,
    ) -> Outcome<Reply> {
        let shared = self.shared;
        if self.pane.is_some() {
            return Err("forbidden");
        }
        flow.require_supported_version(poimen_domain::flow::VERSION_V2)
            .map_err(|_| "unsupported_flow_version")?;
        if flow.is_event_driven() {
            return Err("invalid_graph");
        }
        self.authorize(&workspace)?;
        let (profile, catalog) = super::patterns::catalog(shared, &cwd, &flow)?;
        let mut compiled = crate::controllers::patterns::CompiledPattern::compile(
            flow,
            &catalog.config,
            &input_revision,
            &goal,
        )
        .map_err(|_| "invalid_graph")?;
        compiled.enable(request_id, profile);
        if let Some(revision) = source_revision {
            compiled.pin_source(revision);
        }
        self.authorize(&workspace)?;
        let receipt = lock(&shared.store)
            .commit_checked(
                &self.principal,
                request_id,
                &self.machine,
                ResourceCommand::RegisterPattern {
                    workspace,
                    compiled: Box::new(compiled),
                },
                None,
                || check(deadline).is_ok(),
            )
            .map_err(|e| e.code())?;
        shared.control.signal();
        let _ = shared.patterns.try_send(());
        Ok(Reply::Committed {
            uid: receipt.uid,
            resource_version: receipt.resource_version,
            generation: receipt.generation,
        })
    }

    fn dispatch(&mut self, conn: &UnixStream, deadline: u64, op: Operation) -> Outcome<Reply> {
        check(deadline)?;
        let shared = self.shared;
        match op {
            Operation::FlowLibrary {
                workspace,
                scope,
                command,
            } => self.library(&workspace, scope, command, deadline),
            Operation::ClientManage { workspace, command } => {
                self.operator(&workspace)?;
                super::clients::manage(shared, workspace, command)
            }
            Operation::PatternStart {
                request_id,
                workspace,
                cwd,
                flow,
                input_revision,
                goal,
            } => self.start_pattern(
                request_id,
                workspace,
                cwd,
                flow,
                input_revision,
                goal,
                None,
                deadline,
            ),
            Operation::PatternResume {
                workspace,
                request_id,
                run_uid,
                expected_version,
            } => {
                self.authorize(&workspace)?;
                if lock(&shared.store)
                    .resource(run_uid)
                    .map_err(|e| e.code())?
                    .spec
                    .get("pattern")
                    .is_none()
                {
                    return Err("invalid_request");
                }
                self.commit(
                    workspace,
                    request_id,
                    Command::Advance {
                        run_uid,
                        expected_version,
                        action: Action::Resume,
                    },
                    deadline,
                )
            }
            Operation::PatternOutput {
                workspace,
                run_uid,
                node,
            } => {
                if self.pane.is_some() {
                    return Err("forbidden");
                }
                self.authorize(&workspace)?;
                let output = lock(&shared.store)
                    .accepted_output(
                        workspace.parse().map_err(|_| "invalid_request")?,
                        run_uid,
                        &node,
                    )
                    .map_err(|e| e.code())?;
                Ok(Reply::PatternValue {
                    run_uid,
                    node,
                    attempt_uid: output.attempt_uid,
                    input_revision: output.input_revision,
                    format: output.format,
                    payload: output.payload,
                    sha256: output.sha256,
                })
            }
            Operation::PatternSubmit {
                attempt_uid,
                input_revision,
                format,
                payload,
                sha256,
            } => {
                let pane = self.pane.ok_or("forbidden")?;
                self.authorize(&pane.workspace().to_string())?;
                let output = crate::store::patterns::Output {
                    attempt_uid,
                    input_revision,
                    format,
                    payload,
                    sha256,
                };
                let store = lock(&shared.store);
                check(deadline)?;
                store.submit_pattern(pane, &output).map_err(|e| e.code())?;
                Ok(Reply::PatternSubmitted {
                    attempt_uid,
                    sha256: output.sha256,
                })
            }
            Operation::WorkQuestion {
                workspace,
                question_uid,
            } => {
                self.authorize(&workspace)?;
                let store = lock(&shared.store);
                let question = store
                    .question(&workspace, question_uid)
                    .map_err(|e| e.code())?;
                if let Some(pane) = self.pane {
                    store
                        .pattern_actor(pane, question.attempt_uid)
                        .map_err(|_| "forbidden")?;
                }
                Ok(Reply::Question { question })
            }
            Operation::WorkAnswer {
                workspace,
                question_uid,
                request_id,
                text,
            } => {
                if self.pane.is_some() {
                    return Err("forbidden");
                }
                self.authorize(&workspace)?;
                let store = lock(&shared.store);
                let question = store
                    .question(&workspace, question_uid)
                    .map_err(|e| e.code())?;
                let run = store.resource(question.run_uid).map_err(|e| e.code())?;
                let command = Command::Advance {
                    run_uid: run.uid,
                    expected_version: run.resource_version,
                    action: Action::Answer { question_uid, text },
                };
                self.advance_work(store, workspace, request_id, command, deadline)
            }
            Operation::WorkAsk {
                attempt_uid,
                request_id,
                text,
            } => self.consult(
                attempt_uid,
                request_id,
                Action::Ask {
                    uid: request_id,
                    attempt_uid,
                    text,
                },
                deadline,
            ),
            Operation::PatternConsult {
                attempt_uid,
                request_id,
                evidence_ref,
            } => self.consult(
                attempt_uid,
                request_id,
                Action::Consult {
                    uid: request_id,
                    attempt_uid,
                    evidence_ref,
                },
                deadline,
            ),
            Operation::Apply {
                workspace,
                request_id,
                plan,
            } => self.commit(workspace, request_id, Command::Create(plan), deadline),
            Operation::Cancel {
                workspace,
                request_id,
                run_uid,
                expected_version,
            } => self.commit(
                workspace,
                request_id,
                Command::Advance {
                    run_uid,
                    expected_version,
                    action: Action::Cancel,
                },
                deadline,
            ),
            Operation::GetResource { workspace, uid } => {
                self.authorize(&workspace)?;
                let resource = lock(&shared.store).resource(uid).map_err(|e| e.code())?;
                if resource.workspace != workspace
                    || resource.owner_machine != self.machine.as_str()
                    || (self.pane.is_some()
                        && resource
                            .spec
                            .contains_key(poimen_domain::thread::THREAD_MARK))
                {
                    return Err("not_found");
                }
                Ok(Reply::Resource { resource })
            }
            Operation::AttentionRead { workspace, uid } => {
                self.authorize(&workspace)?;
                self.thread_operator()?;
                let mut store = lock(&shared.store);
                let found = store.resource(uid).map_err(|e| e.code())?;
                if found.workspace != workspace || found.kind != crate::store::threads::ATTENTION {
                    return Err("not_found");
                }
                let resource = store
                    .read_attention(&self.machine, uid)
                    .map_err(|e| e.code())?;
                drop(store);
                shared.control.signal();
                Ok(Reply::Resource { resource })
            }
            Operation::NativeAccounts { account } => self.native_accounts(account.as_deref()),
            Operation::NativeModels { account } => self.native_models(&account, deadline),
            Operation::AccountQuota {
                provider,
                account,
                refresh,
            } => {
                self.thread_operator()?;
                let accounts = shared.quota.query(
                    shared.cfg.owner_uid,
                    provider.as_deref(),
                    account.as_deref(),
                    refresh,
                )?;
                let store = lock(&shared.store);
                for rep in &accounts {
                    if !rep.stale && rep.observed_at_ms.is_some() {
                        let _ = store.record_quota_sample(rep);
                    }
                }
                Ok(Reply::AccountQuota { accounts })
            }
            Operation::AccountUsageHistory {
                provider,
                account,
                range,
                group_by,
                tz_offset_mins,
                as_of_ms,
            } => {
                self.thread_operator()?;
                let root = poimen_config::config_root(
                    std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                    std::env::var_os("HOME").as_deref(),
                )
                .map_err(|_| "config_root_error")?;
                let all = poimen_config::accounts::load_accounts(
                    &poimen_config::accounts::accounts_file(&root),
                )
                .map_err(|_| "accounts_unreadable")?;
                let selected: Vec<poimen_config::accounts::Account> =
                    if let Some(sel) = account.as_deref() {
                        let found = all
                            .iter()
                            .find(|a| a.active() && a.alias == sel)
                            .or_else(|| all.iter().find(|a| a.id == sel))
                            .ok_or("account_not_found")?;
                        if let Some(p) = provider.as_deref()
                            && found.provider != p
                        {
                            return Err("account_provider_mismatch");
                        }
                        vec![found.clone()]
                    } else {
                        all.into_iter()
                            .filter(|a| {
                                a.active() && provider.as_deref().is_none_or(|p| a.provider == p)
                            })
                            .collect()
                    };
                let now_ms = as_of_ms.unwrap_or_else(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i64)
                });
                let history = crate::store::quota_history::build_history_report(
                    &lock(&shared.store),
                    &selected,
                    range,
                    group_by,
                    tz_offset_mins,
                    now_ms,
                )
                .map_err(|_| "storage_error")?;
                Ok(Reply::AccountUsageHistory {
                    history: Box::new(history),
                })
            }
            Operation::AccountQuotaHistoryClear { account } => {
                self.thread_operator()?;
                let resolved_id = if let Some(sel) = account.as_deref() {
                    let root = poimen_config::config_root(
                        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                        std::env::var_os("HOME").as_deref(),
                    )
                    .map_err(|_| "config_root_error")?;
                    let all = poimen_config::accounts::load_accounts(
                        &poimen_config::accounts::accounts_file(&root),
                    )
                    .map_err(|_| "accounts_unreadable")?;
                    let found = all
                        .iter()
                        .find(|a| a.active() && a.alias == sel)
                        .or_else(|| all.iter().find(|a| a.id == sel))
                        .ok_or("account_not_found")?;
                    Some(found.id.clone())
                } else {
                    None
                };
                let deleted = lock(&shared.store)
                    .clear_quota_samples(resolved_id.as_deref())
                    .map_err(|_| "storage_error")?;
                Ok(Reply::AccountQuotaHistoryCleared { deleted })
            }
            Operation::ListResources {
                selector,
                continuation,
            } => {
                let (scope, reader) = self.select(selector)?;
                let page = reader
                    .list(scope, continuation.as_deref())
                    .map_err(map_read)?;
                Ok(Reply::Resources { page })
            }
            Operation::Watch {
                selector,
                cursor,
                watch_id,
                wait_ms,
            } => {
                if wait_ms > v2::MAX_WAIT_MS {
                    return Err("invalid_request");
                }
                let until = Instant::now()
                    + Duration::from_millis((wait_ms as u64).min(deadline.saturating_sub(now()?)));
                let key = (self.principal.clone(), selector.workspace.clone(), watch_id);
                let (lineage, pane, client) = (self.lineage, self.pane, self.client);
                let (scope, reader) = self.select(selector)?;
                let seen = shared.control.wait(conn, key, until, || {
                    check(deadline)?;
                    if !client && peer_pane(shared, lineage) != Ok(pane) {
                        return Err("forbidden");
                    }
                    let frame = reader.watch(scope, &cursor).map_err(map_read)?;
                    Ok(frame.map(|frame| Reply::Watched { frame: Some(frame) }))
                })?;
                Ok(seen.unwrap_or(Reply::Watched { frame: None }))
            }
            Operation::CancelWatch {
                workspace,
                watch_id,
            } => {
                self.authorize(&workspace)?;
                check(deadline)?;
                Ok(Reply::WatchCancelled {
                    found: shared
                        .control
                        .cancel(&(self.principal.clone(), workspace, watch_id)),
                })
            }
            Operation::GitOpen { workspace, root } => {
                self.authorize(&workspace)?;
                let (root, own) = match (self.pane, root) {
                    (Some(pane), None) => (self.agent_root(pane)?, true),
                    (Some(_), Some(_)) => return Err("forbidden"),
                    (None, None) => return Err("invalid_request"),
                    (None, Some(root)) => {
                        use std::os::unix::ffi::OsStringExt;
                        let bytes = root.bytes().ok_or("invalid_request")?;
                        (std::ffi::OsString::from_vec(bytes).into(), false)
                    }
                };
                let worktrees =
                    self.git_call(conn, deadline)?
                        .open(&self.principal, &workspace, &root, own)?;
                Ok(Reply::GitWorktrees { worktrees })
            }
            Operation::GitStatus {
                workspace,
                worktree,
                base_rev,
                page,
            } => self.git_status(conn, deadline, &workspace, worktree, base_rev, page),
            Operation::GitDiff {
                workspace,
                worktree,
                path,
                renamed_from,
                section,
                base_rev,
                max_bytes,
                page,
            } => self.git_diff(
                conn,
                deadline,
                &workspace,
                worktree,
                (path, renamed_from, section, base_rev, max_bytes),
                page,
            ),
            Operation::GitStage {
                workspace,
                worktree,
                version,
                path,
                renamed_from,
            } => self.git_change(
                conn,
                deadline,
                true,
                &workspace,
                worktree,
                &version,
                &path,
                renamed_from.as_ref(),
            ),
            Operation::GitUnstage {
                workspace,
                worktree,
                version,
                path,
                renamed_from,
            } => self.git_change(
                conn,
                deadline,
                false,
                &workspace,
                worktree,
                &version,
                &path,
                renamed_from.as_ref(),
            ),
            Operation::GitCommit {
                workspace,
                worktree,
                version,
                request_id,
                message,
                env,
            } => self.git_commit(
                conn,
                deadline,
                workspace,
                worktree,
                version,
                crate::git::Commit {
                    request: request_id,
                    message,
                    env,
                },
            ),
            Operation::GitCommitStatus {
                workspace,
                request_id,
                wait_ms,
            } => {
                self.operator(&workspace)?;
                if wait_ms > v2::MAX_WAIT_MS {
                    return Err("invalid_request");
                }
                let wait = (wait_ms as u64).min(deadline.saturating_sub(now()?));
                let until = Instant::now() + Duration::from_millis(wait);
                self.git_commit_known(&workspace, request_id, None, (until, conn))?
                    .ok_or("not_found")
            }
            Operation::GitCommitCancel {
                workspace,
                request_id,
            } => {
                self.operator(&workspace)?;
                shared
                    .git
                    .commits
                    .cancel(&self.principal, &workspace, request_id);
                self.git_commit_known(&workspace, request_id, None, (Instant::now(), conn))?
                    .ok_or("not_found")
            }
            Operation::FilesOpen { workspace, root } => self.files_open(&workspace, root),
            Operation::FilesList {
                workspace,
                root,
                path,
                page,
            } => self.files_list((conn, deadline), &workspace, root, path, page),
            Operation::FilesFind {
                workspace,
                root,
                query,
                page,
            } => self.files_find((conn, deadline), &workspace, root, query, page),
            Operation::FilesRead {
                workspace,
                root,
                path,
                page,
            } => self.files_read((conn, deadline), &workspace, root, &path, page),
            Operation::FilesSave {
                workspace,
                root,
                path,
                version,
                data,
                last,
                page,
            } => self.files_save(&workspace, root, &path, version, (data, last), page),
            Operation::ArtifactManifest { .. } | Operation::ArtifactChunk { .. } => {
                Err("unsupported_capability")
            }
            Operation::FanoutDiscard {
                fanout,
                attempts,
                confirm,
            } => self.fanout_discard(deadline, fanout, &attempts, confirm.as_deref()),
            Operation::FanoutPick {
                fanout,
                attempt,
                confirm,
                title,
                description,
                draft,
                env,
            } => self.fanout_pick(
                conn,
                deadline,
                fanout,
                attempt,
                confirm.as_deref(),
                title,
                description,
                draft,
                env,
            ),
            Operation::FanoutStart {
                workspace,
                request_id,
                cwd,
                task,
                attempts,
                checks,
            } => self.fanout_start(
                deadline, &workspace, request_id, &cwd, &task, attempts, checks,
            ),
            Operation::FanoutGet { fanout } => self.fanout_get(fanout),
            Operation::FanoutList { workspace } => self.fanout_list(workspace.as_deref()),
            Operation::FanoutCancel { fanout } => self.fanout_cancel(deadline, fanout),
            Operation::PullPrepare {
                workspace,
                worktree,
                remote,
                base,
                title,
                description,
                env,
            } => self.pull_prepare(
                (conn, deadline),
                &workspace,
                worktree,
                Asked {
                    remote,
                    base,
                    title,
                    description,
                    env,
                    pending: false,
                },
            ),
            Operation::PullPublish {
                workspace,
                worktree,
                version,
                request_id,
                remote,
                base,
                title,
                description,
                draft,
                env,
            } => self.pull_publish(
                (conn, deadline),
                workspace,
                worktree,
                (request_id, version, draft),
                Asked {
                    remote: Some(remote),
                    base: Some(base),
                    title: Some(title),
                    description: Some(description),
                    env,
                    pending: false,
                },
            ),
            Operation::PullPublishStatus {
                workspace,
                request_id,
                wait_ms,
            } => {
                self.operator(&workspace)?;
                if wait_ms > v2::MAX_WAIT_MS {
                    return Err("invalid_request");
                }
                let wait = (wait_ms as u64).min(deadline.saturating_sub(now()?));
                let until = Instant::now() + Duration::from_millis(wait);
                self.publication_known(&workspace, request_id, None, (until, conn))?
                    .ok_or("not_found")
            }
            Operation::PullPublishCancel {
                workspace,
                request_id,
            } => {
                self.operator(&workspace)?;
                let jobs = &shared.git.publications;
                jobs.cancel(&self.principal, &workspace, request_id);
                self.publication_known(&workspace, request_id, None, (Instant::now(), conn))?
                    .ok_or("not_found")
            }
            Operation::PullPropose {
                workspace,
                worktree,
                title,
                description,
            } => self.pull_propose((conn, deadline), &workspace, worktree, &title, &description),
            Operation::PullLinks {
                workspace,
                worktree,
                add,
                remove,
            } => self.pull_links(
                (conn, deadline),
                &workspace,
                worktree,
                add.as_deref(),
                remove.as_deref(),
            ),
            Operation::ThreadCreate {
                workspace,
                request_id,
                title,
                cwd,
                role,
                mode,
                account,
            } => self.thread_create(
                deadline,
                &workspace,
                request_id,
                &title,
                &cwd,
                role.as_deref(),
                mode,
                account.as_deref(),
            ),
            Operation::ThreadAccess { thread, vendor } => {
                self.thread_access(thread, vendor.as_deref())
            }
            Operation::ThreadSetMode { thread, mode } => {
                self.thread_set_mode(deadline, thread, mode)
            }
            Operation::ThreadGet { thread } => self.thread_get(thread),
            Operation::ThreadHandoff {
                thread,
                vendor,
                submit,
            } => self.thread_handoff(deadline, thread, &vendor, submit),
            Operation::ThreadContext { thread, command } => {
                self.thread_context(conn, deadline, thread, command)
            }
            Operation::ThreadUsage { thread } => self.thread_usage(thread),
            Operation::ThreadCheckpoints { thread } => self.thread_checkpoints(thread),
            Operation::ThreadRestore {
                thread,
                source,
                edge,
                path,
                confirm,
            } => self.thread_restore(
                conn,
                deadline,
                thread,
                source,
                edge,
                path.as_deref(),
                confirm.as_deref(),
            ),
            Operation::ThreadDiff { thread, turn } => self.thread_diff(deadline, thread, turn),
            Operation::ThreadContinue { thread, text } => {
                self.thread_continue(thread, text.as_deref())
            }
            Operation::ThreadFork {
                thread,
                request_id,
                turn,
                title,
                worktree,
            } => self.thread_fork(deadline, thread, request_id, turn, &title, worktree),
            Operation::ThreadList { workspace, before } => {
                self.thread_list(workspace.as_deref(), before)
            }
            Operation::ThreadRead {
                thread,
                after,
                wait_ms,
            } => self.thread_read(conn, deadline, thread, after, wait_ms),
            Operation::ThreadRename { thread, title } => {
                self.thread_rename(deadline, thread, &title)
            }
            Operation::ThreadDelete { thread } => self.thread_delete(deadline, thread),
            Operation::ThreadSend {
                thread,
                request_id,
                vendor,
                text,
            } => self.thread_send(deadline, thread, request_id, vendor.as_deref(), &text, None),
            Operation::ThreadSendAttached {
                thread,
                request_id,
                vendor,
                text,
                attachments,
            } => self.thread_send(
                deadline,
                thread,
                request_id,
                vendor.as_deref(),
                &text,
                Some(&attachments),
            ),
            Operation::AttachmentBegin {
                uid,
                message_uid,
                size,
                sha256,
            } => self.attachment_begin(crate::AttachmentUpload {
                uid,
                message_uid,
                size,
                sha256,
            }),
            Operation::AttachmentAppend { uid, offset, data } => {
                self.attachment_append(uid, offset, &data)
            }
            Operation::ThreadQueue {
                thread,
                after,
                seen,
                wait_ms,
            } => self.thread_queue(conn, deadline, thread, after, seen, wait_ms),
            Operation::ThreadMessageEdit {
                thread,
                message,
                version,
                text,
            } => self.thread_message_edit(deadline, thread, message, version, &text),
            Operation::ThreadMessageRemove { thread, message } => {
                self.thread_message_remove(deadline, thread, message)
            }
            Operation::ThreadQueueClear { thread, version } => {
                self.thread_queue_clear(deadline, thread, version)
            }
            Operation::ThreadQueueResume { thread, version } => {
                self.thread_queue_resume(deadline, thread, version)
            }
            Operation::ThreadInterrupt { thread, turn } => {
                self.thread_interrupt(deadline, thread, turn)
            }
            Operation::ThreadClose { thread } => self.thread_close(deadline, thread),
            Operation::ThreadSteer {
                thread,
                turn,
                request_id,
                text,
            } => self.thread_steer(deadline, thread, turn, request_id, &text),
            Operation::ThreadRequests {
                thread,
                resolved,
                after,
                wait_ms,
            } => self.thread_requests(conn, deadline, thread, resolved, after, wait_ms),
            Operation::ThreadAnswer {
                thread,
                request,
                request_id,
                answer,
            } => self.thread_answer(deadline, thread, request, request_id, &answer),
            Operation::ResolvePane { pane } => {
                let target = pane.parse::<PaneId>().map_err(|_| "invalid_request")?;
                self.authorize(&target.workspace().to_string())?;
                let ResponseBody::Info { info } = handle_resolve_pane(shared, target) else {
                    return Err("unknown_pane");
                };
                let topo = info.topology.ok_or("unknown_pane")?;
                Ok(Reply::Panel {
                    pane: topo.pane.to_string(),
                    workspace: topo.workspace.to_string(),
                    tab: topo.tab.to_string(),
                    machine: topo.machine.to_string(),
                    session: info.id.to_string(),
                })
            }
        }
    }
}

/// A paired client acts for the operator, and only after its grant was checked.
pub(super) struct Client<'a>(Session<'a>);

impl<'a> Client<'a> {
    pub(super) fn new(shared: &'a Arc<Shared>) -> Self {
        Client(Session {
            shared,
            lineage: &[],
            pane: None,
            principal: format!("uid:{}/operator", shared.cfg.owner_uid),
            machine: lock(&shared.registry).topology.machine().clone(),
            reader: None,
            git: None,
            library_upload: None,
            client: true,
        })
    }

    pub(super) fn call(&mut self, conn: &UnixStream, timeout_ms: u64, op: Operation) -> Reply {
        let deadline = match now() {
            Ok(now) => now.saturating_add(timeout_ms.clamp(1, v2::MAX_DEADLINE_MS)),
            Err(code) => return error(code),
        };
        self.0.dispatch(conn, deadline, op).unwrap_or_else(error)
    }
}

pub(super) fn error(code: &str) -> Reply {
    Reply::Error {
        code: code.into(),
        message: reason(code).into(),
        decision: None,
    }
}

fn reason(code: &str) -> &str {
    match code {
        "unsupported_capability" => "method not available on this connection",
        "forbidden" => "outside the authenticated workspace or role",
        "cursor_expired" => "discard the partial view and list again",
        "deadline_expired" => "local deadline expired",
        "watch_cancelled" => "observation cancelled, execution unchanged",
        "conflict" => "read the current version before retrying",
        "frame_too_large" => "control frame exceeds 65536 bytes",
        "not_found" => "workspace or resource not found",
        "resource_capacity" => "too many operations in progress, try again later",
        "git_unavailable" => "the daemon cannot run Git",
        "git_failed" => "Git reported an error for this worktree",
        "unreadable_file" => "not a readable regular file inside the worktree",
        "unwritable_file" => {
            "not a file that can be replaced: check its permissions, owner and hard links"
        }
        "storage_full" => "no space left to save, the file was not changed",
        "idempotency_conflict" => "request ID already used with different arguments",
        "no_branch" => "HEAD is not on a branch",
        "no_remote" => "no such remote, or several and none is called origin",
        "unsupported_remote" => "the remote's address does not name a repository on a web host",
        "branch_is_base" => "create a branch first, this one is the base",
        "base_unknown" => "this clone does not have the base branch, fetch it first",
        "nothing_to_publish" => "the branch has no commits of its own",
        "invalid_link" => "not the https address of a pull request or an issue",
        "invalid_text" => {
            "needs a title of one line up to 256 characters and a plain description up to 16 KiB"
        }
        "clients_disabled" => "the client listener is disabled or not ready",
        "client_busy" => "this connection already has a call running: wait for its answer",
        "client_forbidden" => "this client's grant does not allow that operation in this workspace",
        "vendor_required" => "the first message of a conversation has to name its vendor",
        "unknown_vendor" => "no enabled vendor with this name in your configuration",
        "agent_not_found" => {
            "the program of this vendor is not installed or not in the PATH of the daemon, so nothing was sent"
        }
        "not_structured" => "this vendor has no `acp_mode`, so it only runs in a terminal",
        "unknown_role" => "no role with this name in your configuration or in the project",
        "mode_above_ceiling" => "this machine or the role of the conversation does not allow it",
        "mode_unavailable" => {
            "this agent does not have the permission mode that applies, so nothing was sent"
        }
        "mode_unclassified" => {
            "with a ceiling, the `acp_mode` of the vendor also has to be in its `acp_modes`"
        }
        "steering_unsupported" => "this agent takes no corrections, so nothing was sent or queued",
        "not_ready" => "the agent is still starting, so nothing was sent or queued",
        "invalid_option" => "the agent did not offer this option",
        "invalid_answer" => "the answer does not fit what the agent asked",
        "invalid_config" => "your configuration cannot be read, run `poimen config check`",
        "message_too_large" => "a message takes up to 60 KiB as JSON",
        "queue_full" => "this conversation already has 50 messages waiting",
        "quota_exceeded" => "no space for conversations: delete one or raise `threads.quota_mib`",
        "busy" => "deleted, but a reader still uses the old files: repeat the request",
        "already_running" => "this branch is already being published",
        "gh_missing" => "the GitHub CLI `gh` is not on the PATH",
        "gh_signed_out" => "`gh` has no valid session for this host, run `gh auth login`",
        "gh_forbidden" => "your GitHub account cannot see this repository",
        "gh_failed" => "GitHub did not give a usable answer, try again later",
        "fanout_attempts" => "a fan-out takes 2 to 8 attempts",
        "fanout_base_dirty" => "commit or stash the changes of the repository first",
        "fanout_base_detached" => "HEAD is not on a branch, check one out first",
        "fanout_base_unborn" => "the repository has no commit yet",
        "not_a_repository" => "this folder is not in a Git repository",
        _ => code,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    id: u64,
    deadline_ms: u64,
    operation: serde_json::Value,
}

pub(super) fn serve(shared: &Arc<Shared>, conn: &mut UnixStream, lineage: &[u32], id: u64) {
    let Ok(pane) = peer_pane(shared, lineage) else {
        let _ = super::send(
            conn,
            id,
            super::err(ErrorCode::PermissionDenied, "unverified session"),
        );
        return;
    };
    let capabilities: Vec<String> = v2::CAPABILITIES
        .iter()
        .copied()
        .filter(|m| {
            pane.is_none()
                || !m.starts_with("thread_")
                    && !m.starts_with("attachment_")
                    && !m.starts_with("attention_")
                    && !m.starts_with("fanout_")
                    && !matches!(
                        *m,
                        "apply"
                            | "cancel"
                            | "pattern_start"
                            | "pattern_resume"
                            | "pattern_output"
                            | "work_answer"
                            | "git_stage"
                            | "git_unstage"
                            | "git_commit"
                            | "git_commit_status"
                            | "git_commit_cancel"
                            | "files_save"
                            | "pull_prepare"
                            | "pull_links"
                            | "pull_publish"
                            | "pull_publish_status"
                            | "pull_publish_cancel"
                    )
        })
        .map(str::to_string)
        .collect();
    if conn
        .set_write_timeout(Some(Duration::from_secs(2)))
        .is_err()
    {
        return;
    }
    let hello = HelloResponse {
        capabilities: capabilities.clone(),
        response: poimen_protocol::Response {
            id,
            body: ResponseBody::HelloOk { version: 2 },
        },
    };
    if write_frame(conn, &hello).is_err() {
        return;
    }
    let principal = match pane {
        Some(p) => format!("uid:{}/pane:{p}", shared.cfg.owner_uid),
        None => format!("uid:{}/operator", shared.cfg.owner_uid),
    };
    let mut session = Session {
        shared,
        lineage,
        pane,
        principal,
        machine: lock(&shared.registry).topology.machine().clone(),
        reader: None,
        git: None,
        library_upload: None,
        client: false,
    };
    loop {
        let incoming: Envelope = match read_frame(conn) {
            Ok(r) => r,
            Err(FrameError::TooLarge(_)) => {
                let _ = write_frame(
                    conn,
                    &Response {
                        id: 0,
                        result: error("frame_too_large"),
                    },
                );
                return;
            }
            Err(FrameError::Json(_)) => {
                if write_frame(
                    conn,
                    &Response {
                        id: 0,
                        result: error("invalid_request"),
                    },
                )
                .is_err()
                {
                    return;
                }
                continue;
            }
            Err(_) => return,
        };
        let id = incoming.id;
        let result = match incoming.operation.get("method").and_then(|v| v.as_str()) {
            None => error("invalid_request"),
            Some(method) if !capabilities.iter().any(|c| c == method) => {
                error("unsupported_capability")
            }
            Some(_) => match serde_json::from_value(incoming.operation) {
                Ok(operation) => session
                    .dispatch(conn, incoming.deadline_ms, operation)
                    .unwrap_or_else(error),
                Err(_) => error("invalid_request"),
            },
        };
        match write_frame(conn, &Response { id, result }) {
            Ok(()) => {}
            Err(FrameError::TooLarge(_)) => {
                if write_frame(
                    conn,
                    &Response {
                        id,
                        result: error("frame_too_large"),
                    },
                )
                .is_err()
                {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}
