//! Daemon handlers for operator-approved project worktree scripts (P70 / #343).
//!
//! Every script runs as a normal managed session via `handle_create`, which enforces real memory
//! admission (`ResourceGovernor`) and captures live VT output inside a holder. Closing the session
//! invokes full process-scope cleanup so background descendants are terminated.

use super::{Shared, err, handle_create, lock, refresh_entry};
use crate::adapters::worktree_scripts::{
    WorktreeScriptAuthError, check_worktree_cleanup_safety, git_repo_root, safe_remove_worktree,
    verify_worktree_script_approval,
};
use poimen_config::{Config, WorktreeScriptKind};
use poimen_domain::session::{ExitStatus, SessionId, State as SessionState};
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody,
};
use poimen_protocol::{ErrorCode, RequestBody, ResponseBody, WorktreeScriptInfo, read_frame};
use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const MAX_OUTPUT_TAIL_BYTES: usize = 4096;

fn config_root() -> Result<PathBuf, String> {
    poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| e.to_string())
}

fn load_repo_config(
    shared: &Shared,
    cwd: &str,
) -> Result<(PathBuf, PathBuf, Config), (ErrorCode, String)> {
    let cwd_path = Path::new(cwd);
    if cwd.trim().is_empty() || !cwd_path.is_dir() {
        return Err((
            ErrorCode::InvalidRequest,
            format!("invalid repository directory: {cwd:?}"),
        ));
    }
    let repo_root = git_repo_root(cwd_path).map_err(|e| (ErrorCode::InvalidRequest, e))?;
    let checkout_top = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd_path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()))
        .and_then(|p| p.canonicalize().ok())
        .unwrap_or_else(|| repo_root.clone());
    let root = config_root().map_err(|e| (ErrorCode::Internal, e))?;
    let project_file = checkout_top.join(".poimen").join("config.toml");
    let loaded = poimen_config::load(&root, Some(&project_file), shared.cfg.owner_uid)
        .map_err(|e| (ErrorCode::InvalidRequest, format!("config error: {e}")))?;
    Ok((repo_root, checkout_top, loaded.config))
}

fn parse_kind(raw: &str) -> Result<WorktreeScriptKind, (ErrorCode, String)> {
    WorktreeScriptKind::parse(raw).ok_or_else(|| {
        (
            ErrorCode::InvalidRequest,
            format!("unknown worktree script kind {raw:?}; expected setup, run, or cleanup"),
        )
    })
}

pub(super) fn handle(
    shared: &Shared,
    requester: &UnixStream,
    request: RequestBody,
) -> ResponseBody {
    match request {
        RequestBody::WorktreeScriptsList { cwd } => handle_list(shared, &cwd),
        RequestBody::WorktreeScriptApprove {
            cwd,
            kind,
            fingerprint,
        } => handle_approve(shared, &cwd, &kind, fingerprint.as_deref()),
        RequestBody::WorktreeScriptRevoke { cwd, kind } => handle_revoke(shared, &cwd, &kind),
        RequestBody::WorktreeScriptRun {
            cwd,
            worktree,
            kind,
            workspace,
            tab,
        } => handle_run(shared, requester, &cwd, &worktree, &kind, workspace, tab),
        _ => err(ErrorCode::InvalidRequest, "unsupported worktree request"),
    }
}

fn handle_list(shared: &Shared, cwd: &str) -> ResponseBody {
    let (repo_root, checkout_root, config) = match load_repo_config(shared, cwd) {
        Ok(v) => v,
        Err((code, msg)) => return err(code, msg),
    };
    let root_str = repo_root.to_string_lossy().into_owned();
    let approvals = match lock(&shared.store).list_worktree_script_approvals(&root_str) {
        Ok(map) => map,
        Err(e) => return err(ErrorCode::Internal, format!("store error: {e}")),
    };

    let mut scripts = Vec::new();
    for kind in WorktreeScriptKind::ALL {
        let Some(spec) = config.worktree.script(kind) else {
            continue;
        };
        let timeout_secs = spec.effective_timeout_secs(config.worktree.timeout_secs);
        let stored = approvals.get(kind.as_str()).cloned();
        match spec.fingerprint(
            &repo_root,
            &checkout_root,
            kind,
            config.worktree.timeout_secs,
        ) {
            Ok(fp) => {
                let approved = stored.as_deref() == Some(fp.as_str());
                let approval_stale = stored.is_some() && !approved;
                scripts.push(WorktreeScriptInfo {
                    kind: kind.as_str().into(),
                    program: spec.program.clone(),
                    args: spec.args.clone(),
                    timeout_secs,
                    fingerprint: Some(fp),
                    approved,
                    approval_stale,
                    error: None,
                });
            }
            Err(e) => {
                scripts.push(WorktreeScriptInfo {
                    kind: kind.as_str().into(),
                    program: spec.program.clone(),
                    args: spec.args.clone(),
                    timeout_secs,
                    fingerprint: None,
                    approved: false,
                    approval_stale: stored.is_some(),
                    error: Some(e),
                });
            }
        }
    }

    ResponseBody::WorktreeScripts {
        repo_root: root_str,
        scripts,
    }
}

