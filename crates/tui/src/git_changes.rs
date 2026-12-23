//! Git-only Changes & Diff inspection grouped by repository and worktree (aligned with `poimen-context` `06.1`).

use poimen_sdk::git::{Diff, GitEntry, GitPath, GitSection, MAX_DIFF_BYTES};
use poimen_sdk::{
    ControlClient, ControlError,
    control::Uuid,
    git::{diff, open, status},
};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const PREVIEW_BYTES: u32 = 64 * 1024;
const _: () = assert!(PREVIEW_BYTES <= MAX_DIFF_BYTES);
/// The view waits for the daemon, so a hung Git must not hold it for long.
const PATIENCE: Duration = Duration::from_secs(15);

/// Section of a file inside one worktree's Git status (`06.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeSection {
    Conflicts,
    Staged,
    Unstaged,
    Untracked,
}

impl ChangeSection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Conflicts => "Conflicts",
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }

    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Conflicts => "conflict",
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::Untracked => "untracked",
        }
    }
}

/// One changed file reported by Git inside a specific worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChangeItem {
    /// The daemon's name for this worktree. It expires when the daemon restarts.
    pub worktree: Uuid,
    pub worktree_path: PathBuf,
    pub repo_name: String,
    pub branch: String,
    /// Retain the exact bytes for Git, independently of terminal rendering.
    pub path: OsString,
    pub renamed_from: Option<OsString>,
    /// VS Code / `06.1` status letter (`!` conflict, `U` untracked, `M`, `A`, `D`, `R`).
    pub status_letter: char,
    pub section: ChangeSection,
    pub binary: bool,
}

/// One worktree group with its inline repository + branch header (`06.1` PR #9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChangesGroup {
    pub repo_name: String,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub detached_head: bool,
    pub items: Vec<GitChangeItem>,
    pub truncated: bool,
}

/// Flatten all change items across groups in display order for index-based selection.
pub fn flatten_change_items(groups: &[WorktreeChangesGroup]) -> Vec<&GitChangeItem> {
    groups.iter().flat_map(|g| g.items.iter()).collect()
}

fn os_string(path: &GitPath) -> Result<OsString, ControlError> {
    path.bytes()
        .map(OsString::from_vec)
        .ok_or(ControlError::InvalidReply)
}

fn explain(error: ControlError) -> String {
    match error {
        ControlError::MissingCapability(_) | ControlError::UnsupportedVersion { .. } => {
            "the running daemon is older than this TUI: restart it to view Git changes".into()
        }
        ControlError::DeadlineExpired => "Git did not answer in time".into(),
        other => other.to_string(),
    }
}

