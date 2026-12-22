//! Authenticated local v2. Each connection owns at most one SQLite snapshot.
//! Replies, waits and cursor checks never hold the writer across socket I/O.
use super::{Shared, handle_resolve_pane, lock, peer_pane};
use crate::{
    ResourceCommand,
    watch::{self, Scope, Source},
};
use poimen_domain::{
    lifecycle::{Action, Command},
    topology::{MachineId, PaneId, WorkspaceId},
};
use poimen_local::deadline::monotonic_ms;
use poimen_protocol::{
    ErrorCode, FrameError, HelloResponse, ResponseBody, read_frame,
    v2::{self, Operation, Reply, Response, Selector},
    write_frame,
};
use std::{
    collections::BTreeMap,
    os::unix::net::UnixStream,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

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
        mut read: impl FnMut() -> Outcome<Option<watch::Frame>>,
    ) -> Outcome<Reply> {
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
                Ok(Some(frame)) => break Ok(Reply::Watched { frame: Some(frame) }),
                Ok(None) => {}
            }
            if Instant::now() >= until {
                break Ok(Reply::Watched { frame: None });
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
fn check(deadline: u64) -> Outcome<()> {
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
    shared: &'a Shared,
    lineage: &'a [u32],
    pane: Option<PaneId>,
    principal: String,
    machine: MachineId,
    reader: Option<(Scope, watch::Reader)>,
}

impl Session<'_> {
    fn authorize(&self, workspace: &str) -> Outcome<()> {
        let id = workspace
            .parse::<WorkspaceId>()
            .map_err(|_| "invalid_request")?;
        if id.to_string() != workspace {
            return Err("invalid_request");
        }
        if self.pane.is_some_and(|p| p.workspace() != id)
            || peer_pane(self.shared, self.lineage) != Ok(self.pane)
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

    fn select(&mut self, selector: Selector) -> Outcome<(&Scope, &mut watch::Reader)> {
        self.authorize(&selector.workspace)?;
        let scope = Scope {
            origin: self.machine.to_string(),
            workspace: selector.workspace,
            kind: selector.kind,
            target: selector.target,
            phase: selector.phase,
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

    fn dispatch(&mut self, conn: &UnixStream, deadline: u64, op: Operation) -> Outcome<Reply> {
        check(deadline)?;
        let shared = self.shared;
        match op {
            Operation::PatternStart {
                request_id,
                workspace,
                cwd,
                flow,
                input_revision,
                goal,
            } => {
                if self.pane.is_some() {
                    return Err("forbidden");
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
                {
                    return Err("not_found");
                }
                Ok(Reply::Resource { resource })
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
                let lineage = self.lineage;
                let pane = self.pane;
                let (scope, reader) = self.select(selector)?;
                shared.control.wait(conn, key, until, || {
                    check(deadline)?;
                    if peer_pane(shared, lineage) != Ok(pane) {
                        return Err("forbidden");
                    }
                    reader.watch(scope, &cursor).map_err(map_read)
                })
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

fn error(code: &str) -> Reply {
    let message = match code {
        "unsupported_capability" => "method not available on this connection",
        "forbidden" => "outside the authenticated workspace or role",
        "cursor_expired" => "discard the partial view and list again",
        "deadline_expired" => "local deadline expired",
        "watch_cancelled" => "observation cancelled, execution unchanged",
        "conflict" => "read the current version before retrying",
        "frame_too_large" => "control frame exceeds 65536 bytes",
        "not_found" => "workspace or resource not found",
        "idempotency_conflict" => "request ID already used with different arguments",
        _ => code,
    };
    Reply::Error {
        code: code.into(),
        message: message.into(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    id: u64,
    deadline_ms: u64,
    operation: serde_json::Value,
}

pub(super) fn serve(shared: &Shared, conn: &mut UnixStream, lineage: &[u32], id: u64) {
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
                || !matches!(
                    *m,
                    "apply"
                        | "cancel"
                        | "pattern_start"
                        | "pattern_resume"
                        | "pattern_output"
                        | "work_answer"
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
