//! Git-only Changes & Diff inspection grouped by repository and worktree (aligned with `poimen-context` `06.1`).

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BINARY_BYTES: usize = 4096;
const PREVIEW_BYTES: usize = 64 * 1024;
const STATUS_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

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

/// Inspect Git worktrees rooted at or containing `cwd` and collect strict Git status per worktree.
pub fn collect_worktree_changes(cwd: &Path) -> Vec<WorktreeChangesGroup> {
    let wt_paths = discover_worktrees(cwd);
    if wt_paths.is_empty() {
        return Vec::new();
    }
    let repo_name = wt_paths
        .first()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();

    let mut groups = Vec::new();
    for wt in wt_paths {
        if !wt.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if let Some(group) = collect_one_worktree(&repo_name, &wt) {
            groups.push(group);
        }
    }
    groups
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

/// Limit the pipe itself. Truncating after Command::output would retain
/// the entire diff, including a multi-megabyte single line.
fn bounded_output(command: &mut Command, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .unwrap()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    let truncated = bytes.len() > limit;
    if truncated || result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    if !truncated && !status.success() {
        return Err(io::Error::other(format!("Git exited with {status}")));
    }
    bytes.truncate(limit);
    Ok((bytes, truncated))
}

fn discover_worktrees(cwd: &Path) -> Vec<PathBuf> {
    if let Ok((out, _)) = bounded_output(
        git(cwd).args(["worktree", "list", "--porcelain", "-z"]),
        STATUS_BYTES,
    ) {
        let paths: Vec<_> = out
            .split_inclusive(|&b| b == 0)
            .filter_map(|field| field.strip_suffix(&[0])?.strip_prefix(b"worktree "))
            .map(|path| PathBuf::from(OsStr::from_bytes(path)))
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    // Older versions of Git may lack worktree list -z.
    if let Ok((out, false)) = bounded_output(
        git(cwd).args(["rev-parse", "--show-toplevel"]),
        STATUS_BYTES,
    ) && let Some(path) = out.strip_suffix(b"\n")
        && !path.is_empty()
    {
        return vec![PathBuf::from(OsStr::from_bytes(path))];
    }
    Vec::new()
}

fn collect_one_worktree(repo_name: &str, wt_path: &Path) -> Option<WorktreeChangesGroup> {
    let (out, mut truncated) = bounded_output(
        git(wt_path).args([
            "status",
            "--porcelain=v1",
            "-b",
            "-z",
            "--untracked-files=all",
        ]),
        STATUS_BYTES,
    )
    .ok()?;
    let mut branch = "HEAD".to_string();
    let mut detached_head = false;
    let mut items = Vec::new();
    // In -z mode Git emits the destination first and the source as a
    // separate field. Only accept complete NUL-terminated fields.
    let mut fields = out
        .split_inclusive(|&b| b == 0)
        .filter_map(|f| f.strip_suffix(&[0]));
    while let Some(record) = fields.next() {
        if let Some(hdr) = record.strip_prefix(b"## ") {
            let hdr = String::from_utf8_lossy(hdr);
            let name = hdr.split("...").next().unwrap_or(&hdr);
            detached_head = name.starts_with("HEAD (no branch)");
            branch = if detached_head {
                "HEAD (detached)".into()
            } else {
                printable(name.strip_prefix("No commits yet on ").unwrap_or(name))
            };
            continue;
        }
        let [x, y, b' ', raw @ ..] = record else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let (x, y) = (*x as char, *y as char);
        let source = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let Some(name) = fields.next() else {
                truncated = true;
                break;
            };
            Some(OsStr::from_bytes(name))
        } else {
            None
        };
        let path = OsStr::from_bytes(raw);
        if items.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let mut add = |section, status_letter| {
            items.push(GitChangeItem {
                worktree_path: wt_path.to_owned(),
                repo_name: repo_name.into(),
                branch: branch.clone(),
                path: path.to_owned(),
                renamed_from: source.filter(|_| status_letter == 'R').map(OsStr::to_owned),
                status_letter,
                section,
                binary: section == ChangeSection::Untracked && looks_binary_file(wt_path, path),
            });
        };
        match (x, y) {
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => add(ChangeSection::Conflicts, '!'),
            ('?', '?') => add(ChangeSection::Untracked, 'U'),
            _ => {
                if x != ' ' {
                    add(ChangeSection::Staged, x);
                }
                if y != ' ' {
                    add(ChangeSection::Unstaged, y);
                }
            }
        }
    }
    // A single status record may add both staged and unstaged rows.
    if items.len() > MAX_ENTRIES {
        truncated = true;
        items.truncate(MAX_ENTRIES);
    }
    items.sort_by(|a, b| a.section.cmp(&b.section).then_with(|| a.path.cmp(&b.path)));
    Some(WorktreeChangesGroup {
        worktree_path: wt_path.to_owned(),
        repo_name: repo_name.into(),
        branch,
        detached_head,
        items,
        truncated,
    })
}

fn prefix(root: &Path, path: &OsStr, max: usize) -> io::Result<(Vec<u8>, bool)> {
    let file = poimen_local::open_regular_beneath(root, Path::new(path))?;
    let truncated = file.metadata()?.len() > max as u64;
    let mut bytes = Vec::new();
    file.take(max as u64).read_to_end(&mut bytes)?;
    Ok((bytes, truncated))
}

fn looks_binary_file(root: &Path, path: &OsStr) -> bool {
    prefix(root, path, BINARY_BYTES).is_ok_and(|(bytes, _)| bytes.contains(&0))
}

/// Only preview a bounded prefix. Re-open relative to the worktree on
/// selection even when the file appeared regular during status collection.
pub fn load_file_diff(item: &GitChangeItem) -> Vec<String> {
    let label = item.display_path();
    let binary = || vec![format!("Binary file {label} (no text diff)")];
    if item.binary {
        return binary();
    }
    let untracked = item.section == ChangeSection::Untracked;
    let (bytes, truncated) = if untracked {
        match prefix(&item.worktree_path, &item.path, PREVIEW_BYTES) {
            Ok(data) => data,
            Err(e) => return vec![format!("(cannot read {label}: {e})")],
        }
    } else {
        let mut command = git(&item.worktree_path);
        command.args([
            "-c",
            "core.bigFileThreshold=1m",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        if item.section == ChangeSection::Staged {
            command.arg("--cached");
        }
        item.paths(&mut command);
        match bounded_output(&mut command, PREVIEW_BYTES) {
            Ok(data) => data,
            Err(e) => return vec![format!("git diff error: {e}")],
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    if bytes.contains(&0)
        || (!untracked
            && text
                .lines()
                .any(|l| l.starts_with("Binary files ") && l.ends_with(" differ")))
    {
        return binary();
    }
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
