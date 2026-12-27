//! `poimen issue`: inspect a GitHub issue, review text/role and existing threads/PRs before
//! creating a thread, and perform separately confirmed issue mutations (P73 / #346).

use crate::client::DaemonClient;
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{RequestBody, ResponseBody};
use std::path::Path;

const USAGE: &str = "usage: poimen issue preview <ISSUE_URL> --role ROLE [--worktree DIR] [--note TEXT] [--json]
       poimen issue start <ISSUE_URL> --role ROLE --worktree DIR --vendor V --reviewed DIGEST [--workspace W] [--note TEXT] [--allow-duplicate] [--json]
       poimen issue <comment|assign|close> <ISSUE_URL> [--body TEXT | --assignee USER] [--confirm TOKEN] [--json]";

pub fn run(runtime: &Path, args: &[String]) -> Result<(), String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        return Err(USAGE.into());
    }
    match args[0].as_str() {
        "preview" => cmd_preview(runtime, &args[1..]),
        "start" => cmd_start(runtime, &args[1..]),
        "comment" | "assign" | "close" => cmd_mutate(runtime, &args[0], &args[1..]),
        _ => Err(USAGE.into()),
    }
}

fn default_cwd() -> Result<String, String> {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .map_err(|e| format!("cannot determine current directory: {e}"))
}

fn cmd_preview(runtime: &Path, args: &[String]) -> Result<(), String> {
    let issue_url = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut role: Option<String> = None;
    let mut worktree: Option<String> = None;
    let mut note: Option<String> = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--role" => {
                i += 1;
                role = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--worktree" => {
                i += 1;
                worktree = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--note" => {
                i += 1;
                note = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--json" => json = true,
            _ => return Err(USAGE.into()),
        }
        i += 1;
    }
    let role = role.ok_or_else(|| "missing required --role".to_string())?;
    let worktree = match worktree {
        Some(w) => w,
        None => default_cwd()?,
    };
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::IssuePreview {
        issue_url,
        role,
        worktree,
        instructions: note,
    })? {
        ResponseBody::IssuePreview {
            issue_url,
            repository,
            issue_number,
            title,
            state,
            author,
            labels,
            role,
            worktree,
            existing_threads,
            existing_prs,
            prepared_prompt,
            review_digest,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "issue_url": issue_url,
                        "repository": repository,
                        "issue_number": issue_number,
                        "title": title,
                        "state": state,
                        "author": author,
                        "labels": labels,
                        "role": role,
                        "worktree": worktree,
                        "existing_threads": existing_threads,
                        "existing_prs": existing_prs,
                        "prepared_prompt": prepared_prompt,
                        "review_digest": review_digest,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else {
                println!("issue: {repository}#{issue_number} [{state}] by @{author}");
                println!("title: {title}");
                println!("role:  {role}");
                println!("worktree: {worktree}");
                if !existing_threads.is_empty() || !existing_prs.is_empty() {
                    println!(
                        "EXISTING WORK FOUND: {} thread(s), {} PR(s):",
                        existing_threads.len(),
                        existing_prs.len()
                    );
                    for t in &existing_threads {
                        println!(
                            "  thread {} (role={}, wt={})",
                            t.thread_uid, t.role, t.worktree_path
                        );
                    }
                    for pr in &existing_prs {
                        println!("  pr {pr}");
                    }
                }
                println!("review_digest: {review_digest}");
                println!("\n{prepared_prompt}");
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn cmd_start(runtime: &Path, args: &[String]) -> Result<(), String> {
    let issue_url = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut workspace: WorkspaceId = "w1".parse().unwrap();
    let mut role: Option<String> = None;
    let mut worktree: Option<String> = None;
    let mut vendor: Option<String> = None;
    let mut reviewed: Option<String> = None;
    let mut note: Option<String> = None;
    let mut allow_duplicate = false;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                i += 1;
                workspace = args
                    .get(i)
                    .ok_or_else(|| USAGE.to_string())?
                    .parse()
                    .map_err(|e| format!("invalid workspace: {e}"))?;
            }
            "--role" => {
                i += 1;
                role = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--worktree" => {
                i += 1;
                worktree = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--vendor" => {
                i += 1;
                vendor = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--reviewed" => {
                i += 1;
                reviewed = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--note" => {
                i += 1;
                note = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--allow-duplicate" => allow_duplicate = true,
            "--json" => json = true,
            _ => return Err(USAGE.into()),
        }
        i += 1;
    }
    let role = role.ok_or_else(|| "missing required --role".to_string())?;
    let worktree = worktree.ok_or_else(|| "missing required --worktree".to_string())?;
    let vendor = vendor.ok_or_else(|| "missing required --vendor".to_string())?;
    let reviewed_digest = reviewed.ok_or_else(|| {
        "missing required --reviewed DIGEST (run `poimen issue preview` first)".to_string()
    })?;

    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::IssueStartThread {
        workspace,
        issue_url,
        role,
        worktree,
        reviewed_digest,
        allow_duplicate,
        instructions: note,
        vendor,
    })? {
        ResponseBody::IssueThreadStarted {
            thread_uid,
            message_uid,
            issue_url,
            role,
            worktree,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "thread_uid": thread_uid,
                        "message_uid": message_uid,
                        "issue_url": issue_url,
                        "role": role,
                        "worktree": worktree,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "started thread {thread_uid} (role={role}, wt={worktree}) for {issue_url}"
                );
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn cmd_mutate(runtime: &Path, action: &str, args: &[String]) -> Result<(), String> {
    let issue_url = args.first().ok_or_else(|| USAGE.to_string())?.clone();
    let mut value: Option<String> = None;
    let mut confirm_token: Option<String> = None;
    let mut json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--body" | "--assignee" => {
                i += 1;
                value = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--confirm" => {
                i += 1;
                confirm_token = Some(args.get(i).ok_or_else(|| USAGE.to_string())?.clone());
            }
            "--json" => json = true,
            _ => return Err(USAGE.into()),
        }
        i += 1;
    }
    let mut client = DaemonClient::connect(runtime)?;
    match client.call(RequestBody::IssueMutate {
        issue_url,
        action: action.to_owned(),
        value,
        confirm_token,
    })? {
        ResponseBody::IssueMutationResult {
            issue_url,
            action,
            applied,
            confirm_token_required,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "issue_url": issue_url,
                        "action": action,
                        "applied": applied,
                        "confirm_token_required": confirm_token_required,
                    }))
                    .map_err(|e| e.to_string())?
                );
            } else if applied {
                println!("applied issue {action} on {issue_url}");
            } else if let Some(tok) = confirm_token_required {
                println!(
                    "separate confirmation required for `{action}` on {issue_url}; re-run with --confirm {tok}"
                );
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(format!("{code:?}: {message}")),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}
