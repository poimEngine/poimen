//! Authenticated agent `run_checks` handler (#553).
//! Executes verification commands strictly through `poimen run-checks` (which runs on top of
//! `poimen validate` with shared worker permits, process-tree cleanup, timeout, and bounded output).

use super::Shared;
use crate::store::coordination::Scope;
use poimen_domain::topology::PaneId;
use poimen_protocol::ErrorCode;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_TIMEOUT_MS: u32 = 120_000;
const MIN_TIMEOUT_MS: u32 = 1_000;
pub(super) const MAX_TIMEOUT_MS: u32 = 600_000;
const DEFAULT_MAX_OUTPUT_BYTES: u32 = 16 * 1024;
pub(super) const MIN_MAX_OUTPUT_BYTES: u32 = 256;
const MAX_MAX_OUTPUT_BYTES: u32 = 64 * 1024;
const MAX_COMMAND_ARGS: usize = 128;

fn resolve_agent_root(scope: &Scope) -> Result<PathBuf, ErrorCode> {
    let raw = scope
        .policy
        .worktree_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!scope.cwd.is_empty()).then_some(scope.cwd.as_str()))
        .ok_or(ErrorCode::InvalidState)?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() || !path.is_dir() {
        return Err(ErrorCode::InvalidRequest);
    }
    path.canonicalize().map_err(|_| ErrorCode::InvalidRequest)
}

fn resolve_checked_cwd(root: &Path, requested: Option<&str>) -> Result<PathBuf, ErrorCode> {
    let Some(req) = requested.filter(|s| !s.trim().is_empty()) else {
        return Ok(root.to_path_buf());
    };
    let candidate = if Path::new(req).is_absolute() {
        PathBuf::from(req)
    } else {
        root.join(req)
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|_| ErrorCode::InvalidRequest)?;
    if !canonical.is_dir() || !canonical.starts_with(root) {
        return Err(ErrorCode::PermissionDenied);
    }
    Ok(canonical)
}

pub(super) fn handle_agent(
    shared: &Shared,
    _pane: PaneId,
    scope: &Scope,
    command: Vec<String>,
    cwd: Option<String>,
    timeout_ms: Option<u32>,
    max_output_bytes: Option<u32>,
) -> Result<Value, (ErrorCode, String)> {
    // Strictly read-only (`deny`) roles cannot execute arbitrary check commands.
    if scope.policy.permission_ceiling == "deny" {
        return Err((
            ErrorCode::PermissionDenied,
            "role with permission_ceiling='deny' cannot execute run_checks".into(),
        ));
    }
    if command.is_empty()
        || command.len() > MAX_COMMAND_ARGS
        || command[0].trim().is_empty()
        || command.iter().any(|arg| arg.contains('\0'))
    {
        return Err((
            ErrorCode::InvalidRequest,
            "command must be a non-empty argv array without NUL bytes".into(),
        ));
    }

    let root = resolve_agent_root(scope)
        .map_err(|code| (code, "cannot resolve agent working directory".into()))?;
    let target_cwd = resolve_checked_cwd(&root, cwd.as_deref())
        .map_err(|code| (code, "cwd must stay within the agent workspace root".into()))?;

    let timeout = timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let max_bytes = max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .clamp(MIN_MAX_OUTPUT_BYTES, MAX_MAX_OUTPUT_BYTES);

    run(shared, &target_cwd, command, timeout, max_bytes).map_err(|e| {
        (
            ErrorCode::Internal,
            format!("failed to launch run-checks: {e}"),
        )
    })
}

/// Run `command` in `cwd` through `poimen run-checks` and return its report.
/// The timeout is capped at its maximum.
pub(super) fn run(
    shared: &Shared,
    cwd: &Path,
    command: Vec<String>,
    timeout_ms: u32,
    max_output_bytes: u32,
) -> std::io::Result<Value> {
    let mut args = vec![
        "run-checks".to_string(),
        "--cwd".to_string(),
        cwd.display().to_string(),
        "--timeout-ms".to_string(),
        timeout_ms.min(MAX_TIMEOUT_MS).to_string(),
        "--max-output-bytes".to_string(),
        max_output_bytes.to_string(),
        "--".to_string(),
    ];
    args.extend(command);

    let output = Command::new(&shared.cfg.holder_program)
        .args(&args)
        .env("XDG_RUNTIME_DIR", &shared.cfg.runtime_dir)
        .env("POIMEN_RUNTIME_DIR", &shared.cfg.runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let report = stdout_str
        .lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .unwrap_or_else(|| {
            json!({
                "status": "FAILED",
                "outcome": "launch_failed",
                "exit_code": output.status.code(),
                "timed_out": false,
                "truncated": false,
                "stdout": stdout_str.trim(),
                "stderr": String::from_utf8_lossy(&output.stderr).trim(),
            })
        });
    Ok(report)
}