fn handle_approve(
    shared: &Shared,
    cwd: &str,
    kind_raw: &str,
    expected_fingerprint: Option<&str>,
) -> ResponseBody {
    let kind = match parse_kind(kind_raw) {
        Ok(k) => k,
        Err((code, msg)) => return err(code, msg),
    };
    let (repo_root, checkout_root, config) = match load_repo_config(shared, cwd) {
        Ok(v) => v,
        Err((code, msg)) => return err(code, msg),
    };
    let Some(spec) = config.worktree.script(kind) else {
        return err(
            ErrorCode::InvalidRequest,
            format!("no worktree {} script is configured", kind.as_str()),
        );
    };
    let fingerprint = match spec.fingerprint(
        &repo_root,
        &checkout_root,
        kind,
        config.worktree.timeout_secs,
    ) {
        Ok(fp) => fp,
        Err(e) => return err(ErrorCode::InvalidRequest, e),
    };
    if let Some(expected) = expected_fingerprint
        && expected.trim() != fingerprint
    {
        return err(
            ErrorCode::InvalidState,
            format!(
                "worktree {} script changed before approval (expected {expected}, current {fingerprint})",
                kind.as_str()
            ),
        );
    }
    let root_str = repo_root.to_string_lossy().into_owned();
    if let Err(e) =
        lock(&shared.store).approve_worktree_script(&root_str, kind.as_str(), &fingerprint)
    {
        return err(ErrorCode::Internal, format!("failed to save approval: {e}"));
    }
    ResponseBody::WorktreeScriptApproved {
        repo_root: root_str,
        kind: kind.as_str().into(),
        fingerprint,
    }
}

fn handle_revoke(shared: &Shared, cwd: &str, kind_raw: &str) -> ResponseBody {
    let kind = match parse_kind(kind_raw) {
        Ok(k) => k,
        Err((code, msg)) => return err(code, msg),
    };
    let (repo_root, _, _) = match load_repo_config(shared, cwd) {
        Ok(v) => v,
        Err((code, msg)) => return err(code, msg),
    };
    let root_str = repo_root.to_string_lossy().into_owned();
    if let Err(e) = lock(&shared.store).revoke_worktree_script(&root_str, kind.as_str()) {
        return err(
            ErrorCode::Internal,
            format!("failed to revoke approval: {e}"),
        );
    }
    ResponseBody::WorktreeScriptRevoked {
        repo_root: root_str,
        kind: kind.as_str().into(),
    }
}

