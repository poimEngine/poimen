//! Safe authorization, inspection, and cleanup guards for project worktree scripts (P70 / #343).
//!
//! Guarantees:
//! - A repository worktree script NEVER executes until the operator approves its exact SHA-256
//!   fingerprint on this machine; changing either `.poimen/config.toml` or any referenced script
//!   file invalidates authorization.
//! - Cleanup refuses to remove a worktree that has uncommitted/untracked changes OR commits that
//!   have not been published (ahead of upstream, absent from any remote when remotes exist, or
//!   unmerged relative to main repository `HEAD` in a local-only repository).

use crate::store::Store;
use poimen_config::{Config, WorktreeScriptKind};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Canonical main repository root for either the primary checkout or any linked worktree.
pub fn git_repo_root(dir: &Path) -> Result<PathBuf, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "not a Git repository ({}): {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim_end());
    let root = common.parent().unwrap_or(&common);
    root.canonicalize()
        .map_err(|e| format!("cannot canonicalize repo root {}: {e}", root.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCleanupGuard {
    pub repo_root: PathBuf,
    pub worktree: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCleanupBlocked {
    NotAWorktree(String),
    MainRepository(String),
    UnsavedChanges {
        path: PathBuf,
        summary: String,
    },
    UnpublishedCommits {
        path: PathBuf,
        branch: String,
        count: usize,
        reason: String,
    },
}

impl fmt::Display for WorktreeCleanupBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAWorktree(msg) | Self::MainRepository(msg) => f.write_str(msg),
            Self::UnsavedChanges { path, summary } => write!(
                f,
                "refused to remove worktree {}: unsaved or untracked changes ({summary})",
                path.display()
            ),
            Self::UnpublishedCommits {
                path,
                branch,
                count,
                reason,
            } => write!(
                f,
                "refused to remove worktree {} (branch {branch}): {count} unpublished commit(s) ({reason})",
                path.display()
            ),
        }
    }
}

impl std::error::Error for WorktreeCleanupBlocked {}

fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git {args:?}: {e}"))
}

