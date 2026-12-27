//! `poimen worktree`: review, approve, run, and safely clean up project worktree scripts (P70 / #343).

use crate::client::DaemonClient;
use poimen_daemon::adapters::worktree_scripts::{git_repo_root, safe_remove_worktree};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{RequestBody, ResponseBody, WorktreeScriptInfo};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: poimen worktree scripts [--cwd DIR] [--json] | approve <setup|run|cleanup> [--cwd DIR] [--fingerprint SHA256] [--json] | revoke <setup|run|cleanup> [--cwd DIR] [--json] | run <setup|run|cleanup> <WORKTREE> [--cwd DIR] [--workspace W] [--json] | cleanup <WORKTREE> [--cwd DIR] [--json]";

pub fn run(runtime: &Path, args: &[String]) -> Result<(), String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        return Err(USAGE.into());
    }
    match args[0].as_str() {
        "scripts" => cmd_scripts(runtime, &args[1..]),
        "approve" => cmd_approve(runtime, &args[1..]),
        "revoke" => cmd_revoke(runtime, &args[1..]),
        "run" => cmd_run(runtime, &args[1..]),
        "cleanup" => cmd_cleanup(runtime, &args[1..]),
        _ => Err(USAGE.into()),
    }
}

fn default_cwd() -> Result<String, String> {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .map_err(|e| format!("cannot determine current directory: {e}"))
}

fn cmd_scripts(runtime: &Path, args: &[String]) -> Result<(), String> {
    let mut cwd: Option<String> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --cwd".to_string())?
                        .clone(),
                );
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    let cwd = match cwd {
        Some(c) => c,
        None => default_cwd()?,
    };
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::WorktreeScriptsList { cwd })? {
        ResponseBody::WorktreeScripts { repo_root, scripts } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "repo_root": repo_root,
                        "scripts": scripts,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else if scripts.is_empty() {
                println!("no worktree scripts configured for {repo_root}");
            } else {
                println!("repo: {repo_root}");
                for s in &scripts {
                    print!("{}", format_script(s));
                }
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn format_script(s: &WorktreeScriptInfo) -> String {
    let status = if s.error.is_some() {
        "invalid"
    } else if s.approved {
        "approved"
    } else if s.approval_stale {
        "stale"
    } else {
        "unapproved"
    };
    let cmd = if s.args.is_empty() {
        s.program.clone()
    } else {
        format!("{} {}", s.program, s.args.join(" "))
    };
    let fp = s.fingerprint.as_deref().unwrap_or("-");
    let mut out = format!(
        "  {}  [{}]  timeout={}s  cmd={cmd}\n    fingerprint: {fp}\n",
        s.kind, status, s.timeout_secs
    );
    if let Some(ref e) = s.error {
        out.push_str(&format!("    error: {e}\n"));
    }
    out
}

fn cmd_approve(runtime: &Path, args: &[String]) -> Result<(), String> {
    let kind = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut cwd: Option<String> = None;
    let mut fingerprint: Option<String> = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --cwd".to_string())?
                        .clone(),
                );
            }
            "--fingerprint" => {
                i += 1;
                fingerprint = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --fingerprint".to_string())?
                        .clone(),
                );
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    let cwd = match cwd {
        Some(c) => c,
        None => default_cwd()?,
    };
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::WorktreeScriptApprove {
        cwd,
        kind,
        fingerprint,
    })? {
        ResponseBody::WorktreeScriptApproved {
            repo_root,
            kind,
            fingerprint,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "repo_root": repo_root,
                        "kind": kind,
                        "fingerprint": fingerprint,
                        "approved": true,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else {
                println!("approved worktree {kind} script for {repo_root}");
                println!("fingerprint: {fingerprint}");
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn cmd_revoke(runtime: &Path, args: &[String]) -> Result<(), String> {
    let kind = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut cwd: Option<String> = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --cwd".to_string())?
                        .clone(),
                );
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    let cwd = match cwd {
        Some(c) => c,
        None => default_cwd()?,
    };
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::WorktreeScriptRevoke {
        cwd,
        kind: kind.clone(),
    })? {
        ResponseBody::WorktreeScriptRevoked { repo_root, kind } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "repo_root": repo_root,
                        "kind": kind,
                        "approved": false,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else {
                println!("revoked approval for worktree {kind} script in {repo_root}");
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn cmd_run(runtime: &Path, args: &[String]) -> Result<(), String> {
    let kind = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let worktree = args.get(1).ok_or_else(|| USAGE.to_string())?.clone();
    let mut cwd: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut json = false;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --cwd".to_string())?
                        .clone(),
                );
            }
            "--workspace" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "missing value for --workspace".to_string())?;
                workspace = Some(raw.parse::<WorkspaceId>().map_err(|e| e.to_string())?);
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    let cwd = match cwd {
        Some(c) => c,
        None => worktree.clone(),
    };
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::WorktreeScriptRun {
        cwd,
        worktree,
        kind,
        workspace,
        tab: None,
    })? {
        ResponseBody::WorktreeScriptResult {
            session_id,
            kind,
            exit_code,
            timed_out,
            output_tail,
            worktree_removed,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "session_id": session_id.to_string(),
                        "kind": kind,
                        "exit_code": exit_code,
                        "timed_out": timed_out,
                        "output_tail": output_tail,
                        "worktree_removed": worktree_removed,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "worktree {kind} session={session_id} exit={exit_code:?} timed_out={timed_out} removed={worktree_removed}"
                );
                if !output_tail.is_empty() {
                    println!("{output_tail}");
                }
            }
            if timed_out {
                return Err(format!("worktree {kind} script timed out"));
            }
            if exit_code != Some(0) {
                return Err(format!(
                    "worktree {kind} script failed with exit code {exit_code:?}"
                ));
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn cmd_cleanup(runtime: &Path, args: &[String]) -> Result<(), String> {
    let worktree = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut cwd: Option<String> = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --cwd".to_string())?
                        .clone(),
                );
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    let cwd_str = match cwd {
        Some(c) => c,
        None => worktree.clone(),
    };
    let repo_root = git_repo_root(Path::new(&cwd_str))?;
    let cfg_root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let project_file = repo_root.join(".poimen").join("config.toml");
    let loaded = poimen_config::load(&cfg_root, Some(&project_file), poimen_local::current_uid())
        .map_err(|e| e.to_string())?;

    if loaded.config.worktree.cleanup.is_some() {
        let mut run_args = vec![
            "cleanup".to_string(),
            worktree,
            "--cwd".to_string(),
            cwd_str,
        ];
        if json {
            run_args.push("--json".to_string());
        }
        return cmd_run(runtime, &run_args);
    }

    safe_remove_worktree(&PathBuf::from(&worktree))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "worktree": worktree,
                "worktree_removed": true,
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!("removed clean worktree {worktree}");
    }
    Ok(())
}