/// Ask the daemon for the worktrees around `cwd` and the changes in each one.
pub fn collect_worktree_changes(
    socket: &Path,
    workspace: &str,
    cwd: &Path,
) -> Result<Vec<WorktreeChangesGroup>, String> {
    let until = Instant::now() + PATIENCE;
    let read = || {
        let mut client = ControlClient::connect_until(socket, until)?;
        let root = GitPath::new(cwd.as_os_str().as_bytes());
        let mut groups = Vec::new();
        for tree in open(&mut client, workspace, Some(root), until)? {
            let found = match status(&mut client, workspace, tree.worktree, until) {
                Ok(found) => found,
                // One broken or just removed worktree does not hide the others.
                Err(ControlError::Rejected { code, .. })
                    if code == "git_failed" || code == "not_found" =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let worktree_path = PathBuf::from(os_string(&tree.path)?);
            let items = found
                .entries
                .into_iter()
                .map(|entry| {
                    Ok(GitChangeItem {
                        worktree: tree.worktree,
                        worktree_path: worktree_path.clone(),
                        repo_name: tree.repository.clone(),
                        branch: found.branch.clone(),
                        path: os_string(&entry.path)?,
                        renamed_from: entry.renamed_from.as_ref().map(os_string).transpose()?,
                        status_letter: entry.letter,
                        section: entry.section.into(),
                        binary: entry.binary,
                    })
                })
                .collect::<Result<_, ControlError>>()?;
            groups.push(WorktreeChangesGroup {
                repo_name: tree.repository,
                worktree_path,
                branch: found.branch,
                detached_head: found.detached,
                items,
                truncated: found.truncated,
            });
        }
        Ok(groups)
    };
    read().map_err(explain)
}

impl From<GitSection> for ChangeSection {
    fn from(section: GitSection) -> Self {
        match section {
            GitSection::Conflicts => Self::Conflicts,
            GitSection::Staged => Self::Staged,
            GitSection::Unstaged => Self::Unstaged,
            GitSection::Untracked => Self::Untracked,
        }
    }
}

impl From<ChangeSection> for GitSection {
    fn from(section: ChangeSection) -> Self {
        match section {
            ChangeSection::Conflicts => Self::Conflicts,
            ChangeSection::Staged => Self::Staged,
            ChangeSection::Unstaged => Self::Unstaged,
            ChangeSection::Untracked => Self::Untracked,
        }
    }
}

impl GitChangeItem {
    pub fn display_path(&self) -> String {
        self.path
            .to_str()
            .map(printable)
            .unwrap_or_else(|| format!("{:?}", self.path))
    }

    fn paths(&self, command: &mut Command) {
        command.arg("--").arg(&self.path);
        if let Some(old) = &self.renamed_from {
            command.arg(old);
        }
    }
}

fn printable(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn git(worktree: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(worktree)
        .arg("--literal-pathspecs")
        .env("LC_ALL", "C");
    command
}

/// Only preview a bounded prefix. The daemon checks the path again on every read.
pub fn load_file_diff(socket: &Path, workspace: &str, item: &GitChangeItem) -> Vec<String> {
    let label = item.display_path();
    let binary = || vec![format!("Binary file {label} (no text diff)")];
    if item.binary {
        return binary();
    }
    let untracked = item.section == ChangeSection::Untracked;
    let until = Instant::now() + PATIENCE;
    let entry = GitEntry {
        path: GitPath::new(item.path.as_bytes()),
        renamed_from: item
            .renamed_from
            .as_ref()
            .map(|p| GitPath::new(p.as_bytes())),
        section: item.section.into(),
        letter: item.status_letter,
        binary: item.binary,
    };
    let read = ControlClient::connect_until(socket, until).and_then(|mut client| {
        diff(
            &mut client,
            workspace,
            item.worktree,
            &entry,
            PREVIEW_BYTES,
            until,
        )
    });
    let Diff {
        binary: no_text,
        truncated,
        bytes,
    } = match read {
        Ok(found) => found,
        Err(e) => return vec![format!("(cannot read {label}: {})", explain(e))],
    };
    if no_text {
        return binary();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    if untracked {
        out.push(format!("+++ b/{label} (untracked)"));
    }
    let mut lines = text.lines();
    for line in lines.by_ref().take(if untracked { 180 } else { 200 }) {
        let line = printable(line);
        out.push(if untracked { format!("+{line}") } else { line });
    }
    if truncated || lines.next().is_some() {
        // Put the notice at the top so it is visible even in a short pane.
        out.insert(0, "[preview truncated]".into());
        out.truncate(200);
    }
    if out.is_empty() {
        out.push(format!("(no textual diff for {label})"));
    }
    out
}

fn change_index(item: &GitChangeItem, args: &[&str]) -> Result<(), String> {
    let mut command = git(&item.worktree_path);
    command.args(args);
    item.paths(&mut command);
    let out = command
        .output()
        .map_err(|e| format!("git {} failed: {e}", args[0]))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub fn stage_file(item: &GitChangeItem) -> Result<(), String> {
    change_index(item, &["add"])
}

/// Omitting a revision lets Git reset the path against the empty tree on
/// an unborn branch. The working copy is left intact in either case.
pub fn unstage_file(item: &GitChangeItem) -> Result<(), String> {
    change_index(item, &["reset", "-q"])
}

/// Commit staged changes in `worktree_path` with explicit `message`.
pub fn commit_worktree(worktree_path: &Path, message: &str) -> Result<String, String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err("commit message must not be empty".to_string());
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["commit", "-m", trimmed])
        .output()
        .map_err(|e| format!("git commit failed: {e}"))?;
    if out.status.success() {
        let first = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("committed")
            .to_string();
        Ok(first)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            Err(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(err)
        }
    }
}