fn read_holder_screen_tail(session_dir: &Path, session: SessionId) -> String {
    let sock = session_dir.join("holder.sock");
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return String::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if write_request(
        &mut stream,
        &HolderRequest {
            id: 1,
            body: HolderRequestBody::Hello {
                versions: vec![1],
                session,
            },
        },
    )
    .is_err()
    {
        return String::new();
    }
    let Ok(hello): Result<HolderResponse, _> = read_frame(&mut stream) else {
        return String::new();
    };
    if !matches!(hello.body, HolderResponseBody::HelloOk { .. }) {
        return String::new();
    }
    if write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Screen,
        },
    )
    .is_err()
    {
        return String::new();
    }
    let Ok(resp): Result<HolderResponse, _> = read_frame(&mut stream) else {
        return String::new();
    };
    let HolderResponseBody::Screen { screen } = resp.body else {
        return String::new();
    };
    let joined = screen
        .lines
        .into_iter()
        .map(|row| {
            row.runs
                .into_iter()
                .map(|r| r.text)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.len() <= MAX_OUTPUT_TAIL_BYTES {
        return joined;
    }
    let mut start = joined.len() - MAX_OUTPUT_TAIL_BYTES;
    while !joined.is_char_boundary(start) && start < joined.len() {
        start += 1;
    }
    joined[start..].to_owned()
}

pub(super) fn handle_run<'a>(
    shared: &Shared,
    requester: impl Into<super::capacity::Caller<'a>>,
    cwd: &str,
    worktree: &str,
    kind_raw: &str,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> ResponseBody {
    let kind = match parse_kind(kind_raw) {
        Ok(k) => k,
        Err((code, msg)) => return err(code, msg),
    };
    let worktree_path = Path::new(worktree);
    if worktree.trim().is_empty() || !worktree_path.is_dir() {
        return err(
            ErrorCode::InvalidRequest,
            format!("worktree directory does not exist: {worktree:?}"),
        );
    }
    // Load config and fingerprint directly from the worktree checkout that will actually execute
    // so an untrusted branch or edited file in the worktree can never bypass operator approval.
    let (repo_root, checkout_root, config) = match load_repo_config(shared, worktree) {
        Ok(v) => v,
        Err((code, msg)) => return err(code, msg),
    };
    let _ = cwd;

    // 1. Strictly enforce operator approval before running any script.
    let approved = {
        let store = lock(&shared.store);
        verify_worktree_script_approval(&store, &config, &repo_root, &checkout_root, kind)
    };
    let approved = match approved {
        Ok(a) => a,
        Err(WorktreeScriptAuthError::NotConfigured(k)) => {
            return err(
                ErrorCode::InvalidRequest,
                format!("no worktree {} script is configured", k.as_str()),
            );
        }
        Err(WorktreeScriptAuthError::InvalidScript(e)) => {
            return err(ErrorCode::InvalidRequest, e);
        }
        Err(
            e @ (WorktreeScriptAuthError::NotApproved { .. }
            | WorktreeScriptAuthError::ApprovalStale { .. }),
        ) => {
            return err(ErrorCode::PermissionDenied, e.to_string());
        }
        Err(WorktreeScriptAuthError::StoreError(e)) => {
            return err(ErrorCode::Internal, e);
        }
    };

    // 2. For cleanup, refuse immediately if the worktree has unsaved changes or unpublished commits.
    if kind == WorktreeScriptKind::Cleanup
        && let Err(blocked) = check_worktree_cleanup_safety(worktree_path)
    {
        return err(ErrorCode::InvalidState, blocked.to_string());
    }

    // 3. Spawn the script as a normal managed daemon session (real memory admission + holder VT).
    let mut env = BTreeMap::new();
    env.insert("POIMEN_WORKTREE_SCRIPT".into(), kind.as_str().into());
    env.insert(
        "POIMEN_WORKTREE_PATH".into(),
        worktree_path.display().to_string(),
    );
    env.insert("POIMEN_REPO_ROOT".into(), repo_root.display().to_string());
    let created = handle_create(
        shared,
        requester,
        &approved.program,
        &approved.args,
        Some(worktree),
        workspace,
        tab,
        None,
        &env,
        None,
        false,
        None,
    );
    let session_id = match created {
        ResponseBody::Created { info } => info.id,
        other => return other,
    };

    // 4. Wait up to `timeout_secs` for the script process to finish.
    let deadline = Instant::now() + Duration::from_secs(approved.timeout_secs);
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    loop {
        refresh_entry(&shared.registry, session_id);
        let state = lock(&shared.registry)
            .sessions
            .get(&session_id)
            .map(|e| e.session.state().clone());
        match state {
            Some(SessionState::Exited(ExitStatus::Code(code))) => {
                exit_code = Some(code);
                break;
            }
            Some(SessionState::Exited(ExitStatus::Signal(sig)))
            | Some(SessionState::Terminated(ExitStatus::Signal(sig))) => {
                exit_code = Some(128 + sig);
                break;
            }
            Some(SessionState::Terminated(ExitStatus::Code(code))) => {
                exit_code = Some(code);
                break;
            }
            Some(SessionState::Failed) | None => break,
            Some(_) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }

    // Capture visible output from the holder BEFORE closing the session.
    let (dir, holder, child) = {
        let reg = lock(&shared.registry);
        reg.sessions
            .get(&session_id)
            .map(|e| (e.dir.clone(), e.holder.clone(), e.child_pid))
            .unwrap_or((PathBuf::new(), None, None))
    };
    let output_tail = if !dir.as_os_str().is_empty() {
        read_holder_screen_tail(&dir, session_id)
    } else {
        String::new()
    };

    // 5. Always close the session through full ProcessScope cleanup so any background children
    // spawned by the script are reaped cleanly (even if the main script already exited 0).
    if let (Some(holder), Some(child)) = (holder, child)
        && lock(&shared.stops).insert(session_id)
    {
        let outcome =
            crate::cleanup::terminate(&dir, session_id, &holder, child, shared.governor.as_ref());
        lock(&shared.stops).remove(&session_id);
        if let Ok(exit) = outcome
            && let Some(entry) = lock(&shared.registry).sessions.get_mut(&session_id)
        {
            let _ = entry
                .session
                .apply(poimen_domain::session::Event::ProcessExited(exit));
        }
    }

    // 6. If cleanup succeeded, remove the worktree safely (re-verifying clean state).
    let mut worktree_removed = false;
    if kind == WorktreeScriptKind::Cleanup && !timed_out && exit_code == Some(0) {
        match safe_remove_worktree(worktree_path) {
            Ok(()) => worktree_removed = true,
            Err(e) => return err(ErrorCode::InvalidState, e),
        }
    }

    ResponseBody::WorktreeScriptResult {
        session_id,
        kind: kind.as_str().into(),
        exit_code,
        timed_out,
        output_tail,
        worktree_removed,
    }
}