/// Verify that `worktree` is a linked Git worktree with zero uncommitted/untracked changes AND
/// zero unpublished commits.
pub fn check_worktree_cleanup_safety(
    worktree: &Path,
) -> Result<WorktreeCleanupGuard, WorktreeCleanupBlocked> {
    let canonical_wt = worktree.canonicalize().map_err(|e| {
        WorktreeCleanupBlocked::NotAWorktree(format!(
            "cannot resolve worktree {}: {e}",
            worktree.display()
        ))
    })?;
    if !canonical_wt.is_dir() {
        return Err(WorktreeCleanupBlocked::NotAWorktree(format!(
            "{} is not a directory",
            canonical_wt.display()
        )));
    }
    let repo_root = git_repo_root(&canonical_wt).map_err(WorktreeCleanupBlocked::NotAWorktree)?;
    if canonical_wt == repo_root {
        return Err(WorktreeCleanupBlocked::MainRepository(format!(
            "refused to remove main repository working tree {}",
            canonical_wt.display()
        )));
    }

    // Confirm this directory is itself the top level of a linked worktree (`.git` file, not dir).
    let top = run_git(&canonical_wt, &["rev-parse", "--show-toplevel"])
        .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
    if !top.status.success() {
        return Err(WorktreeCleanupBlocked::NotAWorktree(format!(
            "{} is not inside a Git worktree",
            canonical_wt.display()
        )));
    }
    let top_path = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim_end())
        .canonicalize()
        .map_err(|e| WorktreeCleanupBlocked::NotAWorktree(e.to_string()))?;
    if top_path != canonical_wt {
        return Err(WorktreeCleanupBlocked::NotAWorktree(format!(
            "{} is a subdirectory, not the worktree root {}",
            canonical_wt.display(),
            top_path.display()
        )));
    }

    // 1. Check for ANY staged, unstaged, or untracked changes.
    let status = run_git(
        &canonical_wt,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    )
    .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
    if !status.status.success() {
        return Err(WorktreeCleanupBlocked::NotAWorktree(format!(
            "git status failed in {}: {}",
            canonical_wt.display(),
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }
    let dirty = String::from_utf8_lossy(&status.stdout);
    let dirty_lines: Vec<&str> = dirty.lines().filter(|l| !l.trim().is_empty()).collect();
    if !dirty_lines.is_empty() {
        let preview = dirty_lines
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if dirty_lines.len() > 3 {
            format!(" (+{} more)", dirty_lines.len() - 3)
        } else {
            String::new()
        };
        return Err(WorktreeCleanupBlocked::UnsavedChanges {
            path: canonical_wt,
            summary: format!("{preview}{suffix}"),
        });
    }

    // 2. Check for ANY unpublished commits on this worktree's HEAD/branch.
    let branch_out = run_git(
        &canonical_wt,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
    let branch = branch_out
        .status
        .success()
        .then(|| {
            String::from_utf8_lossy(&branch_out.stdout)
                .trim()
                .to_owned()
        })
        .filter(|s| !s.is_empty());
    let branch_label = branch.clone().unwrap_or_else(|| "HEAD".into());

    // Case A: upstream configured (`@{u}`) -> check commits ahead of upstream.
    let upstream = run_git(
        &canonical_wt,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
    if upstream.status.success() {
        let up_name = String::from_utf8_lossy(&upstream.stdout).trim().to_owned();
        let count_out = run_git(&canonical_wt, &["rev-list", "--count", "@{u}..HEAD"])
            .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
        let count: usize = String::from_utf8_lossy(&count_out.stdout)
            .trim()
            .parse()
            .unwrap_or(1);
        if count > 0 {
            return Err(WorktreeCleanupBlocked::UnpublishedCommits {
                path: canonical_wt,
                branch: branch_label,
                count,
                reason: format!("ahead of upstream {up_name}"),
            });
        }
    } else {
        // Case B: any remote refs exist -> require HEAD to be reachable from some remote ref.
        let remotes = run_git(
            &canonical_wt,
            &["for-each-ref", "--count=1", "refs/remotes"],
        )
        .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
        let has_remotes =
            remotes.status.success() && !String::from_utf8_lossy(&remotes.stdout).trim().is_empty();
        if has_remotes {
            let count_out = run_git(
                &canonical_wt,
                &["rev-list", "--count", "HEAD", "--not", "--remotes"],
            )
            .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
            let count: usize = String::from_utf8_lossy(&count_out.stdout)
                .trim()
                .parse()
                .unwrap_or(1);
            if count > 0 {
                return Err(WorktreeCleanupBlocked::UnpublishedCommits {
                    path: canonical_wt,
                    branch: branch_label,
                    count,
                    reason: "not pushed to any remote".into(),
                });
            }
        } else {
            // Case C: local-only repository with no remotes -> compare against main repo HEAD.
            let main_head_out = run_git(&repo_root, &["rev-parse", "HEAD"])
                .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
            if main_head_out.status.success() {
                let main_head = String::from_utf8_lossy(&main_head_out.stdout)
                    .trim()
                    .to_owned();
                let range = format!("{main_head}..HEAD");
                let count_out = run_git(&canonical_wt, &["rev-list", "--count", &range])
                    .map_err(WorktreeCleanupBlocked::NotAWorktree)?;
                let count: usize = String::from_utf8_lossy(&count_out.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(1);
                if count > 0 {
                    return Err(WorktreeCleanupBlocked::UnpublishedCommits {
                        path: canonical_wt,
                        branch: branch_label,
                        count,
                        reason: "not merged into main repository HEAD".into(),
                    });
                }
            }
        }
    }

    Ok(WorktreeCleanupGuard {
        repo_root,
        worktree: canonical_wt,
        branch,
    })
}

/// Remove a linked worktree (and its branch if merged/published) ONLY after passing
/// [`check_worktree_cleanup_safety`]. Never uses `--force` or `branch -D`.
pub fn safe_remove_worktree(worktree: &Path) -> Result<(), String> {
    let guard = check_worktree_cleanup_safety(worktree).map_err(|e| e.to_string())?;
    let removed = Command::new("git")
        .arg("-C")
        .arg(&guard.repo_root)
        .args(["worktree", "remove", "--"])
        .arg(&guard.worktree)
        .output()
        .map_err(|e| format!("failed to run git worktree remove: {e}"))?;
    if !removed.status.success() {
        return Err(format!(
            "kept worktree {}: {}",
            guard.worktree.display(),
            String::from_utf8_lossy(&removed.stderr).trim()
        ));
    }
    if let Some(ref branch) = guard.branch {
        // Delete local branch only when Git confirms it is safe (`-d`, never `-D`).
        let _ = run_git(&guard.repo_root, &["branch", "-d", "--", branch]);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedWorktreeScript {
    pub kind: WorktreeScriptKind,
    pub program: String,
    pub args: Vec<String>,
    pub timeout_secs: u64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeScriptAuthError {
    NotConfigured(WorktreeScriptKind),
    InvalidScript(String),
    NotApproved {
        repo_root: String,
        kind: WorktreeScriptKind,
        fingerprint: String,
        program: String,
        args: Vec<String>,
    },
    ApprovalStale {
        repo_root: String,
        kind: WorktreeScriptKind,
        approved_fingerprint: String,
        current_fingerprint: String,
    },
    StoreError(String),
}

impl fmt::Display for WorktreeScriptAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(kind) => {
                write!(f, "no worktree {} script is configured", kind.as_str())
            }
            Self::InvalidScript(msg) => write!(f, "invalid worktree script: {msg}"),
            Self::NotApproved {
                repo_root,
                kind,
                fingerprint,
                program,
                ..
            } => write!(
                f,
                "worktree {} script ({program}) in {repo_root} is not approved by the operator; review it and run `poimen worktree approve {} --fingerprint {fingerprint}`",
                kind.as_str(),
                kind.as_str()
            ),
            Self::ApprovalStale {
                repo_root,
                kind,
                current_fingerprint,
                ..
            } => write!(
                f,
                "worktree {} script in {repo_root} changed since approval; review the changes and re-approve with `poimen worktree approve {} --fingerprint {current_fingerprint}`",
                kind.as_str(),
                kind.as_str()
            ),
            Self::StoreError(msg) => write!(f, "approval store error: {msg}"),
        }
    }
}

impl std::error::Error for WorktreeScriptAuthError {}

/// Check that the configured worktree script `kind` for `repo_root` (with script files read from
/// `checkout_root`, the actual checkout that will execute) has an active, matching operator
/// approval in `store`. Any change to the script spec or referenced repo file invalidates prior
/// approval.
pub fn verify_worktree_script_approval(
    store: &Store,
    config: &Config,
    repo_root: &Path,
    checkout_root: &Path,
    kind: WorktreeScriptKind,
) -> Result<ApprovedWorktreeScript, WorktreeScriptAuthError> {
    let Some(script) = config.worktree.script(kind) else {
        return Err(WorktreeScriptAuthError::NotConfigured(kind));
    };
    let canonical_root = repo_root
        .canonicalize()
        .map_err(|e| WorktreeScriptAuthError::InvalidScript(e.to_string()))?;
    let root_str = canonical_root.to_string_lossy().into_owned();
    let fingerprint = script
        .fingerprint(
            &canonical_root,
            checkout_root,
            kind,
            config.worktree.timeout_secs,
        )
        .map_err(WorktreeScriptAuthError::InvalidScript)?;

    let stored = store
        .worktree_script_approval(&root_str, kind.as_str())
        .map_err(|e| WorktreeScriptAuthError::StoreError(e.to_string()))?;

    match stored {
        None => Err(WorktreeScriptAuthError::NotApproved {
            repo_root: root_str,
            kind,
            fingerprint,
            program: script.program.clone(),
            args: script.args.clone(),
        }),
        Some(approved) if approved != fingerprint => Err(WorktreeScriptAuthError::ApprovalStale {
            repo_root: root_str,
            kind,
            approved_fingerprint: approved,
            current_fingerprint: fingerprint,
        }),
        Some(_) => Ok(ApprovedWorktreeScript {
            kind,
            program: script.program.clone(),
            args: script.args.clone(),
            timeout_secs: script.effective_timeout_secs(config.worktree.timeout_secs),
            fingerprint,
        }),
    }
}
